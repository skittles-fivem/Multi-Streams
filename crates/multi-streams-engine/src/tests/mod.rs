//! The manager, with a pretend HTTP engine, networks, desktop and clock, but a real disk.

mod bridge;
mod chaos;
mod clock;
mod crash;
mod disk;
mod life;
mod networks;
mod queue;
mod real;
mod real_ftp;
mod restore;
mod settings;
mod upload_crash;
mod uploads;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use multi_streams_bridge::BridgeTimings;
use multi_streams_ftp::fakes::FakeFtp;
use multi_streams_http::HttpTimings;
use multi_streams_http::fakes::{FakeHttp, content};
use multi_streams_net::fakes::{FakeConnector, FakeNetworks, network};
use multi_streams_net::{Limits, ProxyTable};
use multi_streams_testkit::folder::{TestFolder, names_in};
use multi_streams_transfer::upload::UploadTimings;
use multi_streams_types::clock::Clock;
use multi_streams_types::engine::{Command, EngineHandle, EventStream, Mirror, Reply, Snapshot};
use multi_streams_types::error::Error;
use multi_streams_types::fakes::{FakeSecrets, FakeShell, check};
use multi_streams_types::ids::{DownloadId, NetworkId};
use multi_streams_types::settings::SettingsPatch;
use multi_streams_types::state::{
    Applied, Download, DownloadStatus, DownloadsAtOnce, FileValidators, FinishedDownload,
    HttpSource, Probe, ProbeSource, StartRequest, StartSource, Streams, Transfer, UnixMillis,
};
use tokio::runtime::Runtime;

use crate::{Engine, EngineParts, EngineTimings};

pub const MIB: u64 = 1 << 20;
/// Four blocks, the last of them not whole.
pub const SIZE: u64 = 3 * MIB + 12_345;
/// Monday, 3 November 2025, 12:00 UTC.
pub const NOON: UnixMillis = 1_762_171_200_000;
const PATIENCE: Duration = Duration::from_secs(20);

/// Goes on like a real one, but the user can set it.
pub struct TestClock {
    began: Instant,
    wall: Mutex<UnixMillis>,
}

impl TestClock {
    pub fn set(&self, wall: UnixMillis) {
        *self.wall.lock().unwrap() = wall - self.began.elapsed().as_millis() as UnixMillis;
    }
}

impl Clock for TestClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wall(&self) -> UnixMillis {
        *self.wall.lock().unwrap() + self.began.elapsed().as_millis() as UnixMillis
    }
}

/// All that outlives one run of the app.
pub struct Rig {
    pub folder: TestFolder,
    /// Used in place of `folder`, and not deleted.
    pub elsewhere: Option<PathBuf>,
    pub http: FakeHttp,
    pub ftp: FakeFtp,
    pub networks: Arc<FakeNetworks>,
    pub connector: Arc<FakeConnector>,
    pub shell: Arc<FakeShell>,
    pub secrets: Arc<FakeSecrets>,
    pub clock: Arc<TestClock>,
    pub proxies: Arc<ProxyTable>,
    pub limits: Arc<Mutex<Option<Arc<dyn Limits>>>>,
    pub timings: EngineTimings,
    /// None, but for the tests of the browser's.
    pub browser_ports: Vec<u16>,
}

pub fn quick() -> EngineTimings {
    EngineTimings {
        tick: Duration::from_millis(10),
        update: Duration::from_millis(5),
        checkpoint: Duration::from_millis(40),
        save_usage: Duration::from_millis(50),
        look: Duration::from_millis(50),
        http: HttpTimings::default(),
        uploads: UploadTimings {
            retry: [20, 40, 60, 80, 100].map(Duration::from_millis),
            ..UploadTimings::default()
        },
        browser: BridgeTimings::default(),
    }
}

impl Rig {
    pub fn new() -> Self {
        let folder = TestFolder::new();
        fs::create_dir(folder.join("out")).unwrap();
        let http = FakeHttp::default();
        for number in 0..12 {
            http.set_probe(&url(number), Ok(probe(number, SIZE)));
        }
        Self {
            folder,
            elsewhere: None,
            http,
            ftp: FakeFtp::default(),
            networks: Arc::new(FakeNetworks::new(vec![
                network("Wi-Fi", 1),
                network("Ethernet", 2),
            ])),
            connector: Arc::default(),
            shell: Arc::default(),
            secrets: Arc::default(),
            clock: Arc::new(TestClock {
                began: Instant::now(),
                wall: Mutex::new(NOON),
            }),
            proxies: Arc::default(),
            limits: Arc::default(),
            timings: quick(),
            browser_ports: Vec::new(),
        }
    }

