//! Starting, pausing, resuming, finishing, cancelling, removing, new links.

use std::fs;
use std::sync::Arc;

use multi_streams_http::SameFile;
use multi_streams_types::engine::{Command, LinkRequest, Reply};
use multi_streams_types::error::Error;
use multi_streams_types::fakes::ShellCall;
use multi_streams_types::state::{DownloadStatus, StartSource, StreamCount, Streams, Transfer};
use multi_streams_types::transfer::HostAction;

use super::*;

#[test]
fn a_download_ends_as_the_whole_file_and_in_the_history() {
    let rig = Rig::new();
    let mut app = rig.start();
    assert_eq!(app.state().networks.found.as_ref().unwrap().len(), 2);
    let id = app.start(rig.request(1));
    let entry = app.until_finished(id);
    assert_eq!(entry.info.file_name, "file-1.bin");
    assert_eq!(entry.info.bytes_downloaded, SIZE);
    assert_eq!(entry.units_written, 4);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
    app.settle();
    assert_eq!(names_in(&rig.out()), ["file-1.bin"]);
    assert_eq!(rig.manifests(), [""; 0]);
    let calls = rig.shell.take_calls();
    let toasts = calls.iter().filter(|c| matches!(c, ShellCall::Toast(_)));
    assert_eq!(toasts.count(), 1);
    assert!(calls.contains(&ShellCall::KeepAwake(true)));
    let mut awake = calls
        .iter()
        .filter(|c| matches!(c, ShellCall::KeepAwake(_)));
    assert_eq!(awake.next_back(), Some(&ShellCall::KeepAwake(false)));

    // A second of the same name gets another, and the first is untouched.
    let second = app.start(rig.request(1));
    let entry = app.until_finished(second);
    assert_eq!(entry.info.file_name, "file-1 (1).bin");
    app.quit();
    // A new launch still knows both, newest first.
    let app = rig.start();
    let known: Vec<_> = app.state().history.iter().map(|e| e.info.id).collect();
    assert_eq!(known, [second, id]);
    assert!(app.state().downloads.is_empty());
}

#[test]
fn pausing_and_resuming_twenty_times_loses_nothing() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    for round in 0..20 {
        app.done(Command::Pause(id));
        app.until_paused(id);
        let bytes = app.download(id).info.bytes_downloaded;
        if round == 9 {
            rig.http.hold(Some(1));
        }
        app.done(Command::Resume(id));
        app.until_status(id, |s| *s == DownloadStatus::Downloading);
        assert!(app.download(id).info.bytes_downloaded >= bytes);
    }
    assert!(done_blocks(app.download(id)) <= 2);
    rig.http.hold(None);
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn a_pause_overtakes_a_resume_that_is_still_waiting() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    // All in one go: the last has the last word.
    let all: Vec<_> = (0..11)
        .map(|n| match n % 2 {
            0 => app.engine.send(Command::Pause(id)),
            _ => app.engine.send(Command::Resume(id)),
        })
        .collect();
    for answer in all {
        app.wait(answer).unwrap();
    }
    app.settle();
    let status = app.download(id).info.status.clone();
    assert!(
        matches!(status, DownloadStatus::Paused { .. }),
        "{status:?}"
    );
}

#[test]
fn a_file_that_can_not_be_split_is_fetched_whole_over_one_network() {
    let rig = Rig::new();
    let mut app = rig.start();
    let mut request = rig.request(1);
    request.networks = vec!["Wi-Fi".into(), "Ethernet".into()];
    if let StartSource::Http(source) = &mut request.source {
        source.supports_ranges = false;
    }
    rig.http.hold(Some(0));
    let id = app.start(request);
    let download = app.download(id);
    assert!(is_on(download, "Wi-Fi") && !is_on(download, "Ethernet"));
    let Transfer::Http(http) = &download.transfer else {
        panic!("not HTTP");
    };
    assert_eq!(http.blocks.len(), 1);
    // Another network takes over; both at once can't be.
    app.done(Command::SetNetwork {
        id,
        network: "Ethernet".into(),
        on: true,
    });
    app.until("the other network", |s| {
        let download = s.download(id).unwrap();
        is_on(download, "Ethernet") && !is_on(download, "Wi-Fi")
    });
    rig.http.hold(None);
    app.until_finished(id);
}

