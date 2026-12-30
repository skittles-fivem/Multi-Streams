//! The download loop with a protocol as unlike HTTP as can be: a read has a start but no end, as
//! with FTP, so every session is spent after one part. And with a disk that is slow, full or gone.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use multi_streams_net::fakes::{FakeLimits, network};
use multi_streams_transfer::download::{Downloader, DownloaderParts, NoLinks};
use multi_streams_transfer::plan::AutoStreams;
use multi_streams_transfer::session::{
    Abilities, ReadEnd, Reads, Session, SessionError, Sessions, SharedEnd, Sink,
};
use multi_streams_transfer::storage::Storage;
use multi_streams_transfer::timings::TransferTimings;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::layout::plan_blocks;
use multi_streams_types::state::{
    self, AttemptKind, Download, DownloadNetwork, NetworkStatus, StreamStatus, Streams,
};
use multi_streams_types::transfer::{
    EventSink, HostAction, Outbox, Run, RunId, Stop, TransferCx, WorkerEvent,
};
use tokio::runtime::Runtime;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const PIECE: u64 = 16 * KIB;
const PATIENCE: Duration = Duration::from_secs(60);

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn runtime() -> &'static Runtime {
    static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap()
    });
    &RUNTIME
}

// --- the server ---------------------------------------------------------------------------------

/// How a read goes wrong.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fault {
    /// It breaks after so many bytes.
    Break(u64),
    /// It says it is done though it isn't.
    Lie(u64),
    Panic,
    LinkRefused,
    /// The server says no, for good.
    No,
    /// One connection too many, and how long to stay away.
    Crowded(Option<Duration>),
    /// It never answers.
    Silent,
    /// It takes this long to answer.
    Late(Duration),
    /// So many bytes a second.
    Slow(u64),
}

/// A file in memory, and who reads it.
struct Memory {
    content: Vec<u8>,
    /// Bytes a second, for each session.
    rate: Option<u64>,
    abilities: Abilities,
    fault: Mutex<Box<dyn FnMut(u64) -> Option<Fault> + Send>>,
    /// Where each read began.
    reads: Mutex<Vec<u64>>,
    whole: AtomicBool,
    opened: AtomicU64,
    /// Handed on, whether or not anybody wanted it.
    sent: AtomicU64,
    /// How many it serves at once, if not everybody, and what it tells the others.
    places: Mutex<Option<(u64, Fault)>>,
    serving: AtomicU64,
    /// How many were turned away.
    turned_away: AtomicU64,
}

/// A place at the server, for as long as a read lasts.
struct Place(Arc<Memory>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.serving.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Memory {
    fn new(size: u64) -> Self {
        let mut random = multi_streams_testkit::Random(5);
        Self {
            content: (0..size).map(|_| random.next_u64() as u8).collect(),
            rate: None,
            abilities: Abilities { hedges: false },
            fault: Mutex::new(Box::new(|_| None)),
            reads: Mutex::default(),
            whole: AtomicBool::new(false),
            opened: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            places: Mutex::default(),
            serving: AtomicU64::new(0),
            turned_away: AtomicU64::new(0),
        }
    }

    fn faulty(self, fault: impl FnMut(u64) -> Option<Fault> + Send + 'static) -> Self {
        *self.fault.lock().unwrap() = Box::new(fault);
        self
    }

    fn reads(&self) -> Vec<u64> {
        self.reads.lock().unwrap().clone()
    }
}

struct MemorySessions(Arc<Memory>);

impl Sessions for MemorySessions {
    fn abilities(&self) -> Abilities {
        self.0.abilities
    }

    fn open<'a>(
        &'a self,
        _network: &'a NetworkId,
        reads: Reads,
        _deadline: Instant,
    ) -> BoxFuture<'a, Result<Box<dyn Session>, SessionError>> {
        self.0.opened.fetch_add(1, Ordering::SeqCst);
        self.0
            .whole
            .fetch_or(reads == Reads::Whole, Ordering::SeqCst);
        let session = MemorySession {
            memory: self.0.clone(),
            spent: false,
        };
        Box::pin(std::future::ready(
            Ok(Box::new(session) as Box<dyn Session>),
        ))
    }
}

struct MemorySession {
    memory: Arc<Memory>,
    spent: bool,
}

