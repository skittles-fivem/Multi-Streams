//! The bridge from outside, over real connections, with a pretend app behind it.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use multi_streams_types::future::BoxFuture;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use crate::server::extension_origin;
use crate::{Bridge, BridgeTimings, EXTENSION_ID, Host, Offer, PORTS, open};

const PATIENCE: Duration = Duration::from_secs(20);

/// What a link leads to is in its own words.
#[derive(Default)]
struct App {
    here: AtomicUsize,
    looked: AtomicUsize,
    /// Looks that nobody waited for in the end.
    dropped: Arc<AtomicUsize>,
    taken: Mutex<Vec<String>>,
    go_on: Arc<Notify>,
}

/// Counts itself if it is dropped rather than [ended](Self::end).
struct Look(Arc<AtomicUsize>);

impl Look {
    fn end(self) {
        std::mem::forget(self);
    }
}

impl Drop for Look {
    fn drop(&mut self) {
        self.0.fetch_add(1, SeqCst);
    }
}

impl Host for App {
    type Found = String;

    fn extension_is_here(&self) {
        self.here.fetch_add(1, SeqCst);
    }

    fn look(&self, offer: Offer) -> BoxFuture<'static, Result<String, String>> {
        self.looked.fetch_add(1, SeqCst);
        let look = Look(self.dropped.clone());
        let go_on = self.go_on.clone();
        Box::pin(async move {
            if offer.url.contains("slow") {
                go_on.notified().await;
            }
            look.end();
            if offer.url.contains("missing") {
                return Err("The file isn’t “there”.".to_owned());
            }
            Ok(offer.url)
        })
    }

    fn take(&self, found: String) -> BoxFuture<'static, bool> {
        let is_kept = !found.contains("quitting");
        let is_slow = found.contains("hesitate");
        self.taken.lock().unwrap().push(found);
        Box::pin(async move {
            if is_slow {
                std::future::pending::<()>().await;
            }
            is_kept
        })
    }
}

struct Rig {
    app: Arc<App>,
    bridge: Bridge,
}

fn quick() -> BridgeTimings {
    BridgeTimings {
        look: Duration::from_millis(1500),
        token: Duration::from_millis(1500),
        confirmed: Duration::from_millis(1500),
        answers: Duration::from_millis(100),
        take: Duration::from_millis(300),
        request: Duration::from_millis(500),
    }
}

impl Rig {
    fn new() -> Self {
        Self::with(quick())
    }

    fn with(timings: BridgeTimings) -> Self {
        let app = Arc::new(App::default());
        let bridge = open(app.clone(), &[0], "1.2.3", timings).unwrap();
        Self { app, bridge }
    }

    fn address(&self) -> SocketAddr {
        ([127, 0, 0, 1], self.bridge.port()).into()
    }

    /// Sends exactly this, and gives back all that comes.
    async fn raw(&self, request: &[u8]) -> io::Result<String> {
        let mut stream = TcpStream::connect(self.address()).await?;
        stream.write_all(request).await?;
        read(&mut stream).await
    }

    /// A request with these headers besides the ones it needs.
    fn request(&self, first: &str, headers: &[(&str, &str)], body: &str) -> String {
        let mut request = format!("{first} HTTP/1.1\r\n");
        if !headers.iter().any(|(name, _)| *name == "Host") {
            request += &format!("Host: 127.0.0.1:{}\r\n", self.bridge.port());
        }
        for (name, value) in headers {
            request += &format!("{name}: {value}\r\n");
        }
        if !body.is_empty() {
            request += &format!("Content-Length: {}\r\n", body.len());
        }
        request + "\r\n" + body
    }

    async fn ask(&self, first: &str, headers: &[(&str, &str)], body: &str) -> Answer {
        let request = self.request(first, headers, body);
        Answer::new(self.raw(request.as_bytes()).await.unwrap())
    }

