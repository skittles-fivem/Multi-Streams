//! The upload loop: which files are sent when, over what, and what becomes of each. Its contract is
//! in [`upload`](crate::upload) and multi-streams-types' `transfer`.
//!
//! This part runs on the engine's thread and never waits. It hands each file to a worker, which goes
//! through all of it by itself ([`job`]), as the steps of one file only make sense one after the
//! other. The worker reports each change of the file's record, and this part puts it in the
//! download's state, counts what is confirmed for the networks, and has it saved.
//!
//! A question about one file of a folder waits until the others are through, so that it stops none of
//! them. Then they are asked one after the other.

mod feed;
mod job;
mod lane;
mod shared;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::{NetworkId, StreamId};
use multi_streams_types::protocol::Direction;
use multi_streams_types::remote::{FilesAtOnce, Greeting, RemoteName, RemotePath, ServerLogin};
use multi_streams_types::state::{
    self, AttemptKind, Claim, NetworkStatus, Stream, StreamStatus, Streams,
};
use multi_streams_types::transfer::{
    AttemptId, HostAction, NetworkFilter, Run, SaveTicket, Stop, Transfer, TransferCx, WorkerEvent,
    WorkerId, WorkerMessage, Workers,
};
use multi_streams_types::upload::{
    Answer, CheckAgain, FileState, FileUpload, IfExists, PlannedFile, Question, QuestionId,
    QuestionKind, ResumePoint, UploadPlan, UploadStep, WaitReason,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::upload::{UploadTransfer, UploaderParts};
use lane::{Lane, Patience};
use shared::{
    CheckOrder, Counts, Ending, Order, Said, SendOrder, ServerRuns, Sizes, Tools, Wanted, Watch,
    is_neighbour, lock, next_question,
};

/// Sends the files of one upload, whatever the server speaks.
pub struct Uploader {
    parts: UploaderParts,
    tools: Arc<Tools>,
    /// Our own copy, kept up to date.
    plan: UploadPlan,
    /// Files that go to the same place as another on a server that doesn't tell `a` from `A`.
    twins: BTreeSet<u32>,
    workers: Workers,
    lanes: BTreeMap<WorkerId, LaneView>,
    saves: BTreeMap<SaveTicket, oneshot::Sender<Result<(), Error>>>,
    /// Which networks sent what is confirmed of a file, the last on top. What was confirmed before
    /// this process began isn't in it.
    credits: BTreeMap<u32, Vec<(NetworkId, u64)>>,
    /// Files that need an answer. Asked for once nothing else is left to do.
    held: BTreeMap<u32, QuestionKind>,
    /// The next run begins with an answer, so the other questions still stand.
    is_answered: bool,
    /// What the user has decided between two runs, to be said in the next.
    decided: Vec<(u32, FileState)>,
    start_again: BTreeSet<u32>,
    by_size: BTreeSet<u32>,
    /// The server's run each file was last sent to, for those sent by this process.
    runs: BTreeMap<u32, u64>,
    /// The folders are there.
    has_folders: bool,
    /// No file before this one in the plan is still to be begun.
    cursor: usize,
    /// Fewer at once than the user wants: the server took no more. With when that was last changed.
    ceiling: Option<(usize, Instant)>,
    checks: Option<Checks>,
    /// How many files of a check couldn't be compared, and why the first couldn't.
    not_compared: Option<(u32, Error)>,
    /// Files that had changed before their turn, so that the manager's plan has an older one.
    resourced: BTreeSet<u32>,
    /// This run has said that it is over.
    is_over: bool,
    /// For attempts, streams, tickets and questions.
    next: u64,
}

struct Checks {
    how: CheckAgain,
    files: Option<VecDeque<u32>>,
}

/// A worker, as the engine's thread sees it.
struct LaneView {
    /// `None` once it is to end.
    orders: Option<mpsc::UnboundedSender<(AttemptId, Order)>>,
    wanted: watch::Sender<Wanted>,
    counts: Arc<Counts>,
    /// Of those, what was reported.
    reported: u64,
    work: Option<Work>,
    stream: StreamId,
    network: Option<NetworkId>,
    /// It waits before it tries again. Since when it has been getting nowhere is in [`Self::stuck`].
    waiting: Option<WaitReason>,
    stuck: Stuck,
    /// The most the server was known to have of its file in this order.
    best: u64,
    /// What becomes of its file once it has stopped.
    then: Then,
}

/// Since when a worker has got nowhere. A login alone is no progress: some servers let everyone in
/// and then take nothing.
#[derive(Debug, Default)]
struct Stuck {
    since: Option<Instant>,
    /// Since when it has been trying, and not waiting.
    trying: Option<Instant>,
}

impl Stuck {
    fn waits(&mut self, now: Instant, patience: Duration) {
        // What went on for so long was no failed try, but a line that broke in the end.
        let was_long = |at: Instant| now.duration_since(at) >= patience;
        if self.trying.take().is_some_and(was_long) {
            self.since = None;
        }
        self.since.get_or_insert(now);
    }
}

struct Work {
    attempt: AttemptId,
    /// `None` for the folders.
    file: Option<u32>,
    start_again: bool,
}

/// What is to happen with a file that was broken off.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Then {
    /// It is taken up again.
    Later,
    Fail(Error),
}

fn upload(download: &mut state::Download) -> &mut state::UploadTransfer {
    match &mut download.transfer {
        state::Transfer::Upload(upload) => upload,
        _ => unreachable!("an uploader is only made for an upload"),
    }
}

fn unfinished(plan: &UploadPlan, index: u32) -> bool {
    let file = plan.files.get(index as usize);
    file.is_some_and(|file| file.state == FileState::Unfinished)
}

