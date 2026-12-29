//! The listener, and who may ask what of it.

use std::convert::Infallible;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    CACHE_CONTROL, CONTENT_TYPE, HOST, HeaderMap, HeaderName, HeaderValue, ORIGIN, VARY,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Map, Value, json};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio::time::timeout;

use crate::offer::{read_offer, read_token, read_tokens};
use crate::tokens::{Confirmed, Tokens};
use crate::{API, BridgeTimings, EXTENSION_ID, Host, Offer};

const MAX_BODY: usize = 64 * 1024;
/// Cookies of other servers on this computer may come along.
const MAX_HEAD: usize = 64 * 1024;
/// A browser opens six at most.
const MOST_CONNECTIONS: usize = 128;

const TOO_SLOW: &str = "The server took too long to answer.";
const TOO_MANY: &str = "Multi Streams is busy with other links.";

/// Chrome asks before a request to this computer whether it is wanted. It has had two names for that.
const LOCAL_ACCESS: [(&str, HeaderName); 2] = [
    (
        "access-control-request-private-network",
        HeaderName::from_static("access-control-allow-private-network"),
    ),
    (
        "access-control-request-local-network",
        HeaderName::from_static("access-control-allow-local-network"),
    ),
];

/// The listener. Dropping it stops it.
pub struct Bridge {
    port: u16,
    stop: watch::Sender<bool>,
}

impl Bridge {
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Takes no new connection from here on. What is being asked already gets its answer.
    pub fn stop(self) {
        self.stop.send_replace(true);
    }
}

struct Server<H: Host> {
    host: Arc<H>,
    port: u16,
    version: String,
    timings: BridgeTimings,
    tokens: Tokens<H::Found>,
}

pub(crate) fn open<H: Host>(
    host: Arc<H>,
    ports: &[u16],
    version: &str,
    timings: BridgeTimings,
) -> io::Result<Bridge> {
    let mut opened = Err(io::Error::from(io::ErrorKind::InvalidInput));
    for port in ports {
        opened = bind(*port);
        if opened.is_ok() {
            break;
        }
    }
    let listener = opened?;
    let port = listener.local_addr()?.port();
    let server = Arc::new(Server {
        host,
        port,
        version: version.to_owned(),
        timings,
        tokens: Tokens::new(timings.token, timings.confirmed),
    });
    let (stop, stopped) = watch::channel(false);
    tokio::spawn(accept(server, listener, stopped));
    Ok(Bridge { port, stop })
}

/// On this computer alone, and so that no other program can listen on the same port later: Windows
/// would let one that asks for it, and it would get the sign-ins.
fn bind(port: u16) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_exclusive_address(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)).into())?;
    socket.listen(MOST_CONNECTIONS as i32)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

async fn accept<H: Host>(
    server: Arc<Server<H>>,
    listener: TcpListener,
    mut stopped: watch::Receiver<bool>,
) {
    let free = Arc::new(Semaphore::new(MOST_CONNECTIONS));
    loop {
        let accepted = tokio::select! {
            // It is also over when the bridge was dropped.
            _ = stopped.wait_for(|stopped| *stopped) => return,
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, _)) = accepted else {
            // One that broke off, or no memory for another. It must not spin.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        // One too many is closed at once: waiting ones would keep the extension from its answer.
        let Ok(permit) = free.clone().try_acquire_owned() else {
            continue;
        };
        let server = server.clone();
        tokio::spawn(async move {
            serve(server, stream).await;
            drop(permit);
        });
    }
}