    /// As the extension does.
    async fn post(&self, path: &str, body: &str) -> Answer {
        let first = format!("POST {path}");
        self.ask(&first, &from_extension(&extension_origin()), body)
            .await
    }

    async fn token(&self, link: &str) -> String {
        let answer = self.post("/add", &offer(link)).await;
        assert_eq!(answer.status, 200, "{}", answer.text);
        let body: serde_json::Value = serde_json::from_str(answer.body()).unwrap();
        body["token"].as_str().unwrap().to_owned()
    }

    async fn confirm(&self, token: &str) -> u16 {
        let body = format!("{{\"token\":\"{token}\"}}");
        self.post("/confirm", &body).await.status
    }

    fn taken(&self) -> Vec<String> {
        self.app.taken.lock().unwrap().clone()
    }

    fn looked(&self) -> usize {
        self.app.looked.load(SeqCst)
    }

    fn here(&self) -> usize {
        self.app.here.load(SeqCst)
    }
}

fn from_extension(origin: &str) -> [(&str, &str); 2] {
    [("Origin", origin), ("Content-Type", "application/json")]
}

fn offer(link: &str) -> String {
    format!("{{\"url\":\"https://files.test/{link}\"}}")
}

async fn read(stream: &mut TcpStream) -> io::Result<String> {
    let mut answer = Vec::new();
    timeout(PATIENCE, stream.read_to_end(&mut answer))
        .await
        .expect("the connection stays open")?;
    Ok(String::from_utf8(answer).unwrap())
}

struct Answer {
    status: u16,
    text: String,
}

impl Answer {
    fn new(text: String) -> Self {
        let status = text.split(' ').nth(1).unwrap_or_default();
        Self {
            status: status.parse().unwrap_or_else(|_| panic!("{text:?}")),
            text,
        }
    }

    fn header(&self, name: &str) -> Option<&str> {
        let head = self.text.split("\r\n\r\n").next().unwrap();
        head.lines().find_map(|line| {
            let (found, value) = line.split_once(": ")?;
            found.eq_ignore_ascii_case(name).then_some(value)
        })
    }

    fn body(&self) -> &str {
        self.text.split_once("\r\n\r\n").unwrap().1
    }
}

async fn until(is_so: impl Fn() -> bool) {
    let waiting = async {
        while !is_so() {
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(PATIENCE, waiting).await.expect("it never came");
}

#[test]
fn the_extensions_id_is_the_one_its_key_makes() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../extension/manifest.json");
    let manifest = std::fs::read(path).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
    let key = STANDARD.decode(manifest["key"].as_str().unwrap()).unwrap();
    let digits = Sha256::digest(key);
    let digits = digits[..16].iter().flat_map(|byte| [byte >> 4, byte & 15]);
    let id: String = digits.map(|digit| char::from(b'a' + digit)).collect();
    assert_eq!(id, EXTENSION_ID);
}

#[test]
fn the_extension_asks_at_the_same_ports() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../extension/app.js");
    let script = std::fs::read_to_string(path).unwrap();
    let ports = PORTS.map(|port| port.to_string()).join(", ");
    assert!(script.contains(&format!("[{ports}]")), "not {ports}");
}

#[tokio::test]
async fn a_link_is_looked_at_then_taken_once_the_browsers_copy_is_gone() {
    let rig = Rig::new();
    let token = rig.token("a.zip").await;
    assert_eq!(token.len(), 32);
    assert!(rig.taken().is_empty());
    assert_eq!(rig.confirm(&token).await, 200);
    assert_eq!(rig.taken(), ["https://files.test/a.zip"]);
    // Once, however often the extension has to ask whether it was.
    assert_eq!(rig.confirm(&token).await, 200);
    assert_eq!(rig.taken().len(), 1);
}

