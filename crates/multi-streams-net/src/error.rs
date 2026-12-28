//! Why a connection could not be opened.

use std::{fmt, io};

use multi_streams_types::error::{Error, ErrorKind};

/// Turn it into an [`Error`] to show or keep it. All but [`Self::NoRoute`] are connection errors
/// ([`Error::is_connection`]): the network may work again, so a download waits and retries. A
/// missing route won't get better by waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetError {
    /// The network isn't there, or has no address now.
    NotConnected,
    /// The network has no address of a family that `host` has.
    NoRoute {
        host: String,
    },
    /// The name could not be looked up. See [`Self::lookup`].
    Lookup(Error),
    /// See [`Self::connect`].
    Connect(Error),
    TimedOut(Stage),
    /// The proxy's settings can't work: no host, port 0, a password that can't be read here. The
    /// text is for the user.
    ProxySetting(String),
    /// An HTTP proxy wants another user name or password.
    ProxyAuthentication {
        proxy: String,
    },
    /// A SOCKS5 proxy does.
    SocksAuthentication {
        proxy: String,
    },
    /// An HTTP proxy said no, in these words.
    ProxyRejected(String),
    SocksRejected(String),
    /// The server's certificate is no good.
    Certificate(String),
    /// Anything else that went wrong with TLS.
    Tls(String),
}

/// What was going on when the time ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    Lookup,
    Connect,
    Proxy,
    Tls,
}

impl NetError {
    pub fn lookup(error: &io::Error) -> Self {
        Self::Lookup(Error::from_connection(error))
    }

    /// A socket that couldn't be tied down, bound or connected, or that broke during a handshake.
    pub fn connect(error: &io::Error) -> Self {
        Self::Connect(Error::from_connection(error))
    }
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConnected => f.write_str("The network is not connected"),
            Self::NoRoute { host } => {
                write!(
                    f,
                    "No selected network has an address compatible with {host}"
                )
            }
            Self::Lookup(error) | Self::Connect(error) => error.fmt(f),
            Self::TimedOut(Stage::Lookup) => {
                f.write_str("Could not resolve the download host in time")
            }
            Self::TimedOut(Stage::Connect) => f.write_str("Connection stalled: could not connect"),
            Self::TimedOut(Stage::Proxy) => {
                f.write_str("Connection stalled: proxy connection timed out")
            }
            Self::TimedOut(Stage::Tls) => {
                f.write_str("Connection stalled: TLS handshake timed out")
            }
            Self::ProxySetting(why) => f.write_str(why),
            Self::ProxyAuthentication { proxy } => {
                write!(f, "Proxy authentication required (HTTP 407) on {proxy}")
            }
            Self::SocksAuthentication { proxy } => {
                write!(f, "SOCKS5 authentication failed on {proxy}")
            }
            Self::ProxyRejected(answer) => write!(f, "Proxy CONNECT failed: {answer}"),
            Self::SocksRejected(answer) => write!(f, "SOCKS connection failed: {answer}"),
            Self::Certificate(why) | Self::Tls(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for NetError {}

impl From<NetError> for Error {
    fn from(error: NetError) -> Self {
        let kind = match &error {
            NetError::Lookup(inner) | NetError::Connect(inner) => return inner.clone(),
            NetError::NotConnected | NetError::ProxySetting(_) | NetError::Tls(_) => {
                ErrorKind::Connection
            }
            NetError::NoRoute { .. } => ErrorKind::NoRoute,
            NetError::TimedOut(Stage::Proxy) => ErrorKind::ProxyTimedOut,
            NetError::TimedOut(_) => ErrorKind::ConnectionTimedOut,
            NetError::ProxyAuthentication { .. } => ErrorKind::ProxyAuthentication,
            NetError::SocksAuthentication { .. } => ErrorKind::Socks5Authentication,
            NetError::ProxyRejected(_) => ErrorKind::ProxyConnectRejected,
            NetError::SocksRejected(_) => ErrorKind::SocksRejected,
            NetError::Certificate(_) => ErrorKind::Certificate,
        };
        Error::new(kind, error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_route_is_not_worth_waiting_for() {
        let text = || "x".to_owned();
        let io = io::Error::from(io::ErrorKind::ConnectionRefused);
        for error in [
            NetError::NotConnected,
            NetError::lookup(&io),
            NetError::connect(&io),
            NetError::TimedOut(Stage::Lookup),
            NetError::TimedOut(Stage::Connect),
            NetError::TimedOut(Stage::Proxy),
            NetError::TimedOut(Stage::Tls),
            NetError::ProxySetting(text()),
            NetError::ProxyAuthentication { proxy: text() },
            NetError::SocksAuthentication { proxy: text() },
            NetError::ProxyRejected(text()),
            NetError::SocksRejected(text()),
            NetError::Certificate(text()),
            NetError::Tls(text()),
        ] {
            assert!(Error::from(error.clone()).is_connection(), "{error:?}");
        }
        let error = Error::from(NetError::NoRoute { host: text() });
        assert_eq!(error.kind(), ErrorKind::NoRoute);
        assert!(!error.is_connection());
        assert!(error.user_text().ends_with("compatible with x"));
    }
}