/// Windows has none in one folder, but for folders that were set up to have them.
fn twins(plan: &UploadPlan) -> BTreeSet<u32> {
    let mut seen: HashMap<(&RemotePath, String), usize> = HashMap::new();
    let mut twins = BTreeSet::new();
    for (index, file) in plan.files.iter().enumerate() {
        let name = file.name.text().to_lowercase();
        if let Some(other) = seen.insert((&file.folder, name), index) {
            twins.extend([other as u32, index as u32]);
        }
    }
    twins
}

/// Gives the folder that is sent another name: what [`Answer::NewName`] means for
/// [`QuestionKind::FolderTaken`]. The transfer does it to its own copy of the plan as it is answered,
/// and whoever keeps the plan has to do the same to that.
pub fn rename_folder(plan: &mut UploadPlan, into: &RemotePath, name: &RemoteName) {
    let depth = into.parts().len();
    let renamed = |path: &RemotePath| {
        let parts = path.parts().iter().enumerate();
        let parts = parts.map(|(at, part)| if at == depth { name } else { part });
        parts.fold(RemotePath::ROOT, |path, part| path.join(part.clone()))
    };
    for folder in &mut plan.folders {
        *folder = renamed(folder);
    }
    for file in &mut plan.files {
        file.folder = renamed(&file.folder);
    }
}

impl Uploader {
    pub fn new(parts: UploaderParts) -> Self {
        Self::with_sizes(parts, Sizes::default())
    }

    fn with_sizes(parts: UploaderParts, sizes: Sizes) -> Self {
        let runs = ServerRuns::new(parts.job.greeting.as_ref());
        let tools = Arc::new(Tools {
            remotes: parts.remotes.clone(),
            limits: parts.limits.clone(),
            hashes: parts.job.hashes.clone(),
            timings: parts.timings,
            sizes,
            routes: Mutex::default(),
            runs: Mutex::new(runs),
        });
        Self {
            tools,
            twins: twins(&parts.job.plan),
            plan: UploadPlan::clone(&parts.job.plan),
            parts,
            workers: Workers::default(),
            lanes: BTreeMap::new(),
            saves: BTreeMap::new(),
            credits: BTreeMap::new(),
            held: BTreeMap::new(),
            is_answered: false,
            decided: Vec::new(),
            start_again: BTreeSet::new(),
            by_size: BTreeSet::new(),
            runs: BTreeMap::new(),
            has_folders: false,
            cursor: 0,
            ceiling: None,
            checks: None,
            not_compared: None,
            resourced: BTreeSet::new(),
            is_over: false,
            next: 0,
        }
    }

