use multi_streams_types::error::ErrorKind;
use multi_streams_types::identity::FileIdentity;
use multi_streams_types::ids::DownloadId;
use multi_streams_types::progress::SavedPlan;
use multi_streams_types::state::{
    Details, DownloadStatus, FileChoice, NetworkStatus, StartSource, Streams, TelegramMediaType,
};
use serde_json::{Value, json};

use super::{Folder, id, net};
use crate::{Manifest, OldDownloads, OldProblem, SavedIdentity, SourceFile};

/// As the original's `persistNow` writes it, for the kind `http`.
fn old_http(id: DownloadId) -> Value {
    json!({
        "version": 7,
        "savedAt": 1766800005000_u64,
        "state": {
            "id": id.to_string(), "kind": "http",
            "url": "https://cdn.test/f?sig=1", "requestedUrl": "https://example.test/f",
            "fileName": "f.bin", "destinationPath": "D:\\dl\\f.bin",
            "totalBytes": 10485760, "bytesDownloaded": 4195304, "speedBytesPerSec": 1234.5,
            "timeLeftSeconds": 60.5, "status": "downloading", "startedAt": 1766800000000_u64,
            "networks": [
                { "transfer": "http", "id": "Wi-Fi", "label": "Home", "kind": "wifi",
                  "enabled": true, "status": "on", "bytesDownloaded": 4195304,
                  "speedBytesPerSec": 1234.5, "retries": 2 },
                { "transfer": "http", "id": "Ethernet", "label": "Ethernet", "kind": "ethernet",
                  "enabled": false, "status": "off", "bytesDownloaded": 0,
                  "speedBytesPerSec": 0, "retries": 0 },
                { "transfer": "http", "id": "USB", "label": "USB", "kind": "usb",
                  "enabled": true, "status": "failed", "error": "connect ECONNREFUSED 1.2.3.4:443",
                  "bytesDownloaded": 0, "speedBytesPerSec": 0, "retries": 9 },
            ],
            "speedHistory": { "Wi-Fi": [0, 1234.5] }, "peakSpeedBytesPerSec": 2000,
            "peakStreams": 32, "totalBlocks": 3, "blockSizeBytes": 4194304,
            "streamsPerNetwork": "auto", "fromBrowser": "Chrome",
        },
        "progress": { "Wi-Fi": [4194304, 1000, 0] },
        "complete": false,
        "partialPath": "D:\\dl\\f.bin.multi",
        "publicationPath": "D:\\dl\\f.bin",
        "publicationIdentity": { "dev": 305419896, "ino": 1125899906842624123_u64 },
        "requestPayload": {
            "kind": "http", "url": "https://cdn.test/f?sig=1",
            "requestedUrl": "https://example.test/f", "destinationDir": "D:\\dl",
            "suggestedFileName": "f.bin", "totalBytes": 10485760, "supportsRanges": true,
            "interfaceIds": ["Wi-Fi", "USB"], "etag": "\"x\"", "lastModified": null,
        },
        "browser": "djEwAAAA",
    })
}

fn write(folder: &Folder, id: DownloadId, manifest: &Value) {
    folder.write(
        &format!("downloads/{id}/manifest.json"),
        manifest.to_string(),
    );
}

fn read(manifest: &Value) -> Result<Manifest, OldProblem> {
    let folder = Folder::new();
    write(&folder, id(1), manifest);
    let mut found = OldDownloads::new(folder.path()).load().unwrap();
    assert_eq!(found.len(), 1);
    found.pop().unwrap().manifest
}

