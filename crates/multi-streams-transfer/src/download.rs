//! The download loop: one file, over many streams and networks, whatever protocol they speak.
//!
//! All of [`Downloader`] is for the engine's thread and returns at once. It gives each stream's
//! worker one order after the other and acts on what it answers. It alone knows blocks, credit,
//! races, splits, retries and holds. What only one protocol has is behind [`Sessions`] and
//! [`Links`].

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::time::{Duration, Instant};

use multi_streams_net::Limits;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::{NetworkId, StreamId};
use multi_streams_types::progress::{advance_block, retract_block};
use multi_streams_types::state::{
    self, AttemptKind, BlockStatus, Claim, Download, HttpTransfer, NetworkStatus, Stream,
    StreamStatus, Streams,
};
use multi_streams_types::transfer::{
    AttemptId, HostAction, NetworkFilter, Run, Stop, TransferCx, WorkerEvent, WorkerId,
    WorkerMessage, Workers,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::{Semaphore, watch};

use crate::concurrency::{
    Action, ConcurrencyController, DISK_PATIENCE_MS, DISK_RECOVER_MS, DiskReading, DiskWatch,
    Millis, NetworkSnapshot, Snapshot,
};
use crate::plan::{AutoStreams, interleave, starting_streams};
use crate::samples;
use crate::scheduler::{
    AttemptView, BlockAttempts, Requester, SchedulerPolicy, SchedulerState, Segment, Work,
    part_end, pick_work,
};
use crate::session::{Reads, SessionError, Sessions, Verdict};
use crate::storage::Storage;
use crate::timings::TransferTimings;
use crate::worker::{Counts, Kit, Order, Outcome, Said, Tools, WRITES_AT_ONCE, work};

/// Wrong answers in a row before a stream gives up.
const MAX_STRIKES: u32 = 5;
/// The longest retry wait, in first waits.
const LONGEST_RETRY: u32 = 15;
/// On a network that can't reach the server, one cheap connection asks, so often enough to find out
/// soon after it gets through.
const UNREACHABLE_RETRY: Duration = Duration::from_secs(5);
/// The longest a server can ask to be left alone.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);
/// A stream slower than this share of what its network's streams do is stuck.
const SLOW_RATIO: f64 = 0.1;
/// Past this, reconnecting doesn't help a block, and it is left to finish.
const MAX_REFRESHES_PER_BLOCK: u32 = 2;
/// So many requests served pay for one refusal that closes no stream of a picked count: a server
/// that turns away one now and then isn't limiting connections. One that is refuses far more often.
const SERVED_PER_PARDON: u32 = 20;
/// The most a network can have saved up, in refusals.
const MOST_PARDONS: u32 = 4;
/// Refusals that change nothing are still logged this often.
const NOTE_EVERY: Duration = Duration::from_secs(60);

/// Fresh links, for a protocol that has them. Called on the engine's thread.
pub trait Links {
    /// The server turned this link away, by the number its session gave. For
    /// [`LinkAnswer::Wait`], [`Downloader::link_answered`] has to follow.
    fn refused(&mut self, link: u64, cx: &mut TransferCx) -> LinkAnswer;

    /// A new run begins.
    fn reset(&mut self);
}

/// For a protocol whose links can't be renewed.
pub struct NoLinks;

impl Links for NoLinks {
    fn refused(&mut self, _link: u64, _cx: &mut TransferCx) -> LinkAnswer {
        LinkAnswer::GiveUp
    }

    fn reset(&mut self) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkAnswer {
    /// There is another one by now.
    GoAgain,
    Wait,
    /// There is none to be had: it counts as any other failure.
    GiveUp,
}

/// What a download runs with.
pub struct DownloaderParts<L> {
    pub sessions: Arc<dyn Sessions>,
    pub links: L,
    pub limits: Arc<dyn Limits>,
    pub handle: Handle,
    pub timings: TransferTimings,
    pub streams: Streams,
    pub auto: AutoStreams,
    pub file: Arc<dyn Storage>,
}

/// Moves one download's bytes. Its methods are those of
/// [`Transfer`](multi_streams_types::transfer::Transfer), for a protocol's own transfer to pass on.
pub struct Downloader<L> {
    pub links: L,
    tools: Arc<Tools>,
    handle: Handle,
    /// Let go of as a run ends.
    file: Option<Arc<dyn Storage>>,
    streams: Streams,
    auto: AutoStreams,
    /// Kept over a pause, so that what it found out isn't forgotten.
    controller: ConcurrencyController,
    disk: DiskWatch,
    workers: Workers,
    runners: BTreeMap<StreamId, Runner>,
    /// The attempts, as the scheduler sees them. Each belongs to the runner of its stream.
    attempts: Vec<BlockAttempts>,
    avoid: BTreeMap<usize, NetworkId>,
    hedges_used: BTreeMap<usize, u32>,
    refreshes: BTreeMap<usize, u32>,
    /// What splits that have ended got ahead of their block's frontier. Never saved.
    ahead: BTreeMap<usize, Vec<Ahead>>,
    /// The networks that were on when it was last reconciled.
    were_on: BTreeSet<NetworkId>,
    /// When a network last showed that it works, or came into use.
    alive_at: BTreeMap<NetworkId, Instant>,
    /// Until when the server wants no new request over a network.
    holds: BTreeMap<NetworkId, Hold>,
    /// Requests each network was served, as far as they still count toward a pardon.
    served_requests: BTreeMap<NetworkId, u32>,
    /// Why each network's requests were turned away, and how often, since the log last said so.
    turned_away: BTreeMap<NetworkId, BTreeMap<String, u32>>,
    noted_at: BTreeMap<NetworkId, Instant>,
    /// It asked the manager to fail the download, which will stop it.
    given_up: bool,
    next_stream: u32,
    next_attempt: u64,
    /// What the pure rules count milliseconds from.
    epoch: Instant,
    random: u64,
}

/// A part of a block that a split fetched.
#[derive(Debug, Clone)]
struct Ahead {
    segment: Segment,
    network: NetworkId,
    stream: StreamId,
}

/// A stream with a worker.
struct Runner {
    worker: WorkerId,
    network: NetworkId,
    /// Dropping it is what ends the worker. `None` once it was told to end.
    orders: Option<UnboundedSender<Order>>,
    doing: Doing,
    attempt: Option<Attempt>,
    /// From when on it can be judged slow.
    warm_since: Instant,
    slow_since: Option<Instant>,
    /// Bytes a second, from start to end of the last part it finished.
    last_speed: Option<f64>,
    /// It has ever received anything.
    answered: bool,
    /// In a row, for how long to wait. Connection errors count.
    failures: u32,
    /// Wrong answers in a row. Connection errors don't count.
    strikes: u32,
    busy_since: Option<Instant>,
    /// Since the last tick.
    refused: bool,
    served: bool,
    /// How often in a row it got no answer while others got data.
    silences: u32,
    /// How often in a row the server refused it.
    refusals: u32,
    /// Leaves the list once its worker has ended.
    retiring: bool,
}

#[derive(Clone, Copy)]
struct Hold {
    until: Instant,
    /// How many streams there were when it began.
    of: usize,
    /// How many it had been serving were told to wait too, with no new request served since.
    lost: usize,
}

impl Hold {
    /// One or a few that lost their place to others are a few too many. When it is half of them,
    /// the server wants no requests at all.
    fn is_for_all(self) -> bool {
        self.lost >= 2 && self.lost * 2 >= self.of
    }
}

enum Doing {
    /// It wants work.
    Nothing,
    Fetching,
    Resting(AttemptId),
    /// It finds out whether it is still the same file. The error is for if it can't.
    Comparing(Error),
    /// Its link was refused, and the answer to that isn't there yet.
    Asking(Refusal),
}

struct Attempt {
    id: AttemptId,
    block: usize,
    counts: Arc<Counts>,
    cancel: watch::Sender<bool>,
    called_off: Option<CallOff>,
    /// Its silence was counted.
    was_silent: bool,
    /// How much of the counts was dealt with.
    arrived: u64,
    written: u64,
}

/// The first reason stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallOff {
    /// For a new connection.
    Refresh,
    /// Another one has fetched its part.
    Lost,
}

/// A failure, sorted by what follows from it.
struct Refusal {
    error: Error,
    /// The network's doing, rather than a wrong answer.
    connection: bool,
    /// The server may have too many connections.
    crowded: bool,
    /// Worth waiting out, for as long as it says.
    busy: Option<Option<Duration>>,
}

/// The state it works on. Telegram's differs only in name, and torrents aren't fetched like this.
fn parts(download: &mut Download) -> &mut HttpTransfer {
    match &mut download.transfer {
        state::Transfer::Http(http) => http,
        _ => unreachable!("only a file in blocks is given to a downloader"),
    }
}

fn waiting_blocks(http: &HttpTransfer) -> usize {
    let waiting = |block: &&state::FileBlock| block.status == BlockStatus::Pending;
    http.blocks.iter().filter(waiting).count()
}

fn status_of(download: &Download, network: &NetworkId) -> NetworkStatus {
    let network = download.info.network(network);
    network.map_or(NetworkStatus::Off, |network| network.status.clone())
}

fn stream_mut(download: &mut Download, id: StreamId) -> Option<&mut Stream> {
    let mut streams = parts(download).streams.iter_mut();
    streams.find(|stream| stream.id == id)
}

/// Shows a stream without a block.
fn show(download: &mut Download, id: StreamId, status: StreamStatus) {
    if let Some(stream) = stream_mut(download, id) {
        stream.status = status;
        stream.speed = 0.0;
    }
}

/// Adds everything up again from the blocks.
fn recount(download: &mut Download) {
    let mut shares: BTreeMap<NetworkId, u64> = BTreeMap::new();
    let mut total = 0;
    for block in &parts(download).blocks {
        total += block.downloaded();
        for (network, bytes) in block.progress.shares() {
            *shares.entry(network.clone()).or_default() += bytes;
        }
    }
    download.info.bytes_downloaded = total;
    for network in &mut download.info.networks {
        network.bytes_downloaded = shares.get(&network.id).copied().unwrap_or(0);
    }
}

/// Moves a block's frontier to `position`, and counts what it gains wherever it is counted.
fn credit(
    download: &mut Download,
    block: usize,
    network: &NetworkId,
    stream: StreamId,
    position: u64,
) -> u64 {
    let gained = advance_block(&mut parts(download).blocks[block], network, position);
    if gained > 0 {
        if let Some(stream) = stream_mut(download, stream) {
            stream.bytes_downloaded += gained;
        }
        let mut networks = download.info.networks.iter_mut();
        if let Some(network) = networks.find(|other| other.id == *network) {
            network.bytes_downloaded += gained;
        }
        download.info.bytes_downloaded += gained;
    }
    gained
}

/// Brings what the scheduler sees of an attempt up to date.
fn see(view: &mut AttemptView, counts: &Counts, now: Instant) {
    let arrived = counts.arrived();
    if arrived > view.network_received || counts.limit_waiting() {
        view.quiet_since = now;
    }
    view.network_received = arrived;
    view.write_waiting = counts.write_waiting();
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    let upper = *values.get(middle)?;
    Some(if values.len() % 2 == 1 {
        upper
    } else {
        (values[middle - 1] + upper) / 2.0
    })
}

// --- what the manager calls ---------------------------------------------------------------------

impl<L: Links> Downloader<L> {
    pub fn new(parts: DownloaderParts<L>) -> Self {
        Self {
            links: parts.links,
            tools: Arc::new(Tools {
                sessions: parts.sessions,
                limits: parts.limits,
                timings: parts.timings,
                writes: Semaphore::new(WRITES_AT_ONCE),
            }),
            handle: parts.handle,
            file: Some(parts.file),
            streams: parts.streams,
            auto: parts.auto,
            controller: ConcurrencyController::new(parts.streams, parts.auto),
            disk: DiskWatch::new(),
            workers: Workers::default(),
            runners: BTreeMap::new(),
            attempts: Vec::new(),
            avoid: BTreeMap::new(),
            hedges_used: BTreeMap::new(),
            refreshes: BTreeMap::new(),
            ahead: BTreeMap::new(),
            were_on: BTreeSet::new(),
            alive_at: BTreeMap::new(),
            holds: BTreeMap::new(),
            served_requests: BTreeMap::new(),
            turned_away: BTreeMap::new(),
            noted_at: BTreeMap::new(),
            given_up: false,
            next_stream: 0,
            next_attempt: 0,
            epoch: Instant::now(),
            // Only to keep streams from all coming back at one moment.
            random: RandomState::new().hash_one(0) | 1,
        }
    }

    /// The file for the next run, once the last one was closed.
    pub fn use_file(&mut self, file: Arc<dyn Storage>) {
        self.file = Some(file);
    }

    pub fn reset(&mut self, run: Run) {
        self.workers.reset(run);
        self.runners.clear();
        self.attempts.clear();
        self.avoid.clear();
        self.ahead.clear();
        self.were_on.clear();
        // Which streams were welcome isn't known any more, but how many are is.
        self.holds.retain(|_, hold| hold.is_for_all());
        self.disk.reset();
        self.links.reset();
        self.given_up = false;
    }

    /// Each network's streams in line with what it can do now. One that has just come into use
    /// starts a set of them, which the controller sizes from there. One that can't reach the server
    /// keeps a single one trying. One that is off, gone or failed has none.
    pub fn reconcile(&mut self, cx: &mut TransferCx) {
        if !self.is_running() {
            return;
        }
        let can_split = self.can_split(cx.download);
        let networks: Vec<(NetworkId, bool, bool)> = cx
            .download
            .info
            .networks
            .iter()
            .map(|network| {
                let on = network.status == NetworkStatus::On;
                let usable = on || network.status == NetworkStatus::Unreachable;
                (network.id.clone(), on, usable)
            })
            .collect();
        let first_usable = networks.iter().position(|(_, _, usable)| *usable);
        let joins = |place: usize, id: &NetworkId, on: bool, live: usize| {
            on && (can_split || first_usable == Some(place))
                && (!self.were_on.contains(id) || live == 0)
        };
        let lives: Vec<usize> = networks
            .iter()
            .map(|(id, ..)| self.live(cx.download, id).len())
            .collect();
        let joining: Vec<bool> = (networks.iter().zip(&lives).enumerate())
            .map(|(place, ((id, on, _), live))| joins(place, id, *on, *live))
            .collect();
        let starting = if can_split {
            let joining = joining.iter().filter(|joins| **joins).count();
            let waiting = waiting_blocks(parts(cx.download));
            starting_streams(waiting, joining, self.streams, self.auto)
        } else {
            1
        };

        let mut to_start = Vec::new();
        for (place, (id, on, usable)) in networks.iter().enumerate() {
            let live = lives[place];
            let target = if !usable || (!can_split && first_usable != Some(place)) {
                0
            } else if !on {
                1
            } else if joining[place] {
                live.max(starting.min(self.controller.limit(id)) as usize)
            } else {
                live
            };
            if joining[place] {
                self.alive_at.insert(id.clone(), cx.now);
            }
            if live > target {
                self.retire(id, live - target, cx);
            }
            let kept = self.live(cx.download, id);
            // Those kept over a pause start again.
            let without = kept.into_iter().take(target);
            to_start.extend(without.filter(|stream| !self.runners.contains_key(stream)));
            if target > live {
                to_start.extend(self.add_streams(id, target - live, cx));
            }
        }
        self.were_on = networks
            .into_iter()
            .filter_map(|(id, on, _)| on.then_some(id))
            .collect();
        self.start(&to_start, cx);
        self.dispatch(None, cx);
    }

    /// Every 500 ms. The manager has just brought the speeds up to date.
    pub fn tick(&mut self, cx: &mut TransferCx) {
        if !self.is_running() {
            return;
        }
        for id in self.busy() {
            self.look(id, cx);
        }
        self.refresh_stuck(cx);
        self.reconcile(cx);
        let actions = self.judge(cx);
        for action in actions {
            match action {
                Action::Add { network, count } => {
                    let added = self.add_streams(&network, count as usize, cx);
                    self.start(&added, cx);
                }
                Action::Retire { network, count } => self.retire(&network, count as usize, cx),
            }
        }
        // Each refusal counts once.
        for runner in self.runners.values_mut() {
            runner.refused = false;
            runner.served = false;
        }
        self.dispatch(None, cx);
    }

    pub fn on_event(&mut self, event: WorkerEvent, cx: &mut TransferCx) {
        let id = self
            .runners
            .iter()
            .find(|(_, runner)| runner.worker == event.worker)
            .map(|(id, _)| *id);
        match event.message {
            WorkerMessage::Own { attempt, body } => {
                let Some(id) = id else { return };
                match body.downcast::<Said>() {
                    Ok(said) => self.on_said(id, attempt, *said, cx),
                    Err(_) => unreachable!("only this crate's own messages come here"),
                }
            }
            WorkerMessage::Ended { panicked } => {
                self.workers.ended(event.worker);
                if let Some(id) = id {
                    self.on_ended(id, panicked, cx);
                }
            }
        }
    }

    pub fn wake(&mut self, which: &NetworkFilter, reconnect: bool, cx: &mut TransferCx) {
        if !self.is_running() {
            return;
        }
        for runner in self.runners.values_mut() {
            if runner.retiring || !which.includes(&runner.network) {
                continue;
            }
            runner.failures = 0;
            let busy = runner.attempt.is_some();
            if let (Doing::Resting(_), false) = (&runner.doing, busy) {
                runner.doing = Doing::Nothing;
                runner.warm_since = cx.now;
                runner.slow_since = None;
            }
            if reconnect {
                // Whatever it does. One that is busy gets to it as soon as that is over, and may
                // be about to keep its connection.
                runner.order(Order::Reconnect);
            }
        }
        if reconnect {
            for id in self.busy() {
                let runner = &self.runners[&id];
                let is_connected = matches!(runner.doing, Doing::Fetching | Doing::Comparing(_));
                if is_connected && which.includes(&runner.network) {
                    self.call_off(id, CallOff::Refresh);
                }
            }
        }
        let rests = |s: &Stream| {
            let runner = self.runners.get(&s.id);
            s.status == StreamStatus::Retrying
                && runner.is_some_and(|runner| matches!(runner.doing, Doing::Nothing))
        };
        for stream in &mut parts(cx.download).streams {
            if rests(stream) {
                stream.status = StreamStatus::Pending;
            }
        }
        cx.changed();
        self.dispatch(None, cx);
    }

    /// The time asleep says nothing about a server.
    pub fn system_resumed(&mut self, cx: &mut TransferCx) {
        for at in self.alive_at.values_mut() {
            *at = cx.now;
        }
        for runner in self.runners.values_mut() {
            runner.warm_since = cx.now;
            runner.slow_since = None;
            if runner.busy_since.is_some() {
                runner.busy_since = Some(cx.now);
            }
        }
        for attempt in self.attempts.iter_mut().flat_map(|e| &mut e.attempts) {
            (attempt.started_at, attempt.quiet_since) = (cx.now, cx.now);
        }
    }

    /// What refusals or the disk had lowered the count to is forgotten, and found out again if it
    /// still holds. A pick takes effect at once; Auto goes on from the streams there are.
    pub fn set_streams(&mut self, choice: Streams, cx: &mut TransferCx) -> Result<(), Error> {
        if !self.can_split(cx.download) {
            return Err(Error::new(
                ErrorKind::InvalidRequest,
                "This download can’t be split.",
            ));
        }
        self.streams = choice;
        self.controller = ConcurrencyController::new(choice, self.auto);
        let picked = choice.picked();
        let most = picked.unwrap_or(self.auto.most) as usize;
        let mut waiting = waiting_blocks(parts(cx.download));
        let mut added = Vec::new();
        let networks: Vec<_> = (cx.download.info.networks.iter())
            .map(|network| (network.id.clone(), network.status == NetworkStatus::On))
            .collect();
        for (network, on) in networks {
            let live = self.live(cx.download, &network).len();
            if live > most {
                self.retire(&network, live - most, cx);
            }
            // Not running or not in use: it starts with the new count when it comes back.
            if !self.is_running() || !on || live == 0 || picked.is_none() {
                continue;
            }
            let count = most.saturating_sub(live).min(waiting);
            waiting -= count;
            added.extend(self.add_streams(&network, count, cx));
        }
        self.start(&added, cx);
        cx.changed();
        self.dispatch(None, cx);
        Ok(())
    }

    pub fn stop(&mut self, why: Stop, cx: &mut TransferCx) {
        if !self.workers.is_open() {
            return;
        }
        self.workers.close();
        self.file = None;
        for runner in self.runners.values_mut() {
            runner.dismiss();
        }
        let ids: Vec<_> = self.runners.keys().copied().collect();
        for id in ids {
            // No word will come of these.
            if matches!(self.runners[&id].doing, Doing::Asking(_)) {
                self.let_go(id, false, cx);
            }
        }
        let http = parts(cx.download);
        for block in &mut http.blocks {
            if block.status == BlockStatus::Downloading {
                block.status = BlockStatus::Pending;
            }
        }
        for stream in &mut http.streams {
            stream.speed = 0.0;
            stream.status = match why {
                Stop::Finished => StreamStatus::Completed,
                Stop::Paused | Stop::Failed => StreamStatus::Paused,
                Stop::Cancelled => StreamStatus::Cancelled,
            };
        }
        http.details.disk_limited = false;
        cx.changed();
    }

    pub fn workers(&self) -> usize {
        self.workers.count()
    }

    /// What came of the question that [`LinkAnswer::Wait`] left open: whether the streams that wait
    /// for it can go again.
    pub fn link_answered(&mut self, go_again: bool, cx: &mut TransferCx) {
        if !self.is_running() {
            return;
        }
        for id in self.busy() {
            let Some(runner) = self.runners.get_mut(&id) else {
                continue;
            };
            if !matches!(runner.doing, Doing::Asking(_)) {
                continue;
            }
            let Doing::Asking(refusal) = std::mem::replace(&mut runner.doing, Doing::Nothing)
            else {
                continue;
            };
            if go_again {
                self.let_go(id, false, cx);
            } else {
                self.fail(id, refusal, cx);
            }
        }
        cx.changed();
        self.dispatch(None, cx);
    }

    fn is_running(&self) -> bool {
        self.workers.is_open() && !self.given_up
    }

    fn can_split(&self, download: &mut Download) -> bool {
        parts(download).details.streams_per_network.is_some()
    }
}

impl Runner {
    fn order(&self, order: Order) {
        if let Some(orders) = &self.orders {
            // It can only be gone if it panicked, which its last message says.
            let _ = orders.send(order);
        }
    }

    fn is_fetching(&self) -> bool {
        matches!(self.doing, Doing::Fetching)
    }

    /// Has the worker let go of what it does and end.
    fn dismiss(&mut self) {
        if let Some(attempt) = &self.attempt {
            attempt.cancel.send_replace(true);
        }
        self.orders = None;
    }
}

// --- streams ------------------------------------------------------------------------------------

impl<L: Links> Downloader<L> {
    /// A network's streams that aren't on their way out.
    fn live(&self, download: &mut Download, network: &NetworkId) -> Vec<StreamId> {
        let retiring = |id| self.runners.get(id).is_some_and(|runner| runner.retiring);
        let streams = parts(download).streams.iter();
        streams
            .filter(|stream| stream.network == *network && !retiring(&stream.id))
            .map(|stream| stream.id)
            .collect()
    }

    /// Those with an attempt.
    fn busy(&self) -> Vec<StreamId> {
        let busy = |(id, runner): (&StreamId, &Runner)| runner.attempt.is_some().then_some(*id);
        self.runners.iter().filter_map(busy).collect()
    }

    /// New streams on the list, for the caller to start.
    fn add_streams(
        &mut self,
        network: &NetworkId,
        count: usize,
        cx: &mut TransferCx,
    ) -> Vec<StreamId> {
        let http = parts(cx.download);
        let highest = http.streams.iter().map(|stream| stream.id.0 + 1).max();
        self.next_stream = self.next_stream.max(highest.unwrap_or(0));
        let added: Vec<_> = (0..count)
            .map(|_| {
                let id = StreamId(self.next_stream);
                self.next_stream += 1;
                http.streams.push(Stream::new(id, network.clone()));
                id
            })
            .collect();
        let count = u32::try_from(http.streams.len()).unwrap_or(u32::MAX);
        http.details.peak_streams = http.details.peak_streams.max(count);
        added
    }

    /// Gives each a worker. They take their work in turns, one of each network after the other, so
    /// that a small file doesn't all go to whichever came first.
    fn start(&mut self, streams: &[StreamId], cx: &mut TransferCx) {
        let reads = if self.can_split(cx.download) {
            Reads::Parts
        } else {
            Reads::Whole
        };
        for &id in streams {
            let Some(stream) = stream_mut(cx.download, id) else {
                continue;
            };
            let (Some(worker), Some(file)) = (self.workers.start(), self.file.clone()) else {
                continue;
            };
            stream.status = StreamStatus::Pending;
            let network = stream.network.clone();
            let (orders, line) = unbounded_channel();
            let runner = Runner {
                worker: worker.id(),
                network: network.clone(),
                orders: Some(orders),
                doing: Doing::Nothing,
                attempt: None,
                warm_since: cx.now,
                slow_since: None,
                last_speed: None,
                answered: false,
                failures: 0,
                strikes: 0,
                busy_since: None,
                refused: false,
                served: false,
                silences: 0,
                refusals: 0,
                retiring: false,
            };
            self.runners.insert(id, runner);
            self.handle.spawn(work(Kit {
                session: None,
                orders: line,
                tools: self.tools.clone(),
                network,
                reads,
                file,
                worker: Arc::new(worker),
            }));
            cx.changed();
        }
    }

    /// Stops some of a network's streams for good. Partway through a block that costs nothing: what
    /// was written stays, and whoever takes the block next goes on from there.
    fn retire(&mut self, network: &NetworkId, count: usize, cx: &mut TransferCx) {
        let mut order = self.live(cx.download, network);
        // First those the server just refused, then those that failed last, then the newest.
        order.sort_by_key(|id| {
            let rank = self.runners.get(id).map_or(0, |runner| {
                if runner.refused {
                    2
                } else {
                    u32::from(runner.failures > 0)
                }
            });
            std::cmp::Reverse((rank, *id))
        });
        for id in order.into_iter().take(count) {
            self.retire_one(id, cx);
        }
    }

    fn retire_one(&mut self, id: StreamId, cx: &mut TransferCx) {
        let Some(runner) = self.runners.get_mut(&id) else {
            self.remove(id, cx);
            return;
        };
        runner.retiring = true;
        runner.dismiss();
        if matches!(runner.doing, Doing::Asking(_)) {
            self.let_go(id, false, cx);
        }
        // One that is fetching holds its block until its worker has let go.
        if self.runners[&id].attempt.is_none() {
            show(cx.download, id, StreamStatus::Cancelled);
        }
        cx.changed();
    }

    fn remove(&mut self, id: StreamId, cx: &mut TransferCx) {
        parts(cx.download).streams.retain(|stream| stream.id != id);
        cx.changed();
    }

    fn on_ended(&mut self, id: StreamId, panicked: bool, cx: &mut TransferCx) {
        let expected = self.runners[&id].orders.is_none();
        if self.runners[&id].attempt.is_some() {
            self.let_go(id, false, cx);
        }
        let Some(runner) = self.runners.remove(&id) else {
            return;
        };
        if runner.retiring {
            self.remove(id, cx);
        }
        if panicked || !expected {
            // A bug. It must not end in a wrong file, or in a download that hangs.
            self.give_up(
                Error::other("A part of this download stopped working"),
                false,
                cx,
            );
        }
    }

    /// The download can't go on. The manager will stop it; until then nothing new begins.
    fn give_up(&mut self, error: Error, discard: bool, cx: &mut TransferCx) {
        if self.is_running() {
            self.given_up = true;
            cx.ask(HostAction::FailDownload { error, discard });
        }
    }

    /// What a server's refusals and the disk say about how many streams there should be.
    fn judge(&mut self, cx: &mut TransferCx) -> Vec<Action> {
        let now = self.millis(cx.now);
        let on: Vec<NetworkId> = (cx.download.info.networks.iter())
            .filter(|network| network.status == NetworkStatus::On)
            .map(|network| network.id.clone())
            .collect();
        let (mut writing, mut held) = (0, 0);
        let mut networks = Vec::new();
        for id in on {
            let live = self.live(cx.download, &id);
            let runners = || live.iter().filter_map(|id| self.runners.get(id));
            let count = |fits: fn(&Runner) -> bool| {
                u32::try_from(runners().filter(|runner| fits(runner)).count()).unwrap_or(u32::MAX)
            };
            writing += count(|runner| runner.attempt.is_some());
            held += count(|runner| {
                let attempt = runner.attempt.as_ref();
                attempt.is_some_and(|attempt| attempt.counts.write_waiting())
            });
            let is_held = self.holds.get(&id).is_some_and(|hold| hold.until > cx.now);
            networks.push(NetworkSnapshot {
                id,
                streams: u32::try_from(live.len()).unwrap_or(u32::MAX),
                answered: count(|runner| runner.answered),
                refused: count(|runner| runner.refused),
                served: count(|runner| runner.served),
                held: is_held,
            });
        }
        self.disk.sample(now, writing, held);
        let http = parts(cx.download);
        // Shown as soon as Auto would act on it, and until it would take it back. Nothing writing is
        // nothing for the disk to hold up.
        let limited = writing > 0
            && (self.disk.lasted(DiskReading::Behind, now) >= DISK_PATIENCE_MS
                || (http.details.disk_limited
                    && self.disk.lasted(DiskReading::KeepingUp, now) < DISK_RECOVER_MS));
        let changed = limited != http.details.disk_limited;
        http.details.disk_limited = limited;
        let spare_work = waiting_blocks(http);
        if changed {
            cx.changed();
        }
        if !self.can_split(cx.download) {
            return Vec::new();
        }
        let before: Vec<u32> = (networks.iter())
            .map(|network| self.controller.limit(&network.id))
            .collect();
        let actions = self.controller.tick(&Snapshot {
            now,
            networks: &networks,
            spare_work,
            disk: Some(self.disk.snapshot()),
        });
        for (network, before) in networks.iter().zip(before) {
            self.note(network, before, cx);
        }
        actions
    }

    /// Has the log say when a network's limit moved and why, and now and then what was refused.
    fn note(&mut self, network: &NetworkSnapshot, before: u32, cx: &mut TransferCx) {
        let id = &network.id;
        let limit = self.controller.limit(id);
        let noted_at = *self.noted_at.entry(id.clone()).or_insert(cx.now);
        let is_due = cx.now.saturating_duration_since(noted_at) >= NOTE_EVERY;
        if limit == before && !(is_due && self.turned_away.contains_key(id)) {
            return;
        }
        let reasons = self.turned_away.remove(id).unwrap_or_default();
        let reasons: Vec<_> = (reasons.iter())
            .map(|(reason, count)| format!("{count} x {reason}"))
            .collect();
        let reasons = match reasons.is_empty() {
            true => "nothing refused".to_owned(),
            false => reasons.join(", "),
        };
        let streams = network.streams;
        cx.ask(HostAction::Note {
            text: format!("{id}: at most {limit} streams, was {before}, ran {streams}; {reasons}"),
        });
        self.noted_at.insert(id.clone(), cx.now);
    }

    fn millis(&self, at: Instant) -> Millis {
        let since = at.saturating_duration_since(self.epoch).as_millis();
        Millis::try_from(since).unwrap_or(Millis::MAX)
    }

    /// From 0 up to 1.
    fn chance(&mut self) -> f64 {
        // xorshift64
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        (self.random >> 11) as f64 / (1_u64 << 53) as f64
    }
}

// --- stuck connections --------------------------------------------------------------------------

impl<L: Links> Downloader<L> {
    /// Replaces connections that don't carry their weight: silent while others get data, or at a
    /// crawl beside the others of the same network. It is cheap, as the block goes on from the
    /// disk, and a new connection most often lands somewhere healthy.
    fn refresh_stuck(&mut self, cx: &mut TransferCx) {
        // Otherwise a new connection starts the whole file over.
        if !self.can_split(cx.download) {
            return;
        }
        let patience = self.patience();
        let mut unreachable = false;
        for id in self.busy() {
            let runner = &self.runners[&id];
            let Some(attempt) = &runner.attempt else {
                continue;
            };
            if !runner.is_fetching() || attempt.called_off.is_some() {
                continue;
            }
            let block = attempt.block;
            let network = runner.network.clone();
            let Some(view) = self.view(block, id) else {
                continue;
            };
            if view.write_waiting {
                // The disk sets its pace.
                if let Some(runner) = self.runners.get_mut(&id) {
                    runner.slow_since = None;
                }
                continue;
            }
            if attempt.counts.limit_waiting() {
                // It is told to wait. Its answer has begun, so the network works, and if nothing of
                // it was read yet, its silence only counts from here.
                self.alive_at.insert(network, cx.now);
                if let Some(runner) = self.runners.get_mut(&id) {
                    runner.slow_since = None;
                }
                if let Some(view) = self.view_mut(block, id)
                    && view.network_received == 0
                {
                    view.started_at = cx.now;
                }
                continue;
            }
            let primary = view.kind == AttemptKind::Primary;
            let silent = view.network_received == 0
                && cx.now.saturating_duration_since(view.started_at) >= patience
                // Until something has come in, a quiet server is only a slow one.
                && (parts(cx.download).blocks.iter())
                    .any(|other| other.index != block && other.downloaded() > 0);
            if silent {
                unreachable |= self.mark_unreachable(&network, cx);
                // The server took the connection and left it waiting, as some do with one too many.
                // For one it has served before, a single answer may just be slow in coming.
                if let Some(runner) = self.runners.get_mut(&id) {
                    if let Some(attempt) = &mut runner.attempt
                        && !attempt.was_silent
                    {
                        attempt.was_silent = true;
                        runner.silences += 1;
                        let reasons = self.turned_away.entry(network.clone()).or_default();
                        *reasons.entry("no answer".to_owned()).or_default() += 1;
                    }
                    if !runner.answered || runner.silences > 1 {
                        runner.refused = true;
                    }
                }
            }
            let refreshes = self.refreshes.get(&block).copied().unwrap_or(0);
            if primary && refreshes >= MAX_REFRESHES_PER_BLOCK {
                continue;
            }
            if silent || (primary && self.is_crawling(id, cx)) {
                if primary {
                    self.refreshes.insert(block, refreshes + 1);
                }
                self.call_off(id, CallOff::Refresh);
            }
        }
        if unreachable {
            self.reconcile(cx);
        }
    }

    /// Measured against the middle of what its network's streams do now and did last, its own last
    /// part too. Networks aren't compared: one is expected to be slower than another.
    fn is_crawling(&mut self, id: StreamId, cx: &mut TransferCx) -> bool {
        let timings = self.tools.timings;
        let warm = |runner: &Runner| {
            cx.now.saturating_duration_since(runner.warm_since) >= timings.warm_up
        };
        if !warm(&self.runners[&id]) {
            return false;
        }
        let network = self.runners[&id].network.clone();
        let mut reference = Vec::new();
        let mut speed = 0.0;
        for stream in &parts(cx.download).streams {
            let Some(peer) = self.runners.get(&stream.id) else {
                continue;
            };
            if stream.network != network {
                continue;
            }
            reference.extend(peer.last_speed);
            if stream.id == id {
                speed = stream.speed;
            } else if peer.attempt.is_some() && warm(peer) {
                reference.push(stream.speed);
            }
        }
        let slow = median(reference).is_some_and(|middle| speed < middle * SLOW_RATIO);
        let Some(runner) = self.runners.get_mut(&id) else {
            return false;
        };
        if !slow {
            runner.slow_since = None;
            return false;
        }
        let since = *runner.slow_since.get_or_insert(cx.now);
        cx.now.saturating_duration_since(since) >= timings.slow
    }

    /// How long a server may take to answer while others get data.
    fn patience(&self) -> Duration {
        match self.streams {
            Streams::Auto => self.tools.timings.silent,
            Streams::Fixed(_) => self.tools.timings.patient,
        }
    }

    /// If a network in use has received nothing for a while, it can't reach the server.
    fn mark_unreachable(&mut self, id: &NetworkId, cx: &mut TransferCx) -> bool {
        let alive_at = self.alive_at.get(id).copied().unwrap_or(self.epoch);
        if cx.now.saturating_duration_since(alive_at) < self.patience() {
            return false;
        }
        let mut networks = cx.download.info.networks.iter_mut();
        let Some(network) = networks.find(|network| network.id == *id) else {
            return false;
        };
        if network.status != NetworkStatus::On {
            return false;
        }
        network.status = NetworkStatus::Unreachable;
        cx.changed();
        cx.ask(HostAction::Reconcile);
        true
    }

    fn call_off(&mut self, id: StreamId, why: CallOff) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        let Some(attempt) = &mut runner.attempt else {
            return;
        };
        if attempt.called_off.is_some() {
            return;
        }
        attempt.called_off = Some(why);
        attempt.cancel.send_replace(true);
        let block = attempt.block;
        if let Some(view) = self.view_mut(block, id) {
            view.aborted = true;
        }
    }
}

