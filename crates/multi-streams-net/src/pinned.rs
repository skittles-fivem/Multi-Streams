//! Connections tied to one Windows adapter.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::os::windows::io::AsSocket;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use multi_streams_types::error::Error;
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::ProxyType;
use tokio::net::{TcpSocket, TcpStream};
use tokio::task::spawn_blocking;
use tokio::time::{timeout, timeout_at};

use crate::adapters::{self, Local};
use crate::dns::Resolver;
use crate::proxy::Proxy;
use crate::reset::Ending;
use crate::routes::{self, Route};
use crate::sys;
use crate::tls::{Handshake, Tls};
use crate::{Conn, ConnInfo, ConnectRequest, Connector, NetError, ProxyTable, Stage, Stream, Via};

/// The app's [`Connector`]. Ties each socket to its network before it connects, and reads back that
/// it is.
pub struct PinnedConnector {
    proxies: Arc<ProxyTable>,
    timings: NetTimings,
    can_pin: bool,
    find: FindNetwork,
    names: Resolver,
    tls: Tls,
    /// The way that last worked. Only in memory.
    last_good: Mutex<HashMap<Destination, Route>>,
}

/// Gives a network as it is now. It blocks.
type FindNetwork = Arc<dyn Fn(&NetworkId) -> io::Result<Option<Local>> + Send + Sync>;

/// From a network (`None` for the system's way) to a host and port.
type Destination = (Option<NetworkId>, String, u16);

/// More than anyone downloads from at once. Past it they are all forgotten, which costs little.
const MOST_REMEMBERED: usize = 1000;

/// Those that aren't the caller's to set.
#[derive(Debug, Clone, Copy)]
pub struct NetTimings {
    /// How long one address of a server may take before the next is tried beside it.
    pub next_address: Duration,
    /// How long a proxy may be silent.
    pub proxy_silence: Duration,
}

impl Default for NetTimings {
    fn default() -> Self {
        Self {
            next_address: Duration::from_millis(250),
            proxy_silence: Duration::from_secs(15),
        }
    }
}

impl PinnedConnector {
    /// Finds out, once, whether this PC can tie a socket down. If it can't, connections only use
    /// their network's address and the system picks the way: [`Self::can_pin`] says so, for the
    /// window to tell. If it can, one that couldn't be tied down fails.
    pub fn new(proxies: Arc<ProxyTable>, timings: NetTimings) -> Result<Self, NetError> {
        Ok(Self {
            proxies,
            timings,
            can_pin: can_pin_here(),
            find: Arc::new(adapters::local),
            names: Resolver::system(),
            tls: Tls::system()?,
            last_good: Mutex::default(),
        })
    }

    pub fn can_pin(&self) -> bool {
        self.can_pin
    }

    async fn open(&self, request: ConnectRequest<'_>) -> Result<Conn, NetError> {
        let network = match request.via {
            Via::Network(network) => Some(network),
            Via::System => None,
        };
        // Asked for each connection, and from here on there is no way past a proxy.
        let proxy = match network.and_then(|network| self.proxies.get(network)) {
            Some(proxy) => Some(Proxy::new(&proxy)?),
            None => None,
        };
        let tls = request.tls.map(|tls| self.tls.prepare(tls)).transpose()?;
        match proxy {
            None => self.open_directly(network, &request, tls).await,
            Some(proxy) => self.open_through(network, &proxy, &request, tls).await,
        }
    }

    async fn open_directly(
        &self,
        network: Option<&NetworkId>,
        request: &ConnectRequest<'_>,
        tls: Option<Handshake>,
    ) -> Result<Conn, NetError> {
        let (host, port, deadline) = (request.host, request.port, request.deadline);
        let send_buffer = request.send_buffer;
        let looked_up = self.names.resolve(network, host, port);
        let remotes = by(deadline, Stage::Lookup, looked_up).await?;
        let connected = async {
            let routes = match network {
                None => remotes.into_iter().map(Route::system).collect(),
                Some(network) => {
                    let local = self.find(network).await?;
                    routes::from(&local, &remotes, self.can_pin)
                }
            };
            if routes.is_empty() {
                let host = host.to_owned();
                return Err(NetError::NoRoute { host });
            }
            let attempt = |route| {
                let tls = tls.clone();
                async move {
                    let (stream, info) = dial(network, route, send_buffer).await?;
                    let (stream, reset) = Ending::new(stream);
                    Ok((encrypt(Box::new(stream), tls).await?, info, reset))
                }
            };
            self.race(network, host, port, routes, attempt).await
        };
        let (stream, info, reset) = by(deadline, Stage::Connect, connected).await?;
        Ok(Conn {
            stream,
            info,
            reset,
        })
    }