impl Session for MemorySession {
    fn read<'a>(
        &'a mut self,
        from: u64,
        end: &'a SharedEnd,
        to: &'a mut dyn Sink,
    ) -> BoxFuture<'a, Result<ReadEnd, SessionError>> {
        Box::pin(async move {
            assert!(!self.spent, "a spent session is asked again");
            self.spent = true;
            let memory = &self.memory;
            memory.reads.lock().unwrap().push(from);
            let serving = memory.serving.fetch_add(1, Ordering::SeqCst);
            let _place = Place(memory.clone());
            let places = *memory.places.lock().unwrap();
            let fault = match places {
                Some((places, fault)) if serving >= places => {
                    memory.turned_away.fetch_add(1, Ordering::SeqCst);
                    Some(fault)
                }
                _ => (memory.fault.lock().unwrap())(from),
            };
            let broken = |kind| Error::new(kind, "It broke");
            match fault {
                Some(Fault::Panic) => panic!("on purpose"),
                Some(Fault::No) => {
                    return Err(SessionError::Final(broken(ErrorKind::RemoteDenied)));
                }
                Some(Fault::Silent) => std::future::pending().await,
                Some(Fault::Late(wait)) => tokio::time::sleep(wait).await,
                Some(Fault::Crowded(retry_after)) => {
                    return Err(SessionError::Refused {
                        error: broken(ErrorKind::Other),
                        retry_after,
                    });
                }
                Some(Fault::LinkRefused) => {
                    return Err(SessionError::LinkRefused {
                        error: Error::range_status(403),
                        link: 0,
                        crowded: false,
                    });
                }
                _ => {}
            }
            let rate = match fault {
                Some(Fault::Slow(rate)) => Some(rate),
                _ => memory.rate,
            };
            let size = memory.content.len() as u64;
            let mut position = from;
            let mut due = tokio::time::Instant::now();
            // It goes on to the end of the file for as long as it is let.
            while position < size && position < end.get() {
                match fault {
                    Some(Fault::Break(after)) if position - from >= after => {
                        let error = broken(ErrorKind::ConnectionInterrupted);
                        return Err(SessionError::Connection(error));
                    }
                    Some(Fault::Lie(after)) if position - from >= after => break,
                    _ => {}
                }
                let next = size.min(position + PIECE);
                let data = &memory.content[position as usize..next as usize];
                memory.sent.fetch_add(next - position, Ordering::SeqCst);
                to.take(Bytes::copy_from_slice(data)).await?;
                if let Some(rate) = rate {
                    due += Duration::from_secs_f64((next - position) as f64 / rate as f64);
                    tokio::time::sleep_until(due).await;
                }
                position = next;
            }
            Ok(ReadEnd::Spent)
        })
    }
}

// --- the disk -----------------------------------------------------------------------------------

struct Disk {
    data: Mutex<Vec<u8>>,
    /// Bytes a second for all writes together, which wait for each other.
    rate: Mutex<Option<u64>>,
    turn: Mutex<()>,
    written: AtomicU64,
    writes: AtomicU64,
    failure: Mutex<Option<Error>>,
}

impl Disk {
    fn new(size: u64) -> Self {
        Self {
            data: Mutex::new(vec![0; size as usize]),
            rate: Mutex::default(),
            turn: Mutex::default(),
            written: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            failure: Mutex::default(),
        }
    }
}

impl Storage for Disk {
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        let rate = *self.rate.lock().unwrap();
        if let Some(rate) = rate {
            let _turn = self.turn.lock().unwrap();
            std::thread::sleep(Duration::from_secs_f64(data.len() as f64 / rate as f64));
        }
        // Held until the write is counted: once a test has set it, no write is still under way.
        let failure = self.failure.lock().unwrap();
        if let Some(error) = &*failure {
            return Err(error.clone());
        }
        let from = offset as usize;
        self.data.lock().unwrap()[from..from + data.len()].copy_from_slice(data);
        self.written.fetch_add(data.len() as u64, Ordering::SeqCst);
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn empty(&self) -> Result<(), Error> {
        self.data.lock().unwrap().fill(0);
        Ok(())
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        let from = offset as usize;
        buffer.copy_from_slice(&self.data.lock().unwrap()[from..from + buffer.len()]);
        Ok(buffer.len())
    }
}

// --- the manager --------------------------------------------------------------------------------

struct ToChannel(Sender<WorkerEvent>);

impl EventSink for ToChannel {
    fn send(&self, event: WorkerEvent) {
        let _ = self.0.send(event);
    }
}

struct Rig {
    download: Download,
    downloader: Downloader<NoLinks>,
    memory: Arc<Memory>,
    disk: Arc<Disk>,
    outbox: Outbox,
    events: Receiver<WorkerEvent>,
    sink: Arc<ToChannel>,
    next_tick: Instant,
    running: bool,
    failure: Option<(Error, bool)>,
    kinds: BTreeSet<&'static str>,
    /// A block was being fetched, but by nobody from where it had got to.
    saw_orphan: bool,
    /// The most that was handed on and not yet written.
    most_held: u64,
}

