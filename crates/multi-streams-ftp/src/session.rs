//! A session with one server: a control connection that is logged in, and one data connection at a
//! time beside it. What it does with files is in `files`, and with folders in `folders`.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use multi_streams_net::{Conn, ConnectRequest, Connector, Limits, NetError, Via};
use multi_streams_transfer::remote::{RemoteSession, Remotes};
use multi_streams_transfer::session::SessionError;
use multi_streams_transfer::upload::UploadTimings;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::remote::{RemotePath, ServerAddress, ServerLogin};
use multi_streams_types::upload::DataPorts;
use tokio::time::{sleep, timeout, timeout_at};

use crate::command::Command;
use crate::control::Lost;
use crate::folders::Seen;
use crate::line::{self, Line};
use crate::memory::{Server, Servers};
use crate::refusal::{At, Refusal, broken, no, silent};
use crate::reply::{Reply, extended_port, passive_port};
use crate::software::Traits;

/// How long a goodbye may take.
const GOODBYE: Duration = Duration::from_secs(1);
/// How long to wait for the end of a read that was stopped early.
const STOPPED: Duration = Duration::from_secs(5);

/// What every session of one upload shares.
pub(crate) struct Shared {
    pub connector: Arc<dyn Connector>,
    pub limits: Arc<dyn Limits>,
    pub timings: UploadTimings,
    pub servers: Arc<Servers>,
}

/// The app's [`Remotes`]: one for each upload, and one for each call of [`Ftp`](crate::Ftp).
pub struct FtpRemotes {
    shared: Arc<Shared>,
    login: Mutex<ServerLogin>,
}

impl FtpRemotes {
    pub fn new(
        connector: Arc<dyn Connector>,
        limits: Arc<dyn Limits>,
        timings: UploadTimings,
        login: ServerLogin,
    ) -> Self {
        let shared = Shared {
            connector,
            limits,
            timings,
            servers: Arc::default(),
        };
        Self::with(Arc::new(shared), login)
    }

    /// With the memory of servers that others use too.
    pub(crate) fn with(shared: Arc<Shared>, login: ServerLogin) -> Self {
        Self {
            shared,
            login: Mutex::new(login),
        }
    }

    fn login(&self) -> MutexGuard<'_, ServerLogin> {
        self.login.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) async fn session(
        &self,
        network: &NetworkId,
        deadline: Instant,
    ) -> Result<FtpSession, SessionError> {
        let login = self.login().clone();
        let server = self.shared.servers.of(&login.address);
        let line = line::open(&self.shared, &server, &login, network, deadline).await?;
        Ok(FtpSession {
            shared: self.shared.clone(),
            server,
            login,
            network: network.clone(),
            line,
            writer: Writer::Gone,
            data: None,
            is_spent: false,
            is_stale: false,
            is_mute: false,
            readable: None,
            seen: None,
        })
    }
}

impl Remotes for FtpRemotes {
    fn open<'a>(
        &'a self,
        network: &'a NetworkId,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Box<dyn RemoteSession>, SessionError>> {
        Box::pin(async move {
            let session = self.session(network, deadline).await?;
            Ok(Box::new(session) as Box<dyn RemoteSession>)
        })
    }

    fn use_login(&self, login: ServerLogin) {
        *self.login() = login;
    }
}

/// What the server may still be doing with the last file that was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Writer {
    /// Nothing, or nothing was ever written.
    Gone,
    /// It gave its last word on it. ftpsrv does so before it cuts the file, so only an answer to
    /// another command shows that it is through.
    LastWord(DataPorts),
    /// It hasn't.
    Open {
        ports: DataPorts,
        /// All was sent and the connection closed in good order.
        is_finished: bool,
        /// What it still has goes to the end of the file, wherever that is by then.
        appends: bool,
    },
}

