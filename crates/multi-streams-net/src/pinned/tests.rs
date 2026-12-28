//! Against servers and proxies on 127.0.0.1. This PC's own networks can't be counted on, so most
//! are played by the loopback adapter, under the addresses 127.0.0.1 and 127.0.0.2: sockets are
//! really tied to it, but nothing here shows two real adapters at work.

use super::*;
use crate::sys::RawAdapter;
use crate::tls::for_tests;
use crate::{Alpn, TlsRequest};
use multi_streams_types::error::ErrorKind;
use multi_streams_types::state::{ProxyConfig, SavedPassword, Secret};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::task::Poll;
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::sleep;

const SOON: Duration = Duration::from_secs(5);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn millis(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

// --- the connector ------------------------------------------------------------------------------

/// A connector whose networks and names a test decides.
struct Rig {
    connector: PinnedConnector,
    networks: Arc<Mutex<BTreeMap<String, Local>>>,
    names: Arc<Mutex<BTreeMap<String, Vec<SocketAddr>>>>,
    /// Names the system was asked for, in order.
    looked_up: Arc<Mutex<Vec<String>>>,
}

fn raw_loopback() -> RawAdapter {
    let mut list = sys::adapters().unwrap().into_iter();
    list.find(|adapter| adapter.loopback).unwrap()
}

/// The real loopback adapter, with one address.
fn loopback(address: &str) -> Local {
    Local {
        addresses: vec![address.parse().unwrap()],
        ..raw_loopback().into()
    }
}

fn rig() -> Rig {
    rig_with(NetTimings::default(), true)
}

/// Networks "A" (127.0.0.1) and "B" (127.0.0.2).
fn rig_with(timings: NetTimings, can_pin: bool) -> Rig {
    let networks = Arc::new(Mutex::new(BTreeMap::from([
        ("A".to_owned(), loopback("127.0.0.1")),
        ("B".to_owned(), loopback("127.0.0.2")),
    ])));
    let names = Arc::new(Mutex::new(BTreeMap::<String, Vec<SocketAddr>>::new()));
    let looked_up = Arc::new(Mutex::new(Vec::new()));
    let (networks2, names2, looked_up2) = (networks.clone(), names.clone(), looked_up.clone());
    let connector = PinnedConnector {
        proxies: Arc::new(ProxyTable::default()),
        timings,
        can_pin,
        find: Arc::new(move |id| Ok(lock(&networks2).get(id.as_str()).cloned())),
        names: Resolver::new(Arc::new(move |name, _| {
            lock(&looked_up2).push(name.to_owned());
            if name == "stuck.test" {
                std::thread::sleep(millis(1500));
            }
            let found = lock(&names2).get(name).cloned();
            // "No such host is known."
            found.ok_or(io::Error::from_raw_os_error(11001))
        })),
        tls: for_tests::client(),
        last_good: Mutex::default(),
    };
    Rig {
        connector,
        networks,
        names,
        looked_up,
    }
}

impl Rig {
    fn name(&self, name: &str, servers: &[SocketAddr]) {
        lock(&self.names).insert(name.to_owned(), servers.to_vec());
    }

    fn network(&self, name: &str, local: Local) {
        lock(&self.networks).insert(name.to_owned(), local);
    }

    async fn ask(
        &self,
        network: &str,
        host: &str,
        port: u16,
        tls: bool,
        time: Duration,
    ) -> Result<Conn, NetError> {
        let network = NetworkId::from(network);
        let request = ConnectRequest {
            via: Via::Network(&network),
            host,
            port,
            tls: tls.then(|| TlsRequest::http(host)),
            send_buffer: None,
            deadline: Instant::now() + time,
        };
        self.connector.connect(request).await
    }

    /// In the clear, to an address.
    async fn to(&self, network: &str, server: SocketAddr) -> Result<Conn, NetError> {
        let host = server.ip().to_string();
        self.ask(network, &host, server.port(), false, SOON).await
    }

    fn proxy(&self, network: &str, proxy: ProxyConfig) {
        self.connector.proxies.set([(network.into(), proxy)]);
    }
}

fn error(result: Result<Conn, NetError>) -> NetError {
    match result {
        Ok(conn) => panic!("connected: {:?}", conn.info),
        Err(error) => error,
    }
}

fn kind(result: Result<Conn, NetError>) -> ErrorKind {
    Error::from(error(result)).kind()
}

async fn hears(conn: &mut Conn, expected: &[u8]) {
    let mut heard = vec![0; expected.len()];
    let read = conn.stream.read_exact(&mut heard);
    timeout(SOON, read).await.expect("silence").unwrap();
    assert_eq!(heard, expected);
}

// --- servers ------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Manner {
    /// Speaks first, then gives back what it hears.
    Greets,
    GreetsOverTls,
    /// Accepts, and says nothing.
    Silent,
}

