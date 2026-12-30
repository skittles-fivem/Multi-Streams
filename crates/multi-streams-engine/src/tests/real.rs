//! With the real HTTP engine, against a server on 127.0.0.1 whose every answer a test decides.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::thread::sleep;

use multi_streams_http::HttpEngine;
use multi_streams_types::engine::{Command, LinkRequest};
use multi_streams_types::state::DownloadStatus;

use super::*;

/// One request for each connection: `answer` gets its head, and says all there is to say.
fn serve(answer: impl Fn(&str, &mut TcpStream) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let answer = answer.clone();
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                answer(&String::from_utf8_lossy(&head), &mut stream);
                let _ = stream.shutdown(std::net::Shutdown::Write);
                // Until the client has taken it.
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.read(&mut byte);
            });
        }
    });
    format!("http://{address}")
}

fn real(rig: &Rig) -> App {
    let mut parts = rig.parts();
    parts.http = Arc::new(|services| Arc::new(HttpEngine::new(services)));
    App::over(Engine::start(parts).unwrap())
}

/// The bytes a request is for, the last one included.
fn range(head: &str, size: u64) -> (u64, u64) {
    let range = head.split("bytes=").nth(1).expect("no range");
    let (from, to) = range.lines().next().unwrap().split_once('-').unwrap();
    let to = to.parse().unwrap_or(u64::MAX);
    (from.parse().unwrap(), to.min(size - 1))
}

fn part_head((from, to): (u64, u64), size: u64, etag: &str) -> String {
    format!(
        "HTTP/1.1 206 P\r\nETag: {etag}\r\nContent-Range: bytes {from}-{to}/{size}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        to + 1 - from
    )
}

const CHUNKED: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";

fn send(out: &mut TcpStream, head: &str, body: &[u8]) {
    let _ = out.write_all(head.as_bytes());
    let _ = out.write_all(body);
}

fn source(request: &mut StartRequest) -> &mut HttpSource {
    match &mut request.source {
        StartSource::Http(source) => source,
        _ => unreachable!(),
    }
}

fn until_over(app: &mut App, id: DownloadId) {
    app.until("an end", |s| {
        let has_failed = |d: &Download| matches!(d.info.status, DownloadStatus::Failed { .. });
        finished(s, id).is_some() || s.download(id).is_some_and(has_failed)
    });
    let left = app.state().download(id).map(|d| &d.info.status);
    assert!(finished(app.state(), id).is_some(), "{left:?}");
}

#[test]
fn an_unknown_size_that_starts_over_shorter_is_published_as_it_was_served() {
    let new = vec![b'n'; 100_000];
    let served = new.clone();
    let tries = AtomicUsize::new(0);
    let site = serve(move |_, out| {
        let is_first = tries.fetch_add(1, SeqCst) == 0;
        let old = vec![b'o'; 300_000];
        let body = if is_first { &old } else { &served };
        let mut chunk = format!("{:x}\r\n", body.len()).into_bytes();
        chunk.extend(body);
        // The first breaks off.
        chunk.extend(if is_first {
            &b"\r\n"[..]
        } else {
            b"\r\n0\r\n\r\n"
        });
        send(out, CHUNKED, &chunk);
    });
    let rig = Rig::new();
    let mut app = real(&rig);
    let mut request = rig.request(1);
    request.url = format!("{site}/export");
    request.total_bytes = 0;
    *source(&mut request) = HttpSource {
        requested_url: None,
        supports_ranges: false,
        validators: FileValidators::default(),
        ..source(&mut request).clone()
    };
    let id = app.start(request);
    until_over(&mut app, id);
    let got = fs::read(rig.out().join("file-1.bin")).unwrap();
    assert!(got == new, "{} bytes, up to {:?}", got.len(), got.last());
}

