//! The app is killed at every step of saving and publishing, and at any other moment. Another copy
//! of this test program plays it.

use std::collections::BTreeMap;
use std::process::{Command as Program, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, process, thread};

use multi_streams_testkit::Random;
use multi_streams_types::engine::Command;
use multi_streams_types::state::DownloadStatus;

use super::*;
use crate::step::testing::on_step;

const FOLDER: &str = "MULTI_STREAMS_ENGINE_CRASH_FOLDER";
/// At which step to die: its name, and at which time it comes, counted from 1.
const AT: &str = "MULTI_STREAMS_ENGINE_CRASH_AT";
const TIME: &str = "MULTI_STREAMS_ENGINE_CRASH_TIME";
const DIED: i32 = 77;

/// One whole life: a download is paused, resumed and finished, one is cancelled, one stays half
/// done.
fn live(rig: &Rig) {
    let mut app = rig.start();
    rig.http.hold(Some(2));
    let first = app.start(rig.request(1));
    app.until_blocks(first, 2);
    app.done(Command::Pause(first));
    app.until_paused(first);
    app.done(Command::Resume(first));
    rig.http.hold(None);
    app.until_finished(first);
    rig.http.hold(Some(1));
    let second = app.start(rig.request(2));
    app.until_blocks(second, 1);
    app.done(Command::Cancel(second));
    rig.http.hold(Some(1));
    let third = app.start(rig.request(3));
    app.until_blocks(third, 1);
    app.quit();
}

impl Rig {
    /// Over a folder that another process looks after.
    pub fn over(folder: PathBuf) -> Self {
        let mut rig = Self::new();
        fs::create_dir_all(folder.join("out")).unwrap();
        rig.elsewhere = Some(folder);
        rig
    }
}

#[test]
#[ignore = "it is started by the other tests, to be killed"]
fn the_one_that_dies() {
    let Some(folder) = env::var_os(FOLDER) else {
        return;
    };
    play(Path::new(&folder), live, |_| {});
}

/// Lives until the step that was asked for, and dies there, after `last`.
pub fn play(folder: &Path, live: impl FnOnce(&Rig), last: impl Fn(&Rig) + Send + Sync + 'static) {
    let at = env::var(AT).unwrap();
    let time: u32 = env::var(TIME).unwrap().parse().unwrap();
    // How often each came.
    static STEPS: Mutex<BTreeMap<&str, u32>> = Mutex::new(BTreeMap::new());
    let rig = Arc::new(Rig::over(folder.to_owned()));
    let dying = rig.clone();
    on_step(move |name| {
        let mut steps = STEPS.lock().unwrap();
        let count = steps.entry(name).or_default();
        *count += 1;
        if name == at && *count == time {
            last(&dying);
            process::exit(DIED);
        }
    });
    live(&rig);
    let steps = STEPS.lock().unwrap();
    let lines: Vec<_> = steps.iter().map(|(n, c)| format!("{n}={c}")).collect();
    fs::write(folder.join("steps"), lines.join("\n")).unwrap();
}

fn child(folder: &Path, at: &str, time: u32) -> Program {
    child_of("tests::crash::the_one_that_dies", folder, at, time)
}