// --- attempts -----------------------------------------------------------------------------------

impl<L: Links> Downloader<L> {
    fn attempts_at(&self, block: usize) -> &[AttemptView] {
        let entry = self.attempts.iter().find(|entry| entry.block == block);
        entry.map_or(&[], |entry| &entry.attempts)
    }

    fn view(&self, block: usize, stream: StreamId) -> Option<&AttemptView> {
        let mut views = self.attempts_at(block).iter();
        views.find(|view| view.stream == stream)
    }

    fn view_mut(&mut self, block: usize, stream: StreamId) -> Option<&mut AttemptView> {
        let entry = self
            .attempts
            .iter_mut()
            .find(|entry| entry.block == block)?;
        (entry.attempts.iter_mut()).find(|view| view.stream == stream)
    }

    /// How far the attempt a view belongs to has written, as an offset into its block.
    fn position(&self, view: &AttemptView) -> u64 {
        let runner = self.runners.get(&view.stream);
        let attempt = runner.and_then(|runner| runner.attempt.as_ref());
        view.start + attempt.map_or(0, |attempt| attempt.written)
    }

    /// Hands out work to every stream that wants some; `last` comes after all others.
    fn dispatch(&mut self, last: Option<StreamId>, cx: &mut TransferCx) {
        if !self.is_running() {
            return;
        }
        let http = parts(cx.download);
        let wants = |stream: &&Stream| {
            let runner = self.runners.get(&stream.id);
            runner.is_some_and(|r| matches!(r.doing, Doing::Nothing) && !r.retiring)
        };
        let mut wanting = interleave(http.streams.iter().filter(wants), |s| s.network.clone())
            .into_iter()
            .map(|stream| (stream.id, stream.network.clone()))
            .collect::<Vec<_>>();
        if wanting.is_empty() {
            return;
        }
        wanting.sort_by_key(|(id, _)| Some(*id) == last);

        let left = http.blocks.iter().any(|block| !block.is_done());
        if !left {
            for (id, _) in wanting {
                show(cx.download, id, StreamStatus::Completed);
            }
            cx.changed();
            return;
        }
        // Where a part is cut goes by how far its reader is at this very moment.
        for entry in &mut self.attempts {
            for view in &mut entry.attempts {
                let runner = self.runners.get(&view.stream);
                if let Some(attempt) = runner.and_then(|runner| runner.attempt.as_ref()) {
                    see(view, &attempt.counts, cx.now);
                }
            }
        }
        let policy = SchedulerPolicy {
            hedge_after: self.tools.timings.hedge,
            max_hedges_per_block: if self.tools.sessions.abilities().hedges {
                SchedulerPolicy::default().max_hedges_per_block
            } else {
                0
            },
            ..SchedulerPolicy::default()
        };
        let segments: BTreeMap<usize, Vec<Segment>> = self
            .ahead
            .iter()
            .map(|(block, parts)| (*block, parts.iter().map(|part| part.segment).collect()))
            .collect();
        for (id, network) in wanting {
            // If one stream too many was told to wait, those the server goes on serving were not.
            let is_welcome = self.runners[&id].answered
                && self.alive_at.get(&network).is_some_and(|at| {
                    cx.now.saturating_duration_since(*at) < self.tools.timings.silent
                });
            let hold = self.holds.get(&network);
            let hold = hold.filter(|hold| hold.is_for_all() || !is_welcome);
            let hold = hold.map_or(Duration::ZERO, |hold| {
                hold.until.saturating_duration_since(cx.now)
            });
            if hold > Duration::ZERO {
                // A little apart from the others.
                let apart = (hold / 10).min(Duration::from_secs(1));
                let apart = apart.mul_f64(self.chance());
                self.rest(id, hold + apart, cx);
                continue;
            }
            let http = parts(cx.download);
            let state = SchedulerState {
                blocks: &http.blocks,
                streams: &http.streams,
                attempts: &self.attempts,
                avoid: &self.avoid,
                hedges_used: &self.hedges_used,
                segments: &segments,
                disk_behind: self.disk.snapshot().reading == DiskReading::Behind,
            };
            let who = Requester {
                stream: id,
                network: &network,
                speed: self.runners[&id].last_speed,
                is_held_up: self.tools.limits.is_pacing(&network),
            };
            match pick_work(&state, who, cx.now, &policy) {
                Some(work) => self.begin(id, &network, work, cx),
                None => show(cx.download, id, StreamStatus::Pending),
            }
        }
        cx.changed();
    }