    pub fn out(&self) -> PathBuf {
        self.home().join("out")
    }

    fn home(&self) -> &Path {
        self.elsewhere.as_deref().unwrap_or(self.folder.path())
    }

    pub fn data(&self) -> PathBuf {
        self.home().join("data")
    }

    pub fn parts(&self) -> EngineParts {
        let http = self.http.clone();
        let ftp = self.ftp.clone();
        let limits = self.limits.clone();
        EngineParts {
            data_folder: self.data(),
            downloads_folder: self.out(),
            secrets: self.secrets.clone(),
            shell: self.shell.clone(),
            clock: self.clock.clone(),
            zone: Arc::new(|_| 0),
            networks: self.networks.clone(),
            connector: self.connector.clone(),
            proxies: self.proxies.clone(),
            can_pin: true,
            http: Arc::new(move |services| {
                *limits.lock().unwrap() = Some(services.limits);
                Arc::new(http.clone())
            }),
            ftp: Arc::new(move |_| Arc::new(ftp.clone())),
            browser_ports: self.browser_ports.clone(),
            timings: self.timings,
        }
    }

    pub fn start(&self) -> App {
        let end = Instant::now() + PATIENCE;
        loop {
            match Engine::start(self.parts()) {
                Ok(engine) => return App::over(engine),
                // On a busy PC the one before may still be at the disk: quitting doesn't wait for
                // that for long, as its process would end now.
                Err(error) if error.to_string().contains("Another copy") => {
                    assert!(Instant::now() < end, "{error}");
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => panic!("{error}"),
            }
        }
    }

    /// The saved downloads there are, each a folder.
    pub fn manifests(&self) -> Vec<String> {
        let folder = self.data().join("downloads");
        if folder.exists() {
            names_in(&folder)
        } else {
            Vec::new()
        }
    }

    pub fn manifest(&self, id: DownloadId) -> PathBuf {
        let folder = self.data().join("downloads").join(id.to_string());
        folder.join("manifest.json")
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.data().join("logs").join("multi-streams.log")).unwrap_or_default()
    }

    pub fn request(&self, number: u32) -> StartRequest {
        let probe = probe(number, SIZE);
        StartRequest {
            url: probe.final_url,
            destination_dir: self.out(),
            suggested_file_name: probe.suggested_file_name,
            total_bytes: SIZE,
            networks: vec!["Wi-Fi".into()],
            source: StartSource::Http(HttpSource {
                requested_url: Some(probe.requested_url),
                supports_ranges: true,
                validators: probe.validators,
                streams: Streams::Auto,
                browser: None,
            }),
        }
    }
}

pub fn url(number: u32) -> String {
    format!("http://127.0.0.1/file-{number}.bin?token=SECRET{number}")
}

pub fn probe(number: u32, size: u64) -> Probe {
    Probe {
        requested_url: url(number),
        final_url: url(number),
        supports_ranges: true,
        total_bytes: Some(size),
        suggested_file_name: format!("file-{number}.bin"),
        content_type: None,
        validators: FileValidators {
            etag: Some(format!("\"tag-{number}\"")),
            last_modified: None,
        },
        source: ProbeSource::Http,
    }
}

/// One run of the app, and a window that checks all it is shown.
pub struct App {
    pub engine: EngineHandle,
    end: End,
    runtime: Runtime,
    events: EventStream,
    mirror: Mirror,
}

/// Waits for the engine to end with the test, so that it leaves no files behind in a folder that is
/// being deleted.
struct End(Option<EngineHandle>);

impl Drop for End {
    fn drop(&mut self) {
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        if let (Some(engine), Ok(runtime)) = (self.0.take(), runtime) {
            runtime.block_on(engine.shutdown());
        }
    }
}

