//! Several networks, and networks that come and go. They are pretended: see the note in `main.rs`.

use multi_streams_net::NetError;
use multi_streams_net::fakes::Behaviour;
use multi_streams_types::error::ErrorKind;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::{NetworkStatus, Streams};

use crate::origin::{Fault, Origin};
use crate::rig::{MIB, Rig, Setup, ms, quick};

fn two() -> Setup {
    Setup {
        networks: vec!["Wi-Fi", "Phone"],
        ..Setup::default()
    }
}

fn of(network: &str) -> impl Fn(&crate::origin::Request) -> bool + use<> {
    let network = NetworkId::from(network);
    move |request| request.network.as_ref() == Some(&network)
}

#[test]
fn two_networks_share_a_file_and_each_is_credited_what_it_was_sent() {
    let origin = Origin::new(4 * MIB as usize).shared_rate(8 * MIB);
    let mut rig = Rig::new(&origin, two());
    rig.complete(&origin);
    for name in ["Wi-Fi", "Phone"] {
        let is_its = of(name);
        let log = origin.log();
        let served: u64 = (log.iter().filter(|e| is_its(&e.request)))
            .map(|entry| entry.sent())
            .sum();
        assert_eq!(rig.got(name), served, "{name}");
        assert!(served > MIB / 2, "{name} did its part: {served}");
        assert_eq!(rig.limits.taken(&name.into()), served);
    }
}

#[test]
fn a_network_the_server_always_refuses_leaves_the_file_to_the_other() {
    let origin = Origin::new(2 * MIB as usize).shared_rate(2 * MIB);
    let is_phone = of("Phone");
    origin.rule(move |request| {
        if is_phone(request) {
            Fault::Status(503)
        } else {
            Fault::Ok
        }
    });
    let mut rig = Rig::new(&origin, two());
    rig.complete(&origin);
    let NetworkStatus::Failed(error) = rig.status("Phone") else {
        panic!("{:?}", rig.status("Phone"));
    };
    assert_eq!(error.kind(), ErrorKind::HttpStatus { status: 503 });
    assert_eq!(rig.got("Phone"), 0);
}

#[test]
fn a_network_without_a_way_there_is_given_up_at_once() {
    let origin = Origin::new(MIB as usize);
    let mut rig = Rig::new(&origin, two());
    let no_route = NetError::NoRoute {
        host: "127.0.0.1".into(),
    };
    let phone = "Phone".into();
    rig.connector
        .inner
        .behave(&phone, Behaviour::Fails(no_route));
    rig.complete(&origin);
    let NetworkStatus::Failed(error) = rig.status("Phone") else {
        panic!("{:?}", rig.status("Phone"));
    };
    assert_eq!(error.kind(), ErrorKind::NoRoute);
    let asked = rig.connector.inner.take_asked();
    let tries = asked.iter().filter(|a| a.network.as_ref() == Some(&phone));
    assert!(tries.count() <= 2, "once for each stream");
}

#[test]
fn a_network_that_drops_is_waited_for_and_never_fails_the_download() {
    let origin = Origin::new(4 * MIB as usize).shared_rate(4 * MIB);
    let mut setup = Setup::default();
    setup.timings.silent = ms(400);
    setup.timings.patient = ms(400);
    setup.streams = Streams::fixed(4).unwrap();
    let mut rig = Rig::new(&origin, setup);
    let wifi = NetworkId::from("Wi-Fi");
    rig.start();
    rig.until("some of it", |rig| rig.download.info.bytes_downloaded > MIB);
    let refused = NetError::connect(&std::io::ErrorKind::ConnectionRefused.into());
    rig.connector.inner.behave(&wifi, Behaviour::Fails(refused));
    rig.connector.inner.cut(&wifi);
    // Many more tries than a server's wrong answers would be given.
    rig.until("it can't get through", |rig| {
        rig.status("Wi-Fi") == NetworkStatus::Unreachable
    });
    rig.run_for(ms(1_500));
    assert!(rig.running);
    assert_eq!(rig.streams(), 1, "a single one keeps trying");
    assert!(rig.connector.inner.take_asked().len() > 12);
    rig.connector.inner.behave(&wifi, Behaviour::Works);
    rig.until("all are back", |rig| rig.streams() == 4);
    assert_eq!(rig.status("Wi-Fi"), NetworkStatus::On);
    rig.finish(&origin.file().content);
}