struct Setup {
    block: u64,
    streams: Streams,
    auto: AutoStreams,
    splittable: bool,
    hedge: Duration,
    silent: Duration,
    patient: Duration,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            block: 256 * KIB,
            streams: Streams::fixed(2).unwrap(),
            auto: AutoStreams::default(),
            splittable: true,
            hedge: PATIENCE,
            silent: PATIENCE,
            patient: PATIENCE,
        }
    }
}

impl Rig {
    fn new(memory: Memory, setup: Setup) -> Self {
        let memory = Arc::new(memory);
        let size = memory.content.len() as u64;
        let disk = Arc::new(Disk::new(size));
        let mut download = multi_streams_types::fakes::download(1, 0);
        download.info.total_bytes = size;
        download.info.networks = vec![DownloadNetwork::new(&network("Wi-Fi", 1), true)];
        let state::Transfer::Http(http) = &mut download.transfer else {
            unreachable!()
        };
        let block = if setup.splittable { setup.block } else { size };
        http.details.streams_per_network = setup.splittable.then_some(setup.streams);
        http.blocks = plan_blocks(size, block).unwrap();
        let downloader = Downloader::new(DownloaderParts {
            sessions: Arc::new(MemorySessions(memory.clone())),
            links: NoLinks,
            limits: Arc::new(FakeLimits::default()),
            handle: runtime().handle().clone(),
            timings: TransferTimings {
                silent: setup.silent,
                patient: setup.patient,
                warm_up: PATIENCE,
                hedge: setup.hedge,
                retry: ms(10),
                ..TransferTimings::default()
            },
            streams: setup.streams,
            auto: setup.auto,
            file: disk.clone(),
        });
        let (sender, events) = channel();
        Self {
            download,
            downloader,
            memory,
            disk,
            outbox: Outbox::default(),
            events,
            sink: Arc::new(ToChannel(sender)),
            next_tick: Instant::now(),
            running: false,
            failure: None,
            kinds: BTreeSet::new(),
            saw_orphan: false,
            most_held: 0,
        }
    }

    fn state(&self) -> &state::HttpTransfer {
        match &self.download.transfer {
            state::Transfer::Http(http) => http,
            _ => unreachable!(),
        }
    }

    fn call<T>(&mut self, call: impl FnOnce(&mut Downloader<NoLinks>, &mut TransferCx) -> T) -> T {
        let mut cx = TransferCx {
            download: &mut self.download,
            now: Instant::now(),
            wall: 0,
            present: None,
            outbox: &mut self.outbox,
        };
        let result = call(&mut self.downloader, &mut cx);
        let written = self.disk.written.load(Ordering::SeqCst);
        let sent = self.memory.sent.load(Ordering::SeqCst);
        self.most_held = self.most_held.max(sent.saturating_sub(written));
        let blocks: u64 = self.state().blocks.iter().map(|b| b.downloaded()).sum();
        assert_eq!(self.download.info.bytes_downloaded, blocks);
        assert!(blocks <= written, "only what is on the disk counts");
        let kinds: Vec<_> = (self.state().streams.iter())
            .filter_map(|stream| match &stream.status {
                StreamStatus::Downloading(claim) => Some(match claim.kind {
                    AttemptKind::Primary => "primary",
                    AttemptKind::Hedge => "hedge",
                    AttemptKind::Split => "split",
                }),
                _ => None,
            })
            .collect();
        self.kinds.extend(kinds);
        let claims: Vec<_> = self
            .state()
            .streams
            .iter()
            .filter_map(|s| s.claim())
            .collect();
        self.saw_orphan |= claims.iter().any(|claim| {
            let mut same = claims.iter().filter(|other| other.block == claim.block);
            !same.any(|other| other.kind == AttemptKind::Primary)
        });
        for action in std::mem::take(&mut self.outbox.actions) {
            match action {
                HostAction::FailDownload { error, discard } => self.fail(error, discard),
                HostAction::FailNetwork { error, .. } => {
                    self.download.info.networks[0].status = NetworkStatus::Failed(error.clone());
                    self.fail(error, false);
                }
                _ => {}
            }
        }
        result
    }

    fn fail(&mut self, error: Error, discard: bool) {
        if self.failure.is_none() {
            self.failure = Some((error, discard));
            self.stop(Stop::Failed);
        }
    }

    fn start(&mut self, run: u64) {
        self.downloader.reset(Run {
            download: self.download.id(),
            id: RunId(run),
            events: self.sink.clone(),
        });
        self.running = true;
        self.next_tick = Instant::now() + ms(100);
        self.call(|downloader, cx| downloader.reconcile(cx));
    }