pub(crate) struct FtpSession {
    pub(crate) shared: Arc<Shared>,
    pub(crate) server: Arc<Server>,
    login: ServerLogin,
    pub(crate) network: NetworkId,
    pub(crate) line: Line,
    pub(crate) writer: Writer,
    /// The data connection of a write that went silent. It is kept until [`settle`], as only once
    /// the network is back can the server be told that it is over.
    ///
    /// [`settle`]: multi_streams_transfer::remote::RemoteFile::settle
    pub(crate) data: Option<Conn>,
    /// An error, or a future that was dropped halfway, has left it in no state to go on.
    pub(crate) is_spent: bool,
    /// The control connection may have answers under way that belong to nothing any more. The next
    /// command needs a new one.
    is_stale: bool,
    /// A last word that may still come was not waited for.
    pub(crate) is_mute: bool,
    /// The last file that etaHEN was seen not to unpack.
    pub(crate) readable: Option<RemotePath>,
    /// The folder that was listed last to look for a name.
    pub(crate) seen: Option<Seen>,
}

impl FtpSession {
    pub(crate) fn host(&self) -> &str {
        &self.login.address.host
    }

    pub(crate) fn address(&self) -> &ServerAddress {
        &self.login.address
    }

    pub(crate) fn traits(&self) -> &Traits {
        &self.line.traits
    }

    /// Nobody asked for a password that was a real one.
    pub(crate) fn is_open_to_all(&self) -> bool {
        !self.line.sent_password
    }

    /// To be called before anything is done. Until [`Self::end`] it counts as spent, so that it is
    /// if the future is dropped.
    pub(crate) fn begin(&mut self) -> Result<(), SessionError> {
        if self.is_spent {
            return Err(broken("This session with the server is over"));
        }
        self.is_spent = true;
        Ok(())
    }

    pub(crate) fn end<T>(&mut self, result: Result<T, SessionError>) -> Result<T, SessionError> {
        let is_fine = matches!(result, Ok(_) | Err(SessionError::Final(_)));
        self.is_spent = !is_fine || self.is_mute || (self.line.control.is_lost() && !self.is_stale);
        if self.is_spent {
            self.line.leave();
        }
        result
    }

    pub(crate) fn refused(&self, reply: &Reply, path: &RemotePath, at: At) -> SessionError {
        let refusal = Refusal {
            host: self.host(),
            traits: self.traits(),
            path,
            at,
        };
        refusal.meaning(reply)
    }

    /// Sends a command, and gives the last answer to it.
    pub(crate) async fn ask(&mut self, command: Command<'_>) -> Result<Reply, SessionError> {
        self.renew().await?;
        let limit = self.shared.timings.stall;
        let control = &mut self.line.control;
        let mut answer = control.ask(command, limit).await;
        while answer.as_ref().is_ok_and(Reply::is_first) {
            answer = control.read_within(limit).await;
        }
        let reply = answer.map_err(|lost| self.lost(lost))?;
        if reply.code == 421 {
            return Err(broken(format!("{} closed the connection", self.host())));
        }
        if let Writer::LastWord(_) = self.writer {
            self.writer = Writer::Gone;
        }
        Ok(reply)
    }

    pub(crate) fn lost(&self, lost: Lost) -> SessionError {
        line::lost(lost, self.host())
    }

    /// Opens the control connection anew if it has to be.
    pub(crate) async fn renew(&mut self) -> Result<(), SessionError> {
        if !self.is_stale {
            return Ok(());
        }
        let deadline = Instant::now() + self.shared.timings.connect;
        // Out first: some servers let nobody in twice.
        self.line.leave();
        let line = line::open(
            &self.shared,
            &self.server,
            &self.login,
            &self.network,
            deadline,
        )
        .await?;
        let was = &self.line.greeting;
        if (&line.greeting.software, line.greeting.pid) != (&was.software, was.pid) {
            // Whoever has this session believes in the server it was opened with.
            return Err(broken(format!("{} was started again", self.host())));
        }
        self.line = line;
        self.is_stale = false;
        Ok(())
    }

