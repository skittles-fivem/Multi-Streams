//! Uploads, with a pretend server but real files and records. In every one of these the user's own
//! file is compared at the end: see [`Rig::source`].

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use multi_streams_transfer::fakes::Fault;
use multi_streams_transfer::session::SessionError;
use multi_streams_types::engine::{LinkRequest, QueueStep, ServersCommand};
use multi_streams_types::error::ErrorKind;
use multi_streams_types::fakes::ShellCall;
use multi_streams_types::ids::ServerId;
use multi_streams_types::remote::{
    FilesAtOnce, Greeting, RemoteName, RemotePath, ResumeSupport, ServerAddress, ServerDraft,
    ServerLogin, ServerPlace,
};
use multi_streams_types::settings::PasswordChange;
use multi_streams_types::state::{Details, NetworkPreference, Secret};
use multi_streams_types::transfer::HostAction;
use multi_streams_types::upload::{
    Answer, CheckAgain, FileState, IfExists, Leftover, Question, QuestionId, QuestionKind,
    UploadDetails, UploadRequest, UploadStep, WaitReason,
};

use super::*;

const HOST: &str = "ps5.test";
const PASSWORD: &str = "hunter2-SECRET";
/// Two and a half pieces.
const LONG: u64 = 2_500_000;

pub fn path(path: &str) -> RemotePath {
    RemotePath::parse(path).unwrap()
}

pub fn name(name: &str) -> RemoteName {
    RemoteName::new(name).unwrap()
}

pub fn draft(password: Option<&str>) -> ServerDraft {
    ServerDraft {
        name: "PS5".into(),
        address: ServerAddress {
            user: "me".into(),
            ..ServerAddress::ftp(HOST, 2121)
        },
        password: password.map(|password| PasswordChange::Set(Secret::new(password))),
        start_folder: path("/data"),
        files_at_once: FilesAtOnce::Auto,
    }
}

impl Rig {
    /// A file of the user's own, outside the folder for downloads.
    pub fn source(&self, name: &str, size: u64) -> PathBuf {
        let path = self.home().join("own").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content(0, size)).unwrap();
        path
    }

    /// Everything in the user's own folder: name, bytes, and when it was last written to.
    pub fn own(&self) -> Vec<(PathBuf, Vec<u8>, std::time::SystemTime)> {
        let mut found = Vec::new();
        let mut folders = vec![self.home().join("own")];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                match entry.file_type().unwrap().is_dir() {
                    true => folders.push(entry.path()),
                    false => found.push((
                        entry.path(),
                        fs::read(entry.path()).unwrap(),
                        entry.metadata().unwrap().modified().unwrap(),
                    )),
                }
            }
        }
        found.sort();
        found
    }

    /// Every byte this engine has put on the disk, but for the user's own files.
    pub fn kept(&self) -> Vec<u8> {
        let mut all = Vec::new();
        let mut folders = vec![self.data(), self.out()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
                match entry.file_type().unwrap().is_dir() {
                    true => folders.push(entry.path()),
                    false => all.extend(fs::read(entry.path()).unwrap_or_default()),
                }
            }
        }
        all
    }
}

pub fn has(bytes: &[u8], what: &str) -> bool {
    bytes
        .windows(what.len())
        .any(|part| part == what.as_bytes())
}

impl App {
    pub fn server(&mut self, password: Option<&str>) -> ServerId {
        let draft = Box::new(draft(password));
        match self.send(Command::Servers(ServersCommand::Save { id: None, draft })) {
            Ok(Reply::Server(id)) => id,
            other => panic!("{other:?}"),
        }
    }

    pub fn upload(&mut self, request: UploadRequest) -> DownloadId {
        let reply = self.send(Command::StartUpload(Box::new(request)));
        let Ok(Reply::Started(id)) = reply else {
            panic!("{reply:?}");
        };
        self.catch_up();
        id
    }

    pub fn details(&mut self, id: DownloadId) -> &UploadDetails {
        match &self.download(id).transfer {
            Transfer::Upload(upload) => &upload.details,
            other => panic!("{other:?}"),
        }
    }

    pub fn until_question(&mut self, id: DownloadId) -> Question {
        let question = |s: &Snapshot| match &s.download(id)?.transfer {
            Transfer::Upload(upload) => upload.details.question.clone(),
            _ => None,
        };
        self.until("a question", |s| question(s).is_some());
        question(self.state()).unwrap()
    }

    fn until_sent(&mut self, id: DownloadId, bytes: u64) {
        self.until("those bytes", |s| {
            s.download(id)
                .is_some_and(|d| d.info.bytes_downloaded == bytes)
        });
    }

    fn until_waiting(&mut self, id: DownloadId, waits: bool) {
        self.until("its wait", |s| match s.download(id).map(|d| &d.transfer) {
            Some(Transfer::Upload(upload)) => upload.details.waiting.is_some() == waits,
            _ => !waits,
        });
    }

    pub fn answer(&self, id: DownloadId, question: &Question, answer: Answer) {
        let question = question.id;
        self.done(Command::Answer {
            id,
            question,
            answer,
        });
    }

    fn refused(&self, command: Command) -> String {
        let error = self.send(command).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{error}");
        error.user_text().to_owned()
    }
}

pub fn upload(server: ServerId, source: &Path, folder: &str) -> UploadRequest {
    UploadRequest {
        source: source.to_owned(),
        server,
        folder: path(folder),
        name: name(source.file_name().unwrap().to_str().unwrap()),
        if_exists: IfExists::Ask,
        check_whole: false,
        files_at_once: FilesAtOnce::Auto,
        networks: vec!["Wi-Fi".into()],
    }
}

fn closed() -> Fault {
    let error = Error::new(ErrorKind::ConnectionRefused, "Nobody answers");
    Fault::Closed(SessionError::Connection(error))
}

fn give_back() -> HostAction {
    let error = Error::new(ErrorKind::ConnectionRefused, "Nobody answers");
    HostAction::GiveBackPlace {
        reason: WaitReason::Server(error),
    }
}

fn ask(kind: QuestionKind, file: Option<u32>) -> HostAction {
    HostAction::Ask {
        question: Question {
            id: QuestionId(7),
            file,
            kind,
        },
    }
}