    fn stop(&mut self, why: Stop) {
        self.running = false;
        self.call(|downloader, cx| downloader.stop(why, cx));
    }

    fn step(&mut self) {
        let now = Instant::now();
        if self.running && now >= self.next_tick {
            self.next_tick = now + ms(100);
            self.call(|downloader, cx| downloader.tick(cx));
            return;
        }
        let wait = if self.running {
            self.next_tick - now
        } else {
            PATIENCE
        };
        match self.events.recv_timeout(wait) {
            Ok(event) => self.call(|downloader, cx| downloader.on_event(event, cx)),
            Err(error) => assert!(self.running, "a worker never ended: {error}"),
        }
    }

    fn until(&mut self, so: impl Fn(&Self) -> bool) {
        let began = Instant::now();
        while !so(self) {
            assert!(self.running, "{:?}", self.failure);
            assert!(began.elapsed() < PATIENCE, "never");
            self.step();
        }
    }

    fn wind_down(&mut self) {
        while self.downloader.workers() > 0 {
            self.step();
        }
        assert_eq!(Arc::strong_count(&self.disk), 1);
    }

    fn finish(&mut self) {
        self.until(|rig| rig.state().blocks.iter().all(|block| block.is_done()));
        self.stop(Stop::Finished);
        self.wind_down();
        assert!(*self.disk.data.lock().unwrap() == self.memory.content);
    }

    fn complete(memory: Memory, setup: Setup) -> Self {
        let mut rig = Self::new(memory, setup);
        rig.start(1);
        rig.finish();
        rig
    }

    fn fails(memory: Memory, setup: Setup) -> (Self, Error, bool) {
        let mut rig = Self::new(memory, setup);
        rig.start(1);
        while rig.running {
            rig.step();
        }
        rig.wind_down();
        let (error, discard) = rig.failure.clone().unwrap();
        (rig, error, discard)
    }
}

// --- a start but no end -------------------------------------------------------------------------

#[test]
fn a_protocol_without_an_end_fills_the_same_file() {
    let rig = Rig::complete(Memory::new(5 * MIB + 3), Setup::default());
    let blocks = rig.state().blocks.len() as u64;
    assert_eq!(blocks, 21);
    // A new session for each part, as each was spent.
    assert_eq!(rig.memory.opened.load(Ordering::SeqCst), blocks);
    // What went past an end was dropped, not written.
    assert_eq!(rig.disk.written.load(Ordering::SeqCst), 5 * MIB + 3);
    assert_eq!(rig.download.info.networks[0].retries, 0);
}

#[test]
fn its_last_blocks_are_shared_and_never_raced() {
    let mut memory = Memory::new(5 * MIB);
    memory.rate = Some(MIB);
    let setup = Setup {
        block: MIB,
        streams: Streams::fixed(4).unwrap(),
        // At once, if racing were allowed.
        hedge: ms(1),
        ..Setup::default()
    };
    let rig = Rig::complete(memory, setup);
    assert!(rig.kinds.contains("split"));
    assert!(!rig.kinds.contains("hedge"));
    // Once the frontier reaches a part, whoever fetches that one carries the block.
    assert!(!rig.saw_orphan);
    assert_eq!(rig.disk.written.load(Ordering::SeqCst), 5 * MIB);
    assert!(rig.memory.sent.load(Ordering::SeqCst) < 5 * MIB + 20 * PIECE);
}

#[test]
fn a_slower_part_carries_the_block_on_once_the_front_is_in() {
    // The second block is a quarter as long, so its stream is free early on.
    let mut memory = Memory::new(5 * MIB / 2)
        .faulty(|from| (from % (2 * MIB) != 0).then_some(Fault::Slow(256 * KIB)));
    memory.rate = Some(2 * MIB);
    let setup = Setup {
        block: 2 * MIB,
        ..Setup::default()
    };
    let rig = Rig::complete(memory, setup);
    assert!(rig.kinds.contains("split"));
    assert!(!rig.saw_orphan);
    assert_eq!(rig.disk.written.load(Ordering::SeqCst), 5 * MIB / 2);
}

#[test]
fn a_protocol_that_allows_it_is_raced() {
    let mut memory = Memory::new(MIB).faulty({
        let mut first = true;
        move |from| (from == 0 && std::mem::take(&mut first)).then_some(Fault::Slow(20 * KIB))
    });
    memory.abilities.hedges = true;
    let setup = Setup {
        hedge: ms(200),
        ..Setup::default()
    };
    let rig = Rig::complete(memory, setup);
    assert!(rig.kinds.contains("hedge"));
}

