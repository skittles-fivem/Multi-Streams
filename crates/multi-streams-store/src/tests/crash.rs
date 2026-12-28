//! Stops every save at each of its steps, as a crash or a power cut would, and looks at what the
//! next launch finds.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use multi_streams_types::state::{
    DataLimitPeriod, DownloadStatus, FinishedDownload, NetworkPreference, Secret,
};

use super::{Folder, http_manifest, id, info, net, torrent_manifest};
use crate::disk::{Disk, Entry, SystemDisk};
use crate::secret::tests::FakeSecrets;
use crate::{Dpapi, PasswordChange, Saved, SettingsPatch, SourceFile, Store, Usage};

/// How it ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum End {
    /// The step doesn't happen.
    Before,
    /// Half of what the step writes is written. The other steps are all or nothing.
    Halfway,
    /// It happens, and the power goes: what wasn't flushed is lost from files, wherever they were
    /// renamed to.
    PowerCut,
}

/// The real disk, up to a step.
pub(super) struct Failing {
    pub steps_left: AtomicU32,
    end: End,
    unflushed: Mutex<BTreeSet<PathBuf>>,
}

impl Failing {
    pub fn new(steps: u32, end: End) -> Arc<Self> {
        Arc::new(Self {
            steps_left: AtomicU32::new(steps),
            end,
            unflushed: Mutex::default(),
        })
    }

    fn step(&self, act: impl Fn(bool) -> io::Result<()>) -> io::Result<()> {
        let gone = || Err(io::Error::other("the process is gone"));
        let left = self.steps_left.load(Ordering::Relaxed);
        if left == 0 {
            return gone();
        }
        self.steps_left.store(left - 1, Ordering::Relaxed);
        if left > 1 {
            return act(true);
        }
        match self.end {
            End::Before => {}
            End::Halfway => act(false)?,
            End::PowerCut => {
                act(true)?;
                for path in self.unflushed.lock().unwrap().iter() {
                    // Its size may be there without its contents.
                    if let Ok(metadata) = path.metadata() {
                        std::fs::write(path, vec![0; metadata.len() as usize]).unwrap();
                    }
                }
            }
        }
        gone()
    }
}

type Rename = fn(&Path, &Path) -> io::Result<()>;

impl Failing {
    fn renamed(&self, from: &Path, to: &Path, rename: Rename) -> io::Result<()> {
        self.step(|all| {
            if all {
                rename(from, to)?;
                let mut unflushed = self.unflushed.lock().unwrap();
                unflushed.remove(to);
                if unflushed.remove(from) {
                    unflushed.insert(to.to_owned());
                }
            }
            Ok(())
        })
    }
}

impl Disk for Failing {
    fn read(&self, path: &Path, most: u64) -> io::Result<Vec<u8>> {
        SystemDisk.read(path, most)
    }

    fn list(&self, folder: &Path) -> io::Result<Vec<Entry>> {
        SystemDisk.list(folder)
    }

    fn make_folder(&self, path: &Path) -> io::Result<()> {
        self.step(|all| {
            if all {
                SystemDisk.make_folder(path)
            } else {
                Ok(())
            }
        })
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.step(|all| {
            let bytes = if all {
                bytes
            } else {
                &bytes[..bytes.len() / 2]
            };
            SystemDisk.write(path, bytes)?;
            self.unflushed.lock().unwrap().insert(path.to_owned());
            Ok(())
        })
    }

    fn append(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.step(|all| {
            let bytes = if all {
                bytes
            } else {
                &bytes[..bytes.len() / 2]
            };
            SystemDisk.append(path, bytes)?;
            self.unflushed.lock().unwrap().insert(path.to_owned());
            Ok(())
        })
    }

    fn flush(&self, path: &Path) -> io::Result<()> {
        self.step(|all| {
            if all {
                SystemDisk.flush(path)?;
                self.unflushed.lock().unwrap().remove(path);
            }
            Ok(())
        })
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.renamed(from, to, |from, to| SystemDisk.rename(from, to))
    }

    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.renamed(from, to, |from, to| SystemDisk.rename_new(from, to))
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.step(|all| {
            if all {
                SystemDisk.remove_file(path)
            } else {
                Ok(())
            }
        })
    }

    fn remove_folder(&self, path: &Path) -> io::Result<()> {
        self.step(|all| {
            if all {
                return SystemDisk.remove_folder(path);
            }
            // The first half of its files, in the order deleting takes them.
            let entries = SystemDisk.list(path)?;
            for entry in &entries[..entries.len().div_ceil(2)] {
                SystemDisk.remove_file(&path.join(&entry.name))?;
            }
            Ok(())
        })
    }

    fn wait(&self, _: Duration) {}
}

