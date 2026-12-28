//! Records of uploads: what comes back, what is refused, and what a crash leaves.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::identity::FileIdentity;
use multi_streams_types::ids::ServerId;
use multi_streams_types::protocol::Direction;
use multi_streams_types::remote::{
    FilesAtOnce, Greeting, RemoteName, RemotePath, ServerAddress, ServerSoftware,
};
use multi_streams_types::state::{Details, DownloadStatus, FinishedDownload};
use multi_streams_types::upload::{
    Checked, DataPorts, FileState, FileUpload, FolderProgress, IfExists, LeftOut, Leftover,
    PlannedFile, Question, QuestionId, QuestionKind, ResumePoint, SourceFile, UploadDetails,
    UploadPlan, UploadStep, WaitReason, Waiting,
};
use serde_json::{Value, json};

use super::crash::{End, Failing, old_or_new, stop_everywhere};
use super::{Folder, MIB, http_manifest, id, info, odd_values};
use crate::secret::tests::FakeSecrets;
use crate::{FoundUpload, ProblemKind, Saved, Store, UploadRecord, plan_of_one};

fn name(name: impl Into<Vec<u8>>) -> RemoteName {
    RemoteName::new(name).unwrap()
}

fn path(path: impl AsRef<[u8]>) -> RemotePath {
    RemotePath::parse(path).unwrap()
}

fn source(n: u8, size: u64) -> SourceFile {
    SourceFile {
        path: format!(r"C:\Mine\ü {n}.pkg").into(),
        identity: FileIdentity::new(u64::MAX, u128::MAX - u128::from(n)),
        size,
        // More than a JSON number keeps.
        modified: 133_799_999_999_999_999,
        changed: (n != 2).then_some(i64::MAX),
    }
}

/// One that was interrupted, with everything set that can be.
fn file(index: u32, n: u8) -> FileUpload {
    // Not UTF-8: a server may have such a folder.
    let mut file = FileUpload::new(
        index,
        source(n, 10 * MIB),
        path(b"/data/\xff\xfe"),
        name(format!("ü {n}.pkg")),
        IfExists::KeepBoth,
    );
    file.partial_name = file.final_name.partial("4k2q9x7b");
    file.sent_mark = 8 * MIB;
    file.confirmed = 5 * MIB;
    file.compared_to = 3 * MIB;
    file.rewriting = true;
    file.suspect_from = Some(MIB);
    file.restart_seen = true;
    file.resume_points = vec![ResumePoint {
        from: 2 * MIB,
        old_writer_up_to: 4 * MIB,
        checked: true,
    }];
    file.old_writer = Some(DataPorts {
        local: 50_000,
        remote: 2_345,
    });
    file
}

fn record(n: u8, files: Vec<FileUpload>, folder: Option<FolderProgress>) -> UploadRecord {
    let address = ServerAddress {
        user: "me".into(),
        ..ServerAddress::ftp("127.0.0.1", 2121)
    };
    let details = UploadDetails {
        server: Some(ServerId::from_random_bytes([1; 16])),
        folder: path("/data"),
        name: name("ü.pkg"),
        if_exists: IfExists::Ask,
        check_whole: true,
        greeting: Some(Greeting {
            software: ServerSoftware::EtaHen,
            version: Some("2.5B".into()),
            pid: Some(55),
        }),
        progress: folder,
        files,
        question: None,
        waiting: None,
        address,
    };
    let mut info = info(id(n), DownloadStatus::Paused { since: 5 });
    info.direction = Direction::Upload;
    info.destination_path = None;
    info.url = details.address.link(&path("/data/x"));
    info.total_bytes = 10 * MIB;
    info.bytes_downloaded = details.confirmed();
    info.networks.truncate(2);
    info.networks[0].bytes_downloaded = info.bytes_downloaded - 1;
    info.networks[1].bytes_downloaded = 1;
    UploadRecord {
        saved_at: 1_766_800_005_000,
        info,
        details,
    }
}

fn one(n: u8) -> UploadRecord {
    record(n, vec![file(0, n)], None)
}

