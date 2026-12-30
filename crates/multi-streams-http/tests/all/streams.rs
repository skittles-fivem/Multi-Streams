//! How many streams there are.

use std::collections::BTreeSet;
use std::sync::Arc;

use multi_streams_types::state::Streams;

use crate::origin::{Fault, Origin};
use crate::rig::{KIB, MIB, Rig, Setup, Tap, ms, quick};

fn auto() -> Setup {
    let mut timings = quick();
    timings.busy = ms(60_000);
    Setup {
        streams: Streams::Auto,
        timings,
        ..Setup::default()
    }
}

fn peak(rig: &Rig) -> u32 {
    rig.state().details.peak_streams
}

#[test]
fn auto_grows_to_32_and_no_further() {
    let origin = Origin::new(24 * MIB as usize).shared_rate(6 * MIB);
    let mut rig = Rig::new(&origin, auto());
    rig.start();
    assert_eq!(rig.streams(), 8);
    rig.until("32", |rig| rig.streams() == 32);
    rig.finish(&origin.file().content);
    assert_eq!(peak(&rig), 32);
}

#[test]
fn two_downloads_at_once_each_reach_32() {
    let connector = Arc::new(Tap::default());
    let origins = [(); 2].map(|()| Origin::new(24 * MIB as usize).shared_rate(6 * MIB));
    std::thread::scope(|scope| {
        for origin in &origins {
            let connector = connector.clone();
            scope.spawn(move || {
                let mut rig = Rig::over(origin, auto(), connector);
                rig.start();
                rig.until("32", |rig| rig.streams() == 32);
                // And stay there while there is work for them.
                while rig.state().blocks.iter().filter(|b| !b.is_done()).count() > 64 {
                    assert_eq!(rig.streams(), 32);
                    rig.step();
                }
                rig.finish(&origin.file().content);
            });
        }
    });
}

#[test]
fn a_server_with_room_for_four_ends_up_with_four() {
    for beyond in [Fault::Status(503), Fault::StallHeaders] {
        let origin = Origin::new(16 * MIB as usize).shared_rate(4 * MIB);
        let given = beyond.clone();
        let mut accepted = BTreeSet::new();
        origin.rule(move |request| {
            if accepted.len() < 4 {
                accepted.insert(request.connection);
            }
            if accepted.contains(&request.connection) {
                Fault::Ok
            } else {
                given.clone()
            }
        });
        let mut setup = auto();
        setup.timings.stall = ms(20_000);
        setup.timings.silent = ms(800);
        setup.timings.patient = ms(800);
        let mut rig = Rig::new(&origin, setup);
        rig.start();
        let mut last = 0;
        rig.until("nearly done", |rig| {
            last = rig.streams();
            rig.download.info.bytes_downloaded > 14 * MIB
        });
        assert_eq!(peak(&rig), 8, "{beyond:?}");
        assert_eq!(last, 4, "{beyond:?}");
        rig.finish(&origin.file().content);
    }
}

#[test]
fn a_server_that_is_busy_for_everyone_is_not_taken_to_want_fewer() {
    let origin = Origin::new(16 * MIB as usize).shared_rate(8 * MIB);
    origin.rule(|request| {
        if request.n <= 24 {
            Fault::Status(503)
        } else {
            Fault::Ok
        }
    });
    let mut rig = Rig::new(&origin, auto());
    rig.complete(&origin);
    assert!(peak(&rig) > 8, "{}", peak(&rig));
}

#[test]
fn a_pick_stays_as_it_is() {
    let origin = Origin::new(8 * MIB as usize).shared_rate(8 * MIB);
    let mut rig = Rig::new(
        &origin,
        Setup {
            streams: Streams::fixed(4).unwrap(),
            ..auto()
        },
    );
    rig.complete(&origin);
    assert_eq!(peak(&rig), 4);
}

#[test]
fn a_running_download_follows_every_change() {
    let origin = Origin::new(48 * MIB as usize).shared_rate(8 * MIB);
    let mut rig = Rig::new(&origin, auto());
    rig.start();
    for count in [4, 64, 2, 128] {
        rig.set_streams(Streams::fixed(count).unwrap()).unwrap();
        rig.until(&count.to_string(), |rig| rig.streams() == count as usize);
        rig.run_for(ms(400));
        // All of them really fetch something.
        let connections = origin.connections().1;
        assert_eq!(rig.streams(), count as usize);
        assert!(connections >= count as usize);
    }
    for count in [0, 129] {
        assert_eq!(
            Streams::fixed(count).unwrap_err().detail(),
            "Pick from 1 to 128 streams."
        );
    }
    rig.set_streams(Streams::Auto).unwrap();
    rig.until("32 or fewer", |rig| rig.streams() <= 32);
    origin.set_shared_rate(None);
    rig.finish(&origin.file().content);
    assert_eq!(peak(&rig), 128);
    assert_eq!(
        rig.retries(),
        0,
        "a change interrupts nobody's block for good"
    );
}

#[test]
fn a_change_while_paused_is_for_the_next_run() {
    let origin = Origin::new(16 * MIB as usize).shared_rate(8 * MIB);
    let mut rig = Rig::new(
        &origin,
        Setup {
            streams: Streams::fixed(2).unwrap(),
            ..auto()
        },
    );
    rig.start();
    rig.until("some of it", |rig| rig.download.info.bytes_downloaded > MIB);
    rig.pause();
    rig.set_streams(Streams::fixed(128).unwrap()).unwrap();
    assert_eq!(rig.transfer.workers(), 0);
    rig.start();
    assert_eq!(rig.streams(), 128);
    rig.finish(&origin.file().content);
}

#[test]
fn a_small_file_has_no_more_streams_than_blocks() {
    let origin = Origin::new(3 * 64 * 1024);
    let mut rig = Rig::new(&origin, auto());
    rig.complete(&origin);
    assert_eq!(peak(&rig), 3);
    assert_eq!(origin.sent(), 3 * 64 * KIB);
}

#[test]
fn a_change_does_not_wait_for_a_tick() {
    let origin = Origin::new(16 * MIB as usize).shared_rate(8 * MIB);
    let mut rig = Rig::new(
        &origin,
        Setup {
            streams: Streams::fixed(16).unwrap(),
            tick: ms(600_000),
            ..auto()
        },
    );
    rig.start();
    rig.until("some of it", |rig| rig.download.info.bytes_downloaded > MIB);
    rig.set_streams(Streams::fixed(2).unwrap()).unwrap();
    rig.until("2", |rig| rig.streams() == 2);
    rig.set_streams(Streams::fixed(32).unwrap()).unwrap();
    assert_eq!(rig.streams(), 32);
    origin.set_shared_rate(None);
    rig.finish(&origin.file().content);
}
