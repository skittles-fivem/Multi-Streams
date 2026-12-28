//! The app's own speed limit, over whole downloads.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Instant;

use multi_streams_net::{ByteLimits, Limits};
use multi_streams_types::clock::SystemClock;
use multi_streams_types::state::Streams;

use crate::origin::{Fault, Origin};
use crate::rig::{KIB, MIB, Rig, Setup, ms, quick, runtime};

fn limit(bytes_a_second: u64) -> Arc<ByteLimits> {
    let limits = ByteLimits::new(Arc::new(SystemClock));
    limits.set_speeds(NonZeroU64::new(bytes_a_second), BTreeMap::new());
    Arc::new(limits)
}

#[test]
fn streams_that_wait_for_the_limit_are_not_replaced_raced_or_split() {
    let origin = Origin::new(2 * MIB as usize);
    let mut timings = quick();
    // Each far shorter than a stream's turn at the limit takes to come round.
    (timings.warm_up, timings.slow) = (ms(100), ms(200));
    (timings.silent, timings.hedge) = (ms(1_000), ms(300));
    let setup = Setup {
        block: 512 * KIB,
        streams: Streams::fixed(8).unwrap(),
        timings,
        tick: ms(50),
        limits: Some(limit(512 * KIB)),
        ..Setup::default()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.complete(&origin);
    assert!(!rig.saw_hedge && !rig.saw_split);
    let from: Vec<_> = origin.log().iter().map(|e| e.request.from()).collect();
    assert_eq!(from.len(), 4, "one request a block: {from:?}");
    assert_eq!(origin.sent(), 2 * MIB);
    assert_eq!(rig.retries(), 0);
}

#[test]
fn a_dead_connection_is_raced_though_others_keep_the_limit_busy() {
    let origin = Origin::new(4 * MIB as usize);
    let last = 3 * MIB;
    origin.rule(move |request| match request.from() {
        from if from == last => Fault::Cut(100 * KIB, ms(600_000)),
        _ => Fault::Ok,
    });
    let limits = limit(4 * MIB);
    let mut timings = quick();
    (timings.hedge, timings.stall) = (ms(500), ms(20_000));
    let setup = Setup {
        block: MIB,
        streams: Streams::fixed(4).unwrap(),
        timings,
        limits: Some(limits.clone()),
        ..Setup::default()
    };
    // Another download, which takes all that it may.
    let others: Vec<_> = (0..8)
        .map(|_| {
            let limits = limits.clone();
            runtime().spawn(async move {
                let network = "Wi-Fi".into();
                loop {
                    let mut wait = limits.take(&network, 64 * KIB);
                    while !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                        wait = limits.take(&network, 0);
                    }
                }
            })
        })
        .collect();
    let mut rig = Rig::new(&origin, setup);
    let began = Instant::now();
    rig.complete(&origin);
    let took = began.elapsed();
    others.iter().for_each(|other| other.abort());
    assert!(limits.is_pacing(&"Wi-Fi".into()));
    assert!(rig.saw_hedge);
    assert!(took < ms(12_000), "{took:?}");
}
