//! The manager with the real transfer and the real FTP engine, against the imitated servers of a
//! PS5 on this PC. What they do in detail is tested in their own crates; this is that all of it fits
//! together, over restarts of the app and of the server too.

use multi_streams_ftp::FtpEngine;
use multi_streams_net::fakes::FakeConnector;
use multi_streams_testkit::ftp::{
    Action, Config, Fault, Flavor, Handle, Login, Trigger, UploadEnd, start,
};
use multi_streams_types::engine::ServersCommand;
use multi_streams_types::error::ErrorKind;
use multi_streams_types::ids::ServerId;
use multi_streams_types::remote::{
    FilesAtOnce, RemotePath, ServerAddress, ServerDraft, ServerPlace,
};
use multi_streams_types::state::{Details, Secret};
use multi_streams_types::upload::{
    Answer, CheckAgain, IfExists, Leftover, QuestionKind, UploadResult,
};
use sha2::{Digest, Sha256};

use super::uploads::{draft, has, name, path, upload};
use super::*;

const BOTH: [Flavor; 2] = [Flavor::FtpSrv023, Flavor::EtaHen25b];
const SIZE: u64 = 6_000_000;

struct Console {
    rig: Rig,
    server: Handle,
}

/// What the server has under its folder, with `/` between the names.
fn files_in(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
            } else {
                let path = entry.path();
                let below = path.strip_prefix(root).unwrap().to_string_lossy();
                found.push(below.replace('\\', "/"));
            }
        }
    }
    found.sort();
    found
}

impl Console {
    fn new(flavor: Flavor, change: impl FnOnce(&mut Config)) -> Self {
        let mut rig = Rig::new();
        rig.timings.uploads = UploadTimings {
            connect: Duration::from_millis(1000),
            stall: Duration::from_millis(1500),
            reply: Duration::from_millis(1000),
            old_writer: Duration::from_millis(1500),
            pause: Duration::from_millis(1000),
            settle: Duration::from_millis(100),
            missing: [50, 100, 200].map(Duration::from_millis),
            retry: [50, 100, 200, 300, 300].map(Duration::from_millis),
            progress: Duration::from_millis(50),
            give_back: Duration::from_millis(800),
            recover: Duration::from_secs(60),
        };
        let root = rig.folder.join("console");
        fs::create_dir_all(root.join("data")).unwrap();
        let mut config = Config::new(flavor, root);
        change(&mut config);
        let server = start(config).unwrap();
        Self { rig, server }
    }

    fn root(&self) -> PathBuf {
        self.rig.folder.join("console")
    }

    fn start(&self) -> App {
        let mut parts = self.rig.parts();
        parts.connector = Arc::new(FakeConnector::default());
        parts.ftp = Arc::new(|services| Arc::new(FtpEngine::new(services)));
        App::over(Engine::start(parts).unwrap())
    }

    fn add(&self, app: &App) -> ServerId {
        let draft = Box::new(ServerDraft {
            address: ServerAddress::ftp("console", self.server.port()),
            ..draft(None)
        });
        match app.send(Command::Servers(ServersCommand::Save { id: None, draft })) {
            Ok(Reply::Server(id)) => id,
            other => panic!("{other:?}"),
        }
    }

    fn whole(&self, name: &str, size: u64) {
        assert_whole(&self.root().join(name), size);
    }

    fn slowly(&self, bytes: Option<u64>) {
        self.server.configure(|config| config.throttle = bytes);
    }
}

fn some_sent(app: &mut App, id: DownloadId) {
    app.until("some of it", |s| {
        s.download(id).is_some_and(|d| d.info.bytes_downloaded > 0)
    });
}

