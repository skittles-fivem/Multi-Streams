use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::identity::FileIdentity;
use multi_streams_types::ids::DownloadId;
use multi_streams_types::layout::plan_pieces;
use multi_streams_types::progress::{
    SavedBlocks, SavedColumn, restore_blocks, restore_pieces, save_blocks,
};
use multi_streams_types::state::{
    BlockStatus, Details, DownloadStatus, FileBlock, PieceStatus, StartSource, TorrentPiece,
};
use serde_json::{Value, json};

use super::{Folder, MIB, every_kind, http_manifest, id, net, odd_values, torrent_manifest};
use crate::secret::tests::FakeSecrets;
use crate::{
    Dpapi, FoundDownloads, Manifest, ProblemKind, Saved, SavedIdentity, SourceFile, Store,
};

fn file(id: DownloadId) -> String {
    format!("downloads/{id}/manifest.json")
}

fn save(folder: &Folder, manifest: &Manifest) {
    let saved = folder.store().downloads.save(manifest, 1, || Ok(()));
    assert_eq!(saved, Ok(Saved::Yes));
}

#[test]
fn only_what_has_changed_is_written_when_quitting_and_nothing_is_left_out() {
    let folder = Folder::new();
    let downloads = &folder.store().downloads;
    let on_disk = || folder.text(&file(id(1)));
    let mut manifest = http_manifest(id(1));
    downloads.save(&manifest, 1, || Ok(())).unwrap();
    let first = on_disk();
    // While it runs, a save is always written.
    manifest.saved_at += 1;
    downloads.save(&manifest, 2, || Ok(())).unwrap();
    let second = on_disk();
    assert_ne!(second, first);

    downloads.save_only_changes();
    manifest.saved_at += 1;
    let flush = || panic!("nothing to flush");
    assert_eq!(downloads.save(&manifest, 3, flush), Ok(Saved::Yes));
    assert_eq!(on_disk(), second);
    // An older state still doesn't come after it.
    assert_eq!(downloads.save(&manifest, 3, || Ok(())), Ok(Saved::Outdated));

    // Whatever changes is written, and most of all what is sealed or only a count.
    let mut changes: Vec<Manifest> = Vec::new();
    let mut change = |how: &dyn Fn(&mut Manifest)| {
        let mut changed = changes.last().unwrap_or(&manifest).clone();
        how(&mut changed);
        changes.push(changed);
    };
    change(&|manifest| manifest.info.url += "&more=1");
    change(&|manifest| manifest.request.url += "&more=2");
    change(&|manifest| manifest.info.bytes_downloaded += 1);
    change(&|manifest| manifest.progress = SavedBlocks::default());
    change(&|manifest| manifest.partial_path.push("x"));
    change(&|manifest| {
        if let StartSource::Http(source) = &mut manifest.request.source {
            source.browser = None;
        }
    });
    for (revision, changed) in (4..).zip(&changes) {
        let before = on_disk();
        let flushed = std::cell::Cell::new(false);
        let saved = downloads.save(changed, revision, || {
            flushed.set(true);
            Ok(())
        });
        assert_eq!(saved, Ok(Saved::Yes));
        assert!(flushed.get());
        assert_ne!(on_disk(), before, "change {revision}");
    }
    // One that failed isn't taken for one that is there.
    manifest.saved_at += 1;
    let refused = || Err(Error::other("the disk"));
    assert!(downloads.save(&manifest, 20, refused).is_err());
    let before = on_disk();
    downloads.save(&manifest, 21, || Ok(())).unwrap();
    assert_ne!(on_disk(), before);
}

fn load(folder: &Folder) -> FoundDownloads {
    folder.store().downloads.load().unwrap()
}

/// The manifest for `id`, as `json` has it, read at a launch.
fn read(json: &Value, id: DownloadId) -> Result<Manifest, ProblemKind> {
    let folder = Folder::new();
    folder.write(&file(id), json.to_string());
    let mut found = load(&folder);
    match found.manifests.pop() {
        Some(manifest) => Ok(manifest),
        None => Err(found.problems.pop().unwrap().kind),
    }
}

fn saved_json(manifest: &Manifest) -> Value {
    let folder = Folder::new();
    save(&folder, manifest);
    folder.json(&file(manifest.info.id))
}

fn restored(manifest: &Manifest) -> Option<Vec<FileBlock>> {
    restore_blocks(manifest.plan(), &manifest.progress)
}