    fn number(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn is_running(&self) -> bool {
        self.workers.is_open() && !self.is_over
    }

    // --- networks -------------------------------------------------------------------------------

    fn set_routes(&mut self, cx: &mut TransferCx) {
        let host = upload(cx.download).details.address.host.clone();
        let present = cx.present;
        let is_near = |id: &NetworkId| {
            let interface = present.and_then(|all| all.iter().find(|one| one.id == *id));
            interface.is_some_and(|interface| is_neighbour(interface, &host))
        };
        let networks = cx.download.info.networks.iter();
        let mut usable: Vec<_> = networks
            .filter(|n| matches!(n.status, NetworkStatus::On | NetworkStatus::Unreachable))
            .map(|network| network.id.clone())
            .collect();
        usable.sort_by_key(|id| !is_near(id));
        lock(&self.tools.routes).set(usable.iter().cloned());
        for lane in self.lanes.values() {
            let is_gone = lane.network.as_ref().is_some_and(|n| !usable.contains(n));
            if is_gone && lane.orders.is_some() {
                lane.wanted.send_modify(|wanted| wanted.leave += 1);
            }
        }
        // One that waited for want of a network has one now.
        for lane in self.lanes.values().filter(|lane| lane.network.is_none()) {
            let has_none = matches!(&lane.waiting, Some(WaitReason::Server(error))
                if error.kind() == ErrorKind::NoRoute);
            if has_none && !usable.is_empty() {
                lane.wanted.send_modify(|wanted| wanted.wake += 1);
            }
        }
        // It left its old one, and must not be told so again.
        for lane in self.lanes.values_mut() {
            lane.network.take_if(|network| !usable.contains(network));
        }
    }

    fn connected(&mut self, id: WorkerId, network: NetworkId, said: Greeting, cx: &mut TransferCx) {
        self.collect(id, cx);
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        if lane.waiting.take().is_some() {
            lane.stuck.trying = Some(cx.now);
        }
        lane.network = Some(network.clone());
        let (stream, block) = (lane.stream, lane.work.as_ref().and_then(|work| work.file));
        let is_ours = self.workers.is_open();
        for own in cx.download.info.networks.iter_mut() {
            if own.id == network && own.status == NetworkStatus::Unreachable && is_ours {
                own.status = NetworkStatus::On;
                cx.outbox.actions.push(HostAction::Reconcile);
            }
        }
        let running: BTreeSet<_> = self.files_under_way().collect();
        let upload = upload(cx.download);
        let details = &mut upload.details;
        let was = details.greeting.as_ref().and_then(|greeting| greeting.pid);
        if was.is_some() && said.pid.is_some() && was != said.pid {
            // The files that nobody is at. Whoever is at the others finds out by himself.
            let others = details.files.iter_mut();
            for file in others.filter(|f| !running.contains(&f.index) && f.step < UploadStep::Done)
            {
                file.restart_seen |= file.sent_mark > 0;
                file.old_writer = None;
            }
        }
        details.greeting = Some(said);
        if !is_ours {
            return;
        }
        upload.streams.retain(|one| one.id != stream);
        let mut shown = Stream::new(stream, network);
        shown.bytes_downloaded = self.lanes[&id].reported;
        shown.status = claim(block);
        upload.streams.push(shown);
        cx.changed();
    }

    fn unreached(&mut self, id: WorkerId, network: &NetworkId, crowded: bool, cx: &mut TransferCx) {
        if crowded {
            // As many as are in get served. This one makes room, and is taken up again later.
            let others = self.lanes.iter().filter(|(other, lane)| {
                **other != id && lane.network.is_some() && lane.waiting.is_none()
            });
            let others = others.count();
            if others > 0 {
                self.ceiling = Some((others, cx.now));
                self.dismiss(id, Then::Later);
            }
            return;
        }
        let users = self.lanes.values();
        let mut is_used = users.filter(|lane| lane.waiting.is_none());
        let is_used = is_used.any(|lane| lane.network.as_ref() == Some(network));
        for own in cx
            .download
            .info
            .networks
            .iter_mut()
            .filter(|n| n.id == *network)
        {
            own.retries = own.retries.saturating_add(1);
            if own.status == NetworkStatus::On && !is_used {
                own.status = NetworkStatus::Unreachable;
                cx.outbox.actions.push(HostAction::Reconcile);
            }
        }
        cx.changed();
    }

    // --- counting -------------------------------------------------------------------------------

    /// Puts a file's new record in the state, and what the server has of it down to the networks.
    fn apply(&mut self, file: FileUpload, by: Option<&NetworkId>, cx: &mut TransferCx) {
        let upload = upload(cx.download);
        let mut files = upload.details.files.iter_mut();
        let Some(own) = files.find(|own| own.index == file.index) else {
            return;
        };
        let (index, was, now) = (file.index, own.confirmed, file.confirmed);
        let (old_size, new_size) = (own.source.size, file.source.size);
        let planned = &mut self.plan.files[index as usize].source;
        if *planned != file.source {
            *planned = file.source.clone();
            self.resourced.insert(index);
        }
        *own = file;
        let info = &mut cx.download.info;
        info.total_bytes = info.total_bytes.saturating_sub(old_size) + new_size;
        if now > was {
            self.credit(index, now - was, by, cx);
        } else {
            self.take_back(index, was - now, cx);
        }
        self.show_sent(cx);
        cx.changed();
    }

    fn credit(&mut self, file: u32, bytes: u64, by: Option<&NetworkId>, cx: &mut TransferCx) {
        let info = &mut cx.download.info;
        // What an earlier process sent, and wasn't confirmed: over the one in use, most likely.
        let at = info.networks.iter().position(|n| Some(&n.id) == by);
        let in_use = |n: &state::DownloadNetwork| n.status == NetworkStatus::On;
        let at = at.or_else(|| info.networks.iter().position(in_use));
        let Some(network) = info.networks.get_mut(at.unwrap_or(0)) else {
            return;
        };
        network.bytes_downloaded += bytes;
        info.bytes_downloaded += bytes;
        let credits = self.credits.entry(file).or_default();
        match credits.last_mut() {
            Some((last, sum)) if *last == network.id => *sum += bytes,
            _ => credits.push((network.id.clone(), bytes)),
        }
    }

    /// The server hasn't got it after all: it comes off those that sent it, the last first.
    fn take_back(&mut self, file: u32, mut bytes: u64, cx: &mut TransferCx) {
        let info = &mut cx.download.info;
        info.bytes_downloaded = info.bytes_downloaded.saturating_sub(bytes);
        let mut take = |network: Option<&NetworkId>, most: u64| {
            let mut left = most;
            for own in &mut info.networks {
                if network.is_none_or(|network| own.id == *network) {
                    let part = left.min(own.bytes_downloaded);
                    own.bytes_downloaded -= part;
                    left -= part;
                }
            }
            most - left
        };
        let credits = self.credits.entry(file).or_default();
        while bytes > 0
            && let Some((network, sum)) = credits.pop()
        {
            let part = sum.min(bytes);
            bytes -= take(Some(&network), part);
            if sum > part {
                credits.push((network, sum - part));
            }
        }
        // From before this process.
        take(None, bytes);
    }

    /// Reports what a worker has handed to its sockets since the last time.
    fn collect(&mut self, id: WorkerId, cx: &mut TransferCx) {
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        let sent = lane.counts.sent();
        let new = sent - lane.reported;
        lane.reported = sent;
        let (stream, network) = (lane.stream, lane.network.clone());
        if let Some(network) = network.filter(|_| new > 0) {
            cx.arrived(stream, &network, new);
            let mut streams = upload(cx.download).streams.iter_mut();
            if let Some(stream) = streams.find(|one| one.id == stream) {
                stream.bytes_downloaded += new;
            }
            cx.changed();
        }
        self.show_sent(cx);
    }

    /// What is on its way: handed to a socket, and not confirmed.
    fn show_sent(&mut self, cx: &mut TransferCx) {
        let is_open = self.workers.is_open();
        let mut sent: BTreeMap<NetworkId, u64> = BTreeMap::new();
        let details = &upload(cx.download).details;
        for lane in self.lanes.values().filter(|_| is_open) {
            let file = lane.work.as_ref().and_then(|work| work.file);
            let file = file.and_then(|index| details.files.iter().find(|f| f.index == index));
            if let (Some(file), Some(network)) = (file, &lane.network) {
                let on_its_way = lane.counts.up_to().min(file.source.size);
                let on_its_way = on_its_way.saturating_sub(file.confirmed);
                *sent.entry(network.clone()).or_default() += on_its_way;
            }
        }
        let info = &mut cx.download.info;
        info.bytes_sent = 0;
        for network in &mut info.networks {
            network.bytes_sent = sent.get(&network.id).copied().unwrap_or(0);
            info.bytes_sent += network.bytes_sent;
        }
    }

    // --- who does what --------------------------------------------------------------------------

    fn files_under_way(&self) -> impl Iterator<Item = u32> + '_ {
        let work = self.lanes.values().filter_map(|lane| lane.work.as_ref());
        work.filter_map(|work| work.file)
    }

