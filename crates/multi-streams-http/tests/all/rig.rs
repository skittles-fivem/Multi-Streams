//! One download with as little of a manager as the contract needs. It checks after every step that
//! everything adds up.

use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use multi_streams_fsio::PartialFile;
use multi_streams_fsio::names::SafeFileName;
use multi_streams_http::{
    Http, HttpEngine, HttpJob, HttpServices, HttpTimings, HttpTransfer, NewLink, SameFile,
    SameFileRequest,
};
use multi_streams_net::fakes::{FakeConnector, FakeLimits, network};
use multi_streams_net::{Conn, ConnectRequest, Connector, Limits, NetError};
use multi_streams_testkit::folder::TestFolder;
use multi_streams_transfer::timings::TransferTimings;
use multi_streams_types::engine::LinkRequest;
use multi_streams_types::error::Error;
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::{NetworkId, StreamId};
use multi_streams_types::layout::plan_blocks;
use multi_streams_types::state::{
    self, AttemptKind, BlockStatus, BrowserContext, Download, DownloadNetwork, FileValidators,
    NetworkStatus, StreamStatus, Streams,
};
use multi_streams_types::transfer::{
    EventSink, HostAction, NetworkFilter, Outbox, Run, RunId, Stop, TransferCx, WorkerEvent,
};
use tokio::runtime::Runtime;

use crate::origin::{Origin, sha256};

pub const KIB: u64 = 1024;
pub const MIB: u64 = 1024 * 1024;
/// Longer than anything here takes.
const PATIENCE: Duration = Duration::from_secs(60);

/// Servers and workers run here, the manager on each test's own thread.
pub fn runtime() -> &'static Runtime {
    static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(8)
            .enable_all()
            .build()
            .unwrap()
    });
    &RUNTIME
}

pub fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// Quick to retry, and slow to do anything that a test isn't about.
pub fn quick() -> TransferTimings {
    TransferTimings {
        connect: ms(5_000),
        stall: ms(1_500),
        silent: ms(600_000),
        patient: ms(600_000),
        warm_up: ms(600_000),
        slow: ms(600_000),
        hedge: ms(600_000),
        retry: ms(20),
        busy: ms(1),
    }
}

/// Remembers which port goes over which network, for the server to tell them apart.
#[derive(Default)]
pub struct Tap {
    pub inner: FakeConnector,
    ports: Arc<Mutex<BTreeMap<u16, NetworkId>>>,
}

impl Connector for Tap {
    fn connect<'a>(&'a self, request: ConnectRequest<'a>) -> BoxFuture<'a, Result<Conn, NetError>> {
        Box::pin(async move {
            let conn = self.inner.connect(request).await?;
            if let Some(network) = &conn.info.network {
                let mut ports = self.ports.lock().unwrap();
                ports.insert(conn.info.local.port(), network.clone());
            }
            Ok(conn)
        })
    }

    fn compatible<'a>(
        &'a self,
        host: &'a str,
        networks: &'a [NetworkId],
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Vec<NetworkId>, NetError>> {
        self.inner.compatible(host, networks, deadline)
    }
}

pub fn engine(connector: Arc<dyn Connector>, timings: TransferTimings) -> HttpEngine {
    HttpEngine::new(HttpServices {
        connector,
        limits: Arc::new(FakeLimits::default()),
        workers: runtime().handle().clone(),
        timings: HttpTimings {
            probe: ms(2_000),
            transfer: timings,
        },
    })
}

struct ToChannel(Sender<WorkerEvent>);

impl EventSink for ToChannel {
    fn send(&self, event: WorkerEvent) {
        let _ = self.0.send(event);
    }
}

/// How a download begins. The defaults suit most tests.
pub struct Setup {
    pub url: Option<String>,
    pub size: Option<u64>,
    pub block: u64,
    pub streams: Streams,
    pub splittable: bool,
    pub networks: Vec<&'static str>,
    pub timings: TransferTimings,
    pub tick: Duration,
    pub browser: Option<BrowserContext>,
    /// In place of the pretended ones, which are then never asked.
    pub limits: Option<Arc<dyn Limits>>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            url: None,
            size: None,
            block: 64 * KIB,
            streams: Streams::fixed(2).unwrap(),
            splittable: true,
            networks: vec!["Wi-Fi"],
            timings: quick(),
            tick: ms(100),
            browser: None,
            limits: None,
        }
    }
}