// --- e2e/savedProgress.spec.ts: what is read back ---

#[test]
fn what_is_saved_comes_back_progress_attribution_and_which_blocks_are_done() {
    let read = read(&saved_json(&http_manifest(id(1))), id(1)).unwrap();
    let restored = restored(&read).unwrap();
    let rows: Vec<_> = restored
        .iter()
        .map(|b| (b.status, b.downloaded()))
        .collect();
    assert_eq!(
        rows,
        [
            (BlockStatus::Completed, 4 * MIB),
            (BlockStatus::Pending, 1000),
            (BlockStatus::Pending, 0)
        ]
    );
    // In the order the networks first delivered.
    let shares: Vec<_> = restored[0].progress.shares().collect();
    assert_eq!(shares, [(&net("Wi-Fi"), 3 * MIB), (&net("Ethernet"), MIB)]);
}

#[test]
fn a_finished_file_of_unknown_size_comes_back_finished() {
    for complete in [true, false] {
        let mut manifest = http_manifest(id(1));
        manifest.info.total_bytes = 0;
        manifest.units = 1;
        let Details::Http(details) = &mut manifest.details else {
            unreachable!()
        };
        details.block_size = 0;
        manifest.progress = SavedBlocks {
            columns: vec![SavedColumn {
                network: net("wifi"),
                bytes: Some(vec![5000]),
            }],
            complete,
        };
        let blocks = restored(&read(&saved_json(&manifest), id(1)).unwrap()).unwrap();
        assert_eq!(blocks[0].is_completed(), complete);
        assert_eq!(blocks[0].downloaded(), 5000);
    }
}

#[test]
fn a_plan_that_doesnt_add_up_is_refused_before_anything_is_allocated_for_it() {
    let good = saved_json(&http_manifest(id(1)));
    // Negative, a fraction, NaN as JSON has it, text, too large to count to.
    let bad = [
        json!(-1),
        json!(1.5),
        json!(f64::NAN),
        json!("4194304"),
        json!(1u64 << 53),
        json!([3]),
    ];
    for at in ["/units", "/state/blockSizeBytes", "/state/totalBytes"] {
        for bad in &bad {
            let mut json = good.clone();
            *json.pointer_mut(at).unwrap() = bad.clone();
            let refused = read(&json, id(1)).unwrap_err();
            let ProblemKind::SetAside { reason, .. } = refused else {
                panic!("{at} = {bad}: {refused:?}");
            };
            assert_eq!(reason, "its plan is not in whole numbers", "{at} = {bad}");
        }
        let (parent, key) = at.rsplit_once('/').unwrap();
        let mut json = good.clone();
        let parent = json.pointer_mut(parent).unwrap();
        parent.as_object_mut().unwrap().remove(key);
        assert!(read(&json, id(1)).is_err(), "no {at}");
    }
    // Whole numbers that don't add up get this far, and are refused when laid out. A block size
    // of 1 byte would be ten million blocks; the saved count says 3.
    for (at, number) in [
        ("/state/blockSizeBytes", 0),
        ("/state/blockSizeBytes", 1),
        ("/units", 4),
        ("/units", 1_000_000_000_000_000_u64),
    ] {
        let mut json = good.clone();
        *json.pointer_mut(at).unwrap() = json!(number);
        assert_eq!(
            restored(&read(&json, id(1)).unwrap()),
            None,
            "{at} = {number}"
        );
    }
    // 3.0 is 3.
    let mut json = good;
    json["units"] = json!(3.0);
    assert!(restored(&read(&json, id(1)).unwrap()).is_some());
}