/// Of four files: the third is being sent.
fn folder_of_four(n: u8) -> (UploadRecord, UploadPlan) {
    let planned = |n: u8, state| PlannedFile {
        source: source(n, 10 * MIB),
        folder: path(b"/data/\xff\xfe"),
        name: name(format!("ü {n}.pkg")),
        state,
    };
    let mut done = file(0, 1);
    done.old_writer = None;
    let done = FileState::Done {
        name: name("another.pkg"),
        result: done.result_with(Checked::WholeFile),
    };
    let plan = UploadPlan {
        folders: vec![path("/data/a"), path(b"/data/\xff\xfe")],
        files: vec![
            planned(1, done),
            planned(2, FileState::Unfinished),
            planned(3, FileState::Unfinished),
            planned(4, FileState::Unfinished),
        ],
        left_out: vec![LeftOut {
            path: r"C:\Mine\link".into(),
            why: "It is a link".into(),
        }],
    };
    let progress = FolderProgress {
        source: r"C:\Mine".into(),
        files_at_once: FilesAtOnce::fixed(4).unwrap(),
        total: 4,
        done: 1,
        done_bytes: 10 * MIB,
        is_ours: true,
        ..FolderProgress::default()
    };
    let mut record = record(n, vec![file(2, 3)], Some(progress));
    record.info.total_bytes = 40 * MIB;
    (record, plan)
}

fn load(folder: &Folder) -> Vec<FoundUpload> {
    let found = folder.store().downloads.load().unwrap();
    assert_eq!(found.problems, []);
    assert!(found.manifests.is_empty());
    found.uploads
}

fn save_folder(store: &Store, record: &UploadRecord, plan: &UploadPlan) {
    let downloads = &store.downloads;
    downloads.save_plan(record.info.id, plan).unwrap();
    let states: Vec<_> = (0..)
        .zip(plan.files.iter().map(|file| file.state.clone()))
        .filter(|(_, state)| *state != FileState::Unfinished)
        .collect();
    downloads.save_states(record.info.id, &states).unwrap();
    assert_eq!(downloads.save_upload(record, 1), Ok(Saved::Yes));
}

fn questions() -> Vec<QuestionKind> {
    vec![
        QuestionKind::LogIn { refused: true },
        QuestionKind::NameTaken {
            name: name(b"\xff.pkg"),
            is_folder: false,
            size: Some(7),
            modified: Some(-8),
        },
        QuestionKind::NameTaken {
            name: name("a"),
            is_folder: true,
            size: None,
            modified: None,
        },
        QuestionKind::FolderTaken { name: name("a") },
        QuestionKind::SourceChanged,
        QuestionKind::PartMissing,
        QuestionKind::PartChanged,
        QuestionKind::CannotResume,
        QuestionKind::CannotReadBack,
        QuestionKind::KeepsChanging,
        QuestionKind::RenameRefused {
            partial: name(".a.12345678.multi-part"),
            error: Error::new(ErrorKind::RemoteDenied, "no"),
        },
        QuestionKind::DamagedLater,
    ]
}

#[test]
fn an_upload_comes_back_as_it_was_saved() {
    let folder = Folder::new();
    let store = folder.store();
    let mut records = vec![one(1)];
    for (n, kind) in (10..).zip(questions()) {
        let mut asking = one(n);
        let question = Question {
            id: QuestionId(9),
            file: Some(0),
            kind,
        };
        asking.details.question = Some(question);
        records.push(asking);
    }
    let reasons = [
        WaitReason::Server(Error::new(ErrorKind::ConnectionTimedOut, "late")),
        WaitReason::SourceMissing(r"C:\Mine\a".into()),
        WaitReason::SourceInUse(r"C:\Mine\a".into()),
    ];
    for (n, reason) in (30..).zip(reasons) {
        let mut waiting = one(n);
        waiting.info.status = DownloadStatus::Queued { place: 3, since: 4 };
        waiting.details.waiting = Some(Waiting { reason, since: 44 });
        records.push(waiting);
    }
    for record in &records {
        assert_eq!(store.downloads.save_upload(record, 1), Ok(Saved::Yes));
    }
    let found = load(&folder);
    let plan = |record: &UploadRecord| plan_of_one(&record.details.files[0]);
    let expected = records.iter().map(|record| FoundUpload {
        record: record.clone(),
        plan: plan(record),
        plan_is_unsaved: false,
        stopped: None,
    });
    assert_eq!(found, expected.collect::<Vec<_>>());

    // The version before leaves it alone, and one of a download is still of that one.
    let file = |n| format!("downloads/{}/manifest.json", id(n));
    let json = folder.json(&file(1));
    assert_eq!(json["version"], 9);
    assert_eq!(json["state"].get("destinationPath"), None);
    let kept = json.to_string();
    for never in [
        "partialPath",
        "publicationPath",
        "partialIdentity",
        "assword",
    ] {
        assert!(!kept.contains(never), "{never}");
    }
    store
        .downloads
        .save(&http_manifest(id(5)), 1, || Ok(()))
        .unwrap();
    assert_eq!(folder.json(&file(5))["version"], 8);
}