#[test]
fn a_file_and_a_folder_get_there_whole() {
    for flavor in BOTH {
        let console = Console::new(flavor, |_| {});
        let rig = &console.rig;
        let single = rig.source("Größe & co.pkg", SIZE);
        rig.source("game/a.bin", 1_200_000);
        rig.source("game/sub/b #1.bin", 70_000);
        rig.source("game/sub/deep/empty", 0);
        let game = single.with_file_name("game");
        let own = rig.own();
        let mut app = console.start();
        let server = console.add(&app);
        let one = app.upload(upload(server, &single, "/data"));
        let many = app.upload(upload(server, &game, "/data/games"));
        // Only what is in the user's folder is made, not where it goes.
        app.until_status(many, |s| {
            matches!(s, DownloadStatus::Failed { error, resumable: true }
                if error.kind() == ErrorKind::RemoteNotFound)
        });
        app.done(Command::MakeRemoteFolder(ServerPlace {
            server,
            folder: path("/data/games"),
            network: None,
        }));
        app.done(Command::Resume(many));
        let entry = app.until_finished(one);
        app.until_finished(many);
        assert_eq!(entry.info.bytes_downloaded, SIZE);
        assert_eq!(
            files_in(&console.root()),
            [
                "data/Größe & co.pkg",
                "data/games/game/a.bin",
                "data/games/game/sub/b #1.bin",
                "data/games/game/sub/deep/empty",
            ],
            "{flavor:?}"
        );
        console.whole("data/Größe & co.pkg", SIZE);
        console.whole("data/games/game/a.bin", 1_200_000);
        console.whole("data/games/game/sub/b #1.bin", 70_000);
        app.until("who answered", |s| s.servers[0].greeting.is_some());

        // Looked at again, it is still there, and nothing is sent.
        let before = console.server.counters().bytes_received;
        let how = CheckAgain {
            whole: true,
            server_restarted: false,
        };
        app.done(Command::CheckUpload { id: one, how });
        let entry = app.until_finished(one);
        let Details::Upload(details) = &entry.details else {
            panic!("{entry:?}");
        };
        let text = details.files[0].result.unwrap().text("console");
        assert!(text.contains("Whole file checked"), "{text}");
        assert_eq!(console.server.counters().bytes_received, before);
        app.quit();
        assert_eq!(rig.own(), own);
    }
}

#[test]
fn after_a_restart_it_goes_on_from_what_the_server_has() {
    for flavor in BOTH {
        let console = Console::new(flavor, |config| config.throttle = Some(3_000_000));
        let rig = &console.rig;
        let source = rig.source("a.pkg", SIZE);
        let mut app = console.start();
        let server = console.add(&app);
        let id = app.upload(upload(server, &source, "/data"));
        some_sent(&mut app, id);
        app.quit();
        let there = files_in(&console.root());
        assert!(there[0].ends_with(".multi-part"), "{there:?}");
        let mut app = console.start();
        console.slowly(None);
        app.done(Command::Resume(id));
        app.until_finished(id);
        assert_eq!(files_in(&console.root()), ["data/a.pkg"]);
        console.whole("data/a.pkg", SIZE);
        let uploads = console.server.counters().uploads;
        let last = uploads.last().unwrap();
        assert!(last.start > 0, "{flavor:?}: {uploads:?}");
        app.quit();
    }
}

#[test]
fn broken_connections_and_a_console_that_is_off_leave_no_gap() {
    for flavor in BOTH {
        let console = Console::new(flavor, |_| {});
        let rig = &console.rig;
        let source = rig.source("a.pkg", SIZE);
        let mut app = console.start();
        let server = console.add(&app);
        console.server.add_fault(Fault::once(
            Trigger::UploadBytes(1_500_000),
            Action::DropConnection,
        ));
        // Off for longer than it keeps its place.
        console.server.add_fault(Fault::once(
            Trigger::UploadBytes(2_000_000),
            Action::Restart(Duration::from_millis(3000)),
        ));
        let id = app.upload(upload(server, &source, "/data"));
        app.until("its wait", |s| {
            s.download(id).is_some_and(|d| match &d.transfer {
                Transfer::Upload(upload) => upload.details.waiting.is_some(),
                _ => false,
            })
        });
        // Meanwhile others have its place.
        app.at_once(1);
        let web = app.start(rig.request(1));
        app.until_finished(web);
        // It comes back by itself.
        app.until_finished(id);
        console.whole("data/a.pkg", SIZE);
        assert_eq!(files_in(&console.root()), ["data/a.pkg"]);
        app.quit();
    }
}