#[test]
fn progress_that_doesnt_fit_the_plan_is_dropped_and_the_blocks_start_over() {
    let good = saved_json(&http_manifest(id(1)));
    let column = |bytes: Value| json!([{ "network": "wifi", "bytes": bytes }]);
    let unreadable = [
        column(json!([0.5, 0, 0])),
        column(json!([-1, 0, 0])),
        column(json!([f64::NAN, 0, 0])),
        column(json!(["1", 0, 0])),
        column(json!([1u64 << 53, 0, 0])),
        column(json!("lots")),
        json!([{ "network": "wifi" }]),
        json!([{ "bytes": [1, 0, 0] }]),
        json!([5]),
    ];
    for progress in unreadable {
        let mut json = good.clone();
        json["progress"] = progress.clone();
        let manifest = read(&json, id(1)).unwrap();
        // Kept without its bytes, not left out.
        assert_eq!(manifest.progress.columns.len(), 1, "{progress}");
        assert_eq!(manifest.progress.columns[0].bytes, None, "{progress}");
        starts_over(&manifest);

        // Nor do another network's bytes pass for all there was.
        json["progress"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "network": "ethernet", "bytes": [5, 0, 0] }));
        starts_over(&read(&json, id(1)).unwrap());
    }
    for progress in [
        column(json!([1, 2])),
        column(json!([5 * MIB, 0, 0])),
        json!([
            { "network": "wifi", "bytes": [3 * MIB, 0, 0] },
            { "network": "ethernet", "bytes": [2 * MIB, 0, 0] },
        ]),
        json!({ "wifi": [MIB, 0, 0] }),
        json!(null),
    ] {
        let mut json = good.clone();
        json["progress"] = progress;
        starts_over(&read(&json, id(1)).unwrap());
    }
}

fn starts_over(manifest: &Manifest) {
    let blocks = restored(manifest).unwrap();
    assert_eq!(blocks.len(), 3);
    assert!(
        blocks
            .iter()
            .all(|block| { block.status == BlockStatus::Pending && block.downloaded() == 0 })
    );
}

#[test]
fn torrent_checkpoints_restore_verified_bytes_never_provisional_bytes() {
    let mut pieces: Vec<TorrentPiece> = plan_pieces(250, 100).unwrap();
    pieces[0].progress.credit(&net("wifi"), 100);
    pieces[0].status = PieceStatus::Completed;
    pieces[1].status = PieceStatus::Downloading {
        unverified_bytes: 75,
    };
    let mut manifest = torrent_manifest(id(2));
    manifest.info.total_bytes = 250;
    let Details::Torrent(details) = &mut manifest.details else {
        unreachable!()
    };
    details.piece_length = 100;
    manifest.progress = save_blocks(&pieces);
    let read = read(&saved_json(&manifest), id(2)).unwrap();
    let restored = restore_pieces(read.plan(), &read.progress).unwrap();
    let rows: Vec<_> = restored
        .iter()
        .map(|p| (p.status, p.downloaded()))
        .collect();
    assert_eq!(
        rows,
        [
            (PieceStatus::Completed, 100),
            (PieceStatus::Pending, 0),
            (PieceStatus::Pending, 0)
        ]
    );
}

// --- e2e/recovery.spec.ts ---

#[test]
fn a_corrupt_manifest_does_not_stop_the_app_from_starting() {
    let folder = Folder::new();
    let good = http_manifest(id(1));
    save(&folder, &good);
    folder.write(&file(id(2)), "not json {");
    folder.write(&format!("downloads/{}/metadata.nzb", id(2)), "the NZB");
    folder.write("downloads/notes.txt", "not a download");
    folder.write("downloads/not-an-id/manifest.json", "{}");
    let store = folder.store();
    let found = store.downloads.load().unwrap();
    assert_eq!(found.manifests, [good]);
    assert_eq!(found.problems.len(), 1);
    assert!(matches!(
        found.problems[0].kind,
        ProblemKind::SetAside { .. }
    ));
    // All of it is kept, out of the way: the next launch doesn't meet it again.
    let aside = format!("damaged-downloads/{}", id(2));
    assert_eq!(folder.text(&format!("{aside}/manifest.json")), "not json {");
    assert_eq!(folder.text(&format!("{aside}/metadata.nzb")), "the NZB");
    assert!(load(&folder).problems.is_empty());
    assert!(folder.at("downloads/not-an-id/manifest.json").exists());

    // The same again gets a name of its own.
    folder.write(&file(id(2)), "[]");
    load(&folder);
    assert_eq!(folder.text(&format!("{aside}-2/manifest.json")), "[]");
    assert_eq!(folder.text(&format!("{aside}/manifest.json")), "not json {");
}