#[test]
fn a_protocol_brings_its_own_numbers_for_auto() {
    let mut memory = Memory::new(16 * MIB);
    memory.rate = Some(2 * MIB);
    let setup = Setup {
        block: 128 * KIB,
        streams: Streams::Auto,
        auto: AutoStreams { start: 2, most: 4 },
        ..Setup::default()
    };
    let mut rig = Rig::new(memory, setup);
    rig.start(1);
    assert_eq!(rig.state().streams.len(), 2);
    rig.finish();
    assert_eq!(rig.state().details.peak_streams, 4);
}

#[test]
fn a_break_goes_on_from_the_disk() {
    let mut breaks = 6;
    let memory = Memory::new(3 * MIB).faulty(move |_| {
        breaks -= i32::from(breaks > 0);
        (breaks > 0).then_some(Fault::Break(2 * PIECE))
    });
    let rig = Rig::complete(memory, Setup::default());
    assert_eq!(rig.download.info.networks[0].retries, 5);
    // Nothing that was written is asked for again.
    let reads = rig.memory.reads();
    let distinct: BTreeSet<_> = reads.iter().collect();
    assert_eq!(distinct.len(), reads.len());
    assert_eq!(rig.disk.written.load(Ordering::SeqCst), 3 * MIB);
}

#[test]
fn a_session_that_says_it_is_done_too_early_is_not_believed() {
    let mut lies = 3;
    let memory = Memory::new(MIB).faulty(move |_| {
        lies -= i32::from(lies > 0);
        (lies > 0).then_some(Fault::Lie(PIECE))
    });
    let rig = Rig::complete(memory, Setup::default());
    assert_eq!(rig.download.info.networks[0].retries, 2);
}

#[test]
fn a_file_that_cannot_be_split_is_read_whole_and_from_the_start() {
    let mut first = true;
    let memory = Memory::new(MIB)
        .faulty(move |_| std::mem::take(&mut first).then_some(Fault::Break(4 * PIECE)));
    let setup = Setup {
        splittable: false,
        ..Setup::default()
    };
    let rig = Rig::complete(memory, setup);
    assert!(rig.memory.whole.load(Ordering::SeqCst));
    assert_eq!(rig.memory.reads(), [0, 0]);
}

#[test]
fn a_refused_link_nobody_can_renew_is_an_ordinary_failure() {
    let memory = Memory::new(MIB).faulty(|_| Some(Fault::LinkRefused));
    let (rig, error, discard) = Rig::fails(memory, Setup::default());
    assert!(error.is_link_refused() && !discard);
    assert_eq!(rig.memory.reads().len(), 12);
}

#[test]
fn a_server_that_says_no_for_good_is_not_asked_over_and_over() {
    let memory = Memory::new(MIB).faulty(|_| Some(Fault::No));
    let (rig, error, discard) = Rig::fails(memory, Setup::default());
    assert_eq!((error.kind(), discard), (ErrorKind::RemoteDenied, false));
    // Each stream may have been on its way already, but none comes back.
    assert!(rig.memory.reads().len() <= 4, "{:?}", rig.memory.reads());
}

#[test]
fn a_worker_that_panics_fails_the_download_and_leaves_nobody_behind() {
    let memory = Memory::new(MIB).faulty(|from| (from > 0).then_some(Fault::Panic));
    let (_, error, discard) = Rig::fails(memory, Setup::default());
    assert_eq!(error.detail(), "A part of this download stopped working");
    assert!(!discard);
}

// --- the disk -----------------------------------------------------------------------------------

#[test]
fn a_slow_disk_holds_the_streams_and_not_the_memory() {
    let streams = 16;
    let setup = Setup {
        block: MIB,
        streams: Streams::fixed(streams).unwrap(),
        ..Setup::default()
    };
    let mut rig = Rig::new(Memory::new(40 * MIB), setup);
    *rig.disk.rate.lock().unwrap() = Some(12 * MIB);
    rig.start(1);
    rig.until(|rig| rig.state().details.disk_limited);
    rig.finish();
    // Each holds what fits its buffer and the piece that filled it.
    let most = u64::from(streams) * (512 * KIB + PIECE);
    assert!(rig.most_held <= most, "{} against {most}", rig.most_held);
    // The server was quick, so without a bound all of it would have been here.
    assert!(rig.most_held > 4 * MIB, "the disk really was behind");
    assert!(
        !rig.state().details.disk_limited,
        "shown only while it runs"
    );
}

/// How many streams have data coming.
fn busy(rig: &Rig) -> u64 {
    rig.memory.serving.load(Ordering::SeqCst)
}

