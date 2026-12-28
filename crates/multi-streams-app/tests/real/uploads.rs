//! Uploads with everything real but the server: it is one of the two imitated ones of a PS5.

use std::collections::BTreeMap;
use std::fs;

use multi_streams_testkit::ftp::{
    Action, Config, Fault, Flavor, Handle, Trigger, Upload, UploadEnd, start,
};
use multi_streams_testkit::server::fill;
use multi_streams_types::engine::{Reply, ServersCommand};
use multi_streams_types::fakes::ShellCall;
use multi_streams_types::ids::ServerId;
use multi_streams_types::remote::{
    FilesAtOnce, RemoteName, RemotePath, ServerAddress, ServerDraft,
};
use multi_streams_types::state::{Details, DownloadsAtOnce};
use multi_streams_types::upload::{
    Answer, CheckAgain, IfExists, Question, QuestionKind, UploadRequest, UploadResult,
};
use sha2::{Digest, Sha256};

use super::*;

type Sha = [u8; 32];

fn sha(path: &Path) -> Sha {
    Sha256::digest(fs::read(path).unwrap()).into()
}

/// Every file below a folder, with `/` between the names.
fn sums(root: &Path) -> BTreeMap<String, Sha> {
    let mut found = BTreeMap::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            let below = path.strip_prefix(root).unwrap().to_string_lossy();
            found.insert(below.replace('\\', "/"), sha(&path));
        }
    }
    found
}

/// The console, and the user's own files in `own`.
struct Console {
    folder: TestFolder,
    server: Handle,
}

