use std::fs::OpenOptions;
use std::num::{NonZeroU8, NonZeroU64};
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use multi_streams_types::schedule::{ScheduleWindow, schedule_message, schedule_window};
use multi_streams_types::state::{
    DataLimitPeriod, DownloadSchedule, DownloadsAtOnce, NetworkPreference, NetworkPreferences,
    ProxyConfig, ProxyType, SavedPassword, Secret, Settings, SpeedUnit, Theme,
};
use serde_json::{Value, json};

use super::{Folder, net, odd_values};
use crate::secret::tests::FakeSecrets;
use crate::{Dpapi, Notice, PasswordChange, SettingsPatch, Store, for_window};

const FILE: &str = "app-settings.json";
const PASSWORD: &str = "proxy-secret-4f1c";

fn proxy_at(port: u16) -> ProxyConfig {
    ProxyConfig {
        enabled: true,
        kind: ProxyType::Http,
        host: "127.0.0.1".into(),
        port,
        username: Some("reader".into()),
        password: SavedPassword::None,
    }
}

fn with_proxy(proxy: ProxyConfig) -> NetworkPreferences {
    let preference = NetworkPreference {
        proxy: Some(proxy),
        ..Default::default()
    };
    [(net("a"), preference)].into()
}

/// The window's patch: the proxy, and a password if one was typed.
fn proxy_patch(proxy: ProxyConfig, password: Option<&str>) -> SettingsPatch {
    let change = |text| (net("a"), PasswordChange::Set(Secret::new(text)));
    SettingsPatch {
        network_preferences: Some(with_proxy(proxy)),
        proxy_passwords: password.map(change).into_iter().collect(),
        ..Default::default()
    }
}

fn password(settings: &Settings) -> SavedPassword {
    let proxy = settings.network_preferences["a"].proxy.as_ref();
    proxy.unwrap().password.clone()
}

fn known(text: &str) -> SavedPassword {
    SavedPassword::Known(Secret::new(text))
}

fn saved_proxy(folder: &Folder) -> Value {
    folder.json(FILE)["networkPreferences"]["a"]["proxy"].clone()
}

fn folder_patch(path: &str) -> SettingsPatch {
    SettingsPatch {
        default_destination_dir: Some(Some(path.into())),
        ..Default::default()
    }
}

// --- e2e/settings.spec.ts: what is stored ---

#[test]
fn pinned_default_download_directory_persists_across_relaunches() {
    let folder = Folder::new();
    let pinned = PathBuf::from(r"D:\Pinned ☃");
    folder
        .store()
        .settings
        .save(folder_patch(r"D:\Pinned ☃"))
        .unwrap();
    let settings = folder.store().settings.load().value;
    assert_eq!(settings.default_destination_dir, Some(pinned));
}

