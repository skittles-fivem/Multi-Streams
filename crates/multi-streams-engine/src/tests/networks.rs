//! Networks that come, go, fail, are hidden or run out of data.

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use multi_streams_net::NetError;
use multi_streams_net::fakes::Behaviour;
use multi_streams_types::engine::Command;
use multi_streams_types::error::Error;
use multi_streams_types::state::{DownloadStatus, NetworkPreference, NetworkStatus};
use multi_streams_types::transfer::HostAction;

use super::*;

fn status<'a>(state: &'a Snapshot, id: DownloadId, network: &str) -> Option<&'a NetworkStatus> {
    let networks = &state.download(id)?.info.networks;
    let network = networks.iter().find(|n| n.id == NetworkId::from(network));
    network.map(|n| &n.status)
}

fn switch(id: DownloadId, network: &str, on: bool) -> Command {
    Command::SetNetwork {
        id,
        network: network.into(),
        on,
    }
}

fn hide(network: &str, name: Option<&str>) -> Command {
    Command::SetNetworkHidden {
        network: network.into(),
        name: name.map(str::to_owned),
    }
}

#[test]
fn a_network_that_goes_is_offline_and_goes_on_when_it_is_back() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    rig.http.hold(None);
    rig.networks.set(vec![network("Ethernet", 2)]);
    app.until("offline", |s| {
        status(s, id, "Wi-Fi") == Some(&NetworkStatus::Offline) || finished(s, id).is_some()
    });
    rig.http.take_calls();
    rig.networks
        .set(vec![network("Wi-Fi", 9), network("Ethernet", 2)]);
    app.until_finished(id);
}

#[test]
fn a_running_download_waits_for_its_network_rather_than_failing() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(0));
    let id = app.start(rig.request(1));
    app.settle();
    // Without a hint too.
    rig.networks.set_quietly(vec![]);
    app.until("offline", |s| {
        status(s, id, "Wi-Fi") == Some(&NetworkStatus::Offline)
    });
    rig.http.hold(None);
    app.settle();
    assert_eq!(app.download(id).info.status, DownloadStatus::Downloading);
    assert_eq!(app.download(id).info.bytes_downloaded, 0);
    rig.networks.set_quietly(vec![network("Wi-Fi", 1)]);
    app.until_finished(id);
}

#[test]
fn a_new_address_reconnects_and_an_added_one_only_wakes() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(0));
    app.start(rig.request(1));
    app.settle();
    rig.http.take_calls();
    let mut both = network("Wi-Fi", 1);
    both.addresses.extend(network("Wi-Fi", 7).addresses);
    rig.networks.set(vec![both, network("Ethernet", 2)]);
    app.settle();
    let calls = rig.http.take_calls();
    assert!(calls.contains(&"wake".to_owned()), "{calls:?}");
    assert!(!calls.contains(&"reconnect".to_owned()), "{calls:?}");
    rig.networks
        .set(vec![network("Wi-Fi", 7), network("Ethernet", 2)]);
    app.settle();
    let calls = rig.http.take_calls();
    assert!(calls.contains(&"reconnect".to_owned()), "{calls:?}");
    // And after a sleep everything is.
    app.done(Command::SystemResumed);
    let calls = rig.http.take_calls();
    assert_eq!(calls[..2], ["resumed", "reconnect"]);
}

#[test]
fn a_download_fails_only_when_every_network_has() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(0));
    let mut request = rig.request(1);
    request.networks.push("Ethernet".into());
    let id = app.start(request);
    app.settle();
    rig.http.hold(Some(0));
    let fail = |network: &str| {
        rig.http.fail_next(HostAction::FailNetwork {
            network: network.into(),
            error: Error::other(format!("{network} was refused")),
        });
    };
    fail("Wi-Fi");
    app.until("one failed", |s| {
        matches!(status(s, id, "Wi-Fi"), Some(NetworkStatus::Failed(_)))
    });
    app.settle();
    assert_eq!(app.download(id).info.status, DownloadStatus::Downloading);
    fail("Ethernet");
    app.until_status(id, |s| {
        matches!(s, DownloadStatus::Failed { error, resumable: true }
            if error.user_text().contains("was refused"))
    });
    // Another try clears them all.
    rig.http.hold(None);
    app.done(Command::Resume(id));
    app.until_finished(id);
}