/// No call of the desktop that could touch or show anything but `own`.
fn touches_nothing(calls: &[ShellCall], own: &Path) {
    for call in calls {
        match call {
            ShellCall::Recycle(files) => panic!("recycled {files:?}"),
            ShellCall::Reveal(path) | ShellCall::Open(path) => assert_eq!(path, own),
            _ => {}
        }
    }
}

#[test]
fn a_file_goes_whole_and_into_the_history_and_stays_as_it_was() {
    let rig = Rig::new();
    let source = rig.source("Größe & co.pkg", LONG);
    let own = rig.own();
    let mut app = rig.start();
    let server = app.server(Some(PASSWORD));
    let id = app.upload(upload(server, &source, "/data/x"));
    let entry = app.until_finished(id);
    let there = rig
        .ftp
        .server
        .file(&path("/data/x/Größe & co.pkg"))
        .unwrap();
    assert!(there == content(0, LONG));
    assert_eq!(rig.ftp.server.files().len(), 1);
    let calls = rig.ftp.take_calls();
    assert_eq!(calls, ["reset", "saved", "stop Finished"]);
    assert_eq!(entry.info.destination_path, None);
    assert_eq!(entry.file, None);
    assert_eq!(entry.info.bytes_downloaded, LONG);
    assert!(!entry.info.url.contains("me"), "{}", entry.info.url);
    let Details::Upload(details) = &entry.details else {
        panic!("{entry:?}");
    };
    assert_eq!(details.source(), Some(&source));
    assert_eq!(rig.manifests(), [""; 0]);

    // Show and open mean the user's file, and nothing may recycle it.
    assert_eq!(app.send(Command::Reveal(id)), Ok(Reply::Shown(true)));
    assert_eq!(app.send(Command::Open(id)), Ok(Reply::Shown(true)));
    app.refused(Command::Remove { id, recycle: true });
    let calls = rig.shell.take_calls();
    let shown = |call: &&ShellCall| matches!(call, ShellCall::Reveal(_) | ShellCall::Open(_));
    assert_eq!(calls.iter().filter(shown).count(), 2);
    touches_nothing(&calls, &source);
    let toasts = calls.iter().filter_map(|call| match call {
        ShellCall::Toast(toast) => Some((&*toast.title, &*toast.body)),
        _ => None,
    });
    let said = "Größe & co.pkg: Uploaded. Size and last part checked.";
    assert_eq!(Vec::from_iter(toasts), [("Uploaded", said)]);
    app.done(Command::Remove { id, recycle: false });
    app.until("it to go", |s| s.history.is_empty());
    app.quit();
    assert_eq!(rig.own(), own);
    assert!(rig.ftp.server.has(&path("/data/x/Größe & co.pkg")));
    // The password is nowhere in the clear, the log included.
    assert!(!rig.log().is_empty());
    assert!(!has(&rig.kept(), PASSWORD));
}

#[test]
fn a_folder_is_one_upload_with_a_plan_that_outlives_it() {
    let rig = Rig::new();
    rig.source("game/a.bin", 1_200_000);
    rig.source("game/sub/b.bin", 700_000);
    rig.source("game/sub/deep/c.bin", 0);
    let own = rig.own();
    let source = rig.home().join("own").join("game");
    fs::create_dir(source.join("empty")).unwrap();
    let mut app = rig.start();
    let seen = app.send(Command::LookAtSource(source.clone())).unwrap();
    let Reply::Source(summary) = seen else {
        panic!("{seen:?}");
    };
    assert_eq!((summary.files, summary.bytes), (3, 1_900_000));
    assert!(summary.is_folder);
    assert_eq!(summary.name, Some(name("game")));
    let server = app.server(None);
    rig.ftp.hold(Some(1));
    let id = app.upload(upload(server, &source, "/data"));
    app.until_sent(id, 1_000_000);
    app.done(Command::SetFilesAtOnce {
        id,
        files: FilesAtOnce::fixed(8).unwrap(),
    });
    assert!(rig.ftp.take_calls().contains(&"files 8".to_owned()));
    let plan = |app: &App| match app.send(Command::UploadPlan(id)).unwrap() {
        Reply::Plan(plan) => plan,
        other => panic!("{other:?}"),
    };
    let folders: Vec<_> = plan(&app).folders.iter().map(|f| f.to_string()).collect();
    assert_eq!(
        folders,
        [
            "/data/game",
            "/data/game/empty",
            "/data/game/sub",
            "/data/game/sub/deep"
        ]
    );
    // Quit in the middle: it goes on with what is left.
    app.quit();
    let mut app = rig.start();
    let progress = app.details(id).progress.clone().unwrap();
    assert_eq!(progress.files_at_once.count(), 8);
    assert_eq!(app.download(id).info.bytes_downloaded, 1_000_000);
    rig.ftp.hold(None);
    app.done(Command::Resume(id));
    let entry = app.until_finished(id);
    assert_eq!(entry.info.bytes_downloaded, 1_900_000);
    assert_eq!(rig.ftp.server.files().len(), 3);
    let whole = rig.ftp.server.file(&path("/data/game/a.bin")).unwrap();
    assert!(whole == content(0, 1_200_000));
    app.quit();
    let mut app = rig.start();
    assert!(
        plan(&app)
            .files
            .iter()
            .all(|f| matches!(f.state, FileState::Done { .. }))
    );
    // Once it is off the list its plan goes too.
    let kept = rig.data().join("finished-uploads");
    assert_eq!(names_in(&kept), [id.to_string()]);
    app.done(Command::ClearHistory);
    app.catch_up();
    assert_eq!(names_in(&kept), [""; 0]);
    assert!(app.send(Command::UploadPlan(id)).is_err());
    app.quit();
    assert_eq!(rig.own(), own);
}

