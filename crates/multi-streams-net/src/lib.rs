//! Networks: which there are, connections that stay on the one they were given, proxies, TLS and
//! limits.
//!
//! The rule everything here serves: a connection uses the network and the proxy it was asked for,
//! or fails. It never quietly takes another way.
//!
//! The rest of the app knows the traits [`NetworkSource`], [`Connector`] and [`Limits`]. The
//! feature `fakes`, for tests, has a stand-in for each.

#[cfg(not(windows))]
compile_error!("multi-streams-net ties sockets to Windows adapters");

mod adapters;
mod certificates;
mod changes;
mod connect;
mod dns;
mod error;
#[cfg(any(test, feature = "fakes"))]
pub mod fakes;
mod limits;
mod monitor;
mod pinned;
mod proxies;
mod proxy;
mod reset;
mod routes;
mod source;
#[allow(unsafe_code)]
mod sys;
mod tls;

pub use changes::{ChangeSender, ChangeStream};
pub use connect::{
    Alpn, Conn, ConnInfo, ConnectRequest, Connector, Stream, TlsRequest, TlsSessions, Via,
};
pub use error::{NetError, Stage};
pub use limits::{ByteLimits, Limits};
pub use monitor::Monitor;
pub use pinned::{NetTimings, PinnedConnector};
pub use proxies::ProxyTable;
pub use reset::ResetOnDrop;
pub use source::{NetworkSource, SystemNetworks};
