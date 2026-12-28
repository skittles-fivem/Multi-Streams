//! Opening a connection.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use rustls::client::{ClientSessionMemoryCache, ClientSessionStore};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::{NetError, ResetOnDrop};

/// Opens connections. Shared by every download, and used from worker threads, inside a runtime.
///
/// Keeps no connections: each call opens a new one, which is the caller's alone.
pub trait Connector: Send + Sync {
    /// Opens a connection over that network and its proxy, or fails. Never over another.
    ///
    /// Looks the network's addresses and proxy up anew each time. Several addresses of the server
    /// are raced; the first to finish TLS too wins. Dropping the future closes every socket it had
    /// opened. An error never holds a password.
    fn connect<'a>(&'a self, request: ConnectRequest<'a>) -> BoxFuture<'a, Result<Conn, NetError>>;

    /// Which of `networks` have an address that can reach some address of `host`, in the order
    /// given. For a download about to start, so that it begins only on those. Connects to nothing.
    ///
    /// [`NetError::NoRoute`] if none has, and any other error if the name can't be looked up.
    fn compatible<'a>(
        &'a self,
        host: &'a str,
        networks: &'a [NetworkId],
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Vec<NetworkId>, NetError>>;
}

/// Which way a connection goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via<'a> {
    /// Over this network and through its proxy. Everything a download fetches.
    Network(&'a NetworkId),
    /// The way the system picks, without a proxy. Only for checking a link, before any network has
    /// been chosen.
    System,
}

#[derive(Debug, Clone, Copy)]
pub struct ConnectRequest<'a> {
    pub via: Via<'a>,
    /// A name or an address, an IPv6 one without its brackets. It is looked up by the system, or
    /// by the proxy if there is one.
    pub host: &'a str,
    pub port: u16,
    /// `None` for a connection in the clear.
    pub tls: Option<TlsRequest<'a>>,
    /// The most bytes the system takes to send before the server has them. `None` for what it
    /// thinks best; an upload wants few, so that what was sent and what arrived stay close.
    pub send_buffer: Option<u32>,
    /// For all of it: looking the name up, connecting, the proxy and TLS.
    pub deadline: Instant,
}

/// How to encrypt a connection. Certificates are always checked, by Windows.
#[derive(Debug, Clone, Copy)]
pub struct TlsRequest<'a> {
    /// The name the certificate must be for. Most often the host connected to; not for a second
    /// connection to another address, as FTP makes.
    pub name: &'a str,
    pub alpn: Alpn,
    /// Which earlier connections it may go on from. `None` for those all web links share.
    pub sessions: Option<&'a TlsSessions>,
}

impl<'a> TlsRequest<'a> {
    /// For a web link.
    pub const fn http(name: &'a str) -> Self {
        Self {
            name,
            alpn: Alpn::Http11,
            sessions: None,
        }
    }
}

/// What the client offers to speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alpn {
    /// HTTP/1.1 and nothing else, as HTTP/2 would put several streams on one connection. A server
    /// that picks anything else is an error.
    Http11,
    /// Nothing, for FTPS.
    None,
}

/// TLS sessions kept apart from all others. FTPS servers want a data connection to go on from its
/// own control connection.
#[derive(Debug, Clone)]
pub struct TlsSessions(Arc<dyn ClientSessionStore>);

impl TlsSessions {
    pub fn store(&self) -> Arc<dyn ClientSessionStore> {
        self.0.clone()
    }
}

impl Default for TlsSessions {
    fn default() -> Self {
        Self(Arc::new(ClientSessionMemoryCache::new(8)))
    }
}

/// What a [`Conn`] reads and writes.
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// An open connection, past the proxy and TLS. Dropping it closes it.
pub struct Conn {
    pub stream: Box<dyn Stream>,
    pub info: ConnInfo,
    /// How it is to end when `stream` is dropped, TLS or a proxy around it or not. An upload that
    /// stops partway may want it to be an error for the server.
    pub reset: ResetOnDrop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnInfo {
    /// `None` for [`Via::System`].
    pub network: Option<NetworkId>,
    pub local: SocketAddr,
    /// The proxy's address if there is one.
    pub remote: SocketAddr,
    pub through_proxy: bool,
    /// The interface index the socket is tied to, read back from it. `None` if it goes the
    /// system's way, or to this computer itself, or if this PC can't tie sockets down.
    pub pinned: Option<u32>,
}
