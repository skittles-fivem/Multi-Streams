//! A disk that is full, read-only, gone, or in another program's hands.

use std::fs::{self, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;

use multi_streams_types::engine::Command;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::secret::{SecretError, SecretStore};
use multi_streams_types::state::{DownloadStatus, Secret};
use multi_streams_types::transfer::HostAction;

use super::*;

/// Opens a file so that nobody else can, once a save that is under way is done with it.
pub fn lock(path: &Path) -> fs::File {
    let end = Instant::now() + PATIENCE;
    loop {
        match OpenOptions::new().read(true).share_mode(0).open(path) {
            Ok(file) => return file,
            Err(error) => assert!(Instant::now() < end, "{error}"),
        }
    }
}

#[test]
fn a_full_disk_stops_a_download_that_can_go_on_once_there_is_room() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(2));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 2);
    rig.http.fail_next(HostAction::FailDownload {
        error: Error::new(ErrorKind::DiskFull, "The disk is full."),
        discard: false,
    });
    app.until_status(id, |s| {
        matches!(s, DownloadStatus::Failed { error, resumable: true }
            if error.kind() == ErrorKind::DiskFull)
    });
    app.quit();
    let mut app = rig.start();
    assert_eq!(done_blocks(app.download(id)), 2);
    rig.http.hold(None);
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn a_partial_file_deleted_while_it_is_paused_is_told_of() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    app.done(Command::Pause(id));
    app.settle();
    // Nothing holds it any more, or this would fail: the drive could be taken out.
    fs::remove_dir_all(rig.out()).unwrap();
    app.done(Command::Resume(id));
    app.until_status(id, |s| matches!(s, DownloadStatus::Failed { .. }));
    app.done(Command::Remove { id, recycle: false });
    app.quit();
    assert_eq!(rig.manifests(), [""; 0]);
}

#[test]
fn a_partial_file_that_comes_back_while_the_pause_is_still_being_saved_is_no_other_copys() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(2));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 2);
    app.settle();
    // The save after the pause has the partial file until it gets at the record.
    let lock = lock(&rig.manifest(id));
    app.done(Command::Pause(id));
    app.until_paused(id);
    app.settle();
    let partial = rig.out().join("file-1.bin.multi");
    let away = rig.out().join("away");
    fs::rename(&partial, &away).unwrap();
    let unlocking = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1000));
        drop(lock);
    });
    app.done(Command::Resume(id));
    app.until_status(id, |s| matches!(s, DownloadStatus::Failed { .. }));
    fs::rename(&away, &partial).unwrap();
    rig.http.hold(None);
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
    unlocking.join().unwrap();
}

#[test]
fn a_locked_record_is_told_of_once_and_loses_nothing() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    app.settle();
    let own = rig.manifest(id);
    let lock = lock(&own);
    rig.http.hold(Some(1));
    app.until("the notice", |s| !s.notices.is_empty());
    app.until_blocks(id, 2);
    assert_eq!(app.state().notices.len(), 1);
    assert_eq!(app.download(id).info.status, DownloadStatus::Downloading);
    drop(lock);
    app.done(Command::Pause(id));
    app.until("no notice", |s| s.notices.is_empty());
    app.quit();
    let mut app = rig.start();
    assert_eq!(done_blocks(app.download(id)), 2);
    rig.http.hold(None);
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn a_finished_download_whose_history_is_locked_gets_there_at_the_next_launch() {
    let rig = Rig::new();
    let mut app = rig.start();
    let first = app.start(rig.request(1));
    app.until_finished(first);
    let history = rig.data().join("history.json");
    let lock = lock(&history);
    let id = app.start(rig.request(2));
    app.until("the notice", |s| !s.notices.is_empty());
    assert!(matches!(
        app.download(id).info.status,
        DownloadStatus::Completed { .. }
    ));
    assert_whole(&rig.out().join("file-2.bin"), SIZE);
    // However many there are, it is told of once.
    for number in 3..6 {
        let id = app.start(rig.request(number));
        app.until_status(id, |s| matches!(s, DownloadStatus::Completed { .. }));
    }
    app.settle();
    assert_eq!(app.state().notices.len(), 1);
    app.quit();
    drop(lock);
    let app = rig.start();
    assert!(app.state().downloads.is_empty());
    assert!(finished(app.state(), first).is_some());
    assert!(finished(app.state(), id).is_some());
    assert_eq!(rig.manifests(), [""; 0]);
}