#[test]
fn what_can_not_be_started_leaves_nothing_behind() {
    let rig = Rig::new();
    let app = rig.start();
    let try_it = |spoil: &dyn Fn(&mut StartRequest)| {
        let mut request = rig.request(1);
        request.destination_dir = rig.out().join("new").join("folder");
        spoil(&mut request);
        app.wait(app.engine.start(request, None)).unwrap_err()
    };
    let error = try_it(&|r| r.networks = vec!["Gone".into()]);
    assert_eq!(error.user_text(), "Select at least one network");
    let error = try_it(&|r| r.url = "file:///C:/a".into());
    assert_eq!(error.user_text(), "That isn’t a link to a file");
    try_it(&|r| r.destination_dir = "relative".into());
    // More than any disk has.
    let error = try_it(&|r| r.total_bytes = 1 << 45);
    assert!(error.user_text().contains("disk space"), "{error}");
    assert!(names_in(&rig.out()).is_empty());
    assert_eq!(rig.manifests(), [""; 0]);
    let link = LinkRequest {
        url: "about:blank".into(),
        browser: None,
    };
    assert!(app.wait(app.engine.probe(link)).is_err());
}

#[test]
fn a_failed_download_can_be_resumed_and_a_new_link_to_it_is_noticed() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(2));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 2);
    rig.http.fail_next(HostAction::FailDownload {
        error: Error::other("The server is on fire"),
        discard: false,
    });
    let is_failed =
        |s: &DownloadStatus| matches!(s, DownloadStatus::Failed { resumable, .. } if *resumable);
    app.until_status(id, is_failed);
    let link = LinkRequest {
        url: url(1),
        browser: None,
    };
    let probed = app.wait(app.engine.probe(link)).unwrap();
    assert_eq!(probed.failed_match, Some(id));
    let other = LinkRequest {
        url: url(2),
        browser: None,
    };
    let probed = app.wait(app.engine.probe(other)).unwrap();
    assert_eq!(probed.failed_match, None);
    rig.http.hold(None);
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn a_download_that_can_never_go_on_throws_its_partial_file_away() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    rig.http.fail_next(HostAction::FailDownload {
        error: Error::other("The file changed on the server"),
        discard: true,
    });
    app.until_status(id, |s| {
        matches!(
            s,
            DownloadStatus::Failed {
                resumable: false,
                ..
            }
        )
    });
    app.settle();
    assert!(names_in(&rig.out()).is_empty());
    app.done(Command::Resume(id));
    app.settle();
    assert!(matches!(
        app.download(id).info.status,
        DownloadStatus::Failed { .. }
    ));
    app.done(Command::Remove { id, recycle: true });
    app.until("its end", |s| s.downloads.is_empty());
    assert_eq!(rig.manifests(), [""; 0]);
}

#[test]
fn cancelling_deletes_everything_however_often_it_is_asked() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(2));
    let id = app.start(rig.request(1));
    let all: Vec<_> = (0..5)
        .map(|_| app.engine.send(Command::Cancel(id)))
        .collect();
    for answer in all {
        assert_eq!(app.wait(answer), Ok(Reply::Done));
    }
    app.catch_up();
    assert!(app.state().downloads.is_empty());
    assert!(names_in(&rig.out()).is_empty());
    assert_eq!(rig.manifests(), [""; 0]);
    assert!(app.send(Command::Cancel(id)).is_err());
    assert!(app.send(Command::Pause(id)).is_err());
    assert!(app.send(Command::Resume(id)).is_err());
}

