//! A web server on 127.0.0.1 that misbehaves as it is told, one request at a time.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use multi_streams_types::ids::NetworkId;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::rig::runtime;

const PIECE: u64 = 16 * 1024;

/// What a server does wrong with one request.
#[derive(Debug, Clone, PartialEq)]
pub enum Fault {
    Ok,
    /// 200 with the whole file.
    IgnoreRange,
    /// 206 from the start asked for to the end of the file.
    WholeRange,
    /// Sends the right part but names the file's end.
    RangeToEof,
    WrongStart,
    Overlong,
    NoContentRange,
    StallBody,
    StallHeaders,
    /// Closes the connection without a word.
    HangUp,
    Status(u16),
    Busy(u16, String),
    /// Breaks the connection after so many bytes, and that long.
    Cut(u64, Duration),
    /// Ends the answer properly, but too early.
    EndAfter(u64),
    /// So many bytes a second, in small pieces.
    Crawl(u64),
    Redirect(String),
    /// Redirects without saying where to.
    RedirectNowhere,
}

#[derive(Debug, Clone)]
pub struct Request {
    /// From 1.
    pub n: usize,
    pub path: String,
    /// From 1. Not always in the order they were opened.
    pub connection: usize,
    pub network: Option<NetworkId>,
    pub range: Option<(u64, Option<u64>)>,
    pub headers: BTreeMap<String, String>,
}

impl Request {
    /// The first byte it asks for.
    pub fn from(&self) -> u64 {
        self.range.map_or(0, |(from, _)| from)
    }
}

#[derive(Clone)]
pub struct Entry {
    pub request: Request,
    pub fault: Fault,
    pub at: Instant,
    sent: Arc<AtomicU64>,
}

impl Entry {
    /// Bytes of the file it was sent.
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::SeqCst)
    }
}