#[test]
fn a_file_that_is_there_is_replaced_only_after_a_yes() {
    for flavor in BOTH {
        for replace in [false, true] {
            let console = Console::new(flavor, |_| {});
            let rig = &console.rig;
            let source = rig.source("a.pkg", 700_000);
            let theirs = console.root().join("data").join("a.pkg");
            fs::write(&theirs, "theirs").unwrap();
            let app = console.start();
            let server = console.add(&app);
            let mut app = app;
            let id = app.upload(upload(server, &source, "/data"));
            app.until_question(id);
            assert_eq!(fs::read(&theirs).unwrap(), b"theirs");
            app.quit();
            let mut app = console.start();
            let question = app.until_question(id);
            assert!(matches!(question.kind, QuestionKind::NameTaken { .. }));
            let answer = match replace {
                true => Answer::Replace,
                false => Answer::KeepBoth,
            };
            app.answer(id, &question, answer);
            app.until_finished(id);
            if replace {
                assert_eq!(files_in(&console.root()), ["data/a.pkg"], "{flavor:?}");
                console.whole("data/a.pkg", 700_000);
            } else {
                let both = ["data/a (1).pkg", "data/a.pkg"];
                assert_eq!(files_in(&console.root()), both, "{flavor:?}");
                assert_eq!(fs::read(&theirs).unwrap(), b"theirs");
                console.whole("data/a (1).pkg", 700_000);
            }
            app.quit();
        }
    }
}

#[test]
fn a_folder_goes_under_the_name_the_user_gives_it() {
    for flavor in BOTH {
        let console = Console::new(flavor, |_| {});
        let rig = &console.rig;
        rig.source("game/sub/b.bin", 700_000);
        let game = rig.folder.join("own").join("game");
        fs::create_dir_all(console.root().join("data/game")).unwrap();
        fs::write(console.root().join("data/game/theirs"), "theirs").unwrap();
        let mut app = console.start();
        let server = console.add(&app);
        let id = app.upload(upload(server, &game, "/data"));
        let question = app.until_question(id);
        assert!(matches!(question.kind, QuestionKind::FolderTaken { .. }));
        app.answer(id, &question, Answer::NewName(name("new")));
        let entry = app.until_finished(id);
        assert_eq!(entry.info.file_name, "new");
        let files = files_in(&console.root());
        assert_eq!(files, ["data/game/theirs", "data/new/sub/b.bin"]);
        // The kept list has the new name too.
        let Ok(Reply::Plan(plan)) = app.send(Command::UploadPlan(id)) else {
            panic!("no plan");
        };
        assert_eq!(plan.files[0].folder, path("/data/new/sub"));
        app.quit();
    }
}

/// Both servers replace a file without a word.
#[test]
fn two_uploads_of_one_name_never_replace_each_other() {
    for flavor in BOTH {
        for if_exists in [IfExists::KeepBoth, IfExists::Ask] {
            let console = Console::new(flavor, |_| {});
            let rig = &console.rig;
            let sources = [
                rig.source("x/save.bin", 5_000),
                rig.source("y/save.bin", 5_000),
            ];
            fs::write(&sources[1], [7; 5_000]).unwrap();
            // While the first gets its name, the second looks whether it is free.
            console.server.add_fault(Fault::once(
                Trigger::Command("RNTO".into()),
                Action::Stall(Some(Duration::from_millis(300))),
            ));
            let mut app = console.start();
            let server = console.add(&app);
            let ids = sources.each_ref().map(|source| {
                let mut request = upload(server, source, "/data");
                request.if_exists = if_exists;
                app.upload(request)
            });
            if if_exists == IfExists::Ask {
                let question = |s: &Snapshot, id| match &s.download(id)?.transfer {
                    Transfer::Upload(upload) => upload.details.question.clone(),
                    _ => None,
                };
                app.until("one question", |s| {
                    ids.iter().any(|id| question(s, *id).is_some())
                        && ids.iter().any(|id| finished(s, *id).is_some())
                });
                for id in ids {
                    if let Some(question) = question(app.state(), id) {
                        assert!(matches!(question.kind, QuestionKind::NameTaken { .. }));
                        app.answer(id, &question, Answer::KeepBoth);
                    }
                }
            }
            for id in ids {
                app.until_finished(id);
            }
            let there = files_in(&console.root());
            assert_eq!(there, ["data/save (1).bin", "data/save.bin"], "{flavor:?}");
            let read = |name: &str| fs::read(console.root().join(name)).unwrap();
            let mut data = [read(&there[0]), read(&there[1])];
            data.sort();
            let mut sent = sources.each_ref().map(|source| fs::read(source).unwrap());
            sent.sort();
            assert!(data == sent, "{flavor:?} {if_exists:?}");
            app.quit();
        }
    }
}