#[test]
fn switching_the_last_network_off_pauses_and_one_on_goes_on() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    app.done(switch(id, "Wi-Fi", false));
    app.until_paused(id);
    rig.http.hold(None);
    app.settle();
    assert_eq!(done_blocks(app.download(id)), 1);
    app.done(switch(id, "Ethernet", true));
    let entry = app.until_finished(id);
    let by: BTreeMap<_, _> = (entry.info.networks.iter())
        .map(|n| (n.id.to_string(), n.bytes_downloaded))
        .collect();
    assert_eq!(by["Wi-Fi"], MIB);
    assert_eq!(by["Ethernet"], SIZE - MIB);

    // But one that the user paused stays paused.
    rig.http.hold(Some(0));
    let id = app.start(rig.request(2));
    app.done(Command::Pause(id));
    app.done(switch(id, "Wi-Fi", false));
    app.done(switch(id, "Ethernet", true));
    app.settle();
    let status = &app.download(id).info.status;
    assert!(matches!(status, DownloadStatus::Paused { .. }));
}

#[test]
fn a_server_only_some_networks_reach_is_fetched_over_those() {
    let rig = Rig::new();
    let mut app = rig.start();
    let no_route = |network: &str| {
        let error = NetError::NoRoute {
            host: "127.0.0.1".into(),
        };
        rig.connector
            .behave(&network.into(), Behaviour::Fails(error));
    };
    no_route("Wi-Fi");
    let mut request = rig.request(1);
    request.networks.push("Ethernet".into());
    let id = app.start(request.clone());
    let entry = app.until_finished(id);
    let mut on = entry.info.networks.iter().filter(|n| n.is_enabled());
    assert_eq!(on.next().unwrap().id, "Ethernet".into());
    assert!(on.next().is_none());
    no_route("Ethernet");
    assert!(app.wait(app.engine.start(request, None)).is_err());
}

#[test]
fn hiding_a_network_reaches_running_downloads_and_the_last_one_stays() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(0));
    let mut request = rig.request(1);
    request.networks.push("Ethernet".into());
    let id = app.start(request);
    app.settle();
    app.done(hide("Wi-Fi", Some("  ")));
    app.until("it is off", |s| {
        !is_on(s.download(id).unwrap(), "Wi-Fi")
            && s.networks
                .found
                .as_ref()
                .is_some_and(|found| found.len() == 1)
    });
    let error = app.send(hide("Ethernet", Some("Cable"))).unwrap_err();
    assert_eq!(error.user_text(), "The only network can’t be hidden.");
    // Nor by the settings.
    let mut preferences = app.state().settings.settings.network_preferences.clone();
    let hidden = NetworkPreference {
        hidden: Some("Cable".into()),
        ..NetworkPreference::default()
    };
    preferences.insert("Ethernet".into(), hidden);
    let patch = SettingsPatch {
        network_preferences: Some(preferences),
        ..SettingsPatch::default()
    };
    assert!(app.send(Command::UpdateSettings(Box::new(patch))).is_err());
    app.quit();

    // It stays hidden, and one that is gone can be hidden and shown.
    let mut app = rig.start();
    let found = app.state().networks.found.clone().unwrap();
    assert_eq!(found.len(), 1);
    app.done(hide("Old dongle", Some("Old dongle")));
    app.done(hide("Old dongle", None));
    app.done(hide("Wi-Fi", None));
    app.until("both", |s| {
        s.networks
            .found
            .as_ref()
            .is_some_and(|found| found.len() == 2)
    });
    // Shown again, it is still off where it was switched off.
    assert!(!is_on(app.download(id), "Wi-Fi"));
}