struct Server {
    address: SocketAddr,
    /// Who connected, in order.
    peers: Arc<Mutex<Vec<IpAddr>>>,
    open: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start(manner: Manner) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peers = Arc::new(Mutex::new(Vec::new()));
        let open = Arc::new(AtomicUsize::new(0));
        let (peers2, open2) = (peers.clone(), open.clone());
        let acceptor = for_tests::acceptor(&[b"h2", b"http/1.1"]);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, peer)) = listener.accept().await {
                lock(&peers2).push(peer.ip());
                open2.fetch_add(1, Ordering::SeqCst);
                let (open, acceptor) = (open2.clone(), acceptor.clone());
                tokio::spawn(async move {
                    match manner {
                        Manner::Greets => echo(stream).await,
                        Manner::GreetsOverTls => {
                            if let Ok(stream) = acceptor.accept(stream).await {
                                echo(stream).await;
                            }
                        }
                        Manner::Silent => while stream.read_u8().await.is_ok() {},
                    }
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Self {
            address,
            peers,
            open,
            task,
        }
    }

    /// Waits until that many connections came in, and says from where.
    async fn saw(&self, connections: usize) -> Vec<String> {
        let begin = Instant::now();
        while self.connections() < connections && begin.elapsed() < SOON {
            sleep(millis(5)).await;
        }
        let peers: Vec<_> = lock(&self.peers).iter().map(IpAddr::to_string).collect();
        assert_eq!(peers.len(), connections);
        peers
    }

    fn connections(&self) -> usize {
        lock(&self.peers).len()
    }

    /// Fails unless every connection is closed within a second.
    async fn is_left(&self) {
        let begin = Instant::now();
        while self.open.load(Ordering::SeqCst) > 0 {
            assert!(begin.elapsed() < millis(1000), "a connection stays open");
            sleep(millis(5)).await;
        }
    }
}

async fn echo(mut stream: impl Stream) {
    let mut data = [0; 1024];
    let mut said = stream.write_all(b"hello").await;
    while said.is_ok() {
        said = stream.flush().await;
        match stream.read(&mut data).await {
            Ok(length @ 1..) if said.is_ok() => said = stream.write_all(&data[..length]).await,
            _ => return,
        }
    }
}

/// A port nobody listens on.
async fn closed_port() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap()
}

/// A proxy that wants the login "user" and "pass" (SOCKS4 only the name), and leads every name
/// to one server.
struct TestProxy {
    address: SocketAddr,
    /// The servers it was asked for, and who asked.
    asked: Arc<Mutex<Vec<(String, IpAddr)>>>,
    task: JoinHandle<()>,
}

impl Drop for TestProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestProxy {
    async fn start(kind: ProxyType, server: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let acceptor = for_tests::acceptor(&[]);
        let task = tokio::spawn(async move {
            while let Ok((stream, peer)) = listener.accept().await {
                let (log, acceptor) = (log.clone(), acceptor.clone());
                tokio::spawn(async move {
                    let mut stream: Box<dyn Stream> = match kind {
                        ProxyType::Https => Box::new(acceptor.accept(stream).await?),
                        _ => Box::new(stream),
                    };
                    let answer = match kind {
                        ProxyType::Http | ProxyType::Https => hear_connect(&mut stream).await?,
                        ProxyType::Socks4 => hear_socks4(&mut stream).await?,
                        ProxyType::Socks5 => hear_socks5(&mut stream).await?,
                    };
                    let Some((target, mut yes)) = answer else {
                        return stream.shutdown().await;
                    };
                    lock(&log).push((target, peer.ip()));
                    let mut far = TcpStream::connect(server).await?;
                    // What the server says first comes in one piece with the proxy's answer.
                    let mut early = [0; 1024];
                    let first = timeout(millis(50), far.read(&mut early)).await;
                    yes.extend(&early[..first.unwrap_or(Ok(0))?]);
                    stream.write_all(&yes).await?;
                    stream.flush().await?;
                    copy_bidirectional(&mut stream, &mut far).await?;
                    io::Result::Ok(())
                });
            }
        });
        Self {
            address,
            asked,
            task,
        }
    }

    fn config(&self, kind: ProxyType) -> ProxyConfig {
        proxy_config(kind, &self.address.ip().to_string(), self.address.port())
    }
}

fn proxy_config(kind: ProxyType, host: &str, port: u16) -> ProxyConfig {
    ProxyConfig {
        enabled: true,
        kind,
        host: host.to_owned(),
        port,
        username: Some("user".into()),
        password: SavedPassword::Known(Secret::new("pass")),
    }
}

/// The server asked for, and the answer that says yes. `None` once no was said.
type Asked = Option<(String, Vec<u8>)>;

async fn hear_connect(stream: &mut Box<dyn Stream>) -> io::Result<Asked> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await?);
    }
    let head = String::from_utf8(head).unwrap();
    if !head.contains("\r\nProxy-Authorization: Basic dXNlcjpwYXNz\r\n") {
        stream.write_all(b"HTTP/1.1 407 No\r\n\r\n").await?;
        return Ok(None);
    }
    let target = head.split(' ').nth(1).unwrap();
    if target.starts_with("forbidden.test") {
        stream.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await?;
        return Ok(None);
    }
    Ok(Some((
        target.to_owned(),
        b"HTTP/1.1 200 OK\r\n\r\n".to_vec(),
    )))
}