#[test]
fn a_server_that_lets_it_in_but_takes_nothing_gets_no_place_for_ever() {
    let troubles = [
        ("STOR", "550 Input/output error"),
        ("PASV", "425 Can't open data connection"),
    ];
    for (command, reply) in troubles {
        let console = Console::new(Flavor::FtpSrv023, |_| {});
        let source = console.rig.source("a.pkg", 700_000);
        let mut app = console.start();
        app.at_once(1);
        let server = console.add(&app);
        console.server.add_fault(Fault::always(
            Trigger::Command(command.into()),
            Action::Reply(reply.into()),
        ));
        let id = app.upload(upload(server, &source, "/data"));
        let web = app.start(console.rig.request(1));
        app.until_finished(web);
        // It is still there, and goes on once it can.
        console.server.clear_faults();
        app.until_finished(id);
        console.whole("data/a.pkg", 700_000);
        app.quit();
    }
}

#[test]
fn a_login_refused_in_the_middle_is_asked_about_and_not_tried_again() {
    for flavor in BOTH {
        let console = Console::new(flavor, |config| {
            config.throttle = Some(2_000_000);
            config.login = Login::Password {
                user: "me".into(),
                pass: "hunter2-SECRET".into(),
            };
        });
        let source = console.rig.source("a.pkg", SIZE);
        let mut app = console.start();
        let draft = Box::new(ServerDraft {
            address: ServerAddress {
                user: "me".into(),
                ..ServerAddress::ftp("console", console.server.port())
            },
            ..draft(Some("hunter2-SECRET"))
        });
        let save = Command::Servers(ServersCommand::Save { id: None, draft });
        let Ok(Reply::Server(server)) = app.send(save) else {
            panic!("no server");
        };
        let id = app.upload(upload(server, &source, "/data"));
        some_sent(&mut app, id);
        // Another password from now on, and the line breaks.
        console
            .server
            .configure(|config| config.login = Login::Refuse);
        let logins = || {
            let commands = console.server.counters().commands;
            commands.iter().filter(|c| c.starts_with("USER")).count()
        };
        let before = logins();
        let at = console.server.counters().bytes_received + 300_000;
        console.server.add_fault(Fault::once(
            Trigger::UploadBytes(at),
            Action::DropConnection,
        ));
        let question = app.until_question(id);
        assert!(matches!(question.kind, QuestionKind::LogIn { .. }));
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(
            logins() - before,
            1,
            "{flavor:?} {:#?}",
            console.server.counters().commands
        );
        app.quit();
    }
}

#[test]
fn a_file_that_grew_before_its_turn_is_not_called_damaged_later() {
    let console = Console::new(Flavor::FtpSrv023, |config| {
        config.throttle = Some(3_000_000)
    });
    let first = console.rig.source("game/a.bin", 1_500_000);
    let second = console.rig.source("game/b.bin", 700_000);
    let mut app = console.start();
    let server = console.add(&app);
    let mut request = upload(server, first.parent().unwrap(), "/data");
    request.files_at_once = FilesAtOnce::fixed(1).unwrap();
    let id = app.upload(request);
    some_sent(&mut app, id);
    fs::write(&second, content(0, 900_000)).unwrap();
    console.slowly(None);
    app.until_finished(id);
    console.whole("data/game/b.bin", 900_000);
    app.quit();
    let mut app = console.start();
    let how = CheckAgain {
        whole: true,
        server_restarted: true,
    };
    app.done(Command::CheckUpload { id, how });
    app.until_finished(id);
    app.quit();
}

#[test]
fn a_file_of_a_folder_that_grew_before_its_turn_ends_well_after_a_restart() {
    let console = Console::new(Flavor::FtpSrv023, |config| {
        config.throttle = Some(3_000_000)
    });
    let first = console.rig.source("game/a.bin", 1_500_000);
    let second = console.rig.source("game/b.bin", 3_000_000);
    let mut app = console.start();
    let server = console.add(&app);
    let mut request = upload(server, first.parent().unwrap(), "/data");
    request.files_at_once = FilesAtOnce::fixed(1).unwrap();
    let id = app.upload(request);
    some_sent(&mut app, id);
    fs::write(&second, content(0, 4_000_000)).unwrap();
    app.until("the second", |s| {
        s.download(id)
            .is_some_and(|d| d.info.bytes_downloaded > 2_500_000)
    });
    app.quit();
    let mut app = console.start();
    console.slowly(None);
    app.done(Command::Resume(id));
    let entry = app.until_finished(id);
    assert_eq!(entry.info.bytes_downloaded, 5_500_000);
    console.whole("data/game/b.bin", 4_000_000);
    app.quit();
    // Its list knows what was sent, so nobody calls the file damaged.
    let mut app = console.start();
    let how = CheckAgain {
        whole: true,
        server_restarted: true,
    };
    app.done(Command::CheckUpload { id, how });
    app.until_finished(id);
    app.quit();
}