#[test]
fn nothing_is_sent_past_a_mark_that_could_not_be_saved() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let mut app = rig.start();
    let server = app.server(None);
    app.at_once(1);
    rig.http.hold(Some(0));
    let first = app.start(rig.request(1));
    let id = app.upload(upload(server, &source, "/data"));
    // In line, and its record can't be written from here on.
    app.settle();
    let record = rig.manifest(id);
    let lock = super::disk::lock(&record);
    app.done(Command::Pause(first));
    let failed = |s: &DownloadStatus| {
        matches!(
            s,
            DownloadStatus::Failed {
                resumable: true,
                ..
            }
        )
    };
    app.until_status(id, failed);
    assert_eq!(rig.ftp.server.files(), [""; 0]);
    assert_eq!(rig.ftp.take_calls(), [""; 0]);
    drop(lock);
    app.done(Command::Resume(id));
    app.until_finished(id);

    // The same in the middle of a run.
    rig.source("game/a.bin", 700_000);
    rig.source("game/b.bin", 700_000);
    rig.ftp.take_calls();
    rig.ftp.hold(Some(0));
    let game = rig.home().join("own").join("game");
    let id = app.upload(upload(server, &game, "/data"));
    let mut calls = Vec::new();
    let end = Instant::now() + PATIENCE;
    while calls.len() < 2 && Instant::now() < end {
        app.settle();
        calls.extend(rig.ftp.take_calls());
    }
    assert_eq!(calls, ["reset", "saved"]);
    let lock = super::disk::lock(&rig.manifest(id));
    rig.ftp.hold(None);
    app.until_status(id, failed);
    assert_eq!(rig.ftp.take_calls(), ["not saved", "stop Failed"]);
    let sent = rig.ftp.server.files();
    assert_eq!(sent, ["/data/a.pkg", "/data/game/a.bin"]);
    drop(lock);
    app.done(Command::Resume(id));
    app.until_finished(id);
    app.quit();
}

#[test]
fn a_question_survives_a_restart_and_takes_one_answer() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let own = rig.own();
    let theirs = path("/data/a.pkg");
    rig.ftp.server.put(&theirs, "theirs");
    let mut app = rig.start();
    let server = app.server(None);
    let id = app.upload(upload(server, &source, "/data"));
    app.until_question(id);
    app.until_paused(id);
    app.quit();
    let mut app = rig.start();
    let question = app.until_question(id);
    assert!(matches!(
        question.kind,
        QuestionKind::NameTaken { size: Some(6), .. }
    ));
    app.until_paused(id);
    app.refused(Command::Resume(id));
    let say = |question: QuestionId, answer: Answer| Command::Answer {
        id,
        question,
        answer,
    };
    // Another question's answer, and one that this one hasn't got.
    app.refused(say(QuestionId(question.id.0 + 1), Answer::Replace));
    app.refused(say(question.id, Answer::StartAgain));
    app.answer(id, &question, Answer::KeepBoth);
    app.refused(say(question.id, Answer::Replace));
    app.until_finished(id);
    assert_eq!(rig.ftp.server.files(), ["/data/a (1).pkg", "/data/a.pkg"]);
    assert_eq!(rig.ftp.server.file(&theirs).unwrap(), b"theirs");
    let entry = finished(app.state(), id).unwrap();
    assert_eq!(entry.info.file_name, "a (1).pkg");
    assert!(entry.info.url.ends_with("/data/a%20%281%29.pkg"));
    app.quit();
    assert_eq!(rig.own(), own);
}

#[test]
fn a_folder_that_is_there_already_gets_the_name_the_user_gives_it() {
    let rig = Rig::new();
    rig.source("game/sub/b.bin", 700_000);
    let source = rig.home().join("own").join("game");
    let mut app = rig.start();
    let server = app.server(None);
    let kind = QuestionKind::FolderTaken { name: name("game") };
    rig.ftp.fail_next(ask(kind, None));
    rig.ftp.hold(Some(0));
    let id = app.upload(upload(server, &source, "/data"));
    let question = app.until_question(id);
    app.answer(id, &question, Answer::NewName(name("new")));
    app.quit();
    // The pretend transfer leaves the name to the manager; what is on the disk is what counts.
    let app = rig.start();
    let Ok(Reply::Plan(plan)) = app.send(Command::UploadPlan(id)) else {
        panic!("no plan");
    };
    assert_eq!(plan.folders, [path("/data/new"), path("/data/new/sub")]);
    assert_eq!(plan.files[0].folder, path("/data/new/sub"));
    app.quit();
}

#[test]
fn a_typed_password_is_used_and_kept_only_if_the_user_says_so() {
    for remember in [false, true] {
        let rig = Rig::new();
        let source = rig.source("a.pkg", LONG);
        let mut app = rig.start();
        let server = app.server(None);
        rig.ftp
            .fail_next(ask(QuestionKind::LogIn { refused: false }, None));
        rig.ftp.hold(Some(1));
        let id = app.upload(upload(server, &source, "/data"));
        let question = app.until_question(id);
        let login = |password: &str| Answer::LogIn {
            user: "you".into(),
            password: Secret::new(password),
            remember,
        };
        // It would be a second command.
        let error = app.refused(Command::Answer {
            id,
            question: question.id,
            answer: login("x\r\nDELE SECRET"),
        });
        assert!(!error.contains("SECRET"));
        app.answer(id, &question, login(PASSWORD));
        app.until_sent(id, 1_000_000);
        let calls = rig.ftp.take_calls();
        let at = |call: &str| calls.iter().position(|c| c == call).unwrap();
        assert!(at("login") < at("answer LogIn"));
        assert!(at("answer LogIn") < calls.iter().rposition(|c| c == "reset").unwrap());
        app.until("the server", |s| s.servers[0].has_password == remember);
        let view = app.state().servers[0].clone();
        assert_eq!(view.address.user, if remember { "you" } else { "me" });
        app.quit();
        assert!(!has(&rig.kept(), PASSWORD));
        assert_eq!(has(&rig.kept(), "fake:TERCES"), remember);
        let mut app = rig.start();
        assert_eq!(app.state().servers[0].has_password, remember);
        // What was typed for one upload is gone, and the server's own login is used again.
        app.done(Command::Resume(id));
        rig.ftp.hold(None);
        app.until_finished(id);
        app.quit();
    }
}

