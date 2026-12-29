//! The file is right whatever the server does, or there is an error and no file.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use multi_streams_net::Limits;
use multi_streams_types::error::ErrorKind;
use multi_streams_types::state::{BrowserContext, BrowserCookie, Secret, Streams};
use multi_streams_types::transfer::Stop;

use crate::origin::{Fault, File, Origin, content};
use crate::rig::{KIB, MIB, Rig, Setup, ms, quick};

/// Every fault that passes, three times over.
fn survives(fault: Fault, retries: std::ops::RangeInclusive<u32>) {
    let origin = Origin::new(10 * 64 * 1024 + 7);
    let left = AtomicUsize::new(3);
    let once = fault.clone();
    origin.rule(move |_| {
        let mine = left.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        if mine.is_ok() {
            once.clone()
        } else {
            Fault::Ok
        }
    });
    let mut rig = Rig::new(&origin, Setup::default());
    rig.complete(&origin);
    assert!(
        retries.contains(&rig.retries()),
        "{fault:?}: {}",
        rig.retries()
    );
    let faulty = origin.log().iter().filter(|e| e.fault == fault).count();
    assert_eq!(faulty, 3);
}

#[test]
fn survives_500() {
    survives(Fault::Status(500), 3..=3);
}

#[test]
fn survives_503() {
    survives(Fault::Status(503), 3..=3);
}

#[test]
fn survives_a_dropped_connection() {
    survives(Fault::Cut(20_000, ms(0)), 3..=3);
}

#[test]
fn survives_a_connection_dropped_before_any_byte() {
    survives(Fault::Cut(0, ms(0)), 3..=3);
}

#[test]
fn survives_a_short_body() {
    survives(Fault::EndAfter(30_000), 3..=3);
}

#[test]
fn survives_a_body_that_is_too_long() {
    survives(Fault::Overlong, 3..=3);
}

#[test]
fn survives_the_wrong_part() {
    survives(Fault::WrongStart, 3..=3);
}

#[test]
fn survives_a_part_without_its_place() {
    survives(Fault::NoContentRange, 3..=3);
}

#[test]
fn survives_a_body_that_never_comes() {
    survives(Fault::StallBody, 3..=3);
}

#[test]
fn survives_an_answer_that_never_comes() {
    survives(Fault::StallHeaders, 3..=3);
}

#[test]
fn survives_the_whole_file_in_place_of_a_part() {
    // From byte 0 the first part of it is good, and only too long. Elsewhere it is refused.
    survives(Fault::IgnoreRange, 3..=3);
}