#[test]
fn a_folder_comes_back_with_where_each_file_stands() {
    let folder = Folder::new();
    let (record, plan) = folder_of_four(1);
    save_folder(&folder.store(), &record, &plan);
    let found = load(&folder);
    let expected = FoundUpload {
        record,
        plan,
        plan_is_unsaved: false,
        stopped: None,
    };
    assert_eq!(found, [expected]);
}

#[test]
fn one_that_was_being_stopped_comes_back_as_that() {
    let folder = Folder::new();
    let downloads = &folder.store().downloads;
    let stopped = || load(&folder)[0].stopped;
    downloads.save_upload(&one(1), 1).unwrap();
    assert_eq!(stopped(), None);
    for leftover in [Leftover::Delete, Leftover::Keep] {
        downloads.save_stopped(id(1), leftover).unwrap();
        assert_eq!(stopped(), Some(leftover));
    }
    downloads.clear_stopped(id(1)).unwrap();
    downloads.clear_stopped(id(1)).unwrap();
    assert_eq!(stopped(), None);
    // It goes with the rest.
    downloads.save_stopped(id(1), Leftover::Keep).unwrap();
    downloads.remove(id(1)).unwrap();
    assert_eq!(load(&folder), []);
    assert!(!folder.path().join(format!("downloads/{}", id(1))).exists());
}

/// A file can change between being chosen and its turn. The record knows what was sent.
#[test]
fn a_file_that_changed_before_its_turn_is_in_the_list_as_it_was_sent() {
    let folder = Folder::new();
    let (mut record, mut plan) = folder_of_four(1);
    let larger = record.details.files[0].source.size + MIB;
    record.details.files[0].source.size = larger;
    save_folder(&folder.store(), &record, &plan);
    let found = &load(&folder)[0];
    let index = record.details.files[0].index as usize;
    assert!(found.plan_is_unsaved);
    assert_eq!(found.plan.files[index].source.size, larger);
    let all = plan.files.iter().map(|file| file.source.size).sum::<u64>() + MIB;
    let progress = found.record.details.progress.as_ref().unwrap();
    assert_eq!((progress.total, found.record.info.total_bytes), (4, all));
    plan.files[index].source.size = larger;
    save_folder(&folder.store(), &record, &plan);
    assert!(!load(&folder)[0].plan_is_unsaved);
}