#[test]
fn uploads_that_wait_or_ask_keep_no_place_from_others() {
    let rig = Rig::new();
    let sources = ["a.pkg", "b.pkg", "c.pkg"].map(|name| rig.source(name, LONG));
    let own = rig.own();
    let mut app = rig.start();
    app.at_once(2);
    let server = app.server(None);
    rig.ftp.server.fault(closed());
    rig.ftp.server.put(&path("/data/c.pkg"), "theirs");
    rig.ftp.fail_next(give_back());
    let first = app.upload(upload(server, &sources[0], "/data"));
    app.until_waiting(first, true);
    rig.ftp.fail_next(give_back());
    let second = app.upload(upload(server, &sources[1], "/data"));
    app.until_waiting(second, true);
    let third = app.upload(upload(server, &sources[2], "/data"));
    app.until_question(third);
    // One place only from here on, and a web download gets it.
    app.at_once(1);
    let web = app.start(rig.request(1));
    app.until_finished(web);
    rig.ftp.take_calls();
    app.settle();
    for id in [first, second] {
        let is_queued = |s: &DownloadStatus| matches!(s, DownloadStatus::Queued { .. });
        app.until_status(id, is_queued);
        assert!(app.details(id).waiting.is_some());
    }
    // Nobody has begun a run to find out.
    assert_eq!(rig.ftp.take_calls(), [""; 0]);
    // While something else runs, one that could go on takes no place from it.
    rig.http.hold(Some(0));
    let web = app.start(rig.request(2));
    rig.ftp.server.heal();
    app.until_waiting(first, false);
    app.until_waiting(second, false);
    app.settle();
    assert_eq!(app.download(web).info.status, DownloadStatus::Downloading);
    assert_eq!(rig.ftp.take_calls(), [""; 0]);
    rig.http.hold(None);
    app.until_finished(web);
    app.until_finished(first);
    app.until_finished(second);
    app.quit();
    assert_eq!(rig.own(), own);
    assert!(rig.ftp.server.file(&path("/data/b.pkg")).unwrap() == content(0, LONG));
}

/// Its server lets it in each time, and then takes nothing.
#[test]
fn an_upload_that_ran_in_vain_lets_others_go_first() {
    let mut rig = Rig::new();
    rig.timings.uploads.give_back = Duration::from_millis(1500);
    let source = rig.source("a.pkg", LONG);
    let mut app = rig.start();
    app.at_once(1);
    let server = app.server(None);
    rig.http.hold(Some(0));
    let mut waits = Vec::new();
    rig.ftp.fail_next(give_back());
    let id = app.upload(upload(server, &source, "/data"));
    let webs = [1, 2, 3].map(|number| app.start(rig.request(number)));
    for web in webs.into_iter().take(2) {
        // Another one is in line all the time.
        app.until_status(web, |s| *s == DownloadStatus::Downloading);
        let began = Instant::now();
        app.until_waiting(id, false);
        waits.push(began.elapsed());
        rig.ftp.fail_next(give_back());
        app.done(Command::Pause(web));
        app.until_paused(web);
        app.until_waiting(id, true);
    }
    println!("{waits:?}");
    // The first time it is only looked whether the server is there.
    assert!(waits[1] > Duration::from_millis(1000), "{waits:?}");
    // With nobody else in line it need not wait.
    rig.http.hold(None);
    app.until_finished(webs[2]);
    let began = Instant::now();
    app.until_finished(id);
    assert!(began.elapsed() < Duration::from_millis(1500));
    app.quit();
}

#[test]
fn a_network_without_data_left_is_used_for_nothing() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let mut app = rig.start();
    let limit = NetworkPreference {
        data_limit: NonZeroU64::new(1_000),
        ..NetworkPreference::default()
    };
    let server = app.server(None);
    rig.ftp.hold(Some(1));
    let id = app.upload(upload(server, &source, "/data"));
    app.until_sent(id, 1_000_000);
    app.done(Command::Pause(id));
    app.until_paused(id);
    let limits = ["Wi-Fi", "Ethernet"].map(|id| (id.into(), limit.clone()));
    app.set(SettingsPatch {
        network_preferences: Some(BTreeMap::from(limits)),
        ..SettingsPatch::default()
    });
    let place = |network: Option<&str>| ServerPlace {
        server,
        folder: path("/data"),
        network: network.map(Into::into),
    };
    let used = rig.limits.lock().unwrap().clone().unwrap();
    used.take(&"Wi-Fi".into(), 1_000);
    app.done(Command::MakeRemoteFolder(place(None)));
    app.refused(Command::MakeRemoteFolder(place(Some("Wi-Fi"))));
    used.take(&"Ethernet".into(), 1_000);
    app.refused(Command::MakeRemoteFolder(place(None)));
    app.refused(Command::ListRemote(place(None)));
    rig.ftp.server.take_calls();
    // What is there stays, and the user is told where.
    let leftover = Leftover::Delete;
    let left = app.send(Command::StopUpload { id, leftover });
    assert!(matches!(left, Ok(Reply::Stopped(Some(_)))), "{left:?}");
    assert_eq!(rig.ftp.server.take_calls(), [""; 0]);
    app.quit();
}

#[test]
fn a_wait_ends_with_the_user_the_network_or_the_file() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let mut timings = quick();
    // Too long to happen in this test.
    timings.uploads.retry = [Duration::from_secs(100); 5];
    let rig = Rig { timings, ..rig };
    let mut app = rig.start();
    let server = app.server(None);
    rig.ftp.server.fault(closed());
    rig.ftp.fail_next(give_back());
    let id = app.upload(upload(server, &source, "/data"));
    app.until_waiting(id, true);
    // Resume tries at once.
    rig.ftp.fail_next(give_back());
    app.done(Command::Resume(id));
    app.until("both runs", |_| {
        rig.ftp.take_calls().contains(&"stop Paused".to_owned())
    });
    app.settle();
    app.until_waiting(id, true);
    // Paused, it waits no more.
    app.done(Command::Pause(id));
    app.until_paused(id);
    assert!(app.details(id).waiting.is_none());
    rig.ftp.server.heal();
    // Its file is in another program's hands.
    let in_use = fs::OpenOptions::new().append(true).open(&source).unwrap();
    rig.ftp.fail_next(HostAction::GiveBackPlace {
        reason: WaitReason::SourceInUse(source.clone()),
    });
    app.done(Command::Resume(id));
    app.until_waiting(id, true);
    app.settle();
    let networks = |ids: &[(&str, u8)]| ids.iter().map(|(id, last)| network(id, *last)).collect();
    rig.networks.set(networks(&[("Wi-Fi", 1), ("Ethernet", 9)]));
    app.settle();
    assert!(app.details(id).waiting.is_some());
    drop(in_use);
    // A network that changes is as good as any time to look again.
    rig.networks
        .set(networks(&[("Wi-Fi", 1), ("Ethernet", 10)]));
    app.until_finished(id);
    app.quit();
}

#[test]
fn a_wait_comes_back_after_a_restart_if_the_schedule_had_started_it() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let mut app = rig.start();
    app.set(super::queue::schedule(11, 13));
    let server = app.server(None);
    rig.ftp.server.fault(closed());
    rig.ftp.fail_next(give_back());
    let id = app.upload(upload(server, &source, "/data"));
    app.until_waiting(id, true);
    app.quit();
    let mut app = rig.start();
    assert!(app.details(id).waiting.is_some());
    rig.ftp.server.heal();
    app.until_finished(id);
    app.quit();
}