#[test]
fn a_network_without_data_left_stops_and_goes_on_with_a_new_period() {
    let rig = Rig::new();
    let mut app = rig.start();
    let preference = |limit| SettingsPatch {
        network_preferences: Some(BTreeMap::from([(
            "Wi-Fi".into(),
            NetworkPreference {
                data_limit: NonZeroU64::new(limit),
                data_limit_period: multi_streams_types::state::DataLimitPeriod::Day,
                ..NetworkPreference::default()
            },
        )])),
        ..SettingsPatch::default()
    };
    app.set(preference(1_000));
    rig.http.hold(Some(0));
    let id = app.start(rig.request(1));
    // What the workers of a real transfer do with every read.
    let limits = rig.limits.lock().unwrap().clone().unwrap();
    limits.take(&"Wi-Fi".into(), 999);
    app.settle();
    assert_eq!(status(app.state(), id, "Wi-Fi"), Some(&NetworkStatus::On));
    limits.take(&"Wi-Fi".into(), 1);
    let is_out = |s: &Snapshot| status(s, id, "Wi-Fi") == Some(&NetworkStatus::LimitReached);
    app.until("the limit", is_out);
    app.until("the count", |s| {
        s.usage.get(&NetworkId::from("Wi-Fi")) == Some(&1_000)
    });
    // A higher one, and it goes on.
    app.set(preference(2_000));
    app.until("more", |s| {
        status(s, id, "Wi-Fi") == Some(&NetworkStatus::On)
    });
    limits.take(&"Wi-Fi".into(), 1_000);
    app.until("the limit", is_out);
    // It lasts across a restart, and until the next day.
    drop(limits);
    app.quit();
    let mut app = rig.start();
    app.until("the count", |s| {
        s.usage.get(&NetworkId::from("Wi-Fi")) == Some(&2_000)
    });
    app.done(Command::Resume(id));
    app.until("the limit", is_out);
    app.done(Command::ResetUsage("Wi-Fi".into()));
    app.until("a new count", |s| {
        status(s, id, "Wi-Fi") == Some(&NetworkStatus::On) && s.usage.is_empty()
    });
    let limits = rig.limits.lock().unwrap().clone().unwrap();
    limits.take(&"Wi-Fi".into(), 5_000);
    app.until("the limit", is_out);
    rig.clock.set(NOON + 24 * 3_600_000);
    app.until("the next day", |s| {
        status(s, id, "Wi-Fi") == Some(&NetworkStatus::On)
    });
    rig.http.hold(None);
    app.until_finished(id);
}

#[test]
fn off_and_on_again_at_once_ends_in_one_run() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    rig.http.take_calls();
    let both = [false, true].map(|on| app.engine.send(switch(id, "Wi-Fi", on)));
    for answer in both {
        app.wait(answer).unwrap();
    }
    app.until_status(id, |s| *s == DownloadStatus::Downloading);
    app.settle();
    let calls = rig.http.take_calls();
    let runs = calls.iter().filter(|call| *call == "reset");
    assert_eq!(runs.count(), 1, "{calls:?}");
    rig.http.hold(None);
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn a_fresh_link_is_compared_only_over_a_network_that_may_still_be_used() {
    let rig = Rig::new();
    let mut app = rig.start();
    app.set(SettingsPatch {
        network_preferences: Some(BTreeMap::from([(
            "Wi-Fi".into(),
            NetworkPreference {
                data_limit: NonZeroU64::new(1_000),
                ..NetworkPreference::default()
            },
        )])),
        ..SettingsPatch::default()
    });
    rig.http.hold(Some(1));
    let mut request = rig.request(1);
    request.networks.push("Ethernet".into());
    let id = app.start(request);
    app.until_blocks(id, 1);
    let limits = rig.limits.lock().unwrap().clone().unwrap();
    limits.take(&"Wi-Fi".into(), 1_000);
    app.until("the limit", |s| {
        status(s, id, "Wi-Fi") == Some(&NetworkStatus::LimitReached)
    });
    app.done(Command::Pause(id));
    app.until_paused(id);
    app.settle();
    rig.http.take_calls();
    let relink = |app: &App| {
        app.send(Command::Relink {
            id,
            link: multi_streams_types::engine::LinkRequest {
                url: url(1),
                browser: None,
            },
            force: false,
        })
    };
    let compared = || {
        let calls = rig.http.take_calls().into_iter();
        let compared = calls.filter(|call| call.starts_with("same_file over "));
        compared.collect::<Vec<_>>()
    };
    assert_eq!(relink(&app), Ok(Reply::Done));
    assert_eq!(compared(), ["same_file over Ethernet"]);
    app.until_status(id, |s| matches!(s, DownloadStatus::Downloading));
    app.done(Command::Pause(id));
    app.until_paused(id);
    app.settle();
    // Nor over one that was switched off for it.
    app.done(Command::SetNetwork {
        id,
        network: "Ethernet".into(),
        on: false,
    });
    let why = relink(&app).unwrap_err();
    assert!(why.user_text().contains("Switch another one on"), "{why}");
    assert_eq!(compared(), [""; 0]);
}

/// Finds the picked network usable, and then that network goes.
struct Goes(Arc<FakeConnector>, Arc<FakeNetworks>);