/// Runs `save` on what `prepare` made, stopping at each step in turn in each way, until it gets
/// through. After each, `check` is given the folder and whether the save said it was done.
pub(super) fn stop_everywhere(
    prepare: impl Fn(&Folder),
    save: impl Fn(&Store) -> bool,
    check: impl Fn(&Folder, bool),
) {
    for end in [End::Before, End::Halfway, End::PowerCut] {
        let mut stops = 0;
        loop {
            let folder = Folder::new();
            prepare(&folder);
            let disk = Failing::new(stops + 1, end);
            let secrets = Arc::new(FakeSecrets::default());
            let store = Store::on_disk(folder.path(), secrets, disk.clone()).unwrap();
            let done = save(&store);
            check(&folder, done);
            // Nothing in the data folder stops the next launch, or is left lying around.
            let store = folder.store();
            assert!(store.settings.load().notice.is_none());
            assert!(store.history.list().notice.is_none());
            assert!(store.downloads.load().unwrap().problems.is_empty());
            let names = folder.names();
            assert!(
                !names.iter().any(|name| name.ends_with(".tmp")),
                "{names:?}"
            );
            if disk.steps_left.load(Ordering::Relaxed) > 0 {
                assert!(done);
                break;
            }
            stops += 1;
        }
        // A folder, a write, a flush and a rename at the least.
        assert!(stops >= 4, "{end:?} stopped only {stops} times");
    }
}

/// Whether something is the new state, which it must be once the save said so.
pub(super) fn old_or_new<T: PartialEq + std::fmt::Debug>(found: &T, old: &T, new: &T, done: bool) {
    assert!(found == new || (!done && found == old), "{done}: {found:?}");
}

#[test]
fn settings_stopped_at_any_step_are_the_old_or_the_new() {
    let patch = |speed: u64, password: &str| SettingsPatch {
        speed_limit: Some(std::num::NonZeroU64::new(speed)),
        network_preferences: Some(
            [(
                net("a"),
                NetworkPreference {
                    custom_name: Some(speed.to_string()),
                    ..Default::default()
                },
            )]
            .into(),
        ),
        proxy_passwords: [(net("a"), PasswordChange::Set(Secret::new(password)))].into(),
        ..Default::default()
    };
    for existing in [false, true] {
        let prepare = |folder: &Folder| {
            if existing {
                folder.store().settings.save(patch(1, "one")).unwrap();
            }
        };
        let old = Folder::new();
        prepare(&old);
        let old = old.store().settings.load().value;
        let new = Folder::new();
        let new = new.store().settings.save(patch(2, "two")).unwrap();
        stop_everywhere(
            prepare,
            |store| store.settings.save(patch(2, "two")).is_ok(),
            |folder, done| {
                old_or_new(&folder.store().settings.load().value, &old, &new, done);
            },
        );
    }
}

#[test]
fn a_damaged_file_survives_a_crash_while_it_is_replaced() {
    let slow = || SettingsPatch {
        slow_mode: Some(true),
        ..Default::default()
    };
    stop_everywhere(
        |folder| folder.write("app-settings.json", "damaged"),
        |store| store.settings.save(slow()).is_ok(),
        |folder, done| {
            let files = folder.files();
            let kept = files.iter().filter(|(_, bytes)| *bytes == b"damaged");
            assert_eq!(kept.count(), 1, "{:?}", folder.names());
            assert!(!done || folder.store().settings.load().value.slow_mode);
            // The launch sets it aside if that was still to do.
            let _ = folder.store().settings.load();
        },
    );
}

fn finished(n: u8) -> FinishedDownload {
    FinishedDownload {
        info: info(id(n), DownloadStatus::Completed { at: 9 }),
        details: http_manifest(id(n)).details,
        units_written: 3,
        file_missing: true,
        downloaded_files: Vec::new(),
        file: Some(multi_streams_types::identity::FileIdentity::new(
            5,
            u128::MAX - 3,
        )),
    }
}