/// This program again, for only that test.
fn child_of(test: &str, folder: &Path, at: &str, time: u32) -> Program {
    let mut program = Program::new(env::current_exe().unwrap());
    program
        .args(["--exact", test, "--ignored"])
        .env(FOLDER, folder)
        // What it makes for itself goes with the rest, as it can't clean up.
        .env("TMP", folder)
        .env("TEMP", folder)
        .env(AT, at)
        .env(TIME, time.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    program
}

/// Launches over what is left, and goes on to the end.
fn recover(folder: &Path, when: &str) {
    let rig = Rig::over(folder.to_owned());
    let mut app = rig.start();
    // Whether by a notice or in the log: nothing was damaged.
    assert!(
        app.state().notices.is_empty(),
        "{when}: {:?}",
        app.state().notices
    );
    let left: Vec<_> = app.state().downloads.iter().map(Download::id).collect();
    for id in left {
        app.catch_up();
        let Some(download) = app.state().download(id) else {
            continue;
        };
        match &download.info.status {
            DownloadStatus::Failed {
                resumable: false, ..
            } => {
                // The cancelled one, stopped between its file and its record.
                assert_eq!(download.info.file_name, "file-2.bin", "{when}");
                app.done(Command::Cancel(id));
            }
            _ => {
                app.done(Command::Resume(id));
                app.until_finished(id);
            }
        }
    }
    app.settle();
    assert!(app.state().downloads.is_empty(), "{when}");
    let mut known: Vec<_> = (app.state().history.iter())
        .map(|entry| entry.info.destination_path.clone().unwrap())
        .collect();
    known.sort();
    for path in &known {
        assert_whole(path, SIZE);
    }
    app.quit();
    // Every finished file is known: none is there without an entry, or twice.
    let files = names_in(&rig.out())
        .into_iter()
        .map(|name| rig.out().join(name));
    let (partial, whole): (Vec<_>, Vec<_>) =
        files.partition(|path| path.extension().is_some_and(|e| e == "multi"));
    assert_eq!(whole, known, "{when}");
    // One that was only just reserved isn't saved yet, and stays behind empty.
    for path in partial {
        assert_eq!(fs::metadata(&path).unwrap().len(), 0, "{when}");
    }
    assert_eq!(rig.manifests(), [""; 0], "{when}");
}

#[test]
fn killed_at_every_step_it_always_recovers() {
    let expected = [
        "cancel: discarded",
        "cancel: idle",
        "cancel: record removed",
        "history: added",
        "history: before",
        "history: record removed",
        "publish: after the rename",
        "publish: before the name is saved",
        "publish: before the rename",
        "publish: completed saved",
        "run: over",
        "save: flushed",
        "save: state taken",
        "save: written",
        "start: reserved",
    ];
    kill_at_every_step("tests::crash::the_one_that_dies", &expected, recover);
}

pub fn kill_at_every_step(
    test: &'static str,
    expected: &[&str],
    recover: impl Fn(&Path, &str) + Send + Sync,
) {
    let recover = &recover;
    let whole = TestFolder::new();
    let status = child_of(test, whole.path(), "", 0).status();
    assert!(status.unwrap().success());
    recover(whole.path(), "not killed");
    let steps = fs::read_to_string(whole.join("steps")).unwrap();
    let steps: BTreeMap<&str, u32> = (steps.lines())
        .filter_map(|line| line.split_once('='))
        .map(|(name, count)| (name, count.parse().unwrap()))
        .collect();
    // A step that no longer comes would be one that is no longer tested.
    let names: Vec<_> = steps.keys().copied().collect();
    assert_eq!(names, expected);
    let all: Vec<_> = (steps.iter())
        .flat_map(|(name, count)| (1..=*count).map(move |time| (*name, time)))
        .collect();
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..12 {
            scope.spawn(|| {
                while let Some((name, time)) = all.get(next.fetch_add(1, Ordering::SeqCst)) {
                    let folder = TestFolder::new();
                    let status = child_of(test, folder.path(), name, *time).status();
                    let status = status.unwrap();
                    // How many checkpoints there are differs from one run to the next, so a late one
                    // may not come. The first always does.
                    let lived = status.success() && *time > 1;
                    assert!(
                        lived || status.code() == Some(DIED),
                        "{name} {time}: {status}"
                    );
                    recover(folder.path(), &format!("killed at {name}, time {time}"));
                }
            });
        }
    });
}

#[test]
fn killed_at_any_moment_it_always_recovers() {
    thread::scope(|scope| {
        for seed in 0..24_u64 {
            scope.spawn(move || {
                let folder = TestFolder::new();
                let mut child = child(folder.path(), "", 0).spawn().unwrap();
                let wait = Random(seed).within(20, 900);
                thread::sleep(Duration::from_millis(wait));
                // It may have come to its end before.
                let _ = child.kill();
                child.wait().unwrap();
                recover(folder.path(), &format!("seed {seed}, after {wait} ms"));
            });
        }
    });
}