#[test]
fn what_came_before_a_drop_is_kept() {
    let origin = Origin::new(4 * MIB as usize).rate(4 * MIB);
    origin.rule(|request| match request.n {
        1 => Fault::Cut(600 * KIB, ms(50)),
        _ => Fault::Ok,
    });
    let setup = Setup {
        block: 4 * MIB,
        streams: Streams::fixed(1).unwrap(),
        ..Setup::default()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.complete(&origin);
    let log = origin.log();
    assert_eq!(log.len(), 2);
    assert_eq!(log[1].request.from(), 600 * KIB, "it goes on from the disk");
}

#[test]
fn a_host_that_names_the_files_end_is_believed_by_its_length() {
    let origin = Origin::new(10 * 64 * 1024);
    origin.rule(|_| Fault::RangeToEof);
    let mut rig = Rig::new(&origin, Setup::default());
    rig.complete(&origin);
    assert_eq!(rig.retries(), 0);
    assert_eq!(origin.log().len(), 10);
}

#[test]
fn a_server_that_always_errs_ends_in_its_error() {
    let origin = Origin::new(300_000);
    origin.rule(|_| Fault::Status(500));
    let mut rig = Rig::new(&origin, Setup::default());
    rig.start();
    let (error, discard) = rig.fails();
    assert_eq!(error.detail(), "Unexpected status 500 for range request");
    assert!(!discard);
    // Each of the two streams gives up after 6.
    assert_eq!(origin.log().len(), 12);
}

#[test]
fn a_link_that_leads_to_itself_ends_in_an_error() {
    let origin = Origin::new(300_000);
    origin.rule(|_| Fault::Redirect("/file.bin".into()));
    let mut rig = Rig::new(&origin, Setup::default());
    rig.start();
    let (error, _) = rig.fails();
    assert_eq!(error.detail(), "Too many redirects for range request");
}

#[test]
fn a_part_follows_redirects_with_its_range() {
    let origin = Origin::new(300_000);
    origin.rule(|request| match request.path.as_str() {
        "/file.bin" => Fault::Redirect("/a/b?c=1".into()),
        "/a/b?c=1" => Fault::Redirect("../last".into()),
        _ => Fault::Ok,
    });
    let mut rig = Rig::new(&origin, Setup::default());
    rig.complete(&origin);
    let log = origin.log();
    assert!(log.iter().all(|entry| entry.request.range.is_some()));
    assert_eq!(log.iter().filter(|e| e.request.path == "/last").count(), 5);
    // And the connections go on past them.
    assert_eq!(origin.connections().1, 2);
}

#[test]
fn a_redirect_to_something_else_than_the_web_is_an_error() {
    let origin = Origin::new(300_000);
    origin.rule(|_| Fault::Redirect("file:///C:/Windows/win.ini".into()));
    let mut rig = Rig::new(&origin, Setup::default());
    rig.start();
    let (error, _) = rig.fails();
    assert_eq!(error.kind(), ErrorKind::InvalidLink);
}

// --- other versions -----------------------------------------------------------------------------

#[test]
fn a_new_version_midway_is_an_error_and_never_a_mixed_file() {
    let origin = Origin::new(MIB as usize).rate(MIB);
    let mut rig = Rig::new(&origin, Setup::default());
    rig.start();
    rig.until("some of it", |rig| {
        rig.download.info.bytes_downloaded > 200_000
    });
    origin.set_file(content(MIB as usize, 8), Some("\"v2\""));
    let (error, discard) = rig.fails();
    assert_eq!(error.kind(), ErrorKind::RemoteChanged);
    assert_eq!(
        error.detail(),
        "The file on the server changed during the download (its ETag is now \"v2\"). Start the download over."
    );
    assert!(discard);
}

#[test]
fn a_new_size_midway_is_an_error_even_without_labels() {
    let origin = Origin::serving(content(MIB as usize, 7), None).rate(MIB);
    let mut rig = Rig::new(&origin, Setup::default());
    rig.start();
    rig.until("some of it", |rig| {
        rig.download.info.bytes_downloaded > 200_000
    });
    origin.set_file(content(MIB as usize + 5, 7), None);
    let (error, discard) = rig.fails();
    assert!(
        error
            .detail()
            .contains("it is now 1048581 bytes instead of 1048576")
    );
    assert!(discard);
}

#[test]
fn servers_that_label_the_same_bytes_differently_are_one() {
    let origin = Origin::new(20 * 64 * 1024);
    let mut other = origin.file();
    other.etag = Some("\"other\"".into());
    // So many of the second's answers come before there is anything to compare.
    origin.version(move |request| (request.n % 2 == 0).then(|| other.clone()));
    let mut rig = Rig::new(&origin, Setup::default());
    rig.complete(&origin);
    assert!(rig.failure.is_none());
}

#[test]
fn a_new_version_on_half_the_servers_is_an_error() {
    let origin = Origin::new(40 * 64 * 1024);
    let new = File {
        content: content(40 * 64 * 1024, 8),
        etag: Some("\"v2\"".into()),
        last_modified: None,
    };
    origin.version(move |request| {
        (request.n > 4 && request.n.is_multiple_of(2)).then(|| new.clone())
    });
    let mut rig = Rig::new(&origin, Setup::default());
    rig.start();
    let (error, discard) = rig.fails();
    assert_eq!(error.kind(), ErrorKind::RemoteChanged);
    assert!(discard);
}

#[test]
fn an_answer_from_an_old_server_proves_nothing_about_the_new_one() {
    let origin = Origin::new(20 * 64 * 1024);
    let new = File {
        content: content(20 * 64 * 1024, 8),
        etag: Some("\"v2\"".into()),
        last_modified: None,
    };
    // From the middle on it is the new file, but whoever asks for a sample meets the old one.
    origin.version(move |request| {
        let (from, last) = request.range.unwrap();
        let is_sample = last.unwrap() - from < 16 * 1024;
        (!is_sample && from >= 10 * 64 * 1024).then(|| new.clone())
    });
    let mut rig = Rig::new(&origin, Setup::default());
    rig.start();
    let (error, _) = rig.fails();
    assert_eq!(error.kind(), ErrorKind::RemoteChanged);
}

#[test]
fn a_compressed_variants_label_is_the_same_file() {
    let origin = Origin::new(20 * 64 * 1024);
    let file = origin.file();
    origin.version(move |request| {
        let etag = ["\"v1\"", "W/\"v1\"", "\"v1-gzip\""][request.n % 3];
        Some(File {
            etag: Some(etag.into()),
            ..file.clone()
        })
    });
    let mut rig = Rig::new(&origin, Setup::default());
    rig.complete(&origin);
    // Never even compared.
    assert_eq!(origin.log().len(), 20);
}

#[test]
fn a_file_changed_while_paused_is_an_error_and_the_same_under_a_new_label_goes_on() {
    for same in [true, false] {
        let origin = Origin::new(MIB as usize).rate(MIB);
        let mut rig = Rig::new(&origin, Setup::default());
        rig.start();
        rig.until("some of it", |rig| {
            rig.download.info.bytes_downloaded > 300_000
        });
        rig.pause();
        let kept = rig.download.info.bytes_downloaded;
        let seed = if same { 7 } else { 9 };
        origin.set_file(content(MIB as usize, seed), Some("\"v2\""));
        rig.start();
        if same {
            rig.finish(&origin.file().content);
            // And only what was missing came again, but for the samples.
            assert!(rig.arrived.values().sum::<u64>() < MIB + 200_000, "{kept}");
        } else {
            assert!(rig.fails().1);
        }
    }
}

// --- something else than the file ----------------------------------------------------------------

/// "Please wait", as a server says it that thinks nobody but browsers ask.
fn page() -> File {
    let mut html = b"<!DOCTYPE html><html><body>Too many connections, please wait".to_vec();
    html.resize(5000, b'.');
    File {
        content: Arc::new(html),
        etag: None,
        last_modified: None,
    }
}

/// Until `ready`, whoever asks for byte 0 is hung up on. The first `times` after that get a page.
fn page_first(origin: &Origin, ready: Arc<AtomicBool>, times: usize) {
    let left = Arc::new(AtomicUsize::new(times));
    let is_paged = Arc::new(AtomicUsize::new(0));
    let now = is_paged.clone();
    origin.rule(move |request| {
        if request.from() > 0 {
            return Fault::Ok;
        }
        if !ready.load(Ordering::SeqCst) {
            return Fault::HangUp;
        }
        let one = left.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        if one.is_err() {
            return Fault::Ok;
        }
        now.store(request.n, Ordering::SeqCst);
        Fault::IgnoreRange
    });
    origin.version(move |request| (is_paged.load(Ordering::SeqCst) == request.n).then(page));
}

#[test]
fn a_page_in_place_of_the_first_part_never_gets_into_the_file() {
    let origin = Origin::new(10 * 64 * 1024 + 7).without_length();
    page_first(&origin, Arc::new(AtomicBool::new(true)), 1);
    let mut rig = Rig::new(&origin, Setup::default());
    rig.complete(&origin);
    assert_eq!(rig.retries(), 1);
}

#[test]
fn a_page_with_a_length_does_not_throw_the_download_away() {
    let origin = Origin::new(20 * 64 * 1024);
    let ready = Arc::new(AtomicBool::new(false));
    page_first(&origin, ready.clone(), 3);
    let setup = Setup {
        streams: Streams::fixed(4).unwrap(),
        ..Setup::default()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.start();
    rig.until("most of it", |rig| {
        rig.download.info.bytes_downloaded >= 15 * 64 * KIB
    });
    ready.store(true, Ordering::SeqCst);
    rig.finish(&origin.file().content);
}

/// Without ranges a wrong size is all there is to go by.
#[test]
fn one_wrong_size_is_not_believed_and_a_second_is() {
    for (times, survives) in [(1, true), (2, false)] {
        let origin = Origin::new(300_000).without_ranges();
        page_first(&origin, Arc::new(AtomicBool::new(true)), times);
        let mut rig = Rig::new(&origin, whole());
        if survives {
            rig.complete(&origin);
            continue;
        }
        rig.start();
        let (error, discard) = rig.fails();
        let text = "it is now 5000 bytes instead of 300000";
        assert!(error.detail().contains(text), "{error}");
        assert!(discard);
    }
}

/// Pauses halfway, has the server serve `new`, and goes on.
fn swapped_while_paused(etags: [Option<&str>; 2], new: Arc<Vec<u8>>) -> (Origin, Rig) {
    let size = 20 * 64 * 1024;
    let origin = Origin::serving(content(size, 7), etags[0]).rate(256 * KIB);
    let mut rig = Rig::new(&origin, Setup::default());
    rig.start();
    rig.until("half", |rig| {
        rig.download.info.bytes_downloaded > size as u64 / 2
    });
    rig.pause();
    origin.set_file(new, etags[1]);
    origin.set_rate(None);
    rig.start();
    (origin, rig)
}

fn is_refused((_origin, mut rig): (Origin, Rig)) {
    let (error, discard) = rig.fails();
    assert_eq!(error.kind(), ErrorKind::RemoteChanged);
    assert!(discard);
}

#[test]
fn a_file_without_labels_that_changed_while_paused_is_not_mixed() {
    is_refused(swapped_while_paused(
        [None, None],
        content(20 * 64 * 1024, 8),
    ));
}

#[test]
fn a_file_without_labels_that_stayed_the_same_goes_on() {
    let same = content(20 * 64 * 1024, 7);
    // Also if it has a label by now, or no longer.
    for etags in [[None, None], [None, Some("\"v1\"")], [Some("\"v1\""), None]] {
        let (_origin, mut rig) = swapped_while_paused(etags, same.clone());
        rig.finish(&same);
    }
}

#[test]
fn a_change_away_from_where_blocks_begin_is_seen() {
    let mut new = (*content(20 * 64 * 1024, 7)).clone();
    for block in new.chunks_mut(64 * 1024) {
        block[40_000] ^= 0xff;
    }
    is_refused(swapped_while_paused(
        [Some("\"v1\""), Some("\"v2\"")],
        Arc::new(new),
    ));
}

// --- sizes --------------------------------------------------------------------------------------

#[test]
fn any_size_comes_out_whole() {
    for size in [
        1,
        64 * 1024 - 1,
        64 * 1024,
        64 * 1024 + 1,
        64 * 1024 * 75 / 2,
    ] {
        let origin = Origin::new(size);
        let mut rig = Rig::new(&origin, Setup::default());
        rig.complete(&origin);
        assert_eq!(rig.retries(), 0);
        assert_eq!(origin.sent(), size as u64);
    }
}

#[test]
fn a_stream_keeps_its_connection_from_block_to_block() {
    let origin = Origin::new(100 * 64 * 1024);
    let setup = Setup {
        streams: Streams::fixed(4).unwrap(),
        ..Setup::default()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.complete(&origin);
    assert_eq!(origin.connections().1, 4);
    assert_eq!(origin.log().len(), 100);
    // Its workers have ended, so nothing is left open.
    let began = Instant::now();
    while rig.connector.inner.open(Some(&"Wi-Fi".into())) > 0 || origin.connections().0 > 0 {
        assert!(began.elapsed() < ms(5_000), "a connection is still open");
        std::thread::sleep(ms(5));
    }
}

#[test]
fn a_kept_connection_the_server_closed_is_replaced_without_a_retry() {
    let origin = Origin::new(10 * 64 * 1024);
    // It answers one request on each connection, and hangs up on the next.
    let mut seen = std::collections::BTreeSet::new();
    origin.rule(move |request| {
        if seen.insert(request.connection) {
            Fault::Ok
        } else {
            Fault::HangUp
        }
    });
    let mut rig = Rig::new(&origin, Setup::default());
    rig.complete(&origin);
    assert_eq!(rig.retries(), 0);
    assert_eq!(origin.connections().1, 10);
}

#[test]
fn a_new_connection_that_is_hung_up_on_is_a_retry() {
    survives(Fault::HangUp, 1..=3);
}

#[test]
fn every_part_is_asked_for_with_the_sign_in() {
    let origin = Origin::new(5 * 64 * 1024);
    let page = origin.url("/page");
    let browser = BrowserContext {
        cookies: vec![BrowserCookie {
            name: "id".into(),
            value: Secret::new("s"),
            domain: "127.0.0.1".into(),
            host_only: true,
            path: "/".into(),
            secure: false,
        }],
        referer: Some(page.clone()),
        user_agent: Some("Browser/9".into()),
        name: None,
    };
    let setup = Setup {
        browser: Some(browser),
        ..Setup::default()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.complete(&origin);
    for entry in origin.log() {
        let sent = &entry.request.headers;
        assert_eq!(sent["cookie"], "id=s");
        assert_eq!(sent["referer"], page);
        assert_eq!(sent["user-agent"], "Browser/9");
        // Or the bytes could be of something else than the file. Left out, any encoding would do.
        assert_eq!(sent["accept-encoding"], "identity");
    }
}

// --- without parts ------------------------------------------------------------------------------

fn whole() -> Setup {
    Setup {
        splittable: false,
        ..Setup::default()
    }
}

#[test]
fn a_server_without_ranges_is_never_asked_for_one() {
    let origin = Origin::new(300_000).without_ranges();
    let mut rig = Rig::new(&origin, whole());
    rig.complete(&origin);
    let log = origin.log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].request.range, None);
}

#[test]
fn without_ranges_a_drop_starts_over_from_the_first_byte() {
    let origin = Origin::new(300_000).without_ranges();
    origin.rule(|request| match request.n {
        1 => Fault::Cut(200_000, ms(50)),
        _ => Fault::Ok,
    });
    let mut rig = Rig::new(&origin, whole());
    rig.complete(&origin);
    assert_eq!(origin.log().len(), 2);
    assert_eq!(rig.retries(), 1);
}

#[test]
fn a_file_of_unknown_size_comes_out_whole() {
    let origin = Origin::new(300_000).without_ranges().without_length();
    let mut rig = Rig::new(
        &origin,
        Setup {
            size: Some(0),
            ..whole()
        },
    );
    rig.complete(&origin);
    assert_eq!(origin.log().len(), 1);
}

#[test]
fn a_shorter_second_try_of_unknown_size_leaves_nothing_of_the_first() {
    let origin = Origin::serving(content(400 * 1024, 7), None)
        .without_ranges()
        .without_length();
    origin.rule(|request| match request.n {
        1 => Fault::Cut(300 * KIB, ms(50)),
        _ => Fault::Ok,
    });
    let new = content(100 * 1024, 8);
    let second = File {
        content: new.clone(),
        etag: None,
        last_modified: None,
    };
    origin.version(move |request| (request.n > 1).then(|| second.clone()));
    let setup = Setup {
        size: Some(0),
        streams: Streams::fixed(1).unwrap(),
        ..whole()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.start();
    rig.until("done", |rig| {
        rig.state().blocks.iter().all(|block| block.is_done())
    });
    rig.stop(Stop::Finished);
    assert_eq!(rig.download.info.bytes_downloaded, new.len() as u64);
    rig.same_as(&new);
}

#[test]
fn without_ranges_only_one_network_and_one_stream_work() {
    let origin = Origin::new(300_000).without_ranges();
    let setup = Setup {
        networks: vec!["Wi-Fi", "Phone"],
        streams: Streams::fixed(8).unwrap(),
        ..whole()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.complete(&origin);
    assert_eq!(rig.state().details.peak_streams, 1);
    assert_eq!(rig.got("Wi-Fi"), 300_000);
    assert!(rig.set_streams(Streams::Auto).is_err());
}

// --- pausing ------------------------------------------------------------------------------------

#[test]
fn many_quick_pauses_do_no_harm() {
    let origin = Origin::new(3 * MIB as usize).shared_rate(6 * MIB);
    let mut rig = Rig::new(&origin, Setup::default());
    for _ in 0..20 {
        rig.start();
        rig.run_for(ms(15));
        if rig.state().blocks.iter().all(|block| block.is_done()) {
            break;
        }
        rig.pause();
    }
    origin.set_shared_rate(None);
    if !rig.running {
        rig.start();
    }
    rig.finish(&origin.file().content);
    // Next to nothing came twice: what a stream had in hand when it was stopped is written.
    assert!(rig.arrived.values().sum::<u64>() < 3 * MIB + 20 * 2 * 64 * KIB);
}

#[test]
fn a_pause_does_not_wait_for_the_server_or_a_retry() {
    for fault in [
        Fault::StallHeaders,
        Fault::StallBody,
        Fault::Busy(503, "60".into()),
    ] {
        let origin = Origin::new(300_000);
        let given = fault.clone();
        origin.rule(move |_| given.clone());
        let mut timings = quick();
        timings.stall = ms(30_000);
        timings.busy = ms(60_000);
        let mut rig = Rig::new(
            &origin,
            Setup {
                timings,
                ..Setup::default()
            },
        );
        rig.start();
        rig.run_for(ms(200));
        let asked = Instant::now();
        rig.pause();
        assert!(asked.elapsed() < ms(1_000), "{fault:?}");
    }
}

#[test]
fn a_limit_slows_a_download_and_a_pause_does_not_wait_for_it() {
    let origin = Origin::new(MIB as usize);
    let mut rig = Rig::new(&origin, Setup::default());
    let network = "Wi-Fi".into();
    rig.limits.set_wait(&network, ms(10_000));
    rig.start();
    rig.run_for(ms(400));
    let held = rig.download.info.bytes_downloaded;
    // One piece for each stream at most, and then they wait. The server isn't taken to have stalled.
    assert!(held > 0 && held < MIB, "{held}");
    assert_eq!(rig.retries(), 0);
    let asked = Instant::now();
    rig.pause();
    assert!(asked.elapsed() < ms(1_000));

    rig.limits.set_wait(&network, ms(0));
    rig.start();
    rig.finish(&origin.file().content);
    assert_eq!(rig.limits.taken(&network), rig.arrived[&network]);
}

#[test]
fn nothing_is_read_while_a_limit_is_overdrawn_not_even_a_first_piece() {
    let origin = Origin::new(MIB as usize);
    let mut rig = Rig::new(&origin, Setup::default());
    let network = "Wi-Fi".into();
    rig.limits.set_wait(&network, ms(10_000));
    // Another download has taken it all.
    rig.limits.take(&network, 1);
    rig.start();
    rig.run_for(ms(400));
    assert_eq!(rig.limits.taken(&network), 1);
    // Whoever waits for that is neither slow nor stuck.
    assert_eq!(rig.retries(), 0);
    rig.limits.set_wait(&network, ms(0));
    rig.finish(&origin.file().content);
    assert_eq!(rig.limits.taken(&network), 1 + MIB);
}

// --- the server's requests ----------------------------------------------------------------------

#[test]
fn a_busy_server_is_left_alone_for_as_long_as_it_asks() {
    let origin = Origin::new(10 * 64 * 1024);
    origin.rule(|request| {
        if request.n <= 6 {
            Fault::Busy(503, "1".into())
        } else {
            Fault::Ok
        }
    });
    let mut timings = quick();
    timings.busy = ms(60_000);
    let setup = Setup {
        timings,
        ..Setup::default()
    };
    let mut rig = Rig::new(&origin, setup);
    let began = Instant::now();
    rig.complete(&origin);
    // Two streams, so three rounds of a second each.
    assert!(began.elapsed() >= ms(2_900), "{:?}", began.elapsed());
    assert_eq!(rig.retries(), 6);
}

#[test]
fn what_one_stream_is_asked_to_wait_the_others_do_not_wait() {
    let origin = Origin::new(20 * 64 * 1024).rate(MIB);
    origin.rule(|request| match request.n {
        5 => Fault::Busy(503, "1".into()),
        _ => Fault::Ok,
    });
    let mut timings = quick();
    timings.busy = ms(60_000);
    let setup = Setup {
        timings,
        ..Setup::default()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.complete(&origin);
    let log = origin.log();
    let asked = log[4].at;
    // The other one is served, so it goes on in that second.
    let early = log.iter().filter(|entry| {
        let after = entry.at.saturating_duration_since(asked);
        after > ms(40) && after < ms(950)
    });
    assert!(early.count() > 1);
    // And the one that was asked isn't among them.
    assert_eq!(rig.retries(), 1);
}

#[test]
fn a_server_that_stays_busy_is_waited_out_past_the_usual_tries() {
    let origin = Origin::new(4 * 64 * 1024);
    origin.rule(|request| {
        if request.n <= 24 {
            Fault::Status(503)
        } else {
            Fault::Ok
        }
    });
    let mut timings = quick();
    timings.busy = ms(60_000);
    let setup = Setup {
        timings,
        ..Setup::default()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.complete(&origin);
    assert_eq!(rig.retries(), 24);
}