    /// Has a worker break off and end. Its file stays its own until it has.
    fn dismiss(&mut self, id: WorkerId, then: Then) {
        if let Some(lane) = self.lanes.get_mut(&id) {
            lane.orders = None;
            lane.then = then;
            lane.wanted.send_modify(|wanted| wanted.stop = true);
        }
    }

    /// Gives an order to a worker that has none, or to a new one.
    fn order(&mut self, order: Order, file: Option<u32>, start_again: bool) {
        let best = match &order {
            Order::Send(order) => order.file.confirmed,
            Order::Check(_) | Order::Folders { .. } => u64::MAX,
        };
        let attempt = AttemptId(self.number());
        let is_free = |lane: &LaneView| lane.work.is_none() && lane.orders.is_some();
        let free = self.lanes.iter().find(|(_, lane)| is_free(lane));
        let id = match free.map(|(id, _)| *id) {
            Some(id) => id,
            None => match self.start() {
                Some(id) => id,
                None => return,
            },
        };
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        lane.work = Some(Work {
            attempt,
            file,
            start_again,
        });
        (lane.waiting, lane.stuck, lane.best) = (None, Stuck::default(), best);
        if let Some(orders) = &lane.orders {
            // It can only be gone if it panicked, which its last message says.
            let _ = orders.send((attempt, order));
        }
    }

    fn start(&mut self) -> Option<WorkerId> {
        let worker = self.workers.start()?;
        let id = worker.id();
        let stream = StreamId(self.number() as u32);
        let (orders, taken) = mpsc::unbounded_channel();
        let (wanted, watched) = watch::channel(Wanted::default());
        let counts = Arc::new(Counts::default());
        let lane = Lane {
            session: None,
            orders: taken,
            tools: self.tools.clone(),
            watch: Watch::new(watched),
            counts: counts.clone(),
            attempt: AttemptId(0),
            patience: Patience::default(),
            worker: Arc::new(worker),
        };
        self.parts.handle.spawn(lane::work(lane));
        let view = LaneView {
            orders: Some(orders),
            wanted,
            counts,
            reported: 0,
            work: None,
            stream,
            network: None,
            waiting: None,
            stuck: Stuck::default(),
            best: 0,
            then: Then::Later,
        };
        self.lanes.insert(id, view);
        Some(id)
    }

    /// Has as many files under way as there may be, and ends the run once there is nothing left.
    fn fill(&mut self, cx: &mut TransferCx) {
        if !self.is_running() {
            return;
        }
        for (index, state) in std::mem::take(&mut self.decided) {
            self.end(index, state, cx);
            if self.is_over {
                return;
            }
        }
        self.say_finished(cx);
        if self.checks.is_none() && !self.has_folders {
            self.make_folders(cx);
            return;
        }
        let details = &upload(cx.download).details;
        let wanted = match &details.progress {
            Some(progress) => usize::from(progress.files_at_once.count()),
            None => 1,
        };
        self.ceiling.take_if(|(most, _)| *most >= wanted);
        let most = self.ceiling.map_or(wanted, |(most, _)| most).max(1);
        while self.files_under_way().count() < most {
            let begun = match self.checks {
                Some(_) => self.check_next(cx),
                None => self.send_next(cx),
            };
            if !begun {
                break;
            }
        }
        if self.files_under_way().next().is_none() {
            self.conclude(cx);
        } else {
            // Those that got nothing have nothing to wait for.
            for lane in self.lanes.values_mut().filter(|lane| lane.work.is_none()) {
                lane.orders = None;
            }
        }
        let idle: Vec<_> = self
            .lanes
            .values()
            .filter(|lane| lane.work.is_none())
            .collect();
        let idle: Vec<_> = idle.iter().map(|lane| lane.stream).collect();
        upload(cx.download)
            .streams
            .retain(|one| !idle.contains(&one.id));
    }

    /// A record can say that its file is finished when the plan doesn't know yet: the run ended in
    /// between, or Multi Streams did.
    fn say_finished(&mut self, cx: &mut TransferCx) {
        let under_way: BTreeSet<_> = self.files_under_way().collect();
        let files = upload(cx.download).details.files.iter();
        let done = files.filter(|file| file.step == UploadStep::Done);
        let done: Vec<_> = done.map(|file| file.index).collect();
        for index in done {
            if unfinished(&self.plan, index) && !under_way.contains(&index) {
                self.finished(index, cx);
            }
        }
    }

    fn make_folders(&mut self, cx: &mut TransferCx) {
        if self.plan.folders.is_empty() {
            self.has_folders = true;
            return self.fill(cx);
        }
        if self.lanes.values().any(|lane| lane.work.is_some()) {
            return;
        }
        let details = &upload(cx.download).details;
        let is_ours = (details.progress.as_ref()).is_some_and(|folder| folder.is_ours);
        // So it is if anything was sent already, which is all that older records say of it.
        let is_begun = !details.files.is_empty()
            || self
                .plan
                .files
                .iter()
                .any(|f| f.state != FileState::Unfinished);
        let asks = details.is_folder() && details.if_exists == IfExists::Ask;
        let top = details.folder.join(details.name.clone());
        let ask = (asks && !is_begun && !is_ours).then_some(top);
        let folders = self.plan.folders.clone();
        self.order(Order::Folders { folders, ask }, None, false);
    }

