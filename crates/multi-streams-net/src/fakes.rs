//! Pretend networks, connections and limits, for tests. Built only with the feature `fakes`.
//!
//! The connections are real ones to servers on 127.0.0.1. What is pretended is which network they
//! go over: nothing is tied down, and TLS and proxies are left out, so only the names of either are
//! checked with these.

use std::collections::BTreeMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::{NetworkAddress, NetworkInterface, NetworkKind};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::timeout_at;

use crate::reset::Ending;
use crate::{
    ChangeSender, ChangeStream, Conn, ConnInfo, ConnectRequest, Connector, Limits, NetError,
    NetworkSource, Stage, Via,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A network by this name, with one address (10.0.0.`last`).
pub fn network(id: &str, last: u8) -> NetworkInterface {
    NetworkInterface {
        id: id.into(),
        device: id.to_owned(),
        display_name: id.to_owned(),
        addresses: vec![NetworkAddress {
            ip: Ipv4Addr::new(10, 0, 0, last).into(),
            prefix_len: Some(24),
        }],
        kind: NetworkKind::Ethernet,
        mac: None,
    }
}

// --- the list -----------------------------------------------------------------------------------

/// The networks a test says there are.
#[derive(Default)]
pub struct FakeNetworks {
    list: Mutex<Vec<NetworkInterface>>,
    failure: Mutex<Option<io::ErrorKind>>,
    changes: ChangeSender,
}

impl FakeNetworks {
    pub fn new(list: Vec<NetworkInterface>) -> Self {
        Self {
            list: Mutex::new(list),
            ..Self::default()
        }
    }

    /// Changes the list, and gives the hint.
    pub fn set(&self, list: Vec<NetworkInterface>) {
        self.set_quietly(list);
        self.changes.notify();
    }

    /// Changes the list without a hint, as Windows sometimes does.
    pub fn set_quietly(&self, list: Vec<NetworkInterface>) {
        *lock(&self.list) = list;
    }

    pub fn fail_with(&self, failure: Option<io::ErrorKind>) {
        *lock(&self.failure) = failure;
    }
}

impl NetworkSource for FakeNetworks {
    fn list(&self) -> io::Result<Vec<NetworkInterface>> {
        match *lock(&self.failure) {
            Some(kind) => Err(kind.into()),
            None => Ok(lock(&self.list).clone()),
        }
    }

    fn changes(&self) -> ChangeStream {
        self.changes.subscribe()
    }
}

// --- connections --------------------------------------------------------------------------------

/// How a pretend network behaves.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Behaviour {
    #[default]
    Works,
    /// Every connection fails at once.
    Fails(NetError),
    /// No connection is ever answered: it fails at its deadline.
    Silent,
}

/// A connection that was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    /// `None` for the system's way.
    pub network: Option<NetworkId>,
    pub host: String,
    pub port: u16,
    pub tls: Option<String>,
}

/// Connects to servers on 127.0.0.1, over networks that exist only by name.
///
/// Every host leads to 127.0.0.1 at the port asked for, unless [`Self::lead`] says otherwise. Every
/// network works until [`Self::behave`] says otherwise.
#[derive(Default)]
pub struct FakeConnector {
    behaviour: Mutex<BTreeMap<NetworkId, Behaviour>>,
    leads: Mutex<BTreeMap<String, SocketAddr>>,
    seems: Mutex<BTreeMap<String, SocketAddr>>,
    hesitates: Mutex<Duration>,
    asked: Mutex<Vec<Asked>>,
    lines: Mutex<BTreeMap<Option<NetworkId>, Vec<Arc<Line>>>>,
}

impl FakeConnector {
    /// Of new connections; open ones go on. See [`Self::cut`].
    pub fn behave(&self, network: &NetworkId, behaviour: Behaviour) {
        lock(&self.behaviour).insert(network.clone(), behaviour);
    }

    /// Has a host lead to this server, whatever the port.
    pub fn lead(&self, host: &str, server: SocketAddr) {
        lock(&self.leads).insert(host.to_owned(), server);
    }

    /// Has connections to a host say that they lead to this address. They still go where they did.
    pub fn seem(&self, host: &str, address: SocketAddr) {
        lock(&self.seems).insert(host.to_owned(), address);
    }