    /// The next command goes over a new control connection.
    pub(crate) fn make_stale(&mut self) {
        self.is_stale = true;
    }

    pub(crate) fn check_path(&self, path: &RemotePath) -> Result<(), SessionError> {
        if path.to_bytes().len() > self.traits().longest_path() {
            let text = format!(
                "{} can’t take a path this long. Choose a shorter name.",
                self.host()
            );
            return Err(no(ErrorKind::RemoteDenied, text));
        }
        Ok(())
    }

    // --- data connections ------------------------------------------------------------------------

    /// A data connection for the next command, over the same network and proxy, and to the same
    /// machine. It is reset when it is dropped, unless told otherwise. With it, the port it leads to.
    pub(crate) async fn open_data(
        &mut self,
        send_buffer: Option<u32>,
    ) -> Result<(Conn, DataPorts), SessionError> {
        self.renew().await?;
        let is_v6 = {
            let info = &self.line.control.conn().info;
            !info.through_proxy && info.remote.is_ipv6()
        };
        // Those of a PS5 don't know EPSV.
        let may_extend = !self.traits().is_known() && self.server.extended_passive() != Some(false);
        let mut failed = None;
        if may_extend || is_v6 {
            let reply = self.ask(Command::Epsv).await?;
            let port = Some(&reply).filter(|reply| reply.code == 229);
            if let Some(port) = port.and_then(|reply| extended_port(&reply.text)) {
                match self.dial(port, send_buffer).await {
                    Ok(opened) => {
                        self.server.set_extended_passive(true);
                        return Ok(opened);
                    }
                    Err(error) => failed = Some(error),
                }
            }
            if is_v6 {
                let error = Error::unexpected_reply(self.host()).with_reply(&reply.text);
                return Err(failed.unwrap_or(SessionError::Final(error)));
            }
        }
        let reply = self.ask(Command::Pasv).await?;
        if reply.code != 227 {
            return Err(failed.unwrap_or(self.refused(&reply, &RemotePath::ROOT, At::Command)));
        }
        let port = passive_port(&reply.text).ok_or_else(|| {
            SessionError::WrongAnswer(Error::unexpected_reply(self.host()).with_reply(&reply.text))
        })?;
        let opened = self.dial(port, send_buffer).await?;
        if may_extend {
            self.server.set_extended_passive(false);
        }
        Ok(opened)
    }

    async fn dial(
        &mut self,
        port: u16,
        send_buffer: Option<u32>,
    ) -> Result<(Conn, DataPorts), SessionError> {
        let info = &self.line.control.conn().info;
        // Never to an address the server names: that could be anyone's. A proxy looks the name up
        // itself, so it is given the same one again.
        let address = info.remote.ip().to_string();
        let host = if info.through_proxy {
            self.host()
        } else {
            &address
        };
        let request = ConnectRequest {
            via: Via::Network(&self.network),
            host,
            port,
            tls: None,
            send_buffer,
            deadline: Instant::now() + self.shared.timings.connect,
        };
        let connected = self.shared.connector.connect(request).await;
        let conn = connected.map_err(|error| match error {
            // It let the control connection through, so it is the port it doesn't like.
            NetError::ProxyRejected(why) | NetError::SocksRejected(why) => {
                SessionError::NoRoute(Error::new(ErrorKind::ProxyPortBlocked, why))
            }
            error => line::unreachable(error),
        })?;
        conn.reset.set(true);
        let ports = DataPorts {
            local: conn.info.local.port(),
            remote: port,
        };
        Ok((conn, ports))
    }

    /// Books what came in or goes out and is nobody else's to count, and waits as the limits say.
    pub(crate) async fn book(&mut self, bytes: u64) {
        book(&*self.shared.limits, &self.network, bytes).await;
    }