#[test]
fn no_command_touches_the_users_file() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let own = rig.own();
    let mut app = rig.start();
    let server = app.server(None);
    rig.ftp.hold(Some(1));
    let id = app.upload(upload(server, &source, "/data"));
    app.until_sent(id, 1_000_000);
    app.refused(Command::Cancel(id));
    app.refused(Command::Remove { id, recycle: true });
    app.settle();
    assert_eq!(app.download(id).info.status, DownloadStatus::Downloading);
    for force in [false, true] {
        app.refused(Command::Relink {
            id,
            link: LinkRequest {
                url: url(1),
                browser: None,
            },
            force,
        });
    }
    assert_eq!(app.send(Command::Reveal(id)), Ok(Reply::Shown(true)));
    app.done(Command::SetStreams {
        id,
        streams: Streams::Auto,
    });
    // A transfer that says that what is on the disk is worthless is wrong.
    rig.ftp.fail_next(HostAction::FailDownload {
        error: Error::other("Something"),
        discard: true,
    });
    rig.ftp.hold(None);
    app.until_status(id, |s| {
        matches!(
            s,
            DownloadStatus::Failed {
                resumable: true,
                ..
            }
        )
    });
    app.settle();
    assert_eq!(rig.own(), own);
    app.quit();
    let mut app = rig.start();
    app.refused(Command::Cancel(id));
    app.done(Command::Remove { id, recycle: false });
    app.until("it to go", |s| s.downloads.is_empty());
    app.quit();
    assert_eq!(rig.own(), own);
    touches_nothing(&rig.shell.take_calls(), &source);
    assert_eq!(rig.manifests(), [""; 0]);
    assert_eq!(names_in(&rig.out()), [""; 0]);
}

#[test]
fn stopped_for_good_only_its_own_unfinished_file_goes_and_only_if_wanted() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let own = rig.own();
    rig.ftp.server.put(&path("/data/other.pkg"), "theirs");
    let mut app = rig.start();
    let server = app.server(None);
    let partial = path("/data/.a.pkg.fake0000.multi-part");
    let start = |app: &mut App| {
        rig.ftp.hold(Some(1));
        let id = app.upload(upload(server, &source, "/data"));
        app.until_sent(id, 1_000_000);
        id
    };
    let stop = |app: &mut App, id, leftover| {
        let reply = app.send(Command::StopUpload { id, leftover });
        app.until("it to go", |s| s.downloads.is_empty());
        reply
    };
    let id = start(&mut app);
    let left = Ok(Reply::Stopped(Some(partial.clone())));
    assert_eq!(stop(&mut app, id, Leftover::Keep), left);
    assert!(rig.ftp.server.has(&partial));
    rig.ftp.server.take(&partial);

    let id = start(&mut app);
    let stopped = stop(&mut app, id, Leftover::Delete);
    assert_eq!(stopped, Ok(Reply::Stopped(None)));
    assert_eq!(rig.ftp.server.files(), ["/data/other.pkg"]);

    // Larger than what was sent: it isn't ours, and stays.
    let id = start(&mut app);
    app.done(Command::Pause(id));
    rig.ftp.server.put(&partial, vec![1; LONG as usize + 1]);
    assert_eq!(stop(&mut app, id, Leftover::Delete), left);
    assert!(rig.ftp.server.has(&partial));
    rig.ftp.server.take(&partial);

    // The server is off: the row goes all the same, and the file is named.
    let id = start(&mut app);
    rig.ftp.server.fault(closed());
    assert_eq!(stop(&mut app, id, Leftover::Delete), left);
    let leftover = Leftover::Keep;
    assert!(app.send(Command::StopUpload { id, leftover }).is_err());
    // And a download isn't stopped by this.
    rig.http.hold(Some(0));
    let web = app.start(rig.request(1));
    app.refused(Command::StopUpload {
        id: web,
        leftover: Leftover::Delete,
    });
    app.quit();
    assert_eq!(rig.own(), own);
    assert_eq!(rig.manifests(), [web.to_string()]);
}

#[test]
fn the_same_file_to_the_same_place_is_the_same_upload() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let mut app = rig.start();
    let server = app.server(None);
    rig.ftp.hold(Some(0));
    let request = upload(server, &source, "/data");
    // At once, so that neither knows of the other.
    let twice = [0, 1].map(|_| {
        let command = Command::StartUpload(Box::new(request.clone()));
        app.engine.send(command)
    });
    let ids = app.wait(async {
        let [one, two] = twice;
        [one.await, two.await]
    });
    assert_eq!(ids[0], ids[1]);
    let Ok(Reply::Started(id)) = ids[0] else {
        panic!("{ids:?}");
    };
    let mut other_case = request.clone();
    other_case.source = source.to_string_lossy().to_uppercase().into();
    assert_eq!(app.upload(other_case), id);
    let elsewhere = app.upload(upload(server, &source, "/other"));
    assert_ne!(elsewhere, id);
    app.catch_up();
    assert_eq!(app.state().downloads.len(), 2);
    app.quit();
    assert_eq!(rig.manifests().len(), 2);
}

#[test]
fn many_asked_for_at_once_wait_in_that_order_and_quitting_is_quick() {
    const MANY: usize = 300;
    let rig = Rig::new();
    let mut app = rig.start();
    let server = app.server(None);
    rig.ftp.hold(Some(0));
    app.at_once(1);
    let first = app.upload(upload(server, &rig.source("first.pkg", 10), "/data"));
    app.until_status(first, |status| *status == DownloadStatus::Downloading);
    // The first of them have the most to read, so that others are done before them.
    let sizes = (0..MANY).map(|n| 10 + 20_000 * (MANY - n) as u64 / MANY as u64);
    let sources: Vec<_> = (sizes.enumerate())
        .map(|(n, size)| rig.source(&format!("{n:03}.pkg"), size))
        .collect();
    let asked: Vec<_> = (sources.iter())
        .map(|source| {
            let request = upload(server, source, "/data");
            app.engine.send(Command::StartUpload(Box::new(request)))
        })
        .collect();
    let ids: Vec<_> = (asked.into_iter())
        .map(|asked| match app.wait(asked) {
            Ok(Reply::Started(id)) => id,
            other => panic!("{other:?}"),
        })
        .collect();
    app.catch_up();
    let place = |id: &DownloadId| match app.state().download(*id).unwrap().info.status {
        DownloadStatus::Queued { place, .. } => place,
        ref other => panic!("{other:?}"),
    };
    let places: Vec<_> = ids.iter().map(place).collect();
    assert!(places.is_sorted_by(|one, next| one < next), "{places:?}");

    let began = Instant::now();
    app.quit();
    let took = began.elapsed();
    println!("{MANY} in line: quit after {took:?}");
    let log = rig.log();
    assert!(!log.contains("without waiting"), "{took:?}: {log}");
    assert_eq!(rig.manifests().len(), MANY + 1);
    let mut app = rig.start();
    app.catch_up();
    assert_eq!(app.state().downloads.len(), MANY + 1);
    app.quit();
}