type Refresh = Box<dyn FnMut(&str) -> Option<NewLink>>;

pub struct Rig {
    pub download: Download,
    pub transfer: Box<dyn HttpTransfer>,
    pub http: HttpEngine,
    pub connector: Arc<Tap>,
    pub limits: Arc<FakeLimits>,
    pub file: Arc<PartialFile>,
    /// What it failed with, and whether its data is of no more use.
    pub failure: Option<(Error, bool)>,
    /// What the manager answers when asked for a fresh link, and the links it was asked about.
    pub refresh: Refresh,
    pub refreshes: Vec<String>,
    /// It never answers.
    pub keeps_quiet: bool,
    pub arrived: BTreeMap<NetworkId, u64>,
    /// The most blocks at once that a hedge or a split was working at.
    pub saw_hedge: bool,
    pub saw_split: bool,
    pub running: bool,
    outbox: Outbox,
    events: Receiver<WorkerEvent>,
    sink: Arc<ToChannel>,
    meters: BTreeMap<StreamId, VecDeque<(Instant, u64)>>,
    tick: Duration,
    next_tick: Instant,
    run: u64,
    _folder: TestFolder,
}

impl Rig {
    pub fn new(origin: &Origin, setup: Setup) -> Self {
        let connector = Arc::new(Tap::default());
        Self::over(origin, setup, connector)
    }

    pub fn over(origin: &Origin, setup: Setup, connector: Arc<Tap>) -> Self {
        origin.know(connector.ports.clone());
        Self::build(origin, setup, connector.clone(), connector)
    }

    /// Over another connector than the pretended one.
    pub fn with(origin: &Origin, setup: Setup, connector: Arc<dyn Connector>) -> Self {
        Self::build(origin, setup, Arc::default(), connector)
    }

    fn build(origin: &Origin, setup: Setup, tap: Arc<Tap>, connector: Arc<dyn Connector>) -> Self {
        let folder = TestFolder::new();
        let name = SafeFileName::new("file.bin");
        let file = Arc::new(PartialFile::reserve(folder.path(), &name).unwrap());
        let served = origin.file();
        let limits = Arc::new(FakeLimits::default());
        let http = HttpEngine::new(HttpServices {
            connector,
            limits: setup.limits.unwrap_or_else(|| limits.clone()),
            workers: runtime().handle().clone(),
            timings: HttpTimings {
                probe: ms(2_000),
                transfer: setup.timings,
            },
        });
        let mut download = multi_streams_types::fakes::download(1, 0);
        let size = setup.size.unwrap_or(served.content.len() as u64);
        download.info.url = setup.url.unwrap_or_else(|| origin.url("/file.bin"));
        download.info.total_bytes = size;
        download.info.networks = (1..)
            .zip(&setup.networks)
            .map(|(last, name)| DownloadNetwork::new(&network(name, last), true))
            .collect();
        let state::Transfer::Http(http_state) = &mut download.transfer else {
            unreachable!()
        };
        let block = if setup.splittable { setup.block } else { size };
        http_state.details.block_size = block;
        http_state.details.streams_per_network = setup.splittable.then_some(setup.streams);
        http_state.blocks = plan_blocks(size, block).unwrap();
        let transfer = http.transfer(HttpJob {
            url: download.info.url.clone(),
            validators: FileValidators {
                etag: served.etag,
                last_modified: served.last_modified,
            },
            browser: setup.browser,
            streams: setup.streams,
            file: file.clone(),
        });
        let (sender, events) = channel();
        Self {
            download,
            transfer,
            http,
            connector: tap,
            limits,
            file,
            failure: None,
            refresh: Box::new(|_| None),
            refreshes: Vec::new(),
            keeps_quiet: false,
            arrived: BTreeMap::new(),
            saw_hedge: false,
            saw_split: false,
            running: false,
            outbox: Outbox::default(),
            events,
            sink: Arc::new(ToChannel(sender)),
            meters: BTreeMap::new(),
            tick: setup.tick,
            next_tick: Instant::now(),
            run: 0,
            _folder: folder,
        }
    }