#[test]
fn a_version_7_download_is_read_whole() {
    let manifest = read(&old_http(id(1))).unwrap();
    assert_eq!(manifest.info.status, DownloadStatus::Downloading);
    assert_eq!(manifest.info.speed, 0.0);
    assert_eq!(manifest.info.peak_speed, Some(2000.0));
    let networks: Vec<_> = manifest.info.networks.iter().map(|n| &n.status).collect();
    assert_eq!(networks[..2], [&NetworkStatus::On, &NetworkStatus::Off]);
    let NetworkStatus::Failed(error) = networks[2] else {
        panic!()
    };
    assert_eq!(error.kind(), ErrorKind::ConnectionRefused);
    assert_eq!(
        manifest.plan(),
        SavedPlan {
            total_bytes: 10_485_760,
            unit_bytes: 4_194_304,
            units: 3
        }
    );
    assert_eq!(manifest.progress.columns[0].network, net("Wi-Fi"));
    let bytes = manifest.progress.columns[0].bytes.as_deref();
    assert_eq!(bytes, Some(&[4_194_304, 1000, 0][..]));
    let Details::Http(details) = &manifest.details else {
        panic!()
    };
    assert_eq!(details.streams_per_network, Some(Streams::Auto));
    let StartSource::Http(source) = &manifest.request.source else {
        panic!()
    };
    assert_eq!((source.streams, &source.browser), (Streams::Auto, &None));
    assert_eq!(source.validators.etag.as_deref(), Some("\"x\""));
    assert_eq!(source.validators.last_modified, None);
    let identity = manifest.publication.unwrap().identity.unwrap();
    assert!(matches!(identity, SavedIdentity::Rounded { .. }));
    // The id as the disk has it, before it was rounded.
    let on_disk = FileIdentity::new(0x7777_1234_5678, 1_125_899_906_842_624_123);
    assert!(identity.matches(&on_disk));
}

#[test]
fn the_other_kinds_and_statuses_are_read_too() {
    let of_kind = |kind: &str, state: Value, request: Value| {
        let mut manifest = old_http(id(1));
        for (at, fields) in [("state", state), ("requestPayload", request)] {
            manifest[at]["kind"] = json!(kind);
            for (key, value) in fields.as_object().unwrap() {
                manifest[at][key] = value.clone();
            }
        }
        manifest
    };

    let mut torrent = of_kind(
        "torrent",
        json!({ "status": "queued", "queuedAt": 7, "pausedAt": 8, "pieceLength": 4194304,
            "totalPieces": 3, "files": { "chosen": 1, "total": 3, "selected": [2] },
            "folder": true, "skippedBytes": 5, "bytesUploaded": 6, "peakPeers": 4 }),
        json!({ "infoHash": "abc", "selectedFiles": [2] }),
    );
    torrent["customTrackers"] = json!(["udp://t.test:1", 5]);
    let read_torrent = read(&torrent).unwrap();
    let status = DownloadStatus::Queued { place: 7, since: 8 };
    assert_eq!(read_torrent.info.status, status);
    assert_eq!(read_torrent.custom_trackers, ["udp://t.test:1"]);
    let StartSource::Torrent { files, .. } = &read_torrent.request.source else {
        panic!()
    };
    assert_eq!(Some(files), FileChoice::some(3, [2]).as_ref());
    // A choice that makes no sense must not end up as every file.
    for selected in [json!([3]), json!([]), json!([-1]), json!("2"), json!(null)] {
        torrent["requestPayload"]["selectedFiles"] = selected.clone();
        assert!(read(&torrent).is_err(), "{selected}");
    }

    let telegram = of_kind(
        "telegram",
        json!({ "status": "paused", "pausedAt": 3, "peakReaders": 2 }),
        json!({ "messageId": 42, "mediaType": "voice" }),
    );
    let telegram = read(&telegram).unwrap();
    assert_eq!(telegram.info.status, DownloadStatus::Paused { since: 3 });
    let expected = StartSource::Telegram {
        message_id: 42,
        media: TelegramMediaType::Voice,
    };
    assert_eq!(telegram.request.source, expected);

    let mut nzb = of_kind(
        "nzb",
        json!({ "status": "error", "error": "ENOSPC: no space left on device",
            "server": "news.test", "missingBytes": 9, "backupError": "connect ETIMEDOUT",
            "nzbFiles": [{ "name": "a.bin", "bytes": 10485760, "segments": 3, "missing": 1 }],
            "postProcess": { "stage": "repairing", "percent": 12 } }),
        json!({ "nzbHash": "h" }),
    );
    nzb["missing"] = json!([1, -1, "2"]);
    let nzb = read(&nzb).unwrap();
    assert_eq!(nzb.missing, [1]);
    let DownloadStatus::Failed { error, resumable } = &nzb.info.status else {
        panic!()
    };
    assert_eq!((error.kind(), *resumable), (ErrorKind::DiskFull, true));
}

