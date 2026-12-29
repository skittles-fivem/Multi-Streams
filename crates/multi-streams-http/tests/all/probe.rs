//! Checking links.

use std::sync::Arc;
use std::time::Instant;

use multi_streams_http::{Http, HttpEngine, HttpServices, HttpTimings};
use multi_streams_net::fakes::{FakeConnector, FakeLimits};
use multi_streams_types::engine::LinkRequest;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::state::{BrowserContext, BrowserCookie, Probe, Secret};

use crate::origin::{Fault, File, Origin};
use crate::rig::{engine, ms, quick, runtime};

fn probe_with(url: &str, browser: Option<BrowserContext>) -> Result<Probe, Error> {
    let http = engine(Arc::new(FakeConnector::default()), quick());
    let url = url.to_owned();
    // Polled from outside the runtime, as the manager may.
    runtime().block_on(http.probe(LinkRequest { url, browser }))
}

fn probe(url: &str) -> Result<Probe, Error> {
    probe_with(url, None)
}

#[test]
fn a_link_says_what_it_leads_to() {
    let origin = Origin::new(5_000).disposition(b"attachment; filename=\"a b.zip\"");
    origin.set_last_modified("Sun, 06 Nov 1994 08:49:37 GMT");
    let url = origin.url("/files/x.bin?key=1");
    let probe = probe(&url).unwrap();
    assert_eq!((&probe.requested_url, &probe.final_url), (&url, &url));
    assert!(probe.supports_ranges);
    assert_eq!(probe.total_bytes, Some(5_000));
    assert_eq!(probe.suggested_file_name, "a b.zip");
    assert_eq!(probe.validators.etag.as_deref(), Some("\"v1\""));
    assert!(probe.validators.last_modified.is_some());
    let log = origin.log();
    assert_eq!(log[0].request.range, Some((0, Some(1023))));
    assert_eq!(log[0].request.path, "/files/x.bin?key=1");
    assert_eq!(log[0].request.headers["user-agent"], "MultiStreams/1.0");
}

#[test]
fn a_server_without_ranges_has_its_size_and_no_more() {
    let origin = Origin::new(5_000).without_ranges();
    let found = probe(&origin.url("/dir/na%20me.iso")).unwrap();
    assert!(!found.supports_ranges);
    assert_eq!(found.total_bytes, Some(5_000));
    assert_eq!(found.suggested_file_name, "na me.iso");

    let origin = Origin::new(5_000).without_ranges().without_length();
    assert_eq!(probe(&origin.url("/x")).unwrap().total_bytes, None);
}

#[test]
fn a_host_that_names_the_files_end_serves_parts_and_one_that_sends_it_all_does_not() {
    let origin = Origin::new(5_000);
    origin.rule(|_| Fault::RangeToEof);
    assert!(probe(&origin.url("/x")).unwrap().supports_ranges);
    origin.rule(|_| Fault::WholeRange);
    let found = probe(&origin.url("/x")).unwrap();
    assert!(!found.supports_ranges);
    assert_eq!(found.total_bytes, Some(5_000));
}

#[test]
fn a_server_that_forbids_ranges_is_asked_without() {
    let origin = Origin::new(5_000).without_ranges();
    origin.rule(|request| match request.range {
        Some(_) => Fault::Status(403),
        None => Fault::Ok,
    });
    let found = probe(&origin.url("/x")).unwrap();
    assert!(!found.supports_ranges);
    assert_eq!(origin.log().len(), 2);

    origin.rule(|_| Fault::Status(403));
    let error = probe(&origin.url("/x")).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::HttpStatus { status: 403 });
    assert_eq!(error.detail(), "Server responded with status 403");
}

#[test]
fn an_empty_file_is_a_file() {
    let origin = Origin::new(0);
    let found = probe(&origin.url("/empty.txt")).unwrap();
    assert_eq!(found.total_bytes, Some(0));
    assert!(!found.supports_ranges);
    assert_eq!(found.suggested_file_name, "empty.txt");
}

