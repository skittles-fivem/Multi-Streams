//! A clock that was wrong for a while, and the time a download didn't run.

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use multi_streams_types::state::{DataLimitPeriod, FinishedDownload, NetworkPreference};
use multi_streams_types::transfer::HostAction;

use super::*;

const DAY: UnixMillis = 24 * 3_600_000;
const LIMIT: u64 = 1_000_000;

fn wrong_for_a_moment(days: i64, restarts: bool) {
    let rig = Rig::new();
    let mut app = rig.start();
    app.set(SettingsPatch {
        network_preferences: Some(BTreeMap::from([(
            "Wi-Fi".into(),
            NetworkPreference {
                data_limit: NonZeroU64::new(LIMIT),
                data_limit_period: DataLimitPeriod::Month,
                ..NetworkPreference::default()
            },
        )])),
        ..SettingsPatch::default()
    });
    let wifi = NetworkId::from("Wi-Fi");
    let limits = || rig.limits.lock().unwrap().clone().unwrap();
    limits().take(&wifi, LIMIT);
    app.until("the count", |s| s.usage.get(&wifi) == Some(&LIMIT));
    assert!(limits().limit_reached(&wifi));

    rig.clock.set(NOON + days * DAY);
    if restarts {
        app.quit();
        app = rig.start();
    }
    app.until("the other month", |s| !s.usage.contains_key(&wifi));
    assert!(!limits().limit_reached(&wifi));
    // Time to save it.
    app.settle();
    rig.clock.set(NOON + 60_000);
    if restarts {
        app.quit();
        app = rig.start();
    }
    app.until("the count again", |s| s.usage.get(&wifi) == Some(&LIMIT));
    // At a start the counts are shown before the limits are set, and only then anything goes on.
    app.settle();
    assert!(limits().limit_reached(&wifi));
    app.quit();
}

#[test]
fn a_clock_that_was_ahead_for_a_moment_grants_no_data_again() {
    wrong_for_a_moment(60, false);
    wrong_for_a_moment(60, true);
}

#[test]
fn a_clock_that_was_behind_for_a_moment_grants_no_data_again() {
    wrong_for_a_moment(-900, false);
    wrong_for_a_moment(-900, true);
}

#[test]
fn the_download_that_has_the_file_outlives_one_from_when_the_clock_was_ahead() {
    let rig = Rig::new();
    rig.clock.set(NOON + DAY);
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let old = app.start(rig.request(1));
    app.until_blocks(old, 1);
    app.quit();
    fs::remove_file(rig.out().join("file-1.bin.multi")).unwrap();

    rig.clock.set(NOON);
    let mut app = rig.start();
    assert!(matches!(
        app.download(old).info.status,
        DownloadStatus::Failed { .. }
    ));
    rig.http.hold(Some(2));
    let new = app.start(rig.request(1));
    app.until_blocks(new, 2);
    app.quit();

    let mut app = rig.start();
    assert_eq!(done_blocks(app.download(new)), 2);
    assert!(app.state().download(old).is_none());
    rig.http.hold(None);
    app.done(Command::Resume(new));
    app.until_finished(new);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

fn running_time(finished: &FinishedDownload) -> i64 {
    let DownloadStatus::Completed { at } = finished.info.status else {
        panic!("{:?}", finished.info.status);
    };
    at - finished.info.started_at - finished.info.total_paused_ms as i64
}

/// Fails after two blocks, and goes on the day after.
fn a_day_later(meanwhile: impl FnOnce(&Rig, App) -> App) {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(2));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 2);
    rig.http.fail_next(HostAction::FailDownload {
        error: Error::other("fire"),
        discard: false,
    });
    app.until_status(id, |s| matches!(s, DownloadStatus::Failed { .. }));
    app.settle();
    let mut app = meanwhile(&rig, app);
    rig.http.hold(None);
    app.done(Command::Resume(id));
    let took = running_time(&app.until_finished(id));
    assert!((0..60_000).contains(&took), "{took} ms");
}

#[test]
fn the_time_a_download_had_failed_is_no_time_spent_downloading() {
    a_day_later(|rig, app| {
        rig.clock.set(NOON + DAY);
        app
    });
}

#[test]
fn nor_is_it_after_restarts_that_save_it_again() {
    a_day_later(|rig, app| {
        rig.clock.set(NOON + DAY / 2);
        app.quit();
        let mut app = rig.start();
        app.settle();
        rig.clock.set(NOON + DAY);
        app.settle();
        app
    });
}

#[test]
fn nor_is_the_pause_before_a_resume_that_failed() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(2));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 2);
    app.done(Command::Pause(id));
    app.until_paused(id);
    app.settle();
    rig.clock.set(NOON + DAY);
    let partial = rig.out().join("file-1.bin.multi");
    let away = rig.out().join("away");
    fs::rename(&partial, &away).unwrap();
    app.done(Command::Resume(id));
    app.until_status(id, |s| matches!(s, DownloadStatus::Failed { .. }));
    fs::rename(&away, &partial).unwrap();
    rig.http.hold(None);
    app.done(Command::Resume(id));
    let took = running_time(&app.until_finished(id));
    assert!((0..60_000).contains(&took), "{took} ms");
}
