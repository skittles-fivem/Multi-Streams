//! Sending requests, over connections that are kept from one to the next.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::LOCATION;
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Empty};
use hyper::body::{Body, Incoming};
use hyper::client::conn::http1::{self, SendRequest};
use hyper_util::rt::TokioIo;
use multi_streams_net::{ConnectRequest, Connector, NetError, TlsRequest, Via};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::NetworkId;
use tokio::task::AbortHandle;
use tokio::time::{Instant, timeout_at};
use url::Url;

/// More are of no use to one stream: only redirects lead to other hosts.
const MOST_LINES: usize = 4;
/// Sites that set a cookie for each of their partners send far more than the 100 that are usual.
const MOST_HEADERS: usize = 1000;
/// The body of a redirect is read up to this much, to keep its connection.
const SMALL_BODY: usize = 64 * 1024;

/// Its own connections, over one network, one request at a time. Dropping it closes them.
pub struct Client {
    connector: Arc<dyn Connector>,
    /// `None` for the system's own way.
    network: Option<NetworkId>,
    /// The longest that opening a connection may take.
    connect: Duration,
    lines: Vec<(Origin, Line)>,
}

/// What a connection leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    host: String,
    port: u16,
    tls: bool,
}

/// An open connection. Dropping it closes it.
struct Line {
    sender: SendRequest<Empty<Bytes>>,
    driver: AbortHandle,
}

impl Drop for Line {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

/// Why there was no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    NoRoute(Error),
    Connection(Error),
    /// The time was up.
    TimedOut,
    /// It isn't a link that can be asked for.
    Link(Error),
}

/// An answer, its body still to come. The connection is back in its client only once
/// [`Client::keep`] is told so.
pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Incoming,
    origin: Origin,
    line: Line,
}

/// The connection an answer came over.
pub struct Used(Origin, Line);

impl Answer {
    /// Where a redirect leads.
    pub fn location(&self, from: &Url) -> Option<Result<Url, Error>> {
        let location = self.headers.get(LOCATION)?;
        let location = String::from_utf8_lossy(location.as_bytes());
        Some(from.join(&location).map_err(|_| no_link()).and_then(web))
    }

    pub fn into_parts(self) -> (Incoming, Used) {
        (self.body, Used(self.origin, self.line))
    }
}

fn no_link() -> Error {
    Error::new(ErrorKind::InvalidLink, "Invalid URL")
}

/// Only what this can fetch: a redirect to a file on this computer, say, leads nowhere.
fn web(url: Url) -> Result<Url, Error> {
    if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() {
        Ok(url)
    } else {
        Err(no_link())
    }
}

pub fn parse(url: &str) -> Result<Url, Error> {
    Url::parse(url).map_err(|_| no_link()).and_then(web)
}

/// What broke a connection, without what it was used for.
pub fn broken(error: &hyper::Error) -> Error {
    let mut source = std::error::Error::source(error);
    while let Some(inner) = source {
        if let Some(io) = inner.downcast_ref::<std::io::Error>() {
            return Error::from_connection(io);
        }
        source = inner.source();
    }
    if error.is_incomplete_message() || error.is_closed() || error.is_canceled() {
        return Error::new(ErrorKind::ConnectionInterrupted, "Connection closed early");
    }
    Error::new(ErrorKind::Connection, error.to_string())
}

pub fn stalled() -> Error {
    Error::new(
        ErrorKind::ConnectionTimedOut,
        "Connection stalled: no response from server",
    )
}

impl Client {
    pub fn new(
        connector: Arc<dyn Connector>,
        network: Option<NetworkId>,
        connect: Duration,
    ) -> Self {
        Self {
            connector,
            network,
            connect,
            lines: Vec::new(),
        }
    }