    pub fn state(&self) -> &state::HttpTransfer {
        match &self.download.transfer {
            state::Transfer::Http(http) => http,
            _ => unreachable!(),
        }
    }

    fn state_mut(&mut self) -> &mut state::HttpTransfer {
        match &mut self.download.transfer {
            state::Transfer::Http(http) => http,
            _ => unreachable!(),
        }
    }

    pub fn call<T>(&mut self, call: impl FnOnce(&mut dyn HttpTransfer, &mut TransferCx) -> T) -> T {
        let mut cx = TransferCx {
            download: &mut self.download,
            now: Instant::now(),
            wall: 0,
            present: None,
            outbox: &mut self.outbox,
        };
        let result = call(&mut *self.transfer, &mut cx);
        self.check();
        self.serve();
        result
    }

    /// Does what the transfer asked for.
    fn serve(&mut self) {
        let now = Instant::now();
        for arrived in std::mem::take(&mut self.outbox.arrived) {
            *self.arrived.entry(arrived.network).or_default() += arrived.bytes;
            let meter = self.meters.entry(arrived.stream).or_default();
            meter.push_back((now, arrived.bytes));
        }
        for action in std::mem::take(&mut self.outbox.actions) {
            match action {
                HostAction::Changed | HostAction::Note { .. } => {}
                HostAction::Reconcile => self.call(|transfer, cx| transfer.reconcile(cx)),
                HostAction::FailDownload { error, discard } => self.fail(error, discard),
                HostAction::FailNetwork { network, error } => {
                    self.set_status(&network, NetworkStatus::Failed(error.clone()));
                    self.call(|transfer, cx| transfer.reconcile(cx));
                    let usable = |network: &DownloadNetwork| {
                        matches!(
                            network.status,
                            NetworkStatus::On | NetworkStatus::Unreachable
                        )
                    };
                    if !self.download.info.networks.iter().any(usable) {
                        self.fail(error, false);
                    }
                }
                HostAction::RefreshLink { refused } => {
                    self.refreshes.push(refused.clone());
                    if self.keeps_quiet {
                        continue;
                    }
                    let fresh = (self.refresh)(&refused);
                    self.call(|transfer, cx| transfer.link_refreshed(&refused, fresh, cx));
                }
                action => unreachable!("only an upload asks for {action:?}"),
            }
        }
    }

    fn fail(&mut self, error: Error, discard: bool) {
        if self.running {
            self.failure.get_or_insert((error, discard));
            self.stop_now(Stop::Failed);
        }
    }

    pub fn set_status(&mut self, id: &NetworkId, status: NetworkStatus) {
        let mut networks = self.download.info.networks.iter_mut();
        networks.find(|n| n.id == *id).unwrap().status = status;
    }

    /// Switches a network off, on, or takes it away.
    pub fn network(&mut self, id: &str, status: NetworkStatus) {
        self.set_status(&id.into(), status);
        self.call(|transfer, cx| transfer.reconcile(cx));
    }

    // --- running --------------------------------------------------------------------------------

    pub fn start(&mut self) {
        assert_eq!(self.transfer.workers(), 0);
        if self.run > 0 {
            self.transfer.use_file(self.file.clone());
        }
        self.run += 1;
        self.running = true;
        self.failure = None;
        self.next_tick = Instant::now() + self.tick;
        self.transfer.reset(Run {
            download: self.download.id(),
            id: RunId(self.run),
            events: self.sink.clone(),
        });
        self.call(|transfer, cx| transfer.reconcile(cx));
    }

    fn stop_now(&mut self, why: Stop) {
        self.running = false;
        self.call(|transfer, cx| transfer.stop(why, cx));
    }