/// The list is saved first, so a crash can leave the record behind it.
#[test]
fn the_record_says_what_goes_on_and_the_list_what_ended() {
    let folder = Folder::new();
    let (record, mut plan) = folder_of_four(1);
    let store = folder.store();
    save_folder(&store, &record, &plan);
    let suspect = file(2, 3).result_with(Checked::SizeOnly);
    let ended = [
        (
            2,
            FileState::Done {
                name: name("c"),
                result: suspect,
            },
        ),
        (1, FileState::Skipped),
        (3, FileState::Failed(Error::other("no"))),
    ];
    store.downloads.save_states(id(1), &ended).unwrap();
    for (index, state) in ended {
        plan.files[index as usize].state = state;
    }
    let found = &load(&folder)[0];
    // It is looked at once more rather than called whole.
    plan.files[2].state = FileState::Unfinished;
    assert_eq!(found.plan, plan);
    let details = &found.record.details;
    assert_eq!(details.files, record.details.files);
    let all = details.progress.as_ref().unwrap();
    assert_eq!((all.total, all.done, all.skipped, all.failed), (4, 1, 1, 1));
    let info = &found.record.info;
    assert_eq!(
        (info.bytes_downloaded, info.total_bytes),
        (15 * MIB, 30 * MIB)
    );

    // One the user skipped isn't sent after all, and nothing is asked about it any more.
    let mut asking = record.clone();
    asking.details.question = Some(Question {
        id: QuestionId(1),
        file: Some(2),
        kind: QuestionKind::SourceChanged,
    });
    store.downloads.save_upload(&asking, 2).unwrap();
    assert_eq!(
        load(&folder)[0].record.details.question,
        asking.details.question
    );
    let skipped = [(2, FileState::Skipped)];
    store.downloads.save_states(id(1), &skipped).unwrap();
    assert_eq!(load(&folder)[0].record.details.question, None);

    // Without it in the record, the list alone counts.
    let mut without = record.clone();
    without.details.files.clear();
    without.info.bytes_downloaded = 10 * MIB;
    without.info.networks[0].bytes_downloaded = 10 * MIB - 1;
    let done = FileState::Done {
        name: name("c"),
        result: suspect,
    };
    store.downloads.save_states(id(1), &[(2, done)]).unwrap();
    store.downloads.save_upload(&without, 3).unwrap();
    let found = &load(&folder)[0];
    let details = &found.record.details;
    assert!(details.files.is_empty());
    let all = details.progress.as_ref().unwrap();
    assert_eq!((all.total, all.done, all.skipped, all.failed), (4, 2, 1, 1));
    assert_eq!((all.unsettled, all.done_bytes), (1, 20 * MIB));
    let info = &found.record.info;
    assert_eq!(
        (info.bytes_downloaded, info.total_bytes),
        (20 * MIB, 30 * MIB)
    );
    let by_network: u64 = info.networks.iter().map(|n| n.bytes_downloaded).sum();
    assert_eq!(by_network, 20 * MIB);
}

#[test]
fn a_line_cut_short_spoils_no_other() {
    let folder = Folder::new();
    let (record, plan) = folder_of_four(1);
    let store = folder.store();
    save_folder(&store, &record, &plan);
    let log = folder.at(&format!("downloads/{}/files.log", id(1)));
    let whole = fs::read(&log).unwrap();
    for spoiled in [&whole[..whole.len() - 9], &[0; 50][..]] {
        fs::write(&log, [&whole, spoiled].concat()).unwrap();
        let skipped = [(1, FileState::Skipped)];
        store.downloads.save_states(id(1), &skipped).unwrap();
        let found = &load(&folder)[0].plan;
        assert_eq!(found.files[0], plan.files[0]);
        assert_eq!(found.files[1].state, FileState::Skipped);
        assert_eq!(found.files[2].state, FileState::Unfinished);
    }
}

/// Every place in a JSON value.
fn places(value: &Value, at: String, found: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                places(value, format!("{at}/{key}"), found);
            }
        }
        Value::Array(list) => {
            for (n, value) in list.iter().enumerate() {
                places(value, format!("{at}/{n}"), found);
            }
        }
        _ => {}
    }
    found.push(at);
}

/// What the upload loop, and everything that could touch a file, relies on.
fn is_sound(found: &FoundUpload) -> bool {
    let details = &found.record.details;
    let info = &found.record.info;
    info.direction == Direction::Upload
        && info.destination_path.is_none()
        && info.bytes_downloaded == details.confirmed()
        && info.bytes_downloaded <= info.total_bytes
        && details.files.iter().all(|file| {
            file.compared_to <= file.confirmed
                && file.confirmed <= file.sent_mark
                && file.sent_mark <= file.source.size
                && file
                    .partial_name
                    .as_ref()
                    .is_none_or(RemoteName::is_partial)
                && (file.index as usize) < found.plan.files.len()
                && (file.step < UploadStep::Renaming || file.confirmed == file.source.size)
        })
}

