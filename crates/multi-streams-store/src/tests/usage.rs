use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;

use multi_streams_types::data_limits::{data_period_key, next_data_reset};
use multi_streams_types::state::DataLimitPeriod::{self, Day, Month, Week};
use serde_json::{Value, json};

use super::{Folder, net, odd_values};
use crate::{Notice, Usage};

const FILE: &str = "network-usage.json";
const PERIODS: [DataLimitPeriod; 3] = [Day, Week, Month];
/// A Sunday at noon, UTC.
const NOW: i64 = 1_798_372_800_000;

fn utc(_: i64) -> i32 {
    0
}

fn key(period: DataLimitPeriod) -> String {
    data_period_key(period, NOW, &utc)
}

fn used(usage: &Usage, network: &str) -> [u64; 3] {
    PERIODS.map(|period| usage.used(&net(network), period))
}

fn load(folder: &Folder, now: i64) -> Usage {
    folder.store().usage.load(now, &utc).value
}

fn saved(day: u64, week: u64, month: u64) -> Value {
    json!({ "version": 2, "periods": {
        "day": { "key": key(Day), "bytes": { "a": day } },
        "week": { "key": key(Week), "bytes": { "a": week } },
        "month": { "key": key(Month), "bytes": { "a": month } },
    } })
}

// --- e2e/limits.spec.ts ---

#[test]
fn usage_survives_period_switches_and_restart_and_expired_calendar_periods_reset() {
    let folder = Folder::new();
    folder.write(FILE, saved(1024, 2048, 3072).to_string());
    let mut usage = load(&folder, NOW);
    assert_eq!(used(&usage, "a"), [1024, 2048, 3072]);
    assert!(!usage.roll(NOW, &utc));
    folder.store().usage.save(&mut usage).unwrap();
    assert_eq!(folder.json(FILE), saved(1024, 2048, 3072));

    // The next day is a Monday, in the same month.
    let tomorrow = next_data_reset(Day, NOW, &utc);
    assert_eq!(used(&load(&folder, tomorrow), "a"), [0, 0, 3072]);
    assert!(usage.roll(tomorrow, &utc));
    assert_eq!(used(&usage, "a"), [0, 0, 3072]);
    let future = next_data_reset(Month, NOW, &utc) + 8 * 86_400_000;
    assert_eq!(used(&load(&folder, future), "a"), [0, 0, 0]);
}

#[test]
fn existing_monthly_usage_remains_available_after_migration() {
    let folder = Folder::new();
    let old = json!({ "month": key(Month), "bytes": { "a": 12345 } });
    folder.write(FILE, old.to_string());
    assert_eq!(used(&load(&folder, NOW), "a"), [0, 0, 12345]);
}

#[test]
fn resetting_usage_preserves_other_periods_and_networks_and_survives_restart() {
    for (at, period) in PERIODS.into_iter().enumerate() {
        let folder = Folder::new();
        let store = folder.store();
        let mut usage = Usage::new(NOW, &utc);
        usage.add(&net("a"), 700);
        usage.add(&net("b"), 40);
        store.usage.reset(&mut usage, &net("a"), period).unwrap();
        let mut expected = [700; 3];
        expected[at] = 0;
        assert_eq!(used(&usage, "a"), expected);
        assert_eq!(used(&usage, "b"), [40; 3]);
        assert_eq!(load(&folder, NOW), usage);
        assert_eq!(usage.networks().count(), 2);
    }
}

// --- new ---

#[test]
fn a_reset_that_cannot_be_saved_is_undone() {
    let folder = Folder::new();
    let store = folder.store();
    let mut usage = Usage::new(NOW, &utc);
    usage.add(&net("a"), 700);
    // Nothing can replace a folder.
    std::fs::create_dir(folder.at(FILE)).unwrap();
    assert!(store.usage.reset(&mut usage, &net("a"), Month).is_err());
    assert_eq!(used(&usage, "a"), [700; 3]);
}

