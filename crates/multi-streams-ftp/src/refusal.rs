//! What a server's "no" means. No code gets past this crate.
//!
//! Codes alone mislead. ftpsrv answers everything with 550 and the system's own words, a broken
//! connection as well as a full disk. etaHEN says 451 when it can't write, most often because the
//! disk is full, and 452, "no space", when it only couldn't receive.

use multi_streams_transfer::session::SessionError;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::remote::RemotePath;

use crate::reply::Reply;
use crate::software::Traits;

/// When it was said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum At {
    /// To a command.
    Command,
    /// To a command that begins to read a file which is there.
    Read,
    /// After a file's bytes had begun to go out.
    Writing,
}

pub(crate) struct Refusal<'a> {
    pub host: &'a str,
    pub traits: &'a Traits,
    /// What it was about.
    pub path: &'a RemotePath,
    pub at: At,
}

/// The connection is gone, or it can't be told any more what an answer belongs to.
pub(crate) fn broken(what: impl Into<String>) -> SessionError {
    SessionError::Connection(Error::new(ErrorKind::ConnectionInterrupted, what))
}

pub(crate) fn silent(what: impl Into<String>) -> SessionError {
    SessionError::Connection(Error::new(ErrorKind::ConnectionTimedOut, what))
}

/// Not worth waiting for, in these words.
pub(crate) fn no(kind: ErrorKind, text: impl Into<String>) -> SessionError {
    SessionError::Final(Error::new(kind, text))
}

pub(crate) fn crowded(host: &str) -> SessionError {
    SessionError::Refused {
        error: Error::too_many_connections(host),
        retry_after: None,
    }
}

fn has(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| text.contains(word))
}

/// Whether it says in so many words that it takes no upload up again. ProFTPD does, in two ways.
pub(crate) fn forbids_resume(reply: &Reply) -> bool {
    let text = reply.text.to_ascii_lowercase();
    has(
        &text,
        &["restart not permitted", "overwrite permission denied"],
    )
}