    /// Whether there was one to send.
    fn send_next(&mut self, cx: &mut TransferCx) -> bool {
        let under_way: BTreeSet<_> = self.files_under_way().collect();
        let details = &mut upload(cx.download).details;
        let begun = details.files.iter().position(|file| {
            file.step != UploadStep::Done
                && !under_way.contains(&file.index)
                && !self.held.contains_key(&file.index)
                && unfinished(&self.plan, file.index)
        });
        let at = match begun {
            Some(at) => at,
            // A single one has been there from the start.
            None if details.progress.is_none() => return false,
            None => {
                let known: BTreeSet<_> = details.files.iter().map(|file| file.index).collect();
                let next = loop {
                    let Some(file) = self.plan.files.get(self.cursor) else {
                        return false;
                    };
                    self.cursor += 1;
                    let index = (self.cursor - 1) as u32;
                    let is_free = !known.contains(&index) && !self.held.contains_key(&index);
                    if file.state == FileState::Unfinished && is_free {
                        break index;
                    }
                };
                let file = &self.plan.files[next as usize];
                details.files.push(FileUpload::new(
                    next,
                    file.source.clone(),
                    file.folder.clone(),
                    file.name.clone(),
                    details.if_exists,
                ));
                details.files.len() - 1
            }
        };
        let file = details.files[at].clone();
        let index = file.index;
        let start_again = self.start_again.remove(&index);
        let planned = &self.plan.files[index as usize];
        let order = Order::Send(SendOrder {
            name: planned.name.clone(),
            run: self.runs.get(&index).copied(),
            start_again,
            by_size: self.by_size.contains(&index),
            check_whole: details.check_whole,
            has_twin: self.twins.contains(&index),
            file,
        });
        self.order(order, Some(index), start_again);
        cx.changed();
        true
    }

    fn check_next(&mut self, cx: &mut TransferCx) -> bool {
        let details = &upload(cx.download).details;
        let Some(checks) = &mut self.checks else {
            return false;
        };
        let how = checks.how;
        let files = checks.files.get_or_insert_with(|| {
            let all = self.plan.files.iter().enumerate();
            all.filter(|(_, file)| match &file.state {
                FileState::Done { result, .. } => how.whole || !result.is_settled(),
                _ => false,
            })
            .map(|(index, _)| index as u32)
            .collect()
        });
        let Some(index) = files.pop_front() else {
            return false;
        };
        let planned = &self.plan.files[index as usize];
        let FileState::Done { name, result } = &planned.state else {
            return true;
        };
        // That of a single file is still there, and knows more.
        let kept = details.files.iter().find(|file| file.index == index);
        let file = kept.cloned().unwrap_or_else(|| {
            let (source, folder) = (planned.source.clone(), planned.folder.clone());
            let mut file = FileUpload::new(index, source, folder, name.clone(), IfExists::Ask);
            file.in_place = true;
            file.step = UploadStep::Checking;
            file.sent_mark = file.source.size;
            file.confirmed = file.source.size;
            file.restart_seen = result.restart_seen;
            file
        });
        let order = Order::Check(CheckOrder {
            file,
            result: *result,
            run: self.runs.get(&index).copied().unwrap_or(0),
            how,
        });
        self.order(order, Some(index), false);
        true
    }

    /// Nothing is under way, and nothing can be begun.
    fn conclude(&mut self, cx: &mut TransferCx) {
        let is_checked = self.checks.take().is_some();
        let is_unfinished = |file: &PlannedFile| file.state == FileState::Unfinished;
        if is_checked && self.held.is_empty() && self.plan.files.iter().any(is_unfinished) {
            // Found damaged in an earlier run, which ended before it could be asked about.
            self.cursor = 0;
            return self.fill(cx);
        }
        self.is_over = true;
        for lane in self.lanes.values_mut() {
            lane.orders = None;
        }
        if let Some((files, error)) = self.not_compared.take() {
            cx.ask(HostAction::NotCompared { files, error });
        }
        match self.held.pop_first() {
            Some((file, kind)) => self.ask(Some(file), kind, cx),
            None => cx.ask(HostAction::AllEnded),
        }
    }

    fn ask(&mut self, file: Option<u32>, kind: QuestionKind, cx: &mut TransferCx) {
        self.is_over = true;
        self.next = next_question(self.next, cx.wall);
        let id = QuestionId(self.next);
        let question = Question { id, file, kind };
        cx.ask(HostAction::Ask { question });
    }

    fn give_up(&mut self, error: Error, cx: &mut TransferCx) {
        if self.is_running() {
            self.is_over = true;
            cx.ask(HostAction::FailDownload {
                error,
                discard: false,
            });
        }
    }

    /// Has the record saved for a worker that waits for it. After the end of a run nothing is, which
    /// the worker hears by `saved` being dropped.
    fn save(&mut self, saved: oneshot::Sender<Result<(), Error>>, cx: &mut TransferCx) {
        if self.is_running() {
            let ticket = SaveTicket(self.number());
            self.saves.insert(ticket, saved);
            cx.ask(HostAction::Save { ticket });
        }
    }

    /// A file is over, whichever way.
    fn end(&mut self, index: u32, state: FileState, cx: &mut TransferCx) {
        let details = &mut upload(cx.download).details;
        let is_single = details.progress.is_none();
        let at = details.files.iter().position(|file| file.index == index);
        let (size, confirmed) = match at {
            Some(at) => (details.files[at].source.size, details.files[at].confirmed),
            None => (self.plan.files[index as usize].source.size, 0),
        };
        if let FileState::Failed(error) = &state
            && is_single
        {
            return self.give_up(error.clone(), cx);
        }
        if state == FileState::Skipped {
            // What is on the server stays there, but nothing of this upload counts it any more.
            if let Some(file) = at.map(|at| &mut details.files[at]) {
                (file.confirmed, file.compared_to) = (0, 0);
            }
            self.take_back(index, confirmed, cx);
            cx.download.info.total_bytes = cx.download.info.total_bytes.saturating_sub(size);
        }
        let details = &mut upload(cx.download).details;
        if let Some(progress) = &mut details.progress {
            match &state {
                FileState::Done { result, .. } => {
                    progress.done += 1;
                    progress.done_bytes += size;
                    progress.unsettled += u32::from(!result.is_settled());
                }
                FileState::Skipped => progress.skipped += 1,
                FileState::Failed(_) => progress.failed += 1,
                FileState::Unfinished => {}
            }
            // Of a failed one its record is needed to go on with it later.
            let is_kept = matches!(state, FileState::Failed(_))
                && at.is_some_and(|at| details.files[at].sent_mark > 0);
            if let Some(at) = at.filter(|_| !is_kept) {
                details.files.remove(at);
            }
        }
        if !matches!(state, FileState::Failed(_)) {
            self.credits.remove(&index);
        }
        let planned = &mut self.plan.files[index as usize];
        planned.state = state.clone();
        if self.resourced.contains(&index) {
            let source = planned.source.clone();
            cx.ask(HostAction::SourceSent { index, source });
        }
        self.show_sent(cx);
        cx.ask(HostAction::FileEnded { index, state });
        cx.changed();
    }