#[test]
fn what_can_not_be_sent_leaves_nothing_behind() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", 10);
    let mut app = rig.start();
    let server = app.server(None);
    let fails = |app: &App, change: &dyn Fn(&mut UploadRequest)| {
        let mut request = upload(server, &source, "/data");
        change(&mut request);
        let reply = app.send(Command::StartUpload(Box::new(request)));
        reply.unwrap_err().kind()
    };
    let gone = |r: &mut UploadRequest| r.source.set_file_name("gone");
    assert_eq!(fails(&app, &gone), ErrorKind::SourceMissing);
    let relative = |r: &mut UploadRequest| r.source = "a.pkg".into();
    assert_eq!(fails(&app, &relative), ErrorKind::InvalidRequest);
    let nowhere = |r: &mut UploadRequest| r.networks = vec!["Gone".into()];
    assert_eq!(fails(&app, &nowhere), ErrorKind::InvalidRequest);
    app.done(Command::Servers(ServersCommand::Remove(server)));
    assert_eq!(fails(&app, &|_| {}), ErrorKind::InvalidRequest);
    app.catch_up();
    assert!(app.state().downloads.is_empty());
    app.quit();
    assert_eq!(rig.manifests(), [""; 0]);
}

#[test]
fn a_transfer_that_says_it_is_over_is_not_believed_blindly() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let mut app = rig.start();
    let server = app.server(None);
    rig.ftp.fail_next(HostAction::AllEnded);
    let id = app.upload(upload(server, &source, "/data"));
    app.until_status(id, |s| {
        matches!(s, DownloadStatus::Failed { error, resumable: true }
            if error.kind() == ErrorKind::Incomplete)
    });
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert_eq!(rig.ftp.server.files(), ["/data/a.pkg"]);

    // Half a folder is no folder either.
    rig.source("game/a.bin", 700_000);
    rig.source("game/b.bin", 700_000);
    rig.ftp.hold(Some(1));
    let game = rig.home().join("own").join("game");
    let id = app.upload(upload(server, &game, "/data"));
    app.until_sent(id, 700_000);
    app.done(Command::Pause(id));
    app.until_paused(id);
    rig.ftp.fail_next(HostAction::AllEnded);
    app.done(Command::Resume(id));
    app.until_status(id, |s| {
        matches!(s, DownloadStatus::Failed { error, resumable: true }
            if error.kind() == ErrorKind::Incomplete)
    });
    assert!(finished(app.state(), id).is_none());
    app.quit();
}

#[test]
fn a_file_that_has_its_name_is_nothing_left_over() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let mut app = rig.start();
    let server = app.server(None);
    rig.ftp.hold(Some(1));
    let id = app.upload(upload(server, &source, "/data"));
    app.until_sent(id, 1_000_000);
    app.quit();
    {
        // It is being repaired under its own name.
        let store = multi_streams_store::Store::new(&rig.data(), rig.secrets.clone()).unwrap();
        let mut found = store.downloads.load().unwrap();
        let mut record = found.uploads.remove(0).record;
        record.details.files[0].in_place = true;
        store.downloads.save_upload(&record, 1).unwrap();
    }
    rig.ftp.server.put(&path("/data/a.pkg"), "repaired");
    let mut app = rig.start();
    rig.ftp.take_calls();
    let leftover = Leftover::Delete;
    let stopped = app.send(Command::StopUpload { id, leftover });
    assert_eq!(stopped, Ok(Reply::Stopped(None)));
    app.until("it to go", |s| s.downloads.is_empty());
    app.quit();
    assert_eq!(rig.ftp.server.files().len(), 2);
}

#[test]
fn a_failed_file_fails_the_folder_and_is_tried_again() {
    let rig = Rig::new();
    rig.source("game/a.bin", 700_000);
    rig.source("game/b.bin", 700_000);
    let source = rig.home().join("own").join("game");
    let mut app = rig.start();
    let server = app.server(None);
    // Its size is no longer what the plan says.
    rig.ftp.hold(Some(0));
    let id = app.upload(upload(server, &source, "/data"));
    app.done(Command::Pause(id));
    app.settle();
    rig.ftp.fail_next(HostAction::FileEnded {
        index: 1,
        state: FileState::Failed(Error::remote_denied(HOST, &path("/data/game"))),
    });
    rig.ftp.fail_next(HostAction::AllEnded);
    app.done(Command::Resume(id));
    app.until_status(id, |s| match s {
        DownloadStatus::Failed {
            error,
            resumable: true,
        } => error
            .user_text()
            .starts_with("1 file couldn’t be uploaded: "),
        _ => false,
    });
    // It is known after a restart too.
    app.quit();
    let mut app = rig.start();
    rig.ftp.take_calls();
    rig.ftp.hold(None);
    app.done(Command::Resume(id));
    app.until_finished(id);
    assert!(rig.ftp.take_calls().contains(&"retry".to_owned()));
    app.quit();
}

#[test]
fn an_upload_of_which_all_is_skipped_goes_from_the_list() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    rig.ftp.server.put(&path("/data/a.pkg"), "theirs");
    let mut app = rig.start();
    let server = app.server(None);
    let mut request = upload(server, &source, "/data");
    request.if_exists = IfExists::Skip;
    let id = app.upload(request);
    app.until("it to go", |s| s.download(id).is_none());
    app.settle();
    assert!(app.state().history.is_empty());
    app.quit();
    assert_eq!(rig.manifests(), [""; 0]);
    assert_eq!(
        rig.ftp.server.file(&path("/data/a.pkg")).unwrap(),
        b"theirs"
    );
}