/// `/0` leads to `/1` and so on, up to the last.
fn hops(count: usize) -> Origin {
    let origin = Origin::new(5_000);
    origin.rule(move |request| {
        let at: usize = request.path[1..].parse().unwrap();
        if at < count {
            Fault::Redirect(format!("/{}", at + 1))
        } else {
            Fault::Ok
        }
    });
    origin
}

#[test]
fn five_redirects_are_followed_and_a_sixth_is_not() {
    let origin = hops(5);
    let found = probe(&origin.url("/0")).unwrap();
    assert_eq!(found.final_url, origin.url("/5"));
    assert_eq!(found.requested_url, origin.url("/0"));
    assert!(found.supports_ranges);
    let error = probe(&hops(6).url("/0")).unwrap_err();
    assert_eq!(error.detail(), "Too many redirects while checking the link");
}

#[test]
fn a_redirect_to_nowhere_is_no_file() {
    let origin = Origin::new(5_000);
    origin.rule(|_| Fault::RedirectNowhere);
    let error = probe(&origin.url("/x")).unwrap_err();
    assert_eq!(error.detail(), "Server responded with status 302");
    origin.rule(|_| Fault::Redirect("ftp://127.0.0.1/x".into()));
    let error = probe(&origin.url("/x")).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidLink);
}

#[test]
fn a_range_forbidden_before_a_redirect_is_asked_for_again_after_it() {
    let origin = Origin::new(5_000);
    origin.rule(|request| match (request.path.as_str(), request.range) {
        ("/x", Some(_)) => Fault::Status(403),
        ("/x", None) => Fault::Redirect("/y".into()),
        _ => Fault::Ok,
    });
    assert!(probe(&origin.url("/x")).unwrap().supports_ranges);
}

#[test]
fn a_server_that_never_answers_is_given_up_on() {
    let origin = Origin::new(5_000);
    // Every hop takes its time, and none is too slow by itself.
    origin.rule(|_| Fault::StallHeaders);
    let began = Instant::now();
    let error = probe(&origin.url("/x")).unwrap_err();
    assert_eq!(
        error.detail(),
        "The server did not respond — check the link and try again"
    );
    let took = began.elapsed();
    assert!(took >= ms(1_900) && took < ms(4_000), "{took:?}");
}

#[test]
fn a_link_that_is_none_is_refused_without_asking_anyone() {
    for link in ["", "nonsense", "ftp://a.test/x", "http://"] {
        let error = probe(link).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidLink, "{link}");
    }
}

#[test]
fn labels_that_differ_for_each_part_are_dropped_and_alternating_ones_kept() {
    let origin = Origin::new(5_000);
    let file = origin.file();
    origin.version(move |request| {
        let etag = Some(format!("\"part-{}\"", request.from()));
        Some(File {
            etag,
            ..file.clone()
        })
    });
    let found = probe(&origin.url("/x")).unwrap();
    assert_eq!(found.validators.etag, None);
    assert!(found.supports_ranges);

    let file = origin.file();
    origin.version(move |request| {
        let etag = Some(format!("\"server-{}\"", request.n % 2));
        Some(File {
            etag,
            ..file.clone()
        })
    });
    let found = probe(&origin.url("/x")).unwrap();
    assert!(found.validators.etag.is_some());
}