#[test]
fn history_stopped_at_any_step_is_the_old_or_the_new() {
    let first = finished(1);
    let second = finished(2);
    stop_everywhere(
        |folder| folder.store().history.add(&first).unwrap(),
        |store| store.history.add(&second).is_ok(),
        |folder, done| {
            let found = folder.store().history.list().value;
            let new = vec![second.clone(), first.clone()];
            old_or_new(&found, &vec![first.clone()], &new, done);
        },
    );
    stop_everywhere(
        |folder| folder.store().history.add(&first).unwrap(),
        |store| store.history.clear().is_ok(),
        |folder, done| {
            let found = folder.store().history.list().value;
            old_or_new(&found, &vec![first.clone()], &Vec::new(), done);
        },
    );
}

#[test]
fn usage_stopped_at_any_step_is_the_old_or_the_new() {
    let utc = |_: i64| 0;
    let used = |bytes| {
        let mut usage = Usage::new(0, &utc);
        usage.add(&net("a"), bytes);
        usage
    };
    stop_everywhere(
        |folder| folder.store().usage.save(&mut used(5)).unwrap(),
        |store| store.usage.save(&mut used(7)).is_ok(),
        |folder, done| {
            let found = folder.store().usage.load(0, &utc).value;
            old_or_new(&found, &used(5), &used(7), done);
        },
    );
    stop_everywhere(
        |folder| folder.store().usage.save(&mut used(5)).unwrap(),
        |store| {
            let mut usage = used(5);
            let network = net("a");
            let day = DataLimitPeriod::Day;
            let done = store.usage.reset(&mut usage, &network, day).is_ok();
            assert_eq!(usage.used(&network, day), if done { 0 } else { 5 });
            done
        },
        |_, _| {},
    );
}

#[test]
fn a_manifest_stopped_at_any_step_is_the_old_or_the_new() {
    let old = torrent_manifest(id(1));
    let mut new = old.clone();
    new.saved_at += 1;
    new.progress.columns[0].bytes = Some(vec![3, 4, 5]);
    for existing in [false, true] {
        stop_everywhere(
            |folder| {
                if existing {
                    let downloads = folder.store().downloads;
                    downloads
                        .save_source(id(1), SourceFile::Torrent, b"torrent")
                        .unwrap();
                    downloads.save(&old, 1, || Ok(())).unwrap();
                }
            },
            |store| store.downloads.save(&new, 2, || Ok(())) == Ok(Saved::Yes),
            |folder, done| {
                let found = folder.store().downloads.load().unwrap().manifests;
                let before = if existing {
                    vec![old.clone()]
                } else {
                    Vec::new()
                };
                old_or_new(&found, &before, &vec![new.clone()], done);
            },
        );
    }
}

#[test]
fn a_removal_stopped_at_any_step_leaves_the_download_whole_or_gone() {
    let manifest = torrent_manifest(id(1));
    for end in [End::Before, End::Halfway, End::PowerCut] {
        for steps in 1..=5 {
            let folder = Folder::new();
            let downloads = folder.store().downloads;
            let torrent = SourceFile::Torrent;
            downloads.save_source(id(1), torrent, b"torrent").unwrap();
            downloads.save(&manifest, 1, || Ok(())).unwrap();

            let disk = Failing::new(steps, end);
            let store = Store::on_disk(folder.path(), Arc::<FakeSecrets>::default(), disk).unwrap();
            let done = store.downloads.remove(id(1)).is_ok();

            let downloads = folder.store().downloads;
            let found = downloads.load().unwrap();
            assert!(found.problems.is_empty(), "{:?}", found.problems);
            if found.manifests.is_empty() {
                assert!(folder.names().is_empty(), "{:?}", folder.names());
            } else {
                assert!(!done);
                assert_eq!(found.manifests, std::slice::from_ref(&manifest));
                let source = downloads.read_source(id(1), torrent).unwrap();
                assert_eq!(source.as_deref(), Some(&b"torrent"[..]));
            }
        }
    }
}

