//! The queue and the schedule (02, 4.4, 4.9, 7).

use multi_streams_types::engine::{Command, QueueStep};
use multi_streams_types::state::{DownloadSchedule, DownloadStatus};

use super::*;

fn place(state: &Snapshot, id: DownloadId) -> Option<i64> {
    match state.download(id)?.info.status {
        DownloadStatus::Queued { place, .. } => Some(place),
        _ => None,
    }
}

/// Those that wait, first one first.
fn line(app: &mut App) -> Vec<DownloadId> {
    app.catch_up();
    let state = app.state();
    let mut line: Vec<_> = state
        .downloads
        .iter()
        .filter_map(|d| Some((place(state, d.id())?, d.id())))
        .collect();
    line.sort_unstable();
    line.into_iter().map(|(_, id)| id).collect()
}

fn running(app: &mut App) -> Vec<DownloadId> {
    app.catch_up();
    let downloads = app.state().downloads.iter();
    let running = downloads.filter(|d| d.info.status == DownloadStatus::Downloading);
    running.map(Download::id).collect()
}

/// From one hour to another, every day, UTC.
pub fn schedule(from: u16, to: u16) -> SettingsPatch {
    SettingsPatch {
        download_schedule: Some(DownloadSchedule {
            enabled: true,
            start_minute: from * 60,
            end_minute: to * 60,
            ..DownloadSchedule::default()
        }),
        ..SettingsPatch::default()
    }
}

#[test]
fn only_so_many_run_at_once_and_the_rest_follow_in_order() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(0));
    let ids: Vec<_> = (0..5).map(|n| app.start(rig.request(n))).collect();
    assert_eq!(running(&mut app), ids[..2]);
    assert_eq!(line(&mut app), ids[2..]);

    // One that is paused makes room for the next.
    app.done(Command::Pause(ids[0]));
    app.until_status(ids[2], |s| *s == DownloadStatus::Downloading);
    assert_eq!(line(&mut app), ids[3..]);
    // Resuming with no room left goes to the front, before those that never ran.
    app.done(Command::Resume(ids[0]));
    app.until("its place", |s| place(s, ids[0]).is_some());
    assert_eq!(line(&mut app), [ids[0], ids[3], ids[4]]);
    // More at once, and they begin.
    app.at_once(4);
    app.until("four of them", |s| {
        let downloads = s.downloads.iter();
        downloads
            .filter(|d| d.info.status == DownloadStatus::Downloading)
            .count()
            == 4
    });
    assert_eq!(line(&mut app), [ids[4]]);
    // Fewer at once stops nobody.
    app.at_once(1);
    assert_eq!(running(&mut app).len(), 4);
    rig.http.hold(None);
    for id in ids {
        app.until_finished(id);
    }
}

#[test]
fn starting_one_next_and_moving_it_survive_a_restart() {
    let rig = Rig::new();
    let mut app = rig.start();
    app.set(SettingsPatch {
        downloads_at_once: Some(DownloadsAtOnce::MIN),
        // Closed at noon, so that a new launch puts them back in line.
        ..schedule(1, 2)
    });
    let ids: Vec<_> = (0..4).map(|n| app.start(rig.request(n))).collect();
    let [a, b, c, d] = ids[..] else { panic!() };
    app.done(Command::StartNext(c));
    assert_eq!(line(&mut app), [c, a, b, d]);
    let step = |app: &App, id, to| app.done(Command::MoveInQueue { id, to });
    step(&app, b, QueueStep::Earlier);
    assert_eq!(line(&mut app), [c, b, a, d]);
    step(&app, b, QueueStep::Later);
    step(&app, b, QueueStep::Later);
    assert_eq!(line(&mut app), [c, a, d, b]);
    // At an end it stays.
    step(&app, b, QueueStep::Later);
    step(&app, c, QueueStep::Earlier);
    assert_eq!(line(&mut app), [c, a, d, b]);
    app.quit();

    let mut app = rig.start();
    assert_eq!(line(&mut app), [c, a, d, b]);
    app.done(Command::Pause(a));
    // What doesn't wait has no place.
    app.done(Command::StartNext(a));
    app.done(Command::MoveInQueue {
        id: a,
        to: QueueStep::Earlier,
    });
    assert_eq!(line(&mut app), [c, d, b]);
    assert!(
        app.state()
            .downloads
            .iter()
            .all(|d| d.info.bytes_downloaded == 0)
    );
}

