//! Opening a control connection and logging in (08, 3.4 and 4.1).

use std::sync::Arc;
use std::time::Instant;

use multi_streams_net::{ConnectRequest, NetError, Via};
use multi_streams_transfer::session::SessionError;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::NetworkId;
use multi_streams_types::protocol::Protocol;
use multi_streams_types::remote::{Greeting, Protection, ServerLogin};
use tokio::time::timeout_at;

use crate::command::Command;
use crate::control::{Control, Lost};
use crate::memory::{Barred, LoggedIn, Server};
use crate::refusal::{broken, crowded, no, silent};
use crate::reply::Reply;
use crate::session::Shared;
use crate::software::{self, Traits};

const ANYONE: &str = "anonymous";

/// A control connection, logged in.
pub(crate) struct Line {
    pub control: Control,
    pub greeting: Greeting,
    pub traits: Traits,
    /// A password that is someone's own was sent.
    pub sent_password: bool,
    /// `REST` was sent and no transfer has begun since: ftpsrv would use it for the next.
    pub rest_pending: bool,
    /// `REST` was sent at all.
    pub rest_sent: bool,
    /// After a write that broke off, the command whose answer proves that it is over was sent.
    pub asked_again: bool,
    inside: Option<LoggedIn>,
    pub session: u64,
}

impl Line {
    /// It no longer counts as logged in.
    pub fn leave(&mut self) {
        self.inside = None;
    }
}

pub(crate) fn unreachable(error: NetError) -> SessionError {
    match error {
        NetError::NoRoute { .. } => SessionError::NoRoute(error.into()),
        error => SessionError::Connection(error.into()),
    }
}

pub(crate) fn lost(lost: Lost, host: &str) -> SessionError {
    match lost {
        Lost::Silent => silent(format!("{host} stopped answering")),
        Lost::Ended => broken(format!("{host} closed the connection")),
        Lost::Broken(error) => SessionError::Connection(error),
        Lost::Nonsense => SessionError::WrongAnswer(Error::unexpected_reply(host)),
        Lost::Unsendable => no(
            ErrorKind::InvalidRequest,
            "A name or password has a character in it that FTP can’t send.",
        ),
    }
}

pub(crate) async fn open(
    shared: &Shared,
    server: &Arc<Server>,
    login: &ServerLogin,
    network: &NetworkId,
    deadline: Instant,
) -> Result<Line, SessionError> {
    let host = &login.address.host;
    let opened = open_line(shared, server, login, network, deadline);
    timeout_at(deadline.into(), opened)
        .await
        .unwrap_or_else(|_| Err(silent(format!("{host} did not answer in time"))))
}