/// What it serves.
#[derive(Clone)]
pub struct File {
    pub content: Arc<Vec<u8>>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

type Rule = Box<dyn FnMut(&Request) -> Fault + Send>;
type VersionRule = Box<dyn FnMut(&Request) -> Option<File> + Send>;

struct State {
    file: File,
    rule: Rule,
    version: VersionRule,
    ranges: bool,
    content_length: bool,
    disposition: Option<Vec<u8>>,
    /// Bytes a second, for each connection.
    rate: Option<u64>,
    /// For all together, and when the next piece may go.
    shared_rate: Option<u64>,
    shared_next: Instant,
    log: Vec<Entry>,
    open: usize,
    connections: usize,
    /// By the port it comes from, which network a connection goes over.
    networks: Arc<Mutex<BTreeMap<u16, NetworkId>>>,
}

struct Shared {
    state: Mutex<State>,
}

pub struct Origin {
    shared: Arc<Shared>,
    address: SocketAddr,
    accepting: JoinHandle<()>,
}

pub fn content(size: usize, seed: u64) -> Arc<Vec<u8>> {
    let mut random = multi_streams_testkit::Random(seed);
    let mut content = Vec::with_capacity(size + 8);
    while content.len() < size {
        content.extend_from_slice(&random.next_u64().to_le_bytes());
    }
    content.truncate(size);
    Arc::new(content)
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drop for Origin {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

impl Origin {
    pub fn new(size: usize) -> Self {
        Self::serving(content(size, 7), Some("\"v1\""))
    }

    pub fn serving(content: Arc<Vec<u8>>, etag: Option<&str>) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                file: File {
                    content,
                    etag: etag.map(str::to_owned),
                    last_modified: None,
                },
                rule: Box::new(|_| Fault::Ok),
                version: Box::new(|_| None),
                ranges: true,
                content_length: true,
                disposition: None,
                rate: None,
                shared_rate: None,
                shared_next: Instant::now(),
                log: Vec::new(),
                open: 0,
                connections: 0,
                networks: Arc::default(),
            }),
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = shared.clone();
        let accepting = runtime().spawn(async move {
            let listener = TcpListener::from_std(listener).unwrap();
            while let Ok((stream, peer)) = listener.accept().await {
                let shared = server.clone();
                let id = {
                    let mut state = lock(&shared);
                    state.connections += 1;
                    state.open += 1;
                    state.connections
                };
                tokio::spawn(async move {
                    let _ = connection(&shared, stream, peer.port(), id).await;
                    lock(&shared).open -= 1;
                });
            }
        });
        Self {
            shared,
            address,
            accepting,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.shared)
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn file(&self) -> File {
        self.state().file.clone()
    }

    pub fn set_file(&self, content: Arc<Vec<u8>>, etag: Option<&str>) {
        let mut state = self.state();
        state.file.content = content;
        state.file.etag = etag.map(str::to_owned);
    }

    pub fn set_last_modified(&self, date: &str) {
        self.state().file.last_modified = Some(date.to_owned());
    }

    pub fn rule(&self, rule: impl FnMut(&Request) -> Fault + Send + 'static) {
        self.state().rule = Box::new(rule);
    }

    /// Serves some requests as another server behind the same name would.
    pub fn version(&self, version: impl FnMut(&Request) -> Option<File> + Send + 'static) {
        self.state().version = Box::new(version);
    }

    pub fn without_ranges(self) -> Self {
        self.state().ranges = false;
        self
    }

    pub fn without_length(self) -> Self {
        self.state().content_length = false;
        self
    }

    pub fn disposition(self, value: &[u8]) -> Self {
        self.state().disposition = Some(value.to_vec());
        self
    }

    pub fn rate(self, bytes_a_second: u64) -> Self {
        self.set_rate(Some(bytes_a_second));
        self
    }

    pub fn set_rate(&self, bytes_a_second: Option<u64>) {
        self.state().rate = bytes_a_second;
    }

    pub fn shared_rate(self, bytes_a_second: u64) -> Self {
        self.set_shared_rate(Some(bytes_a_second));
        self
    }

    pub fn set_shared_rate(&self, bytes_a_second: Option<u64>) {
        self.state().shared_rate = bytes_a_second;
    }

    pub fn know(&self, networks: Arc<Mutex<BTreeMap<u16, NetworkId>>>) {
        self.state().networks = networks;
    }

    pub fn log(&self) -> Vec<Entry> {
        self.state().log.clone()
    }

    pub fn sent(&self) -> u64 {
        self.log().iter().map(Entry::sent).sum()
    }

    /// Connections that are open now, and all there ever were.
    pub fn connections(&self) -> (usize, usize) {
        let state = self.state();
        (state.open, state.connections)
    }
}

fn parse_range(value: &str) -> Option<(u64, Option<u64>)> {
    let (from, to) = value.strip_prefix("bytes=")?.split_once('-')?;
    Some((from.parse().ok()?, to.parse().ok()))
}

async fn connection(
    shared: &Shared,
    mut stream: TcpStream,
    port: u16,
    connection: usize,
) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let mut buffer = Vec::new();
    loop {
        let end = loop {
            if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            if stream.read_buf(&mut buffer).await? == 0 {
                return Ok(());
            }
        };
        let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
        buffer.drain(..end);
        if !answer(shared, &mut stream, &head, port, connection).await? {
            return Ok(());
        }
    }
}

/// Until the client goes away.
async fn silence(stream: &mut TcpStream) -> std::io::Result<bool> {
    let mut ignored = [0; 64];
    while stream.read(&mut ignored).await? > 0 {}
    Ok(false)
}