#[test]
fn streams_a_server_turned_away_come_back_once_it_takes_them() {
    let memory = Memory {
        rate: Some(64 * KIB),
        ..Memory::new(48 * MIB)
    };
    *memory.places.lock().unwrap() = Some((6, Fault::Crowded(None)));
    let setup = Setup {
        block: 128 * KIB,
        streams: Streams::fixed(32).unwrap(),
        ..Setup::default()
    };
    let mut rig = Rig::new(memory, setup);
    rig.start(1);
    rig.until(|rig| rig.state().streams.len() <= 6);
    *rig.memory.places.lock().unwrap() = None;
    let began = Instant::now();
    // The rig gives up after a while of its own, so it is asked again and again.
    while busy(&rig) < 32 {
        assert!(began.elapsed() < Duration::from_secs(40), "{}", busy(&rig));
        rig.step();
    }
    rig.stop(Stop::Paused);
    rig.wind_down();
}

#[test]
fn those_a_server_serves_go_on_while_one_too_many_is_told_to_wait() {
    let memory = Memory {
        rate: Some(MIB),
        ..Memory::new(24 * MIB)
    };
    *memory.places.lock().unwrap() = Some((6, Fault::Crowded(Some(Duration::from_secs(60)))));
    let setup = Setup {
        block: 128 * KIB,
        streams: Streams::fixed(8).unwrap(),
        ..Setup::default()
    };
    let mut rig = Rig::new(memory, setup);
    rig.start(1);
    // Many blocks each, so they had to be given new ones in that minute.
    let began = Instant::now();
    rig.until(|rig| rig.download.info.bytes_downloaded > 12 * MIB);
    assert!(began.elapsed() < Duration::from_secs(20));
    assert!(rig.memory.turned_away.load(Ordering::SeqCst) >= 1);
    rig.stop(Stop::Paused);
    rig.wind_down();
}

#[test]
fn a_served_stream_that_loses_its_place_does_not_stop_the_others() {
    let memory = Memory {
        rate: Some(MIB),
        ..Memory::new(64 * MIB)
    };
    let setup = Setup {
        block: 128 * KIB,
        streams: Streams::fixed(8).unwrap(),
        ..Setup::default()
    };
    let mut rig = Rig::new(memory, setup);
    rig.start(1);
    rig.until(|rig| rig.download.info.bytes_downloaded > 4 * MIB);
    let wait = Fault::Crowded(Some(Duration::from_secs(60)));
    *rig.memory.places.lock().unwrap() = Some((6, wait));
    let began = Instant::now();
    rig.until(|rig| rig.download.info.bytes_downloaded > 20 * MIB);
    assert!(began.elapsed() < Duration::from_secs(20));
    assert!(rig.memory.turned_away.load(Ordering::SeqCst) >= 1);
    // Nor does a pause in that minute.
    rig.stop(Stop::Paused);
    rig.wind_down();
    // As the engine does before each run.
    if let state::Transfer::Http(http) = &mut rig.download.transfer {
        http.streams.clear();
    }
    rig.downloader.use_file(rig.disk.clone());
    let began = Instant::now();
    rig.start(2);
    rig.until(|rig| rig.download.info.bytes_downloaded > 36 * MIB);
    assert!(began.elapsed() < Duration::from_secs(20));
    rig.stop(Stop::Paused);
    rig.wind_down();
}

#[test]
fn a_server_that_tells_everybody_to_wait_is_left_alone() {
    let refused = Arc::new(AtomicU64::new(0));
    let (mut asked, mut until, counted) = (0, None, refused.clone());
    let memory = Memory {
        rate: Some(MIB),
        ..Memory::new(16 * MIB)
    };
    // So many requests and no more for a while, whoever asks.
    let memory = memory.faulty(move |_| {
        asked += 1;
        if asked == 40 {
            until = Some(Instant::now() + Duration::from_secs(3));
        }
        let left = until?.checked_duration_since(Instant::now())?;
        counted.fetch_add(1, Ordering::SeqCst);
        Some(Fault::Crowded(Some(left)))
    });
    let setup = Setup {
        block: 128 * KIB,
        streams: Streams::fixed(8).unwrap(),
        ..Setup::default()
    };
    Rig::complete(memory, setup);
    // At most each stream once, and not each stream for each block.
    let refused = refused.load(Ordering::SeqCst);
    assert!((1..=8).contains(&refused), "{refused}");
}