    /// How long it takes from now on to find out which networks can reach a server.
    pub fn hesitate(&self, time: Duration) {
        *lock(&self.hesitates) = time;
    }

    /// Breaks every open connection of a network, as when its adapter goes.
    pub fn cut(&self, network: &NetworkId) {
        for line in self.lines_of(Some(network)) {
            line.cut();
        }
    }

    /// Every connection asked for since the last time, in order, also those that failed.
    pub fn take_asked(&self) -> Vec<Asked> {
        std::mem::take(&mut lock(&self.asked))
    }

    /// How many connections are open over a network, or the system's way.
    pub fn open(&self, network: Option<&NetworkId>) -> usize {
        let lines = self.lines_of(network);
        // Two are ours: the list's, and the copy at hand.
        lines
            .iter()
            .filter(|line| Arc::strong_count(line) > 2)
            .count()
    }

    /// Bytes read from all connections there ever were over a network, headers included.
    pub fn received(&self, network: Option<&NetworkId>) -> u64 {
        let lines = self.lines_of(network);
        lines
            .iter()
            .map(|line| line.received.load(Ordering::Relaxed))
            .sum()
    }

    fn lines_of(&self, network: Option<&NetworkId>) -> Vec<Arc<Line>> {
        let lines = lock(&self.lines);
        lines.get(&network.cloned()).cloned().unwrap_or_default()
    }
}

impl Connector for FakeConnector {
    fn connect<'a>(&'a self, request: ConnectRequest<'a>) -> BoxFuture<'a, Result<Conn, NetError>> {
        Box::pin(async move {
            let network = match request.via {
                Via::Network(network) => Some(network.clone()),
                Via::System => None,
            };
            lock(&self.asked).push(Asked {
                network: network.clone(),
                host: request.host.to_owned(),
                port: request.port,
                tls: request.tls.map(|tls| tls.name.to_owned()),
            });
            let behaviour = network
                .as_ref()
                .and_then(|network| lock(&self.behaviour).get(network).cloned());
            let deadline = request.deadline.into();
            match behaviour.unwrap_or_default() {
                Behaviour::Works => {}
                Behaviour::Fails(error) => return Err(error),
                Behaviour::Silent => {
                    tokio::time::sleep_until(deadline).await;
                    return Err(NetError::TimedOut(Stage::Connect));
                }
            }
            let led = lock(&self.leads).get(request.host).copied();
            let remote = led.unwrap_or((Ipv4Addr::LOCALHOST, request.port).into());
            if !remote.ip().is_loopback() {
                return Err(NetError::NoRoute {
                    host: request.host.to_owned(),
                });
            }
            let inner = timeout_at(deadline, connect(remote, request.send_buffer))
                .await
                .map_err(|_| NetError::TimedOut(Stage::Connect))?
                .map_err(|error| NetError::connect(&error))?;
            let local = inner
                .local_addr()
                .map_err(|error| NetError::connect(&error))?;
            let seems = lock(&self.seems).get(request.host).copied();
            let line = Arc::new(Line::default());
            lock(&self.lines)
                .entry(network.clone())
                .or_default()
                .push(line.clone());
            let (inner, reset) = Ending::new(inner);
            Ok(Conn {
                reset,
                stream: Box::new(FakeStream { inner, line }),
                info: ConnInfo {
                    network,
                    local,
                    remote: seems.unwrap_or(remote),
                    through_proxy: false,
                    pinned: None,
                },
            })
        })
    }

    fn compatible<'a>(
        &'a self,
        host: &'a str,
        networks: &'a [NetworkId],
        _deadline: Instant,
    ) -> BoxFuture<'a, Result<Vec<NetworkId>, NetError>> {
        let no_route = |id: &NetworkId| {
            let behaviour = lock(&self.behaviour);
            matches!(
                behaviour.get(id),
                Some(Behaviour::Fails(NetError::NoRoute { .. }))
            )
        };
        let found: Vec<_> = networks
            .iter()
            .filter(|id| !no_route(id))
            .cloned()
            .collect();
        let host = host.to_owned();
        let hesitates = *lock(&self.hesitates);
        Box::pin(async move {
            if !hesitates.is_zero() {
                tokio::time::sleep(hesitates).await;
            }
            if found.is_empty() {
                Err(NetError::NoRoute { host })
            } else {
                Ok(found)
            }
        })
    }
}