#[test]
fn a_cookie_stays_with_its_site_over_redirects() {
    let cdn = Origin::new(5_000);
    let site = Origin::new(5_000);
    let away = format!("http://cdn.test:{}/file", cdn.address().port());
    site.rule(move |request| match request.path.as_str() {
        "/x" => Fault::Redirect("/y".into()),
        _ => Fault::Redirect(away.clone()),
    });
    let browser = BrowserContext {
        cookies: vec![BrowserCookie {
            name: "id".into(),
            value: Secret::new("secret"),
            domain: "127.0.0.1".into(),
            host_only: true,
            path: "/".into(),
            secure: false,
        }],
        referer: None,
        user_agent: Some("Browser/9".into()),
        name: None,
    };
    let link = format!("http://me:pass@{}/x", site.address());
    probe_with(&link, Some(browser)).unwrap();
    let log = site.log();
    assert_eq!(log.len(), 2);
    assert!(
        log.iter()
            .all(|e| e.request.headers["cookie"] == "id=secret")
    );
    assert!(log[0].request.headers.contains_key("authorization"));
    let sent = &cdn.log()[0].request.headers;
    assert!(!sent.contains_key("cookie") && !sent.contains_key("authorization"));
    assert_eq!(sent["user-agent"], "Browser/9");
}

#[test]
fn a_check_that_is_dropped_lets_go_of_its_connection() {
    let origin = Origin::new(5_000);
    origin.rule(|_| Fault::StallHeaders);
    let http = engine(Arc::new(FakeConnector::default()), quick());
    let url = origin.url("/x");
    let checking = http.probe(LinkRequest { url, browser: None });
    let began = Instant::now();
    while origin.log().is_empty() {
        assert!(began.elapsed() < ms(5_000));
        std::thread::sleep(ms(5));
    }
    assert_eq!(origin.connections().0, 1);
    drop(checking);
    while origin.connections().0 > 0 {
        assert!(began.elapsed() < ms(1_500), "it is still open");
        std::thread::sleep(ms(5));
    }
}

/// As if it were out on the internet.
fn seems_outside(connector: &FakeConnector, host: &str) {
    connector.seem(host, "203.0.113.9:80".parse().unwrap());
}

#[test]
fn a_browsers_link_on_the_internet_doesnt_lead_into_the_own_network() {
    let router = Origin::new(5_000);
    let site = Origin::new(5_000);
    let port = site.address().port();
    let look = |first: &str, to: String, browser: bool| {
        site.rule(move |request| match request.path.as_str() {
            "/x" => Fault::Redirect(to.clone()),
            _ => Fault::Ok,
        });
        let connector = FakeConnector::default();
        seems_outside(&connector, "site.test");
        seems_outside(&connector, "cdn.test");
        let http = engine(Arc::new(connector), quick());
        let url = format!("http://{first}:{port}/x");
        let browser = browser.then(BrowserContext::default);
        runtime().block_on(http.probe(LinkRequest { url, browser }))
    };
    let home = router.address().port();
    for host in ["127.0.0.1", "localhost", "router.test"] {
        let to = format!("http://{host}:{home}/apply?dns=evil");
        let error = look("site.test", to, true).unwrap_err();
        assert!(error.user_text().contains("own network"), "{error:?}");
    }
    assert!(router.log().is_empty(), "it was asked all the same");
    // Over another host out there it still works, and so does what began at home or was typed.
    let there = || format!("http://cdn.test:{port}/y");
    assert!(look("site.test", there(), true).is_ok());
    let to = || format!("http://127.0.0.1:{home}/y");
    assert!(look("nas.test", to(), true).is_ok());
    assert!(look("site.test", to(), false).is_ok());
}

#[test]
fn the_check_of_a_browsers_link_is_over_before_the_browser_goes_on() {
    let origin = Origin::new(5_000);
    origin.rule(|request| match request.n {
        1 => Fault::Ok,
        _ => Fault::StallHeaders,
    });
    let http = HttpEngine::new(HttpServices {
        connector: Arc::new(FakeConnector::default()),
        limits: Arc::new(FakeLimits::default()),
        workers: runtime().handle().clone(),
        timings: HttpTimings::default(),
    });
    let link = LinkRequest {
        url: origin.url("/x"),
        browser: Some(BrowserContext::default()),
    };
    let began = Instant::now();
    let found = runtime().block_on(http.probe(link)).unwrap();
    assert!(found.validators.etag.is_some());
    assert!(began.elapsed() < ms(6_000), "{:?}", began.elapsed());
}
