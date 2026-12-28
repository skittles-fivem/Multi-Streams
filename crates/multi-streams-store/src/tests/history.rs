use std::fs;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use multi_streams_types::ids::DownloadId;
use multi_streams_types::state::{DownloadStatus, FinishedDownload};
use serde_json::{Value, json};

use super::{Folder, every_kind, id, info, odd_values};
use crate::Notice;
use crate::secret::tests::FakeSecrets;

const FILE: &str = "history.json";

fn finished(n: u8) -> FinishedDownload {
    let [http, ..] = every_kind();
    FinishedDownload {
        info: info(id(n), DownloadStatus::Completed { at: 9 }),
        details: http.details,
        units_written: 3,
        file_missing: true,
        downloaded_files: Vec::new(),
        file: Some(multi_streams_types::identity::FileIdentity::new(
            5,
            u128::MAX - 3,
        )),
    }
}

fn ids(folder: &Folder) -> Vec<DownloadId> {
    let entries = folder.store().history.list().value;
    entries.iter().map(|entry| entry.info.id).collect()
}

#[test]
fn every_kind_comes_back_newest_first_and_marks_a_missing_file() {
    let folder = Folder::new();
    let store = folder.store();
    folder.write("here.bin", "x");
    let mut expected: Vec<FinishedDownload> = every_kind()
        .into_iter()
        .zip(1..)
        .map(|(manifest, n)| FinishedDownload {
            details: manifest.details,
            downloaded_files: vec!["movie/a.mkv".into()],
            ..finished(n)
        })
        .collect();
    expected[1].info.destination_path = Some(folder.at("here.bin"));
    expected[1].file_missing = false;
    for entry in &expected {
        store.history.add(entry).unwrap();
        // What is only found out when listing isn't saved.
        assert!(!folder.text(FILE).contains("issing\": true"));
    }
    expected.reverse();
    let store = folder.store();
    assert_eq!(store.history.list().value, expected);
    assert_eq!(store.history.find(id(2)).value.as_ref(), Some(&expected[2]));
    assert_eq!(store.history.find(id(9)).value, None);
}

#[test]
fn a_login_does_not_outlive_its_download() {
    let folder = Folder::new();
    let store = folder.store();
    let mut entry = finished(1);
    entry.info.url = "https://me:hunter2@h.test/f?id=5".into();
    if let multi_streams_types::state::Details::Http(http) = &mut entry.details {
        http.requested_url = Some("https://me:hunter2@h.test/get".into());
    }
    store.history.add(&entry).unwrap();
    assert!(!folder.text(FILE).contains("hunter2"));
    let found = store.history.find(id(1)).value.unwrap();
    assert_eq!(found.info.url, "https://h.test/f?id=5");
}

#[test]
fn a_signed_link_is_not_readable_in_the_history() {
    let folder = Folder::new();
    let secrets = Arc::<FakeSecrets>::default();
    let store = folder.store_with(&secrets);
    let mut entry = finished(1);
    entry.info.url = "https://h.test/f.zip?sig=TOPSECRET".into();
    if let multi_streams_types::state::Details::Http(http) = &mut entry.details {
        http.requested_url = Some("https://h.test/get?key=ALSOSECRET".into());
    }
    let is_readable = || {
        let text = folder.text(FILE);
        assert!(text.contains("https://h.test/f.zip"));
        text.contains("?sig=TOPSECRET") || text.contains("?key=ALSOSECRET")
    };
    store.history.add(&entry).unwrap();
    assert!(!is_readable());
    assert_eq!(store.history.find(id(1)).value.unwrap(), entry);
    assert_eq!(store.history.list().value, [entry.clone()]);

    // In a session that can't open them, there is still an entry, and nothing is lost by a change.
    secrets.works.store(false, Relaxed);
    let found = store.history.find(id(1)).value.unwrap();
    assert_eq!(found.info.url, "https://h.test/f.zip");
    store.history.remove(&[id(9)]).unwrap();
    store.history.add(&finished(2)).unwrap();
    secrets.works.store(true, Relaxed);
    assert_eq!(store.history.find(id(1)).value.unwrap(), entry);

    // One that an earlier version saved is sealed as soon as anything changes, if it can be.
    let mut old = folder.json(FILE)[1].clone();
    old.as_object_mut().unwrap().remove("links");
    old["url"] = json!(entry.info.url);
    old["requestedUrl"] = json!("https://h.test/get?key=ALSOSECRET");
    folder.write(FILE, json!([old]).to_string());
    assert_eq!(store.history.find(id(1)).value.unwrap(), entry);
    secrets.works.store(false, Relaxed);
    store.history.add(&finished(2)).unwrap();
    assert!(is_readable());
    secrets.works.store(true, Relaxed);
    store.history.remove(&[id(2)]).unwrap();
    assert!(!is_readable());
    assert_eq!(store.history.find(id(1)).value.unwrap(), entry);
}

#[test]
fn a_download_has_one_entry_and_the_newest_500_are_kept() {
    let folder = Folder::new();
    let store = folder.store();
    store.history.add(&finished(1)).unwrap();
    store.history.add(&finished(2)).unwrap();
    store.history.add(&finished(1)).unwrap();
    assert_eq!(ids(&folder), [id(1), id(2)]);

    let mut entries = folder.json(FILE);
    let entries = entries.as_array_mut().unwrap();
    let old = entries[1].clone();
    for n in 0..498_u16 {
        let mut bytes = [0xaa; 16];
        bytes[..2].copy_from_slice(&n.to_be_bytes());
        let mut entry = old.clone();
        entry["id"] = json!(DownloadId::from_random_bytes(bytes).to_string());
        entries.push(entry);
    }
    let last = entries[499]["id"].clone();
    folder.write(FILE, json!(entries).to_string());
    store.history.add(&finished(3)).unwrap();
    let kept = ids(&folder);
    assert_eq!(kept.len(), 500);
    assert_eq!(kept[..3], [id(3), id(1), id(2)]);
    assert!(!kept.iter().any(|id| last == id.to_string()));
}