    /// Takes the work on. In one step with choosing it, so nobody else can have it.
    fn begin(&mut self, id: StreamId, network: &NetworkId, work: Work, cx: &mut TransferCx) {
        let index = work.block();
        let kind = work.kind();
        let can_split = self.can_split(cx.download);
        let http = parts(cx.download);
        let block = &mut http.blocks[index];
        let previous = block.network.clone();
        let (start, end) = match work {
            Work::Split { part, .. } => (part.start, Some(part.end)),
            // Without parts, the server can only start from the first byte again.
            Work::Primary { .. } if !can_split => (0, block.size()),
            _ => {
                let start = block.downloaded();
                let segments: Vec<_> = (self.ahead.get(&index).into_iter().flatten())
                    .map(|part| part.segment)
                    .collect();
                let end = part_end(block, self.attempts_at(index), &segments, start);
                (start, end)
            }
        };
        match kind {
            AttemptKind::Primary => {
                block.status = BlockStatus::Downloading;
                block.network = Some(network.clone());
                self.avoid.remove(&index);
            }
            AttemptKind::Hedge => *self.hedges_used.entry(index).or_default() += 1,
            AttemptKind::Split => {
                // Whoever is fetching across its start stops there.
                let first = block.range.first();
                let entry = self.attempts.iter_mut().find(|entry| entry.block == index);
                for other in entry.into_iter().flat_map(|entry| &mut entry.attempts) {
                    if other.start < start && other.end.is_some_and(|end| end > start) {
                        other.end = Some(start);
                        let runner = self.runners.get(&other.stream);
                        if let Some(attempt) = runner.and_then(|runner| runner.attempt.as_ref()) {
                            attempt.counts.end.move_closer(first + start);
                        }
                    }
                }
            }
        }
        if kind == AttemptKind::Primary && block.downloaded() > start {
            retract_block(block, start, previous.as_ref());
            recount(cx.download);
        }

        let first = parts(cx.download).blocks[index].range.first();
        let counts = Arc::new(Counts::new(end.map_or(u64::MAX, |end| first + end)));
        let (cancel, off) = watch::channel(false);
        let attempt = AttemptId(self.next_attempt);
        self.next_attempt += 1;
        let view = AttemptView {
            kind,
            stream: id,
            network: network.clone(),
            started_at: cx.now,
            quiet_since: cx.now,
            start,
            end,
            network_received: 0,
            write_waiting: false,
            aborted: false,
        };
        match self.attempts.iter_mut().find(|entry| entry.block == index) {
            Some(entry) => entry.attempts.push(view),
            None => self.attempts.push(BlockAttempts {
                block: index,
                attempts: vec![view],
            }),
        }
        if let Some(stream) = stream_mut(cx.download, id) {
            stream.status = StreamStatus::Downloading(Claim { block: index, kind });
        }
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        runner.doing = Doing::Fetching;
        runner.order(Order::Fetch {
            attempt,
            from: first + start,
            counts: counts.clone(),
            cancel: off,
        });
        runner.attempt = Some(Attempt {
            id: attempt,
            block: index,
            counts,
            cancel,
            called_off: None,
            was_silent: false,
            arrived: 0,
            written: 0,
        });
    }