impl multi_streams_net::Connector for Goes {
    fn connect<'a>(
        &'a self,
        request: multi_streams_net::ConnectRequest<'a>,
    ) -> multi_streams_types::future::BoxFuture<'a, Result<multi_streams_net::Conn, NetError>> {
        self.0.connect(request)
    }

    fn compatible<'a>(
        &'a self,
        host: &'a str,
        networks: &'a [NetworkId],
        deadline: Instant,
    ) -> multi_streams_types::future::BoxFuture<'a, Result<Vec<NetworkId>, NetError>> {
        Box::pin(async move {
            let found = self.0.compatible(host, networks, deadline).await;
            self.1.set(vec![network("Ethernet", 2)]);
            tokio::time::sleep(Duration::from_millis(200)).await;
            found
        })
    }
}

#[test]
fn a_new_download_never_takes_a_network_that_was_not_picked() {
    let rig = Rig::new();
    let mut parts = rig.parts();
    parts.connector = Arc::new(Goes(rig.connector.clone(), rig.networks.clone()));
    let mut app = App::over(Engine::start(parts).unwrap());
    let started = app.wait(app.engine.start(rig.request(1), None));
    let why = started.unwrap_err();
    assert!(why.user_text().contains("isn’t there any more"), "{why}");
    app.settle();
    assert!(app.state().downloads.is_empty() && app.state().history.is_empty());
    assert!(multi_streams_testkit::folder::names_in(&rig.out()).is_empty());
}

#[test]
fn a_links_login_is_in_no_file() {
    let rig = Rig::new();
    let mut app = rig.start();
    let mut request = rig.request(1);
    request.url = "http://me:hunter2@127.0.0.1/file-1.bin?X-Signature=SIGNED".into();
    if let StartSource::Http(source) = &mut request.source {
        source.requested_url = Some(request.url.clone());
    }
    rig.http.hold(Some(1));
    let id = app.start(request.clone());
    app.until_blocks(id, 1);
    app.quit();
    let manifest = std::fs::read_to_string(rig.manifest(id)).unwrap();
    assert!(!manifest.contains("hunter2") && !manifest.contains("SIGNED"));
    rig.http.hold(None);
    let mut app = rig.start();
    assert_eq!(app.download(id).info.url, request.url);
    app.done(Command::Resume(id));
    app.until_finished(id);
    app.quit();
    let history = std::fs::read_to_string(rig.data().join("history.json")).unwrap();
    assert!(!history.contains("hunter2"), "{history}");
    assert!(!rig.log().contains("hunter2") && !rig.log().contains("SIGNED"));
}

#[test]
fn a_limit_set_while_the_usage_is_being_saved_is_in_force_once_that_is_done() {
    use std::os::windows::fs::OpenOptionsExt;
    let mut rig = Rig::new();
    // Nothing looks at the counts by itself.
    rig.timings.look = Duration::from_secs(60);
    rig.timings.save_usage = Duration::ZERO;
    let mut app = rig.start();
    let limit = |networks: &[&str]| {
        let limited = networks.iter().map(|&name| {
            let preference = NetworkPreference {
                data_limit: NonZeroU64::new(1_000),
                ..NetworkPreference::default()
            };
            (name.into(), preference)
        });
        SettingsPatch {
            network_preferences: Some(limited.collect()),
            ..SettingsPatch::default()
        }
    };
    app.set(limit(&["Wi-Fi", "Phone"]));
    let limits = rig.limits.lock().unwrap().clone().unwrap();
    let used = |name: &str| limits.take(&name.into(), 1_000);
    used("Wi-Fi");
    let file = rig.data().join("network-usage.json");
    let end = Instant::now() + PATIENCE;
    while !file.exists() {
        assert!(Instant::now() < end, "it is not saved");
        std::thread::sleep(Duration::from_millis(10));
    }
    app.settle();
    let mut alone = std::fs::OpenOptions::new();
    let lock = alone.read(true).share_mode(0).open(&file).unwrap();
    used("Ethernet");
    // Has it counted, and saved: that waits for the file, and the counts with it.
    used("Phone");
    app.settle();
    app.set(limit(&["Wi-Fi", "Phone", "Ethernet"]));
    drop(lock);
    let end = Instant::now() + Duration::from_secs(10);
    while !limits.limit_reached(&"Ethernet".into()) {
        assert!(Instant::now() < end, "the limit is not in force");
        std::thread::sleep(Duration::from_millis(10));
    }
}
