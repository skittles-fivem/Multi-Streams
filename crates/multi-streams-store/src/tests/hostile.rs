//! What other versions, other processes, the user and damage do to the files.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use multi_streams_testkit::Random;
use multi_streams_testkit::folder::junction;
use multi_streams_types::identity::{FileIdentity, SavedFile};
use multi_streams_types::ids::DownloadId;
use multi_streams_types::progress::{LARGEST_SAVED, restore_blocks, restore_pieces};
use multi_streams_types::state::{
    DataLimitPeriod, Details, DownloadKind, DownloadStatus, FinishedDownload, SavedPassword,
};
use serde_json::{Value, json};

use super::{Folder, every_kind, http_manifest, id, info, net, torrent_manifest};
use crate::disk::{Disk, Entry, SystemDisk};
use crate::secret::tests::FakeSecrets;
use crate::{
    Manifest, Notice, OldData, OldDownloads, OldProblem, ProblemKind, Publication, SavedIdentity,
    SettingsPatch, SourceFile, Store,
};

const SETTINGS: &str = "app-settings.json";
const HISTORY: &str = "history.json";
const USAGE: &str = "network-usage.json";

fn file(id: DownloadId) -> String {
    format!("downloads/{id}/manifest.json")
}

fn save_a_setting(store: &Store) {
    let patch = SettingsPatch {
        slow_mode: Some(true),
        ..Default::default()
    };
    store.settings.save(patch).unwrap();
}

/// What the original wrote, made by its own types in Node.
fn samples() -> Vec<(DownloadId, String)> {
    let samples = [
        include_str!("samples/v7-1.json"),
        include_str!("samples/v7-2.json"),
        include_str!("samples/v7-3.json"),
        include_str!("samples/v7-4.json"),
        include_str!("samples/v7-5.json"),
        include_str!("samples/v7-6.json"),
    ];
    samples
        .into_iter()
        .map(|text| {
            let json: Value = serde_json::from_str(text).unwrap();
            let id = json["state"]["id"].as_str().unwrap().parse().unwrap();
            (id, text.to_owned())
        })
        .collect()
}

// --- progress ---

#[test]
fn progress_missing_but_complete_true() {
    let whole = |manifest: &Manifest| {
        let blocks = restore_blocks(manifest.plan(), &manifest.progress).unwrap();
        blocks.iter().filter(|block| block.is_completed()).count()
    };
    let folder = Folder::new();
    let store = folder.store();
    store
        .downloads
        .save(&http_manifest(id(1)), 1, || Ok(()))
        .unwrap();
    let new = folder.json(&file(id(1)));
    let old = samples();
    let old: Value = old
        .iter()
        .map(|(_, text)| serde_json::from_str::<Value>(text).unwrap())
        .find(|json| json["state"]["kind"] == "http")
        .unwrap();
    let old_id: DownloadId = old["state"]["id"].as_str().unwrap().parse().unwrap();
    for bad in [
        None,
        Some(json!(null)),
        Some(json!("x")),
        Some(json!({})),
        Some(json!([])),
    ] {
        let edit = |json: &Value| {
            let mut json = json.clone();
            json["complete"] = json!(true);
            match &bad {
                Some(bad) => json["progress"] = bad.clone(),
                None => {
                    json.as_object_mut().unwrap().remove("progress");
                }
            }
            json
        };
        folder.write(&file(id(1)), edit(&new).to_string());
        let found = store.downloads.load().unwrap().manifests;
        assert_eq!(whole(&found[0]), 0, "{bad:?}");

        // Of a known size, and then not.
        let mut old = edit(&old);
        for (size, block, blocks) in [(100, 40, 3), (0, 0, 1)] {
            old["state"]["totalBytes"] = json!(size);
            old["state"]["blockSizeBytes"] = json!(block);
            old["state"]["totalBlocks"] = json!(blocks);
            let folder = Folder::new();
            folder.write(&file(old_id), old.to_string());
            let found = OldDownloads::new(folder.path()).load().unwrap();
            let manifest = found[0].manifest.as_ref().unwrap();
            // An object without a network says that a file of unknown size came out empty.
            let expected = usize::from(size == 0 && bad == Some(json!({})));
            assert_eq!(whole(manifest), expected, "{bad:?}");
        }
    }
}