#[tokio::test]
async fn a_confirm_whose_answer_was_missed_gets_the_same_one_again() {
    let rig = Rig::new();
    for (link, status) in [("a.zip", 200), ("quitting", 410), ("hesitate", 200)] {
        let token = rig.token(link).await;
        let before = rig.taken().len();
        let mut stream = TcpStream::connect(rig.address()).await.unwrap();
        let body = format!("{{\"token\":\"{token}\"}}");
        let origin = extension_origin();
        let request = rig.request("POST /confirm", &from_extension(&origin), &body);
        stream.write_all(request.as_bytes()).await.unwrap();
        until(|| rig.taken().len() == before + 1).await;
        drop(stream);
        for _ in 0..2 {
            assert_eq!(rig.confirm(&token).await, status, "{link}");
        }
        assert_eq!(rig.taken().len(), before + 1, "{link} was taken again");
    }
}

#[tokio::test]
async fn what_became_of_a_token_is_forgotten_in_the_end() {
    let rig = Rig::with(BridgeTimings {
        confirmed: Duration::from_millis(100),
        ..quick()
    });
    let token = rig.token("a.zip").await;
    assert_eq!(rig.confirm(&token).await, 200);
    sleep(Duration::from_millis(400)).await;
    assert_eq!(rig.confirm(&token).await, 410);
    assert_eq!(rig.taken().len(), 1);
}

#[tokio::test]
async fn links_can_be_offered_first_and_asked_about_together() {
    let rig = Rig::new();
    let later = async |link: &str| {
        let body = format!("{{\"url\":\"https://files.test/{link}\",\"later\":true}}");
        let answer = rig.post("/add", &body).await;
        assert_eq!(answer.status, 202);
        let said: serde_json::Value = serde_json::from_str(answer.body()).unwrap();
        said["token"].as_str().unwrap().to_owned()
    };
    let answers = async |tokens: &[&str]| {
        let body = serde_json::json!({ "tokens": tokens }).to_string();
        let answer = rig.post("/answers", &body).await;
        assert_eq!(answer.status, 200);
        let mut said: serde_json::Value = serde_json::from_str(answer.body()).unwrap();
        said["answers"].take()
    };
    let slow = later("slow").await;
    assert_eq!(rig.confirm(&slow).await, 410, "nobody has looked at it");
    let began = std::time::Instant::now();
    assert_eq!(answers(&[&slow]).await, serde_json::json!({}));
    assert!(began.elapsed() >= quick().answers);
    let (good, missing) = (later("good").await, later("missing").await);
    let why = serde_json::json!({ "reason": "The file isn’t “there”." });
    let mut open = vec![&*good, &*missing, &*slow];
    let mut found = serde_json::Map::new();
    while found.len() < 2 {
        let serde_json::Value::Object(more) = answers(&open).await else {
            panic!("no object");
        };
        open.retain(|token| !more.contains_key(*token));
        found.extend(more);
    }
    assert_eq!(
        (&found[&good], &found[&missing]),
        (&serde_json::json!({}), &why)
    );
    assert_eq!(rig.confirm(&missing).await, 410);
    assert_eq!(rig.confirm(&good).await, 200);
    // The answer comes as soon as there is one.
    let open = [&*slow];
    let (slows, ()) = tokio::join!(answers(&open), async {
        sleep(Duration::from_millis(20)).await;
        rig.app.go_on.notify_one();
    });
    assert_eq!(slows[&slow], serde_json::json!({}));
    assert_eq!(rig.confirm(&slow).await, 200);
    // One from before the app was started again, say.
    let unknown = "0".repeat(32);
    assert!(answers(&[&unknown]).await[&unknown]["reason"].is_string());
    for bad in ["{}", "{\"tokens\":[1]}", "{\"tokens\":\"a\"}"] {
        assert_eq!(rig.post("/answers", bad).await.status, 400, "{bad}");
    }
}