    /// Waits for the next message or tick.
    pub fn step(&mut self) {
        let now = Instant::now();
        if self.running && now >= self.next_tick {
            self.next_tick = now + self.tick;
            self.measure(now);
            self.call(|transfer, cx| transfer.tick(cx));
            return;
        }
        let wait = if self.running {
            (self.next_tick - now).min(ms(1_000))
        } else {
            PATIENCE
        };
        match self.events.recv_timeout(wait) {
            Ok(event) => self.call(|transfer, cx| transfer.on_event(event, cx)),
            Err(RecvTimeoutError::Timeout) if self.running => {}
            Err(error) => panic!("a worker never ended: {error}"),
        }
    }

    /// The speeds, as the manager writes them: over the last second.
    fn measure(&mut self, now: Instant) {
        let window = ms(1_000);
        self.meters.retain(|_, meter| {
            meter.retain(|(at, _)| now.saturating_duration_since(*at) < window);
            !meter.is_empty()
        });
        let speeds: BTreeMap<_, _> = (self.meters.iter())
            .map(|(id, meter)| (*id, meter.iter().map(|(_, bytes)| *bytes as f64).sum()))
            .collect();
        for stream in &mut self.state_mut().streams {
            stream.speed = speeds.get(&stream.id).copied().unwrap_or(0.0);
        }
    }

    /// Runs until something is so. Panics with the state of things if it never is.
    pub fn until(&mut self, what: &str, mut so: impl FnMut(&mut Self) -> bool) {
        let began = Instant::now();
        while !so(self) {
            assert!(
                began.elapsed() < PATIENCE,
                "{what}: never. {:#?} {:?}",
                self.state().streams,
                self.failure
            );
            assert!(self.running, "{what}: it ended with {:?}", self.failure);
            self.step();
        }
    }

    pub fn run_for(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while Instant::now() < end && self.running {
            let wait = end.saturating_duration_since(Instant::now());
            self.next_tick = self.next_tick.min(Instant::now() + wait.max(ms(1)));
            self.step();
        }
    }

    /// Until every worker has ended.
    pub fn wind_down(&mut self) {
        while self.transfer.workers() > 0 {
            self.step();
        }
        // Nobody but the manager holds the file once a run is over.
        assert_eq!(Arc::strong_count(&self.file), 1);
    }

    pub fn stop(&mut self, why: Stop) {
        self.stop_now(why);
        self.wind_down();
    }

    pub fn pause(&mut self) {
        self.stop(Stop::Paused);
    }

    fn is_done(&self) -> bool {
        self.state().blocks.iter().all(|block| block.is_done())
    }

    /// Goes on until all is in, and compares the file.
    pub fn finish(&mut self, expected: &[u8]) {
        self.until("done", |rig| rig.is_done());
        self.stop(Stop::Finished);
        assert_eq!(self.download.info.bytes_downloaded, expected.len() as u64);
        self.same_as(expected);
    }

    pub fn same_as(&self, expected: &[u8]) {
        let size = expected.len() as u64;
        // Published like the manager would, to be sure that the file is whole and closed.
        let path = self.file.publish(Some(size), |_| Ok(())).unwrap();
        let written = std::fs::read(path).unwrap();
        assert!(sha256(&written) == sha256(expected), "the file is wrong");
    }

    /// Starts it and runs it to the end.
    pub fn complete(&mut self, origin: &Origin) {
        self.start();
        self.finish(&origin.file().content);
    }

    /// Runs until it has failed, and tells with what.
    pub fn fails(&mut self) -> (Error, bool) {
        let began = Instant::now();
        while self.running {
            assert!(!self.is_done(), "it completed");
            assert!(began.elapsed() < PATIENCE, "it never failed");
            self.step();
        }
        self.wind_down();
        self.failure.clone().unwrap()
    }

    // --- looking --------------------------------------------------------------------------------

    pub fn retries(&self) -> u32 {
        self.download.info.networks.iter().map(|n| n.retries).sum()
    }

    pub fn got(&self, network: &str) -> u64 {
        let network = self.download.info.network(&network.into());
        network.unwrap().bytes_downloaded
    }

    pub fn status(&self, network: &str) -> NetworkStatus {
        let network = self.download.info.network(&network.into());
        network.unwrap().status.clone()
    }