#[test]
fn a_pick_is_kept_at_a_server_that_is_slow_to_answer() {
    let memory = Memory {
        rate: Some(256 * KIB),
        ..Memory::new(64 * MIB)
    };
    // The first ones at once, so that there is something to be slower than.
    let mut asked = 0;
    let memory = memory.faulty(move |_| {
        asked += 1;
        (asked > 4).then_some(Fault::Late(ms(900)))
    });
    let setup = Setup {
        block: 128 * KIB,
        streams: Streams::fixed(16).unwrap(),
        silent: ms(300),
        patient: ms(3_000),
        ..Setup::default()
    };
    let mut rig = Rig::new(memory, setup);
    rig.start(1);
    rig.until(|rig| rig.download.info.bytes_downloaded > 12 * MIB);
    assert_eq!(rig.state().streams.len(), 16);
    assert_eq!(rig.download.info.networks[0].retries, 0);
    rig.stop(Stop::Paused);
    rig.wind_down();
}

#[test]
fn a_pick_is_kept_at_a_server_that_refuses_a_request_now_and_then() {
    let memory = Memory {
        rate: Some(256 * KIB),
        ..Memory::new(64 * MIB)
    };
    // One in 50, whoever asks. It takes the same stream again a moment later.
    let mut asked = 0;
    let memory = memory.faulty(move |_| {
        asked += 1;
        (asked % 50 == 0).then_some(Fault::Crowded(None))
    });
    let setup = Setup {
        block: 128 * KIB,
        streams: Streams::fixed(32).unwrap(),
        ..Setup::default()
    };
    let mut rig = Rig::new(memory, setup);
    rig.start(1);
    let fewest = std::cell::Cell::new(usize::MAX);
    rig.until(|rig| {
        fewest.set(fewest.get().min(rig.state().streams.len()));
        rig.download.info.bytes_downloaded > 40 * MIB
    });
    assert!(rig.download.info.networks[0].retries >= 5);
    assert!(fewest.get() >= 30, "{}", fewest.get());
    rig.stop(Stop::Paused);
    rig.wind_down();
}

#[test]
fn a_pick_still_yields_to_a_server_that_takes_fewer() {
    let memory = Memory {
        rate: Some(256 * KIB),
        ..Memory::new(64 * MIB)
    };
    *memory.places.lock().unwrap() = Some((16, Fault::Crowded(None)));
    let setup = Setup {
        block: 128 * KIB,
        streams: Streams::fixed(32).unwrap(),
        ..Setup::default()
    };
    let mut rig = Rig::new(memory, setup);
    rig.start(1);
    rig.until(|rig| rig.download.info.bytes_downloaded > 4 * MIB);
    assert!(rig.state().streams.len() <= 18);
    let before = rig.memory.turned_away.load(Ordering::SeqCst);
    rig.until(|rig| rig.download.info.bytes_downloaded > 24 * MIB);
    // Of some 160 requests: a pardon for every 20 served, and a trial now and then.
    let turned_away = rig.memory.turned_away.load(Ordering::SeqCst) - before;
    assert!(turned_away <= 40, "{turned_away}, {before} before");
    rig.stop(Stop::Paused);
    rig.wind_down();
}

#[test]
fn streams_a_server_stops_answering_are_given_up() {
    let memory = Memory {
        rate: Some(256 * KIB),
        ..Memory::new(32 * MIB)
    };
    let setup = Setup {
        block: 128 * KIB,
        streams: Streams::fixed(8).unwrap(),
        silent: ms(300),
        patient: ms(600),
        ..Setup::default()
    };
    let mut rig = Rig::new(memory, setup);
    rig.start(1);
    rig.until(|rig| rig.download.info.bytes_downloaded > 2 * MIB);
    assert_eq!(rig.state().streams.len(), 8);
    *rig.memory.places.lock().unwrap() = Some((3, Fault::Silent));
    rig.until(|rig| rig.state().streams.len() <= 3);
    rig.stop(Stop::Paused);
    rig.wind_down();
}

#[test]
fn a_disk_that_cannot_keep_up_halves_auto() {
    let setup = Setup {
        block: 256 * KIB,
        streams: Streams::Auto,
        ..Setup::default()
    };
    let mut rig = Rig::new(Memory::new(24 * MIB), setup);
    *rig.disk.rate.lock().unwrap() = Some(6 * MIB);
    rig.start(1);
    rig.until(|rig| rig.state().streams.len() < 8);
    *rig.disk.rate.lock().unwrap() = None;
    rig.finish();
}