    fn on_said(&mut self, id: StreamId, attempt: AttemptId, said: Said, cx: &mut TransferCx) {
        let runner = &self.runners[&id];
        let is_its = runner.attempt.as_ref().is_some_and(|own| own.id == attempt);
        match said {
            Said::Progress if is_its => self.look(id, cx),
            Said::Over { outcome, took } if is_its => {
                self.look(id, cx);
                self.finish(id, outcome, took, cx);
            }
            Said::Compared(verdict) if is_its => self.on_compared(id, verdict, cx),
            Said::Rested => {
                if !matches!(&runner.doing, Doing::Resting(rest) if *rest == attempt) {
                    return;
                }
                if let Some(runner) = self.runners.get_mut(&id) {
                    runner.doing = Doing::Nothing;
                    runner.warm_since = cx.now;
                    runner.slow_since = None;
                }
                if self.is_running() && !self.runners[&id].retiring {
                    show(cx.download, id, StreamStatus::Pending);
                    self.dispatch(None, cx);
                }
            }
            // Of an attempt that is over.
            _ => {}
        }
    }

    /// Deals with what an attempt got since the last time.
    fn look(&mut self, id: StreamId, cx: &mut TransferCx) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        let Some(attempt) = &mut runner.attempt else {
            return;
        };
        // In this order: what is written has arrived.
        let written = attempt.counts.written();
        let arrived = attempt.counts.arrived();
        let counts = attempt.counts.clone();
        let new = arrived - attempt.arrived;
        let landed = written > attempt.written;
        let is_first = attempt.arrived == 0 && new > 0;
        attempt.arrived = arrived;
        attempt.written = written;
        let block = attempt.block;
        let network = runner.network.clone();
        if new > 0 {
            runner.answered = true;
            runner.served = true;
            runner.silences = 0;
            runner.refusals = 0;
            if is_first
                && let Some(hold) = self.holds.get_mut(&network)
                && !hold.is_for_all()
            {
                hold.lost = 0;
            }
            self.alive_at.insert(network.clone(), cx.now);
            cx.arrived(id, &network, new);
            let mut networks = cx.download.info.networks.iter_mut();
            let through = networks
                .find(|other| other.id == network && other.status == NetworkStatus::Unreachable);
            if let Some(through) = through {
                // The next reconcile gives it its streams back.
                through.status = NetworkStatus::On;
                runner.failures = 0;
                cx.ask(HostAction::Reconcile);
            }
            cx.changed();
        }
        let Some(view) = self.view_mut(block, id) else {
            return;
        };
        see(view, &counts, cx.now);
        if !landed {
            return;
        }
        let start = view.start;
        self.disk.landed(self.millis(cx.now));
        // A split's bytes count once the frontier reaches where it began.
        if start <= parts(cx.download).blocks[block].downloaded() {
            self.advance(block, &network, id, start + written, cx.download);
            self.close_if_stopped(block, cx.download);
        }
        cx.changed();
    }

    /// After a stop nobody settles a block any more, but what lands still counts.
    fn close_if_stopped(&self, block: usize, download: &mut Download) {
        let block = &mut parts(download).blocks[block];
        if !self.workers.is_open() && block.size() == Some(block.downloaded()) {
            block.status = BlockStatus::Completed;
        }
    }

    /// Moves a block's frontier, and on over whatever splits have fetched from there.
    fn advance(
        &mut self,
        block: usize,
        network: &NetworkId,
        stream: StreamId,
        position: u64,
        download: &mut Download,
    ) {
        if credit(download, block, network, stream, position) == 0 {
            return;
        }
        loop {
            let frontier = parts(download).blocks[block].downloaded();
            let reaches = |start: u64, end: u64| start <= frontier && end > frontier;
            let attempt = self.attempts_at(block).iter().find_map(|view| {
                let position = self.position(view);
                reaches(view.start, position).then(|| (view.network.clone(), view.stream, position))
            });
            let ahead = self
                .ahead
                .get(&block)
                .into_iter()
                .flatten()
                .find_map(|part| {
                    let Segment { start, end } = part.segment;
                    reaches(start, end).then(|| (part.network.clone(), part.stream, end))
                });
            let Some((network, stream, position)) = attempt.or(ahead) else {
                break;
            };
            if credit(download, block, &network, stream, position) == 0 {
                break;
            }
        }
        let frontier = parts(download).blocks[block].downloaded();
        if let Some(ahead) = self.ahead.get_mut(&block) {
            ahead.retain(|part| part.segment.end > frontier);
            if ahead.is_empty() {
                self.ahead.remove(&block);
            }
        }
    }

    /// Squares a block up after an attempt left it. Once its frontier is at its end it is done, and
    /// everyone still at it has lost, as has whoever fetches a part the frontier has passed. With
    /// nobody left at the frontier, the split that begins there takes over, or else the block waits
    /// again.
    fn settle(&mut self, index: usize, network: &NetworkId, cx: &mut TransferCx) {
        let block = &mut parts(cx.download).blocks[index];
        if block.is_done() {
            return;
        }
        let frontier = block.downloaded();
        if block.size().is_some_and(|size| frontier >= size) {
            self.complete(index, network, cx);
            return;
        }
        let passed = |view: &AttemptView| view.end.is_some_and(|end| end <= frontier);
        self.lose(index, passed, cx);
        let lost = |view: &AttemptView| {
            let runner = self.runners.get(&view.stream);
            let attempt = runner.and_then(|runner| runner.attempt.as_ref());
            attempt.is_none_or(|attempt| attempt.called_off == Some(CallOff::Lost))
        };
        // One called off for a new connection holds its part until it has let go.
        let holding = || self.attempts_at(index).iter().filter(|view| !lost(view));
        if holding().any(|view| view.kind == AttemptKind::Primary) {
            return;
        }
        let next = holding()
            .find(|v| v.kind == AttemptKind::Split && !v.aborted && v.start <= frontier)
            .map(|view| (view.stream, view.network.clone()));
        let block = &mut parts(cx.download).blocks[index];
        let Some((stream, network)) = next else {
            block.status = BlockStatus::Pending;
            return;
        };
        block.status = BlockStatus::Downloading;
        block.network = Some(network);
        if let Some(view) = self.view_mut(index, stream) {
            view.kind = AttemptKind::Primary;
        }
        if let Some(stream) = stream_mut(cx.download, stream) {
            stream.status = StreamStatus::Downloading(Claim {
                block: index,
                kind: AttemptKind::Primary,
            });
        }
    }

    fn complete(&mut self, index: usize, network: &NetworkId, cx: &mut TransferCx) {
        let block = &mut parts(cx.download).blocks[index];
        block.status = BlockStatus::Completed;
        block.network = Some(network.clone());
        self.ahead.remove(&index);
        self.lose(index, |_| true, cx);
        cx.changed();
    }

    /// Calls off the attempts at a block that `lost` picks. Their streams show as free at once,
    /// though their requests take a moment to end.
    fn lose(&mut self, block: usize, lost: impl Fn(&AttemptView) -> bool, cx: &mut TransferCx) {
        let losers: Vec<_> = (self.attempts_at(block).iter())
            .filter(|view| lost(view))
            .map(|view| view.stream)
            .collect();
        for id in losers {
            self.call_off(id, CallOff::Lost);
            show(cx.download, id, StreamStatus::Pending);
            if matches!(self.runners[&id].doing, Doing::Asking(_)) {
                // Nothing is under way that could end.
                self.let_go(id, false, cx);
            }
        }
    }

    /// The stream has nothing more to do with its attempt. What it wrote stays, a split's part too.
    /// A network that got nothing from a block leaves it to another next time.
    fn let_go(&mut self, id: StreamId, got_nothing: bool, cx: &mut TransferCx) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        runner.doing = Doing::Nothing;
        let Some(attempt) = runner.attempt.take() else {
            return;
        };
        let network = runner.network.clone();
        let retiring = runner.retiring;
        let index = attempt.block;
        let entry = self.attempts.iter().position(|entry| entry.block == index);
        if let Some(entry) = entry {
            let attempts = &mut self.attempts[entry].attempts;
            if let Some(at) = attempts.iter().position(|view| view.stream == id) {
                let view = attempts.remove(at);
                self.keep_ahead(index, &view, attempt.written, cx.download);
            }
            if self.attempts[entry].attempts.is_empty() {
                self.attempts.remove(entry);
            }
        }
        if self.workers.is_open() {
            self.settle(index, &network, cx);
            let status = if retiring {
                StreamStatus::Cancelled
            } else {
                StreamStatus::Pending
            };
            show(cx.download, id, status);
        }
        if got_nothing {
            self.avoid.insert(index, network);
        }
        cx.changed();
    }

    fn keep_ahead(
        &mut self,
        index: usize,
        view: &AttemptView,
        written: u64,
        download: &mut Download,
    ) {
        let block = &parts(download).blocks[index];
        if written == 0 || view.start <= block.downloaded() || block.is_done() {
            return;
        }
        self.ahead.entry(index).or_default().push(Ahead {
            segment: Segment {
                start: view.start,
                end: view.start + written,
            },
            network: view.network.clone(),
            stream: view.stream,
        });
    }

    fn rest(&mut self, id: StreamId, time: Duration, cx: &mut TransferCx) {
        let rest = AttemptId(self.next_attempt);
        self.next_attempt += 1;
        if let Some(runner) = self.runners.get_mut(&id) {
            runner.doing = Doing::Resting(rest);
            runner.order(Order::Rest {
                attempt: rest,
                time,
            });
            show(cx.download, id, StreamStatus::Retrying);
            cx.changed();
        }
    }
}