#[test]
fn one_off_folder_changes_do_not_overwrite_pinned_default() {
    let folder = Folder::new();
    let store = folder.store();
    store.settings.save(folder_patch(r"D:\Pinned")).unwrap();
    let settings = store
        .settings
        .save(SettingsPatch {
            destination_dir: Some(Some(r"D:\OneOff".into())),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(settings.default_destination_dir, Some(r"D:\Pinned".into()));
    assert_eq!(settings.destination_dir, Some(r"D:\OneOff".into()));
}

#[test]
fn changing_default_download_directory_updates_the_destination() {
    let folder = Folder::new();
    folder
        .store()
        .settings
        .save(folder_patch(r"D:\Custom"))
        .unwrap();
    folder
        .store()
        .settings
        .save(folder_patch(r"D:\Second"))
        .unwrap();
    assert_eq!(folder.json(FILE)["defaultDestinationDir"], r"D:\Second");
}

#[test]
fn pinned_default_folder_can_be_unpinned_with_reset_to_default() {
    let folder = Folder::new();
    folder
        .store()
        .settings
        .save(folder_patch(r"D:\Custom"))
        .unwrap();
    let unpin = SettingsPatch {
        default_destination_dir: Some(None),
        ..Default::default()
    };
    folder.store().settings.save(unpin).unwrap();
    assert_eq!(folder.json(FILE).get("defaultDestinationDir"), None);
}

// --- e2e/proxyPassword.spec.ts ---

#[test]
fn proxy_passwords_are_saved_sealed_and_are_kept_on_relaunch() {
    let folder = Folder::new();
    // The real seal, as nothing else proves that the file is safe.
    let open = || Store::new(folder.path(), Arc::new(Dpapi)).unwrap().settings;
    let settings = open()
        .save(proxy_patch(proxy_at(8080), Some(PASSWORD)))
        .unwrap();
    assert_eq!(password(&settings), known(PASSWORD));
    assert!(!folder.text(FILE).contains(PASSWORD));

    // As the window sends it when another field changes: no password, which keeps the saved one.
    let mut patch = proxy_patch(proxy_at(8080), None);
    let preferences = patch.network_preferences.as_mut().unwrap();
    preferences.get_mut("a").unwrap().custom_name = Some("Office".into());
    open().save(patch).unwrap();
    assert!(!folder.text(FILE).contains(PASSWORD));

    let settings = open().load().value;
    assert_eq!(password(&settings), known(PASSWORD));
    assert!(!format!("{settings:?}").contains(PASSWORD));
    let (shown, with_password) = for_window(&settings.network_preferences);
    assert_eq!(shown["a"].custom_name.as_deref(), Some("Office"));
    assert_eq!(shown["a"].proxy, Some(proxy_at(8080)));
    assert!(with_password.contains("a"));
}

#[test]
fn saved_in_the_clear_by_an_older_version_one_is_sealed_at_launch() {
    let folder = Folder::new();
    let clear = json!({ "networkPreferences": { "a": { "proxy": {
        "enabled": true, "type": "http", "host": "127.0.0.1", "port": 8080,
        "username": "reader", "password": PASSWORD,
    } } } });
    folder.write(FILE, clear.to_string());

    // Nothing to seal it with: kept as it was rather than lost.
    let secrets = Arc::new(FakeSecrets::default());
    secrets.works.store(false, Ordering::Relaxed);
    let store = folder.store_with(&secrets);
    store.settings.seal_clear_passwords().unwrap();
    assert_eq!(folder.json(FILE), clear);
    assert_eq!(password(&store.settings.load().value), known(PASSWORD));

    secrets.works.store(true, Ordering::Relaxed);
    store.settings.seal_clear_passwords().unwrap();
    assert!(!folder.text(FILE).contains(PASSWORD));
    assert!(saved_proxy(&folder)["sealedPassword"].is_string());
    assert_eq!(
        password(&folder.store().settings.load().value),
        known(PASSWORD)
    );
}

#[test]
fn a_saved_password_goes_only_to_the_proxy_and_username_it_was_saved_for() {
    let folder = Folder::new();
    let store = folder.store();
    let save = |proxy, typed| store.settings.save(proxy_patch(proxy, typed)).unwrap();
    let changes: [fn(&mut ProxyConfig); 4] = [
        |proxy| proxy.port = 9,
        |proxy| proxy.host = "other.test".into(),
        |proxy| proxy.kind = ProxyType::Socks5,
        |proxy| proxy.username = None,
    ];
    for change in changes {
        save(proxy_at(8080), Some(PASSWORD));
        let mut proxy = proxy_at(8080);
        change(&mut proxy);
        assert_eq!(password(&save(proxy, None)), SavedPassword::None);
        let saved = saved_proxy(&folder);
        assert_eq!(
            (saved.get("password"), saved.get("sealedPassword")),
            (None, None)
        );
        // Nor does it come back with the old proxy.
        assert_eq!(password(&save(proxy_at(8080), None)), SavedPassword::None);
    }

    // The same address written with or without IPv6 brackets is the same proxy.
    let at = |host: &str| ProxyConfig {
        host: host.into(),
        ..proxy_at(8080)
    };
    save(at("::1"), Some(PASSWORD));
    assert_eq!(password(&save(at(" [::1] "), None)), known(PASSWORD));
    assert_eq!(saved_proxy(&folder)["host"], "[::1]");
}

#[test]
fn keeps_the_saved_password_when_another_field_changes_and_clear_removes_it() {
    let folder = Folder::new();
    let store = folder.store();
    store
        .settings
        .save(proxy_patch(proxy_at(8080), Some(PASSWORD)))
        .unwrap();
    let sealed = saved_proxy(&folder)["sealedPassword"].clone();
    // Not even a patch without networks touches it.
    store.settings.save(folder_patch(r"D:\x")).unwrap();
    let off = ProxyConfig {
        enabled: false,
        ..proxy_at(8080)
    };
    store.settings.save(proxy_patch(off, None)).unwrap();
    assert_eq!(saved_proxy(&folder)["sealedPassword"], sealed);

    for clear in [
        PasswordChange::Clear,
        PasswordChange::Set(Secret::default()),
    ] {
        store
            .settings
            .save(proxy_patch(proxy_at(8080), Some(PASSWORD)))
            .unwrap();
        let mut patch = proxy_patch(proxy_at(8080), None);
        patch.proxy_passwords.insert(net("a"), clear);
        let settings = store.settings.save(patch).unwrap();
        assert_eq!(password(&settings), SavedPassword::None);
        assert_eq!(saved_proxy(&folder).get("sealedPassword"), None);
    }
}

#[test]
fn a_password_that_cannot_be_sealed_is_kept_only_until_the_app_quits() {
    let folder = Folder::new();
    let secrets = Arc::new(FakeSecrets::default());
    secrets.works.store(false, Ordering::Relaxed);
    let store = folder.store_with(&secrets);
    store
        .settings
        .save(proxy_patch(proxy_at(8080), Some(PASSWORD)))
        .unwrap();
    store
        .settings
        .save(proxy_patch(proxy_at(8080), None))
        .unwrap();
    assert!(!folder.text(FILE).contains(PASSWORD));
    assert_eq!(password(&store.settings.load().value), known(PASSWORD));
    assert_eq!(
        password(&folder.store().settings.load().value),
        SavedPassword::None
    );
    // It goes with its proxy.
    store.settings.save(proxy_patch(proxy_at(9), None)).unwrap();
    store
        .settings
        .save(proxy_patch(proxy_at(8080), None))
        .unwrap();
    assert_eq!(password(&store.settings.load().value), SavedPassword::None);
}

#[test]
fn a_password_sealed_elsewhere_stays_in_the_file_and_the_proxy_stays_on() {
    let folder = Folder::new();
    folder.write(
        FILE,
        json!({ "networkPreferences": { "a": { "proxy": {
            "enabled": true, "type": "http", "host": "127.0.0.1", "port": 8080,
            "username": "reader", "sealedPassword": "djEwAAAA",
        } } } })
        .to_string(),
    );
    let store = Store::new(folder.path(), Arc::new(Dpapi)).unwrap();
    let settings = store.settings.load().value;
    // So a connection fails, rather than go on without the password or around the proxy.
    assert_eq!(password(&settings), SavedPassword::Unreadable);
    assert!(
        settings.network_preferences["a"]
            .proxy
            .as_ref()
            .unwrap()
            .enabled
    );
    assert!(for_window(&settings.network_preferences).1.contains("a"));

    store.settings.save(folder_patch(r"D:\x")).unwrap();
    store
        .settings
        .save(proxy_patch(proxy_at(8080), None))
        .unwrap();
    assert_eq!(saved_proxy(&folder)["sealedPassword"], "djEwAAAA");
}

// --- e2e/liveNetworks.spec.ts ---

#[test]
fn a_network_whose_id_changes_keeps_what_was_saved_under_its_device_name() {
    let folder = Folder::new();
    let store = folder.store();
    let mut patch = proxy_patch(proxy_at(1080), Some(PASSWORD));
    let preferences = patch.network_preferences.as_mut().unwrap();
    preferences.get_mut("a").unwrap().custom_name = Some("Office dongle".into());
    let before = store.settings.save(patch).unwrap();

    let networks = [(net("usb:ABC"), "a".to_owned()), (net("b"), "b".to_owned())];
    let moved = store.settings.carry_over_device_names(&networks).unwrap();
    let after = folder.store().settings.load().value;
    assert_eq!(moved.as_ref(), Some(&after));
    // Its password too.
    assert_eq!(
        after.network_preferences["usb:ABC"],
        before.network_preferences["a"]
    );
    assert_eq!(after.network_preferences.len(), 1);
    assert_eq!(
        store.settings.carry_over_device_names(&networks).unwrap(),
        None
    );
}

#[test]
fn a_hidden_network_stays_hidden_until_it_is_shown_again() {
    let folder = Folder::new();
    // Neither needs to be there: hiding is most useful for a virtual machine's that is gone.
    let hidden = |name: &str| NetworkPreference {
        hidden: Some(name.into()),
        ..Default::default()
    };
    let names = [
        "vEthernet (Default Switch)",
        "VMware Network Adapter VMnet8",
    ];
    let preferences: NetworkPreferences = names.map(|name| (net(name), hidden(name))).into();
    let patch = |preferences: &NetworkPreferences| SettingsPatch {
        network_preferences: Some(preferences.clone()),
        ..Default::default()
    };
    folder.store().settings.save(patch(&preferences)).unwrap();
    assert_eq!(
        folder.json(FILE)["networkPreferences"],
        json!({
            names[0]: { "hidden": names[0] },
            names[1]: { "hidden": names[1] },
        })
    );
    let store = folder.store();
    assert_eq!(store.settings.load().value.network_preferences, preferences);

    // Shown again, nothing is left to keep. Nor is one hidden under no name.
    let shown = [
        (net(names[0]), NetworkPreference::default()),
        (net(names[1]), hidden("")),
    ];
    store.settings.save(patch(&shown.into())).unwrap();
    assert_eq!(folder.json(FILE), json!({}));
}

// --- e2e/scheduleQueue.spec.ts and e2e/downloadSchedule.spec.ts ---

fn schedule() -> DownloadSchedule {
    DownloadSchedule {
        enabled: true,
        start_minute: 9 * 60,
        end_minute: 17 * 60,
        days: [false, true, true, false, false, false, false],
        end_date: "2026-12-31".parse().ok(),
    }
}

#[test]
fn main_refuses_invalid_schedule_changes_without_clearing_the_existing_window() {
    let folder = Folder::new();
    let store = folder.store();
    let patch = |schedule| SettingsPatch {
        download_schedule: Some(schedule),
        slow_mode: Some(true),
        ..Default::default()
    };
    store
        .settings
        .save(SettingsPatch {
            download_schedule: Some(schedule()),
            ..Default::default()
        })
        .unwrap();
    let error = store
        .settings
        .save(patch(DownloadSchedule {
            days: [false; 7],
            ..schedule()
        }))
        .unwrap_err();
    assert_eq!(
        error.user_text(),
        "Choose different start and stop times and at least one day."
    );
    let settings = folder.store().settings.load().value;
    assert_eq!(settings.download_schedule, schedule());
    assert!(!settings.slow_mode);
}

#[test]
fn a_malformed_saved_schedule_blocks_transfers_and_can_be_disabled_from_settings() {
    let valid = json!({
        "enabled": true, "startMinute": 540, "endMinute": 1020, "days": [1, 2],
        "endDate": "2026-12-31",
    });
    let with = |key: &str, value: Value| {
        let mut schedule = valid.clone();
        schedule[key] = value;
        schedule
    };
    let without = |key: &str| {
        let mut schedule = valid.clone();
        schedule.as_object_mut().unwrap().remove(key);
        schedule
    };
    let utc = |_: i64| 0;
    let folder = Folder::new();
    let load = |schedule: &Value| {
        folder.write(
            FILE,
            json!({ "downloadSchedule": schedule, "slowMode": true }).to_string(),
        );
        folder.store().settings.load().value
    };
    assert_eq!(load(&valid).download_schedule, schedule());
    assert!(
        load(&without("endDate"))
            .download_schedule
            .end_date
            .is_none()
    );

    for invalid in [
        with("days", json!([])),
        with("days", json!([7])),
        with("days", json!([-1])),
        with("days", json!(["1"])),
        with("days", json!([1, null])),
        with("days", json!("1")),
        with("startMinute", json!(-1)),
        with("startMinute", json!(0.5)),
        with("startMinute", json!("540")),
        with("startMinute", json!(f64::NAN)),
        with("startMinute", json!(1020)),
        with("endMinute", json!(1440)),
        with("endMinute", json!(65536 + 1020)),
        with("endDate", json!("2026-02-30")),
        with("endDate", json!("bad")),
        with("endDate", json!(null)),
        with("enabled", json!("false")),
        without("enabled"),
        without("startMinute"),
        without("endMinute"),
        without("days"),
        // Off, but damaged all the same: nobody knows what it was.
        json!({ "enabled": false, "startMinute": 540, "endMinute": 540, "days": [1] }),
        json!(null),
        json!([]),
        json!("off"),
        json!({}),
    ] {
        let settings = load(&invalid);
        assert!(settings.slow_mode, "{invalid}");
        let schedule = &settings.download_schedule;
        for now in [0, 1_766_800_000_000] {
            let window = schedule_window(schedule, now, &utc);
            assert_eq!(window, ScheduleWindow::Invalid, "{invalid}");
        }
        let message = schedule_message(schedule, 0, &utc, Default::default());
        assert_eq!(message.as_deref(), Some("Schedule needs attention"));

        // Saving something else doesn't open it up.
        let store = folder.store();
        store.settings.save(folder_patch(r"D:\x")).unwrap();
        let schedule = folder.store().settings.load().value.download_schedule;
        assert_eq!(schedule_window(&schedule, 0, &utc), ScheduleWindow::Invalid);

        let off = SettingsPatch {
            download_schedule: Some(DownloadSchedule::default()),
            ..Default::default()
        };
        let schedule = store.settings.save(off).unwrap().download_schedule;
        let window = schedule_window(&schedule, 0, &utc);
        assert_eq!(window, ScheduleWindow::Unrestricted);
    }
}

// --- new ---

/// Everything set to something other than its default.
fn full() -> (Settings, SettingsPatch) {
    let amount = |n| NonZeroU64::new(n);
    let preference = NetworkPreference {
        custom_name: Some("Home".into()),
        color_id: Some("teal".into()),
        proxy: Some(ProxyConfig {
            kind: ProxyType::Socks4,
            ..proxy_at(1080)
        }),
        off: true,
        hidden: Some("VM".into()),
        speed_limit: amount(1),
        data_limit: amount((1 << 53) - 1),
        data_limit_period: DataLimitPeriod::Week,
    };
    let settings = Settings {
        welcome_done: true,
        download_schedule: schedule(),
        theme: Some(Theme::Dark),
        look: NonZeroU8::new(3),
        destination_dir: Some(r"D:\Last".into()),
        default_destination_dir: Some(r"\\server\share\Pinned".into()),
        network_preferences: [(net("a"), preference)].into(),
        downloads_at_once: DownloadsAtOnce::MAX,
        speed_limit: amount(5),
        slow_mode: true,
        slow_mode_speed: amount(6).unwrap(),
        speed_unit: SpeedUnit::Bits,
        browser_extension_used: true,
        start_from_browser: false,
        were_lost: true,
    };
    let from = settings.clone();
    let patch = SettingsPatch {
        welcome_done: Some(from.welcome_done),
        download_schedule: Some(from.download_schedule),
        theme: Some(from.theme),
        look: Some(from.look),
        destination_dir: Some(from.destination_dir),
        default_destination_dir: Some(from.default_destination_dir),
        network_preferences: Some(from.network_preferences),
        proxy_passwords: Default::default(),
        downloads_at_once: Some(from.downloads_at_once),
        speed_limit: Some(from.speed_limit),
        slow_mode: Some(from.slow_mode),
        slow_mode_speed: Some(from.slow_mode_speed),
        speed_unit: Some(from.speed_unit),
        browser_extension_used: Some(from.browser_extension_used),
        start_from_browser: Some(from.start_from_browser),
        were_lost: Some(from.were_lost),
    };
    (settings, patch)
}

#[test]
fn every_setting_comes_back_and_an_empty_patch_changes_none() {
    let folder = Folder::new();
    assert_eq!(folder.store().settings.load().value, Settings::default());
    let (settings, patch) = full();
    let store = folder.store();
    assert_eq!(store.settings.save(patch).unwrap(), settings);
    assert_eq!(
        store.settings.save(SettingsPatch::default()).unwrap(),
        settings
    );
    assert_eq!(folder.store().settings.load().value, settings);
    assert_eq!(folder.names(), [FILE]);
}

#[test]
fn settings_from_before_the_extension_start_its_downloads_right_away() {
    let folder = Folder::new();
    folder.write(FILE, r#"{ "welcomeDone": true }"#);
    let settings = folder.store().settings.load().value;
    assert!(settings.welcome_done && settings.start_from_browser);
    assert!(!settings.browser_extension_used);
    let switch = |on| SettingsPatch {
        start_from_browser: Some(on),
        ..Default::default()
    };
    folder.store().settings.save(switch(false)).unwrap();
    assert!(!folder.store().settings.load().value.start_from_browser);
    folder.store().settings.save(switch(true)).unwrap();
    assert!(folder.store().settings.load().value.start_from_browser);
}

#[test]
fn a_bad_value_loses_only_itself() {
    let folder = Folder::new();
    let (settings, patch) = full();
    folder.store().settings.save(patch).unwrap();
    let saved = folder.json(FILE);
    let loaded = |value: &Value| {
        folder.write(FILE, value.to_string());
        let loaded = folder.store().settings.load();
        assert_eq!(loaded.notice, None, "{value}");
        loaded.value
    };
    // Written back, so that what is compared is every field.
    let written = |settings: &Settings| {
        let folder = Folder::new();
        let patch = SettingsPatch {
            network_preferences: Some(settings.network_preferences.clone()),
            ..Default::default()
        };
        folder.store().settings.save(patch).unwrap();
        folder.json(FILE)["networkPreferences"]["a"].clone()
    };
    for odd in odd_values() {
        for key in saved.as_object().unwrap().keys() {
            let mut damaged = saved.clone();
            damaged[key] = odd.clone();
            let mut found = loaded(&damaged);
            // Put the one field right, and the rest must be as saved.
            match key.as_str() {
                "welcomeDone" => found.welcome_done = true,
                "downloadSchedule" => found.download_schedule = schedule(),
                "themeSource" => found.theme = settings.theme,
                "look" => found.look = settings.look,
                "destinationDir" => found.destination_dir = settings.destination_dir.clone(),
                "defaultDestinationDir" => {
                    found.default_destination_dir = settings.default_destination_dir.clone();
                }
                "networkPreferences" => {
                    found.network_preferences = settings.network_preferences.clone();
                }
                "downloadsAtOnce" => found.downloads_at_once = settings.downloads_at_once,
                "speedLimit" => found.speed_limit = settings.speed_limit,
                "slowMode" => found.slow_mode = true,
                "slowModeSpeed" => found.slow_mode_speed = settings.slow_mode_speed,
                "speedUnit" => found.speed_unit = settings.speed_unit,
                "browserExtensionUsed" => found.browser_extension_used = true,
                "startFromBrowser" => found.start_from_browser = false,
                "settingsWereLost" => found.were_lost = true,
                other => panic!("{other} isn't tested"),
            }
            assert_eq!(found, settings, "{key} = {odd}");
        }
        let before = &saved["networkPreferences"]["a"];
        for key in before.as_object().unwrap().keys() {
            let mut damaged = saved.clone();
            damaged["networkPreferences"]["a"][key] = odd.clone();
            let mut after = written(&loaded(&damaged));
            after[key] = before[key].clone();
            assert_eq!(&after, before, "{key} = {odd}");
        }
    }
}

#[test]
fn values_out_of_range_are_dropped_or_brought_into_it() {
    let folder = Folder::new();
    let load = |value: Value| {
        folder.write(FILE, value.to_string());
        folder.store().settings.load().value
    };
    for (count, expected) in [
        (1, 1),
        (2, 2),
        (5, 5),
        (1000, 1000),
        (1001, 1000),
        (0, 2),
        (-3, 2),
    ] {
        let settings = load(json!({ "downloadsAtOnce": count }));
        assert_eq!(settings.downloads_at_once.get(), expected, "{count}");
    }
    assert_eq!(
        load(json!({ "downloadsAtOnce": 1e300 }))
            .downloads_at_once
            .get(),
        1000
    );
    for speed in [json!(0), json!(-1), json!(1u64 << 53), json!(2.5)] {
        let settings = load(json!({ "speedLimit": speed, "slowModeSpeed": speed }));
        assert_eq!(settings, Settings::default());
    }
    for path in ["Downloads", r"C:Downloads", r"\Downloads", ""] {
        let settings = load(json!({ "destinationDir": path }));
        assert_eq!(settings.destination_dir, None, "{path}");
    }
    let settings = load(json!({ "themeSource": "system", "v1ErrorReporting": false }));
    assert_eq!((settings.theme, settings.welcome_done), (None, true));

    let proxy = |value: Value| {
        let settings = load(json!({ "networkPreferences": { "a": { "proxy": value } } }));
        settings.network_preferences["a"].proxy.clone().unwrap()
    };
    let plain = ProxyConfig {
        enabled: false,
        kind: ProxyType::Http,
        host: "h".into(),
        port: 8080,
        username: None,
        password: SavedPassword::None,
    };
    for port in [
        json!(0),
        json!(65536),
        json!("80"),
        json!(80.5),
        json!(null),
    ] {
        let value = json!({
            "type": "ftp", "host": "\u{feff} h\u{a0}", "port": port, "username": "",
            "enabled": 1, "sealedPassword": "",
        });
        assert_eq!(proxy(value), plain, "{port}");
    }
}

#[test]
fn a_damaged_file_is_set_aside_and_never_stops_startup() {
    let mut torn = json!({ "slowMode": true }).to_string().into_bytes();
    torn.truncate(9);
    for (n, damaged) in [
        torn,
        b"not json {".to_vec(),
        Vec::new(),
        vec![0; 4096], // What a power cut can leave.
        vec![0xff, 0xfe, 0x7b],
        b"[1]".to_vec(),
        b"null".to_vec(),
        b"{\"speedLimit\": NaN}".to_vec(),
        "[".repeat(100_000).into_bytes(),
    ]
    .into_iter()
    .enumerate()
    {
        for load_first in [true, false] {
            let folder = Folder::new();
            folder.write(FILE, &damaged);
            // An earlier one stays.
            folder.write("app-settings.damaged-1.json", "older");
            let store = folder.store();
            if load_first {
                let loaded = store.settings.load();
                assert_eq!(loaded.value, Settings::default());
                let Some(Notice::SetAside { to, .. }) = &loaded.notice else {
                    panic!("{n}: {:?}", loaded.notice);
                };
                assert_eq!(*to, folder.at("app-settings.damaged-2.json"));
                assert!(store.settings.load().notice.is_none());
            }
            store.settings.save(folder_patch(r"D:\x")).unwrap();
            let files = folder.files();
            assert_eq!(files["app-settings.damaged-2.json"], damaged, "{n}");
            assert_eq!(files["app-settings.damaged-1.json"], b"older");
            assert_eq!(files.len(), 3);
        }
    }
}

#[test]
fn a_byte_order_mark_is_no_damage() {
    let folder = Folder::new();
    folder.write(FILE, "\u{feff}{\"slowMode\":true}");
    let loaded = folder.store().settings.load();
    assert!(loaded.value.slow_mode && loaded.notice.is_none());
}

#[test]
fn a_file_that_cannot_be_read_is_never_overwritten() {
    let folder = Folder::new();
    folder.write(FILE, "{\"slowMode\":true}");
    let store = folder.store();
    let lock = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(folder.at(FILE))
        .unwrap();
    let loaded = store.settings.load();
    assert!(matches!(loaded.notice, Some(Notice::Unreadable { .. })));
    assert_eq!(loaded.value, Settings::default());
    assert!(store.settings.save(folder_patch(r"D:\x")).is_err());
    drop(lock);
    assert_eq!(folder.text(FILE), "{\"slowMode\":true}");
    assert_eq!(folder.names(), [FILE]);
    // And the next save keeps what was there.
    assert!(
        store
            .settings
            .save(folder_patch(r"D:\x"))
            .unwrap()
            .slow_mode
    );
}

#[test]
fn a_settings_file_locked_briefly_by_another_program_is_still_saved() {
    let folder = Folder::new();
    folder.write(FILE, "{\"slowMode\":true}");
    let store = folder.store();
    // Readable, but not to be replaced.
    let lock = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(folder.at(FILE))
        .unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(120));
            drop(lock);
        });
        store.settings.save(folder_patch(r"D:\x")).unwrap();
    });
    let settings = folder.store().settings.load().value;
    assert!(settings.slow_mode && settings.default_destination_dir.is_some());
}