#[test]
fn removing_a_finished_one_recycles_only_its_own_file() {
    let rig = Rig::new();
    let mut app = rig.start();
    let id = app.start(rig.request(1));
    app.until_finished(id);
    let path = rig.out().join("file-1.bin");
    rig.shell.take_calls();
    // It can't be recycled: the entry stays, for the user to try again.
    rig.shell.fail_with(Some(Error::other("no bin")));
    assert!(app.send(Command::Remove { id, recycle: true }).is_err());
    assert_eq!(
        rig.shell.take_calls(),
        [ShellCall::Recycle(vec![path.clone()])]
    );
    app.catch_up();
    assert!(finished(app.state(), id).is_some());
    rig.shell.fail_with(None);
    app.done(Command::Remove { id, recycle: true });
    assert_eq!(
        rig.shell.take_calls(),
        [ShellCall::Recycle(vec![path.clone()])]
    );
    app.until("no history", |s| s.history.is_empty());

    // Without it the file stays, and so it does when the history is cleared.
    let second = app.start(rig.request(2));
    app.until_finished(second);
    rig.shell.take_calls();
    app.done(Command::Remove {
        id: second,
        recycle: false,
    });
    let third = app.start(rig.request(3));
    app.until_finished(third);
    app.done(Command::ClearHistory);
    app.catch_up();
    assert!(app.state().history.is_empty());
    let calls = rig.shell.take_calls();
    assert!(!calls.iter().any(|c| matches!(c, ShellCall::Recycle(_))));
    assert_whole(&rig.out().join("file-2.bin"), SIZE);
    assert_whole(&rig.out().join("file-3.bin"), SIZE);
    app.quit();
    assert!(rig.start().state().history.is_empty());
}

#[test]
fn files_are_shown_and_opened_and_a_missing_one_is_marked() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(0));
    let id = app.start(rig.request(1));
    rig.shell.take_calls();
    assert_eq!(app.send(Command::Reveal(id)), Ok(Reply::Shown(true)));
    let partial = rig.out().join("file-1.bin.multi");
    assert_eq!(rig.shell.take_calls(), [ShellCall::Reveal(partial)]);
    // Not yet a file to open.
    assert_eq!(app.send(Command::Open(id)), Ok(Reply::Shown(false)));
    rig.http.hold(None);
    app.until_finished(id);
    let path = rig.out().join("file-1.bin");
    rig.shell.take_calls();
    assert_eq!(app.send(Command::Open(id)), Ok(Reply::Shown(true)));
    assert_eq!(rig.shell.take_calls(), [ShellCall::Open(path.clone())]);
    fs::remove_file(path).unwrap();
    assert_eq!(app.send(Command::Reveal(id)), Ok(Reply::Shown(false)));
    app.catch_up();
    assert!(finished(app.state(), id).unwrap().file_missing);
}

#[test]
fn a_new_link_is_taken_only_for_the_same_file() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(3));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 3);
    let relink = |app: &App, number, force| {
        app.send(Command::Relink {
            id,
            link: LinkRequest {
                url: url(number),
                browser: None,
            },
            force,
        })
    };
    let why = |answer: Result<Reply, Error>| answer.unwrap_err().user_text().to_owned();
    assert_eq!(
        why(relink(&app, 2, false)),
        "Pause the download before replacing its link."
    );
    app.done(Command::Pause(id));
    let mut other = probe(3, SIZE + 1);
    rig.http.set_probe(&url(3), Ok(other.clone()));
    assert_eq!(
        why(relink(&app, 3, false)),
        "That link is to a different file: 0.00 GB, not 0.00 GB"
    );
    other = probe(3, SIZE);
    other.supports_ranges = false;
    rig.http.set_probe(&url(3), Ok(other));
    assert!(why(relink(&app, 3, false)).starts_with("This server doesn’t support resuming"));
    rig.http.set_same_file(SameFile::Different);
    assert!(why(relink(&app, 2, false)).contains("bytes don’t match"));
    rig.http.set_same_file(SameFile::Unknown(Error::other("x")));
    assert!(why(relink(&app, 2, false)).starts_with("Multi Streams couldn’t check that link"));
    app.catch_up();
    assert_eq!(app.download(id).info.url, url(1));

    // By force nothing is compared, but the last blocks are fetched again.
    rig.http.take_calls();
    rig.http.hold(Some(0));
    assert_eq!(relink(&app, 2, true), Ok(Reply::Done));
    app.until("the new link", |s| {
        s.download(id).unwrap().info.url == url(2)
    });
    assert_eq!(done_blocks(app.download(id)), 0);
    assert!(rig.http.take_calls().contains(&"link".to_owned()));
    rig.http.hold(None);
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
}