#[test]
fn a_folder_that_can_not_be_written_to_starts_nothing() {
    let rig = Rig::new();
    let app = rig.start();
    let denied = rig.folder.join("denied");
    fs::create_dir(&denied).unwrap();
    let access = |arguments: &[&str]| {
        let mut icacls = std::process::Command::new("icacls");
        let output = icacls.arg(&denied).args(arguments).output().unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    // Nobody may put files or folders in it.
    access(&["/deny", "*S-1-1-0:(WD,AD)"]);
    let mut request = rig.request(1);
    request.destination_dir.clone_from(&denied);
    let started = app.wait(app.engine.start(request, None));
    access(&["/remove:d", "*S-1-1-0"]);
    assert!(started.is_err(), "{started:?}");
    assert!(names_in(&denied).is_empty());

    // Nor in one that is a file.
    let blocked = rig.folder.join("blocked");
    fs::write(&blocked, "mine").unwrap();
    let mut request = rig.request(1);
    request.destination_dir = blocked.join("folder");
    assert!(app.wait(app.engine.start(request, None)).is_err());
    assert_eq!(fs::read(&blocked).unwrap(), b"mine");
    assert_eq!(rig.manifests(), [""; 0]);
}

#[test]
fn nothing_is_published_whose_name_could_not_be_saved() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    let lock = lock(&rig.manifest(id));
    rig.http.hold(None);
    app.until_status(id, |s| {
        matches!(
            s,
            DownloadStatus::Failed {
                resumable: true,
                ..
            }
        )
    });
    // Whole, but still under its own name.
    assert_eq!(names_in(&rig.out()), ["file-1.bin.multi"]);
    assert_eq!(done_blocks(app.download(id)), 4);
    drop(lock);
    rig.http.hold(Some(0));
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn a_download_that_can_not_be_cleaned_up_says_so_and_can_be_removed_again() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    let lock = lock(&rig.manifest(id));
    let both = [Command::Cancel(id), Command::Cancel(id)].map(|c| app.engine.send(c));
    for answer in both {
        assert!(app.wait(answer).is_err());
    }
    app.until_status(id, |s| {
        matches!(
            s,
            DownloadStatus::Failed {
                resumable: false,
                ..
            }
        )
    });
    drop(lock);
    app.done(Command::Remove { id, recycle: false });
    assert_eq!(rig.manifests(), [""; 0]);
    assert!(names_in(&rig.out()).is_empty());
}

/// Makes every save take this long, as a drive with much to flush does.
struct Slow(Arc<FakeSecrets>, Duration);

impl SecretStore for Slow {
    fn seal(&self, secret: &Secret) -> Result<String, SecretError> {
        std::thread::sleep(self.1);
        self.0.seal(secret)
    }

    fn unseal(&self, sealed: &str) -> Result<Secret, SecretError> {
        self.0.unseal(sealed)
    }
}

/// How much of the only download a start after a kill would know of.
fn saved_bytes(rig: &Rig, id: DownloadId) -> u64 {
    let end = Instant::now() + PATIENCE;
    loop {
        // It may just be being replaced. It has one network, so whose count it is doesn't matter.
        let read = fs::read_to_string(rig.manifest(id)).unwrap_or_default();
        if let Some((_, count)) = read.split_once("\"bytesDownloaded\":") {
            let digits: String = (count.trim_start().chars())
                .take_while(char::is_ascii_digit)
                .collect();
            return digits.parse().unwrap();
        }
        assert!(Instant::now() < end, "no manifest");
    }
}

#[test]
fn saves_slower_than_their_interval_do_not_queue_up() {
    let rig = Rig::new();
    let mut parts = rig.parts();
    parts.secrets = Arc::new(Slow(rig.secrets.clone(), Duration::from_millis(100)));
    let mut app = App::over(Engine::start(parts).unwrap());
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    // Room for some fifty saves of 40 ms apart, of which a tenth could be done.
    std::thread::sleep(Duration::from_secs(2));
    rig.http.hold(Some(1));
    app.until_blocks(id, 2);
    let held = app.download(id).info.bytes_downloaded;
    let began = Instant::now();
    while saved_bytes(&rig, id) < held {
        assert!(began.elapsed() < PATIENCE, "never saved");
        std::thread::sleep(Duration::from_millis(5));
    }
    let took = began.elapsed();
    println!("saved {took:?} after it came in");
    assert!(
        took < Duration::from_millis(1500),
        "saved only {took:?} later"
    );
    app.quit();
}

#[test]
fn a_pause_that_could_not_be_saved_is_saved_later() {
    let mut rig = Rig::new();
    // So that no regular save knows of the second block.
    rig.timings.checkpoint = Duration::from_millis(1000);
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    let lock = lock(&rig.manifest(id));
    app.done(Command::Pause(id));
    app.until("the notice", |s| !s.notices.is_empty());
    let held = app.download(id).info.bytes_downloaded;
    drop(lock);
    assert!(saved_bytes(&rig, id) < held, "it was saved before");
    let began = Instant::now();
    while saved_bytes(&rig, id) < held {
        assert!(
            began.elapsed() < Duration::from_secs(8),
            "it is never saved"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    app.until("no notice", |s| s.notices.is_empty());
    app.quit();
}

#[test]
fn an_absurd_size_is_refused_before_anything_is_laid_out_for_it() {
    let rig = Rig::new();
    let app = rig.start();
    // More than any drive has room for, and more than can be laid out in blocks.
    let mut request = Box::new(rig.request(1));
    request.total_bytes = 1 << 52;
    let started = app.send(Command::Start {
        request,
        link: None,
    });
    let error = started.unwrap_err().to_string();
    assert!(error.contains("Not enough disk space"), "{error}");
    app.quit();
}
