//! The app is killed at every step of an upload's life. Nothing is lost, sent wrongly or done twice,
//! and the user's own files stay as they were.

use multi_streams_types::engine::Command;
use multi_streams_types::remote::RemotePath;
use multi_streams_types::state::{Details, DownloadStatus};
use multi_streams_types::upload::{Answer, CheckAgain, Leftover, UploadStep};

use super::crash::{kill_at_every_step, play};
use super::uploads::{path, upload};
use super::*;

const SIZES: [(&str, u64); 6] = [
    ("a.pkg", 1_200_000),
    ("b.pkg", 1_100_000),
    ("c.pkg", 1_100_000),
    ("d.pkg", 1_100_000),
    ("game/x.bin", 1_100_000),
    ("game/sub/y.bin", 300_000),
];

/// The pretend server is gone with the process, so what it has is put on the disk, as it was in that
/// moment.
fn keep_server(rig: &Rig) {
    let to = rig.home().join("remote");
    for (number, file) in rig.ftp.server.files().iter().enumerate() {
        let data = rig.ftp.server.file(&path(file)).unwrap_or_default();
        fs::create_dir_all(&to).unwrap();
        fs::write(to.join(format!("{number}.name")), file).unwrap();
        fs::write(to.join(format!("{number}.data")), data).unwrap();
    }
}

fn read_server(rig: &Rig) {
    let from = rig.home().join("remote");
    for number in 0.. {
        let Ok(name) = fs::read_to_string(from.join(format!("{number}.name"))) else {
            return;
        };
        let data = fs::read(from.join(format!("{number}.data"))).unwrap();
        rig.ftp.server.put(&path(&name), data);
    }
}

/// One file is paused, resumed, finished and looked at again; one asks for a name; one is stopped
/// for good; a folder goes in two runs; one stays half done.
fn live(rig: &Rig) {
    for (name, size) in SIZES {
        rig.source(name, size);
    }
    let own = |name: &str| rig.home().join("own").join(name);
    let note = |id: DownloadId| {
        let started = rig.home().join("started");
        let known = fs::read_to_string(&started).unwrap_or_default();
        fs::write(started, format!("{known}{id}\n")).unwrap();
        id
    };
    rig.ftp.server.put(&path("/data/b.pkg"), "theirs");
    let mut app = rig.start();
    let server = app.server(None);
    let half = |app: &mut App, id| {
        app.until("the first piece", |s| {
            s.download(id)
                .is_some_and(|d| d.info.bytes_downloaded >= 1_000_000)
        });
    };
    rig.ftp.hold(Some(1));
    let a = note(app.upload(upload(server, &own("a.pkg"), "/data")));
    half(&mut app, a);
    app.done(Command::Pause(a));
    app.until_paused(a);
    app.done(Command::Resume(a));
    rig.ftp.hold(None);
    app.until_finished(a);
    app.done(Command::CheckUpload {
        id: a,
        how: CheckAgain::default(),
    });
    app.until_finished(a);

    let b = note(app.upload(upload(server, &own("b.pkg"), "/data")));
    let question = app.until_question(b);
    app.answer(b, &question, Answer::KeepBoth);
    app.until_finished(b);

    rig.ftp.hold(Some(1));
    // Not noted: it is to go.
    let c = app.upload(upload(server, &own("c.pkg"), "/data"));
    half(&mut app, c);
    app.send(Command::StopUpload {
        id: c,
        leftover: Leftover::Delete,
    })
    .unwrap();

    rig.ftp.hold(Some(2));
    let game = note(app.upload(upload(server, &own("game"), "/data")));
    app.until("a whole file", |s| {
        s.download(game).is_some_and(|d| match &d.transfer {
            Transfer::Upload(u) => u.details.progress.as_ref().is_some_and(|p| p.done == 1),
            _ => false,
        })
    });
    app.done(Command::Pause(game));
    app.until_paused(game);
    app.done(Command::Resume(game));
    rig.ftp.hold(None);
    app.until_finished(game);

    rig.ftp.hold(Some(1));
    let d = note(app.upload(upload(server, &own("d.pkg"), "/data")));
    half(&mut app, d);
    app.quit();
    keep_server(rig);
}

#[test]
#[ignore = "it is started by the other test, to be killed"]
fn the_uploader_that_dies() {
    let Some(folder) = std::env::var_os("MULTI_STREAMS_ENGINE_CRASH_FOLDER") else {
        return;
    };
    play(Path::new(&folder), live, keep_server);
}