async fn connect(remote: SocketAddr, send_buffer: Option<u32>) -> io::Result<TcpStream> {
    let socket = match remote.is_ipv6() {
        true => TcpSocket::new_v6()?,
        false => TcpSocket::new_v4()?,
    };
    if let Some(bytes) = send_buffer {
        socket.set_send_buffer_size(bytes)?;
    }
    socket.connect(remote).await
}

/// One connection, as the test holds it.
#[derive(Default)]
struct Line {
    is_cut: AtomicBool,
    received: AtomicU64,
    /// Who waits to read, and who to write.
    waiting: Mutex<[Option<Waker>; 2]>,
}

impl Line {
    fn cut(&self) {
        let mut waiting = lock(&self.waiting);
        self.is_cut.store(true, Ordering::SeqCst);
        for waker in waiting.iter_mut().filter_map(Option::take) {
            waker.wake();
        }
    }

    /// An error once it is cut. Otherwise the task is woken when that happens.
    fn check(&self, side: usize, cx: &Context<'_>) -> io::Result<()> {
        let mut waiting = lock(&self.waiting);
        if self.is_cut.load(Ordering::SeqCst) {
            return Err(io::ErrorKind::ConnectionReset.into());
        }
        waiting[side] = Some(cx.waker().clone());
        Ok(())
    }
}

struct FakeStream {
    inner: Ending,
    line: Arc<Line>,
}

const READ: usize = 0;
const WRITE: usize = 1;

impl AsyncRead for FakeStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.line.check(READ, cx)?;
        let before = buffer.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buffer);
        let bytes = buffer.filled().len() - before;
        self.line
            .received
            .fetch_add(bytes as u64, Ordering::Relaxed);
        poll
    }
}

impl AsyncWrite for FakeStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.line.check(WRITE, cx)?;
        Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

// --- limits -------------------------------------------------------------------------------------

/// Counts what comes in, and holds nobody up until it is told to.
#[derive(Default)]
pub struct FakeLimits(Mutex<BTreeMap<NetworkId, FakeLimit>>);

#[derive(Default)]
struct FakeLimit {
    taken: u64,
    wait: Duration,
    reached: bool,
}

impl FakeLimits {
    /// Bytes booked for a network so far.
    pub fn taken(&self, network: &NetworkId) -> u64 {
        lock(&self.0).get(network).map_or(0, |limit| limit.taken)
    }

    /// The answer to every [`Limits::take`] for a network from now on.
    pub fn set_wait(&self, network: &NetworkId, wait: Duration) {
        lock(&self.0).entry(network.clone()).or_default().wait = wait;
    }

    pub fn set_reached(&self, network: &NetworkId, reached: bool) {
        lock(&self.0).entry(network.clone()).or_default().reached = reached;
    }
}

impl Limits for FakeLimits {
    fn take(&self, network: &NetworkId, bytes: u64) -> Duration {
        let mut limits = lock(&self.0);
        let limit = limits.entry(network.clone()).or_default();
        limit.taken += bytes;
        // Nobody waits before something was taken.
        match limit.taken {
            0 => Duration::ZERO,
            _ => limit.wait,
        }
    }

    fn is_pacing(&self, network: &NetworkId) -> bool {
        let limits = lock(&self.0);
        let limit = limits.get(network);
        limit.is_some_and(|limit| limit.taken > 0 && !limit.wait.is_zero())
    }