    pub fn streams(&self) -> usize {
        self.state().streams.len()
    }

    pub fn set_streams(&mut self, streams: Streams) -> Result<(), Error> {
        self.call(|transfer, cx| transfer.set_streams(streams, cx))?;
        self.state_mut().details.streams_per_network = Some(streams);
        Ok(())
    }

    pub fn wake(&mut self, reconnect: bool) {
        self.call(|transfer, cx| transfer.wake(&NetworkFilter::All, reconnect, cx));
    }

    pub fn same_file(&self, url: &str) -> SameFile {
        let request = SameFileRequest {
            link: LinkRequest {
                url: url.to_owned(),
                browser: None,
            },
            validators: FileValidators::default(),
            network: "Wi-Fi".into(),
            blocks: self.state().blocks.clone(),
            total_bytes: self.download.info.total_bytes,
            file: self.file.clone(),
        };
        runtime().block_on(self.http.same_file(request))
    }

    /// Adopts a link as the manager does when the user insists: the last blocks are fetched again.
    pub fn force_link(&mut self, link: NewLink, blocks: usize) {
        self.transfer.use_link(link);
        multi_streams_types::progress::rewind_blocks(&mut self.state_mut().blocks, blocks);
        let (mut total, mut shares) = (0, BTreeMap::<NetworkId, u64>::new());
        for block in &self.state().blocks {
            total += block.downloaded();
            for (network, bytes) in block.progress.shares() {
                *shares.entry(network.clone()).or_default() += bytes;
            }
        }
        self.download.info.bytes_downloaded = total;
        for network in &mut self.download.info.networks {
            network.bytes_downloaded = shares.get(&network.id).copied().unwrap_or(0);
        }
    }

    /// What must hold at any moment.
    fn check(&mut self) {
        let info = &self.download.info;
        let state::Transfer::Http(http) = &self.download.transfer else {
            unreachable!()
        };
        let mut total = 0;
        let mut shares: BTreeMap<&NetworkId, u64> = BTreeMap::new();
        for (index, block) in http.blocks.iter().enumerate() {
            assert_eq!(block.index, index);
            total += block.downloaded();
            for (network, bytes) in block.progress.shares() {
                *shares.entry(network).or_default() += bytes;
            }
            if let Some(size) = block.size() {
                assert!(block.downloaded() <= size);
                if block.is_completed() {
                    assert_eq!(
                        block.downloaded(),
                        size,
                        "block {index} is done and not full"
                    );
                }
            }
        }
        assert_eq!(info.bytes_downloaded, total, "the blocks add up");
        for network in &info.networks {
            let share = shares.get(&network.id).copied().unwrap_or(0);
            assert_eq!(network.bytes_downloaded, share, "{} adds up", network.id);
        }
        let mut ids: Vec<_> = http.streams.iter().map(|stream| stream.id).collect();
        ids.dedup();
        assert_eq!(ids.len(), http.streams.len(), "no stream is there twice");
        assert!(http.details.peak_streams as usize >= http.streams.len());
        if !self.running || self.failure.is_some() {
            return;
        }
        let mut claims: BTreeMap<usize, (u32, u32)> = BTreeMap::new();
        for stream in &http.streams {
            if let StreamStatus::Downloading(claim) = &stream.status {
                let count = claims.entry(claim.block).or_default();
                match claim.kind {
                    AttemptKind::Primary => count.0 += 1,
                    AttemptKind::Hedge => {
                        count.1 += 1;
                        self.saw_hedge = true;
                    }
                    AttemptKind::Split => self.saw_split = true,
                }
            }
        }
        for block in &http.blocks {
            let (primaries, hedges) = claims.get(&block.index).copied().unwrap_or_default();
            assert!(primaries <= 1, "block {} is fetched twice", block.index);
            assert!(hedges <= 2, "block {} is raced too often", block.index);
            let in_flight = block.status == BlockStatus::Downloading;
            assert_eq!(
                in_flight,
                primaries == 1,
                "block {}: {block:?}",
                block.index
            );
        }
    }
}