#[test]
fn the_schedule_stops_and_starts_them_by_itself() {
    let rig = Rig::new();
    let mut app = rig.start();
    app.set(schedule(11, 13));
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    assert!(app.download(id).info.scheduled);
    let user_paused = app.start(rig.request(2));
    app.done(Command::Pause(user_paused));

    rig.clock.set(NOON + 3_600_000 + 1000);
    app.until("the queue", |s| place(s, id).is_some());
    rig.http.hold(None);
    // Asked to start outside its hours, a new one waits as well.
    let late = app.start(rig.request(3));
    app.settle();
    assert_eq!(line(&mut app), [id, late]);
    assert_eq!(app.download(late).info.bytes_downloaded, 0);

    rig.clock.set(NOON + 23 * 3_600_000 + 1000);
    app.until_finished(id);
    app.until_finished(late);
    // The user's own pause is the user's.
    app.settle();
    let status = &app.download(user_paused).info.status;
    assert!(matches!(status, DownloadStatus::Paused { .. }));
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn a_schedule_switched_off_lets_those_that_wait_begin() {
    let rig = Rig::new();
    let mut app = rig.start();
    app.set(schedule(1, 2));
    let id = app.start(rig.request(1));
    assert_eq!(line(&mut app), [id]);
    app.set(SettingsPatch {
        download_schedule: Some(DownloadSchedule::default()),
        ..SettingsPatch::default()
    });
    let entry = app.until_finished(id);
    assert!(!entry.info.scheduled);
}

#[test]
fn quitting_puts_the_schedules_own_back_in_line_and_the_rest_come_back_paused() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    app.quit();
    let mut app = rig.start();
    app.settle();
    let download = app.download(id);
    assert!(matches!(
        download.info.status,
        DownloadStatus::Paused { .. }
    ));
    assert_eq!(done_blocks(download), 1);
    app.set(schedule(11, 13));
    app.done(Command::Resume(id));
    app.until_status(id, |s| *s == DownloadStatus::Downloading);
    app.quit();
    rig.http.hold(None);
    let mut app = rig.start();
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn of_two_that_race_for_one_place_one_runs() {
    let rig = Rig::new();
    let mut app = rig.start();
    app.at_once(1);
    rig.http.hold(Some(0));
    let both = [1, 2].map(|number| app.engine.start(rig.request(number), None));
    let both = both.map(|answer| app.wait(answer).unwrap());
    app.settle();
    assert_eq!(running(&mut app).len(), 1);
    assert_eq!(line(&mut app).len(), 1);
    rig.http.hold(None);
    for id in both {
        app.until_finished(id);
    }
}

#[test]
fn any_number_run_at_once_if_the_user_wants() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(0));
    let running = |app: &App| {
        let downloads = app.state().downloads.iter();
        let running = downloads.filter(|d| d.info.status == DownloadStatus::Downloading);
        running.count()
    };
    app.at_once(6);
    for number in 0..9 {
        app.start(rig.request(number));
    }
    app.until("six", |s| s.downloads.len() == 9);
    app.settle();
    assert_eq!(running(&app), 6);
    app.at_once(1000);
    app.settle();
    assert_eq!(running(&app), 9);
}

#[test]
fn a_download_that_waits_or_was_paused_waiting_holds_no_file() {
    use std::os::windows::fs::OpenOptionsExt;
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(0));
    app.at_once(1);
    app.start(rig.request(0));
    let id = app.start(rig.request(1));
    let until_free = || {
        let end = Instant::now() + PATIENCE;
        let mut alone = std::fs::OpenOptions::new();
        let alone = alone.read(true).share_mode(0);
        while let Err(error) = alone.open(rig.out().join("file-1.bin.multi")) {
            assert!(Instant::now() < end, "{error}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    app.settle();
    assert!(matches!(
        app.download(id).info.status,
        DownloadStatus::Queued { .. }
    ));
    until_free();
    app.done(Command::Pause(id));
    app.settle();
    until_free();
    // Into a queue that is full.
    app.done(Command::Resume(id));
    app.until_status(id, |s| matches!(s, DownloadStatus::Queued { .. }));
    app.settle();
    until_free();
}