#[tokio::test]
async fn a_look_that_takes_too_long_is_told_later_too() {
    let rig = Rig::with(BridgeTimings {
        look: Duration::from_millis(50),
        answers: PATIENCE,
        ..quick()
    });
    let body = "{\"url\":\"https://files.test/slow\",\"later\":true}";
    let answer = rig.post("/add", body).await;
    let token = answer.body().split('"').nth(3).unwrap().to_owned();
    let body = format!("{{\"tokens\":[\"{token}\"]}}");
    let answer = rig.post("/answers", &body).await;
    assert!(answer.body().contains("too long"), "{}", answer.text);
}

#[tokio::test]
async fn a_token_is_good_for_a_short_while_only() {
    let rig = Rig::with(BridgeTimings {
        token: Duration::from_millis(100),
        ..quick()
    });
    let token = rig.token("a.zip").await;
    sleep(Duration::from_millis(400)).await;
    assert_eq!(rig.confirm(&token).await, 410);
    assert!(rig.taken().is_empty());
}

#[tokio::test]
async fn what_is_no_token_confirms_nothing() {
    let rig = Rig::new();
    rig.token("a.zip").await;
    for body in ["{}", "{\"token\":1}", "{\"token\":\"\"}", "[]", "nonsense"] {
        assert_eq!(rig.post("/confirm", body).await.status, 410, "{body}");
    }
    assert_eq!(rig.confirm(&"0".repeat(32)).await, 410);
    assert!(rig.taken().is_empty());
}

#[tokio::test]
async fn a_confirm_sent_twice_at_once_is_taken_once() {
    let rig = Rig::new();
    for _ in 0..20 {
        let token = rig.token("a.zip").await;
        let both = tokio::join!(rig.confirm(&token), rig.confirm(&token));
        assert_eq!(both, (200, 200));
    }
    assert_eq!(rig.taken().len(), 20);
}

#[tokio::test]
async fn a_refused_link_says_why() {
    let rig = Rig::new();
    let answer = rig.post("/add", &offer("missing")).await;
    assert_eq!(answer.status, 422);
    assert_eq!(answer.body(), "{\"reason\":\"The file isn’t “there”.\"}");
    assert_eq!(answer.header("content-type"), Some("application/json"));
}

#[tokio::test]
async fn an_app_that_cant_keep_the_link_says_so_and_a_slow_one_goes_ahead() {
    let rig = Rig::new();
    let token = rig.token("quitting").await;
    assert_eq!(rig.confirm(&token).await, 410);
    let token = rig.token("hesitate").await;
    assert_eq!(rig.confirm(&token).await, 200);
    assert_eq!(rig.taken().len(), 2);
}

#[tokio::test]
async fn a_look_has_its_time_and_holds_up_nobody_else() {
    let rig = Rig::with(BridgeTimings {
        look: Duration::from_millis(300),
        ..quick()
    });
    let slow = offer("slow");
    let slow = rig.post("/add", &slow);
    let others = async {
        until(|| rig.looked() == 1).await;
        let token = rig.token("quick").await;
        assert_eq!(rig.confirm(&token).await, 200);
        assert_eq!(
            rig.app.dropped.load(SeqCst),
            0,
            "it waited for the slow one"
        );
    };
    let (slow, ()) = tokio::join!(slow, others);
    assert_eq!(slow.status, 422);
    assert!(slow.body().contains("took too long"), "{}", slow.text);
    assert_eq!(rig.app.dropped.load(SeqCst), 1);
}

