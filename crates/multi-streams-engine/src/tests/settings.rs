//! The settings: saved, in force, and shown without passwords.

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use multi_streams_types::engine::{Command, OfferedLink, Reply};
use multi_streams_types::settings::PasswordChange;
use multi_streams_types::state::{
    DownloadStatus, NetworkPreference, ProxyConfig, ProxyType, SavedPassword, Secret,
};

use super::*;

fn proxy(host: &str) -> SettingsPatch {
    let preference = NetworkPreference {
        proxy: Some(ProxyConfig {
            enabled: true,
            kind: ProxyType::Socks5,
            host: host.into(),
            port: 1080,
            username: Some("me".into()),
            password: SavedPassword::None,
        }),
        ..NetworkPreference::default()
    };
    SettingsPatch {
        network_preferences: Some(BTreeMap::from([("Wi-Fi".into(), preference)])),
        ..SettingsPatch::default()
    }
}

#[test]
fn a_proxy_is_in_force_at_once_and_its_password_never_shown() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(0));
    app.start(rig.request(1));
    app.settle();
    rig.http.take_calls();
    let mut patch = proxy("127.0.0.1");
    let password = PasswordChange::Set(Secret::new("hunter2"));
    patch.proxy_passwords.insert("Wi-Fi".into(), password);
    app.set(patch);
    let used = rig.proxies.get(&"Wi-Fi".into()).unwrap();
    assert_eq!(used.password, SavedPassword::Known(Secret::new("hunter2")));
    assert!(rig.http.take_calls().contains(&"reconnect".to_owned()));
    app.catch_up();
    let view = &app.state().settings;
    assert!(view.with_password.contains(&NetworkId::from("Wi-Fi")));
    let shown = view.settings.network_preferences.values();
    for preference in shown {
        let password = &preference.proxy.as_ref().unwrap().password;
        assert_eq!(*password, SavedPassword::None);
    }
    // Something else changes nothing for the connections.
    app.at_once(3);
    assert!(!rig.http.take_calls().contains(&"reconnect".to_owned()));
    app.quit();

    let app = rig.start();
    app.done(Command::RefreshNetworks);
    let used = rig.proxies.get(&"Wi-Fi".into()).unwrap();
    assert_eq!(used.password, SavedPassword::Known(Secret::new("hunter2")));
    app.quit();
    // A password that can't be read must not look like none.
    rig.secrets.refuse(true);
    let app = rig.start();
    app.done(Command::RefreshNetworks);
    let view = &app.state().settings;
    assert!(view.unreadable_password.contains(&NetworkId::from("Wi-Fi")));
    let used = rig.proxies.get(&"Wi-Fi".into()).unwrap();
    assert_eq!(used.password, SavedPassword::Unreadable);
    assert!(!rig.log().contains("hunter2"));
}

#[test]
fn settings_that_can_not_be_saved_change_nothing() {
    let rig = Rig::new();
    let mut app = rig.start();
    app.at_once(3);
    let file = rig.data().join("app-settings.json");
    let was = fs::read(&file).unwrap();
    fs::remove_file(&file).unwrap();
    // A folder in its place can't be replaced.
    fs::create_dir(&file).unwrap();
    fs::write(file.join("x"), "").unwrap();
    let patch = SettingsPatch {
        downloads_at_once: Some(DownloadsAtOnce::MAX),
        ..SettingsPatch::default()
    };
    assert!(app.send(Command::UpdateSettings(Box::new(patch))).is_err());
    app.catch_up();
    let shown = app.state().settings.settings.downloads_at_once;
    assert_eq!(shown, DownloadsAtOnce::clamped(3));
    fs::remove_dir_all(&file).unwrap();
    fs::write(&file, was).unwrap();
    app.at_once(4);
}

#[test]
fn a_broken_settings_file_is_kept_told_of_and_starts_nothing_by_itself() {
    let rig = Rig::new();
    let mut app = rig.start();
    let schedule = multi_streams_types::state::DownloadSchedule {
        enabled: true,
        start_minute: 11 * 60,
        end_minute: 13 * 60,
        ..Default::default()
    };
    app.set(SettingsPatch {
        download_schedule: Some(schedule),
        ..SettingsPatch::default()
    });
    rig.http.hold(Some(0));
    let id = app.start(rig.request(1));
    app.quit();
    fs::write(rig.data().join("app-settings.json"), "{ not json").unwrap();
    rig.http.hold(None);
    let mut app = rig.start();
    assert_eq!(app.state().notices.len(), 1);
    let text = &app.state().notices[0].text;
    assert!(text.contains("Your proxies, speed and data limits, hidden networks"));
    // The hours it was to keep to are lost, and so is the proxy, so the user has to say. Setting
    // something else, or starting the app again, says nothing.
    for _ in 0..2 {
        app.set(SettingsPatch {
            theme: Some(Some(multi_streams_types::state::Theme::Dark)),
            ..SettingsPatch::default()
        });
        app.settle();
        let status = app.download(id).info.status.clone();
        assert!(
            matches!(status, DownloadStatus::Paused { .. }),
            "{status:?}"
        );
        app.quit();
        app = rig.start();
    }
    app.done(Command::Resume(id));
    app.until_finished(id);
    // It is told again at each launch, until the user has closed it.
    let [notice] = &app.state().notices[..] else {
        panic!("{:?}", app.state().notices);
    };
    assert!(notice.text.contains("still lacks the settings"));
    let notice = notice.id;
    app.done(Command::DismissNotice(notice));
    app.quit();
    assert!(rig.start().state().notices.is_empty());
}

#[test]
fn links_from_the_desktop_wait_until_they_are_used_or_dismissed() {
    let rig = Rig::new();
    let mut app = rig.start();
    let offer = |app: &App, link: &str| app.send(Command::OfferLink(OfferedLink(link.into())));
    assert_eq!(offer(&app, "https://example.com"), Ok(Reply::Offered(None)));
    let Ok(Reply::Offered(Some(first))) = offer(&app, "magnet:?xt=1") else {
        panic!("not taken");
    };
    let Ok(Reply::Offered(Some(second))) = offer(&app, "magnet:?xt=2") else {
        panic!("not taken");
    };
    app.until("both", |s| s.links.len() == 2);
    app.done(Command::DismissLink(first));
    let id = app.wait(app.engine.start(rig.request(1), Some(second)));
    app.until("none", |s| s.links.is_empty());
    app.until_finished(id.unwrap());
}

#[test]
fn speed_limits_are_in_force_at_once_and_after_a_restart() {
    let rig = Rig::new();
    let app = rig.start();
    let wait = || {
        let limits = rig.limits.lock().unwrap().clone().unwrap();
        limits.take(&"Wi-Fi".into(), 10_000)
    };
    assert_eq!(wait(), Duration::ZERO);
    let limit = |bytes| SettingsPatch {
        speed_limit: Some(NonZeroU64::new(bytes)),
        ..SettingsPatch::default()
    };
    app.set(limit(1_000));
    assert!(wait() > Duration::from_secs(5));
    app.set(limit(0));
    assert_eq!(wait(), Duration::ZERO);
    // The slow mode's stands in for the other.
    app.set(SettingsPatch {
        slow_mode: Some(true),
        slow_mode_speed: NonZeroU64::new(500),
        ..SettingsPatch::default()
    });
    assert!(wait() > Duration::from_secs(10));
    app.quit();
    let app = rig.start();
    app.done(Command::RefreshNetworks);
    assert!(wait() > Duration::from_secs(10));
}