#[test]
fn a_link_that_ran_out_is_asked_for_again() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let mut request = rig.request(1);
    if let StartSource::Http(source) = &mut request.source {
        source.requested_url = Some(url(5));
    }
    let id = app.start(request);
    app.until_blocks(id, 1);
    rig.http.set_probe(&url(5), Ok(probe(6, SIZE)));
    rig.http.take_calls();
    rig.http
        .fail_next(HostAction::RefreshLink { refused: url(1) });
    app.until("the fresh link", |s| {
        s.download(id).unwrap().info.url == url(6)
    });
    app.settle();
    assert!(rig.http.take_calls().contains(&"link".to_owned()));
    // One that is another file by now isn't taken, but the transfer still gets its answer.
    rig.http.set_same_file(SameFile::Different);
    rig.http.set_probe(&url(6), Ok(probe(7, SIZE)));
    rig.http
        .fail_next(HostAction::RefreshLink { refused: url(6) });
    app.settle();
    assert!(rig.http.take_calls().contains(&"link".to_owned()));
    assert_eq!(app.download(id).info.url, url(6));
    rig.http.hold(None);
    app.until_finished(id);
}

#[test]
fn streams_are_changed_while_it_runs_and_remembered() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(0));
    let id = app.start(rig.request(1));
    app.settle();
    let streams = Streams::Fixed(StreamCount::new(128).unwrap());
    app.done(Command::SetStreams { id, streams });
    let has = |d: &Download| match &d.transfer {
        Transfer::Http(http) => http.details.streams_per_network == Some(streams),
        _ => false,
    };
    app.catch_up();
    assert!(has(app.download(id)));
    let calls = rig.http.take_calls();
    assert!(calls.iter().any(|call| call.starts_with("streams Fixed")));
    app.quit();
    let mut app = rig.start();
    assert!(has(app.download(id)));
}

#[test]
fn a_panic_in_one_download_fails_only_that_one() {
    struct Panics(FakeHttp);
    struct Broken;
    impl multi_streams_http::Http for Panics {
        fn probe(
            &self,
            link: LinkRequest,
        ) -> multi_streams_types::future::BoxFuture<
            'static,
            Result<multi_streams_types::state::Probe, Error>,
        > {
            self.0.probe(link)
        }
        fn same_file(
            &self,
            request: multi_streams_http::SameFileRequest,
        ) -> multi_streams_types::future::BoxFuture<'static, SameFile> {
            self.0.same_file(request)
        }
        fn transfer(
            &self,
            job: multi_streams_http::HttpJob,
        ) -> Box<dyn multi_streams_http::HttpTransfer> {
            if job.url == url(1) {
                Box::new(Broken)
            } else {
                self.0.transfer(job)
            }
        }
    }
    use multi_streams_types::transfer::{NetworkFilter, Run, Stop, TransferCx, WorkerEvent};
    impl multi_streams_types::transfer::Transfer for Broken {
        fn reset(&mut self, _: Run) {}
        fn reconcile(&mut self, _: &mut TransferCx) {}
        fn tick(&mut self, _: &mut TransferCx) {
            panic!("on purpose")
        }
        fn on_event(&mut self, _: WorkerEvent, _: &mut TransferCx) {}
        fn wake(&mut self, _: &NetworkFilter, _: bool, _: &mut TransferCx) {}
        fn system_resumed(&mut self, _: &mut TransferCx) {}
        fn set_streams(&mut self, _: Streams, _: &mut TransferCx) -> Result<(), Error> {
            Ok(())
        }
        fn stop(&mut self, _: Stop, _: &mut TransferCx) {}
        fn workers(&self) -> usize {
            0
        }
    }
    impl multi_streams_http::HttpTransfer for Broken {
        fn use_file(&mut self, _: Arc<multi_streams_fsio::PartialFile>) {}
        fn link_refreshed(
            &mut self,
            _: &str,
            _: Option<multi_streams_http::NewLink>,
            _: &mut TransferCx,
        ) {
        }
        fn use_link(&mut self, _: multi_streams_http::NewLink) {}
    }

    let rig = Rig::new();
    let mut parts = rig.parts();
    let http = rig.http.clone();
    parts.http = Arc::new(move |_| Arc::new(Panics(http.clone())));
    let mut app = App::over(Engine::start(parts).unwrap());
    rig.http.hold(Some(1));
    let good = app.start(rig.request(2));
    let bad = app.start(rig.request(1));
    app.until_status(bad, |s| {
        matches!(
            s,
            DownloadStatus::Failed {
                resumable: true,
                ..
            }
        )
    });
    rig.http.hold(None);
    app.until_finished(good);
    assert_whole(&rig.out().join("file-2.bin"), SIZE);
    app.done(Command::Cancel(bad));
    app.quit();
}

