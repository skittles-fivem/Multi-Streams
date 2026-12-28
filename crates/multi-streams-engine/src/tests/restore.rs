//! What a launch makes of what is on the disk (02, 8.4).

use std::fs::{self, OpenOptions};

use multi_streams_store::{Publication, SavedIdentity, Store};
use multi_streams_types::engine::Command;
use multi_streams_types::state::DownloadStatus;

use super::*;

/// Leaves a download with two blocks in, and the app closed.
fn half(rig: &Rig) -> DownloadId {
    let mut app = rig.start();
    rig.http.hold(Some(2));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 2);
    app.quit();
    rig.http.hold(None);
    id
}

/// Changes what was saved of the only download there is.
fn edit(rig: &Rig, change: impl FnOnce(&mut multi_streams_store::Manifest)) {
    let store = Store::new(&rig.data(), rig.secrets.clone()).unwrap();
    let mut found = store.downloads.load().unwrap();
    assert!(found.problems.is_empty());
    let mut manifest = found.manifests.remove(0);
    change(&mut manifest);
    store.downloads.save(&manifest, 1, || Ok(())).unwrap();
}

fn partial(rig: &Rig) -> PathBuf {
    rig.out().join("file-1.bin.multi")
}

#[test]
fn a_block_that_is_not_all_on_the_disk_is_fetched_again() {
    let rig = Rig::new();
    let id = half(&rig);
    let file = OpenOptions::new().write(true).open(partial(&rig)).unwrap();
    file.set_len(MIB + 7).unwrap();
    drop(file);
    let mut app = rig.start();
    assert_eq!(done_blocks(app.download(id)), 1);
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn one_whose_partial_file_is_gone_can_not_go_on() {
    let rig = Rig::new();
    let id = half(&rig);
    fs::remove_file(partial(&rig)).unwrap();
    let mut app = rig.start();
    let DownloadStatus::Failed { error, resumable } = app.download(id).info.status.clone() else {
        panic!("{:?}", app.download(id).info.status);
    };
    assert!(!resumable);
    assert!(error.user_text().contains("is missing"), "{error}");
    app.done(Command::Remove { id, recycle: false });
    app.quit();
    assert_eq!(rig.manifests(), [""; 0]);
}

/// Another program's under the same name, the original app's for one.
fn replace_partial(rig: &Rig) -> Vec<u8> {
    fs::remove_file(partial(rig)).unwrap();
    let theirs = vec![0x55; SIZE as usize];
    fs::write(partial(rig), &theirs).unwrap();
    theirs
}

#[test]
fn anothers_file_in_place_of_the_partial_one_is_neither_written_to_nor_deleted() {
    let rig = Rig::new();
    let id = half(&rig);
    let theirs = replace_partial(&rig);
    // It is looked at again at each launch.
    for _ in 0..2 {
        let mut app = rig.start();
        assert!(matches!(&app.download(id).info.status,
            DownloadStatus::Failed { error, resumable: false }
                if error.user_text().starts_with("Another file has taken the place")));
        app.done(Command::Resume(id));
        app.settle();
        app.quit();
        assert!(fs::read(partial(&rig)).unwrap() == theirs);
    }
    let app = rig.start();
    app.done(Command::Cancel(id));
    assert!(app.state().downloads.is_empty() || rig.manifests().is_empty());
    app.quit();
    assert!(fs::read(partial(&rig)).unwrap() == theirs);
    assert_eq!(rig.manifests(), [""; 0]);
}

#[test]
fn a_folder_that_was_away_for_one_launch_does_not_cost_the_download() {
    let rig = Rig::new();
    let id = half(&rig);
    let away = rig.folder.join("away");
    fs::rename(rig.out(), &away).unwrap();
    let mut app = rig.start();
    assert!(matches!(
        app.download(id).info.status,
        DownloadStatus::Failed {
            resumable: false,
            ..
        }
    ));
    app.settle();
    app.quit();
    fs::rename(&away, rig.out()).unwrap();
    let mut app = rig.start();
    assert_eq!(done_blocks(app.download(id)), 2);
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

/// A folder that leads to itself can't be looked into, and isn't gone either: as good as a drive
/// that isn't connected.
fn lead_nowhere(folder: &Path) {
    let mut cmd = std::process::Command::new("cmd");
    let made = cmd.args(["/c", "mklink", "/J"]).args([folder, folder]);
    assert!(made.output().unwrap().status.success());
}

#[test]
fn one_whose_drive_comes_back_while_the_app_runs_is_compared_with_its_file_then() {
    let rig = Rig::new();
    let id = half(&rig);
    let away = rig.folder.join("away");
    fs::rename(rig.out(), &away).unwrap();
    lead_nowhere(&rig.out());
    let mut app = rig.start();
    assert_eq!(done_blocks(app.download(id)), 2);
    assert!(matches!(
        app.download(id).info.status,
        DownloadStatus::Paused { .. }
    ));
    fs::remove_dir(rig.out()).unwrap();
    fs::rename(&away, rig.out()).unwrap();
    // A power cut had taken the end of it.
    let file = OpenOptions::new().write(true).open(partial(&rig)).unwrap();
    file.set_len(100).unwrap();
    drop(file);
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn cancelling_without_the_drive_does_not_cost_the_download() {
    let rig = Rig::new();
    let id = half(&rig);
    let away = rig.folder.join("away");
    fs::rename(rig.out(), &away).unwrap();
    lead_nowhere(&rig.out());
    let mut app = rig.start();
    assert!(app.send(Command::Cancel(id)).is_err());
    app.until_status(id, |s| {
        matches!(
            s,
            DownloadStatus::Failed {
                resumable: true,
                ..
            }
        )
    });
    fs::remove_dir(rig.out()).unwrap();
    fs::rename(&away, rig.out()).unwrap();
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn one_on_a_drive_that_is_not_there_is_kept() {
    let rig = Rig::new();
    let id = half(&rig);
    // Some letter without a drive.
    let letter = ('D'..='Y')
        .rev()
        .find(|l| !Path::new(&format!("{l}:\\")).exists());
    let away = PathBuf::from(format!("{}:\\file-1.bin.multi", letter.unwrap()));
    edit(&rig, |m| m.partial_path = away);
    let mut app = rig.start();
    assert!(matches!(
        app.download(id).info.status,
        DownloadStatus::Paused { .. }
    ));
    assert_eq!(done_blocks(app.download(id)), 2);
    app.done(Command::Resume(id));
    app.until_status(id, |s| {
        matches!(s, DownloadStatus::Failed { error, resumable: true }
            if error.user_text().contains("Reconnect the destination drive"))
    });
    // Its file is still on that drive, so it isn't forgotten.
    assert!(app.send(Command::Cancel(id)).is_err());
    app.quit();
    edit(&rig, |m| m.partial_path = partial(&rig));
    let mut app = rig.start();
    assert_eq!(done_blocks(app.download(id)), 2);
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn one_whose_file_already_has_its_name_is_finished() {
    for knows_where in [true, false] {
        let rig = Rig::new();
        let mut app = rig.start();
        rig.http.hold(Some(3));
        let id = app.start(rig.request(1));
        app.until_blocks(id, 3);
        app.quit();
        // As if the app had ended between the rename and the save after it.
        fs::write(partial(&rig), content(0, SIZE)).unwrap();
        let identity = multi_streams_fsio::identity_of(&partial(&rig)).unwrap();
        let path = rig.out().join("file-1 (1).bin");
        edit(&rig, |m| {
            m.info.status = DownloadStatus::Downloading;
            m.info.bytes_downloaded = SIZE;
            let wifi = m.info.networks.iter_mut().find(|n| n.is_enabled());
            wifi.unwrap().bytes_downloaded = SIZE;
            let mut blocks =
                multi_streams_types::progress::restore_blocks(m.plan(), &m.progress).unwrap();
            let left = blocks[3].size().unwrap();
            blocks[3].progress.credit(&"Wi-Fi".into(), left);
            blocks[3].status = multi_streams_types::state::BlockStatus::Completed;
            m.progress = multi_streams_types::progress::save_blocks(&blocks);
            m.publication = Some(Publication {
                path: path.clone(),
                identity: knows_where.then_some(SavedIdentity::Exact(identity)),
            });
        });
        fs::rename(partial(&rig), &path).unwrap();
        let mut app = rig.start();
        if knows_where {
            let entry = finished(app.state(), id).expect("not finished");
            assert_eq!(entry.info.destination_path, Some(path.clone()));
            assert_eq!(entry.info.file_name, "file-1 (1).bin");
        } else {
            // Some file of that name proves nothing.
            assert!(matches!(
                app.download(id).info.status,
                DownloadStatus::Failed { .. }
            ));
        }
        assert_whole(&path, SIZE);
    }
}

#[test]
fn damaged_and_newer_records_are_kept_and_told_of() {
    let rig = Rig::new();
    let id = half(&rig);
    let folder = rig.data().join("downloads");
    let good = fs::read_to_string(rig.manifest(id)).unwrap();
    let other = "0f0e0d0c-0b0a-4908-8706-050403020100";
    fs::create_dir(folder.join(other)).unwrap();
    fs::write(
        folder.join(other).join("manifest.json"),
        &good[..good.len() / 2],
    )
    .unwrap();
    // One of a version that knows more: left where it is.
    let newer = "0f0e0d0c-0b0a-4908-8706-050403020101";
    let text = good.replace("\"version\":8", "\"version\":10");
    assert_ne!(text, good);
    fs::create_dir(folder.join(newer)).unwrap();
    let newer = folder.join(newer).join("manifest.json");
    fs::write(&newer, &text).unwrap();
    let mut app = rig.start();
    assert_eq!(app.state().notices.len(), 2, "{:?}", app.state().notices);
    assert_eq!(done_blocks(app.download(id)), 2);
    app.quit();
    assert_eq!(fs::read_to_string(&newer).unwrap(), text);
    let aside = rig.data().join("damaged-downloads");
    let kept = names_in(&aside);
    assert_eq!(kept.len(), 1);
    let kept = fs::read_to_string(aside.join(&kept[0]).join("manifest.json"));
    assert_eq!(kept.unwrap(), good[..good.len() / 2]);
}

#[test]
fn of_two_records_for_one_file_the_newer_stays() {
    let rig = Rig::new();
    let first = half(&rig);
    let mut app = rig.start();
    rig.clock.set(NOON + 60_000);
    rig.http.hold(Some(1));
    let second = app.start(rig.request(2));
    app.until_blocks(second, 1);
    app.quit();
    {
        let store = Store::new(&rig.data(), rig.secrets.clone()).unwrap();
        let found = store.downloads.load().unwrap();
        let of = |id| found.manifests.iter().find(|m| m.info.id == id).unwrap();
        let mut older = of(first).clone();
        // The same file, written differently.
        older.partial_path = of(second)
            .partial_path
            .to_string_lossy()
            .to_uppercase()
            .into();
        store.downloads.save(&older, 1, || Ok(())).unwrap();
    }
    let mut app = rig.start();
    assert_eq!(app.state().downloads.len(), 1);
    assert_eq!(done_blocks(app.download(second)), 1);
    rig.http.hold(None);
    app.done(Command::Resume(second));
    app.until_finished(second);
    assert_whole(&rig.out().join("file-2.bin"), SIZE);
}

#[test]
fn history_that_can_not_be_read_loses_no_finished_file() {
    let rig = Rig::new();
    let mut app = rig.start();
    let id = app.start(rig.request(1));
    app.until_finished(id);
    app.quit();
    fs::write(rig.data().join("history.json"), "[{").unwrap();
    let mut app = rig.start();
    assert_eq!(app.state().notices.len(), 1);
    assert!(app.state().history.is_empty());
    let id = app.start(rig.request(1));
    let entry = app.until_finished(id);
    assert_eq!(entry.info.file_name, "file-1 (1).bin");
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}