#[test]
fn a_finished_upload_is_looked_at_again() {
    let rig = Rig::new();
    let single = rig.source("a.pkg", LONG);
    rig.source("game/a.bin", 700_000);
    let folder = rig.home().join("own").join("game");
    let own = rig.own();
    for source in [single, folder] {
        let mut app = rig.start();
        let server = app.server(None);
        let id = app.upload(upload(server, &source, "/data"));
        app.until_finished(id);
        let before = rig.ftp.server.files();
        app.quit();
        let mut app = rig.start();
        rig.ftp.take_calls();
        rig.ftp.hold(Some(0));
        app.at_once(1);
        rig.http.hold(Some(0));
        let web = app.start(rig.request(1));
        let how = CheckAgain {
            whole: true,
            server_restarted: true,
        };
        app.done(Command::CheckUpload { id, how });
        app.until_status(id, |s| matches!(s, DownloadStatus::Queued { .. }));
        assert!(finished(app.state(), id).is_none());
        // One at a time.
        app.refused(Command::CheckUpload { id, how });
        app.done(Command::Cancel(web));
        let entry = app.until_finished(id);
        assert!(rig.ftp.take_calls().contains(&"check".to_owned()));
        let Details::Upload(details) = &entry.details else {
            panic!("{entry:?}");
        };
        let whole = "Uploaded. Whole file checked.";
        for file in &details.files {
            assert_eq!(file.step, UploadStep::Done);
            assert_eq!(file.result.unwrap().text(HOST), whole);
        }
        assert_eq!(rig.ftp.server.files(), before);
        app.done(Command::ClearHistory);
        app.quit();
        assert_eq!(rig.manifests(), [""; 0]);
        rig.ftp.hold(None);
    }
    assert_eq!(rig.own(), own);
}

#[test]
fn a_folder_without_its_list_is_not_checked_again_and_stays_finished() {
    let rig = Rig::new();
    rig.source("game/a.bin", 700_000);
    let source = rig.home().join("own").join("game");
    let mut app = rig.start();
    let server = app.server(None);
    let id = app.upload(upload(server, &source, "/data"));
    app.until_finished(id);
    fs::remove_dir_all(rig.data().join("finished-uploads")).unwrap();
    let how = CheckAgain::default();
    app.refused(Command::CheckUpload { id, how });
    app.refused(Command::UploadPlan(id));
    app.quit();
    let app = rig.start();
    assert!(finished(app.state(), id).is_some());
    assert!(app.state().downloads.is_empty());
    app.quit();
}

#[test]
fn uploads_count_among_the_transfers_at_once_and_1000_is_no_limit() {
    let rig = Rig::new();
    let mut app = rig.start();
    let server = app.server(None);
    rig.ftp.hold(Some(0));
    rig.http.hold(Some(0));
    app.at_once(2);
    let web = app.start(rig.request(1));
    let ids: Vec<_> = (0..8)
        .map(|number| {
            let source = rig.source(&format!("{number}.pkg"), 1000);
            app.upload(upload(server, &source, "/data"))
        })
        .collect();
    let running = |s: &Snapshot| {
        let all = s.downloads.iter();
        all.filter(|d| d.info.status == DownloadStatus::Downloading)
            .count()
    };
    app.settle();
    assert_eq!(running(app.state()), 2);
    // They can be moved about like any other.
    app.done(Command::StartNext(ids[7]));
    app.done(Command::MoveInQueue {
        id: ids[7],
        to: QueueStep::Later,
    });
    app.done(Command::Pause(web));
    app.until_status(ids[1], |s| *s == DownloadStatus::Downloading);
    app.settle();
    assert_eq!(running(app.state()), 2);
    app.at_once(1000);
    app.until("all of them", |s| running(s) == 8);
    rig.ftp.hold(None);
    for id in ids {
        app.until_finished(id);
    }
    app.quit();
}

#[test]
fn an_upload_follows_its_saved_server_and_outlives_it() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let mut app = rig.start();
    let server = app.server(Some(PASSWORD));
    rig.ftp.hold(Some(1));
    let id = app.upload(upload(server, &source, "/data"));
    app.until_sent(id, 1_000_000);
    app.done(Command::Pause(id));
    app.until("its greeting", |s| s.servers.len() == 1);
    // The console got another address.
    let mut moved = draft(None);
    moved.address.host = "other.test".into();
    let command = ServersCommand::Save {
        id: Some(server),
        draft: Box::new(moved),
    };
    assert_eq!(
        app.send(Command::Servers(command)),
        Ok(Reply::Server(server))
    );
    app.catch_up();
    // The password was for the other one.
    assert!(!app.state().servers[0].has_password);
    rig.ftp.take_calls();
    app.done(Command::Resume(id));
    app.until("the new address", |s| {
        s.download(id)
            .is_some_and(|d| d.info.url == "ftp://other.test:2121/data/a.pkg")
    });
    assert!(rig.ftp.take_calls().contains(&"login".to_owned()));
    app.done(Command::Servers(ServersCommand::Remove(server)));
    app.until("no server", |s| s.servers.is_empty());
    assert_eq!(app.details(id).server, None);
    app.quit();
    let mut app = rig.start();
    assert!(app.state().servers.is_empty());
    assert_eq!(app.details(id).address.host, "other.test");
    rig.ftp.hold(None);
    app.done(Command::Resume(id));
    app.until_finished(id);
    app.quit();
    assert!(!has(&rig.kept(), PASSWORD));
}

#[test]
fn files_that_went_to_another_address_are_told_of() {
    let rig = Rig::new();
    rig.source("game/a.bin", 700_000);
    rig.source("game/b.bin", 700_000);
    let game = rig.home().join("own").join("game");
    let mut app = rig.start();
    let server = app.server(None);
    rig.ftp.hold(Some(1));
    let id = app.upload(upload(server, &game, "/data"));
    app.until_sent(id, 700_000);
    app.done(Command::Pause(id));
    app.until_paused(id);
    let mut moved = draft(None);
    moved.address.host = "other.test".into();
    let command = ServersCommand::Save {
        id: Some(server),
        draft: Box::new(moved),
    };
    app.send(Command::Servers(command)).unwrap();
    rig.ftp.hold(None);
    app.done(Command::Resume(id));
    app.until_finished(id);
    let notices: Vec<_> = app.state().notices.iter().map(|n| &*n.text).collect();
    assert_eq!(
        notices,
        [
            "game goes on at other.test, port 2121. 1 file of it had already gone to ps5.test, port 2121, and won’t be sent again."
        ]
    );
    app.quit();
}