    async fn open_through(
        &self,
        network: Option<&NetworkId>,
        proxy: &Proxy,
        request: &ConnectRequest<'_>,
        tls: Option<Handshake>,
    ) -> Result<Conn, NetError> {
        let silence = self.timings.proxy_silence;
        let send_buffer = request.send_buffer;
        let own_tls = match proxy.kind {
            ProxyType::Https => Some(self.tls.prepare_proxy(&proxy.host)?),
            _ => None,
        };
        let tunnelled = async {
            let looked_up = self.names.resolve(network, &proxy.host, proxy.port);
            let remotes = looked_up.await?;
            let routes = match network {
                None => remotes.into_iter().map(Route::system).collect(),
                Some(network) => {
                    let local = self.find(network).await?;
                    routes::from(&local, &remotes, self.can_pin)
                }
            };
            if routes.is_empty() {
                // Not `NoRoute`: the server isn't what can't be reached.
                let why = "no address of this network can reach the proxy";
                let error = io::Error::other(format!("{why} {}", proxy.name()));
                return Err(NetError::connect(&error));
            }
            let attempt = |route| {
                let tls = own_tls.clone();
                async move {
                    let silent = |_| NetError::TimedOut(Stage::Proxy);
                    let dialled = timeout(silence, dial(network, route, send_buffer));
                    let (stream, info) = dialled.await.map_err(silent)??;
                    let (stream, reset) = Ending::new(stream);
                    let encrypted = timeout(silence, encrypt(Box::new(stream), tls));
                    Ok((encrypted.await.map_err(silent)??, info, reset))
                }
            };
            let raced = self.race(network, &proxy.host, proxy.port, routes, attempt);
            let (mut stream, info, reset) = raced.await?;
            proxy
                .open_tunnel(&mut stream, request.host, request.port, silence)
                .await?;
            Ok((stream, info, reset))
        };
        let (stream, info, reset) = by(request.deadline, Stage::Proxy, tunnelled).await?;
        let stream = by(request.deadline, Stage::Tls, encrypt(stream, tls)).await?;
        let info = ConnInfo {
            through_proxy: true,
            ..info
        };
        Ok(Conn {
            stream,
            info,
            reset,
        })
    }

    /// Races the routes, from the one that worked last, and remembers the one that won.
    async fn race<T, F: Future<Output = Result<T, NetError>>>(
        &self,
        network: Option<&NetworkId>,
        host: &str,
        port: u16,
        routes: Vec<Route>,
        attempt: impl Fn(Route) -> F,
    ) -> Result<T, NetError> {
        let destination = (network.cloned(), host.to_owned(), port);
        let last = self.last_good().get(&destination).copied();
        let failed = |route| {
            let mut last_good = self.last_good();
            if last_good
                .get(&destination)
                .is_some_and(|last| last.same_ends(&route))
            {
                last_good.remove(&destination);
            }
        };
        let routes = routes::in_order(routes, last);
        let next_after = self.timings.next_address;
        let (route, won) = routes::race(routes, next_after, attempt, failed).await?;
        let mut last_good = self.last_good();
        if last_good.len() >= MOST_REMEMBERED && !last_good.contains_key(&destination) {
            last_good.clear();
        }
        last_good.insert(destination, route);
        Ok(won)
    }

    fn last_good(&self) -> MutexGuard<'_, HashMap<Destination, Route>> {
        self.last_good
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn find(&self, network: &NetworkId) -> Result<Local, NetError> {
        let (find, network) = (self.find.clone(), network.clone());
        let found = spawn_blocking(move || find(&network)).await;
        found
            .map_err(io::Error::other)
            .flatten()
            .map_err(|error| NetError::connect(&error))?
            .ok_or(NetError::NotConnected)
    }

    async fn find_compatible(
        &self,
        host: &str,
        networks: &[NetworkId],
        deadline: Instant,
    ) -> Result<Vec<NetworkId>, NetError> {
        let mut remotes = None;
        let mut unknown = None;
        let mut found = Vec::new();
        for network in networks {
            let local = match by(deadline, Stage::Connect, self.find(network)).await {
                Ok(local) => local,
                Err(NetError::NotConnected) => continue,
                Err(error) => return Err(error),
            };
            // Behind a proxy, what the server's addresses are is the proxy's business.
            if self.proxies.get(network).is_none() {
                let remotes = match &remotes {
                    Some(remotes) => remotes,
                    None => {
                        // Once is enough for all of them.
                        if unknown.is_some() {
                            continue;
                        }
                        let looked_up = self.names.resolve(None, host, 0);
                        match by(deadline, Stage::Lookup, looked_up).await {
                            Ok(found) => remotes.insert(found),
                            // A proxy may still know it.
                            Err(error) => {
                                unknown = Some(error);
                                continue;
                            }
                        }
                    }
                };
                if routes::from(&local, remotes, self.can_pin).is_empty() {
                    continue;
                }
            }
            found.push(network.clone());
        }
        if found.is_empty() {
            let host = host.to_owned();
            return Err(unknown.unwrap_or(NetError::NoRoute { host }));
        }
        Ok(found)
    }
}