#[test]
fn a_check_that_had_nothing_to_compare_with_says_so() {
    let console = Console::new(Flavor::FtpSrv023, |_| {});
    let source = console.rig.source("a.pkg", 700_000);
    let mut app = console.start();
    let server = console.add(&app);
    let id = app.upload(upload(server, &source, "/data"));
    let before = app.until_finished(id);
    fs::write(&source, "another one").unwrap();
    let how = CheckAgain {
        whole: true,
        server_restarted: false,
    };
    app.done(Command::CheckUpload { id, how });
    app.until("the word", |s| {
        s.notices
            .iter()
            .any(|notice| notice.text.contains("couldn’t be compared"))
    });
    let after = app.until_finished(id);
    let result = |entry: &FinishedDownload| match &entry.details {
        Details::Upload(details) => details.files[0].result,
        other => panic!("{other:?}"),
    };
    assert_eq!(result(&after), result(&before));
    app.quit();
}

/// So many files, each of them begun, at a server that is slow to take them.
fn many_begun(console: &Console, app: &mut App, count: u8) -> DownloadId {
    for number in 0..count {
        let name = format!("game/{number}.bin");
        console.rig.source(&name, 3_000_000);
    }
    let game = console.rig.folder.join("own").join("game");
    let server = console.add(app);
    let mut request = upload(server, &game, "/data");
    request.files_at_once = FilesAtOnce::fixed(count).unwrap();
    let id = app.upload(request);
    app.until("all to begin", |s| {
        let download = s.download(id);
        download.is_some_and(|d| match &d.transfer {
            Transfer::Upload(upload) => {
                let files = upload.details.files.iter();
                files.filter(|file| file.confirmed > 0).count() == usize::from(count)
            }
            _ => false,
        })
    });
    id
}

#[test]
fn a_silent_server_is_not_asked_for_every_file_of_a_stopped_folder() {
    let took = |count| {
        let console = Console::new(Flavor::FtpSrv023, |c| c.throttle = Some(300_000));
        let mut app = console.start();
        let id = many_begun(&console, &mut app, count);
        console
            .server
            .add_fault(Fault::always(Trigger::Greeting, Action::Stall(None)));
        let began = Instant::now();
        let leftover = Leftover::Delete;
        let stopped = app.send(Command::StopUpload { id, leftover });
        let took = began.elapsed();
        assert!(matches!(stopped, Ok(Reply::Stopped(Some(_)))));
        console.server.release_stalls();
        app.quit();
        took
    };
    let (one, many) = (took(1), took(8));
    assert!(many < one + Duration::from_secs(3), "{one:?} {many:?}");
}

#[test]
fn stopped_for_good_it_stays_stopped_though_multi_streams_quits_at_once() {
    for files in [1, 8] {
        let console = Console::new(Flavor::FtpSrv023, |c| c.throttle = Some(300_000));
        let mut app = console.start();
        // What the schedule began goes on by itself after a restart.
        app.set(super::queue::schedule(11, 13));
        let id = many_begun(&console, &mut app, files);
        let leftover = Leftover::Delete;
        let stopping = app.engine.send(Command::StopUpload { id, leftover });
        app.quit();
        drop(stopping);
        console.slowly(None);
        let sent = |console: &Console| console.server.counters().count("STOR");
        let before = sent(&console);
        let mut app = console.start();
        app.until("it to go", |s| s.downloads.is_empty());
        assert_eq!(files_in(&console.root()), [""; 0]);
        assert_eq!(sent(&console), before);
        app.quit();
    }
}

#[test]
fn a_silent_upload_does_not_cost_the_count_of_the_data_used() {
    let mut console = Console::new(Flavor::FtpSrv023, |c| c.throttle = Some(1_000_000));
    // As in the app.
    console.rig.timings.save_usage = Duration::from_secs(10);
    console.rig.timings.uploads.pause = Duration::from_secs(10);
    console.rig.timings.uploads.stall = Duration::from_secs(45);
    let source = console.rig.source("a.pkg", 30_000_000);
    let mut app = console.start();
    let server = console.add(&app);
    console.server.add_fault(Fault::once(
        Trigger::UploadBytes(1_000_000),
        Action::Stall(None),
    ));
    let id = app.upload(upload(server, &source, "/data"));
    some_sent(&mut app, id);
    std::thread::sleep(Duration::from_secs(2));
    let limits = console.rig.limits.lock().unwrap().clone().unwrap();
    limits.take(&"Ethernet".into(), 77_000_000);
    drop(limits);
    app.quit();
    console.server.release_stalls();
    let app = console.start();
    let used = app.state().usage.get(&NetworkId::from("Ethernet")).copied();
    assert_eq!(used, Some(77_000_000));
    app.quit();
}