impl Console {
    fn new(flavor: Flavor, rate: u64) -> Self {
        let folder = TestFolder::new();
        let root = folder.join("console");
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("data").join("theirs.bin"), "theirs").unwrap();
        let mut config = Config::new(flavor, root);
        config.throttle = Some(rate);
        Self {
            server: start(config).unwrap(),
            folder,
        }
    }

    fn own(&self) -> PathBuf {
        self.folder.join("own")
    }

    fn there(&self) -> PathBuf {
        self.folder.join("console").join("data")
    }

    /// Makes a file of the user's.
    fn source(&self, name: &str, seed: u64, size: u64) -> PathBuf {
        let path = self.own().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bytes = vec![0; size as usize];
        fill(seed, 0, &mut bytes);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn uploads(&self) -> Vec<Upload> {
        self.server.counters().uploads
    }

    fn received(&self) -> u64 {
        self.server.counters().bytes_received
    }

    fn until_received(&self, bytes: u64, running: &mut Option<Running>) {
        let began = Instant::now();
        while self.received() < bytes {
            if let Some(running) = running {
                assert_eq!(running.0.try_wait().unwrap(), None, "it ended");
            }
            assert!(began.elapsed() < PATIENCE, "only {}", self.received());
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The console has exactly the user's files, and its own one as it was.
    fn has_all(&self) {
        let mut wanted = sums(&self.own());
        wanted.insert("theirs.bin".into(), Sha256::digest("theirs").into());
        assert_eq!(sums(&self.there()), wanted);
    }
}

impl Run {
    fn add_server(&self, port: u16) -> ServerId {
        let draft = Box::new(ServerDraft {
            name: "PS5".into(),
            address: ServerAddress::ftp("127.0.0.1", port),
            password: None,
            start_folder: RemotePath::ROOT,
            files_at_once: FilesAtOnce::Auto,
        });
        let saving = ServersCommand::Save { id: None, draft };
        match wait(self.engine.send(Command::Servers(saving))) {
            Ok(Reply::Server(id)) => id,
            other => panic!("{other:?}"),
        }
    }

    fn upload(&mut self, server: ServerId, source: &Path) -> DownloadId {
        let present = self.state().networks.found.clone().unwrap();
        let network = present.first().expect("this PC has no network");
        let name = source.file_name().unwrap().to_str().unwrap();
        let request = UploadRequest {
            source: source.to_owned(),
            server,
            folder: RemotePath::parse("/data").unwrap(),
            name: RemoteName::new(name).unwrap(),
            if_exists: IfExists::Ask,
            check_whole: false,
            files_at_once: FilesAtOnce::Auto,
            networks: vec![network.id.clone()],
        };
        let reply = wait(self.engine.send(Command::StartUpload(Box::new(request))));
        let Ok(Reply::Started(id)) = reply else {
            panic!("{reply:?}");
        };
        id
    }

    /// Of one file, once it is in the history.
    fn until_uploaded(&mut self, id: DownloadId) -> UploadResult {
        let result = |state: &Snapshot| {
            let entry = state.history.iter().find(|entry| entry.info.id == id)?;
            match &entry.details {
                Details::Upload(details) => details.files[0].result,
                other => panic!("{other:?}"),
            }
        };
        self.until("uploaded", |state| result(state).is_some());
        result(self.state()).unwrap()
    }

    fn until_question(&mut self, id: DownloadId) -> Question {
        let question = |state: &Snapshot| match &state.download(id)?.transfer {
            Transfer::Upload(upload) => upload.details.question.clone(),
            _ => None,
        };
        self.until("a question", |state| question(state).is_some());
        question(self.state()).unwrap()
    }

    fn toasts(&self) -> Vec<String> {
        let calls = self.shell.take_calls().into_iter();
        let titles = calls.filter_map(|call| match call {
            ShellCall::Toast(toast) => Some(toast.title),
            _ => None,
        });
        titles.collect()
    }
}

/// Each connection for a file went on exactly where the one before it had got to.
fn nothing_began_again(uploads: &[Upload]) {
    let mut reached = BTreeMap::new();
    for upload in uploads {
        let from = reached.entry(&upload.path).or_insert(0);
        assert_eq!(upload.start, *from, "{uploads:#?}");
        *from += upload.received;
    }
}

/// The program itself is quit, killed, cut off, and its console started again, all in the middle of
/// a file, a folder and a web download.
fn through_every_break(flavor: Flavor) {
    let _others = among_others();
    let console = Console::new(flavor, 3 * MIB);
    let big = console.source("big.pkg", 1, 40 * MIB);
    console.source("game/Größe #1 & co.bin", 2, 16 * MIB);
    console.source("game/sub/b.bin", 3, 5 * MIB);
    console.source("game/sub/empty", 0, 0);
    for small in 0..12 {
        console.source(
            &format!("game/sub/deep/{small}.bin"),
            10 + small,
            3000 + small,
        );
    }
    let own = sums(&console.own());
    let web = Server::start(0, 48 * MIB).unwrap();
    web.set_rate(64 << 10);
    let url = web.url(9, "nine.bin");
    let here = console.folder.path();

    let mut run = Run::over(here);
    run.set(SettingsPatch {
        downloads_at_once: Some(DownloadsAtOnce::clamped(3)),
        ..going_on_by_itself()
    });
    let server = run.add_server(console.server.port());
    let ids = [
        run.upload(server, &big),
        run.upload(server, &console.own().join("game")),
    ];
    run.start(&url, Streams::fixed(4).unwrap());
    console.until_received(5 * MIB, &mut None);
    run.until("all three at once", |state| {
        let running = state.downloads.iter().filter(|held| {
            held.info.status == DownloadStatus::Downloading && held.info.bytes_downloaded > 0
        });
        running.count() == 3
    });
    run.quit();

    let start = || Some(Running(program(here).spawn().unwrap()));
    let is_big = |upload: &&Upload| upload.path.contains("big.pkg");
    // Until this many connections have sent some of the big file, the last of them a good deal.
    let until_big = |count: usize, running: &mut Option<Running>| {
        let began = Instant::now();
        loop {
            let uploads = console.uploads();
            let big = Vec::from_iter(uploads.iter().filter(is_big));
            if big.len() >= count && big.last().unwrap().received > 2 * MIB {
                assert_eq!(big.len(), count, "{big:#?}");
                assert_eq!(big.last().unwrap().end, UploadEnd::Running);
                return;
            }
            if let Some(running) = running {
                assert_eq!(running.0.try_wait().unwrap(), None, "it ended");
            }
            assert!(began.elapsed() < PATIENCE, "{uploads:#?}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    let mut killed = start();
    until_big(2, &mut killed);
    let before = web.sent(&url);
    drop(killed);

    let mut last = start();
    until_big(3, &mut last);
    assert!(web.sent(&url) > before, "the web download stands still");
    // The network fails, for all of them.
    let received = console.uploads().iter().rfind(is_big).unwrap().received;
    let soon = Trigger::UploadBytes(received + 2 * MIB);
    let fault = Fault::once(soon, Action::DropConnection);
    console.server.add_fault(fault);
    until_big(4, &mut last);
    console.server.restart(Duration::from_secs(1));
    until_big(5, &mut last);

    console.server.configure(|config| config.throttle = None);
    web.set_rate(0);
    let file = here.join("out").join("nine.bin");
    let began = Instant::now();
    let is_there = |name: &str| console.there().join(name).exists();
    while !(is_there("big.pkg") && is_there("game/Größe #1 & co.bin") && file.exists()) {
        assert!(began.elapsed() < PATIENCE, "{:#?}", console.uploads());
        thread::sleep(Duration::from_millis(20));
    }
    // The last checks, and what is written of them.
    thread::sleep(Duration::from_secs(3));
    let ended = last.as_mut().unwrap().end();
    assert!(ended.is_some_and(|code| code == 0), "it didn't quit");

    let mut run = Run::over(here);
    for id in ids {
        run.until("in the history", |state| {
            state.history.iter().any(|entry| entry.info.id == id)
        });
    }
    assert!(run.state().downloads.is_empty(), "{:?}", run.told());
    run.quit();
    console.has_all();
    assert_whole(&file, 9, 48 * MIB);
    assert_eq!(sums(&console.own()), own);
    let uploads = console.uploads();
    nothing_began_again(&uploads);
    let ends: Vec<_> = uploads
        .iter()
        .filter(is_big)
        .map(|upload| upload.end)
        .collect();
    println!("{flavor:?}: {ends:?}");
    assert_eq!(ends.len(), 5);
    assert_eq!(
        ends[2..],
        [UploadEnd::Broken, UploadEnd::Killed, UploadEnd::Complete]
    );
}

#[test]
fn a_file_and_a_folder_get_through_every_break_to_ftpsrv() {
    through_every_break(Flavor::FtpSrv023);
}

#[test]
fn a_file_and_a_folder_get_through_every_break_to_etahen() {
    through_every_break(Flavor::EtaHen25b);
}

/// Every byte is sent by the program itself, which is killed halfway and started again.
fn the_program_alone(flavor: Flavor) {
    let _others = among_others();
    const SIZE: u64 = 64 * MIB;
    let console = Console::new(flavor, 12 * MIB);
    let big = console.source("big.pkg", 5, SIZE);
    let own = sums(&console.own());
    let here = console.folder.path();
    // It is put in line while the console lets nobody in.
    let shut = Fault::always(Trigger::Greeting, Action::DropConnection);
    console.server.add_fault(shut);
    let mut run = Run::over(here);
    run.set(going_on_by_itself());
    let server = run.add_server(console.server.port());
    run.upload(server, &big);
    run.quit();
    assert_eq!(console.received(), 0);
    console.server.clear_faults();

    let start = || Some(Running(program(here).spawn().unwrap()));
    let mut killed = start();
    console.until_received(SIZE / 2, &mut killed);
    drop(killed);
    let there = console.there().join("big.pkg");
    assert!(!there.exists(), "half a file has the name of a whole one");
    let at_the_kill = console.received();

    let mut last = start();
    let began = Instant::now();
    while !there.exists() {
        assert!(began.elapsed() < PATIENCE, "{:#?}", console.uploads());
        assert_eq!(last.as_mut().unwrap().0.try_wait().unwrap(), None);
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_secs(1));
    assert_eq!(last.as_mut().unwrap().end(), Some(0));
    console.has_all();
    assert_eq!(sums(&console.own()), own);
    let uploads = console.uploads();
    nothing_began_again(&uploads);
    assert_eq!(uploads.len(), 2, "{uploads:#?}");
    println!(
        "{flavor:?}: killed at {at_the_kill}, went on at {}, {} in all, SHA-256 {:02x?}",
        uploads[1].start,
        console.received(),
        &sha(&there)[..]
    );
}

#[test]
fn the_program_alone_uploads_through_a_kill() {
    the_program_alone(Flavor::FtpSrv023);
    the_program_alone(Flavor::EtaHen25b);
}

const CUT: u64 = 5 * MIB;

/// A console whose first connection for this file hangs after [`CUT`], and sees much later that
/// nobody is there any more.
fn with_an_old_connection(flavor: Flavor, rate: u64) -> (Console, Run, DownloadId) {
    let console = Console::new(flavor, rate);
    let source = console.source("a.pkg", 4, 14 * MIB);
    let hangs = Fault::once(Trigger::UploadBytes(CUT), Action::Stall(None));
    console.server.add_fault(hangs);
    let mut run = Run::timed(console.folder.path(), |timings| {
        // Only so that this takes less long.
        let uploads = &mut timings.uploads;
        for wait in [
            &mut uploads.stall,
            &mut uploads.reply,
            &mut uploads.old_writer,
            &mut uploads.pause,
        ] {
            *wait = Duration::from_secs(2);
        }
    });
    let server = run.add_server(console.server.port());
    let id = run.upload(server, &source);
    (console, run, id)
}

/// Until the old connection has done its damage.
fn until_it_cuts(console: &Console) {
    console.server.release_stalls();
    let began = Instant::now();
    while console.uploads()[0].end == UploadEnd::Running {
        assert!(began.elapsed() < PATIENCE, "it still hangs");
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(200));
}

#[test]
fn an_old_connection_that_cuts_the_finished_file_is_caught() {
    let _others = among_others();
    let (console, mut run, id) = with_an_old_connection(Flavor::FtpSrv023, 16 * MIB);
    let result = run.until_uploaded(id);
    console.has_all();
    // It is whole, but it isn't called settled.
    assert!(!result.is_settled());
    assert!(result.text("PS5").contains("an old connection may still"));
    let said = ["Uploaded, but something may be missing"];
    let began = Instant::now();
    let mut toasts = Vec::new();
    while toasts.is_empty() && began.elapsed() < PATIENCE {
        toasts = run.toasts();
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(toasts, said);

    until_it_cuts(&console);
    let there = console.there().join("a.pkg");
    assert_eq!(fs::metadata(&there).unwrap().len(), CUT);
    let how = CheckAgain::default();
    run.done(Command::CheckUpload { id, how });
    let question = run.until_question(id);
    assert_eq!(question.kind, QuestionKind::DamagedLater);
    // Nothing is written to a finished file without a yes.
    assert_eq!(fs::metadata(&there).unwrap().len(), CUT);
    let answer = Answer::GoOn;
    let question = question.id;
    run.done(Command::Answer {
        id,
        question,
        answer,
    });
    run.until_uploaded(id);
    console.has_all();
    let last = console.uploads().last().unwrap().clone();
    assert!(last.start > 0, "{last:?}");
    run.quit();
}

#[test]
fn an_old_connection_that_cuts_the_file_on_the_way_is_caught() {
    let _others = among_others();
    let (console, mut run, id) = with_an_old_connection(Flavor::FtpSrv023, 3 * MIB);
    let began = Instant::now();
    while console
        .uploads()
        .get(1)
        .is_none_or(|new| new.received < 3 * MIB)
    {
        assert!(began.elapsed() < PATIENCE, "{:#?}", console.uploads());
        thread::sleep(Duration::from_millis(5));
    }
    until_it_cuts(&console);
    run.until_uploaded(id);
    console.has_all();
    let uploads = console.uploads();
    // The hole it left was there, and was filled again, from no earlier than need be.
    assert!(uploads.len() > 2, "{uploads:#?}");
    assert!(uploads[1..].iter().all(|new| new.start > 0), "{uploads:#?}");
    run.quit();
}

/// etaHEN never cuts a file, so there the old connection does no harm.
#[test]
fn an_old_connection_to_etahen_changes_nothing() {
    let _others = among_others();
    let (console, mut run, id) = with_an_old_connection(Flavor::EtaHen25b, 16 * MIB);
    run.until_uploaded(id);
    console.has_all();
    until_it_cuts(&console);
    console.has_all();
    run.quit();
}