#[test]
fn downloads_of_another_format_are_set_aside_and_no_file_they_name_is_deleted() {
    let folder = Folder::new();
    folder.write("dest/old-movie.mkv", "");
    folder.write("dest/other.iso.multi", "partial data");
    for (n, version) in (1..).zip([json!(2), json!(7), json!(null), json!("8"), json!(8.5e-1)]) {
        folder.write(
            &file(id(n)),
            json!({
                "version": version,
                "partialPath": folder.at("dest/other.iso.multi"),
                "state": { "id": id(n).to_string(), "status": "paused",
                    "destinationPath": folder.at("dest/old-movie.mkv") },
            })
            .to_string(),
        );
    }
    // Copied by hand, say.
    folder.write(&file(id(6)), saved_json(&http_manifest(id(1))).to_string());
    let found = load(&folder);
    assert!(found.manifests.is_empty());
    assert_eq!(found.problems.len(), 6);
    for problem in &found.problems {
        assert!(matches!(problem.kind, ProblemKind::SetAside { .. }));
    }
    assert_eq!(folder.text("dest/old-movie.mkv"), "");
    assert_eq!(folder.text("dest/other.iso.multi"), "partial data");
}

// --- new ---

#[test]
fn every_kind_of_download_comes_back_whole() {
    let folder = Folder::new();
    let manifests = every_kind();
    for manifest in &manifests {
        save(&folder, manifest);
    }
    let mut found = load(&folder).manifests;
    found.sort_by_key(|manifest| manifest.details.kind());
    assert_eq!(found, manifests);
}

#[test]
fn every_status_and_kind_of_error_comes_back() {
    let error = |kind| DownloadStatus::Failed {
        error: Error::new(kind, "raw detail"),
        resumable: false,
    };
    for status in [
        DownloadStatus::Queued {
            place: -5,
            since: 6,
        },
        DownloadStatus::Downloading,
        DownloadStatus::Paused { since: 7 },
        DownloadStatus::Cancelled,
        error(ErrorKind::DiskFull),
        error(ErrorKind::RemoteChanged),
        error(ErrorKind::Other),
        error(ErrorKind::LinkRefused { status: 403 }),
        error(ErrorKind::HttpStatus { status: 503 }),
        DownloadStatus::Failed {
            error: Error::from_disk(&std::io::Error::from_raw_os_error(112)),
            resumable: true,
        },
    ] {
        let mut manifest = http_manifest(id(1));
        manifest.info.failed_at = matches!(status, DownloadStatus::Failed { .. }).then_some(8);
        manifest.info.status = status;
        assert_eq!(read(&saved_json(&manifest), id(1)), Ok(manifest));
    }
    // A kind this version doesn't know keeps its text.
    let mut json = saved_json(&http_manifest(id(1)));
    json["state"]["status"] = json!("error");
    json["state"]["error"] = json!({ "kind": "new", "detail": "ENOSPC: full" });
    let DownloadStatus::Failed { error, resumable } = read(&json, id(1)).unwrap().info.status
    else {
        panic!()
    };
    assert_eq!((error.kind(), resumable), (ErrorKind::DiskFull, true));
}

#[test]
fn a_manifest_newer_than_we_know_is_kept_and_reported_never_deleted() {
    let folder = Folder::new();
    for (n, version) in (1..).zip([json!(10), json!(9.5), json!(1e300)]) {
        let json = json!({ "version": version, "state": "unlike anything here" });
        folder.write(&file(id(n)), json.to_string());
        folder.write(&format!("{}.tmp", file(id(n))), "its own");
    }
    let before = folder.files();
    let store = folder.store();
    let found = store.downloads.load().unwrap();
    assert!(found.manifests.is_empty());
    let versions: Vec<_> = found.problems.iter().map(|p| p.kind.clone()).collect();
    assert_eq!(versions[0], ProblemKind::Newer { version: 10 });
    assert!(
        versions
            .iter()
            .all(|kind| matches!(kind, ProblemKind::Newer { .. }))
    );
    // Nor is it saved over.
    let saved = store.downloads.save(&http_manifest(id(1)), 1, || Ok(()));
    assert_eq!(saved, Ok(Saved::Outdated));
    assert_eq!(folder.files(), before);
}

#[test]
fn a_manifest_that_cannot_be_read_is_left_for_a_later_launch() {
    let folder = Folder::new();
    let manifest = http_manifest(id(1));
    save(&folder, &manifest);
    let before = folder.files();
    let lock = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(folder.at(&file(id(1))))
        .unwrap();
    let found = load(&folder);
    assert!(found.manifests.is_empty());
    assert!(matches!(
        found.problems[0].kind,
        ProblemKind::Unreadable { .. }
    ));
    drop(lock);
    assert_eq!(folder.files(), before);
    assert_eq!(load(&folder).manifests, [manifest]);
}