#[test]
fn setting_a_download_aside_stopped_at_any_step_loses_nothing() {
    for end in [End::Before, End::Halfway, End::PowerCut] {
        for steps in 1..=3 {
            let folder = Folder::new();
            folder.write(&format!("downloads/{}/manifest.json", id(1)), "damaged");
            let disk = Failing::new(steps, end);
            let store = Store::on_disk(folder.path(), Arc::<FakeSecrets>::default(), disk).unwrap();
            assert_eq!(store.downloads.load().unwrap().problems.len(), 1);
            folder.store().downloads.load().unwrap();
            let aside = format!("damaged-downloads/{}/manifest.json", id(1));
            assert_eq!(folder.names(), [aside]);
        }
    }
}

#[test]
fn a_file_held_for_a_moment_is_tried_again_but_not_forever() {
    /// Refuses to rename so many times.
    struct Held(AtomicU32, Mutex<Duration>);
    impl Disk for Held {
        fn read(&self, path: &Path, most: u64) -> io::Result<Vec<u8>> {
            SystemDisk.read(path, most)
        }
        fn list(&self, folder: &Path) -> io::Result<Vec<Entry>> {
            SystemDisk.list(folder)
        }
        fn make_folder(&self, path: &Path) -> io::Result<()> {
            SystemDisk.make_folder(path)
        }
        fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
            SystemDisk.write(path, bytes)
        }
        fn append(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
            SystemDisk.append(path, bytes)
        }
        fn flush(&self, path: &Path) -> io::Result<()> {
            SystemDisk.flush(path)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            let left = self.0.load(Ordering::Relaxed);
            if left > 0 {
                self.0.store(left - 1, Ordering::Relaxed);
                return Err(io::Error::from_raw_os_error([5, 32, 33][left as usize % 3]));
            }
            SystemDisk.rename(from, to)
        }
        fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
            SystemDisk.rename_new(from, to)
        }
        fn remove_file(&self, path: &Path) -> io::Result<()> {
            SystemDisk.remove_file(path)
        }
        fn remove_folder(&self, path: &Path) -> io::Result<()> {
            SystemDisk.remove_folder(path)
        }
        fn wait(&self, time: Duration) {
            *self.1.lock().unwrap() += time;
        }
    }
    for (refusals, settings, manifest) in [(4, true, true), (5, false, true), (11, false, false)] {
        let folder = Folder::new();
        let open = || {
            let held = Arc::new(Held(AtomicU32::new(refusals), Mutex::default()));
            let secrets = Arc::<FakeSecrets>::default();
            let store = Store::on_disk(folder.path(), secrets, held.clone()).unwrap();
            (store, held)
        };
        let (store, held) = open();
        let saved = store.settings.save(SettingsPatch::default());
        assert_eq!(saved.is_ok(), settings, "{refusals}");
        assert_eq!(*held.1.lock().unwrap(), Duration::from_millis(500));
        let (store, held) = open();
        let saved = store.downloads.save(&http_manifest(id(1)), 1, || Ok(()));
        assert_eq!(saved.is_ok(), manifest, "{refusals}");
        assert!(*held.1.lock().unwrap() < Duration::from_secs(3));
        // A failed save leaves no litter.
        assert!(!folder.names().iter().any(|name| name.ends_with(".tmp")));
    }
}

// --- a real process, really killed --------------------------------------------------------------

const CHILD_FOLDER: &str = "MULTI_STREAMS_STORE_TEST_CHILD";
/// Set for one that saves whether or not another has the folder.
const CHILD_WITHOUT_LOCK: &str = "MULTI_STREAMS_STORE_TEST_NO_LOCK";

fn start_child(folder: &Folder, without_lock: bool) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "tests::crash::child_that_saves_until_it_is_killed",
        ])
        .env(CHILD_FOLDER, folder.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if without_lock {
        command.env(CHILD_WITHOUT_LOCK, "1");
    }
    command.spawn().unwrap()
}

