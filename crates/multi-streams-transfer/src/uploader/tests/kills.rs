//! Multi Streams is killed before and after each thing it does: every word to the server, every piece sent,
//! and each save. What it knows then is what is on the disk, and nothing else.

use super::*;

/// Every `step`th of the places to be killed at, from `first`.
fn kill_everywhere(make: impl Fn() -> Rig, check: impl Fn(&Rig, i64), first: i64, every: i64) {
    let mut at = first;
    loop {
        let mut rig = make();
        rig.tricks.fuse.store(at, Ordering::SeqCst);
        let end = rig.go();
        if end == End::AllEnded {
            // It was over before that.
            assert!(at > 20, "{at}");
            check(&rig, at);
            return;
        }
        assert_eq!(end, End::Killed, "{at}");
        rig.restart();
        let mut end = rig.go();
        // Seen through is only what was read back: a file that lost its end after its last look.
        while end == End::Asked(QuestionKind::DamagedLater) {
            rig.answer(Answer::GoOn);
            end = rig.go();
        }
        assert_eq!(end, End::AllEnded, "{at}");
        check(&rig, at);
        at += every;
    }
}

fn plain() -> Rig {
    Rig::single(random(150_000, 20))
}

/// With a break in it, so that all there is to going on is under way too.
fn broken_once() -> Rig {
    let mut rig = plain();
    rig.details().check_whole = true;
    rig.server.fault(Fault::BreaksAfter {
        bytes: 100_000,
        unnoticed: true,
    });
    rig
}

fn folder() -> Rig {
    let files = ["a", "sub/b", "sub/c", "d"];
    let rig = Rig::folder(files.map(|file| (file, random(30_000, 21))).into());
    rig.server.put(&path("/data/game/a"), "an old one");
    let mut rig = rig;
    rig.details().if_exists = IfExists::Replace;
    rig.save_now();
    rig
}

/// The old connection of the killed one cuts the file when it is found out, which is in the middle
/// of what the next one sends. Or never.
fn check_single(rig: &Rig, at: i64) {
    rig.check_whole("/data/a.pkg");
    let calls = rig.server.take_calls();
    let creates = calls.iter().filter(|call| call.starts_with("create"));
    assert_eq!(creates.count(), 1, "{at}: {calls:?}");
    let names = calls.iter().filter(|call| call.starts_with("rename"));
    assert_eq!(names.count(), 1, "{at}: {calls:?}");
    assert_eq!(rig.download.info.bytes_downloaded, 150_000);
    // None that was cut off is left without a word about it.
    if rig.tricks.was_cut_off.load(Ordering::SeqCst) {
        assert!(rig.result().old_writer, "{at}");
    }
}

#[test]
fn killed_at_every_step() {
    kill_everywhere(plain, check_single, 0, 1);
}

#[test]
fn killed_at_every_step_with_the_old_connection_cutting_it_later() {
    let make = || {
        let rig = plain();
        rig.tricks.cuts_later.store(true, Ordering::SeqCst);
        rig
    };
    kill_everywhere(make, check_single, 0, 1);
}

#[test]
fn killed_at_every_step_of_going_on_even() {
    kill_everywhere(broken_once, check_single, 0, 2);
}

#[test]
fn killed_at_every_step_of_going_on_odd() {
    kill_everywhere(broken_once, check_single, 1, 2);
}

fn check_folder(rig: &Rig, at: i64) {
    for file in ["a", "sub/b", "sub/c", "d"] {
        let there = rig.server.file(&path(&format!("/data/game/{file}")));
        assert!(there == Some(random(30_000, 21)), "{at}: {file}");
    }
    // Nothing beside them but the other’s file: no copies under other names.
    assert_eq!(
        rig.server.files().len(),
        5,
        "{at}: {:?}",
        rig.server.files()
    );
    rig.check_untouched();
    let done = |file: &PlannedFile| matches!(file.state, FileState::Done { .. });
    assert!(rig.plan.files.iter().all(done), "{at}");
}

#[test]
fn a_folder_killed_at_every_step() {
    kill_everywhere(folder, check_folder, 0, 1);
}

/// Its folder isn't there yet, and what it made of it itself is nothing to ask about.
#[test]
fn a_new_folder_killed_at_every_step_is_known_as_its_own() {
    let make = || {
        let files = ["a", "sub/b", "sub/c", "d"];
        let mut rig = Rig::folder(files.map(|file| (file, random(30_000, 21))).into());
        assert_eq!(rig.details().if_exists, IfExists::Ask);
        rig.save_now();
        rig
    };
    kill_everywhere(make, check_folder, 0, 1);
}

/// How long the next run takes after a kill between the first mark's save and the making of the
/// file on the server.
fn begins_after_a_mark_alone(software: ServerSoftware) -> Duration {
    for at in 0..20 {
        let mut rig = Rig::single(random(20_000, 22));
        rig.server.is_software(software.clone());
        rig.timings.missing = [1_000, 1, 1].map(Duration::from_millis);
        rig.restart();
        rig.tricks.fuse.store(at, Ordering::SeqCst);
        assert_eq!(rig.go(), End::Killed);
        rig.restart();
        if rig.file().sent_mark == 0 {
            continue;
        }
        assert!(!rig.server.has(&rig.partial()));
        let began = Instant::now();
        assert_eq!(rig.go(), End::AllEnded);
        rig.check_whole("/data/a.pkg");
        return began.elapsed();
    }
    panic!("no mark was ever saved")
}

#[test]
fn a_file_that_was_never_made_is_not_waited_for_where_none_is_ever_hidden() {
    let quick = begins_after_a_mark_alone(ServerSoftware::Ftpsrv);
    assert!(quick < Duration::from_secs(1), "{quick:?}");
    let careful = begins_after_a_mark_alone(ServerSoftware::Unknown);
    assert!(careful >= Duration::from_secs(1), "{careful:?}");
}