#[test]
fn stopped_for_good_its_unfinished_file_is_deleted() {
    for flavor in BOTH {
        let console = Console::new(flavor, |config| config.throttle = Some(3_000_000));
        let rig = &console.rig;
        let source = rig.source("a.pkg", SIZE);
        let own = rig.own();
        fs::write(console.root().join("data").join("b.pkg"), "theirs").unwrap();
        let mut app = console.start();
        let server = console.add(&app);
        let mut request = upload(server, &source, "/data");
        request.if_exists = IfExists::KeepBoth;
        let id = app.upload(request);
        some_sent(&mut app, id);
        let leftover = Leftover::Delete;
        let stopped = app.send(Command::StopUpload { id, leftover });
        assert_eq!(stopped, Ok(Reply::Stopped(None::<RemotePath>)));
        app.until("it to go", |s| s.downloads.is_empty());
        assert_eq!(files_in(&console.root()), ["data/b.pkg"], "{flavor:?}");
        app.quit();
        assert_eq!(rig.own(), own);
    }
}

#[test]
fn a_login_that_is_asked_for_goes_on_with_the_upload() {
    let console = Console::new(Flavor::FtpSrv023, |config| {
        config.login = Login::Password {
            user: "you".into(),
            pass: "hunter2-SECRET".into(),
        };
    });
    let rig = &console.rig;
    let source = rig.source("a.pkg", 700_000);
    let mut app = console.start();
    let server = console.add(&app);
    let id = app.upload(upload(server, &source, "/data"));
    let question = app.until_question(id);
    assert!(matches!(question.kind, QuestionKind::LogIn { .. }));
    let answer = Answer::LogIn {
        user: "you".into(),
        password: Secret::new("hunter2-SECRET"),
        remember: true,
    };
    app.answer(id, &question, answer);
    app.until_finished(id);
    console.whole("data/a.pkg", 700_000);
    assert!(app.state().servers[0].has_password);
    app.quit();
    assert!(!has(&rig.kept(), "hunter2-SECRET"));
}

// --- many of them -------------------------------------------------------------------------------

/// The same numbers for the same seed (splitmix64).
struct Dice(u64);

impl Dice {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % limit
    }
}

/// Lets it repair what an old connection did to the finished file, which it asks about first.
fn result_of(app: &mut App, id: DownloadId) -> UploadResult {
    // If the last word on a short one never comes, it is waited for as long as a slow line could
    // take: half a minute.
    let end = Instant::now() + Duration::from_secs(90);
    while finished(app.state(), id).is_none() {
        assert!(Instant::now() < end, "no end: {:#?}", app.state());
        let question = app.state().download(id).and_then(|d| match &d.transfer {
            Transfer::Upload(upload) => upload.details.question.clone(),
            _ => None,
        });
        if let Some(question) = question {
            assert_eq!(question.kind, QuestionKind::DamagedLater);
            app.answer(id, &question, Answer::GoOn);
        }
        app.settle();
    }
    match app.until_finished(id).details {
        Details::Upload(details) => details.files[0].result.unwrap(),
        other => panic!("{other:?}"),
    }
}