/// What the process below runs until it is killed: does nothing unless told where to.
#[test]
fn child_that_saves_until_it_is_killed() {
    let Some(folder) = std::env::var_os(CHILD_FOLDER) else {
        return;
    };
    let folder = Path::new(&folder);
    let is_shared = std::env::var_os(CHILD_WITHOUT_LOCK).is_some();
    let store = if is_shared {
        Store::on_disk(folder, Arc::new(Dpapi), Arc::new(SystemDisk)).unwrap()
    } else {
        Store::new(folder, Arc::new(Dpapi)).unwrap()
    };
    let mut manifest = http_manifest(id(1));
    // Should the test that kills it be stopped first.
    let started = Instant::now();
    let mut n = 0;
    while started.elapsed() < Duration::from_secs(20) {
        n += 1;
        manifest.saved_at = n;
        // Both halves say the same, so that a mixture would show.
        let bytes = vec![n as u64; 20_000];
        manifest.progress.columns[0].bytes = Some(bytes);
        let saved = store.downloads.save(&manifest, n as u64, || Ok(()));
        let settings = store.settings.save(SettingsPatch {
            speed_limit: Some(std::num::NonZeroU64::new(n as u64)),
            destination_dir: Some(Some(format!(r"D:\{n}").into())),
            ..Default::default()
        });
        // Another process may have the file open for longer than the tries take.
        assert!(is_shared || (saved.is_ok() && settings.is_ok()));
    }
}

#[test]
fn a_process_killed_while_saving_leaves_whole_files() {
    let folder = Folder::new();
    let mut last = 0;
    for round in 0..12 {
        let manifest = folder.path().join("downloads").join(id(1).to_string());
        let saved_at = || {
            let seen = std::fs::metadata(manifest.join("manifest.json"));
            seen.and_then(|seen| seen.modified()).ok()
        };
        let mut child = start_child(&folder, false);
        // Once it is at work, however busy this PC is.
        let begun = Instant::now();
        for _ in 0..2 {
            let before = saved_at();
            while saved_at() == before && begun.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        // At a different moment of its work each time.
        std::thread::sleep(Duration::from_millis(7 * round));
        assert!(child.try_wait().unwrap().is_none(), "it failed by itself");
        child.kill().unwrap();
        child.wait().unwrap();

        let store = Store::new(folder.path(), Arc::new(Dpapi)).unwrap();
        let settings = store.settings.load();
        assert_eq!(settings.notice, None);
        if let Some(speed) = settings.value.speed_limit {
            let expected = PathBuf::from(format!(r"D:\{speed}"));
            assert_eq!(settings.value.destination_dir, Some(expected));
        }
        let found = store.downloads.load().unwrap();
        assert!(found.problems.is_empty(), "{:?}", found.problems);
        if let Some(manifest) = found.manifests.first() {
            let bytes = manifest.progress.columns[0].bytes.as_ref().unwrap();
            assert!(bytes.iter().all(|n| *n == manifest.saved_at as u64));
            last = last.max(manifest.saved_at);
        }
        assert!(!folder.names().iter().any(|name| name.ends_with(".tmp")));
    }
    assert!(last > 1, "it never saved twice");
}

#[test]
fn another_process_has_the_folder_to_itself_until_it_ends() {
    let folder = Folder::new();
    let mut child = start_child(&folder, false);
    let started = Instant::now();
    while !folder.at("app-settings.json").exists() {
        assert!(started.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_millis(10));
    }
    let refused = Store::new(folder.path(), Arc::new(Dpapi)).err();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(refused.unwrap().to_string().contains("already running"));
    let store = Store::new(folder.path(), Arc::new(Dpapi)).unwrap();
    // Nor twice in one process.
    assert!(Store::new(folder.path(), Arc::new(Dpapi)).is_err());
    drop(store);
    assert!(Store::new(folder.path(), Arc::new(Dpapi)).is_ok());
}

#[test]
fn two_processes_on_one_folder_never_leave_half_a_file() {
    // Should the lock ever fail them: a share that ignores it, say.
    let folder = Folder::new();
    let mut children = [start_child(&folder, true), start_child(&folder, true)];
    let manifest = folder.at(&format!("downloads/{}/manifest.json", id(1)));
    let settings = folder.at("app-settings.json");
    let started = Instant::now();
    let mut read = 0;
    while started.elapsed() < Duration::from_secs(4) {
        for file in [&manifest, &settings] {
            if let Ok(bytes) = std::fs::read(file) {
                assert!(serde_json::from_slice::<serde_json::Value>(&bytes).is_ok());
                read += 1;
            }
        }
    }
    for child in &mut children {
        assert!(child.try_wait().unwrap().is_none(), "it failed by itself");
        child.kill().unwrap();
        child.wait().unwrap();
    }
    assert!(read > 10);
    assert!(folder.store().downloads.load().unwrap().problems.is_empty());
    assert!(!folder.names().iter().any(|name| name.contains("damaged")));
}