#[test]
fn quick_saves_at_once_do_not_drop_each_others_change() {
    let folder = Folder::new();
    let store = folder.store();
    std::thread::scope(|scope| {
        let settings = &store.settings;
        let patches: [SettingsPatch; 4] = [
            folder_patch(r"D:\x"),
            SettingsPatch {
                slow_mode: Some(true),
                ..Default::default()
            },
            SettingsPatch {
                theme: Some(Some(Theme::Dark)),
                ..Default::default()
            },
            SettingsPatch {
                welcome_done: Some(true),
                ..Default::default()
            },
        ];
        for patch in patches {
            scope.spawn(move || settings.save(patch).unwrap());
        }
    });
    let settings = folder.store().settings.load().value;
    assert!(settings.slow_mode && settings.welcome_done);
    assert!(settings.theme.is_some() && settings.default_destination_dir.is_some());
}

#[test]
fn a_folder_that_is_not_unicode_is_refused_and_changes_nothing() {
    use std::os::windows::ffi::OsStringExt;
    let folder = Folder::new();
    let store = folder.store();
    store.settings.save(folder_patch(r"D:\x")).unwrap();
    let before = folder.files();
    let name = std::ffi::OsString::from_wide(&[0x44, 0x3a, 0x5c, 0xd800]);
    let patch = SettingsPatch {
        destination_dir: Some(Some(name.into())),
        ..Default::default()
    };
    assert!(store.settings.save(patch).is_err());
    assert_eq!(folder.files(), before);
}

#[test]
fn what_a_crashed_save_left_is_cleared_at_the_next_start() {
    let folder = Folder::new();
    folder.write("app-settings.json.123.tmp", "{");
    folder.write("notes.tmp", "the user's");
    folder.write("app-settings.json.x.tmp", "not ours");
    folder.store();
    assert_eq!(folder.names(), ["app-settings.json.x.tmp", "notes.tmp"]);
}

#[test]
fn a_damaged_file_met_by_a_change_is_reported_by_the_next_load() {
    let folder = Folder::new();
    folder.write(FILE, "damaged");
    let store = folder.store();
    // What a launch does before it looks at the settings.
    store.settings.seal_clear_passwords().unwrap();
    assert_eq!(store.settings.carry_over_device_names(&[]).unwrap(), None);
    let notice = store.settings.load().notice;
    assert!(matches!(notice, Some(Notice::SetAside { .. })));
    assert_eq!(store.settings.load().notice, None);
    assert_eq!(folder.text("app-settings.damaged-1.json"), "damaged");
}