/// Whether the connection can go on.
async fn answer(
    shared: &Shared,
    stream: &mut TcpStream,
    head: &str,
    port: u16,
    connection: usize,
) -> std::io::Result<bool> {
    let mut lines = head.split("\r\n");
    let path = lines.next().unwrap().split(' ').nth(1).unwrap().to_owned();
    let headers: BTreeMap<_, _> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let sent = Arc::new(AtomicU64::new(0));
    let (request, fault, file, ranges, content_length, disposition) = {
        let mut state = lock(shared);
        let network = state.networks.lock().unwrap().get(&port).cloned();
        let request = Request {
            n: state.log.len() + 1,
            path,
            connection,
            network,
            range: headers.get("range").and_then(|value| parse_range(value)),
            headers,
        };
        let fault = (state.rule)(&request);
        let file = (state.version)(&request).unwrap_or_else(|| state.file.clone());
        state.log.push(Entry {
            request: request.clone(),
            fault: fault.clone(),
            at: Instant::now(),
            sent: sent.clone(),
        });
        let disposition = state.disposition.clone();
        (
            request,
            fault,
            file,
            state.ranges,
            state.content_length,
            disposition,
        )
    };

    let simple =
        |status: u16, more: &str| format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\n{more}\r\n");
    let short = match &fault {
        Fault::StallHeaders => return silence(stream).await,
        Fault::HangUp => return Ok(false),
        Fault::Status(status) => Some(simple(*status, "")),
        Fault::Busy(status, after) => Some(simple(*status, &format!("Retry-After: {after}\r\n"))),
        Fault::Redirect(to) => Some(simple(302, &format!("Location: {to}\r\n"))),
        Fault::RedirectNowhere => Some(simple(302, "")),
        _ => None,
    };
    if let Some(short) = short {
        stream.write_all(short.as_bytes()).await?;
        return Ok(true);
    }

    let total = file.content.len() as u64;
    let mut from = 0;
    let mut end = total;
    let mut head = Vec::new();
    let ranged = ranges && fault != Fault::IgnoreRange;
    if let (Some((start, last)), true) = (request.range, ranged) {
        if start >= total {
            let refusal = simple(416, &format!("Content-Range: bytes */{total}\r\n"));
            stream.write_all(refusal.as_bytes()).await?;
            return Ok(true);
        }
        from = start;
        if fault != Fault::WholeRange {
            end = last.map_or(total, |last| (last + 1).min(total));
        }
        head.extend_from_slice(b"HTTP/1.1 206 Partial Content\r\n");
        if fault != Fault::NoContentRange {
            let shown = if fault == Fault::WrongStart {
                from + 1
            } else {
                from
            };
            let last = if fault == Fault::RangeToEof {
                total - 1
            } else {
                end - 1
            };
            let range = format!("Content-Range: bytes {shown}-{last}/{total}\r\n");
            head.extend_from_slice(range.as_bytes());
        }
    } else {
        head.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
    }
    if let Some(etag) = &file.etag {
        head.extend_from_slice(format!("ETag: {etag}\r\n").as_bytes());
    }
    if let Some(date) = &file.last_modified {
        head.extend_from_slice(format!("Last-Modified: {date}\r\n").as_bytes());
    }
    if let Some(disposition) = &disposition {
        head.extend_from_slice(b"Content-Disposition: ");
        head.extend_from_slice(disposition);
        head.extend_from_slice(b"\r\n");
    }
    match fault {
        Fault::Overlong => end = (end + 1).min(total),
        Fault::EndAfter(bytes) => end = end.min(from + bytes),
        _ => {}
    }
    let chunked = !content_length || matches!(fault, Fault::Cut(..));
    if chunked {
        head.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
    } else {
        head.extend_from_slice(format!("Content-Length: {}\r\n\r\n", end - from).as_bytes());
    }
    stream.write_all(&head).await?;
    if fault == Fault::StallBody {
        return silence(stream).await;
    }

    let mut position = from;
    let mut due = Instant::now();
    while position < end {
        let (rate, wait) = {
            let mut state = lock(shared);
            let mut wait = Duration::ZERO;
            if let Some(rate) = state.shared_rate {
                let now = Instant::now();
                let next = state.shared_next.max(now);
                wait = next - now;
                state.shared_next = next + Duration::from_secs_f64(PIECE as f64 / rate as f64);
            }
            (state.rate, wait)
        };
        if wait > Duration::ZERO {
            tokio::time::sleep(wait).await;
        }
        let rate = match fault {
            Fault::Crawl(rate) => Some(rate),
            _ => rate,
        };
        let piece = if matches!(fault, Fault::Crawl(_)) {
            256
        } else {
            PIECE
        };
        let mut next = end.min(position + piece);
        if let Fault::Cut(bytes, delay) = fault {
            if position - from >= bytes {
                tokio::time::sleep(delay).await;
                return Ok(false);
            }
            next = next.min(from + bytes);
        }
        let data = &file.content[position as usize..next as usize];
        if chunked {
            stream
                .write_all(format!("{:x}\r\n", data.len()).as_bytes())
                .await?;
        }
        stream.write_all(data).await?;
        if chunked {
            stream.write_all(b"\r\n").await?;
        }
        sent.fetch_add(data.len() as u64, Ordering::SeqCst);
        position = next;
        if let Some(rate) = rate {
            due += Duration::from_secs_f64(data.len() as f64 / rate as f64);
            tokio::time::sleep_until(due.into()).await;
        }
    }
    if chunked {
        stream.write_all(b"0\r\n\r\n").await?;
    }
    Ok(true)
}