    fn over(&mut self, id: WorkerId, ending: Ending, run: u64, cx: &mut TransferCx) {
        self.collect(id, cx);
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        let Some(work) = lane.work.take() else {
            return;
        };
        lane.waiting = None;
        let then = std::mem::replace(&mut lane.then, Then::Later);
        if let Some(index) = work.file {
            self.runs.insert(index, run);
        }
        self.show_sent(cx);
        let is_open = self.is_running();
        match (work.file, ending) {
            (None, Ending::FoldersMade) => self.has_folders = true,
            (None, Ending::Ask(kind)) if is_open => self.ask(None, kind, cx),
            (None, Ending::Failed(error) | Ending::FailedAll(error))
            | (Some(_), Ending::FailedAll(error)) => self.give_up(error, cx),
            // After the end of a run, the next one says it.
            (Some(index), Ending::Done) if is_open => self.finished(index, cx),
            // Decided, but the run has ended: it is said in the next.
            (Some(index), Ending::Skipped) if !is_open => {
                self.decided.push((index, FileState::Skipped));
            }
            (Some(index), Ending::Skipped) => self.end(index, FileState::Skipped, cx),
            (Some(index), Ending::Failed(error)) if is_open => {
                if self.checks.is_some() {
                    self.reopen(index, None, cx);
                }
                self.end(index, FileState::Failed(error), cx);
            }
            (Some(index), Ending::Ask(kind)) if is_open => {
                let concerns_all = matches!(kind, QuestionKind::LogIn { .. });
                match concerns_all {
                    true => self.ask(None, kind, cx),
                    false => drop(self.held.insert(index, kind)),
                }
            }
            (Some(index), Ending::Stopped) => {
                // It didn't come to beginning again.
                if work.start_again {
                    self.start_again.insert(index);
                }
                match then {
                    // It stays finished, whatever became of the look at it.
                    Then::Fail(error) if self.checks.is_some() => self.not_compared(error),
                    Then::Fail(error) if is_open => {
                        self.end(index, FileState::Failed(error), cx);
                    }
                    _ => {}
                }
            }
            (Some(_), Ending::NotCompared(error)) => self.not_compared(error),
            (Some(index), Ending::Checked(result)) => {
                let details = &mut upload(cx.download).details;
                if let Some(file) = details.files.iter_mut().find(|file| file.index == index) {
                    file.result = Some(result);
                    if !result.old_writer {
                        file.old_writer = None;
                    }
                    if !result.suspect {
                        file.suspect_from = None;
                    }
                }
                let FileState::Done { result: was, name } = &self.plan.files[index as usize].state
                else {
                    return;
                };
                if let Some(progress) = &mut details.progress
                    && result.is_settled() != was.is_settled()
                {
                    progress.unsettled = match result.is_settled() {
                        true => progress.unsettled.saturating_sub(1),
                        false => progress.unsettled + 1,
                    };
                }
                let name = name.clone();
                let state = FileState::Done { name, result };
                self.plan.files[index as usize].state = state.clone();
                cx.ask(HostAction::FileEnded { index, state });
                cx.changed();
            }
            (Some(index), Ending::Damaged(there)) => {
                self.reopen(index, Some(there), cx);
                self.held.insert(index, QuestionKind::DamagedLater);
            }
            _ => {}
        }
        self.fill(cx);
    }

    fn not_compared(&mut self, error: Error) {
        let (files, _) = self.not_compared.get_or_insert((0, error));
        *files += 1;
    }

    fn finished(&mut self, index: u32, cx: &mut TransferCx) {
        let mut files = upload(cx.download).details.files.iter();
        let Some(file) = files.find(|file| file.index == index) else {
            return;
        };
        let Some(result) = file.result else {
            return;
        };
        let name = file.final_name.clone();
        self.end(index, FileState::Done { name, result }, cx);
    }

    /// A finished file isn't finished any more.
    fn reopen(&mut self, index: u32, there: Option<u64>, cx: &mut TransferCx) {
        let planned = &mut self.plan.files[index as usize];
        let FileState::Done { name, result } = &planned.state else {
            return;
        };
        let (name, result) = (name.clone(), *result);
        let size = planned.source.size;
        planned.state = FileState::Unfinished;
        let has = there.map_or(0, |there| there.min(size));
        let details = &mut upload(cx.download).details;
        if let Some(progress) = &mut details.progress {
            progress.done = progress.done.saturating_sub(1);
            progress.done_bytes = progress.done_bytes.saturating_sub(size);
            if !result.is_settled() {
                progress.unsettled = progress.unsettled.saturating_sub(1);
            }
        }
        let kept = details.files.iter().position(|file| file.index == index);
        let at = kept.unwrap_or_else(|| {
            let (source, folder) = (planned.source.clone(), planned.folder.clone());
            let file = FileUpload::new(index, source, folder, name, IfExists::Ask);
            details.files.push(file);
            details.files.len() - 1
        });
        let file = &mut details.files[at];
        // Repaired where it is, if the user says so. Until then its step keeps it from being written.
        (file.in_place, file.step, file.result) = (true, UploadStep::Checking, None);
        file.sent_mark = size;
        (file.confirmed, file.compared_to) = (has, 0);
        file.restart_seen |= result.restart_seen;
        // It may all be there, and be wrong from here on. So it is looked at again up to its end,
        // before a repair, after it, and also if the question is never answered.
        file.rewriting = true;
        file.resume_points.push(ResumePoint {
            from: has,
            old_writer_up_to: size,
            checked: false,
        });
        self.take_back(index, size - has, cx);
        let state = FileState::Unfinished;
        cx.ask(HostAction::FileEnded { index, state });
        cx.changed();
    }
}

