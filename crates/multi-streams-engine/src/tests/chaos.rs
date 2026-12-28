//! Everything at once, seeded (e2e/chaos.spec.ts).

use multi_streams_testkit::Random;
use multi_streams_types::engine::{Command, QueueStep};
use multi_streams_types::error::Error;
use multi_streams_types::state::{DownloadStatus, StreamCount, Streams};
use multi_streams_types::transfer::HostAction;

use super::*;

fn chaos(seed: u64) {
    let mut random = Random(seed);
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(0));
    let ids: Vec<_> = (0..4).map(|n| app.start(rig.request(n))).collect();
    let mut cancelled = Vec::new();
    for _ in 0..120 {
        let id = random.one_of(&ids);
        let network = random.one_of(&["Wi-Fi", "Ethernet"]);
        let command = match random.below(16) {
            0 | 1 => Command::Pause(id),
            2..=4 => Command::Resume(id),
            5 => Command::StartNext(id),
            6 => Command::MoveInQueue {
                id,
                to: random.one_of(&[QueueStep::Earlier, QueueStep::Later]),
            },
            7 | 8 => Command::SetNetwork {
                id,
                network: network.into(),
                on: random.below(2) == 0,
            },
            9 => Command::SetStreams {
                id,
                streams: Streams::Fixed(StreamCount::new(random.within(1, 128) as u32).unwrap()),
            },
            10 => Command::SystemResumed,
            11 => {
                let there = match random.below(4) {
                    0 => vec![],
                    1 => vec![network_named(network, random.within(1, 9))],
                    _ => vec![network_named("Wi-Fi", 1), network_named("Ethernet", 2)],
                };
                rig.networks.set(there);
                Command::RefreshNetworks
            }
            12 => {
                let error = Error::other("chaos");
                rig.http.fail_next(match random.below(2) {
                    0 => HostAction::FailDownload {
                        error,
                        discard: false,
                    },
                    _ => HostAction::FailNetwork {
                        network: network.into(),
                        error,
                    },
                });
                Command::RefreshHistory
            }
            13 => {
                app.quit();
                app = rig.start();
                continue;
            }
            14 if cancelled.is_empty() && random.below(3) == 0 => {
                cancelled.push(id);
                Command::Cancel(id)
            }
            _ => {
                rig.http.hold(Some(random.below(3)));
                std::thread::sleep(Duration::from_millis(random.below(15)));
                continue;
            }
        };
        let sent = app.engine.send(command);
        if random.below(2) == 0 {
            // About one that was cancelled or is finished: an error, and nothing else.
            let _ = app.wait(sent);
        }
        app.catch_up();
    }
    rig.networks.set(vec![
        network_named("Wi-Fi", 1),
        network_named("Ethernet", 2),
    ]);
    // What is left of the failures strikes the first that asks.
    rig.http.hold(None);
    let end = Instant::now() + PATIENCE;
    loop {
        app.catch_up();
        if app.state().downloads.is_empty() {
            break;
        }
        assert!(
            Instant::now() < end,
            "seed {seed}: {:#?}",
            app.state().downloads
        );
        for download in &app.state().downloads {
            let id = download.id();
            if !matches!(
                download.info.status,
                DownloadStatus::Downloading | DownloadStatus::Queued { .. }
            ) {
                let _ = app.send(Command::SetNetwork {
                    id,
                    network: "Wi-Fi".into(),
                    on: true,
                });
                let _ = app.send(Command::Resume(id));
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut names = Vec::new();
    for (number, id) in ids.iter().enumerate() {
        let entry = finished(app.state(), *id);
        assert!(entry.is_some() || cancelled.contains(id), "seed {seed}");
        if entry.is_some() {
            assert_whole(&rig.out().join(format!("file-{number}.bin")), SIZE);
            names.push(format!("file-{number}.bin"));
        }
    }
    app.quit();
    assert_eq!(names_in(&rig.out()), names, "seed {seed}");
    assert_eq!(rig.manifests(), [""; 0], "seed {seed}");
    let log = rig.log();
    assert!(!log.contains("panicked"), "seed {seed}: {log}");
}

fn network_named(name: &str, last: u64) -> multi_streams_types::state::NetworkInterface {
    network(name, last as u8)
}

#[test]
fn chaos_ends_with_the_exact_files() {
    std::thread::scope(|scope| {
        // The last one unplugs a network and switches it off as its last write lands.
        for seed in (1..=8).chain([5239]) {
            scope.spawn(move || chaos(seed));
        }
    });
}