#[test]
fn a_sign_in_is_never_in_the_clear_and_a_finished_download_keeps_none() {
    let folder = Folder::new();
    let open = || {
        Store::new(folder.path(), Arc::new(Dpapi))
            .unwrap()
            .downloads
    };
    let browser_of = |manifest: &Manifest| match &manifest.request.source {
        StartSource::Http(http) => http.browser.clone(),
        _ => None,
    };
    let mut manifest = http_manifest(id(1));
    open().save(&manifest, 1, || Ok(())).unwrap();
    let text = folder.text(&file(id(1)));
    assert!(!text.contains("cookie-secret") && !text.contains("session"));
    let found = open().load().unwrap();
    assert_eq!(browser_of(&found.manifests[0]), browser_of(&manifest));
    let shown = format!("{found:?}");
    assert!(
        !shown.contains("cookie-secret") && !shown.contains("key=1"),
        "{shown}"
    );

    // One that can't be opened, or was tampered with, is left out; the download goes on.
    let mut json = folder.json(&file(id(1)));
    for sealed in [json!("djEwAAAA"), json!("fake:}{"), json!(5)] {
        json["browser"] = sealed;
        assert_eq!(browser_of(&read(&json, id(1)).unwrap()), None);
    }

    manifest.info.status = DownloadStatus::Completed { at: 1 };
    open().save(&manifest, 1, || Ok(())).unwrap();
    assert_eq!(folder.json(&file(id(1))).get("browser"), None);

    // If it can't be sealed the download is still saved.
    let secrets = Arc::new(FakeSecrets::default());
    secrets.works.store(false, Ordering::Relaxed);
    let downloads = folder.store_with(&secrets).downloads;
    downloads.save(&http_manifest(id(1)), 1, || Ok(())).unwrap();
    assert_eq!(folder.json(&file(id(1))).get("browser"), None);
    assert!(!folder.text(&file(id(1))).contains("cookie-secret"));
}

#[test]
fn what_is_secret_in_a_link_is_never_in_the_clear() {
    let folder = Folder::new();
    let secrets = Arc::new(FakeSecrets::default());
    let open = || folder.store_with(&secrets).downloads;
    let mut manifest = http_manifest(id(1));
    manifest.info.url = "https://me:hunter2@cdn.test/f.zip?X-Signature=SIGNED".into();
    manifest.request.url.clone_from(&manifest.info.url);
    let first = Some("https://me:hunter2@h.test/get?token=TOKEN".to_owned());
    if let StartSource::Http(http) = &mut manifest.request.source {
        http.requested_url.clone_from(&first);
    }
    if let Details::Http(http) = &mut manifest.details {
        http.requested_url = first;
    }
    open().save(&manifest, 1, || Ok(())).unwrap();
    let text = folder.text(&file(id(1)));
    for secret in ["hunter2", "SIGNED", "TOKEN"] {
        assert!(!text.contains(secret), "{text}");
    }
    assert!(text.contains("https://cdn.test/f.zip"));
    let found = open().load().unwrap();
    assert!(found.manifests[0] == manifest);

    // Elsewhere, or for somebody else, it can't be opened. The download says so, and keeps the rest.
    secrets.works.store(false, Ordering::Relaxed);
    let found = open().load().unwrap();
    let cut = &found.manifests[0];
    assert_eq!(cut.request.url, "https://cdn.test/f.zip");
    assert_eq!(cut.progress, manifest.progress);
    let DownloadStatus::Failed { error, resumable } = &cut.info.status else {
        panic!("{:?}", cut.info.status);
    };
    assert!(resumable);
    assert_eq!(error.kind(), ErrorKind::InvalidLink);

    // Nor is it written in the clear when it can't be sealed.
    open().save(&manifest, 2, || Ok(())).unwrap();
    assert!(!folder.text(&file(id(1))).contains("hunter2"));
    secrets.works.store(true, Ordering::Relaxed);
    let found = open().load().unwrap();
    let status = &found.manifests[0].info.status;
    assert!(
        matches!(status, DownloadStatus::Failed { .. }),
        "{status:?}"
    );
}

