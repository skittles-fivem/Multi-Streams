//! Slow connections: replaced, raced, and their work shared.

use multi_streams_types::state::{NetworkStatus, Streams};
use multi_streams_types::transfer::Stop;

use crate::origin::{Fault, Origin};
use crate::rig::{KIB, MIB, Rig, Setup, ms, quick};

fn hedging() -> Setup {
    let mut timings = quick();
    timings.hedge = ms(400);
    Setup {
        timings,
        ..Setup::default()
    }
}

#[test]
fn a_crawling_block_is_rescued_by_one_race_from_where_it_is() {
    let origin = Origin::new(4 * 64 * 1024);
    origin.rule(|request| match request.from() {
        0 => Fault::Crawl(2_048),
        _ => Fault::Ok,
    });
    let mut rig = Rig::new(&origin, hedging());
    rig.complete(&origin);
    assert!(rig.saw_hedge);
    let first: Vec<_> = (origin.log().into_iter())
        .filter(|entry| entry.request.from() < 64 * KIB)
        .collect();
    assert_eq!(first.len(), 2, "the slow one and the one that raced it");
    assert!(first[1].request.from() > 0, "it began at the frontier");
    assert_eq!(rig.retries(), 0);
}

#[test]
fn a_slow_holder_that_wins_after_all_ends_the_race() {
    let origin = Origin::new(4 * 64 * 1024);
    // The second at the block never gets anywhere.
    origin.rule(|request| match request.from() {
        0 => Fault::Crawl(40_000),
        from if from < 64 * KIB => Fault::StallHeaders,
        _ => Fault::Ok,
    });
    let mut setup = hedging();
    setup.timings.stall = ms(30_000);
    let mut rig = Rig::new(&origin, setup);
    rig.complete(&origin);
    assert!(rig.saw_hedge);
    assert_eq!(rig.retries(), 0);
}

#[test]
fn a_pause_in_the_middle_of_a_race_keeps_what_there_is() {
    let origin = Origin::new(4 * 64 * 1024);
    origin.rule(|request| {
        if request.from() < 64 * KIB {
            Fault::Crawl(8_192)
        } else {
            Fault::Ok
        }
    });
    let mut rig = Rig::new(&origin, hedging());
    rig.start();
    rig.until("a race", |rig| rig.saw_hedge);
    rig.pause();
    let kept = rig.download.info.bytes_downloaded;
    assert!(kept > 3 * 64 * KIB);
    origin.rule(|_| Fault::Ok);
    rig.start();
    rig.finish(&origin.file().content);
    let last = origin.log().last().unwrap().request.from();
    assert_eq!(last, kept - 3 * 64 * KIB);
}