async fn hear_until_zero(stream: &mut Box<dyn Stream>) -> io::Result<String> {
    let mut text = Vec::new();
    loop {
        match stream.read_u8().await? {
            0 => return Ok(String::from_utf8(text).unwrap()),
            byte => text.push(byte),
        }
    }
}

async fn hear_socks4(stream: &mut Box<dyn Stream>) -> io::Result<Asked> {
    assert_eq!(stream.read_u16().await?, 0x0401);
    let port = stream.read_u16().await?;
    let ip = stream.read_u32().await?;
    let user = hear_until_zero(stream).await?;
    let host = match ip {
        1 => hear_until_zero(stream).await?,
        ip => std::net::Ipv4Addr::from(ip).to_string(),
    };
    if user != "user" || host == "forbidden.test" {
        stream.write_all(&[0, 0x5b, 0, 0, 0, 0, 0, 0]).await?;
        return Ok(None);
    }
    Ok(Some((
        format!("{host}:{port}"),
        vec![0, 0x5a, 0, 0, 0, 0, 0, 0],
    )))
}

async fn hear_socks5(stream: &mut Box<dyn Stream>) -> io::Result<Asked> {
    async fn short(stream: &mut Box<dyn Stream>) -> io::Result<Vec<u8>> {
        let mut text = vec![0; stream.read_u8().await?.into()];
        stream.read_exact(&mut text).await?;
        Ok(text)
    }
    assert_eq!(stream.read_u8().await?, 5);
    if !short(stream).await?.contains(&2) {
        stream.write_all(&[5, 0xff]).await?;
        return Ok(None);
    }
    stream.write_all(&[5, 2]).await?;
    assert_eq!(stream.read_u8().await?, 1);
    let login = (short(stream).await?, short(stream).await?);
    if login != (b"user".to_vec(), b"pass".to_vec()) {
        stream.write_all(&[1, 1]).await?;
        return Ok(None);
    }
    stream.write_all(&[1, 0]).await?;
    let mut request = [0; 4];
    stream.read_exact(&mut request).await?;
    let host = match request[3] {
        1 => std::net::Ipv4Addr::from(stream.read_u32().await?).to_string(),
        _ => String::from_utf8(short(stream).await?).unwrap(),
    };
    let port = stream.read_u16().await?;
    if host == "forbidden.test" {
        stream.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Ok(None);
    }
    let yes = vec![5, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    Ok(Some((format!("{host}:{port}"), yes)))
}

const PROXIES: [ProxyType; 4] = [
    ProxyType::Http,
    ProxyType::Https,
    ProxyType::Socks4,
    ProxyType::Socks5,
];

// --- networks -----------------------------------------------------------------------------------

#[tokio::test]
async fn each_network_connects_from_its_own_address_and_is_tied_down() {
    let server = Server::start(Manner::Greets).await;
    let rig = rig();
    let index = raw_loopback().index_v4;
    for (network, address) in [("A", "127.0.0.1"), ("B", "127.0.0.2")] {
        let mut conn = rig.to(network, server.address).await.unwrap();
        hears(&mut conn, b"hello").await;
        assert_eq!(conn.info.network, Some(network.into()));
        assert_eq!(conn.info.local.ip().to_string(), address);
        assert_eq!(conn.info.remote, server.address);
        assert_eq!(conn.info.pinned, Some(index));
        assert!(!conn.info.through_proxy);
        assert_eq!(lock(&server.peers).pop().unwrap().to_string(), address);
    }
    server.is_left().await;
}

#[tokio::test]
async fn a_network_is_looked_up_anew_each_time_and_one_that_is_gone_fails() {
    let server = Server::start(Manner::Greets).await;
    let rig = rig();
    rig.network("Phone", loopback("127.0.0.3"));
    rig.to("Phone", server.address).await.unwrap();
    // It got another address, then another number, then went.
    rig.network("Phone", loopback("127.0.0.4"));
    rig.to("Phone", server.address).await.unwrap();
    assert_eq!(server.saw(2).await, ["127.0.0.3", "127.0.0.4"]);
    for index_v4 in [0, 0x00ab_cdef] {
        let local = Local {
            index_v4,
            ..loopback("127.0.0.1")
        };
        rig.network("Phone", local);
        let error = error(rig.to("Phone", server.address).await);
        assert!(matches!(error, NetError::Connect(_)), "{error:?}");
        assert!(error.to_string().contains("Phone"), "{error}");
    }
    lock(&rig.networks).remove("Phone");
    let gone = error(rig.to("Phone", server.address).await);
    assert_eq!(gone, NetError::NotConnected);
    sleep(millis(50)).await;
    assert_eq!(server.connections(), 2, "it went another way");
}

/// What keeps a connection on its network, each part by itself. 192.0.2.1 is nobody's, should one
/// ever get out.
///
/// With an address given, Windows goes by the adapter that has it, whatever the socket is tied to.
/// Without one it goes by the tie. A connection gets both, of one and the same adapter.
#[tokio::test]
async fn neither_the_tie_nor_the_address_lets_a_connection_out_another_way() {
    let nowhere: SocketAddr = "192.0.2.1:80".parse().unwrap();
    let index = raw_loopback().index_v4;
    let localhost = IpAddr::from([127, 0, 0, 1]);
    for (pin, source) in [
        (Some(index), None),
        (None, Some(localhost)),
        (Some(index), Some(localhost)),
    ] {
        let route = Route {
            pin,
            source,
            remote: nowhere,
        };
        let connecting = tied_socket(route, None).unwrap().connect(nowhere);
        // Windows' answer that there is no way, not silence: nothing was sent.
        let answer = tokio::time::timeout(SOON, connecting).await;
        let error = answer.unwrap_or_else(|_| panic!("{route:?} went out"));
        let code = error.unwrap_err().raw_os_error();
        // WSAEADDRNOTAVAIL, WSAENETUNREACH, WSAEHOSTUNREACH
        assert!(
            matches!(code, Some(10049 | 10051 | 10065)),
            "{route:?}: {code:?}"
        );
    }
    // And that a network's connections do get both.
    let route = routes::from(&loopback("127.0.0.1"), &[nowhere], true);
    assert_eq!(
        (route[0].pin, route[0].source),
        (Some(index), Some(localhost))
    );
}

/// Every network this PC has can hold a socket, and reaches a server and a proxy on this PC.
#[tokio::test]
async fn real_networks_can_be_connected_from() {
    let server = Server::start(Manner::Greets).await;
    let proxy = TestProxy::start(ProxyType::Socks5, server.address).await;
    let proxies = Arc::new(ProxyTable::default());
    let connector = PinnedConnector::new(proxies.clone(), NetTimings::default()).unwrap();
    assert!(connector.can_pin(), "this PC can't tie sockets down");
    for network in adapters::networks().unwrap() {
        let local = adapters::local(&network.id).unwrap().unwrap();
        for address in &network.addresses {
            let (remote, index) = match address.ip {
                IpAddr::V4(_) => ("192.0.2.1:80", local.index_v4),
                IpAddr::V6(_) => ("[2001:db8::1]:80", local.index_v6),
            };
            // Tied down and bound, but not connected: nothing leaves.
            tied_socket(
                Route {
                    pin: Some(index),
                    source: Some(address.ip),
                    remote: remote.parse().unwrap(),
                },
                None,
            )
            .unwrap();
        }
        let request = ConnectRequest {
            via: Via::Network(&network.id),
            host: "127.0.0.1",
            port: server.address.port(),
            tls: None,
            send_buffer: None,
            deadline: Instant::now() + SOON,
        };
        for through_proxy in [false, true] {
            if through_proxy {
                proxies.set([(network.id.clone(), proxy.config(ProxyType::Socks5))]);
            }
            let conn = connector.connect(request).await.unwrap();
            assert_eq!(conn.info.network.as_ref(), Some(&network.id));
            assert_eq!(conn.info.through_proxy, through_proxy);
            // It never leaves this PC, so there is no adapter to tie it to.
            assert_eq!(conn.info.pinned, None);
        }
    }
}

#[tokio::test]
async fn a_pc_that_cannot_tie_sockets_down_still_uses_the_networks_address() {
    let server = Server::start(Manner::Greets).await;
    let rig = rig_with(NetTimings::default(), false);
    let conn = rig.to("B", server.address).await.unwrap();
    assert_eq!(conn.info.pinned, None);
    assert_eq!(conn.info.local.ip().to_string(), "127.0.0.2");
}

#[tokio::test]
async fn the_systems_way_has_no_network_and_no_proxy() {
    let server = Server::start(Manner::GreetsOverTls).await;
    let rig = rig();
    rig.name("localhost", &[server.address]);
    rig.proxy("A", proxy_config(ProxyType::Http, "", 0));
    let request = ConnectRequest {
        via: Via::System,
        host: "localhost",
        port: 443,
        tls: Some(TlsRequest::http("localhost")),
        send_buffer: None,
        deadline: Instant::now() + SOON,
    };
    let mut conn = rig.connector.connect(request).await.unwrap();
    hears(&mut conn, b"hello").await;
    assert_eq!((conn.info.network, conn.info.pinned), (None, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn as_many_streams_as_a_download_can_have() {
    let server = Server::start(Manner::GreetsOverTls).await;
    let rig = Arc::new(rig());
    rig.name("localhost", &[server.address]);
    let index = raw_loopback().index_v4;
    let mut connecting = Vec::new();
    for at in 0..256 {
        let rig = rig.clone();
        connecting.push(tokio::spawn(async move {
            let network = if at % 2 == 0 { "A" } else { "B" };
            let time = Duration::from_secs(30);
            rig.ask(network, "localhost", 443, true, time).await
        }));
    }
    let mut conns = Vec::new();
    for conn in connecting {
        let conn = conn.await.unwrap().unwrap();
        assert_eq!(conn.info.pinned, Some(index));
        conns.push(conn);
    }
    let peers = server.saw(256).await;
    let from = |ip: &str| peers.iter().filter(|peer| *peer == ip).count();
    assert_eq!((from("127.0.0.1"), from("127.0.0.2")), (128, 128));
    drop(conns);
    server.is_left().await;
}

// --- routes -------------------------------------------------------------------------------------

#[tokio::test]
async fn a_network_without_an_address_of_the_servers_family_has_no_route() {
    let rig = rig();
    rig.name("six.test", &["[2001:db8::1]:80".parse().unwrap()]);
    let host = "six.test".to_owned();
    let result = rig.ask("A", "six.test", 80, false, SOON).await;
    assert_eq!(error(result), NetError::NoRoute { host: host.clone() });

    rig.name("four.test", &["192.0.2.1:80".parse().unwrap()]);
    let both = Local {
        addresses: vec!["192.0.2.5".parse().unwrap(), "2001:db8::5".parse().unwrap()],
        ..loopback("127.0.0.1")
    };
    rig.network("Both", both);
    let ask = async |host, networks: &[&str]| {
        let ids: Vec<NetworkId> = networks.iter().map(|id| (*id).into()).collect();
        let deadline = Instant::now() + SOON;
        rig.connector.compatible(host, &ids, deadline).await
    };
    let found = ask("six.test", &["B", "Both", "Gone", "A"]).await;
    assert_eq!(found, Ok(vec!["Both".into()]));
    let found = ask("four.test", &["B", "Both", "Gone", "A"]).await;
    assert_eq!(found, Ok(vec!["B".into(), "Both".into(), "A".into()]));
    let none = Err(NetError::NoRoute { host });
    assert_eq!(ask("six.test", &["A", "Gone"]).await, none);
    assert!(matches!(
        ask("no.test", &["A"]).await,
        Err(NetError::Lookup(_))
    ));

    // What a proxy can reach is for it to say, and nobody else is asked.
    rig.proxy("A", proxy_config(ProxyType::Http, "proxy.test", 80));
    lock(&rig.looked_up).clear();
    assert_eq!(ask("six.test", &["A"]).await, Ok(vec!["A".into()]));
    assert_eq!(*lock(&rig.looked_up), [""; 0]);
}

#[tokio::test]
async fn a_way_that_works_is_found_beside_a_silent_one_and_remembered() {
    let silent = Server::start(Manner::Silent).await;
    let good = Server::start(Manner::GreetsOverTls).await;
    let rig = rig();
    rig.name("localhost", &[silent.address, good.address]);
    // Connecting to the first works at once. It is TLS that never comes.
    let begin = Instant::now();
    let mut conn = rig.ask("A", "localhost", 443, true, SOON).await.unwrap();
    assert!(begin.elapsed() >= millis(250));
    hears(&mut conn, b"hello").await;
    assert_eq!(conn.info.remote, good.address);
    silent.saw(1).await;
    good.saw(1).await;
    silent.is_left().await;

    let begin = Instant::now();
    rig.ask("A", "localhost", 443, true, SOON).await.unwrap();
    assert!(begin.elapsed() < millis(250));
    silent.saw(1).await;
    good.saw(2).await;
    // Another network has to find out for itself.
    rig.ask("B", "localhost", 443, true, SOON).await.unwrap();
    silent.saw(2).await;
    good.saw(3).await;

    // The one that worked is gone: another is found, and it is the one remembered now.
    let other = Server::start(Manner::GreetsOverTls).await;
    let closed = good.address;
    drop(good);
    rig.name("localhost", &[silent.address, closed, other.address]);
    let conn = rig.ask("A", "localhost", 443, true, SOON).await.unwrap();
    assert_eq!(conn.info.remote, other.address);
    let before = silent.connections();
    rig.ask("A", "localhost", 443, true, SOON).await.unwrap();
    assert_eq!(silent.connections(), before);
}

#[tokio::test]
async fn a_remembered_way_that_fails_is_forgotten() {
    let rig = rig();
    let server = Server::start(Manner::Greets).await;
    rig.name("a.test", &[server.address]);
    rig.ask("A", "a.test", 80, false, SOON).await.unwrap();
    assert_eq!(rig.connector.last_good().len(), 1);
    let address = server.address;
    server.task.abort();
    while let Ok(stream) = TcpStream::connect(address).await {
        drop(stream);
    }
    let result = rig.ask("A", "a.test", 80, false, SOON).await;
    assert_eq!(kind(result), ErrorKind::ConnectionRefused);
    assert_eq!(rig.connector.last_good().len(), 0);
}

// --- time and giving up -------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn one_deadline_covers_everything_and_says_where_it_ran_out() {
    let rig = rig();
    let silent = Server::start(Manner::Silent).await;
    let short = millis(300);
    let took = async |expected: Stage, network, host, port, tls| {
        let begin = Instant::now();
        let error = error(rig.ask(network, host, port, tls, short).await);
        assert_eq!(error, NetError::TimedOut(expected));
        let took = begin.elapsed();
        assert!(took >= short && took < millis(1000), "{took:?}");
    };
    took(Stage::Lookup, "A", "stuck.test", 80, false).await;
    // The stuck lookup holds nobody else up.
    let port = silent.address.port();
    rig.to("B", silent.address).await.unwrap();
    took(Stage::Connect, "A", "127.0.0.1", port, true).await;
    for kind in PROXIES {
        rig.proxy("A", proxy_config(kind, "127.0.0.1", port));
        took(Stage::Proxy, "A", "a.test", 443, true).await;
    }
    rig.proxy("A", proxy_config(ProxyType::Http, "stuck.test", port));
    took(Stage::Proxy, "A", "a.test", 443, true).await;
    // The tunnel is there, but the server behind it doesn't answer.
    let proxy = TestProxy::start(ProxyType::Http, silent.address).await;
    rig.proxy("A", proxy.config(ProxyType::Http));
    took(Stage::Tls, "A", "a.test", 443, true).await;
    silent.is_left().await;
}

#[tokio::test]
async fn a_proxy_that_falls_silent_is_given_up_before_the_deadline() {
    let timings = NetTimings {
        proxy_silence: millis(200),
        ..NetTimings::default()
    };
    let rig = rig_with(timings, true);
    let silent = Server::start(Manner::Silent).await;
    for kind in PROXIES {
        rig.proxy("A", proxy_config(kind, "127.0.0.1", silent.address.port()));
        let begin = Instant::now();
        let error = error(rig.ask("A", "a.test", 443, true, SOON).await);
        assert_eq!(error, NetError::TimedOut(Stage::Proxy));
        assert!(begin.elapsed() < millis(1500));
    }
}

#[tokio::test]
async fn giving_up_closes_every_socket() {
    let rig = rig();
    let silent = [
        Server::start(Manner::Silent).await,
        Server::start(Manner::Silent).await,
    ];
    rig.name("a.test", &[silent[0].address, silent[1].address]);
    // Once both servers have been reached, and not after a time: this PC may be busy.
    for round in 1..=21 {
        let reached = async { tokio::join!(silent[0].saw(round), silent[1].saw(round)) };
        tokio::select! {
            result = rig.ask("A", "a.test", 443, true, 4 * SOON) => {
                panic!("it ended by itself: {:?}", result.err());
            }
            _ = reached => {}
        }
        for server in &silent {
            server.is_left().await;
        }
    }
    let closed = closed_port().await;
    // Given up as soon as they start.
    let route = rig.connector.find(&"A".into()).await.unwrap();
    let route = routes::from(&route, &[closed], true)[0];
    let begin = sys::open_handles();
    for _ in 0..3000 {
        let mut dialling = Box::pin(dial(None, route, None));
        let first = std::future::poll_fn(|cx| Poll::Ready(dialling.as_mut().poll(cx))).await;
        assert!(
            first.is_pending(),
            "a closed port can't be connected to at once"
        );
    }
    // Other tests run beside this one, and open and close their own. What leaked stays.
    let begin_and_others = begin + 1500;
    let since = Instant::now();
    while sys::open_handles() >= begin_and_others {
        assert!(since.elapsed() < 6 * SOON, "sockets are left open");
        sleep(millis(50)).await;
    }
    // It still works.
    rig.to("A", silent[0].address).await.unwrap();
}

// --- proxies ------------------------------------------------------------------------------------

#[tokio::test]
async fn every_kind_of_proxy_carries_both_kinds_of_link_by_name() {
    for (manner, tls) in [(Manner::Greets, false), (Manner::GreetsOverTls, true)] {
        let server = Server::start(manner).await;
        for kind in PROXIES {
            let rig = rig();
            let proxy = TestProxy::start(kind, server.address).await;
            rig.proxy("B", proxy.config(kind));
            // The server speaks first, in the same piece as the proxy's answer.
            let conn = rig.ask("B", "localhost", 8443, tls, SOON).await;
            let mut conn = conn.unwrap_or_else(|error| panic!("{kind:?}: {error}"));
            hears(&mut conn, b"hello").await;
            conn.stream.write_all(b"ping").await.unwrap();
            conn.stream.flush().await.unwrap();
            hears(&mut conn, b"ping").await;
            assert!(conn.info.through_proxy);
            assert_eq!(conn.info.remote, proxy.address);
            assert_eq!(conn.info.network, Some("B".into()));
            // The proxy itself is reached over the network.
            assert_eq!(conn.info.pinned, Some(raw_loopback().index_v4));
            let asked = lock(&proxy.asked).pop().unwrap();
            assert_eq!(
                asked,
                ("localhost:8443".into(), IpAddr::from([127, 0, 0, 2]))
            );
            assert_eq!(
                *lock(&rig.looked_up),
                [""; 0],
                "the name went to the system"
            );
        }
    }
}

/// The rule of all rules: whatever goes wrong with a proxy, nobody goes around it.
#[tokio::test]
async fn a_proxy_that_fails_is_never_gone_around() {
    let server = Server::start(Manner::Greets).await;
    let hangs_up = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hangs_up_at = hangs_up.local_addr().unwrap();
    let hangs_up = tokio::spawn(async move {
        while let Ok((stream, _)) = hangs_up.accept().await {
            drop(stream);
        }
    });
    let closed = closed_port().await;
    let mut tried = 0;
    for kind in PROXIES {
        let proxy = TestProxy::start(kind, server.address).await;
        let good = proxy.config(kind);
        let with = |change: &dyn Fn(&mut ProxyConfig)| {
            let mut config = good.clone();
            change(&mut config);
            config
        };
        let mut broken = vec![
            with(&|c| c.host = " ".into()),
            with(&|c| c.port = 0),
            with(&|c| c.port = closed.port()),
            with(&|c| c.port = hangs_up_at.port()),
            // Talks another language, or never says yes.
            with(&|c| c.port = server.address.port()),
            with(&|c| c.host = "unknown.test".into()),
            with(&|c| c.username = Some("someone".into())),
            with(&|c| c.username = None),
        ];
        if kind != ProxyType::Socks4 {
            broken.push(with(&|c| c.password = SavedPassword::Unreadable));
            broken.push(with(&|c| c.password = SavedPassword::None));
        }
        for config in broken {
            let rig = rig();
            // So that going around it would work.
            rig.name("a.test", &[server.address]);
            rig.proxy("A", config.clone());
            let is_proxy_itself = config.port == server.address.port();
            let before = server.connections();
            let result = rig.ask("A", "a.test", server.address.port(), false, millis(400));
            let error = error(result.await);
            assert!(Error::from(error).is_connection(), "{config:?}");
            assert!(!lock(&rig.looked_up).contains(&"a.test".to_owned()));
            sleep(millis(20)).await;
            assert_eq!(
                server.connections() - before,
                usize::from(is_proxy_itself),
                "{config:?}"
            );
            tried += 1;
        }
        // The proxy itself says no.
        let rig = rig();
        rig.name("forbidden.test", &[server.address]);
        rig.proxy("A", good);
        let before = server.connections();
        error(
            rig.ask("A", "forbidden.test", server.address.port(), false, SOON)
                .await,
        );
        sleep(millis(20)).await;
        assert_eq!(server.connections(), before);
    }
    assert_eq!(tried, 38);
    hangs_up.abort();
}

#[tokio::test]
async fn a_wrong_login_has_its_own_message() {
    let server = Server::start(Manner::Greets).await;
    for (proxy_kind, expected) in [
        (ProxyType::Http, ErrorKind::ProxyAuthentication),
        (ProxyType::Https, ErrorKind::ProxyAuthentication),
        (ProxyType::Socks5, ErrorKind::Socks5Authentication),
    ] {
        let rig = rig();
        let proxy = TestProxy::start(proxy_kind, server.address).await;
        let mut config = proxy.config(proxy_kind);
        config.password = SavedPassword::Known(Secret::new("hunter2"));
        rig.proxy("A", config);
        let error = Error::from(error(rig.ask("A", "a.test", 80, false, SOON).await));
        assert_eq!(error.kind(), expected);
        assert!(!format!("{error:?}").contains("hunter2"));
    }
}

#[tokio::test]
async fn a_changed_proxy_counts_from_the_next_connection_and_for_its_network_only() {
    let server = Server::start(Manner::Greets).await;
    let rig = rig();
    let proxy = TestProxy::start(ProxyType::Socks5, server.address).await;
    let direct = rig.to("A", server.address).await.unwrap();
    rig.proxy("A", proxy.config(ProxyType::Socks5));
    assert!(
        rig.to("A", server.address)
            .await
            .unwrap()
            .info
            .through_proxy
    );
    assert!(
        !rig.to("B", server.address)
            .await
            .unwrap()
            .info
            .through_proxy
    );
    rig.connector.proxies.set([]);
    assert!(
        !rig.to("A", server.address)
            .await
            .unwrap()
            .info
            .through_proxy
    );
    drop(direct);
}

/// A proxy that isn't on this computer is reached over the network's own adapter.
#[tokio::test]
async fn a_proxy_elsewhere_is_reached_over_the_network() {
    let rig = rig();
    rig.proxy("A", proxy_config(ProxyType::Http, "192.0.2.1", 8080));
    let failure = error(rig.ask("A", "a.test", 80, false, SOON).await);
    // Tied to the loopback adapter, there is no way to it.
    assert!(matches!(failure, NetError::Connect(_)), "{failure:?}");
    // The network and the proxy have no kind of address in common. Waiting may help, so it isn't
    // the error that ends a download's use of the network.
    rig.proxy("A", proxy_config(ProxyType::Http, "2001:db8::1", 8080));
    let failure = error(rig.ask("A", "a.test", 80, false, SOON).await);
    assert!(Error::from(failure).is_connection());
}

#[tokio::test]
async fn certificates_are_checked_through_a_proxy_and_its_own_too() {
    let server = Server::start(Manner::GreetsOverTls).await;
    let rig = rig();
    let proxy = TestProxy::start(ProxyType::Https, server.address).await;
    rig.proxy("A", proxy.config(ProxyType::Https));
    let result = rig.ask("A", "other.test", 443, true, SOON).await;
    assert_eq!(kind(result), ErrorKind::Certificate);
    assert_eq!(lock(&proxy.asked).len(), 1);
    // The same proxy under a name its certificate isn't for: it never hears the login.
    rig.name("proxy.test", &[proxy.address]);
    rig.proxy("A", proxy_config(ProxyType::Https, "proxy.test", 443));
    let result = rig.ask("A", "localhost", 443, true, SOON).await;
    assert_eq!(kind(result), ErrorKind::Certificate);
    assert_eq!(lock(&proxy.asked).len(), 1);
}

#[tokio::test]
async fn nothing_connects_for_a_request_that_cannot_work() {
    static LOOKUPS: AtomicU32 = AtomicU32::new(0);
    let mut rig = rig();
    rig.connector.names = Resolver::new(Arc::new(|_, _| {
        LOOKUPS.fetch_add(1, Ordering::SeqCst);
        Ok(Vec::new())
    }));
    let network = NetworkId::from("A");
    let request = |host| ConnectRequest {
        via: Via::Network(&network),
        host,
        port: 443,
        tls: Some(TlsRequest {
            name: "not a name",
            alpn: Alpn::None,
            sessions: None,
        }),
        send_buffer: None,
        deadline: Instant::now() + SOON,
    };
    let result = rig.connector.connect(request("a.test")).await;
    assert!(matches!(error(result), NetError::Tls(_)));
    let result = rig.ask("A", "a.test\r\nX: y", 80, false, SOON).await;
    assert_eq!(kind(result), ErrorKind::HostNotFound);
    assert_eq!(LOOKUPS.load(Ordering::SeqCst), 0);
}

/// "A" has a proxy, which looks names up itself. "B" has none, and the name isn't known here.
#[tokio::test]
async fn a_name_only_a_proxy_knows_leaves_its_network_usable() {
    let rig = rig();
    rig.proxy("A", proxy_config(ProxyType::Socks5, "127.0.0.1", 9));
    let ask = async |networks: &[&str]| {
        let networks: Vec<_> = networks.iter().map(|&name| NetworkId::from(name)).collect();
        let deadline = Instant::now() + SOON;
        (rig.connector.compatible("inside.test", &networks, deadline)).await
    };
    for networks in [&["A"][..], &["A", "B"], &["B", "A"], &["B", "A", "B"]] {
        assert_eq!(ask(networks).await, Ok(vec!["A".into()]), "{networks:?}");
    }
    let unknown = ask(&["B"]).await.map_err(|error| Error::from(error).kind());
    assert_eq!(unknown, Err(ErrorKind::HostNotFound));
}

/// The server's certificate says its issuer's can be had from http://127.0.0.1:47813/ca.cer.
#[test]
fn checking_a_certificate_asks_nobody_past_the_proxy_and_holds_nothing_up() {
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use std::sync::atomic::AtomicBool;

    let named = std::net::TcpListener::bind("127.0.0.1:47813").unwrap();
    let was_asked = Arc::new(AtomicBool::new(false));
    let asked = was_asked.clone();
    std::thread::spawn(move || {
        while let Ok(asking) = named.accept() {
            asked.store(true, Ordering::SeqCst);
            std::thread::sleep(millis(4000));
            drop(asking);
        }
    });
    let one_thread = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    one_thread.block_on(async {
        let certificate = include_bytes!("../../tests/certs-aia/leaf.der").to_vec();
        let key = include_bytes!("../../tests/certs-aia/leaf-key.der").to_vec();
        let config = rustls::ServerConfig::builder_with_provider(crate::tls::crypto())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.into()],
                PrivatePkcs8KeyDer::from(key).into(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let _ = acceptor.accept(stream).await;
            }
        });
        let mut rig = rig();
        rig.connector.tls = Tls::system().unwrap();
        let proxy = TestProxy::start(ProxyType::Http, address).await;
        rig.proxy("A", proxy.config(ProxyType::Http));
        let begin = Instant::now();
        let error = error(rig.ask("A", "localhost", 443, true, SOON).await);
        assert!(matches!(error, NetError::Certificate(_)), "{error:?}");
        assert!(begin.elapsed() < millis(3000), "{:?}", begin.elapsed());
        assert_eq!(lock(&proxy.asked).len(), 1);
        server.abort();
    });
    assert!(!was_asked.load(Ordering::SeqCst), "asked past the proxy");
}

#[tokio::test]
async fn a_send_buffer_is_as_large_as_asked_for() {
    let route = Route::system(([127, 0, 0, 1], 9).into());
    for bytes in [100_000, 4 << 20] {
        let socket = tied_socket(route, Some(bytes)).unwrap();
        assert_eq!(socket.send_buffer_size().unwrap(), bytes);
    }
}

/// The way there, past the race and with nothing around the socket.
#[tokio::test]
async fn a_connection_can_be_ended_with_an_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rig = rig();
    let address = listener.local_addr().unwrap();
    for reset in [false, true] {
        let (conn, server) = tokio::join!(rig.to("A", address), listener.accept());
        let conn = conn.unwrap();
        conn.reset.set(reset);
        drop(conn);
        let read = server.unwrap().0.read_u8().await.unwrap_err();
        let expected = match reset {
            true => std::io::ErrorKind::ConnectionReset,
            false => std::io::ErrorKind::UnexpectedEof,
        };
        assert_eq!(read.kind(), expected);
    }
}