fn recover(folder: &Path, when: &str) {
    let rig = Rig::over(folder.to_owned());
    read_server(&rig);
    let kept = rig.data().join("downloads");
    let is_stopped = fs::read_dir(kept).into_iter().flatten().any(|download| {
        let stopped = download.unwrap().path();
        stopped.join("stopped").exists() && stopped.join("manifest.json").exists()
    });
    let mut app = rig.start();
    if is_stopped {
        // It goes by itself, however far that had got.
        app.until("it to go", |s| {
            s.downloads.iter().all(|d| d.info.file_name != "c.pkg")
        });
    }
    let notices = &app.state().notices;
    assert!(notices.is_empty(), "{when}: {notices:?}");
    // Nobody was told of one that isn't known any more.
    let known: Vec<_> = {
        let state = app.state();
        let unfinished = state.downloads.iter().map(Download::id);
        let history = state.history.iter().map(|entry| entry.info.id);
        unfinished.chain(history).collect()
    };
    let started = fs::read_to_string(folder.join("started")).unwrap_or_default();
    for id in started.lines() {
        let id = id.parse().unwrap();
        assert!(known.contains(&id), "{when}: {id} is lost");
    }
    let left: Vec<_> = app.state().downloads.iter().map(Download::id).collect();
    for id in left {
        let download = app.download(id);
        let is_paused = matches!(download.info.status, DownloadStatus::Paused { .. });
        assert!(is_paused, "{when}: {:?}", download.info.status);
        if download.info.file_name == "c.pkg" {
            assert!(!is_stopped, "{when}");
            // The user had said so.
            let leftover = Leftover::Delete;
            app.send(Command::StopUpload { id, leftover }).unwrap();
            app.until("it to go", |s| s.download(id).is_none());
            continue;
        }
        // The real transfer looks on the server first, and sees that a file has got its name
        // already. The pretend one only knows what the record says.
        for file in &app.details(id).files.clone() {
            if let Some(partial) = file.partial_path()
                && file.sent_mark > 0
                && file.step != UploadStep::Done
                && !rig.ftp.server.has(&partial)
                && let Some(data) = rig.ftp.server.take(&file.final_path())
            {
                rig.ftp.server.put(&partial, data);
            }
        }
        match app.details(id).question.clone() {
            Some(question) => app.answer(id, &question, Answer::KeepBoth),
            None => app.done(Command::Resume(id)),
        }
        app.until("its end, or a question", |s| {
            finished(s, id).is_some()
                || s.download(id).is_some_and(|d| match &d.transfer {
                    Transfer::Upload(upload) => upload.details.question.is_some(),
                    _ => false,
                })
        });
        if finished(app.state(), id).is_none() {
            let question = app.until_question(id);
            app.answer(id, &question, Answer::KeepBoth);
            app.until_finished(id);
        }
    }
    app.settle();
    assert!(app.state().downloads.is_empty(), "{when}");
    let has_whole = |to: &RemotePath, size| {
        let there = rig.ftp.server.file(to).unwrap_or_default();
        assert!(there == content(0, size), "{when}: {to} isn't whole");
    };
    let history = app.state().history.clone();
    let mut kept: Vec<_> = history.iter().map(|e| e.info.id.to_string()).collect();
    let mut expected = vec!["/data/b.pkg".to_owned()];
    for entry in &history {
        let Details::Upload(details) = &entry.details else {
            panic!("{entry:?}");
        };
        match details.files.first() {
            Some(file) => {
                has_whole(&file.final_path(), file.source.size);
                expected.push(file.final_path().to_string());
            }
            None => {
                for (name, size) in &SIZES[4..] {
                    let to = path(&format!("/data/{name}"));
                    has_whole(&to, *size);
                    expected.push(to.to_string());
                }
            }
        }
    }
    app.quit();
    if rig.ftp.server.has(&path("/data/b.pkg")) {
        let theirs = rig.ftp.server.file(&path("/data/b.pkg")).unwrap();
        assert_eq!(theirs, b"theirs", "{when}");
    }
    // Nothing went there twice, under two names.
    expected.sort();
    let files = rig.ftp.server.files().into_iter();
    // The one that was stopped may have died with its record gone and its file named to nobody.
    let files: Vec<_> = files.filter(|file| !file.contains("c.pkg")).collect();
    assert_eq!(files, expected, "{when}");
    assert_eq!(rig.manifests(), [""; 0], "{when}");
    let folder = rig.data().join("finished-uploads");
    kept.sort();
    let there = match folder.exists() {
        true => names_in(&folder),
        false => Vec::new(),
    };
    assert_eq!(there, kept, "{when}");
    for (name, size) in SIZES {
        assert_whole(&rig.home().join("own").join(name), size);
    }
}

#[test]
fn an_upload_killed_at_every_step_always_recovers() {
    let expected = [
        "check: out of the history",
        "check: reopened",
        "check: saved",
        "history: added",
        "history: before",
        "history: record removed",
        "run: over",
        "save: state taken",
        "save: written",
        "stop: idle",
        "stop: noted",
        "stop: record removed",
        "stop: server cleared",
        "upload: answer saved",
        "upload: completed saved",
        "upload: files written",
        "upload: mark saved",
        "upload: plan written",
        "upload: saved",
    ];
    let test = "tests::upload_crash::the_uploader_that_dies";
    kill_at_every_step(test, &expected, recover);
}