    fn limit_reached(&self, network: &NetworkId) -> bool {
        let limits = lock(&self.0);
        limits.get(network).is_some_and(|limit| limit.reached)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TlsRequest;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Answers each connection with three bytes, and keeps it open.
    async fn server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                stream.write_all(b"abc").await.unwrap();
                open.push(stream);
            }
        });
        address
    }

    fn request<'a>(network: &'a NetworkId, host: &'a str, port: u16) -> ConnectRequest<'a> {
        ConnectRequest {
            via: Via::Network(network),
            host,
            port,
            tls: Some(TlsRequest::http(host)),
            send_buffer: None,
            deadline: Instant::now() + Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn a_pretend_network_carries_counts_and_can_be_cut() {
        let server = server().await;
        let connector = FakeConnector::default();
        connector.lead("cdn.test", server);
        let (wifi, phone) = (NetworkId::from("Wi-Fi"), NetworkId::from("Phone"));

        let mut conn = connector
            .connect(request(&wifi, "cdn.test", 443))
            .await
            .unwrap();
        let mut other = connector
            .connect(request(&phone, "127.0.0.1", server.port()))
            .await
            .unwrap();
        let mut data = [0; 3];
        conn.stream.read_exact(&mut data).await.unwrap();
        other.stream.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"abc");
        assert_eq!(conn.info.network.as_ref(), Some(&wifi));
        assert_eq!(connector.received(Some(&wifi)), 3);
        assert_eq!(connector.open(Some(&wifi)), 1);
        assert_eq!(connector.open(None), 0);

        // It is waiting for data as the network goes. The other network's isn't touched.
        let waiting = tokio::spawn(async move {
            let error = conn.stream.read_u8().await.unwrap_err();
            error.kind()
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        connector.cut(&wifi);
        let kind = tokio::time::timeout(Duration::from_secs(5), waiting).await;
        assert_eq!(kind.unwrap().unwrap(), io::ErrorKind::ConnectionReset);
        assert_eq!(connector.open(Some(&wifi)), 0);
        other.stream.write_all(b"x").await.unwrap();

        let asked = connector.take_asked();
        assert_eq!(asked.len(), 2);
        assert_eq!(
            asked[0],
            Asked {
                network: Some(wifi),
                host: "cdn.test".into(),
                port: 443,
                tls: Some("cdn.test".into()),
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_pretend_network_fails_as_it_is_told() {
        let connector = FakeConnector::default();
        let (wifi, phone) = (NetworkId::from("Wi-Fi"), NetworkId::from("Phone"));
        let no_route = NetError::NoRoute {
            host: "a.test".into(),
        };
        connector.behave(&wifi, Behaviour::Silent);
        connector.behave(&phone, Behaviour::Fails(no_route.clone()));
        let mut silent = request(&wifi, "a.test", 80);
        silent.deadline = tokio::time::Instant::now().into_std() + Duration::from_secs(10);
        let error = connector.connect(silent).await.err();
        assert_eq!(error, Some(NetError::TimedOut(Stage::Connect)));
        let error = connector.connect(request(&phone, "a.test", 80)).await.err();
        assert_eq!(error.as_ref(), Some(&no_route));

        let both = [wifi.clone(), phone.clone()];
        let found = connector.compatible("a.test", &both, Instant::now()).await;
        assert_eq!(found, Ok(vec![wifi]));
        let found = connector
            .compatible("a.test", &both[1..], Instant::now())
            .await;
        assert_eq!(found, Err(no_route));
    }

    /// So that a test can never reach out by mistake.
    #[tokio::test]
    async fn a_fake_connector_never_leaves_this_computer() {
        let connector = FakeConnector::default();
        connector.lead("a.test", "192.0.2.1:80".parse().unwrap());
        let network = NetworkId::from("Wi-Fi");
        let error = connector.connect(request(&network, "a.test", 80)).await;
        assert!(matches!(error.err(), Some(NetError::NoRoute { .. })));
    }

    #[tokio::test]
    async fn pretend_networks_and_limits_do_as_they_are_told() {
        let networks = FakeNetworks::new(vec![network("Wi-Fi", 1)]);
        let mut changes = networks.changes();
        networks.set(vec![network("Phone", 2)]);
        changes.changed().await;
        assert_eq!(networks.list().unwrap()[0].id.as_str(), "Phone");
        networks.fail_with(Some(io::ErrorKind::PermissionDenied));
        assert!(networks.list().is_err());

        let limits = FakeLimits::default();
        let phone = NetworkId::from("Phone");
        assert_eq!(limits.take(&phone, 5), Duration::ZERO);
        limits.set_wait(&phone, Duration::from_secs(1));
        assert_eq!(limits.take(&phone, 2), Duration::from_secs(1));
        assert_eq!(limits.taken(&phone), 7);
        assert!(!limits.limit_reached(&phone));
        limits.set_reached(&phone, true);
        assert!(limits.limit_reached(&phone));
    }
}