#[test]
fn whatever_a_manifest_holds_reading_it_never_fails_the_launch() {
    fn paths(value: &Value, at: &str, into: &mut Vec<String>) {
        if let Value::Object(object) = value {
            for (key, value) in object {
                let at = format!("{at}/{}", key.replace('~', "~0").replace('/', "~1"));
                into.push(at.clone());
                paths(value, &at, into);
            }
        }
    }
    for manifest in every_kind() {
        // One each: what the last was left as would be found too.
        let folder = Folder::new();
        let id = manifest.info.id;
        let good = saved_json(&manifest);
        let mut places = Vec::new();
        paths(&good, "", &mut places);
        assert!(places.len() > 30);
        for place in places {
            for odd in odd_values() {
                let mut json = good.clone();
                *json.pointer_mut(&place).unwrap() = odd.clone();
                folder.write(&file(id), json.to_string());
                let found = load(&folder);
                // Read, or reported: never lost without a word.
                assert_eq!(
                    found.manifests.len() + found.problems.len(),
                    1,
                    "{place} = {odd}"
                );
                for manifest in found.manifests {
                    let _ = restored(&manifest);
                    // And what was read can be saved again as it is.
                    assert_eq!(read(&saved_json(&manifest), id).as_ref(), Ok(&manifest));
                }
            }
        }
        std::fs::remove_dir_all(folder.at("damaged-downloads")).unwrap();
    }
}

#[test]
fn an_older_state_never_replaces_a_newer_one() {
    let folder = Folder::new();
    let downloads = folder.store().downloads;
    let mut manifest = http_manifest(id(1));
    let mut save = |saved_at, revision| {
        manifest.saved_at = saved_at;
        downloads.save(&manifest, revision, || Ok(())).unwrap()
    };
    assert_eq!(save(20, 2), Saved::Yes);
    assert_eq!(save(10, 1), Saved::Outdated);
    assert_eq!(save(21, 2), Saved::Outdated);
    assert_eq!(load(&folder).manifests[0].saved_at, 20);
    assert_eq!(save(30, 3), Saved::Yes);
    assert_eq!(load(&folder).manifests[0].saved_at, 30);
}

#[test]
fn the_partial_file_is_flushed_before_anything_is_written() {
    let folder = Folder::new();
    let downloads = folder.store().downloads;
    let mut manifest = http_manifest(id(1));
    downloads.save(&manifest, 1, || Ok(())).unwrap();
    let before = folder.files();
    manifest.saved_at += 1;
    let full = Error::new(ErrorKind::DiskFull, "full");
    let saved = downloads.save(&manifest, 2, || {
        assert_eq!(folder.files(), before);
        Err(full.clone())
    });
    assert_eq!(saved, Err(full));
    assert_eq!(folder.files(), before);
    // And the same state can be tried again.
    assert_eq!(downloads.save(&manifest, 2, || Ok(())), Ok(Saved::Yes));
}

#[test]
fn once_a_download_is_removed_no_save_brings_it_back() {
    let folder = Folder::new();
    let downloads = folder.store().downloads;
    let manifest = torrent_manifest(id(2));
    let torrent = SourceFile::Torrent;
    downloads.save_source(id(2), torrent, b"d4:infoe").unwrap();
    downloads.save(&manifest, 1, || Ok(())).unwrap();
    let kept = downloads.read_source(id(2), torrent).unwrap();
    assert_eq!(kept.as_deref(), Some(&b"d4:infoe"[..]));
    assert_eq!(downloads.read_source(id(2), SourceFile::Nzb), Ok(None));

    downloads.remove(id(2)).unwrap();
    assert_eq!(downloads.save(&manifest, 2, || Ok(())), Ok(Saved::Outdated));
    downloads.save_source(id(2), torrent, b"x").unwrap();
    assert!(!folder.at(&format!("downloads/{}", id(2))).exists());
    // One that was never saved, or is gone already.
    assert_eq!(downloads.remove(id(2)), Ok(()));
    assert_eq!(downloads.remove(id(9)), Ok(()));
}

#[test]
fn a_removal_that_fails_leaves_the_download_saved() {
    let folder = Folder::new();
    let downloads = folder.store().downloads;
    let mut manifest = http_manifest(id(1));
    downloads.save(&manifest, 1, || Ok(())).unwrap();
    let lock = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(folder.at(&file(id(1))))
        .unwrap();
    assert!(downloads.remove(id(1)).is_err());
    assert_eq!(load(&folder).manifests.len(), 1);
    drop(lock);
    manifest.info.status = DownloadStatus::Failed {
        error: Error::other("could not be removed"),
        resumable: false,
    };
    assert_eq!(downloads.save(&manifest, 2, || Ok(())), Ok(Saved::Yes));
    downloads.remove(id(1)).unwrap();
    assert!(load(&folder).manifests.is_empty());
}