fn claim(file: Option<u32>) -> StreamStatus {
    match file {
        Some(index) => StreamStatus::Downloading(Claim {
            block: index as usize,
            kind: AttemptKind::Primary,
        }),
        None => StreamStatus::Pending,
    }
}

impl Transfer for Uploader {
    fn direction(&self) -> Direction {
        Direction::Upload
    }

    fn reset(&mut self, run: Run) {
        self.workers.reset(run);
        self.lanes.clear();
        self.saves.clear();
        if !std::mem::take(&mut self.is_answered) {
            self.held.clear();
        }
        self.is_over = false;
        // A file that was held or broken off is found again.
        self.cursor = 0;
        if let Some(checks) = &mut self.checks {
            checks.files = None;
        }
        self.not_compared = None;
        // It may have more room by now.
        self.ceiling = None;
        // It may have been closed since, or have other logins.
        lock(&self.tools.runs).login_refused = None;
        lock(&self.tools.routes).forget();
    }

    fn reconcile(&mut self, cx: &mut TransferCx) {
        if self.is_running() {
            self.set_routes(cx);
            self.fill(cx);
        }
    }

    fn tick(&mut self, cx: &mut TransferCx) {
        if !self.is_running() {
            return;
        }
        let ids: Vec<_> = self.lanes.keys().copied().collect();
        for id in ids {
            self.collect(id, cx);
        }
        let recover = self.tools.timings.recover;
        if let Some((most, since)) = &mut self.ceiling
            && cx.now.duration_since(*since) >= recover
        {
            (*most, *since) = (*most + 1, cx.now);
        }
        self.reconcile(cx);
        let patience = self.tools.timings.give_back;
        let is_late = |lane: &LaneView| {
            let since = lane.stuck.since?;
            let is_late = cx.now.duration_since(since) >= patience;
            lane.waiting.clone().filter(|_| is_late)
        };
        let at_work = self.lanes.iter().filter(|(_, lane)| lane.work.is_some());
        let at_work: Vec<_> = at_work.map(|(id, lane)| (*id, is_late(lane))).collect();
        if !at_work.is_empty()
            && at_work.iter().all(|(_, late)| late.is_some())
            && self.is_running()
        {
            if let Some((_, Some(reason))) = at_work.into_iter().next() {
                self.is_over = true;
                cx.ask(HostAction::GiveBackPlace { reason });
            }
            return;
        }
        // One file that isn't there keeps no other waiting.
        for (id, late) in at_work {
            let kind = match late {
                Some(WaitReason::SourceMissing(_)) => ErrorKind::SourceMissing,
                Some(WaitReason::SourceInUse(_)) => ErrorKind::SourceInUse,
                _ => continue,
            };
            self.dismiss(
                id,
                Then::Fail(Error::new(kind, "It stayed so for too long")),
            );
        }
    }

    fn on_event(&mut self, event: WorkerEvent, cx: &mut TransferCx) {
        let id = event.worker;
        let (attempt, body) = match event.message {
            WorkerMessage::Own { attempt, body } => (attempt, body),
            WorkerMessage::Ended { panicked } => {
                self.collect(id, cx);
                self.workers.ended(id);
                if let Some(lane) = self.lanes.remove(&id) {
                    let streams = &mut upload(cx.download).streams;
                    if self.workers.is_open() {
                        streams.retain(|one| one.id != lane.stream);
                    }
                    self.show_sent(cx);
                }
                if panicked {
                    self.give_up(
                        Error::other("Sending this file failed inside Multi Streams"),
                        cx,
                    );
                }
                self.fill(cx);
                return;
            }
        };
        let Ok(said) = body.downcast::<Said>() else {
            unreachable!("only this crate's own messages come here");
        };
        match *said {
            Said::File { file, by, saved } => {
                self.collect(id, cx);
                if let Some(lane) = self.lanes.get_mut(&id) {
                    if file.confirmed > lane.best {
                        (lane.best, lane.stuck.since) = (file.confirmed, None);
                    }
                    if let Some(work) = &mut lane.work
                        && file.partial_name.is_none()
                    {
                        // It has begun again, and must not do so twice.
                        work.start_again = false;
                    }
                }
                self.apply(*file, by.as_ref(), cx);
                if let Some(saved) = saved {
                    self.save(saved, cx);
                }
            }
            Said::FolderIsFree { saved } => {
                if self.is_running() {
                    if let Some(folder) = &mut upload(cx.download).details.progress {
                        folder.is_ours = true;
                    }
                    self.save(saved, cx);
                }
            }
            Said::Sent => self.collect(id, cx),
            Said::Connected { network, greeting } => self.connected(id, network, greeting, cx),
            Said::Unreached {
                network,
                is_crowded,
            } => self.unreached(id, &network, is_crowded, cx),
            Said::Waiting(reason) => {
                self.collect(id, cx);
                let patience = self.tools.timings.give_back;
                if let Some(lane) = self.lanes.get_mut(&id) {
                    lane.stuck.waits(cx.now, patience);
                    lane.waiting = Some(reason);
                    let stream = lane.stream;
                    let is_open = self.workers.is_open();
                    let mut streams = upload(cx.download).streams.iter_mut();
                    if let Some(stream) = streams.find(|one| one.id == stream && is_open) {
                        stream.status = StreamStatus::Retrying;
                    }
                }
                cx.changed();
            }
            Said::Moved => {
                if let Some(lane) = self.lanes.get_mut(&id) {
                    lane.stuck.since = None;
                }
            }
            Said::HasSource => {
                if let Some(lane) = self.lanes.get_mut(&id) {
                    lane.waiting = None;
                    lane.stuck = Stuck::default();
                }
            }
            Said::Over { ending, run } => {
                let work = self.lanes.get(&id).and_then(|lane| lane.work.as_ref());
                if work.is_some_and(|work| work.attempt == attempt) {
                    self.over(id, ending, run, cx);
                }
            }
        }
    }