#[test]
fn a_spoiled_record_is_refused_or_still_makes_sense() {
    let (mut folder_record, plan) = folder_of_four(1);
    folder_record.details.question = Some(Question {
        id: QuestionId(1),
        file: None,
        kind: QuestionKind::FolderTaken { name: name("a") },
    });
    for (record, plan) in [(folder_record, Some(plan)), (one(1), None)] {
        let folder = Folder::new();
        let store = folder.store();
        if let Some(plan) = &plan {
            store.downloads.save_plan(id(1), plan).unwrap();
        }
        store.downloads.save_upload(&record, 1).unwrap();
        let place = |name| format!("downloads/{}/{name}", id(1));
        let mut refused = 0;
        for spoiled in ["manifest.json", "files.json"] {
            let file = place(spoiled);
            if !folder.at(&file).exists() {
                continue;
            }
            let good = folder.json(&file);
            let mut all = Vec::new();
            places(&good, String::new(), &mut all);
            let mut values = odd_values();
            values.extend([
                json!(11 * MIB),
                json!("eboot.bin"),
                json!("/../x"),
                json!(r"C:\Mine\other"),
            ]);
            for at in all.iter().filter(|at| !at.is_empty()) {
                for value in &values {
                    let mut json = good.clone();
                    *json.pointer_mut(at).unwrap() = value.clone();
                    let manifest = match spoiled {
                        "manifest.json" => json.as_object().unwrap().clone(),
                        _ => {
                            folder.write(&file, json.to_string());
                            let text = folder.json(&place("manifest.json"));
                            text.as_object().unwrap().clone()
                        }
                    };
                    let kept = folder.at(&format!("downloads/{}", id(1)));
                    match store.downloads.read_upload(&kept, &manifest).unwrap() {
                        Ok(found) => assert!(is_sound(&found), "{at} as {value}"),
                        Err(_) => refused += 1,
                    }
                }
            }
            folder.write(&file, good.to_string());
        }
        assert!(refused > 100, "{refused}");
    }
}

/// The ones above that would do the most harm, by name.
#[test]
fn a_record_that_could_hide_a_gap_or_name_a_foreign_file_is_set_aside() {
    let folder = Folder::new();
    folder.store().downloads.save_upload(&one(1), 1).unwrap();
    let file = format!("downloads/{}/manifest.json", id(1));
    let good = folder.json(&file);
    for (at, value) in [
        ("/state/upload/files/0/confirmed", json!(9 * MIB)),
        ("/state/upload/files/0/comparedTo", json!(6 * MIB)),
        ("/state/upload/files/0/sentMark", json!(11 * MIB)),
        ("/state/upload/files/0/partialName", json!("eboot.bin")),
        ("/state/upload/files/0/step", json!("renaming")),
        ("/state/upload/files/0/step", json!("done")),
        ("/state/upload/files/0/index", json!(1)),
        ("/state/upload/address/protection", json!("other")),
        ("/state/direction", json!("download")),
        ("/state/kind", json!("http")),
    ] {
        let mut json = good.clone();
        *json.pointer_mut(at).unwrap() = value.clone();
        folder.write(&file, json.to_string());
        let found = folder.store().downloads.load().unwrap();
        assert!(
            found.uploads.is_empty() && found.manifests.is_empty(),
            "{at}"
        );
        let kind = &found.problems[0].kind;
        assert!(matches!(kind, ProblemKind::SetAside { .. }), "{kind:?}");
    }
    let mut json = good.clone();
    json["state"]["destinationPath"] = json!(r"C:\Mine\1.pkg");
    folder.write(&file, json.to_string());
    assert_eq!(folder.store().downloads.load().unwrap().problems.len(), 1);
}

#[test]
fn what_would_not_read_back_is_not_saved() {
    let folder = Folder::new();
    let downloads = folder.store().downloads;
    let spoilers: [fn(&mut UploadRecord); 5] = [
        |r| r.details.files[0].confirmed = 9 * MIB,
        |r| r.details.files[0].source.path = "relative".into(),
        |r| r.info.destination_path = Some(r"C:\Mine\1.pkg".into()),
        |r| r.info.direction = Direction::Download,
        |r| r.details.files.clear(),
    ];
    for spoil in spoilers {
        let mut record = one(1);
        spoil(&mut record);
        assert!(downloads.save_upload(&record, 1).is_err());
        assert!(folder.names().is_empty());
    }
}