#[test]
fn a_single_file_goes_over_one_network_and_a_folder_over_several() {
    let rig = Rig::new();
    let single = rig.source("a.pkg", LONG);
    rig.source("game/a.bin", 700_000);
    let folder = rig.home().join("own").join("game");
    let mut app = rig.start();
    let server = app.server(None);
    rig.ftp.hold(Some(0));
    for (source, wifi_stays) in [(single, false), (folder, true)] {
        let id = app.upload(upload(server, &source, "/data"));
        app.done(Command::SetNetwork {
            id,
            network: "Ethernet".into(),
            on: true,
        });
        app.until("the network", |s| {
            let download = s.download(id).unwrap();
            is_on(download, "Ethernet") && is_on(download, "Wi-Fi") == wifi_stays
        });
    }
    app.quit();
}

#[test]
fn a_server_is_listed_tested_and_learnt_about() {
    let rig = Rig::new();
    rig.ftp.server.put(&path("/data/a.pkg"), "1");
    rig.ftp.server.wants(ServerLogin {
        address: draft(None).address,
        password: Some(Secret::new(PASSWORD)),
    });
    let mut app = rig.start();
    let server = app.server(None);
    let place = |folder: &str| ServerPlace {
        server,
        folder: path(folder),
        network: None,
    };
    let refused = app.send(Command::ListRemote(place("/data")));
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::LoginRefused);
    let changed = ServersCommand::Save {
        id: Some(server),
        draft: Box::new(draft(Some(PASSWORD))),
    };
    app.send(Command::Servers(changed)).unwrap();
    app.done(Command::MakeRemoteFolder(place("/data/new")));
    app.refused(Command::MakeRemoteFolder(place("/")));
    let listed = app.send(Command::ListRemote(place("/data"))).unwrap();
    let Reply::Listing(listing) = listed else {
        panic!("{listed:?}");
    };
    let names: Vec<_> = listing.entries.iter().map(|e| e.name.to_string()).collect();
    assert_eq!(names, ["a.pkg", "new"]);
    let mut there = place("/data");
    there.network = Some("Gone".into());
    app.refused(Command::ListRemote(there));
    let test = |write| Command::Servers(ServersCommand::Test { id: server, write });
    assert!(matches!(app.send(test(None)), Ok(Reply::Tested(_))));
    app.catch_up();
    let known = |app: &App| app.state().servers[0].resume;
    assert_eq!(known(&app), ResumeSupport::Unknown);
    assert_ne!(app.state().servers[0].greeting, None::<Greeting>);
    app.send(test(Some(path("/data")))).unwrap();
    app.catch_up();
    assert_eq!(known(&app), ResumeSupport::Proven);
    // An upload that finds out otherwise says so, for the ones after it.
    let source = rig.source("b.pkg", LONG);
    rig.ftp.fail_next(ask(QuestionKind::CannotResume, Some(0)));
    let id = app.upload(upload(server, &source, "/data"));
    app.until("the verdict", |s| {
        s.servers[0].resume == ResumeSupport::Refused
    });
    app.quit();
    let mut app = rig.start();
    assert_eq!(known(&app), ResumeSupport::Refused);
    assert!(app.details(id).question.is_some());
    app.quit();
    assert!(!has(&rig.kept(), PASSWORD));
}

#[test]
fn a_server_is_kept_only_once_it_was_reached() {
    let rig = Rig::new();
    rig.ftp.server.wants(ServerLogin {
        address: draft(None).address,
        password: Some(Secret::new(PASSWORD)),
    });
    let mut app = rig.start();
    let connect = |app: &mut App, id, draft| {
        let draft = Box::new(draft);
        let answer = app.send(Command::Servers(ServersCommand::Connect { id, draft }));
        app.catch_up();
        answer
    };
    let refused = connect(&mut app, None, draft(None)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::LoginRefused);
    assert!(app.state().servers.is_empty(), "a wrong one was kept");
    let answer = connect(&mut app, None, draft(Some(PASSWORD)));
    let Ok(Reply::Connected(id, _)) = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(app.state().servers.len(), 1);
    assert_ne!(app.state().servers[0].greeting, None::<Greeting>);
    // The saved password serves for the same login, and stays.
    let mut renamed = draft(None);
    renamed.name = "Other".into();
    let answer = connect(&mut app, Some(id), renamed);
    assert!(matches!(answer, Ok(Reply::Connected(of, _)) if of == id));
    let server = app.state().servers[0].clone();
    assert!(server.name == "Other" && server.has_password);
    // A change that doesn't get there leaves the saved one as it was, and never takes its password
    // to another address.
    let mut moved = draft(None);
    moved.address.user = "somebody".into();
    connect(&mut app, Some(id), moved).unwrap_err();
    assert_eq!(app.state().servers, [server]);
    app.quit();
    assert!(!has(&rig.kept(), PASSWORD));
}

#[test]
fn a_broken_connection_or_a_wake_up_reaches_a_running_upload() {
    let rig = Rig::new();
    let source = rig.source("a.pkg", LONG);
    let mut app = rig.start();
    let server = app.server(None);
    rig.ftp.hold(Some(1));
    let id = app.upload(upload(server, &source, "/data"));
    app.until_sent(id, 1_000_000);
    rig.ftp.take_calls();
    app.done(Command::SystemResumed);
    let calls = rig.ftp.take_calls();
    assert_eq!(calls, ["resumed", "reconnect"]);
    // Its only network goes and comes back. It stays the same upload, and goes on by itself.
    rig.networks.set(vec![network("Ethernet", 2)]);
    app.until("no network", |s| {
        let download = s.download(id).unwrap();
        let mut networks = download.info.networks.iter();
        networks.any(|n| n.status == multi_streams_types::state::NetworkStatus::Offline)
    });
    rig.ftp.hold(None);
    app.settle();
    assert_eq!(app.download(id).info.bytes_downloaded, 1_000_000);
    rig.networks
        .set(vec![network("Wi-Fi", 1), network("Ethernet", 2)]);
    app.until_finished(id);
    assert!(rig.ftp.server.file(&path("/data/a.pkg")).unwrap() == content(0, LONG));
    app.quit();
}
