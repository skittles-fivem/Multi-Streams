//! Servers whose every byte a test decides.

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use multi_streams_http::Http;
use multi_streams_net::fakes::FakeConnector;
use multi_streams_types::engine::LinkRequest;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::state::Probe;

use crate::origin::Origin;
use crate::rig::{KIB, MIB, Rig, Setup, engine, ms, quick, runtime};

/// Answers each request with exactly these bytes. The connection stays open as long as the answers
/// say so.
fn raw(answer: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let answer = answer.clone();
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0];
                while let Ok(1) = stream.read(&mut byte) {
                    head.push(byte[0]);
                    if head.ends_with(b"\r\n\r\n") {
                        let head = std::mem::take(&mut head);
                        let answer = answer(&String::from_utf8_lossy(&head));
                        if stream.write_all(&answer).is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    format!("http://{address}/f.bin")
}

fn range(head: &str) -> Option<(usize, usize)> {
    let head = head.to_ascii_lowercase();
    let range = head.split("range: bytes=").nth(1)?.lines().next()?;
    let (from, to) = range.split_once('-')?;
    Some((from.parse().ok()?, to.parse().unwrap_or(usize::MAX)))
}

fn probe(url: &str) -> Result<Probe, Error> {
    let http = engine(Arc::new(FakeConnector::default()), quick());
    let url = url.to_owned();
    runtime().block_on(http.probe(LinkRequest { url, browser: None }))
}

#[test]
fn a_link_is_checked_without_a_range_where_that_is_what_the_server_refuses() {
    for refusal in [
        "400 Bad\r\n",
        "416 No\r\n",
        "416 No\r\nContent-Range: bytes */*\r\n",
        "501 What\r\n",
    ] {
        let url = raw(move |head| match range(head) {
            Some(_) => format!("HTTP/1.1 {refusal}Content-Length: 0\r\n\r\n").into(),
            None => b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
        });
        let found = probe(&url).unwrap();
        assert_eq!(found.total_bytes, Some(0), "{refusal}");
        assert!(!found.supports_ranges);
        // One that refuses that too is told of.
        let url = raw(move |_| format!("HTTP/1.1 {refusal}Content-Length: 0\r\n\r\n").into());
        let status = refusal[..3].parse().unwrap();
        let kind = probe(&url).unwrap_err().kind();
        assert_eq!(kind, ErrorKind::HttpStatus { status });
    }
}

#[test]
fn an_answer_may_have_hundreds_of_headers() {
    let more: String = (0..300).map(|i| format!("X-{i}: 1\r\n")).collect();
    let url =
        raw(move |_| format!("HTTP/1.1 200 OK\r\n{more}Content-Length: 5\r\n\r\nabcde").into());
    assert_eq!(probe(&url).unwrap().total_bytes, Some(5));
}

/// Serves at most `most` bytes of any range, and says so. `length` is what it says of the answer's
/// length, from the true one.
fn capped(data: Arc<Vec<u8>>, most: usize, length: fn(usize) -> String) -> String {
    raw(move |head| {
        let size = data.len();
        let (from, to) = range(head).unwrap();
        let to = to.min(size - 1).min(from + most - 1);
        let length = length(to + 1 - from);
        let mut answer = format!(
            "HTTP/1.1 206 P\r\nETag: \"v1\"\r\nContent-Range: bytes {from}-{to}/{size}\r\n{length}\r\n"
        )
        .into_bytes();
        answer.extend_from_slice(&data[from..=to]);
        answer
    })
}

fn said(length: usize) -> String {
    format!("Content-Length: {length}\r\n")
}

fn from_capped(most: usize, length: fn(usize) -> String, retry: Duration) -> (Rig, Duration) {
    let origin = Origin::new(4 * MIB as usize);
    let url = capped(origin.file().content, most, length);
    let mut timings = quick();
    timings.retry = retry;
    let setup = Setup {
        url: Some(url),
        block: MIB,
        timings,
        ..Setup::default()
    };
    let mut rig = Rig::new(&origin, setup);
    let began = Instant::now();
    rig.complete(&origin);
    (rig, began.elapsed())
}

#[test]
fn a_server_that_sends_less_than_asked_at_a_time_is_asked_on_at_once() {
    let (rig, took) = from_capped(256 * KIB as usize, said, ms(5_000));
    assert_eq!(rig.retries(), 0);
    assert!(took < ms(4_000), "{took:?}");
}

#[test]
fn a_server_that_sends_next_to_nothing_at_a_time_is_not_flooded_with_requests() {
    let origin = Origin::new(64 * KIB as usize);
    let url = capped(origin.file().content, 100, said);
    let mut timings = quick();
    timings.retry = ms(200);
    let setup = Setup {
        url: Some(url),
        timings,
        ..Setup::default()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.start();
    rig.until("a retry", |rig| rig.retries() > 0);
    rig.pause();
}

/// Asked for the file as it is, some send it packed all the same. It is saved as it comes, so its
/// name has to say so.
#[test]
fn a_file_that_comes_packed_whatever_was_asked_for_is_named_so() {
    let name = |path: &str, headers: &'static str| {
        let url = raw(move |_| {
            format!("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n{headers}\r\nabcde").into()
        });
        let url = url.replace("/f.bin", path);
        probe(&url).unwrap().suggested_file_name
    };
    for (path, headers, named) in [
        ("/data.csv", "Content-Encoding: gzip\r\n", "data.csv.gz"),
        ("/data.csv", "Content-Encoding: X-GZip\r\n", "data.csv.gz"),
        ("/a.js", "Content-Encoding: br\r\n", "a.js.br"),
        ("/a.js", "Content-Encoding: zstd\r\n", "a.js.zst"),
        ("/a.js", "Content-Encoding: deflate\r\n", "a.js.deflate"),
        ("/a.js", "Content-Encoding: gzip, br\r\n", "a.js.gz.br"),
        (
            "/a.js",
            "Content-Encoding: gzip\r\nContent-Encoding: br\r\n",
            "a.js.gz.br",
        ),
        (
            "/get",
            "Content-Encoding: gzip\r\nContent-Disposition: attachment; filename=\"b.sql\"\r\n",
            "b.sql.gz",
        ),
        // These say it themselves.
        ("/a.tar.gz", "Content-Encoding: x-gzip\r\n", "a.tar.gz"),
        ("/a.TGZ", "Content-Encoding: gzip\r\n", "a.TGZ"),
        ("/a.svgz", "Content-Encoding: gzip\r\n", "a.svgz"),
        ("/data.csv", "Content-Encoding: identity\r\n", "data.csv"),
        (
            "/data.csv",
            "Content-Encoding: aws-chunked,\r\n",
            "data.csv",
        ),
        ("/data.csv", "", "data.csv"),
    ] {
        assert_eq!(name(path, headers), named, "{path} {headers}");
    }
}