/// One upload with up to four things going wrong in it. How it was called at first.
fn with_trouble(seed: u64) -> UploadResult {
    let mut dice = Dice(seed);
    let flavor = BOTH[(seed % 2) as usize];
    let console = Console::new(flavor, |config| config.throttle = Some(6_000_000));
    // The size of what is sent, and no two alike.
    let size = 3_000_000 + dice.below(1_500_000);
    let source = console.rig.source("a.pkg", size);
    let mut faults = Vec::new();
    for _ in 0..1 + dice.below(3) {
        // Always more than is lost below: if nothing is left it asks, and that is tested elsewhere.
        let at = Trigger::UploadBytes(500_000 + dice.below(size / 2));
        let action = match dice.below(10) {
            0 => Action::DropData,
            // The imitated server closes it in good order while it still writes. ftpsrv never does:
            // it does that only once it is through, which is taken as proof (08, 11.3).
            1 if flavor == Flavor::EtaHen25b => Action::DropControl,
            2 => Action::DropConnection,
            1 | 3 => Action::Mute,
            4 => Action::Restart(Duration::from_millis(50 + dice.below(400))),
            // The old connection, which wakes up any time later.
            _ => Action::Stall(Some(Duration::from_millis(1500 + dice.below(7000)))),
        };
        faults.push(Fault::once(at, action));
    }
    let lost = dice.below(400_000);
    match dice.below(4) {
        0 => faults.push(Fault::once(Trigger::UploadAborted, Action::LoseTail(lost))),
        1 => faults.push(Fault::once(Trigger::UploadAborted, Action::ZeroTail(lost))),
        _ => {}
    }
    let quits_after = (dice.below(2) == 0).then(|| 500_000 + dice.below(size / 2));
    println!("{seed}: {flavor:?}, {size} bytes, quits after {quits_after:?}, {faults:?}");
    for fault in faults {
        console.server.add_fault(fault);
    }
    let mut app = console.start();
    let server = console.add(&app);
    let id = app.upload(upload(server, &source, "/data"));
    if let Some(bytes) = quits_after {
        app.until("some of it", |s| {
            finished(s, id).is_some()
                || s.download(id)
                    .is_some_and(|d| d.info.bytes_downloaded >= bytes)
        });
        app.quit();
        app = console.start();
        if finished(app.state(), id).is_none() {
            app.done(Command::Resume(id));
        }
    }
    let first = result_of(&mut app, id);
    // Every old connection has done what it does by then.
    assert!(console.server.wait_for(PATIENCE, |counters| {
        let mut uploads = counters.uploads.iter();
        uploads.all(|upload| upload.end != UploadEnd::Running)
    }));
    std::thread::sleep(Duration::from_millis(50));
    let there = console.server.counters().uploads;
    let there: Vec<_> = there.iter().map(|u| (u.start, u.received, u.end)).collect();
    println!("{seed}: {first:?} {there:?}");
    // What hasn't happened by now would hit the repair.
    console.server.clear_faults();
    let mut now = first;
    // Checked, repaired if need be, and then checked once more: a repair takes an old connection
    // for possible again.
    for _ in 0..2 {
        if now.is_settled() {
            break;
        }
        let how = CheckAgain {
            whole: true,
            server_restarted: true,
        };
        app.done(Command::CheckUpload { id, how });
        app.until("the check", |s| finished(s, id).is_none());
        now = result_of(&mut app, id);
    }
    assert!(now.is_settled(), "{seed}: {first:?}, then {now:?}");
    console.whole("data/a.pkg", size);
    assert_eq!(files_in(&console.root()), ["data/a.pkg"], "{seed}");
    // Zero only as long as nothing had got there.
    let mut has_some = false;
    for upload in console.server.counters().uploads {
        assert!(upload.start > 0 || !has_some, "{seed}: it began again");
        has_some |= upload.received > 400_000;
    }
    app.quit();
    first
}

/// `MULTI_STREAMS_SEEDS` sets another count, for a longer look.
#[test]
fn whatever_goes_wrong_what_is_called_settled_is_whole() {
    let seeds = std::env::var("MULTI_STREAMS_SEEDS").ok();
    let seeds = seeds.map_or(24, |count| count.parse().unwrap());
    let next = std::sync::atomic::AtomicU64::new(0);
    let settled = std::sync::atomic::AtomicU64::new(0);
    let order = std::sync::atomic::Ordering::Relaxed;
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, order);
                    if seed >= seeds {
                        return;
                    }
                    if with_trouble(seed).is_settled() {
                        settled.fetch_add(1, order);
                    }
                }
            });
        }
    });
    println!("{settled:?} of {seeds} were settled at once");
}