#[test]
fn counts_that_could_not_be_read_at_first_are_added_to_not_lost() {
    for reset in [false, true] {
        let folder = Folder::new();
        folder.write(FILE, saved(1, 2, 3).to_string());
        let store = folder.store();
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(folder.at(FILE))
            .unwrap();
        let loaded = store.usage.load(NOW, &utc);
        assert!(matches!(loaded.notice, Some(Notice::Unreadable { .. })));
        let mut usage = loaded.value;
        usage.add(&net("a"), 10);
        assert!(store.usage.save(&mut usage).is_err());
        drop(lock);
        let expected = if reset {
            store.usage.reset(&mut usage, &net("a"), Week).unwrap();
            [11, 0, 13]
        } else {
            store.usage.save(&mut usage).unwrap();
            [11, 12, 13]
        };
        assert_eq!(used(&usage, "a"), expected);
        // Once.
        store.usage.save(&mut usage).unwrap();
        assert_eq!(used(&load(&folder, NOW), "a"), expected);
    }
}

#[test]
fn only_whole_numbers_of_the_current_periods_are_taken() {
    let folder = Folder::new();
    for bad in odd_values() {
        let mut file = saved(1, 2, 3);
        file["periods"]["day"]["bytes"]["b"] = bad.clone();
        file["periods"]["week"]["key"] = bad.clone();
        file["periods"]["month"]["bytes"] = bad.clone();
        folder.write(FILE, file.to_string());
        let usage = load(&folder, NOW);
        assert_eq!(used(&usage, "a"), [1, 0, 0], "{bad}");
        assert_eq!(used(&usage, "b"), [0; 3], "{bad}");

        let mut file = saved(1, 2, 3);
        file["periods"] = bad.clone();
        folder.write(FILE, file.to_string());
        assert_eq!(load(&folder, NOW), Usage::new(NOW, &utc));
    }
}

#[test]
fn a_count_never_passes_what_can_be_read_back() {
    let folder = Folder::new();
    let mut usage = Usage::new(NOW, &utc);
    usage.add(&net("a"), u64::MAX);
    usage.add(&net("a"), u64::MAX);
    folder.store().usage.save(&mut usage).unwrap();
    assert_eq!(used(&load(&folder, NOW), "a"), [(1 << 53) - 1; 3]);
}

#[test]
fn a_count_comes_back_with_its_period() {
    const DAY: i64 = 86_400_000;
    for days in [60, -900] {
        let folder = Folder::new();
        let wrong = NOW + days * DAY;
        let mut usage = Usage::new(NOW, &utc);
        usage.add(&net("a"), 700);
        assert!(usage.roll(wrong, &utc));
        assert_eq!(used(&usage, "a"), [0; 3]);
        assert_eq!(usage.networks().count(), 0);
        usage.add(&net("a"), 5);
        folder.store().usage.save(&mut usage).unwrap();
        // Whether it is set right while the app runs, or before the next launch.
        assert_eq!(used(&load(&folder, NOW), "a"), [700; 3]);
        assert_eq!(used(&load(&folder, wrong), "a"), [5; 3]);
        assert!(usage.roll(NOW, &utc));
        assert_eq!(used(&usage, "a"), [700; 3]);
        folder.store().usage.save(&mut usage).unwrap();
        assert_eq!(load(&folder, NOW), usage);
    }
}

#[test]
fn a_launch_with_a_wrong_clock_forgets_no_count() {
    let folder = Folder::new();
    folder.write(FILE, saved(1, 2, 3).to_string());
    let mut usage = load(&folder, NOW + 60 * 86_400_000);
    assert_eq!(used(&usage, "a"), [0; 3]);
    folder.store().usage.save(&mut usage).unwrap();
    assert_eq!(used(&load(&folder, NOW), "a"), [1, 2, 3]);
}

#[test]
fn only_a_few_past_periods_are_kept() {
    let folder = Folder::new();
    let mut usage = Usage::new(NOW, &utc);
    for day in 0..400 {
        usage.roll(NOW + day * 86_400_000, &utc);
        usage.add(&net("a"), 1);
    }
    folder.store().usage.save(&mut usage).unwrap();
    let file = folder.json(FILE);
    for period in ["day", "week", "month"] {
        let past = file["periods"][period]["past"].as_array().unwrap();
        assert_eq!(past.len(), 4, "{period}");
    }
    assert_eq!(load(&folder, NOW + 399 * 86_400_000), usage);
}