// --- what became of an attempt ------------------------------------------------------------------

impl<L: Links> Downloader<L> {
    fn finish(&mut self, id: StreamId, outcome: Outcome, took: Duration, cx: &mut TransferCx) {
        let Some(attempt) = &self.runners[&id].attempt else {
            return;
        };
        let called_off = attempt.called_off;
        let got_nothing = attempt.arrived == 0;
        let index = attempt.block;
        let primary = (self.view(index, id)).is_some_and(|view| view.kind == AttemptKind::Primary);
        let leaving = self.runners[&id].orders.is_none();
        match outcome {
            Outcome::Completed => self.completed(id, took, cx),
            _ if leaving => self.let_go(id, false, cx),
            Outcome::CalledOff | Outcome::Failed(_) if called_off.is_some() => {
                let refreshed = called_off == Some(CallOff::Refresh);
                self.let_go(id, refreshed && got_nothing, cx);
                if refreshed && primary {
                    if let Some(runner) = self.runners.get_mut(&id) {
                        runner.warm_since = cx.now;
                        runner.slow_since = None;
                    }
                    // One already proven fast, if there is one, gets the block before this one.
                    self.dispatch(Some(id), cx);
                    return;
                }
            }
            // It wasn't told to.
            Outcome::CalledOff => self.let_go(id, false, cx),
            Outcome::Failed(error) => self.failed(id, error, cx),
        }
        self.dispatch(None, cx);
    }