    /// Asks for `url`, and waits for the head of the answer.
    ///
    /// A connection the server closed while it lay idle only shows it once it is used. So a kept
    /// one that breaks before any answer gets one more go, on a new one.
    pub async fn get(
        &mut self,
        url: &Url,
        headers: HeaderMap,
        deadline: Instant,
    ) -> Result<Answer, SendError> {
        let origin = Origin {
            host: url.host_str().unwrap_or_default().to_owned(),
            port: url.port_or_known_default().unwrap_or(80),
            tls: url.scheme() == "https",
        };
        let target = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        let mut request = Request::new(Empty::<Bytes>::new());
        *request.method_mut() = Method::GET;
        *request.uri_mut() = target.parse().map_err(|_| SendError::Link(no_link()))?;
        *request.headers_mut() = headers;

        if let Some(at) = self.lines.iter().position(|(to, _)| *to == origin) {
            let (_, line) = self.lines.swap_remove(at);
            match ask(line, request.clone(), deadline).await {
                Ok((answer, line)) => return Ok(Answer::new(answer, origin, line)),
                Err(SendError::TimedOut) => return Err(SendError::TimedOut),
                Err(_) => {}
            }
        }
        let line = self.open(&origin, deadline).await?;
        let (answer, line) = ask(line, request, deadline).await?;
        Ok(Answer::new(answer, origin, line))
    }

    async fn open(&self, origin: &Origin, deadline: Instant) -> Result<Line, SendError> {
        // An IPv6 address comes without its brackets.
        let host = origin.host.trim_matches(['[', ']']);
        let connecting = (Instant::now() + self.connect).min(deadline);
        let conn = self
            .connector
            .connect(ConnectRequest {
                via: self.network.as_ref().map_or(Via::System, Via::Network),
                host,
                port: origin.port,
                tls: origin.tls.then(|| TlsRequest::http(host)),
                send_buffer: None,
                deadline: connecting.into_std(),
            })
            .await
            .map_err(|error| match error {
                NetError::NoRoute { .. } => SendError::NoRoute(error.into()),
                error => SendError::Connection(error.into()),
            })?;
        let (sender, connection) = http1::Builder::new()
            // Some servers know no other way to write them.
            .title_case_headers(true)
            .max_headers(MOST_HEADERS)
            .handshake(TokioIo::new(conn.stream))
            .await
            .map_err(|error| SendError::Connection(broken(&error)))?;
        let driver = tokio::spawn(async move {
            // Whoever waits for an answer is told of an error too.
            let _ = connection.await;
        });
        Ok(Line {
            sender,
            driver: driver.abort_handle(),
        })
    }

    /// The whole body was read: its connection can carry another request.
    pub fn keep(&mut self, used: Used) {
        let Used(origin, line) = used;
        if line.sender.is_closed() {
            return;
        }
        self.lines.retain(|(to, _)| *to != origin);
        self.lines.truncate(MOST_LINES - 1);
        self.lines.push((origin, line));
    }

    /// Reads a body nobody wants, if it is small, so that the connection stays of use. How many
    /// bytes came.
    pub async fn skip(&mut self, answer: Answer, deadline: Instant) -> u64 {
        let (body, used) = answer.into_parts();
        let mut came = 0;
        let read = read_all(body, SMALL_BODY, &mut came);
        if let Ok(Some(_)) = timeout_at(deadline, read).await {
            self.keep(used);
        }
        came
    }
}

impl Answer {
    fn new(answer: Response<Incoming>, origin: Origin, line: Line) -> Self {
        let (head, body) = answer.into_parts();
        Self {
            status: head.status,
            headers: head.headers,
            body,
            origin,
            line,
        }
    }
}

async fn ask(
    mut line: Line,
    request: Request<Empty<Bytes>>,
    deadline: Instant,
) -> Result<(Response<Incoming>, Line), SendError> {
    let answer = async {
        line.sender.ready().await?;
        line.sender.send_request(request).await
    };
    match timeout_at(deadline, answer).await {
        Ok(Ok(answer)) => Ok((answer, line)),
        Ok(Err(error)) => Err(SendError::Connection(broken(&error))),
        Err(_) => Err(SendError::TimedOut),
    }
}

/// `None` if it breaks or is longer than that. `came` counts what arrives, whatever becomes of it.
pub async fn read_all(mut body: Incoming, most: usize, came: &mut u64) -> Option<Vec<u8>> {
    let mut all = Vec::new();
    if body.size_hint().lower() > most as u64 {
        return None;
    }
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.ok()?.into_data() {
            *came += data.len() as u64;
            if all.len() + data.len() > most {
                return None;
            }
            all.extend_from_slice(&data);
        }
    }
    Some(all)
}