#[test]
fn a_panic_in_the_manager_saves_nothing_more_and_says_so() {
    /// A desktop that panics when a download is complete.
    #[derive(Default)]
    struct Shell(FakeShell);
    impl multi_streams_types::shell::Shell for Shell {
        fn toast(&self, _: multi_streams_types::shell::Toast) {
            panic!("on purpose")
        }
        fn taskbar(&self, progress: multi_streams_types::taskbar::TaskbarProgress) {
            self.0.taskbar(progress)
        }
        fn keep_awake(&self, on: bool) {
            self.0.keep_awake(on)
        }
        fn recycle(&self, files: &[PathBuf]) -> Result<(), Error> {
            self.0.recycle(files)
        }
        fn reveal(&self, path: &Path) -> Result<(), Error> {
            self.0.reveal(path)
        }
        fn open(&self, path: &Path) -> Result<(), Error> {
            self.0.open(path)
        }
        fn open_link(&self, link: &str) -> Result<(), Error> {
            self.0.open_link(link)
        }
        fn open_network_settings(&self) -> Result<(), Error> {
            Ok(())
        }
    }

    let rig = Rig::new();
    let mut parts = rig.parts();
    parts.shell = Arc::new(Shell::default());
    let mut app = App::over(Engine::start(parts).unwrap());
    rig.http.hold(Some(0));
    let waiting = app.start(rig.request(2));
    app.settle();
    app.done(Command::Pause(waiting));
    rig.http.hold(Some(4));
    let id = app.start(rig.request(1));
    app.until("the notice", |s| !s.notices.is_empty());
    let error = app.send(Command::Resume(waiting)).unwrap_err();
    assert!(error.user_text().contains("Restart"), "{error}");
    app.quit();
    assert!(rig.log().contains("panicked"));

    // Whatever was saved before is right, and nothing is lost.
    rig.http.hold(None);
    let mut app = rig.start();
    app.until_finished(id);
    assert!(matches!(
        app.download(waiting).info.status,
        DownloadStatus::Paused { .. }
    ));
    app.done(Command::Resume(waiting));
    app.until_finished(waiting);
}

#[test]
fn nothing_private_gets_into_the_log() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    rig.http.fail_next(HostAction::FailDownload {
        error: Error::other(format!("GET {} said no", url(1))),
        discard: false,
    });
    app.until_status(id, |s| matches!(s, DownloadStatus::Failed { .. }));
    app.quit();
    let log = rig.log();
    assert!(log.contains("failed"), "{log}");
    assert!(log.contains("file-1.bin"), "{log}");
    assert!(!log.contains("SECRET"), "{log}");
}

#[test]
fn it_ends_with_its_last_handle_and_lets_go_of_the_folder() {
    let rig = Rig::new();
    let mut app = rig.start();
    rig.http.hold(Some(1));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 1);
    // A second copy can't have the folder meanwhile.
    assert!(Engine::start(rig.parts()).is_err());
    let App {
        engine,
        events,
        mut end,
        ..
    } = app;
    drop((engine, events, end.0.take()));
    let end = Instant::now() + PATIENCE;
    let mut app = loop {
        match Engine::start(rig.parts()) {
            Ok(engine) => break App::over(engine),
            Err(error) => assert!(Instant::now() < end, "{error}"),
        }
    };
    assert_eq!(done_blocks(app.download(id)), 1);
    let engine = app.engine.clone();
    app.quit();
    let gone = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    assert!(gone.block_on(engine.send(Command::Pause(id))).is_err());
}