#[test]
fn what_the_original_wrote_is_read_and_can_be_saved_here() {
    let old = Folder::new();
    let samples = samples();
    for (id, text) in &samples {
        old.write(&file(*id), text);
    }
    let found = OldDownloads::new(old.path()).load().unwrap();
    assert_eq!(found.len(), samples.len());
    let new = Folder::new();
    for download in found {
        let manifest = download.manifest.unwrap();
        let fits = match manifest.details.kind() {
            DownloadKind::Nzb => true,
            DownloadKind::Torrent => restore_pieces(manifest.plan(), &manifest.progress).is_some(),
            _ => restore_blocks(manifest.plan(), &manifest.progress).is_some(),
        };
        assert!(fits, "{}", download.id);
        new.store().downloads.save(&manifest, 1, || Ok(())).unwrap();
        let mut again = new.store().downloads.load().unwrap().manifests;
        again.retain(|again| again.info.id == download.id);
        assert_eq!(again, [manifest]);
    }
}

// --- whatever is saved can be restored ---

#[test]
fn saved_means_restorable() {
    type Change = fn(&mut Manifest);
    let changes: [(&str, Change); 12] = [
        ("partial", |m| m.partial_path = "x.multi".into()),
        ("destination", |m| {
            m.info.destination_path = Some("x".into())
        }),
        ("folder", |m| m.request.destination_dir = "dl".into()),
        ("no drive", |m| {
            m.request.destination_dir = r"\Downloads".into()
        }),
        ("drive alone", |m| m.partial_path = r"C:x".into()),
        ("units", |m| m.units = u64::MAX),
        ("size", |m| m.info.total_bytes = LARGEST_SAVED + 1),
        ("block size", |m| {
            if let Details::Http(http) = &mut m.details {
                http.block_size = LARGEST_SAVED + 1;
            }
        }),
        ("bytes", |m| {
            m.progress.columns[0].bytes = Some(vec![LARGEST_SAVED + 1, 0, 0]);
        }),
        ("missing", |m| m.missing = vec![u64::MAX]),
        ("publication", |m| {
            m.publication = Some(Publication {
                path: "f".into(),
                identity: None,
            });
        }),
        ("no number", |m| {
            m.publication.as_mut().unwrap().identity = Some(SavedIdentity::Rounded {
                dev: 1.0,
                ino: f64::NAN,
            });
        }),
    ];
    for (name, change) in changes {
        let folder = Folder::new();
        let mut manifest = http_manifest(id(1));
        change(&mut manifest);
        let saved = folder.store().downloads.save(&manifest, 1, || Ok(()));
        assert!(saved.is_err(), "{name}");
        assert!(folder.names().is_empty(), "{name}");
    }
}

#[test]
fn whatever_is_saved_can_be_restored() {
    const PATHS: [&str; 12] = [
        r"C:\a",
        r"C:\",
        r"\\server\share\a",
        r"\\?\C:\a\b.",
        r"C:\a\..\b",
        "C:/a/b",
        r"\a",
        "a",
        "",
        "C:",
        r"D:\☃\ﬀ",
        r"\\.\COM1",
    ];
    const NUMBERS: [u64; 6] = [0, 1, 3, LARGEST_SAVED, LARGEST_SAVED + 1, u64::MAX];
    let mut random = Random(21);
    let folder = Folder::new();
    let store = folder.store();
    let mut counts = [0, 0];
    for revision in 0..3_000 {
        let mut manifest = random.one_of(&[0, 1, 2, 3]).into_manifest();
        for _ in 0..random.within(1, 3) {
            let path = random.one_of(&PATHS);
            let number = random.one_of(&NUMBERS);
            match random.below(12) {
                0 => manifest.partial_path = path.into(),
                1 => manifest.info.destination_path = Some(path.into()),
                2 => manifest.request.destination_dir = path.into(),
                3 => {
                    manifest.publication = Some(Publication {
                        path: path.into(),
                        identity: Some(SavedIdentity::Rounded {
                            dev: number as f64,
                            ino: f64::from_bits(random.next_u64()),
                        }),
                    });
                }
                4 => manifest.units = number,
                5 => manifest.info.total_bytes = number,
                6 => manifest.missing = vec![number, 1],
                7 => manifest.info.url = "a\0\"\u{2028}☃".into(),
                8 => manifest.progress.columns[0].bytes = Some(vec![number; 3]),
                9 => manifest.progress.columns[1].bytes = None,
                10 => manifest.info.started_at = 0,
                _ => {
                    let file = FileIdentity::new(number, random.next_u64().into());
                    manifest.files = vec![SavedFile::NotWritten, SavedFile::Known(file)];
                }
            }
        }
        let is_saved = store
            .downloads
            .save(&manifest, revision + 1, || Ok(()))
            .is_ok();
        counts[usize::from(is_saved)] += 1;
        if is_saved {
            let found = folder.store().downloads.load().unwrap();
            assert!(found.problems.is_empty(), "{:?}", found.problems);
            assert!(found.manifests.contains(&manifest));
        }
    }
    assert!(counts.iter().all(|count| *count > 300), "{counts:?}");
}