    fn wake(&mut self, which: &NetworkFilter, reconnect: bool, cx: &mut TransferCx) {
        if !self.is_running() {
            return;
        }
        lock(&self.tools.routes).forget();
        for lane in self.lanes.values() {
            let is_meant = lane.network.as_ref().is_none_or(|n| which.includes(n));
            let is_cut = reconnect && lane.network.is_some();
            if is_meant {
                lane.wanted.send_modify(|wanted| {
                    wanted.wake += 1;
                    wanted.cut += u64::from(is_cut);
                });
            }
        }
        self.reconcile(cx);
    }

    fn system_resumed(&mut self, cx: &mut TransferCx) {
        for lane in self.lanes.values_mut() {
            for at in [&mut lane.stuck.since, &mut lane.stuck.trying] {
                *at = at.map(|_| cx.now);
            }
        }
    }

    fn set_streams(&mut self, _choice: Streams, _cx: &mut TransferCx) -> Result<(), Error> {
        let text = "One file uses one connection. This server can’t take a file in several pieces.";
        Err(Error::new(ErrorKind::InvalidRequest, text))
    }

    fn stop(&mut self, why: Stop, cx: &mut TransferCx) {
        if !self.workers.is_open() {
            return;
        }
        let ids: Vec<_> = self.lanes.keys().copied().collect();
        for id in &ids {
            self.collect(*id, cx);
        }
        self.workers.close();
        self.is_over = true;
        self.saves.clear();
        for id in ids {
            self.dismiss(id, Then::Later);
        }
        for stream in &mut upload(cx.download).streams {
            stream.speed = 0.0;
            stream.status = match why {
                Stop::Finished => StreamStatus::Completed,
                Stop::Paused | Stop::Failed => StreamStatus::Paused,
                Stop::Cancelled => StreamStatus::Cancelled,
            };
        }
        self.show_sent(cx);
        cx.changed();
    }

    fn workers(&self) -> usize {
        self.workers.count()
    }
}

impl UploadTransfer for Uploader {
    fn saved(&mut self, ticket: SaveTicket, result: Result<(), Error>, _cx: &mut TransferCx) {
        if let Some(worker) = self.saves.remove(&ticket) {
            // One that is gone needs no answer.
            let _ = worker.send(result);
        }
    }

    fn answered(&mut self, question: &Question, answer: &Answer, cx: &mut TransferCx) {
        self.is_answered = true;
        let details = &mut upload(cx.download).details;
        if let QuestionKind::FolderTaken { .. } = question.kind {
            match answer {
                Answer::Merge(if_exists) => {
                    details.if_exists = *if_exists;
                    if let Some(folder) = &mut details.progress {
                        folder.is_ours = true;
                    }
                }
                Answer::NewName(name) => {
                    let into = details.folder.clone();
                    rename_folder(&mut self.plan, &into, name);
                    details.name = name.clone();
                    if let Some(folder) = &mut details.progress {
                        folder.is_ours = false;
                    }
                    self.has_folders = false;
                }
                _ => {}
            }
            cx.changed();
            return;
        }
        let Some(index) = question.file else {
            return;
        };
        self.held.remove(&index);
        let mut files = details.files.iter_mut();
        let Some(file) = files.find(|file| file.index == index) else {
            return;
        };
        match (answer, &question.kind) {
            (Answer::KeepBoth, _) => file.if_exists = IfExists::KeepBoth,
            (Answer::Replace, _) => file.if_exists = IfExists::Replace,
            (Answer::NewName(name), _) => {
                file.final_name = name.clone();
                file.if_exists = IfExists::Ask;
            }
            (Answer::Skip, _) => self.decided.push((index, FileState::Skipped)),
            (Answer::StartAgain, _) => drop(self.start_again.insert(index)),
            (Answer::GoOn, QuestionKind::CannotReadBack) => drop(self.by_size.insert(index)),
            (Answer::GoOn, QuestionKind::DamagedLater) => {
                (file.in_place, file.step) = (true, UploadStep::Sending);
            }
            (Answer::LeaveAsIs, QuestionKind::RenameRefused { partial, .. }) => {
                // That is its final name now. It is checked once more, and done.
                file.final_name = partial.clone();
                (file.in_place, file.step) = (true, UploadStep::Checking);
            }
            (Answer::LeaveAsIs, _) => {
                let error = Error::remote_part_changed(&details.address.host);
                self.decided.push((index, FileState::Failed(error)));
            }
            _ => {}
        }
        cx.changed();
    }

    fn use_login(&mut self, login: ServerLogin) {
        self.parts.remotes.use_login(login);
        lock(&self.tools.runs).login_refused = None;
    }

    fn files_at_once_changed(&mut self, _files: FilesAtOnce, cx: &mut TransferCx) {
        self.ceiling = None;
        self.fill(cx);
    }

    fn check_again(&mut self, how: CheckAgain) {
        self.checks = Some(Checks { how, files: None });
    }

    fn retry_failed(&mut self, cx: &mut TransferCx) {
        for file in &mut self.plan.files {
            if matches!(file.state, FileState::Failed(_)) {
                file.state = FileState::Unfinished;
            }
        }
        if let Some(progress) = &mut upload(cx.download).details.progress {
            progress.failed = 0;
        }
        self.cursor = 0;
        cx.changed();
    }
}