#[test]
fn networks_switched_off_and_on_hand_their_work_over() {
    let origin = Origin::new(6 * MIB as usize).shared_rate(6 * MIB);
    let mut rig = Rig::new(&origin, two());
    rig.start();
    rig.until("some of it", |rig| rig.download.info.bytes_downloaded > MIB);
    rig.network("Phone", NetworkStatus::Off);
    rig.until("its streams are gone", |rig| rig.streams() == 2);
    rig.until("more", |rig| rig.download.info.bytes_downloaded > 2 * MIB);
    let phone = rig.got("Phone");
    rig.run_for(ms(200));
    assert_eq!(rig.got("Phone"), phone, "off is off");
    rig.network("Phone", NetworkStatus::On);
    rig.until("they are back", |rig| rig.streams() == 4);
    rig.network("Wi-Fi", NetworkStatus::Offline);
    rig.finish(&origin.file().content);
    assert!(rig.got("Phone") > phone);
    assert_eq!(rig.retries(), 0);
}

#[test]
fn a_wake_drops_dead_connections_and_waits_out_no_retry() {
    let origin = Origin::new(20 * 64 * 1024);
    let slow = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let is_slow = slow.clone();
    origin.rule(move |_| {
        if is_slow.load(std::sync::atomic::Ordering::SeqCst) {
            Fault::StallHeaders
        } else {
            Fault::Ok
        }
    });
    let mut timings = quick();
    timings.stall = ms(60_000);
    let mut rig = Rig::new(
        &origin,
        Setup {
            timings,
            ..Setup::default()
        },
    );
    rig.start();
    rig.run_for(ms(200));
    slow.store(false, std::sync::atomic::Ordering::SeqCst);
    rig.call(|transfer, cx| transfer.system_resumed(cx));
    rig.wake(true);
    let began = std::time::Instant::now();
    rig.finish(&origin.file().content);
    assert!(began.elapsed() < ms(5_000));

    // The same for a stream that waits before it tries again.
    let origin = Origin::new(4 * 64 * 1024);
    origin.rule(|request| match request.n {
        1..=2 => Fault::Status(500),
        _ => Fault::Ok,
    });
    let mut timings = quick();
    timings.retry = ms(60_000);
    let mut rig = Rig::new(
        &origin,
        Setup {
            timings,
            ..Setup::default()
        },
    );
    rig.start();
    rig.until("both wait", |rig| rig.retries() == 2);
    rig.wake(false);
    let began = std::time::Instant::now();
    rig.finish(&origin.file().content);
    assert!(began.elapsed() < ms(5_000));
}

/// Whatever comes in counts for the limits, though it isn't kept.
#[test]
fn what_is_only_compared_or_passed_through_counts_as_data_too() {
    let origin = Origin::new(20 * 64 * 1024).rate(512 * 1024);
    let mut rig = Rig::new(&origin, Setup::default());
    rig.start();
    rig.until("half", |rig| rig.download.info.bytes_downloaded > 600_000);
    rig.pause();
    let network = "Wi-Fi".into();
    let (before, taken) = (origin.log().len(), rig.limits.taken(&network));
    let same = rig.same_file(&origin.url("/file.bin"));
    assert_eq!(same, multi_streams_http::SameFile::Same);
    let sent: u64 = (origin.log()[before..].iter())
        .map(|entry| entry.sent())
        .sum();
    assert!(sent > 0);
    assert_eq!(rig.limits.taken(&network) - taken, sent);
}

/// As after switching a proxy on: nothing more is asked for over a connection from before.
fn reconnects_while(comparing: bool) {
    let origin = Origin::new(20 * 64 * 1024).rate(512 * 1024);
    let is_sample = |request: &crate::origin::Request| {
        let (from, last) = request.range.unwrap();
        last.unwrap() - from < 16 * 1024
    };
    if comparing {
        let mut other = origin.file();
        other.etag = Some("\"other\"".into());
        origin.version(move |request| (request.n > 3).then(|| other.clone()));
        origin.rule(move |request| {
            if is_sample(request) {
                Fault::Crawl(60_000)
            } else {
                Fault::Ok
            }
        });
    }
    let setup = Setup {
        streams: Streams::fixed(1).unwrap(),
        ..Setup::default()
    };
    let mut rig = Rig::new(&origin, setup);
    rig.start();
    rig.until("the moment", |_| {
        let log = origin.log();
        if comparing {
            log.iter().any(|entry| is_sample(&entry.request))
        } else {
            log.len() > 3
        }
    });
    rig.wake(true);
    let before = origin.log();
    let old = before.last().unwrap().request.connection;
    rig.finish(&origin.file().content);
    let log = origin.log();
    let mut after = log[before.len()..].iter().map(|entry| &entry.request);
    assert!(after.len() > 5);
    assert!(after.all(|request| request.connection != old));
}

#[test]
fn a_new_proxy_ends_a_connection_that_fetches() {
    reconnects_while(false);
}

#[test]
fn a_new_proxy_ends_a_connection_that_compares() {
    reconnects_while(true);
}