#[test]
fn another_network_rescues_a_block_and_both_are_credited() {
    let origin = Origin::new(8 * 64 * 1024);
    origin.rule(|request| {
        let slow = request
            .network
            .as_ref()
            .is_some_and(|n| n.as_str() == "Wi-Fi");
        if slow { Fault::Crawl(8_192) } else { Fault::Ok }
    });
    let setup = Setup {
        networks: vec!["Wi-Fi", "Phone"],
        streams: Streams::fixed(1).unwrap(),
        ..hedging()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.complete(&origin);
    assert!(rig.saw_hedge);
    assert!(rig.got("Wi-Fi") > 0 && rig.got("Phone") > 7 * 64 * KIB);
}

// --- splits -------------------------------------------------------------------------------------

const RATE: u64 = 128 * KIB;

/// Five blocks for four streams, each connection as slow as the others.
fn splitting() -> (Origin, Setup) {
    let origin = Origin::new(5 * MIB as usize).rate(RATE * 4);
    let mut timings = quick();
    timings.silent = ms(1_000);
    timings.patient = timings.silent;
    let setup = Setup {
        block: MIB,
        streams: Streams::fixed(4).unwrap(),
        timings,
        ..Setup::default()
    };
    (origin, setup)
}

#[test]
fn the_last_block_is_shared_and_nothing_is_fetched_twice() {
    let (origin, setup) = splitting();
    let mut rig = Rig::new(&origin, setup);
    let began = std::time::Instant::now();
    rig.complete(&origin);
    let took = began.elapsed().as_secs_f64();
    assert!(rig.saw_split);
    // Four blocks side by side, and the fifth by one: twice the time of a block.
    let alone = 2.0 * MIB as f64 / (4.0 * RATE as f64);
    assert!(took < 0.8 * alone, "{took} against {alone}");
    assert!(origin.sent() < 5 * MIB + 256 * KIB, "{}", origin.sent());
    assert_eq!(rig.retries(), 0);
}

#[test]
fn a_part_that_drops_or_goes_silent_is_taken_up_where_it_stopped() {
    for fault in [Fault::Cut(100 * KIB, ms(0)), Fault::StallBody] {
        let (origin, setup) = splitting();
        let mut faults = 1;
        let given = fault.clone();
        origin.rule(move |request| {
            // The first part that doesn't begin with a block.
            if faults > 0 && request.from() % MIB != 0 {
                faults -= 1;
                return given.clone();
            }
            Fault::Ok
        });
        let mut rig = Rig::new(&origin, setup);
        rig.complete(&origin);
        assert!(rig.saw_split);
        assert!(
            origin.sent() < 5 * MIB + 300 * KIB,
            "{fault:?}: {}",
            origin.sent()
        );
    }
}

#[test]
fn a_pause_while_a_block_is_shared_counts_only_up_to_its_first_gap() {
    let (origin, setup) = splitting();
    let mut rig = Rig::new(&origin, setup);
    rig.start();
    rig.until("a split", |rig| rig.saw_split);
    rig.run_for(ms(150));
    rig.pause();
    assert!(rig.download.info.bytes_downloaded < 5 * MIB);
    rig.start();
    rig.finish(&origin.file().content);
}

#[test]
fn a_link_that_runs_out_as_the_last_block_is_shared_costs_nothing_twice() {
    let (origin, setup) = splitting();
    let expired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let is_expired = expired.clone();
    origin.rule(move |request| {
        if request.path != "/new" && request.from() % MIB != 0 {
            is_expired.store(true, std::sync::atomic::Ordering::SeqCst);
            Fault::Status(403)
        } else {
            Fault::Ok
        }
    });
    let mut rig = Rig::new(&origin, setup);
    let fresh = origin.url("/new");
    rig.refresh = Box::new(move |_| {
        Some(multi_streams_http::NewLink {
            url: fresh.clone(),
            browser: None,
            only: None,
        })
    });
    rig.complete(&origin);
    assert!(expired.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(rig.refreshes.len(), 1);
    assert!(origin.sent() < 5 * MIB + 256 * KIB);
}

// --- stuck connections --------------------------------------------------------------------------

fn watching() -> Setup {
    let mut timings = quick();
    timings.warm_up = ms(500);
    timings.slow = ms(1_500);
    Setup {
        block: 256 * KIB,
        streams: Streams::fixed(4).unwrap(),
        timings,
        ..Setup::default()
    }
}

#[test]
fn a_connection_at_a_crawl_is_replaced_and_its_block_goes_on() {
    let origin = Origin::new(12 * MIB as usize).rate(700 * KIB);
    origin.rule(|request| match request.connection {
        1 => Fault::Crawl(2_048),
        _ => Fault::Ok,
    });
    let mut rig = Rig::new(&origin, watching());
    rig.complete(&origin);
    assert_eq!(rig.retries(), 0, "it is no failure");
    let log = origin.log();
    let slow = log.iter().find(|e| e.request.connection == 1).unwrap();
    let block = slow.request.from() / (256 * KIB);
    let same = |from: u64| from / (256 * KIB) == block;
    let at_it: Vec<_> = log.iter().filter(|e| same(e.request.from())).collect();
    assert_eq!(at_it.len(), 2);
    assert!(at_it[1].request.from() > at_it[0].request.from());
}

#[test]
fn connections_that_are_all_slow_are_left_alone() {
    let origin = Origin::new(MIB as usize).rate(60 * KIB);
    let mut rig = Rig::new(&origin, watching());
    rig.complete(&origin);
    assert_eq!(origin.connections().1, 4);
    assert_eq!(origin.log().len(), 4);
}

#[test]
fn a_block_that_always_crawls_is_left_to_finish_after_two_new_connections() {
    let origin = Origin::new(24 * MIB as usize).rate(700 * KIB);
    // Slow enough to be noticed three times, and fast enough to end.
    origin.rule(|request| {
        if request.from() < 256 * KIB {
            Fault::Crawl(24 * KIB)
        } else {
            Fault::Ok
        }
    });
    let mut rig = Rig::new(&origin, watching());
    rig.complete(&origin);
    let log = origin.log();
    let first = log.iter().filter(|e| e.request.from() < 256 * KIB).count();
    assert_eq!(first, 3);
    assert_eq!(rig.retries(), 0);
}

#[test]
fn a_connection_that_is_never_answered_is_replaced_before_it_times_out() {
    let origin = Origin::new(20 * 64 * 1024);
    origin.rule(|request| match request.connection {
        1 => Fault::StallHeaders,
        _ => Fault::Ok,
    });
    let mut setup = Setup::default();
    setup.timings.stall = ms(30_000);
    setup.timings.silent = ms(700);
    setup.timings.patient = ms(700);
    let mut rig = Rig::new(&origin, setup);
    let began = std::time::Instant::now();
    rig.complete(&origin);
    assert!(began.elapsed() < ms(5_000));
    assert_eq!(rig.status("Wi-Fi"), NetworkStatus::On);
}

#[test]
fn a_cancel_in_a_race_leaves_no_connection() {
    let origin = Origin::new(4 * 64 * 1024);
    origin.rule(|request| {
        if request.from() < 64 * KIB {
            Fault::Crawl(8_192)
        } else {
            Fault::Ok
        }
    });
    let mut rig = Rig::new(&origin, hedging());
    rig.start();
    rig.until("a race", |rig| rig.saw_hedge);
    rig.stop(Stop::Cancelled);
    let began = std::time::Instant::now();
    while origin.connections().0 > 0 {
        assert!(began.elapsed() < ms(5_000), "a connection is still open");
        std::thread::sleep(ms(5));
    }
}