#[test]
fn a_download_found_unusable_later_is_set_aside_too() {
    let folder = Folder::new();
    let downloads = folder.store().downloads;
    downloads.save(&http_manifest(id(1)), 1, || Ok(())).unwrap();
    let to = downloads.set_aside(id(1)).unwrap();
    assert!(to.join("manifest.json").exists());
    let saved = downloads.save(&http_manifest(id(1)), 2, || Ok(()));
    assert_eq!(saved, Ok(Saved::Outdated));
    assert!(load(&folder).manifests.is_empty());
}

#[test]
fn what_cannot_be_restored_is_not_saved() {
    let folder = Folder::new();
    let downloads = folder.store().downloads;
    let mut manifest = http_manifest(id(1));
    manifest.info.total_bytes = 1 << 53;
    assert!(downloads.save(&manifest, 1, || Ok(())).is_err());
    let mut manifest = http_manifest(id(1));
    manifest.request.source = torrent_manifest(id(1)).request.source;
    assert!(downloads.save(&manifest, 1, || Ok(())).is_err());
    assert!(folder.names().is_empty());
}

#[test]
fn a_folder_without_a_manifest_is_kept_if_it_holds_anything() {
    let folder = Folder::new();
    folder.write(&format!("downloads/{}/metadata.torrent", id(1)), "d4:infoe");
    // A first save that never finished.
    folder.write(&format!("{}.tmp", file(id(2))), "{\"ver");
    std::fs::create_dir(folder.at(&format!("downloads/{}", id(3)))).unwrap();
    let found = load(&folder);
    assert_eq!(found.problems.len(), 1);
    assert_eq!(
        folder.names(),
        [format!("damaged-downloads/{}/metadata.torrent", id(1))]
    );
    assert_eq!(folder.at("downloads").read_dir().unwrap().count(), 0);
}

#[test]
fn a_file_is_known_by_its_identity() {
    let on_disk = FileIdentity::new;
    let exact = SavedIdentity::Exact(on_disk(5, 6));
    assert!(exact.matches(&on_disk(5, 6)));
    assert!(!exact.matches(&on_disk(5, 7)) && !exact.matches(&on_disk(4, 6)));
    // The original's runtime rounded both.
    let file = (1_u128 << 60) + 1;
    let volume = 0xabcd_0000_1234;
    let rounded = SavedIdentity::Rounded {
        dev: f64::from(0x1234),
        ino: file as f64,
    };
    assert!(rounded.matches(&on_disk(volume, file)));
    assert!(!rounded.matches(&on_disk(volume, 1 << 59)));
    assert!(!rounded.matches(&on_disk(volume + 1, file)));

    let mut json = saved_json(&http_manifest(id(1)));
    for bad in [
        json!({ "volume": "-1", "file": "6" }),
        json!({ "volume": "5" }),
        json!(5),
    ] {
        json["publicationIdentity"] = bad;
        let publication = read(&json, id(1)).unwrap().publication.unwrap();
        assert_eq!(publication.identity, None);
        assert_eq!(publication.path, PathBuf::from(r"C:\Downloads\file ☃.zip"));
    }
}

#[test]
fn an_upload_is_never_taken_for_a_download() {
    let mut manifest = http_manifest(id(1));
    let mut json = saved_json(&manifest);
    // Nothing about it is written, for what else reads these files.
    assert_eq!(json["state"].get("direction"), None);
    json["state"]["direction"] = json!("download");
    assert_eq!(read(&json, id(1)), Ok(manifest.clone()));
    for direction in [json!("upload"), json!("sideways"), json!(null)] {
        json["state"]["direction"] = direction;
        assert!(read(&json, id(1)).is_err());
    }

    manifest.info.direction = multi_streams_types::protocol::Direction::Upload;
    let folder = Folder::new();
    let downloads = folder.store().downloads;
    let error = downloads.save(&manifest, 1, || Ok(())).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidRequest);
    assert!(folder.files().is_empty(), "{:?}", folder.files());
}