/// `MULTI_STREAMS_FILES` sets another count, for a longer look.
#[test]
fn a_folder_of_many_small_files_and_a_large_one_with_cuts() {
    let count = std::env::var("MULTI_STREAMS_FILES").ok();
    let count: u64 = count.map_or(300, |count| count.parse().unwrap());
    std::thread::scope(|scope| {
        for flavor in BOTH {
            scope.spawn(move || {
                let console = Console::new(flavor, |_| {});
                let rig = &console.rig;
                let large = rig.source("game/large.bin", SIZE);
                let size = |number: u64| 100 + number * 7 % 3000;
                for number in 0..count {
                    rig.source(&format!("game/{}/{number}", number % 20), size(number));
                }
                for (command, skip) in [("PASV", 40), ("STOR", 90), ("RNTO", 150), ("SIZE", 300)] {
                    let trigger = Trigger::Command(command.into());
                    let fault = Fault::once(trigger, Action::DropConnection);
                    console.server.add_fault(fault.after(skip));
                }
                let cut = Trigger::UploadBytes(2_000_000);
                let restart = Action::Restart(Duration::from_millis(200));
                console.server.add_fault(Fault::once(cut, restart));
                let mut app = console.start();
                let server = console.add(&app);
                let mut request = upload(server, large.parent().unwrap(), "/data");
                request.files_at_once = FilesAtOnce::fixed(8).unwrap();
                let id = app.upload(request);
                let began = Instant::now();
                let done = |s: &Snapshot| match s.download(id).map(|d| &d.transfer) {
                    Some(Transfer::Upload(upload)) => {
                        u64::from(upload.details.progress.as_ref().unwrap().done)
                    }
                    _ => count + 1,
                };
                let until = |app: &mut App, files: u64| {
                    while done(app.state()) < files {
                        assert!(began.elapsed() < Duration::from_secs(600));
                        app.settle();
                    }
                };
                until(&mut app, count / 2);
                println!("{flavor:?}: half of them in {:?}", began.elapsed());
                app.quit();
                let mut app = console.start();
                app.done(Command::Resume(id));
                until(&mut app, count + 1);
                app.until_finished(id);
                println!("{flavor:?}: all in {:?}", began.elapsed());
                console.whole("data/game/large.bin", SIZE);
                for number in 0..count {
                    let name = format!("data/game/{}/{number}", number % 20);
                    console.whole(&name, size(number));
                }
                assert_eq!(files_in(&console.root()).len() as u64, count + 1);
                // None was sent again once it had its name: so none got it twice.
                let commands = console.server.counters().commands;
                let mut names: Vec<_> = commands
                    .iter()
                    .filter(|line| line.starts_with("RNTO"))
                    .collect();
                let all = names.len() as u64;
                names.sort();
                names.dedup();
                assert_eq!(names.len() as u64, count + 1);
                // The one whose rename was cut off may have asked twice.
                assert!(all <= count + 9, "{all} renames");
                app.quit();
            });
        }
    });
}

fn sha(path: &Path) -> Vec<u8> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut fs::File::open(path).unwrap(), &mut hasher).unwrap();
    hasher.finalize().to_vec()
}

/// etaHEN can't start between 2 and 4 GiB. Run it with `--profile gui`.
#[test]
#[ignore = "it sends 4.6 GiB, twice, which takes minutes in a debug build"]
fn past_2_and_4_gib_it_goes_on_too() {
    use std::io::{Seek, SeekFrom, Write};
    const GIB: u64 = 1 << 30;
    for flavor in BOTH {
        let console = Console::new(flavor, |config| config.sparse_files = true);
        let source = console.rig.source("a.pkg", 0);
        multi_streams_testkit::ftp::make_sparse(&source).unwrap();
        let mut file = fs::File::options().write(true).open(&source).unwrap();
        let size = 4 * GIB + 600_000_007;
        // Something to tell each place by, and nothing on the disk between.
        for at in (0..size).step_by(16 << 20) {
            file.seek(SeekFrom::Start(at)).unwrap();
            file.write_all(&at.to_le_bytes().repeat(512)).unwrap();
        }
        file.set_len(size).unwrap();
        drop(file);
        // The first connection, and then the second.
        for (sent, skip) in [(3 * GIB + 5, 0), (GIB + GIB / 3, 1)] {
            let at = Trigger::UploadBytes(sent);
            let fault = Fault::once(at, Action::DropConnection);
            console.server.add_fault(fault.after(skip));
        }
        let mut app = console.start();
        let server = console.add(&app);
        let id = app.upload(upload(server, &source, "/data"));
        let began = Instant::now();
        while finished(app.state(), id).is_none() {
            assert!(began.elapsed() < Duration::from_secs(600));
            app.settle();
        }
        let uploads = console.server.counters().uploads;
        println!("{flavor:?} in {:?}: {uploads:#?}", began.elapsed());
        assert!(uploads.len() >= 3);
        // etaHEN too goes on right there, though it can't be told to start at such a place.
        assert_eq!(uploads[1].start, uploads[0].received);
        assert_eq!(sha(&console.root().join("data/a.pkg")), sha(&source));
        app.quit();
    }
}