impl Connector for PinnedConnector {
    fn connect<'a>(&'a self, request: ConnectRequest<'a>) -> BoxFuture<'a, Result<Conn, NetError>> {
        Box::pin(self.open(request))
    }

    fn compatible<'a>(
        &'a self,
        host: &'a str,
        networks: &'a [NetworkId],
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Vec<NetworkId>, NetError>> {
        Box::pin(self.find_compatible(host, networks, deadline))
    }
}

async fn by<T>(
    deadline: Instant,
    stage: Stage,
    work: impl Future<Output = Result<T, NetError>>,
) -> Result<T, NetError> {
    timeout_at(deadline.into(), work)
        .await
        .unwrap_or(Err(NetError::TimedOut(stage)))
}

async fn encrypt(
    stream: Box<dyn Stream>,
    tls: Option<Handshake>,
) -> Result<Box<dyn Stream>, NetError> {
    match tls {
        Some(tls) => tls.run(stream).await,
        None => Ok(stream),
    }
}

/// Opens one socket along one route. Dropping the future closes it.
async fn dial(
    network: Option<&NetworkId>,
    route: Route,
    send_buffer: Option<u32>,
) -> Result<(TcpStream, ConnInfo), NetError> {
    let over = network.map_or("the system's way", NetworkId::as_str);
    let failed = |what: &str, error: io::Error| {
        let kind = Error::from_connection(&error).kind();
        let text = format!("{what} {} over {over}: {error}", route.remote);
        NetError::Connect(Error::new(kind, text))
    };
    let socket = tied_socket(route, send_buffer)
        .map_err(|error| failed("preparing to connect to", error))?;
    let connected = async {
        let stream = socket.connect(route.remote).await?;
        let local = check_ends(&stream, route)?;
        // Requests are small, and must not wait for each other.
        stream.set_nodelay(true)?;
        Ok((stream, local))
    };
    let (stream, local) = connected
        .await
        .map_err(|error| failed("connecting to", error))?;
    let info = ConnInfo {
        network: network.cloned(),
        local,
        remote: route.remote,
        through_proxy: false,
        pinned: route.pin,
    };
    Ok((stream, info))
}

/// A socket that is tied to the route's interface and address, or an error.
fn tied_socket(route: Route, send_buffer: Option<u32>) -> io::Result<TcpSocket> {
    let ipv6 = route.remote.is_ipv6();
    let socket = if ipv6 {
        TcpSocket::new_v6()?
    } else {
        TcpSocket::new_v4()?
    };
    if let Some(index) = route.pin {
        sys::pin_socket(socket.as_socket(), ipv6, index)?;
    }
    if let Some(bytes) = send_buffer {
        socket.set_send_buffer_size(bytes)?;
    }
    if let Some(source) = route.source {
        socket.bind(SocketAddr::new(source, 0))?;
    }
    Ok(socket)
}

/// Its own address, if Windows says the connection is where it was to be.
fn check_ends(stream: &TcpStream, route: Route) -> io::Result<SocketAddr> {
    let local = stream.local_addr()?;
    if route.source.is_some_and(|source| source != local.ip()) {
        let text = format!("connected from {} instead", local.ip());
        return Err(io::Error::other(text));
    }
    let pinned = sys::pinned_index(stream.as_socket(), route.remote.is_ipv6())?;
    if pinned != route.pin {
        let text = format!("tied to interface {pinned:?}, not {:?}", route.pin);
        return Err(io::Error::other(text));
    }
    Ok(local)
}

/// Whether Windows takes the option at all, asked with the interface every PC has. Only a plain no
/// counts as one: after any other failure connections have to be tied down, or fail.
fn can_pin_here() -> bool {
    const WSAEINVAL: i32 = 10022;
    const WSAENOPROTOOPT: i32 = 10042;
    const WSAEOPNOTSUPP: i32 = 10045;
    let tied = || -> io::Result<TcpSocket> {
        let list = sys::adapters()?;
        let loopback = list.iter().find(|adapter| adapter.loopback);
        let localhost = IpAddr::from([127, 0, 0, 1]);
        tied_socket(
            Route {
                pin: Some(loopback.map_or(1, |adapter| adapter.index_v4)),
                source: Some(localhost),
                remote: (localhost, 0).into(),
            },
            None,
        )
    };
    let result = tied();
    let code = result.err().and_then(|error| error.raw_os_error());
    !matches!(code, Some(WSAEINVAL | WSAENOPROTOOPT | WSAEOPNOTSUPP))
}

#[cfg(test)]
mod tests;