trait IntoManifest {
    fn into_manifest(self) -> Manifest;
}

impl IntoManifest for usize {
    fn into_manifest(self) -> Manifest {
        every_kind().into_iter().nth(self).unwrap()
    }
}

#[test]
fn an_imported_identity_is_still_the_files_after_our_own_save() {
    // As JavaScript has them, and prints them: a large number's digits after the first 17 are 0.
    let mut random = Random(31);
    let known = 1_031_043_368_434_469_157;
    let ids: Vec<u64> = (0..20_000)
        .map(|_| random.next_u64() >> random.below(12))
        .collect();
    for id in ids.iter().copied().chain([known]) {
        let printed: Value = serde_json::from_str(&format!("{}", id as f64)).unwrap();
        let identity = SavedIdentity::Rounded {
            dev: 1_147_954_952.0,
            ino: printed.as_f64().unwrap(),
        };
        assert!(identity.matches(&FileIdentity::new(1_147_954_952, id.into())));
        let saved = json!(printed.as_f64()).to_string();
        let read: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(read.as_f64(), printed.as_f64(), "{id}");
    }
    let folder = Folder::new();
    let store = folder.store();
    for (revision, ino) in ids[..200].iter().copied().chain([known]).enumerate() {
        let mut manifest = http_manifest(id(1));
        manifest.publication.as_mut().unwrap().identity = Some(SavedIdentity::Rounded {
            dev: 1_147_954_952.0,
            ino: ino as f64,
        });
        let saved = store.downloads.save(&manifest, revision as u64, || Ok(()));
        saved.unwrap();
        assert_eq!(
            folder.store().downloads.load().unwrap().manifests,
            [manifest]
        );
    }
}

// --- another process ---

/// The real disk; just before its first rename another process does something.
struct Overlap(AtomicBool, fn(&Path, &Path));

impl Overlap {
    fn act(&self, from: &Path, to: &Path) {
        if self.0.swap(false, Ordering::Relaxed) {
            (self.1)(from, to);
        }
    }
}

impl Disk for Overlap {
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
        self.act(from, to);
        SystemDisk.rename(from, to)
    }
    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.act(from, to);
        SystemDisk.rename_new(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        SystemDisk.remove_file(path)
    }
    fn remove_folder(&self, path: &Path) -> io::Result<()> {
        SystemDisk.remove_folder(path)
    }
    fn wait(&self, _: Duration) {}
}

fn overlapped(folder: &Folder, act: fn(&Path, &Path)) -> Store {
    let disk = Arc::new(Overlap(true.into(), act));
    Store::on_disk(folder.path(), Arc::<FakeSecrets>::default(), disk).unwrap()
}

#[test]
fn a_second_process_writing_the_same_temporary() {
    let folder = Folder::new();
    let manifest = torrent_manifest(id(1));
    // Under the name that every process would once have used.
    let store = overlapped(&folder, |from, _| {
        let half = from.with_file_name("manifest.json.tmp");
        std::fs::write(half, "{\"version\":8,\"sav").unwrap();
    });
    store.downloads.save(&manifest, 1, || Ok(())).unwrap();
    let found = folder.store().downloads.load().unwrap();
    assert_eq!(found.manifests, [manifest]);
    assert_eq!(folder.names(), [file(id(1))]);
}