#[test]
fn removing_and_clearing_forget_entries_and_delete_no_file() {
    let folder = Folder::new();
    let store = folder.store();
    folder.write("here.bin", "mine");
    for n in 1..=4 {
        let mut entry = finished(n);
        entry.info.destination_path = Some(folder.at("here.bin"));
        store.history.add(&entry).unwrap();
    }
    store.history.remove(&[id(1), id(3), id(9)]).unwrap();
    assert_eq!(ids(&folder), [id(4), id(2)]);
    store.history.clear().unwrap();
    assert_eq!(ids(&folder), []);
    assert_eq!(folder.text("here.bin"), "mine");
}

#[test]
fn only_malformed_entries_are_dropped_and_a_copy_of_them_is_kept() {
    let folder = Folder::new();
    let store = folder.store();
    store.history.add(&finished(1)).unwrap();
    let good = folder.json(FILE)[0].clone();
    for key in [
        "id",
        "kind",
        "url",
        "fileName",
        "destinationPath",
        "totalBytes",
        "bytesDownloaded",
        "startedAt",
        "completedAt",
        "unitsWritten",
        "networks",
    ] {
        let mut bad = good.clone();
        bad.as_object_mut().unwrap().remove(key);
        let damaged = json!([bad, good, 5, null, { "id": 1 }]).to_string();
        folder.write(FILE, &damaged);
        // Looking changes nothing.
        assert_eq!(ids(&folder), [id(1)], "{key}");
        assert_eq!(folder.text(FILE), damaged);

        store.history.add(&finished(2)).unwrap();
        assert_eq!(ids(&folder), [id(2), id(1)]);
        let copy = "history.damaged-1.json";
        assert_eq!(folder.text(copy), damaged);
        // Once is enough.
        store.history.remove(&[id(2)]).unwrap();
        assert_eq!(folder.names(), [copy, FILE]);
        fs::remove_file(folder.at(copy)).unwrap();
    }
}

/// 99, C21: an older build must not lose what a newer one finished.
#[test]
fn entries_only_a_newer_version_knows_are_kept_and_not_listed() {
    let folder = Folder::new();
    let store = folder.store();
    store.history.add(&finished(1)).unwrap();
    let good = folder.json(FILE)[0].clone();
    let newer = |n: u8, key: &str, value: &str| {
        let mut entry = good.clone();
        entry["id"] = json!(id(n).to_string());
        entry[key] = json!(value);
        // Such a one may lack what every kind of today has.
        entry.as_object_mut().unwrap().remove("networks");
        entry["more"] = json!({ "remote": [1, 2] });
        entry
    };
    let (kind, way) = (newer(7, "kind", "sftp"), newer(8, "direction", "both"));
    let mut upload = good.clone();
    upload["id"] = json!(id(9).to_string());
    upload["direction"] = json!("upload");
    let ftp = newer(10, "kind", "ftp");
    let text = json!([kind, good, way, upload, ftp]).to_string();
    folder.write(FILE, &text);
    assert_eq!(ids(&folder), [id(1)]);
    assert_eq!(folder.text(FILE), text);

    store.history.add(&finished(2)).unwrap();
    store.history.remove(&[id(1)]).unwrap();
    assert_eq!(ids(&folder), [id(2)]);
    let left = folder.json(FILE);
    assert_eq!(left.as_array().unwrap()[1..], [kind, way, upload, ftp]);
    // Nothing was dropped, so there is no copy.
    assert_eq!(folder.names(), [FILE]);
    // The user's wish still reaches them.
    store.history.remove(&[id(7)]).unwrap();
    store.history.clear().unwrap();
    assert_eq!(folder.json(FILE), json!([]));
}

#[test]
fn whatever_an_entry_holds_reading_it_does_not_fail() {
    let folder = Folder::new();
    let store = folder.store();
    for (n, manifest) in (1..).zip(every_kind()) {
        let entry = FinishedDownload {
            details: manifest.details,
            ..finished(n)
        };
        store.history.add(&entry).unwrap();
    }
    let good = folder.json(FILE);
    for entry in 0..4 {
        for key in good[entry].as_object().unwrap().keys() {
            let odd = odd_values().into_iter().map(|odd| {
                let mut entry = good[entry].clone();
                entry[key] = odd;
                entry
            });
            let mut entries: Vec<Value> = odd.collect();
            entries.push(good[entry].clone());
            folder.write(FILE, json!(entries).to_string());
            let found = folder.store().history.list();
            assert_eq!(found.notice, None);
            // The good one is always among them, and last.
            let last = found.value.last().unwrap();
            assert_eq!(json!(last.info.id.to_string()), good[entry]["id"], "{key}");
        }
    }
}

#[test]
fn an_unfinished_download_is_refused() {
    let folder = Folder::new();
    let mut entry = finished(1);
    entry.info.status = DownloadStatus::Downloading;
    assert!(folder.store().history.add(&entry).is_err());
    assert!(folder.names().is_empty());
}

#[test]
fn a_damaged_history_is_set_aside() {
    let folder = Folder::new();
    folder.write(FILE, "{\"id\":");
    let store = folder.store_with(&Arc::default());
    let found = store.history.list();
    assert!(found.value.is_empty());
    let notice = found.notice.unwrap();
    assert!(matches!(notice, Notice::SetAside { .. }));
    assert!(!notice.to_string().contains("\"id\""));
    assert_eq!(folder.text("history.damaged-1.json"), "{\"id\":");
}