#[test]
fn quitting_does_not_wait_for_a_disk_that_never_answers() {
    /// Its Recycle Bin is on a drive that hangs.
    struct Hangs(Mutex<std::sync::mpsc::Receiver<()>>);
    impl multi_streams_types::shell::Shell for Hangs {
        fn toast(&self, _: multi_streams_types::shell::Toast) {}
        fn taskbar(&self, _: multi_streams_types::taskbar::TaskbarProgress) {}
        fn keep_awake(&self, _: bool) {}
        fn recycle(&self, _: &[PathBuf]) -> Result<(), Error> {
            // Until the test is over.
            let _ = self.0.lock().unwrap().recv();
            Ok(())
        }
        fn reveal(&self, _: &Path) -> Result<(), Error> {
            Ok(())
        }
        fn open(&self, _: &Path) -> Result<(), Error> {
            Ok(())
        }
        fn open_link(&self, _: &str) -> Result<(), Error> {
            Ok(())
        }
        fn open_network_settings(&self) -> Result<(), Error> {
            Ok(())
        }
    }

    let rig = Rig::new();
    let mut parts = rig.parts();
    let (answers, waiting) = std::sync::mpsc::channel();
    parts.shell = Arc::new(Hangs(Mutex::new(waiting)));
    let mut app = App::over(Engine::start(parts).unwrap());
    let id = app.start(rig.request(1));
    app.until_finished(id);
    let removing = app.engine.send(Command::Remove { id, recycle: true });
    let began = Instant::now();
    app.quit();
    let took = began.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
    drop((removing, answers));
    std::thread::sleep(Duration::from_millis(200));
}

#[test]
fn an_empty_file_is_finished_and_a_taken_name_is_left_alone() {
    let rig = Rig::new();
    let mut app = rig.start();
    let mut request = rig.request(1);
    request.total_bytes = 0;
    let id = app.start(request);
    app.until_finished(id);
    assert_whole(&rig.out().join("file-1.bin"), 0);

    // Someone else takes the name while it runs.
    rig.http.hold(Some(1));
    let id = app.start(rig.request(2));
    app.until_blocks(id, 1);
    fs::write(rig.out().join("file-2.bin"), "mine").unwrap();
    rig.http.hold(None);
    let entry = app.until_finished(id);
    assert_eq!(entry.info.file_name, "file-2 (1).bin");
    assert_whole(entry.info.destination_path.as_ref().unwrap(), SIZE);
    assert_eq!(fs::read(rig.out().join("file-2.bin")).unwrap(), b"mine");
}