#[test]
fn two_stores_saving_one_download() {
    let folder = Folder::new();
    let (first, second) = (folder.store(), folder.store());
    let mut large = http_manifest(id(1));
    large.missing = (0..20_000).collect();
    let small = http_manifest(id(1));
    let path = folder.at(&file(id(1)));
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for (store, manifest) in [(&first, &large), (&second, &small)] {
            let stop = &stop;
            scope.spawn(move || {
                let mut revision = 0;
                while !stop.load(Ordering::Relaxed) {
                    revision += 1;
                    let _ = store.downloads.save(manifest, revision, || Ok(()));
                    let source = SourceFile::Torrent;
                    let _ = store.downloads.save_source(id(1), source, b"d4:infoe");
                }
            });
        }
        let started = std::time::Instant::now();
        let mut torn = false;
        while started.elapsed() < Duration::from_secs(3) {
            if let Ok(bytes) = std::fs::read(&path) {
                torn |= serde_json::from_slice::<Value>(&bytes).is_err();
            }
        }
        stop.store(true, Ordering::Relaxed);
        assert!(!torn);
    });
}

#[test]
fn a_second_process_setting_aside_too() {
    let theirs = |_: &Path, to: &Path| std::fs::write(to, "theirs").unwrap();
    // A damaged file that is moved, and a copy that is made.
    for (old, is_damaged) in [("[damaged", true), ("[5]", false)] {
        let folder = Folder::new();
        folder.write(HISTORY, old);
        let store = overlapped(&folder, theirs);
        if is_damaged {
            let notice = store.history.list().notice.unwrap();
            assert!(matches!(notice, Notice::SetAside { to, .. }
                if to.ends_with("history.damaged-2.json")));
        } else {
            store.history.clear().unwrap();
        }
        assert_eq!(folder.text("history.damaged-1.json"), "theirs");
        assert_eq!(folder.text("history.damaged-2.json"), old);
    }
    // And a download's folder.
    let folder = Folder::new();
    folder.write(&file(id(1)), "damaged");
    let store = overlapped(&folder, |_, to| std::fs::create_dir(to).unwrap());
    let problems = store.downloads.load().unwrap().problems;
    assert!(matches!(&problems[0].kind, ProblemKind::SetAside { to, .. }
        if to.ends_with(format!("{}-2", id(1)))));
}

// --- links ---

#[test]
fn a_junction_for_a_download_folder_is_not_followed_by_remove() {
    let (folder, outside) = (Folder::new(), Folder::new());
    outside.write("precious", "x");
    let store = folder.store();
    store
        .downloads
        .save(&http_manifest(id(2)), 1, || Ok(()))
        .unwrap();
    junction(&folder.at(&format!(r"downloads\{}", id(1))), outside.path());
    let downloads = store.downloads;
    assert!(downloads.remove(id(1)).is_err());
    let saved = downloads.save(&http_manifest(id(1)), 1, || Ok(()));
    assert!(saved.is_err());
    assert!(downloads.save_source(id(1), SourceFile::Nzb, b"x").is_err());
    assert_eq!(outside.names(), ["precious"]);
}

// --- newer versions ---

#[test]
fn newer_settings_and_usage_keep_what_we_do_not_know() {
    let folder = Folder::new();
    let settings = r#"{"futureSetting":{"a":1},"speedLimit":"5 MB"}"#;
    let usage = r#"{"version":3,"periods":{"day":{"key":"1970-01-01","bytes":{"a":5}}},"x":1}"#;
    folder.write(SETTINGS, settings);
    folder.write(USAGE, usage);
    let store = folder.store();
    let utc = |_: i64| 0;
    let mut counted = store.usage.load(0, &utc).value;
    // Counted as far as it can be read, as counting from 0 again could cost money.
    assert_eq!(counted.used(&net("a"), DataLimitPeriod::Day), 5);
    for _ in 0..3 {
        save_a_setting(&store);
        store.usage.save(&mut counted).unwrap();
    }
    assert_eq!(folder.text("app-settings.damaged-1.json"), settings);
    assert_eq!(folder.text("network-usage.damaged-1.json"), usage);
    // One copy each is enough.
    assert_eq!(folder.names().len(), 4, "{:?}", folder.names());
}