#[test]
fn a_save_stopped_at_any_step_is_the_old_or_the_new() {
    let old = one(1);
    let mut new = one(1);
    new.details.files[0].sent_mark = 9 * MIB;
    let records = |folder: &Folder| -> Vec<UploadRecord> {
        load(folder).into_iter().map(|found| found.record).collect()
    };
    stop_everywhere(
        |folder| {
            assert_eq!(
                folder.store().downloads.save_upload(&old, 1),
                Ok(Saved::Yes)
            )
        },
        |store| store.downloads.save_upload(&new, 2) == Ok(Saved::Yes),
        |folder, done| {
            old_or_new(
                &records(folder),
                &vec![old.clone()],
                &vec![new.clone()],
                done,
            )
        },
    );
    // The first of a folder: all of it is there, or nothing is.
    let (record, plan) = folder_of_four(1);
    let states = [(0, plan.files[0].state.clone())];
    stop_everywhere(
        |_| {},
        |store| {
            store.downloads.save_plan(id(1), &plan).is_ok()
                && store.downloads.save_states(id(1), &states).is_ok()
                && store.downloads.save_upload(&record, 1).is_ok()
        },
        |folder, done| {
            old_or_new(&records(folder), &vec![], &vec![record.clone()], done);
            if !done && load(folder).is_empty() {
                assert!(folder.names().is_empty(), "{:?}", folder.names());
            }
        },
    );
}

/// A file that was said to have ended has, and one that wasn't is only ever sent again.
#[test]
fn where_a_file_stands_survives_a_stop_at_any_step() {
    let (record, plan) = folder_of_four(1);
    let states = [(1, FileState::Skipped)];
    for end in [End::Before, End::Halfway, End::PowerCut] {
        for steps in 1..=3 {
            let folder = Folder::new();
            save_folder(&folder.store(), &record, &plan);
            let disk = Failing::new(steps, end);
            let store = Store::on_disk(folder.path(), Arc::<FakeSecrets>::default(), disk).unwrap();
            let done = store.downloads.save_states(id(1), &states).is_ok();
            assert_eq!(done, steps == 3);
            let found = &load(&folder)[0].plan;
            let is_skipped = found.files[1].state == FileState::Skipped;
            assert!(is_skipped || !done);
            if end != End::PowerCut {
                assert_eq!(found.files[0], plan.files[0]);
            }
        }
    }
}

#[test]
fn hashes_last_and_end_at_the_first_block_without_one() {
    let folder = Folder::new();
    let store = folder.store();
    let hashes = store.downloads.hashes(id(1));
    // Nothing is made for an upload that isn't there.
    assert!(hashes.put(0, 0, &[1; 32]).is_err());
    assert!(folder.names().is_empty());
    store.downloads.save_upload(&one(1), 1).unwrap();
    hashes.sync().unwrap();
    for (file, block, byte) in [(0, 0, 1), (0, 1, 2), (0, 3, 4), (7, 0, 9), (0, 1, 0xab)] {
        hashes.put(file, block, &[byte; 32]).unwrap();
    }
    hashes.sync().unwrap();
    let log = folder.at(&format!("downloads/{}/hashes.log", id(1)));
    let whole = fs::read(&log).unwrap();
    let expected = vec![[1; 32], [0xab; 32]];
    assert_eq!(hashes.read(0).unwrap(), expected);
    // Cut anywhere, it is a hash less, never another one.
    for cut in 0..whole.len() {
        fs::write(&log, &whole[..cut]).unwrap();
        let read = folder.store().downloads.hashes(id(1)).read(0).unwrap();
        for (at, hash) in read.iter().enumerate() {
            let was_first = at == 1 && *hash == [2; 32];
            assert!(was_first || *hash == expected[at], "{cut}");
        }
    }
    // And one added after that is still read.
    fs::write(&log, &whole[..whole.len() - 20]).unwrap();
    let hashes = store.downloads.hashes(id(1));
    hashes.put(0, 2, &[3; 32]).unwrap();
    let read = store.downloads.hashes(id(1)).read(0).unwrap();
    assert_eq!(read, [[1; 32], [2; 32], [3; 32], [4; 32]]);
    fs::write(&log, [0xff; 100]).unwrap();
    let hashes = store.downloads.hashes(id(1));
    assert!(hashes.read(0).unwrap().is_empty());
}