#[test]
fn whatever_follows_a_run_waits_until_its_last_worker_has_ended() {
    use multi_streams_types::transfer::{NetworkFilter, Run, Stop, TransferCx, WorkerEvent};
    const WIND_DOWN: Duration = Duration::from_millis(400);

    /// One whose worker takes its time to end.
    struct Slow {
        ends: Option<Instant>,
        runs: Arc<Mutex<Vec<Instant>>>,
    }
    impl multi_streams_types::transfer::Transfer for Slow {
        fn reset(&mut self, _: Run) {
            assert_eq!(self.workers(), 0, "two runs at once");
            self.ends = Some(Instant::now() + PATIENCE);
            self.runs.lock().unwrap().push(Instant::now());
        }
        fn reconcile(&mut self, _: &mut TransferCx) {}
        fn tick(&mut self, _: &mut TransferCx) {}
        fn on_event(&mut self, _: WorkerEvent, _: &mut TransferCx) {}
        fn wake(&mut self, _: &NetworkFilter, _: bool, _: &mut TransferCx) {}
        fn system_resumed(&mut self, _: &mut TransferCx) {}
        fn set_streams(&mut self, _: Streams, _: &mut TransferCx) -> Result<(), Error> {
            Ok(())
        }
        fn stop(&mut self, _: Stop, _: &mut TransferCx) {
            self.ends = Some(Instant::now() + WIND_DOWN);
        }
        fn workers(&self) -> usize {
            usize::from(self.ends.is_some_and(|end| Instant::now() < end))
        }
    }
    impl multi_streams_http::HttpTransfer for Slow {
        fn use_file(&mut self, _: Arc<multi_streams_fsio::PartialFile>) {}
        fn link_refreshed(
            &mut self,
            _: &str,
            _: Option<multi_streams_http::NewLink>,
            _: &mut TransferCx,
        ) {
        }
        fn use_link(&mut self, _: multi_streams_http::NewLink) {}
    }
    struct Http(Arc<Mutex<Vec<Instant>>>);
    impl multi_streams_http::Http for Http {
        fn probe(
            &self,
            _: LinkRequest,
        ) -> multi_streams_types::future::BoxFuture<
            'static,
            Result<multi_streams_types::state::Probe, Error>,
        > {
            Box::pin(async { Err(Error::other("not here")) })
        }
        fn same_file(
            &self,
            _: multi_streams_http::SameFileRequest,
        ) -> multi_streams_types::future::BoxFuture<'static, SameFile> {
            Box::pin(async { SameFile::Same })
        }
        fn transfer(
            &self,
            _: multi_streams_http::HttpJob,
        ) -> Box<dyn multi_streams_http::HttpTransfer> {
            Box::new(Slow {
                ends: None,
                runs: self.0.clone(),
            })
        }
    }

    let rig = Rig::new();
    let runs = Arc::new(Mutex::new(Vec::new()));
    let mut parts = rig.parts();
    let made = runs.clone();
    parts.http = Arc::new(move |_| Arc::new(Http(made.clone())));
    let mut app = App::over(Engine::start(parts).unwrap());
    let id = app.start(rig.request(1));
    app.settle();
    let paused = Instant::now();
    app.done(Command::Pause(id));
    // It shows at once, whatever the workers do.
    app.until_paused(id);
    assert!(paused.elapsed() < WIND_DOWN / 2);
    app.done(Command::Resume(id));
    app.until_status(id, |s| *s == DownloadStatus::Downloading);
    app.settle();
    let runs = runs.lock().unwrap().clone();
    assert_eq!(runs.len(), 2);
    assert!(runs[1] - paused >= WIND_DOWN);

    let cancelled = Instant::now();
    let done = app.engine.send(Command::Cancel(id));
    app.settle();
    // A worker could still be writing to it.
    assert_eq!(names_in(&rig.out()), ["file-1.bin.multi"]);
    app.wait(done).unwrap();
    assert!(cancelled.elapsed() >= WIND_DOWN);
    assert!(names_in(&rig.out()).is_empty());
}

#[test]
fn recycling_an_old_entry_spares_whatever_else_has_its_name_by_now() {
    let rig = Rig::new();
    let mut app = rig.start();
    let old = app.start(rig.request(1));
    app.until_finished(old);
    let path = rig.out().join("file-1.bin");
    let moved = rig.out().join("moved.bin");
    fs::rename(&path, &moved).unwrap();
    // Another download of the very same file.
    let new = app.start(rig.request(1));
    assert_eq!(
        app.until_finished(new).info.destination_path,
        Some(path.clone())
    );
    let recycled = |rig: &Rig| {
        let calls = rig.shell.take_calls().into_iter();
        let recycled = calls.filter(|call| matches!(call, ShellCall::Recycle(_)));
        recycled.collect::<Vec<_>>()
    };
    recycled(&rig);
    let remove = |app: &App, id| app.send(Command::Remove { id, recycle: true });
    assert!(remove(&app, old).is_err());
    assert_eq!(recycled(&rig), []);
    assert_eq!(remove(&app, new), Ok(Reply::Done));
    assert_eq!(recycled(&rig), [ShellCall::Recycle(vec![path.clone()])]);
    // A folder of that name is no better.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(remove(&app, old).is_err());
    // And its own is still known after a restart, once it is back.
    fs::remove_dir(&path).unwrap();
    fs::rename(&moved, &path).unwrap();
    app.quit();
    let app = rig.start();
    assert_eq!(remove(&app, old), Ok(Reply::Done));
    assert_eq!(recycled(&rig), [ShellCall::Recycle(vec![path])]);
}