impl Refusal<'_> {
    pub fn meaning(&self, reply: &Reply) -> SessionError {
        let text = reply.text.to_ascii_lowercase();
        let has = |words: &[&str]| has(&text, words);
        let host = self.host;
        let folder = self.path.parent().unwrap_or_default();
        let denied = || Error::remote_denied(host, &folder);
        let said = |error: Error| error.with_reply(&reply.text);

        // First whatever only speaks of a connection.
        let etahen_got_nothing = self.traits.is_etahen() && reply.code == 452;
        let is_cut = has(&[
            "reset by peer",
            "broken pipe",
            "timed out",
            "connection abort",
            "bad file descriptor",
        ]);
        if matches!(reply.code, 421 | 425 | 426) || is_cut || etahen_got_nothing {
            return broken(format!(
                "{host} says that the connection broke: {}",
                reply.code
            ));
        }
        let is_full = has(&[
            "no space",
            "insufficient storage",
            "disc quota",
            "disk quota",
            "disk full",
            "quota exceeded",
        ]);
        if is_full || matches!(reply.code, 452 | 552) {
            return SessionError::Final(Error::remote_full(host));
        }
        if self.traits.is_etahen() && reply.code == 451 {
            return match self.at {
                At::Writing => no(
                    ErrorKind::RemoteFull,
                    format!("{host} couldn’t write the file. Most likely its drive is full."),
                ),
                At::Read => SessionError::Final(denied()),
                At::Command => SessionError::Busy {
                    error: said(denied()),
                    retry_after: None,
                },
            };
        }
        if has(&["file too large"]) {
            let text = "This drive may not take files over 4 GB.";
            return no(ErrorKind::RemoteDenied, text);
        }
        if matches!(reply.code, 530 | 332) {
            // In the middle of a session, so whatever the login was, it no longer holds.
            return SessionError::Login(Error::login_refused(host));
        }
        if has(&["is a directory"]) {
            let name = self.path.name();
            let error = name.map_or_else(denied, Error::remote_exists);
            return SessionError::Final(error);
        }
        if has(&[
            "no such file",
            "no such directory",
            "not found",
            "not a directory",
        ]) {
            let text = format!("{} isn’t on {host}.", self.path);
            return no(ErrorKind::RemoteNotFound, text);
        }
        if has(&["input/output error"]) || reply.code < 500 {
            return SessionError::Busy {
                error: said(Error::other(format!("{host} can’t do this right now."))),
                retry_after: None,
            };
        }
        if matches!(reply.code, 500 | 502 | 504) {
            return SessionError::Final(said(Error::unexpected_reply(host)));
        }
        SessionError::Final(said(denied()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::software::greeting;

    const FTPSRV: &str = "Welcome to ftpsrv.elf running on pid 1";
    const ETAHEN: &str = "FTP server 1.0A for PS5 by LM.";

    fn meaning(server: &str, at: At, code: u16, text: &str) -> SessionError {
        let refusal = Refusal {
            host: "PS5",
            traits: &Traits::new(&greeting(server), server),
            path: &RemotePath::parse("/data/a").unwrap(),
            at,
        };
        refusal.meaning(&Reply {
            code,
            text: text.into(),
        })
    }

    #[test]
    fn a_misleading_code_is_not_taken_at_its_word() {
        use ErrorKind::*;
        let finals = [
            (
                FTPSRV,
                At::Writing,
                550,
                "No space left on device",
                RemoteFull,
            ),
            (FTPSRV, At::Command, 550, "Permission denied", RemoteDenied),
            (
                FTPSRV,
                At::Command,
                550,
                "Read-only file system",
                RemoteDenied,
            ),
            (FTPSRV, At::Writing, 550, "File too large", RemoteDenied),
            (
                FTPSRV,
                At::Command,
                550,
                "No such file or directory",
                RemoteNotFound,
            ),
            (FTPSRV, At::Command, 550, "Is a directory", RemoteExists),
            (
                FTPSRV,
                At::Command,
                502,
                "Command not recognized",
                UnexpectedReply,
            ),
            (
                ETAHEN,
                At::Writing,
                451,
                "Local error in processing.",
                RemoteFull,
            ),
            (
                ETAHEN,
                At::Read,
                451,
                "Local error in processing.",
                RemoteDenied,
            ),
            (ETAHEN, At::Command, 550, "File unavailable.", RemoteDenied),
            ("x", At::Writing, 452, "", RemoteFull),
            ("x", At::Writing, 552, "", RemoteFull),
            ("x", At::Command, 553, "", RemoteDenied),
        ];
        for (server, at, code, text, kind) in finals {
            match meaning(server, at, code, text) {
                SessionError::Final(error) => assert_eq!(error.kind(), kind, "{code} {text}"),
                other => panic!("{code} {text}: {other:?}"),
            }
        }
        let broken = [
            (FTPSRV, 550, "Connection reset by peer"),
            (FTPSRV, 550, "Broken pipe"),
            (ETAHEN, 426, "Connection closed; transfer aborted."),
            (ETAHEN, 452, "Insufficient storage space in system."),
            ("x", 425, "Can't open data connection."),
            ("x", 421, "Timeout"),
        ];
        for (server, code, text) in broken {
            let error = meaning(server, At::Writing, code, text);
            assert!(matches!(error, SessionError::Connection(_)), "{error:?}");
        }
        for (code, text) in [(550, "Input/output error"), (451, "Try later"), (450, "")] {
            let error = meaning("x", At::Writing, code, text);
            assert!(matches!(error, SessionError::Busy { .. }), "{error:?}");
        }
        let error = meaning("x", At::Command, 530, "Please log in");
        assert!(matches!(error, SessionError::Login(_)));
    }

    #[test]
    fn a_servers_words_are_shown_harmless_and_short() {
        let text = format!("a\u{7}{}", "x".repeat(1000));
        let error = meaning("x", At::Command, 550, &text).into_error();
        assert!(
            error
                .user_text()
                .contains("PS5 doesn’t allow this in /data.")
        );
        assert!(error.user_text().contains("The server said: a x"));
        assert!(error.user_text().chars().count() < 300);
    }
}