/// One request, and the end of the connection. Kept open, it could be closed here just as the
/// extension uses it again. If the other side goes, what was being done for it is dropped.
async fn serve<H: Host>(server: Arc<Server<H>>, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let timings = server.timings;
    // For one that asks and then doesn't take the answer.
    let longest = 3 * timings.request + timings.look + timings.take;
    let service = service_fn(move |request| {
        let server = server.clone();
        async move { Ok::<_, Infallible>(server.answer(request).await) }
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(timings.request)
        .max_buf_size(MAX_HEAD)
        .keep_alive(false)
        .serve_connection(TokioIo::new(stream), service);
    // Whatever went wrong, the extension sees that nothing came of it.
    let _ = timeout(longest, connection).await;
}

/// Who asks, going by what a browser says and a page can't change.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asker {
    Extension,
    /// No origin. Chrome leaves it out when the extension only reads, but also for some requests of
    /// pages.
    Unnamed,
}

impl<H: Host> Server<H> {
    async fn answer(self: &Arc<Self>, request: Request<Incoming>) -> Response<Full<Bytes>> {
        let Some(asker) = self.asker(request.headers()) else {
            return plain(StatusCode::FORBIDDEN);
        };
        let local = LOCAL_ACCESS.map(|(asked, allowed)| {
            let is_asked = request.headers().get(asked);
            is_asked
                .is_some_and(|value| value == "true")
                .then_some(allowed)
        });
        let is_question = *request.method() == Method::OPTIONS;
        let mut answer = self.route(asker, request).await;
        if asker == Asker::Extension {
            let headers = answer.headers_mut();
            for (name, value) in [
                (ACCESS_CONTROL_ALLOW_HEADERS, "Content-Type"),
                (ACCESS_CONTROL_ALLOW_METHODS, "GET, POST"),
                (VARY, "Origin"),
            ] {
                headers.insert(name, HeaderValue::from_static(value));
            }
            if let Ok(origin) = HeaderValue::from_str(&extension_origin()) {
                headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            }
            for allowed in local.into_iter().flatten().filter(|_| is_question) {
                headers.insert(allowed, HeaderValue::from_static("true"));
            }
        }
        answer
    }

    /// `None` for one that gets nothing.
    fn asker(&self, headers: &HeaderMap) -> Option<Asker> {
        // A page whose own name was made to lead here still says that name.
        let host = only(headers, HOST)?;
        let is_here = ["127.0.0.1", "localhost"]
            .iter()
            .any(|name| host == format!("{name}:{}", self.port));
        if !is_here {
            return None;
        }
        if !headers.contains_key(ORIGIN) {
            return Some(Asker::Unnamed);
        }
        let origin = only(headers, ORIGIN)?;
        (origin == extension_origin()).then_some(Asker::Extension)
    }

    async fn route(
        self: &Arc<Self>,
        asker: Asker,
        request: Request<Incoming>,
    ) -> Response<Full<Bytes>> {
        let is_extension = asker == Asker::Extension;
        let path = request.uri().path();
        if *request.method() == Method::GET && path == "/ping" {
            if !is_extension && is_from_a_page(request.headers()) {
                return plain(StatusCode::FORBIDDEN);
            }
            if is_extension || is_a_programs(request.headers()) {
                self.host.extension_is_here();
            }
            let ping = json!({ "app": "multi-streams", "version": self.version, "api": API });
            return with_json(StatusCode::OK, &ping);
        }
        if !is_extension {
            return plain(StatusCode::FORBIDDEN);
        }
        match *request.method() {
            Method::OPTIONS => return plain(StatusCode::NO_CONTENT),
            Method::POST => {}
            _ => return plain(StatusCode::NOT_FOUND),
        }
        // Anything else a page could send without being asked first.
        if !is_json(request.headers()) {
            return plain(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        match path {
            "/add" => match self.body(request).await {
                Some(body) => self.add(&body).await,
                None => plain(StatusCode::BAD_REQUEST),
            },
            "/answers" => match self.body(request).await {
                Some(body) => self.answers(&body).await,
                None => plain(StatusCode::BAD_REQUEST),
            },
            "/confirm" => match self.body(request).await {
                Some(body) => self.confirm(&body).await,
                None => plain(StatusCode::GONE),
            },
            _ => plain(StatusCode::NOT_FOUND),
        }
    }

    /// `None` if it is too large or too slow, or breaks off.
    async fn body(&self, request: Request<Incoming>) -> Option<Bytes> {
        let body = Limited::new(request.into_body(), MAX_BODY).collect();
        let body = timeout(self.timings.request, body).await.ok()?.ok()?;
        Some(body.to_bytes())
    }

    async fn add(self: &Arc<Self>, body: &[u8]) -> Response<Full<Bytes>> {
        let Some((offer, is_later)) = read_offer(body) else {
            return plain(StatusCode::BAD_REQUEST);
        };
        self.host.extension_is_here();
        if is_later {
            let Some(token) = self.tokens.reserve() else {
                return refused(TOO_MANY);
            };
            let (server, looked_at) = (self.clone(), token.clone());
            tokio::spawn(async move {
                let found = server.look(offer).await;
                server.tokens.settle(&looked_at, found);
            });
            return with_json(StatusCode::ACCEPTED, &json!({ "token": token }));
        }
        let found = match self.look(offer).await {
            Ok(found) => found,
            Err(why) => return refused(&why),
        };
        let Some(token) = self.tokens.reserve() else {
            return refused(TOO_MANY);
        };
        self.tokens.settle(&token, Ok(found));
        with_json(StatusCode::OK, &json!({ "token": token }))
    }

    async fn look(&self, offer: Offer) -> Result<H::Found, String> {
        let look = timeout(self.timings.look, self.host.look(offer)).await;
        look.unwrap_or_else(|_| Err(TOO_SLOW.to_owned()))
    }

    async fn answers(&self, body: &[u8]) -> Response<Full<Bytes>> {
        let Some(tokens) = read_tokens(body) else {
            return plain(StatusCode::BAD_REQUEST);
        };
        let answers = self.tokens.answers(tokens, self.timings.answers).await;
        let answers = answers.into_iter().map(|(token, refused)| {
            let answer = refused.map_or(json!({}), |why| json!({ "reason": why }));
            (token, answer)
        });
        let answers: Map<String, Value> = answers.collect();
        with_json(StatusCode::OK, &json!({ "answers": answers }))
    }

    async fn confirm(&self, body: &[u8]) -> Response<Full<Bytes>> {
        let confirmed = read_token(body).and_then(|token| self.tokens.confirm(&token));
        let mut outcome = match confirmed {
            None => return plain(StatusCode::GONE),
            Some(Confirmed::Before(outcome)) => outcome,
            Some(Confirmed::Now(found, known)) => {
                let outcome = known.subscribe();
                let taken = self.host.take(found);
                // By itself, for one who asks again after this connection broke.
                tokio::spawn(async move { known.send_replace(Some(taken.await)) });
                outcome
            }
        };
        let is_known = outcome.wait_for(Option::is_some);
        let is_kept = match timeout(self.timings.take, is_known).await {
            Ok(Ok(is_kept)) => *is_kept == Some(true),
            // It broke off.
            Ok(Err(_)) => false,
            // Slow, but under way: the browser's copy must not come back beside it.
            Err(_) => true,
        };
        match is_kept {
            true => with_json(StatusCode::OK, &json!({})),
            false => plain(StatusCode::GONE),
        }
    }
}

fn refused(why: &str) -> Response<Full<Bytes>> {
    with_json(StatusCode::UNPROCESSABLE_ENTITY, &json!({ "reason": why }))
}

pub(crate) fn extension_origin() -> String {
    format!("chrome-extension://{EXTENSION_ID}")
}

/// The header's value, if it is there exactly once.
fn only(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    values.next().is_none().then(|| first.to_str().ok())?
}

fn says(headers: &HeaderMap, name: &str, wanted: &[&str]) -> bool {
    let said = headers.get(name).and_then(|value| value.to_str().ok());
    said.is_some_and(|said| wanted.contains(&said))
}

/// A page can ask without an origin, though it never gets to read the answer.
fn is_from_a_page(headers: &HeaderMap) -> bool {
    says(
        headers,
        "sec-fetch-site",
        &["cross-site", "same-site", "same-origin"],
    )
}

/// The extension's own question, as Chrome sends it: of no site, and not somebody typing the address.
fn is_a_programs(headers: &HeaderMap) -> bool {
    says(headers, "sec-fetch-site", &["none"]) && says(headers, "sec-fetch-mode", &["cors"])
}

fn is_json(headers: &HeaderMap) -> bool {
    const JSON: &str = "application/json";
    let Some(said) = only(headers, CONTENT_TYPE) else {
        return false;
    };
    let is_named = said
        .get(..JSON.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(JSON));
    let rest = said.get(JSON.len()..).unwrap_or_default().trim_start();
    is_named && (rest.is_empty() || rest.starts_with(';'))
}

fn plain(status: StatusCode) -> Response<Full<Bytes>> {
    let mut answer = Response::new(Full::default());
    *answer.status_mut() = status;
    answer
}

fn with_json(status: StatusCode, value: &Value) -> Response<Full<Bytes>> {
    let mut answer = Response::new(Full::new(Bytes::from(value.to_string())));
    *answer.status_mut() = status;
    for (name, value) in [
        (CONTENT_TYPE, "application/json"),
        (CACHE_CONTROL, "no-store"),
    ] {
        answer
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    answer
}