async fn open_line(
    shared: &Shared,
    server: &Arc<Server>,
    login: &ServerLogin,
    network: &NetworkId,
    deadline: Instant,
) -> Result<Line, SessionError> {
    let address = &login.address;
    let host = &*address.host;
    if address.protocol != Protocol::Ftp || address.protection != Protection::None {
        let text = "Multi Streams can’t upload over an encrypted connection yet. Nothing was sent.";
        return Err(no(ErrorKind::EncryptionRefused, text));
    }
    let (user, password) = credentials(login);
    // Before anything is sent.
    for command in [
        Command::User(user),
        Command::Pass(password.unwrap_or(ANYONE)),
    ] {
        if command.line(true).is_none() {
            return Err(lost(Lost::Unsendable, host));
        }
    }
    let asked = Instant::now();
    let may_try = || {
        let may = server.may_log_in(&login.password, asked, Instant::now());
        may.map_err(|barred| turned_away(barred, login))
    };
    may_try()?;

    let request = ConnectRequest {
        via: Via::Network(network),
        host,
        port: address.port,
        tls: None,
        send_buffer: None,
        deadline,
    };
    let conn = shared.connector.connect(request).await;
    let mut control = Control::new(conn.map_err(unreachable)?);
    // The deadline ends what takes too long.
    let limit = deadline.saturating_duration_since(asked);
    let failed = |error| lost(error, host);

    let hello = loop {
        let reply = control.read().await.map_err(failed)?;
        if !reply.is_first() {
            break reply;
        }
    };
    match hello.code {
        220 => {}
        // Some say "log in first" of too many connections. Nobody has tried to yet.
        400..=499 | 530 => return Err(crowded(host)),
        _ => return Err(strange(host, &hello)),
    }
    let greeting = software::greeting(&hello.text);
    let mut traits = Traits::new(&greeting, &hello.text);
    control.telnet = !traits.is_known();
    server.answered(&greeting);

    let mut sent_password = false;
    let inside = {
        let _turn = server.gate.lock().await;
        may_try()?;
        let mut reply = control
            .ask(Command::User(user), limit)
            .await
            .map_err(failed)?;
        if reply.code == 331 {
            let password = match password {
                Some(password) => password,
                None if user == ANYONE => ANYONE,
                None => {
                    let text = "This server needs a password.";
                    return Err(SessionError::Login(Error::new(
                        ErrorKind::LoginNeeded,
                        text,
                    )));
                }
            };
            sent_password = user != ANYONE;
            let command = Command::Pass(password);
            reply = control.ask(command, limit).await.map_err(failed)?;
        }
        match reply.code {
            200..=299 => server.enter(),
            332 => {
                let text =
                    format!("{host} asks for an account name, which Multi Streams can’t give.");
                return Err(no(ErrorKind::Other, text));
            }
            400..=429 | 431..=499 => return Err(crowded(host)),
            // Not in the standard, and still what some say to a wrong password.
            430 | 500..=599 => {
                let barred = server.was_refused(&login.password, Instant::now());
                return Err(turned_away(barred, login));
            }
            _ => {
                return Err(strange(
                    host,
                    &Reply {
                        text: String::new(),
                        ..reply
                    },
                ));
            }
        }
    };

    let features = control.ask(Command::Feat, limit).await.map_err(failed)?;
    if features.code == 421 {
        return Err(crowded(host));
    }
    let has = |name: &str| {
        let names = features
            .text
            .lines()
            .filter_map(|line| line.split_whitespace().next());
        features.is_ok() && names.into_iter().any(|own| own.eq_ignore_ascii_case(name))
    };
    traits.has_mlst = has("MLST");
    traits.has_mlsd = has("MLSD") || has("MLST") || traits.is_known();
    if has("UTF8") {
        // A refusal changes nothing.
        control.ask(Command::Utf8, limit).await.map_err(failed)?;
    }
    // Some versions of ftpsrv unpack programs of the console and have no FEAT that says so.
    if traits.is_ftpsrv() || has("SELF") {
        traits.is_plain = stop_unpacking(&mut control, limit).await.map_err(failed)?;
    }
    // Without it, files could be changed on the way.
    let binary = control.ask(Command::Binary, limit).await.map_err(failed)?;
    if !binary.is_ok() {
        return Err(match binary.code {
            421 => crowded(host),
            _ => SessionError::Final(Error::unexpected_reply(host).with_reply(&binary.text)),
        });
    }
    Ok(Line {
        control,
        greeting,
        traits,
        sent_password,
        rest_pending: false,
        rest_sent: false,
        asked_again: false,
        session: inside.session,
        inside: Some(inside),
    })
}

fn credentials(login: &ServerLogin) -> (&str, Option<&str>) {
    let user = match &*login.address.user {
        "" => ANYONE,
        user => user,
    };
    (
        user,
        login.password.as_ref().map(|password| password.reveal()),
    )
}

/// ftpsrv shows programs of the console as what is packed in them, with another size, until it is
/// told not to. Its command for that goes back and forth and says which it is now.
async fn stop_unpacking(control: &mut Control, limit: std::time::Duration) -> Result<bool, Lost> {
    for _ in 0..2 {
        let reply = control.ask(Command::UnpackSwitch, limit).await?;
        let text = reply.text.to_ascii_lowercase();
        if reply.is_ok() && text.contains("disabled") {
            return Ok(true);
        }
        if !reply.is_ok() || !text.contains("enabled") {
            return Ok(false);
        }
    }
    Ok(false)
}

fn turned_away(barred: Barred, login: &ServerLogin) -> SessionError {
    let host = &login.address.host;
    if barred.others_are_in {
        // It let someone in with the same login, so it may only be full. Many servers say the same
        // in both cases.
        return SessionError::Refused {
            error: Error::too_many_connections(host),
            retry_after: Some(barred.wait),
        };
    }
    SessionError::Login(
        match login.address.user.is_empty() && login.password.is_none() {
            true => Error::new(ErrorKind::LoginNeeded, "This server needs a login."),
            false => Error::login_refused(host),
        },
    )
}

fn strange(host: &str, reply: &Reply) -> SessionError {
    SessionError::WrongAnswer(Error::unexpected_reply(host).with_reply(&reply.text))
}