    fn completed(&mut self, id: StreamId, took: Duration, cx: &mut TransferCx) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        runner.failures = 0;
        runner.strikes = 0;
        runner.busy_since = None;
        let network = runner.network.clone();
        let served = self.served_requests.entry(network.clone());
        let served = served.or_insert(SERVED_PER_PARDON);
        *served = (*served + 1).min(MOST_PARDONS * SERVED_PER_PARDON);
        let Some(attempt) = &runner.attempt else {
            return;
        };
        let index = attempt.block;
        let speed = attempt.arrived as f64 / took.as_secs_f64().max(0.001);
        let open_ended = parts(cx.download).blocks[index].size().is_none();
        if speed > 0.0 && !open_ended {
            runner.last_speed = Some(speed);
        }
        if open_ended {
            // The whole file in one request: it is all in.
            self.complete(index, &network, cx);
        }
        self.let_go(id, false, cx);
    }

    fn on_compared(&mut self, id: StreamId, verdict: Verdict, cx: &mut TransferCx) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        let doing = std::mem::replace(&mut runner.doing, Doing::Nothing);
        let leaving = runner.orders.is_none();
        let Doing::Comparing(error) = doing else {
            runner.doing = doing;
            return;
        };
        let called_off = runner.attempt.as_ref().and_then(|a| a.called_off);
        if leaving || called_off.is_some() || verdict == Verdict::Same {
            self.let_go(id, false, cx);
        } else if verdict == Verdict::Different {
            self.changed(id, error, cx);
        } else {
            self.fail(id, Refusal::wrong(error), cx);
        }
        self.dispatch(None, cx);
    }

    /// Every other stream would find the same, and what is on the disk is of the old file.
    fn changed(&mut self, id: StreamId, error: Error, cx: &mut TransferCx) {
        self.let_go(id, false, cx);
        self.give_up(error, true, cx);
    }

    fn failed(&mut self, id: StreamId, error: SessionError, cx: &mut TransferCx) {
        match error {
            SessionError::Changed(error) => self.changed(id, error, cx),
            SessionError::Doubtful(error) => {
                let parts = samples::pick(&parts(cx.download).blocks);
                let Some(runner) = self.runners.get_mut(&id) else {
                    return;
                };
                runner.doing = Doing::Comparing(error);
                if let Some(attempt) = &runner.attempt {
                    runner.order(Order::Compare {
                        attempt: attempt.id,
                        parts,
                        cancel: attempt.cancel.subscribe(),
                    });
                }
            }
            SessionError::NoRoute(error) => {
                let network = self.runners[&id].network.clone();
                let nothing = self.got_nothing(id);
                self.let_go(id, nothing, cx);
                self.retire_one(id, cx);
                cx.ask(HostAction::FailNetwork { network, error });
            }
            SessionError::LinkRefused {
                error,
                link,
                crowded,
            } => {
                let refusal = Refusal {
                    crowded,
                    ..Refusal::wrong(error)
                };
                match self.links.refused(link, cx) {
                    LinkAnswer::GoAgain => self.let_go(id, false, cx),
                    LinkAnswer::GiveUp => self.fail(id, refusal, cx),
                    LinkAnswer::Wait => {
                        if let Some(runner) = self.runners.get_mut(&id) {
                            runner.doing = Doing::Asking(refusal);
                        }
                    }
                }
            }
            SessionError::Disk(error) if is_final(&error) => {
                // No stream can write, so none has to fetch the same bytes six times over first.
                self.let_go(id, false, cx);
                self.give_up(error, false, cx);
            }
            SessionError::Connection(error) => {
                let refusal = Refusal {
                    connection: true,
                    ..Refusal::wrong(error)
                };
                self.fail(id, refusal, cx);
            }
            SessionError::Refused { error, retry_after } => {
                let refusal = Refusal {
                    crowded: true,
                    busy: Some(retry_after),
                    ..Refusal::wrong(error)
                };
                self.fail(id, refusal, cx);
            }
            SessionError::Busy { error, retry_after } => {
                let refusal = Refusal {
                    busy: Some(retry_after),
                    ..Refusal::wrong(error)
                };
                self.fail(id, refusal, cx);
            }
            SessionError::Login(error)
            | SessionError::Trust(error)
            | SessionError::Final(error) => {
                // The same for every stream, and waiting doesn't change it. What there is stays.
                self.let_go(id, false, cx);
                self.give_up(error, false, cx);
            }
            SessionError::WrongAnswer(error) | SessionError::Disk(error) => {
                self.fail(id, Refusal::wrong(error), cx);
            }
        }
    }

    fn got_nothing(&self, id: StreamId) -> bool {
        let runner = self.runners.get(&id);
        let attempt = runner.and_then(|runner| runner.attempt.as_ref());
        attempt.is_none_or(|attempt| attempt.arrived == 0)
    }

    /// An attempt that failed: whether and when its stream tries again.
    fn fail(&mut self, id: StreamId, refusal: Refusal, cx: &mut TransferCx) {
        let network = self.runners[&id].network.clone();
        // Everything over it failing while it has gone quiet: it can't get through.
        let lost = refusal.connection && self.mark_unreachable(&network, cx);
        let got_nothing = self.got_nothing(id);
        let index = self.runners[&id].attempt.as_ref().map(|a| a.block);
        let hedge = index
            .and_then(|index| self.view(index, id))
            .is_some_and(|view| view.kind == AttemptKind::Hedge);
        if !hedge {
            self.wait_after(id, &network, &refusal, cx);
        } else {
            // Work nobody needs. It isn't tried again.
            self.let_go(id, got_nothing, cx);
        }
        if lost {
            self.reconcile(cx);
        }
    }

    fn wait_after(
        &mut self,
        id: StreamId,
        network: &NetworkId,
        refusal: &Refusal,
        cx: &mut TransferCx,
    ) {
        // One that can't get through retries as a matter of course.
        let mut networks = cx.download.info.networks.iter_mut();
        let own = networks.find(|own| own.id == *network && own.status == NetworkStatus::On);
        if let Some(own) = own {
            own.retries = own.retries.saturating_add(1);
        }
        let got_nothing = self.got_nothing(id);
        let busy_for = self.tools.timings.busy;
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        let wrote = runner.attempt.as_ref().is_some_and(|a| a.written > 0);
        // What arrived shows that the network works, and what was written that the server does.
        if !got_nothing {
            runner.failures = 0;
        }
        if wrote {
            runner.strikes = 0;
            runner.busy_since = None;
        }
        runner.failures += 1;
        if refusal.crowded {
            runner.refusals += 1;
            // Once, of a stream it has served, with no word of how long to stay away.
            let is_slight = runner.answered
                && runner.refusals == 1
                && !matches!(refusal.busy, Some(Some(_)))
                && self.streams.picked().is_some();
            let served = self.served_requests.get_mut(network);
            let paid = served.filter(|served| is_slight && **served >= SERVED_PER_PARDON);
            match paid {
                Some(served) => *served -= SERVED_PER_PARDON,
                None => runner.refused = true,
            }
            let reasons = self.turned_away.entry(network.clone()).or_default();
            *reasons.entry(refusal.error.to_string()).or_default() += 1;
        }
        let waiting_out = refusal.busy.is_some() && {
            let since = *runner.busy_since.get_or_insert(cx.now);
            cx.now.saturating_duration_since(since) < busy_for
        };
        if !refusal.connection {
            runner.strikes += 1;
        }
        let gives_up = !refusal.connection && runner.strikes > MAX_STRIKES && !waiting_out;
        let failures = runner.failures;
        let was_served = runner.answered;
        let live = self.live(cx.download, network).len();
        self.let_go(id, got_nothing, cx);
        if gives_up {
            self.retire_one(id, cx);
            if self.live(cx.download, network).is_empty() {
                cx.ask(HostAction::FailNetwork {
                    network: network.clone(),
                    error: refusal.error.clone(),
                });
            }
            return;
        }

        let base = self.tools.timings.retry;
        let doubled = base.saturating_mul(1 << (failures - 1).min(16));
        let exact = doubled.min(base.saturating_mul(LONGEST_RETRY));
        // Those of a network that drops all fail at once, and shouldn't all come back at once.
        let mut wait = exact.mul_f64(0.8 + 0.4 * self.chance());
        if status_of(cx.download, network) == NetworkStatus::Unreachable {
            wait = wait.min(UNREACHABLE_RETRY);
        }
        if let Some(Some(asked)) = refusal.busy {
            // Asked of whoever sent it, this network's address, and not of one request.
            let asked = asked.min(MAX_RETRY_AFTER);
            wait = wait.max(asked);
            let until = cx.now + asked;
            let current = self.holds.get(network).filter(|hold| hold.until > cx.now);
            let hold = Hold {
                until: current.map_or(until, |hold| hold.until.max(until)),
                of: current.map_or(live, |hold| hold.of),
                lost: current.map_or(0, |hold| hold.lost) + usize::from(was_served),
            };
            self.holds.insert(network.clone(), hold);
        }
        self.rest(id, wait, cx);
    }
}

impl Refusal {
    fn wrong(error: Error) -> Self {
        Self {
            error,
            connection: false,
            crowded: false,
            busy: None,
        }
    }
}

/// Whether trying again won't help. A file held by an antivirus is only a matter of time.
fn is_final(error: &Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::DiskFull | ErrorKind::ReadOnlyDrive | ErrorKind::FileNotFound
    )
}
