//! Nothing here is pretend but the desktop and the servers: the real engine, HTTP, FTP, connector,
//! networks, store and disk, and at the end the program itself. The servers are on 127.0.0.1, so
//! nothing here shows that a connection stays on its network.

#[path = "real/browser.rs"]
mod browser;
mod support;
#[path = "real/uploads.rs"]
mod uploads;

use std::path::{Path, PathBuf};
use std::process::{Child, Command as Program, Stdio};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};
use std::{env, thread};

use multi_streams_engine::{Engine, EngineParts, EngineTimings};
use multi_streams_testkit::folder::{TestFolder, names_in};
use multi_streams_testkit::server::{Server, first_difference};
use multi_streams_types::engine::{
    Command, EngineHandle, EventStream, LinkId, LinkRequest, Mirror, Snapshot,
};
use multi_streams_types::fakes::{FakeShell, check};
use multi_streams_types::ids::DownloadId;
use multi_streams_types::settings::SettingsPatch;
use multi_streams_types::state::{
    Applied, Download, DownloadSchedule, DownloadStatus, HttpSource, Probe, StartRequest,
    StartSource, Streams, Transfer,
};
use multi_streams_windows::{LocalZone, STARTED_BY_WINDOWS};
use support::win::{end_session, fail_quietly};

const MIB: u64 = 1 << 20;
const PATIENCE: Duration = Duration::from_secs(60);

/// One run of the app without its window, and a window's copy of what it says.
struct Run {
    engine: EngineHandle,
    shell: Arc<FakeShell>,
    events: EventStream,
    mirror: Mirror,
    out: PathBuf,
}

fn wait<T>(work: impl Future<Output = T>) -> T {
    use std::sync::mpsc;
    use std::task::{Context, Poll, Wake, Waker};
    struct Bell(mpsc::Sender<()>);
    impl Wake for Bell {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
        }
    }
    let (sender, rings) = mpsc::channel();
    let waker = Waker::from(Arc::new(Bell(sender)));
    let mut cx = Context::from_waker(&waker);
    let mut work = std::pin::pin!(work);
    loop {
        if let Poll::Ready(value) = work.as_mut().poll(&mut cx) {
            return value;
        }
        rings.recv_timeout(PATIENCE).expect("no answer");
    }
}

fn data(folder: &Path) -> PathBuf {
    folder.join("data")
}

impl Run {
    fn over(folder: &Path) -> Self {
        Self::timed(folder, |_| {})
    }

    fn timed(folder: &Path, change: impl FnOnce(&mut EngineTimings)) -> Self {
        // The user's browser must not find it.
        Self::reached(folder, Vec::new(), change)
    }

    /// With the ports where a browser reaches it.
    fn reached(folder: &Path, ports: Vec<u16>, change: impl FnOnce(&mut EngineTimings)) -> Self {
        let out = folder.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let shell = Arc::new(FakeShell::default());
        let zone = Arc::new(LocalZone);
        let parts = EngineParts::system(data(folder), out.clone(), shell.clone(), zone);
        let mut parts = parts.unwrap();
        change(&mut parts.timings);
        parts.browser_ports = ports;
        let engine = Engine::start(parts).unwrap();
        let mut run = Self {
            events: engine.events(),
            engine,
            shell,
            mirror: Mirror::default(),
            out,
        };
        run.until("a first look at the networks", |state| {
            state.networks.found.is_some()
        });
        run
    }

    fn state(&self) -> &Snapshot {
        self.mirror.state().unwrap()
    }

    /// Every state on the way has to add up.
    fn catch_up(&mut self) {
        while let Some(event) = self.events.try_next() {
            let before = self.mirror.state().cloned();
            assert_eq!(self.mirror.apply(event), Applied::Yes);
            let problems = check::problems(before.as_ref(), self.state());
            assert!(problems.is_empty(), "{problems:#?}");
        }
    }