#[test]
fn a_page_in_place_of_the_first_part_is_in_no_finished_file() {
    let file = content(0, SIZE);
    let paged = AtomicBool::new(false);
    let site = serve(move |head, out| {
        let (from, to) = range(head, SIZE);
        // Not at the look at the link, but at the first real part.
        if from == 0 && to > 2048 && !paged.swap(true, SeqCst) {
            let page = b"1a\r\n<html>Please wait...</html\r\n0\r\n\r\n";
            return send(out, CHUNKED, page);
        }
        let body = &file[from as usize..=to as usize];
        send(out, &part_head((from, to), SIZE, "\"tag-1\""), body);
    });
    let rig = Rig::new();
    let mut app = real(&rig);
    let link = LinkRequest {
        url: format!("{site}/file"),
        browser: None,
    };
    let probe = app.wait(app.engine.probe(link)).unwrap().probe;
    let mut request = rig.request(1);
    request.url = probe.final_url;
    source(&mut request).requested_url = Some(probe.requested_url);
    source(&mut request).validators = probe.validators;
    let id = app.start(request);
    until_over(&mut app, id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn a_new_link_before_the_first_byte_works_whatever_its_label() {
    let file = content(0, SIZE);
    let site = serve(move |head, out| {
        if head.starts_with("GET /old") {
            let gone = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            return send(out, gone, b"");
        }
        let (from, to) = range(head, SIZE);
        let body = &file[from as usize..=to as usize];
        send(out, &part_head((from, to), SIZE, "\"mirror\""), body);
    });
    let rig = Rig::new();
    let mut app = real(&rig);
    let mut request = rig.request(1);
    request.url = format!("{site}/old");
    source(&mut request).requested_url = None;
    let id = app.start(request);
    app.done(Command::Pause(id));
    app.until_paused(id);
    let link = LinkRequest {
        url: format!("{site}/new"),
        browser: None,
    };
    let force = false;
    app.done(Command::Relink { id, link, force });
    until_over(&mut app, id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

/// A site whose links run out, and that takes its time to give a fresh one.
#[derive(Default)]
struct Site {
    /// The links that are good now.
    pass: AtomicUsize,
    is_slow: AtomicBool,
    asked: AtomicUsize,
}

const BIG: u64 = 12 * MIB;

fn a_link_runs_out(meanwhile: impl FnOnce(&App, DownloadId)) {
    let site = Arc::new(Site::default());
    let own = site.clone();
    let url = serve(move |head, out| {
        let path = head.split(' ').nth(1).unwrap();
        if path == "/get" {
            own.asked.fetch_add(1, SeqCst);
            if own.is_slow.load(SeqCst) {
                sleep(Duration::from_millis(1500));
            }
            let pass = own.pass.load(SeqCst);
            let to = format!(
                "HTTP/1.1 302 F\r\nLocation: /file?{pass}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            return send(out, &to, b"");
        }
        let is_good = || path == format!("/file?{}", own.pass.load(SeqCst));
        if !is_good() {
            let no = "HTTP/1.1 403 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            return send(out, no, b"");
        }
        let (mut at, to) = range(head, BIG);
        send(out, &part_head((at, to), BIG, "\"tag-1\""), b"");
        while at <= to && is_good() {
            let length = (to + 1 - at).min(16 * 1024);
            if out.write_all(&content(at, length)).is_err() {
                return;
            }
            at += length;
            sleep(Duration::from_millis(5));
        }
    });
    let rig = Rig::new();
    let mut app = real(&rig);
    let mut request = rig.request(1);
    request.url = format!("{url}/file?0");
    request.total_bytes = BIG;
    source(&mut request).requested_url = Some(format!("{url}/get"));
    source(&mut request).streams = Streams::fixed(4).unwrap();
    let id = app.start(request);
    app.until("some of it", |s| {
        s.download(id)
            .is_some_and(|d| d.info.bytes_downloaded > MIB)
    });
    site.is_slow.store(true, SeqCst);
    site.pass.fetch_add(1, SeqCst);
    let end = Instant::now() + PATIENCE;
    while site.asked.load(SeqCst) == 0 {
        assert!(Instant::now() < end, "never asked");
        sleep(Duration::from_millis(5));
    }
    meanwhile(&app, id);
    until_over(&mut app, id);
    assert_whole(&rig.out().join("file-1.bin"), BIG);
}

#[test]
fn a_link_that_runs_out_is_renewed() {
    a_link_runs_out(|_, _| {});
}

#[test]
fn a_link_is_renewed_for_the_run_that_waits_for_it_and_not_only_for_the_one_that_asked() {
    a_link_runs_out(|app, id| {
        app.done(Command::Pause(id));
        sleep(Duration::from_millis(200));
        app.done(Command::Resume(id));
    });
}

/// Bytes that came in, by the app's own count, for a file fetched under a limit.
fn counted_under_a_limit(streams: u32, networks: &[&str]) -> u64 {
    let file = content(0, LIMITED);
    let url = serve(move |head, out| {
        let (from, to) = range(head, LIMITED);
        let body = &file[from as usize..=to as usize];
        send(out, &part_head((from, to), LIMITED, "\"tag-1\""), body);
    });
    let rig = Rig::new();
    let mut app = real(&rig);
    app.set(SettingsPatch {
        speed_limit: Some(NonZeroU64::new(4 * MIB)),
        ..SettingsPatch::default()
    });
    let mut request = rig.request(1);
    request.url = format!("{url}/file");
    request.total_bytes = LIMITED;
    request.networks = networks.iter().map(|&network| network.into()).collect();
    source(&mut request).requested_url = None;
    source(&mut request).streams = Streams::fixed(streams).unwrap();
    let id = app.start(request);
    until_over(&mut app, id);
    assert_whole(&rig.out().join("file-1.bin"), LIMITED);
    // The window is told every two seconds.
    let sum = |s: &Snapshot| s.usage.values().sum::<u64>();
    app.until("the whole count", |s| sum(s) >= LIMITED);
    sum(app.state())
}

const LIMITED: u64 = 24 * MIB;

#[test]
fn nothing_is_fetched_twice_because_a_limit_holds_the_streams_up() {
    for (streams, networks) in [(128, &["Wi-Fi"][..]), (16, &["Wi-Fi", "Ethernet"])] {
        let counted = counted_under_a_limit(streams, networks);
        let twice = counted - LIMITED;
        assert!(
            twice <= LIMITED / 50,
            "{} KiB twice with {streams} streams",
            twice / 1024
        );
    }
}

#[test]
fn a_download_that_was_just_paused_shows_no_speed() {
    let file = content(0, 64 * MIB);
    let url = serve(move |head, out| {
        let (from, to) = range(head, 64 * MIB);
        send(out, &part_head((from, to), 64 * MIB, "\"tag-1\""), b"");
        for piece in file[from as usize..=to as usize].chunks(1024) {
            if out.write_all(piece).is_err() {
                return;
            }
            // Slow enough that it isn't all in before the last round.
            sleep(Duration::from_millis(8));
        }
    });
    let mut rig = Rig::new();
    // It is nearly always time for one.
    rig.timings.tick = Duration::from_millis(1);
    rig.timings.update = Duration::ZERO;
    let mut app = real(&rig);
    let mut request = rig.request(1);
    request.url = format!("{url}/file");
    request.total_bytes = 64 * MIB;
    source(&mut request).requested_url = None;
    source(&mut request).streams = Streams::fixed(64).unwrap();
    let id = app.start(request);
    for _ in 0..150 {
        app.until("a speed", |s| {
            s.download(id).is_some_and(|d| d.info.speed > 0.0)
        });
        app.done(Command::Pause(id));
        app.until_paused(id);
        // Each state on the way is looked at as it comes.
        sleep(Duration::from_millis(15));
        app.catch_up();
        app.done(Command::Resume(id));
    }
}