    /// After a data connection was closed before all had come: makes sure that no late answer is
    /// taken for that to the next command.
    pub(crate) async fn stopped_early(&mut self) {
        let control = &mut self.line.control;
        let over = async {
            control.read_final().await.is_ok()
                && matches!(control.ask(Command::Noop, STOPPED).await, Ok(reply) if reply.code == 200)
        };
        if !matches!(timeout(STOPPED, over).await, Ok(true)) {
            self.make_stale();
        }
    }

    // --- the old writer --------------------------------------------------------------------------

    /// Whether the last file written is over for the server too.
    pub(crate) async fn settle_until(&mut self, deadline: Instant) -> Option<DataPorts> {
        let (ports, is_harmless) = match self.writer {
            Writer::Gone => return None,
            Writer::LastWord(ports) => (ports, true),
            Writer::Open {
                ports,
                is_finished,
                appends,
            } => {
                if !is_finished {
                    // Now that the network may be back: this tells the server that it is over.
                    self.data = None;
                }
                (ports, !appends)
            }
        };
        // etaHEN never cuts a file at the end. All that an old one can still do is to store what it
        // had received, the same bytes in the same place. So nothing needs to be proven there, and it
        // only gets a moment for that.
        let is_harmless = is_harmless && self.traits().is_etahen();
        let deadline = match is_harmless {
            true => deadline.min(Instant::now() + self.shared.timings.settle),
            false => deadline,
        };
        let is_proven = timeout_at(deadline.into(), self.prove_gone()).await;
        self.data = None;
        if is_proven.unwrap_or(false) || is_harmless {
            self.writer = Writer::Gone;
            return None;
        }
        // Answers may still be under way that no other command should get.
        self.is_spent = true;
        self.line.leave();
        Some(ports)
    }

    async fn prove_gone(&mut self) -> bool {
        // ftpsrv closes the control connection itself only after the command has ended (srv.c:240).
        // A proxy in between may do so for reasons of its own.
        let ends_in_order =
            self.traits().is_ftpsrv() && !self.line.control.conn().info.through_proxy;
        let control = &mut self.line.control;
        if let Writer::Open { ports, .. } = self.writer {
            match control.read_final().await {
                Ok(_) => self.writer = Writer::LastWord(ports),
                Err(lost) => return lost == Lost::Ended && ends_in_order,
            }
        }
        // Its last word comes before it cuts the file. It does one thing after the other, so an
        // answer to another command shows that the cut is over too.
        if !self.line.asked_again {
            let limit = self.shared.timings.stall;
            if control.send(Command::Noop, limit).await.is_err() {
                return false;
            }
            self.line.asked_again = true;
        }
        loop {
            match control.read_final().await {
                Ok(reply) if reply.code == 200 => return true,
                // Some have two last words.
                Ok(_) => {}
                Err(lost) => return lost == Lost::Ended && ends_in_order,
            }
        }
    }
}

impl RemoteSession for FtpSession {
    fn close(mut self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            if !self.is_spent && !self.is_stale {
                let _ = self.line.control.ask(Command::Quit, GOODBYE).await;
            }
        })
    }
}

/// Counts bytes for the limits, and waits for as long as they say.
pub(crate) async fn book(limits: &dyn Limits, network: &NetworkId, bytes: u64) {
    let mut wait = limits.take(network, bytes);
    while !wait.is_zero() {
        sleep(wait.min(Duration::from_secs(1))).await;
        wait = limits.take(network, 0);
    }
}

/// `work`, or an error once it takes longer than a server may.
pub(crate) async fn within<T>(
    limit: Duration,
    host: &str,
    work: impl Future<Output = std::io::Result<T>>,
) -> Result<T, SessionError> {
    match timeout(limit, work).await {
        Ok(done) => done.map_err(|error| SessionError::Connection(Error::from_connection(&error))),
        Err(_) => Err(silent(format!("{host} stopped answering"))),
    }
}