#[test]
fn a_finished_upload_keeps_its_list_and_can_be_taken_back() {
    let folder = Folder::new();
    let store = folder.store();
    let (record, plan) = folder_of_four(1);
    save_folder(&store, &record, &plan);
    let hashes = store.downloads.hashes(id(1));
    hashes.put(2, 0, &[5; 32]).unwrap();
    store.downloads.finish_upload(id(1)).unwrap();
    assert!(load(&folder).is_empty());
    // Nothing brings it back by itself.
    assert_eq!(store.downloads.save_upload(&record, 9), Ok(Saved::Outdated));
    assert!(hashes.put(2, 1, &[5; 32]).is_err());
    assert_eq!(store.downloads.finished_plan(id(1)), Ok(Some(plan.clone())));
    assert_eq!(store.downloads.finished_plan(id(2)), Ok(None));

    store.downloads.reopen_upload(id(1)).unwrap();
    assert_eq!(load(&folder)[0].plan, plan);
    assert_eq!(store.downloads.save_upload(&record, 1), Ok(Saved::Yes));
    assert_eq!(store.downloads.hashes(id(1)).read(2).unwrap(), [[5; 32]]);

    store.downloads.finish_upload(id(1)).unwrap();
    store.downloads.save_upload(&one(2), 1).unwrap();
    store.downloads.finish_upload(id(2)).unwrap();
    store.downloads.clear_finished(|kept| kept == id(2));
    assert_eq!(store.downloads.finished_plan(id(1)), Ok(None));
    let left = [format!("finished-uploads/{}/manifest.json", id(2))];
    assert_eq!(folder.names(), left);
}

fn finished(n: u8) -> FinishedDownload {
    let mut record = one(n);
    let file = &mut record.details.files[0];
    (file.sent_mark, file.confirmed) = (10 * MIB, 10 * MIB);
    file.step = UploadStep::Done;
    file.result = Some(file.result_with(Checked::ResumePoints));
    record.info.bytes_downloaded = 10 * MIB;
    record.info.status = DownloadStatus::Completed { at: 9 };
    FinishedDownload {
        info: record.info,
        details: Details::Upload(Box::new(record.details)),
        units_written: 0,
        file_missing: false,
        downloaded_files: Vec::new(),
        file: None,
    }
}

#[test]
fn a_finished_upload_is_in_the_history_without_a_file_to_delete() {
    let folder = Folder::new();
    let history = folder.store().history;
    history.add(&finished(1)).unwrap();
    assert_eq!(history.list().value, [finished(1)]);

    let mut with_file = finished(2);
    with_file.file = Some(FileIdentity::new(1, 2));
    assert!(history.add(&with_file).is_err());
    let mut with_files = finished(2);
    with_files.downloaded_files = vec!["a".into()];
    assert!(history.add(&with_files).is_err());
    let mut half = finished(2);
    half.info.total_bytes += 1;
    assert!(history.add(&half).is_err());

    // Written in by hand, they still aren't offered.
    let mut json = folder.json("history.json");
    json[0]["fileIdentity"] = json!("1:2");
    json[0]["downloadedFiles"] = json!(["1.pkg"]);
    folder.write("history.json", json.to_string());
    assert_eq!(folder.store().history.list().value, [finished(1)]);
    json[0]["destinationPath"] = json!(r"C:\Mine\1.pkg");
    folder.write("history.json", json.to_string());
    assert!(folder.store().history.list().value.is_empty());
}

#[test]
fn a_list_of_a_hundred_thousand_files_can_be_saved_and_read() {
    let folder = Folder::new();
    let (mut record, mut plan) = folder_of_four(1);
    let more = (0..100_000u32).map(|n| {
        let mut file = plan.files[1].clone();
        file.source.path = PathBuf::from(format!(r"C:\Mine\a folder with a name\{n}.bin"));
        file.name = name(format!("{n}.bin"));
        file
    });
    plan.files = more.collect();
    record.details.files.clear();
    record.info.bytes_downloaded = 10 * MIB;
    record.info.networks[0].bytes_downloaded = 10 * MIB - 1;
    let store = folder.store();
    store.downloads.save_plan(id(1), &plan).unwrap();
    store.downloads.save_upload(&record, 1).unwrap();
    assert_eq!(load(&folder)[0].plan, plan);
}