#[tokio::test]
async fn a_look_ends_when_the_browser_goes() {
    let rig = Rig::with(BridgeTimings {
        look: PATIENCE,
        ..quick()
    });
    let mut stream = TcpStream::connect(rig.address()).await.unwrap();
    let request = rig.request(
        "POST /add",
        &from_extension(&extension_origin()),
        &offer("slow"),
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    until(|| rig.looked() == 1).await;
    drop(stream);
    until(|| rig.app.dropped.load(SeqCst) == 1).await;
    assert!(rig.taken().is_empty());
}

// --- who may ask --------------------------------------------------------------------------------

#[tokio::test]
async fn only_the_extension_may_post() {
    let rig = Rig::new();
    let own = extension_origin();
    let json = ("Content-Type", "application/json");
    let upper = own.to_uppercase();
    let longer = format!("{own}.evil.test");
    let slash = format!("{own}/");
    let other = format!("chrome-extension://{}", "a".repeat(32));
    for headers in [
        &[json][..],
        &[json, ("Origin", "")],
        &[json, ("Origin", "null")],
        &[json, ("Origin", "https://files.test")],
        &[json, ("Origin", "http://127.0.0.1:19388")],
        &[json, ("Origin", &other)],
        &[json, ("Origin", &upper)],
        &[json, ("Origin", &longer)],
        &[json, ("Origin", &slash)],
        &[json, ("Origin", &own), ("Origin", &own)],
        &[json, ("Origin", &own), ("Origin", "https://files.test")],
    ] {
        for path in ["/add", "/answers", "/confirm", "/ping", "/"] {
            let answer = rig.ask(&format!("POST {path}"), headers, &offer("a")).await;
            assert_eq!(answer.status, 403, "{path} {headers:?}");
            assert_eq!(answer.body(), "");
            assert_eq!(answer.header("access-control-allow-origin"), None);
        }
    }
    assert_eq!(rig.looked(), 0);
    assert_eq!(rig.here(), 0);
}

#[tokio::test]
async fn a_name_that_was_made_to_lead_here_gets_nothing() {
    let rig = Rig::new();
    let own = extension_origin();
    let port = rig.bridge.port();
    let elsewhere = format!("127.0.0.1:{}", port ^ 1);
    let evil = format!("evil.test:{port}");
    let two = format!("127.0.0.1:{port}, evil.test");
    for host in [&*elsewhere, &evil, &two, "127.0.0.1", "localhost", "", "0"] {
        let headers = [("Host", host), ("Origin", &own)];
        let answer = rig.ask("GET /ping", &headers, "").await;
        assert_eq!(answer.status, 403, "{host}");
        assert_eq!(answer.header("access-control-allow-origin"), None);
    }
    // Two of them, or none.
    let right = format!("127.0.0.1:{port}");
    let headers = [("Host", &*right), ("Host", &*evil)];
    assert_eq!(rig.ask("GET /ping", &headers, "").await.status, 403);
    let none = rig.raw(b"GET /ping HTTP/1.1\r\n\r\n").await.unwrap();
    assert!(!none.contains("multi-streams"), "{none}");
    let named = format!("localhost:{port}");
    let answer = rig.ask("GET /ping", &[("Host", &named)], "").await;
    assert_eq!(answer.status, 200);
    assert_eq!(rig.here(), 0);
}

#[tokio::test]
async fn a_ping_says_who_is_here() {
    let rig = Rig::new();
    let own = extension_origin();
    let answer = rig.ask("GET /ping", &[("Origin", &own)], "").await;
    assert_eq!(answer.status, 200);
    let said: serde_json::Value = serde_json::from_str(answer.body()).unwrap();
    let right = serde_json::json!({ "app": "multi-streams", "version": "1.2.3", "api": 1 });
    assert_eq!(said, right);
    assert_eq!(answer.header("access-control-allow-origin"), Some(&*own));
    assert_eq!(answer.header("vary"), Some("Origin"));
    assert_eq!(rig.here(), 1);
    // As Chrome sends the extension's.
    let as_chrome = [("Sec-Fetch-Site", "none"), ("Sec-Fetch-Mode", "cors")];
    assert_eq!(rig.ask("GET /ping", &as_chrome, "").await.status, 200);
    assert_eq!(rig.here(), 2);
}

#[tokio::test]
async fn neither_a_page_nor_a_typed_address_counts_as_the_extension() {
    let rig = Rig::new();
    for (site, mode, status) in [
        ("cross-site", "no-cors", 403),
        ("same-site", "no-cors", 403),
        ("same-origin", "cors", 403),
        ("none", "navigate", 200),
    ] {
        let headers = [("Sec-Fetch-Site", site), ("Sec-Fetch-Mode", mode)];
        let answer = rig.ask("GET /ping", &headers, "").await;
        assert_eq!(answer.status, status, "{site}");
        assert_eq!(answer.header("access-control-allow-origin"), None);
    }
    assert_eq!(rig.ask("GET /ping", &[], "").await.status, 200);
    let page = [("Origin", "https://files.test")];
    assert_eq!(rig.ask("GET /ping", &page, "").await.status, 403);
    assert_eq!(rig.here(), 0);
}

#[tokio::test]
async fn a_question_beforehand_is_answered_to_the_extension_alone() {
    let rig = Rig::new();
    let own = extension_origin();
    let asked = [
        ("Origin", &*own),
        ("Access-Control-Request-Method", "POST"),
        ("Access-Control-Request-Headers", "content-type"),
        ("Access-Control-Request-Private-Network", "true"),
    ];
    let answer = rig.ask("OPTIONS /add", &asked, "").await;
    assert_eq!(answer.status, 204);
    assert_eq!(answer.header("access-control-allow-origin"), Some(&*own));
    let allowed = |name: &str| answer.header(&format!("access-control-allow-{name}"));
    assert_eq!(allowed("headers"), Some("Content-Type"));
    assert_eq!(allowed("methods"), Some("GET, POST"));
    assert_eq!(allowed("private-network"), Some("true"));
    assert_eq!(allowed("local-network"), None);
    for origin in ["https://files.test", "null"] {
        let mut asked = asked;
        asked[0].1 = origin;
        let answer = rig.ask("OPTIONS /add", &asked, "").await;
        assert_eq!(answer.status, 403);
        assert_eq!(answer.header("access-control-allow-private-network"), None);
    }
    assert_eq!(rig.ask("OPTIONS /add", &asked[1..], "").await.status, 403);
}

// --- what is asked ------------------------------------------------------------------------------

#[tokio::test]
async fn a_post_must_say_that_it_is_json() {
    let rig = Rig::new();
    let own = extension_origin();
    for kind in [
        "text/plain",
        "application/jsonp",
        "application/x-www-form-urlencoded",
        "",
    ] {
        let headers = [("Origin", &*own), ("Content-Type", kind)];
        for path in ["/add", "/nothing"] {
            let answer = rig
                .ask(&format!("POST {path}"), &headers, &offer("a"))
                .await;
            assert_eq!(answer.status, 415, "{kind}");
        }
    }
    let headers = [("Origin", &*own)];
    assert_eq!(
        rig.ask("POST /add", &headers, &offer("a")).await.status,
        415
    );
    for kind in ["application/json; charset=utf-8", "Application/JSON"] {
        let headers = [("Origin", &*own), ("Content-Type", kind)];
        assert_eq!(
            rig.ask("POST /add", &headers, &offer("a")).await.status,
            200
        );
    }
}

#[tokio::test]
async fn anything_else_is_not_there() {
    let rig = Rig::new();
    let own = extension_origin();
    let headers = from_extension(&own);
    for first in [
        "GET /",
        "GET /add",
        "GET /ping/",
        "PUT /add",
        "DELETE /ping",
        "POST /ping",
    ] {
        assert_eq!(rig.ask(first, &headers, "").await.status, 404, "{first}");
    }
    // What follows the path doesn't matter.
    assert_eq!(rig.ask("GET /ping?a=b", &headers, "").await.status, 200);
    let unnamed = rig.ask("GET /add", &[], "").await;
    assert_eq!(unnamed.status, 403);
}

#[tokio::test]
async fn bad_json_is_refused_without_a_look() {
    let rig = Rig::new();
    for body in [
        "{",
        "null",
        "\"a\"",
        "{\"url\":null}",
        "{\"url\":\"magnet:?xt=1\"}",
    ] {
        assert_eq!(rig.post("/add", body).await.status, 400, "{body}");
    }
    assert_eq!(rig.looked(), 0);
    assert_eq!(rig.here(), 0);
}

#[tokio::test]
async fn a_large_body_is_refused_and_one_at_the_limit_is_read() {
    let rig = Rig::new();
    let start = "{\"url\":\"https://files.test/a\",\"more\":\"";
    let of = |size: usize| {
        let filler = "x".repeat(size - start.len() - 2);
        format!("{start}{filler}\"}}")
    };
    assert_eq!(rig.post("/add", &of(64 * 1024)).await.status, 200);
    let own = extension_origin();
    let headers = from_extension(&own);
    // The end of the connection can overtake the answer, as nobody reads the rest of the body.
    let refused = |answer: io::Result<String>| match answer {
        Ok(text) => text.is_empty() || Answer::new(text).status == 400,
        Err(_) => true,
    };
    for size in [64 * 1024 + 1, 5_000_000] {
        let request = rig.request("POST /add", &headers, &of(size));
        assert!(refused(rig.raw(request.as_bytes()).await), "{size}");
    }
    // One that doesn't say how long it is.
    let mut chunked = rig.request("POST /add", &headers, "").trim_end().to_owned();
    chunked += "\r\nTransfer-Encoding: chunked\r\n\r\n";
    for _ in 0..40 {
        chunked += &format!("1000\r\n{}\r\n", "x".repeat(4096));
    }
    chunked += "0\r\n\r\n";
    assert!(refused(rig.raw(chunked.as_bytes()).await));
    assert_eq!(rig.looked(), 1);
}

#[tokio::test]
async fn a_request_that_doesnt_come_to_an_end_is_dropped() {
    let rig = Rig::new();
    let own = extension_origin();
    let whole = rig.request("POST /add", &from_extension(&own), &offer("a"));
    let head = whole.find("\r\n\r\n").unwrap() + 4;
    for end in [0, 10, head - 1, head, whole.len() - 1] {
        let mut stream = TcpStream::connect(rig.address()).await.unwrap();
        stream.write_all(&whole.as_bytes()[..end]).await.unwrap();
        let answer = timeout(Duration::from_secs(5), read(&mut stream)).await;
        let answer = answer.expect("it is still waited for").unwrap_or_default();
        assert!(!answer.contains(" 200 "), "{end}: {answer}");
    }
    // Neither by dripping.
    let mut stream = TcpStream::connect(rig.address()).await.unwrap();
    stream.write_all(&whole.as_bytes()[..head]).await.unwrap();
    let dripping = async {
        for byte in whole.as_bytes()[head..].iter().cycle() {
            if stream.write_all(&[*byte]).await.is_err() {
                return;
            }
            sleep(Duration::from_millis(100)).await;
        }
    };
    let dripping = timeout(Duration::from_secs(8), dripping).await;
    assert!(dripping.is_ok(), "it is still read");
    assert_eq!(rig.looked(), 0);
}

#[tokio::test]
async fn garbage_and_huge_heads_are_dropped() {
    let rig = Rig::new();
    let port = rig.bridge.port();
    let huge = format!(
        "GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {}\r\n\r\n",
        "x".repeat(1 << 20)
    );
    let requests: [&[u8]; 4] = [
        b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03",
        b"\r\n\r\n\r\n\r\n",
        b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
        huge.as_bytes(),
    ];
    for request in requests {
        let answer = rig.raw(request).await.unwrap_or_default();
        assert!(!answer.contains("multi-streams"), "{answer}");
    }
    let own = extension_origin();
    assert_eq!(
        rig.ask("GET /ping", &[("Origin", &own)], "").await.status,
        200
    );
}

#[tokio::test]
async fn silent_connections_dont_keep_the_extension_out_for_long() {
    let rig = Rig::new();
    let mut silent = Vec::new();
    for _ in 0..300 {
        // Those over the most are turned away, and may be before this returns.
        if let Ok(stream) = TcpStream::connect(rig.address()).await {
            silent.push(stream);
        }
    }
    sleep(quick().request + Duration::from_millis(700)).await;
    let token = rig.token("a.zip").await;
    assert_eq!(rig.confirm(&token).await, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_links_at_once_each_get_their_own() {
    let rig = Rig::new();
    let works = (0..100).map(|number| {
        let rig = &rig;
        async move {
            let token = rig.token(&format!("{number}.zip")).await;
            assert_eq!(rig.confirm(&token).await, 200);
        }
    });
    let mut works: Vec<_> = works.map(Box::pin).collect();
    std::future::poll_fn(|cx| {
        works.retain_mut(|work| work.as_mut().poll(cx).is_pending());
        match works.is_empty() {
            true => std::task::Poll::Ready(()),
            false => std::task::Poll::Pending,
        }
    })
    .await;
    let mut taken = rig.taken();
    taken.sort();
    taken.dedup();
    assert_eq!(taken.len(), 100);
}

#[tokio::test]
async fn links_nobody_confirms_dont_fill_the_memory() {
    let rig = Rig::with(BridgeTimings {
        token: PATIENCE,
        ..quick()
    });
    let mut kept = 0;
    let refused = loop {
        let answer = rig.post("/add", &offer("a")).await;
        if answer.status != 200 {
            break answer;
        }
        kept += 1;
        assert!(kept < 1000);
    };
    assert_eq!(refused.status, 422);
}

// --- the port -----------------------------------------------------------------------------------

#[tokio::test]
async fn it_takes_the_first_free_port_and_no_other_program_gets_in_there() {
    let rig = Rig::new();
    let taken = rig.bridge.port();
    let app = Arc::new(App::default());
    let second = open(app.clone(), &[taken, 0], "1", quick()).unwrap();
    assert_ne!(second.port(), taken);
    assert!(open(app.clone(), &[taken, second.port()], "1", quick()).is_err());
    assert!(open(app, &[], "1", quick()).is_err());
    // Even one that asks for it.
    let pushy = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    pushy.set_reuse_address(true).unwrap();
    assert!(pushy.bind(&rig.address().into()).is_err());
}

#[tokio::test]
async fn it_listens_on_this_computer_alone() {
    let rig = Rig::new();
    let port = rig.bridge.port();
    let other = TcpStream::connect(("::1", port));
    let other = timeout(Duration::from_secs(5), other).await;
    assert!(!matches!(other, Ok(Ok(_))));
}

#[tokio::test]
async fn once_stopped_it_takes_nobody_but_answers_who_is_waiting() {
    let rig = Rig::with(BridgeTimings {
        look: PATIENCE,
        ..quick()
    });
    let address = rig.address();
    let mut waiting = TcpStream::connect(address).await.unwrap();
    let request = rig.request(
        "POST /add",
        &from_extension(&extension_origin()),
        &offer("slow"),
    );
    waiting.write_all(request.as_bytes()).await.unwrap();
    until(|| rig.looked() == 1).await;
    let Rig { app, bridge } = rig;
    bridge.stop();
    let refused = async {
        while timeout(Duration::from_secs(5), TcpStream::connect(address))
            .await
            .is_ok_and(|connected| connected.is_ok())
        {
            sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(PATIENCE, refused).await.unwrap();
    app.go_on.notify_one();
    assert_eq!(Answer::new(read(&mut waiting).await.unwrap()).status, 200);
    // And the port is free again.
    drop(open(app, &[address.port()], "1", quick()).unwrap());
}