// e2e/savedProgress.spec.ts, on the original's own layout.
#[test]
fn damaged_numbers_give_a_refused_plan_or_a_column_without_bytes() {
    for bad in [
        json!(-1),
        json!(1.5),
        json!(f64::NAN),
        json!("3"),
        json!([]),
    ] {
        for key in ["totalBytes", "blockSizeBytes", "totalBlocks"] {
            let mut manifest = old_http(id(1));
            manifest["state"][key] = bad.clone();
            assert!(
                matches!(read(&manifest), Err(OldProblem::Damaged { .. })),
                "{key} = {bad}"
            );
            manifest["state"].as_object_mut().unwrap().remove(key);
            assert!(read(&manifest).is_err(), "no {key}");
        }
        let mut manifest = old_http(id(1));
        manifest["progress"] = json!({ "a": [1, 0, 0], "b": [bad, 0, 0], "c": bad });
        let columns = read(&manifest).unwrap().progress.columns;
        let bytes: Vec<_> = columns.into_iter().map(|column| column.bytes).collect();
        let c = bad.as_array().map(|_| Vec::new());
        assert_eq!(bytes, [Some(vec![1, 0, 0]), None, c], "{bad}");
    }
}

#[test]
fn nothing_in_the_old_folder_is_changed() {
    let folder = Folder::new();
    write(&folder, id(1), &old_http(id(1)));
    write(&folder, id(2), &old_http(id(1)));
    write(&folder, id(3), &json!({ "version": 6 }));
    write(&folder, id(4), &json!([7]));
    folder.write(&format!("downloads/{}/manifest.json", id(5)), "{");
    folder.write(&format!("downloads/{}/manifest.json.tmp", id(5)), "{");
    folder.write(&format!("downloads/{}/metadata.torrent", id(6)), "d4:infoe");
    std::fs::create_dir(folder.at(&format!("downloads/{}", id(7)))).unwrap();
    folder.write("downloads/other.txt", "x");
    let before = (folder.files(), times(&folder));

    let old = OldDownloads::new(folder.path());
    let found = old.load().unwrap();
    let results: Vec<_> = found
        .iter()
        .map(|found| match &found.manifest {
            Ok(_) => "read",
            Err(OldProblem::OtherVersion) => "other",
            Err(OldProblem::Damaged { .. }) => "damaged",
            Err(OldProblem::Unreadable { .. }) => "unreadable",
        })
        .collect();
    assert_eq!(
        results,
        [
            "read", "damaged", "other", "other", "damaged", "damaged", "damaged"
        ]
    );
    let source = |n, kind| old.read_source(id(n), kind).unwrap();
    assert_eq!(
        source(6, SourceFile::Torrent).as_deref(),
        Some(&b"d4:infoe"[..])
    );
    assert_eq!(source(6, SourceFile::Nzb), None);
    assert_eq!((folder.files(), times(&folder)), before);

    assert!(OldDownloads::new(&folder.at("none")).load().is_err());
    assert!(!folder.at("none").exists());
}

fn times(folder: &Folder) -> Vec<std::time::SystemTime> {
    let time = |name: &String| folder.at(name).metadata().unwrap().modified().unwrap();
    folder.names().iter().map(time).collect()
}