#[test]
fn a_copy_is_only_kept_of_settings_that_would_lose_something() {
    for (saved, is_kept) in [
        (json!({}), false),
        // What the original writes for a setting left as it is.
        (
            json!({ "welcomeDone": false, "speedLimit": null, "speedUnit": "bytes",
                "downloadsAtOnce": 2.0, "networkPreferences": {}, "v1ErrorReporting": true,
                "browserExtensionUsed": false }),
            false,
        ),
        (
            json!({ "themeSource": "dark", "networkPreferences": { "a": {
                "customName": "Home", "dataLimit": 5, "off": false,
                "proxy": { "enabled": true, "type": "http", "host": "h", "port": 1 } } } }),
            false,
        ),
        (json!({ "themeSource": "sepia" }), true),
        (json!({ "speedLimit": -1 }), true),
        (
            json!({ "networkPreferences": { "a": { "metered": true } } }),
            true,
        ),
        (
            json!({ "networkPreferences": { "a": { "proxy": { "type": "quic" } } } }),
            true,
        ),
        (
            json!({ "downloadSchedule": { "enabled": true, "days": [9] } }),
            true,
        ),
    ] {
        let folder = Folder::new();
        folder.write(SETTINGS, saved.to_string());
        save_a_setting(&folder.store());
        save_a_setting(&folder.store());
        let count = 1 + usize::from(is_kept);
        assert_eq!(folder.names().len(), count, "{saved}: {:?}", folder.names());
    }
}

#[test]
fn a_copy_of_settings_holds_no_password_in_the_clear() {
    let folder = Folder::new();
    folder.write(
        SETTINGS,
        json!({ "futureSetting": 1, "networkPreferences": { "a": { "proxy": {
            "enabled": true, "type": "http", "host": "h", "port": 1, "password": "hunter2" } } } })
        .to_string(),
    );
    let store = folder.store();
    store.settings.seal_clear_passwords().unwrap();
    let copy = folder.json("app-settings.damaged-1.json");
    assert_eq!(copy["futureSetting"], 1);
    for (name, bytes) in folder.files() {
        assert!(
            !String::from_utf8(bytes).unwrap().contains("hunter2"),
            "{name}"
        );
    }
    let settings = store.settings.load().value;
    let proxy = settings.network_preferences["a"].proxy.as_ref().unwrap();
    assert!(matches!(&proxy.password, SavedPassword::Known(known) if known.reveal() == "hunter2"));
}

// --- what JavaScript reads ---