impl App {
    fn over(engine: EngineHandle) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let events = engine.events();
        let mut app = Self {
            end: End(Some(engine.clone())),
            engine,
            runtime,
            events,
            mirror: Mirror::default(),
        };
        app.until("the first snapshot", |_| true);
        app
    }

    pub fn wait<T>(&self, work: impl Future<Output = T>) -> T {
        self.runtime
            .block_on(async { tokio::time::timeout(PATIENCE, work).await })
            .expect("no answer")
    }

    pub fn send(&self, command: Command) -> Result<Reply, Error> {
        self.wait(self.engine.send(command))
    }

    pub fn done(&self, command: Command) {
        assert_eq!(self.send(command), Ok(Reply::Done));
    }

    pub fn state(&self) -> &Snapshot {
        self.mirror.state().unwrap()
    }

    fn take(&mut self, event: multi_streams_types::engine::EngineEvent) {
        let before = self.mirror.state().cloned();
        assert_eq!(self.mirror.apply(event), Applied::Yes);
        let problems = check::problems(before.as_ref(), self.state());
        assert!(problems.is_empty(), "{problems:#?}");
    }

    /// Takes in all there is by now.
    pub fn catch_up(&mut self) {
        while let Some(event) = self.events.try_next() {
            self.take(event);
        }
    }

    pub fn until(&mut self, what: &str, is_so: impl Fn(&Snapshot) -> bool) {
        let end = Instant::now() + PATIENCE;
        loop {
            self.catch_up();
            if self.mirror.state().is_some_and(&is_so) {
                return;
            }
            let left = end.saturating_duration_since(Instant::now());
            let event = self
                .runtime
                .block_on(async { tokio::time::timeout(left, self.events.next()).await });
            match event {
                Ok(Some(event)) => self.take(event),
                Ok(None) => panic!("the engine ended before {what}"),
                Err(_) => panic!("no {what}: {:#?}", self.state()),
            }
        }
    }

    pub fn start(&mut self, request: StartRequest) -> DownloadId {
        let id = self.wait(self.engine.start(request, None)).unwrap();
        self.until("the new download", |s| {
            s.download(id).is_some() || finished(s, id).is_some()
        });
        id
    }

    pub fn download(&mut self, id: DownloadId) -> &Download {
        self.catch_up();
        self.state().download(id).expect("it is gone")
    }

    pub fn until_status(&mut self, id: DownloadId, is_so: impl Fn(&DownloadStatus) -> bool) {
        self.until("that status", |s| {
            s.download(id).is_some_and(|d| is_so(&d.info.status))
        });
    }

    pub fn until_paused(&mut self, id: DownloadId) {
        self.until_status(id, |s| matches!(s, DownloadStatus::Paused { .. }));
    }

    pub fn until_finished(&mut self, id: DownloadId) -> FinishedDownload {
        self.until("the end", |s| finished(s, id).is_some());
        finished(self.state(), id).unwrap().clone()
    }

    /// Until this many blocks are in.
    pub fn until_blocks(&mut self, id: DownloadId, blocks: usize) {
        self.until("those blocks", |s| {
            s.download(id).is_some_and(|d| done_blocks(d) == blocks)
        });
    }

    /// Time for whatever follows by itself: a run's end, a save, a tick.
    pub fn settle(&mut self) {
        std::thread::sleep(Duration::from_millis(150));
        self.catch_up();
    }

    pub fn set(&self, patch: SettingsPatch) {
        self.done(Command::UpdateSettings(Box::new(patch)));
    }

    pub fn at_once(&self, count: u32) {
        self.set(SettingsPatch {
            downloads_at_once: Some(DownloadsAtOnce::clamped(count)),
            ..SettingsPatch::default()
        });
    }

    pub fn quit(mut self) {
        self.wait(self.engine.shutdown());
        self.catch_up();
    }
}

pub fn finished(state: &Snapshot, id: DownloadId) -> Option<&FinishedDownload> {
    state.history.iter().find(|entry| entry.info.id == id)
}

pub fn done_blocks(download: &Download) -> usize {
    let Transfer::Http(http) = &download.transfer else {
        panic!("not HTTP");
    };
    http.blocks.iter().filter(|block| block.is_done()).count()
}

pub fn assert_whole(path: &Path, size: u64) {
    let file = fs::read(path).unwrap();
    assert_eq!(file.len() as u64, size, "{}", path.display());
    assert!(
        file == content(0, size),
        "wrong bytes in {}",
        path.display()
    );
}

pub fn is_on(download: &Download, network: &str) -> bool {
    let network = NetworkId::from(network);
    let mut networks = download.info.networks.iter();
    networks.any(|n| n.id == network && n.is_enabled())
}