#[test]
fn a_part_the_disk_holds_up_is_fetched_once() {
    // The server has long sent it all: a race or a split could only write it twice.
    let mut memory = Memory::new(2 * 512 * KIB);
    memory.abilities.hedges = true;
    let setup = Setup {
        block: 512 * KIB,
        streams: Streams::fixed(4).unwrap(),
        hedge: ms(1),
        ..Setup::default()
    };
    let mut rig = Rig::new(memory, setup);
    *rig.disk.rate.lock().unwrap() = Some(MIB / 2);
    rig.start(1);
    rig.finish();
    assert_eq!(rig.memory.reads().len(), 2, "{:?}", rig.memory.reads());
}

#[test]
fn a_full_disk_ends_it_at_once_and_keeps_what_there_is() {
    let mut memory = Memory::new(8 * MIB);
    memory.rate = Some(2 * MIB);
    let mut rig = Rig::new(memory, Setup::default());
    rig.start(1);
    rig.until(|rig| rig.download.info.bytes_downloaded > MIB);
    let full = Error::new(ErrorKind::DiskFull, "No space");
    *rig.disk.failure.lock().unwrap() = Some(full.clone());
    let kept = rig.disk.written.load(Ordering::SeqCst);
    let before = rig.memory.reads().len();
    while rig.running {
        rig.step();
    }
    rig.wind_down();
    assert_eq!(rig.failure, Some((full, false)));
    assert!(rig.download.info.bytes_downloaded > MIB);
    assert!(rig.download.info.bytes_downloaded <= kept);
    assert!(rig.memory.reads().len() <= before + 2, "nobody tries again");
}

#[test]
fn a_file_that_is_held_for_a_moment_is_tried_again() {
    let mut memory = Memory::new(2 * MIB);
    memory.rate = Some(4 * MIB);
    let mut rig = Rig::new(memory, Setup::default());
    rig.start(1);
    rig.until(|rig| rig.download.info.bytes_downloaded > 200_000);
    let held = Error::new(ErrorKind::PermissionDenied, "In use");
    *rig.disk.failure.lock().unwrap() = Some(held);
    rig.until(|rig| rig.download.info.networks[0].retries > 1);
    *rig.disk.failure.lock().unwrap() = None;
    rig.finish();
}

#[test]
fn a_run_is_over_only_once_the_last_write_is() {
    let setup = Setup {
        streams: Streams::fixed(1).unwrap(),
        ..Setup::default()
    };
    let mut rig = Rig::new(Memory::new(MIB), setup);
    // Some 250 ms for each write.
    *rig.disk.rate.lock().unwrap() = Some(MIB / 2);
    rig.start(1);
    std::thread::sleep(ms(80));
    rig.stop(Stop::Paused);
    assert_eq!(rig.disk.written.load(Ordering::SeqCst), 0);
    assert_eq!(rig.downloader.workers(), 1);
    rig.wind_down();
    // What it had in hand is on the disk, and it counts.
    let written = rig.disk.written.load(Ordering::SeqCst);
    assert!(written > 0);
    assert_eq!(rig.download.info.bytes_downloaded, written);
    // Nothing is written any more.
    std::thread::sleep(ms(300));
    assert_eq!(rig.disk.written.load(Ordering::SeqCst), written);

    *rig.disk.rate.lock().unwrap() = None;
    rig.downloader.use_file(rig.disk.clone());
    rig.start(2);
    rig.finish();
    assert_eq!(rig.disk.written.load(Ordering::SeqCst), MIB);
}

#[test]
fn what_each_network_and_stream_got_adds_up() {
    let rig = Rig::complete(Memory::new(3 * MIB), Setup::default());
    let info = &rig.download.info;
    assert_eq!(info.networks[0].bytes_downloaded, 3 * MIB);
    let streams: u64 = (rig.state().streams.iter())
        .map(|stream| stream.bytes_downloaded)
        .sum();
    assert_eq!(streams, 3 * MIB);
    let mut arrived: BTreeMap<_, u64> = BTreeMap::new();
    for one in &rig.outbox.arrived {
        *arrived.entry(one.stream).or_default() += one.bytes;
    }
    // With what went past each part's end: it used the line all the same.
    let sent = rig.memory.sent.load(Ordering::SeqCst);
    assert_eq!(arrived.values().sum::<u64>(), sent);
}

#[test]
fn slow_streams_are_not_written_a_crumb_at_a_time() {
    let mut memory = Memory::new(2 * MIB);
    // A piece comes every 31 ms.
    memory.rate = Some(512 * KIB);
    let setup = Setup {
        block: MIB,
        ..Setup::default()
    };
    let rig = Rig::complete(memory, setup);
    let writes = rig.disk.writes.load(Ordering::SeqCst);
    let pieces = 2 * MIB / PIECE;
    assert!(writes <= pieces / 2, "{writes} writes for {pieces} pieces");
}