#[test]
fn a_value_only_javascript_takes_loses_only_itself() {
    let settings: [&[u8]; 3] = [
        br#"{"slowMode":true,"networkPreferences":{"a":{"customName":"x\ud83d","dataLimit":5}}}"#,
        br#"{"slowMode":true,"speedLimit":1e999}"#,
        b"{\"slowMode\":true,\"networkPreferences\":{\"a\":{\"customName\":\"\xE9\"}}}",
    ];
    for bytes in settings {
        let folder = Folder::new();
        folder.write(SETTINGS, bytes);
        let store = folder.store();
        let found = store.settings.load();
        assert_eq!(found.notice, None);
        assert!(found.value.slow_mode);
        // The next save would lose what it was.
        save_a_setting(&store);
        assert_eq!(folder.files()["app-settings.damaged-1.json"], bytes);
    }

    let folder = Folder::new();
    let store = folder.store();
    store.history.add(&finished(1)).unwrap();
    store.history.add(&finished(2)).unwrap();
    let text = folder
        .text(HISTORY)
        .replacen("e\": \"file ☃.zip", "e\": \"file \\ud83d.zip", 1);
    folder.write(HISTORY, text);
    let names = store.history.list().value.into_iter();
    let names: Vec<_> = names.map(|entry| entry.info.file_name).collect();
    assert_eq!(names, ["file \u{fffd}.zip", "file ☃.zip"]);

    for (id, text) in samples() {
        let folder = Folder::new();
        let mut json: Value = serde_json::from_str(&text).unwrap();
        json["state"]["fileName"] = json!("@");
        json["state"]["peakSpeedBytesPerSec"] = json!("#");
        let text = json.to_string();
        let text = text
            .replace("\"@\"", r#""cut \ud83d""#)
            .replace("\"#\"", "1e999");
        folder.write(&file(id), text);
        let found = OldDownloads::new(folder.path()).load().unwrap();
        let manifest = found[0].manifest.as_ref().unwrap();
        assert_eq!(manifest.info.file_name, "cut \u{fffd}");
        assert_eq!(manifest.info.peak_speed, None);
    }
}

#[test]
fn an_odd_value_in_our_own_manifest_is_damage() {
    let folder = Folder::new();
    let store = folder.store();
    store
        .downloads
        .save(&http_manifest(id(1)), 1, || Ok(()))
        .unwrap();
    let mut bytes = folder.files()[&file(id(1))].clone();
    let at = bytes.windows(4).position(|at| at == b"file").unwrap();
    bytes[at] = 0xff;
    folder.write(&file(id(1)), bytes);
    let problems = folder.store().downloads.load().unwrap().problems;
    assert!(matches!(problems[0].kind, ProblemKind::SetAside { .. }));
}

// --- size ---

#[test]
fn a_file_that_would_take_all_memory_is_set_aside_unread() {
    let many = |part: &str, count| format!("{{\"x\":[{}0]}}", part.repeat(count));
    let folder = Folder::new();
    // Small enough on the disk, but not once read.
    folder.write(SETTINGS, many("0,", 1 << 20));
    folder.write(USAGE, many("{},", 1 << 17));
    let store = folder.store();
    let reason = |notice: Option<Notice>| match notice {
        Some(Notice::SetAside { reason, .. }) => reason,
        other => panic!("{other:?}"),
    };
    assert_eq!(reason(store.settings.load().notice), "it is far too large");
    let utc = |_: i64| 0;
    let notice = store.usage.load(0, &utc).notice;
    assert_eq!(reason(notice), "it is far too large");

    // Too large on the disk: only its length is looked at.
    folder.write(HISTORY, "[");
    folder.write(&file(id(1)), "{");
    for name in [HISTORY.to_owned(), file(id(1))] {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(folder.at(&name));
        file.unwrap().set_len(257 << 20).unwrap();
    }
    assert_eq!(reason(store.history.list().notice), "it is far too large");
    let problems = store.downloads.load().unwrap().problems;
    assert!(
        matches!(&problems[0].kind, ProblemKind::SetAside { reason, .. }
        if reason == "it is far too large")
    );
}

#[test]
fn what_is_too_large_to_read_back_is_not_saved() {
    let folder = Folder::new();
    let store = folder.store();
    let patch = SettingsPatch {
        destination_dir: Some(Some(format!(r"C:\{}", "a".repeat(5 << 20)).into())),
        ..Default::default()
    };
    assert!(store.settings.save(patch).is_err());
    assert!(folder.names().is_empty());

    // The oldest finished downloads make room.
    for n in 1..=3 {
        let mut entry = finished(n);
        entry.downloaded_files = vec!["a".repeat(15 << 20)];
        store.history.add(&entry).unwrap();
    }
    let ids = store.history.list().value.into_iter();
    let ids: Vec<_> = ids.map(|entry| entry.info.id).collect();
    assert_eq!(ids, [id(3), id(2)]);
}

// --- history ---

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
fn history_keeps_what_the_original_kept() {
    let entry = json!({ "id": id(1).to_string(), "kind": "torrent", "url": "u", "fileName": "f",
        "destinationPath": r"C:\f", "totalBytes": 1, "bytesDownloaded": 1, "startedAt": 1,
        "completedAt": 2, "unitsWritten": 1, "networks": [] });
    for (name, change) in [
        ("torrent without files", json!({})),
        (
            "files that make no sense",
            json!({ "files": { "total": 0 } }),
        ),
        ("no status", json!({ "files": { "chosen": 1, "total": 1 } })),
        ("another status", json!({ "status": "paused" })),
        ("http without status", json!({ "kind": "http" })),
        (
            "odd numbers",
            json!({ "totalBytes": -1, "unitsWritten": 1.5, "startedAt": 1e300 }),
        ),
        ("another id", json!({ "id": "abc", "kind": "http" })),
    ] {
        let folder = Folder::new();
        let mut entry = entry.clone();
        for (key, value) in change.as_object().unwrap() {
            entry[key] = value.clone();
        }
        folder.write(HISTORY, json!([entry]).to_string());
        let store = folder.store();
        let found = store.history.list().value;
        assert_eq!(found.len(), 1, "{name}");
        assert_eq!(found[0].info.status, DownloadStatus::Completed { at: 2 });
        // It stays as it is when another comes, without a copy, and can be found and removed.
        store.history.add(&finished(9)).unwrap();
        assert_eq!(folder.json(HISTORY)[1], entry, "{name}");
        assert_eq!(folder.names(), [HISTORY]);
        let id = found[0].info.id;
        assert!(store.history.find(id).value.is_some());
        store.history.remove(&[id]).unwrap();
        assert_eq!(store.history.list().value.len(), 1);
    }
}

#[test]
fn nothing_loaded_shows_a_link_when_logged() {
    let folder = Folder::new();
    let store = folder.store();
    let mut entry = finished(1);
    entry.info.url = "https://user:hunter2@h.test/f?X-Amz-Signature=s3cret".into();
    store.history.add(&entry).unwrap();
    let shown = format!("{:?}", store.history.list());
    assert!(!shown.contains("hunter2") && !shown.contains("s3cret"));
    assert!(!shown.contains("example.test/get"), "{shown}");
}

// --- the original's folder ---

#[test]
fn the_originals_settings_history_and_usage_are_read_and_left_as_they_are() {
    let folder = Folder::new();
    let old = OldData::new(folder.path());
    let utc = |_: i64| 0;
    assert_eq!(old.settings(), Ok(None));
    assert_eq!(old.history(), Ok(Vec::new()));

    let preference = json!({ "Wi-Fi": { "customName": "Home", "proxy": { "enabled": true,
        "type": "socks5", "host": "h", "port": 1, "sealedPassword": "djEwAAAA" } } });
    folder.write("network-preferences.json", preference.to_string());
    let wifi = |settings: &multi_streams_types::state::Settings| {
        settings.network_preferences["Wi-Fi"].clone()
    };
    let settings = old.settings().unwrap().unwrap();
    assert_eq!(wifi(&settings).custom_name.as_deref(), Some("Home"));
    let password = wifi(&settings).proxy.unwrap().password;
    assert_eq!(password, SavedPassword::Unreadable);

    folder.write(
        SETTINGS,
        json!({ "speedLimit": 5, "networkPreferences": { "Wi-Fi": { "off": true } } }).to_string(),
    );
    folder.write(
        USAGE,
        json!({ "month": "1970-01", "bytes": { "Wi-Fi": 7 } }).to_string(),
    );
    folder.write(
        HISTORY,
        json!([{ "id": "x", "kind": "http", "url": "u", "fileName": "f", "destinationPath": "f",
            "totalBytes": 1, "bytesDownloaded": 1, "startedAt": 1, "completedAt": 2,
            "unitsWritten": 1, "networks": [] }, 5])
        .to_string(),
    );
    let before = folder.files();
    let settings = old.settings().unwrap().unwrap();
    assert!(wifi(&settings).off && wifi(&settings).custom_name.is_none());
    assert_eq!(settings.speed_limit.map(u64::from), Some(5));
    assert_eq!(old.history().unwrap().len(), 1);
    let usage = old.usage(0, &utc).unwrap();
    assert_eq!(usage.used(&net("Wi-Fi"), DataLimitPeriod::Month), 7);
    assert_eq!(folder.files(), before);

    for damaged in ["{", "[]x", "5"] {
        for name in [SETTINGS, HISTORY, USAGE] {
            folder.write(name, damaged);
        }
        let before = folder.files();
        assert!(matches!(old.settings(), Err(OldProblem::Damaged { .. })));
        assert!(matches!(old.history(), Err(OldProblem::Damaged { .. })));
        let usage = old.usage(0, &utc);
        assert!(matches!(usage, Err(OldProblem::Damaged { .. })));
        assert_eq!(folder.files(), before);
    }
}