    fn until(&mut self, what: &str, is_so: impl Fn(&Snapshot) -> bool) {
        let began = Instant::now();
        loop {
            self.catch_up();
            if self.mirror.state().is_some_and(&is_so) {
                return;
            }
            assert!(
                began.elapsed() < PATIENCE,
                "never {what}: {:?}",
                self.told()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn told(&self) -> Vec<String> {
        let downloads = self.state().downloads.iter();
        let told = downloads.map(|held| {
            let (info, streams) = (&held.info, streams(held));
            let (bytes, status) = (info.bytes_downloaded, &info.status);
            format!("{}: {bytes} bytes, {streams} streams, {status:?}", info.url)
        });
        told.collect()
    }

    fn told_names(&self) -> Vec<String> {
        let state = self.state();
        let live = state.downloads.iter().map(|held| &held.info);
        let all = live.chain(state.history.iter().map(|held| &held.info));
        all.map(|info| info.file_name.clone()).collect()
    }

    fn done(&self, command: Command) {
        wait(self.engine.send(command)).unwrap();
    }

    fn set(&self, patch: SettingsPatch) {
        self.done(Command::UpdateSettings(Box::new(patch)));
    }

    /// As the window does it: looks at the link, then starts what it found.
    fn start(&mut self, url: &str, picked: Streams) -> DownloadId {
        let link = LinkRequest {
            url: url.to_owned(),
            browser: None,
        };
        let probe = wait(self.engine.probe(link)).unwrap().probe;
        self.start_found(probe, picked, None)
    }

    fn start_found(&mut self, probe: Probe, picked: Streams, link: Option<LinkId>) -> DownloadId {
        let present = self.state().networks.found.clone().unwrap();
        let network = present.first().expect("this PC has no network");
        let request = StartRequest {
            url: probe.final_url,
            destination_dir: self.out.clone(),
            suggested_file_name: probe.suggested_file_name,
            total_bytes: probe.total_bytes.unwrap(),
            networks: vec![network.id.clone()],
            source: StartSource::Http(HttpSource {
                requested_url: Some(probe.requested_url),
                supports_ranges: probe.supports_ranges,
                validators: probe.validators,
                streams: picked,
                browser: None,
            }),
        };
        let id = wait(self.engine.start(request, link)).unwrap();
        self.until("a new download", |state| {
            let mut past = state.history.iter();
            state.download(id).is_some() || past.any(|held| held.info.id == id)
        });
        id
    }

    fn bytes(&mut self, id: DownloadId) -> u64 {
        self.catch_up();
        self.state().download(id).unwrap().info.bytes_downloaded
    }

    fn until_streams(&mut self, server: &Server, id: DownloadId, url: &str, count: usize) {
        self.until(&format!("{count} streams"), |state| {
            state.download(id).is_some_and(|d| streams(d) == count) && server.busy(url) == count
        });
    }

    fn until_paused(&mut self, id: DownloadId) {
        self.until("paused", |state| {
            let held = state.download(id).map(|held| &held.info.status);
            matches!(held, Some(DownloadStatus::Paused { .. }))
        });
    }

    fn until_finished(&mut self, id: DownloadId) -> PathBuf {
        let path = |state: &Snapshot| {
            let mut past = state.history.iter();
            let held = past.find(|held| held.info.id == id)?;
            held.info.destination_path.clone()
        };
        self.until("the end", |state| path(state).is_some());
        path(self.state()).unwrap()
    }

    fn quit(self) -> Duration {
        let began = Instant::now();
        wait(self.engine.shutdown());
        began.elapsed()
    }
}

/// How many of its streams are fetching something.
fn streams(download: &Download) -> usize {
    let Transfer::Http(http) = &download.transfer else {
        panic!("not a web download");
    };
    let streams = http.streams.iter();
    streams.filter(|stream| stream.claim().is_some()).count()
}

fn assert_whole(path: &Path, seed: u64, size: u64) {
    assert_eq!(first_difference(path, seed, size).unwrap(), None);
}

static BUSY: RwLock<()> = RwLock::new(());

/// The PC would rather have these one after the other: hundreds of connections each.
fn alone() -> RwLockWriteGuard<'static, ()> {
    BUSY.write().unwrap_or_else(PoisonError::into_inner)
}

/// For those with a few connections: beside each other, but not beside one that is alone.
fn among_others() -> RwLockReadGuard<'static, ()> {
    BUSY.read().unwrap_or_else(PoisonError::into_inner)
}

#[test]
fn two_at_once_on_auto_both_reach_32_streams_and_stay_there() {
    let _alone = alone();
    let size = 96 * MIB;
    let server = Server::start(0, size).unwrap();
    server.set_rate(96 << 10);
    let folder = TestFolder::new();
    let mut run = Run::over(folder.path());
    let urls = [server.url(1, "one.bin"), server.url(2, "two.bin")];
    let ids = urls.clone().map(|url| run.start(&url, Streams::Auto));
    for (id, url) in ids.iter().zip(&urls) {
        run.until_streams(&server, *id, url, 32);
    }
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(4) {
        run.catch_up();
        for url in &urls {
            // One that goes from a block to the next is between two answers.
            let busy = server.busy(url);
            assert!((28..=32).contains(&busy), "{busy} at the server");
        }
        thread::sleep(Duration::from_millis(50));
    }
    server.set_rate(0);
    for (id, seed) in ids.into_iter().zip(1..) {
        assert_whole(&run.until_finished(id), seed, size);
    }
    run.quit();
}

#[test]
fn a_running_one_follows_the_picker() {
    let _alone = alone();
    // In blocks of 1 MiB, so that there is one for each of 128 streams.
    let size = 192 * MIB;
    let server = Server::start(0, size).unwrap();
    server.set_rate(24 << 10);
    let folder = TestFolder::new();
    let mut run = Run::over(folder.path());
    let url = server.url(3, "three.bin");
    let id = run.start(&url, Streams::fixed(8).unwrap());
    let mut before = 0;
    for count in [4, 64, 2, 128] {
        let streams = Streams::fixed(count).unwrap();
        run.done(Command::SetStreams { id, streams });
        run.until_streams(&server, id, &url, count as usize);
        let bytes = run.bytes(id);
        assert!(bytes >= before, "it lost bytes: {before}, then {bytes}");
        before = bytes;
    }
    server.set_rate(0);
    assert_whole(&run.until_finished(id), 3, size);
    // Each change may cost what the stopped streams had under way, not the file.
    let sent = server.sent(&url);
    assert!(sent < size + 16 * MIB, "{} MiB sent", sent / MIB);
    run.quit();
}

#[test]
fn after_a_pause_and_after_quitting_it_goes_on_where_it_was() {
    let _alone = alone();
    let size = 48 * MIB;
    let server = Server::start(0, size).unwrap();
    server.set_rate(128 << 10);
    let folder = TestFolder::new();
    let mut run = Run::over(folder.path());
    let url = server.url(4, "four.bin");
    let id = run.start(&url, Streams::fixed(16).unwrap());
    run.until("8 MiB", |s| {
        s.download(id).unwrap().info.bytes_downloaded > 8 * MIB
    });
    run.done(Command::Pause(id));
    run.until_paused(id);
    let began = Instant::now();
    while server.busy(&url) > 0 {
        assert!(began.elapsed() < Duration::from_secs(3), "it still loads");
        thread::sleep(Duration::from_millis(10));
    }
    let (held, sent) = (run.bytes(id), server.sent(&url));
    thread::sleep(Duration::from_millis(700));
    assert_eq!((run.bytes(id), server.sent(&url)), (held, sent));

    run.done(Command::Resume(id));
    run.until("16 MiB", |s| {
        s.download(id).unwrap().info.bytes_downloaded > 16 * MIB
    });
    // Quitting saves a running one first.
    run.catch_up();
    let shown = run.bytes(id);
    let took = run.quit();
    assert!(took < Duration::from_secs(3), "quitting took {took:?}");
    assert_eq!(names_in(&folder.join("out")), ["four.bin.multi"]);

    let mut run = Run::over(folder.path());
    run.until_paused(id);
    let held = run.bytes(id);
    assert!(held >= shown, "{held} bytes after quitting at {shown}");
    server.set_rate(0);
    run.done(Command::Resume(id));
    assert_whole(&run.until_finished(id), 4, size);
    let sent = server.sent(&url);
    assert!(sent < size + 8 * MIB, "{} MiB sent", sent / MIB);
    run.quit();
}

/// The transfer sees the refusal, the engine asks the first link for a new one, and the transfer
/// goes on with that.
#[test]
fn a_signed_link_that_runs_out_is_renewed_by_itself() {
    let _alone = alone();
    let size = 64 * MIB;
    let server = Server::start(0, size).unwrap();
    server.set_rate(256 << 10);
    let folder = TestFolder::new();
    let mut run = Run::over(folder.path());
    let first = server.signing_url(7, "seven.bin");
    let id = run.start(&first, Streams::fixed(16).unwrap());
    for mib in [10, 25] {
        run.until("some of it", |s| {
            s.download(id).unwrap().info.bytes_downloaded > mib * MIB
        });
        server.expire_passes();
    }
    let path = run.until_finished(id);
    assert_whole(&path, 7, size);
    assert!(server.refused() > 0, "no pass was ever refused");
    let sent = server.sent(&server.url(7, "seven.bin"));
    assert!(sent < size + 8 * MIB, "{} MiB sent", sent / MIB);
    run.quit();
}

const FOLDER: &str = "MULTI_STREAMS_REAL_FOLDER";
const URL: &str = "MULTI_STREAMS_REAL_URL";

#[test]
#[ignore = "it is started by another test, to be killed"]
fn the_one_that_is_killed() {
    let (Some(folder), Ok(url)) = (env::var_os(FOLDER), env::var(URL)) else {
        return;
    };
    let mut run = Run::timed(Path::new(&folder), |timings| {
        timings.checkpoint = Duration::from_secs(2);
    });
    run.start(&url, Streams::fixed(16).unwrap());
    // Should nobody kill it.
    thread::sleep(2 * PATIENCE);
}

/// How much of the only download of another process a start after its end would know of.
fn saved_bytes(folder: &Path) -> u64 {
    let Ok(downloads) = std::fs::read_dir(data(folder).join("downloads")) else {
        return 0;
    };
    // It has one network, so whose count it is doesn't matter. It may just be being replaced.
    let manifest = (downloads.flatten())
        .find_map(|held| std::fs::read_to_string(held.path().join("manifest.json")).ok());
    let manifest = manifest.unwrap_or_default();
    let count = manifest.split_once("\"bytesDownloaded\":");
    let digits = count.map_or("", |(_, count)| count.trim_start());
    let end = digits.find(|c: char| !c.is_ascii_digit());
    digits[..end.unwrap_or(digits.len())].parse().unwrap_or(0)
}

#[test]
fn killed_halfway_it_resumes() {
    // The one that is killed saves more often, only so that this takes less long.
    assert_eq!(EngineTimings::default().checkpoint, Duration::from_secs(15));
    let _alone = alone();
    let size = 64 * MIB;
    let server = Server::start(0, size).unwrap();
    server.set_rate(96 << 10);
    let folder = TestFolder::new();
    let url = server.url(5, "five.bin");
    let mut child = Running(
        Program::new(env::current_exe().unwrap())
            .args(["--exact", "the_one_that_is_killed", "--ignored"])
            .env(FOLDER, folder.path())
            .env(URL, &url)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // Waits for the saves themselves, and not for the time they should take: this PC may be busy.
    // Two of them, so that one is known to follow the other.
    let began = Instant::now();
    let (mut saves, mut saved) = (0, 0);
    // Then some more, which no save knows of.
    while saves < 2 || server.sent(&url) < saved + MIB {
        assert!(child.0.try_wait().unwrap().is_none(), "it ended by itself");
        let log =
            || std::fs::read_to_string(data(folder.path()).join("logs").join("multi-streams.log"));
        assert!(
            began.elapsed() < PATIENCE / 2,
            "{saves} regular saves, {saved} of {} bytes: {:?}",
            server.sent(&url),
            log()
        );
        let now = saved_bytes(folder.path());
        if now > saved {
            (saves, saved) = (saves + 1, now);
        }
        thread::sleep(Duration::from_millis(50));
    }
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    let before = server.sent(&url);
    assert!(before < size, "it was done before it was killed");

    let mut run = Run::over(folder.path());
    assert!(run.state().notices.is_empty(), "{:?}", run.state().notices);
    let id = run.state().downloads[0].id();
    run.until_paused(id);
    let held = run.bytes(id);
    println!("killed after {before} bytes, {held} of them are known");
    assert!(held >= saved, "{held} bytes, but {saved} were saved");
    server.set_rate(0);
    run.done(Command::Resume(id));
    assert_whole(&run.until_finished(id), 5, size);
    // What the last save knew isn't fetched again.
    let again = server.sent(&url) - before;
    assert!(again < size - held + 8 * MIB, "{again} bytes after {held}");
    run.quit();
}

/// The program itself, in the tray and without a window. A download that the schedule started goes
/// on by itself, so that nobody has to press anything.
#[test]
fn the_program_goes_on_after_a_kill_and_after_the_end_of_the_session() {
    let _alone = alone();
    let size = 64 * MIB;
    let server = Server::start(0, size).unwrap();
    server.set_rate(64 << 10);
    let folder = TestFolder::new();
    let url = server.url(6, "six.bin");
    let mut run = Run::over(folder.path());
    run.set(going_on_by_itself());
    let id = run.start(&url, Streams::fixed(32).unwrap());
    run.until("a byte", |s| {
        s.download(id).unwrap().info.bytes_downloaded > 0
    });
    run.quit();

    let start = || Running(program(folder.path()).spawn().unwrap());
    let loads = |running: &mut Running| {
        let began = Instant::now();
        while server.busy(&url) < 32 {
            assert_eq!(running.0.try_wait().unwrap(), None, "it ended");
            assert!(began.elapsed() < PATIENCE, "{} streams", server.busy(&url));
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(1500));
    };
    let mut first = start();
    loads(&mut first);
    first.0.kill().unwrap();
    first.0.wait().unwrap();

    let mut again = start();
    loads(&mut again);
    let sent = server.sent(&url);
    assert!(again.end().is_some_and(|code| code == 0), "it didn't quit");
    assert!(sent < size, "too fast to show anything");

    let mut last = start();
    server.set_rate(0);
    let file = folder.join("out").join("six.bin");
    let began = Instant::now();
    while !file.exists() {
        assert!(began.elapsed() < PATIENCE, "it never finished");
        thread::sleep(Duration::from_millis(50));
    }
    assert_whole(&file, 6, size);
    assert!(last.end().is_some_and(|code| code == 0), "it didn't quit");

    let run = Run::over(folder.path());
    assert!(run.state().downloads.is_empty(), "{:?}", run.told());
    assert_eq!(run.state().history.len(), 1);
    run.quit();
}

/// A download can have the name of a library of Windows, and the program can be started from the
/// folder with the downloads. A file that is no library at all stops it if it is as much as tried.
#[test]
fn a_file_beside_the_program_is_never_taken_for_a_library_of_windows() {
    let _alone = alone();
    fail_quietly();
    let folder = TestFolder::new();
    let copy = folder.join("multi-streams.exe");
    std::fs::copy(program(folder.path()).get_program(), &copy).unwrap();
    for name in [
        "bcrypt",
        "combase",
        "cryptbase",
        "cryptnet",
        "cryptsp",
        "d3d11",
        "d3dcompiler_47",
        "dcomp",
        "devobj",
        "directmanipulation",
        "dwmapi",
        "dwrite",
        "dxcore",
        "dxgi",
        "icu",
        "icuuc",
        "iphlpapi",
        "kernel.appcore",
        "microsoft.internal.warppal",
        "msimg32",
        "ntmarta",
        "powrprof",
        "profapi",
        "propsys",
        "rsaenh",
        "sxs",
        "textshaping",
        "uiautomationcore",
        "umpdc",
        "userenv",
        "uxtheme",
        "vcruntime140",
        "version",
        "winmm",
        "wldp",
        "wtsapi32",
    ] {
        std::fs::write(folder.join(&format!("{name}.dll")), "not a library").unwrap();
    }
    let mut beside = Program::new(copy);
    beside.args(program(folder.path()).get_args());
    let mut running = Running(beside.stdout(Stdio::null()).spawn().unwrap());
    let began = Instant::now();
    while !end_session(running.0.id()) {
        assert_eq!(running.0.try_wait().unwrap(), None, "it didn't start");
        assert!(began.elapsed() < PATIENCE, "it never listened");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        running.ended().is_some_and(|code| code == 0),
        "it didn't quit"
    );
}

/// What was running goes on when the program starts, without anyone pressing anything.
fn going_on_by_itself() -> SettingsPatch {
    SettingsPatch {
        welcome_done: Some(true),
        download_schedule: Some(DownloadSchedule {
            enabled: true,
            start_minute: 0,
            end_minute: 24 * 60 - 1,
            days: [true; 7],
            end_date: None,
        }),
        ..SettingsPatch::default()
    }
}

fn program(folder: &Path) -> Program {
    // Another copy can be named, to check the very file that is handed out.
    let copy = env::var_os("MULTI_STREAMS_TEST_PROGRAM");
    let mut program = Program::new(copy.unwrap_or(env!("CARGO_BIN_EXE_multi-streams").into()));
    program
        .arg(format!("--data-folder={}", data(folder).display()))
        .arg(STARTED_BY_WINDOWS)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    program
}

/// Ends with the test, whatever becomes of that.
struct Running(Child);

impl Running {
    /// As Windows does when the user signs out. What it ended with, if it did in time.
    fn end(&mut self) -> Option<i32> {
        assert!(end_session(self.0.id()), "nobody listens");
        self.ended()
    }

    /// What it ended with, if it does soon.
    fn ended(&mut self) -> Option<i32> {
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(6) {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status.code();
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
