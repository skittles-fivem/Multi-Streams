//! A pretend HTTP engine, for the manager's tests. Built only with the feature `fakes`.
//!
//! It opens no connection. Its files are made up, but written to the real partial file by a real
//! thread, so runs, late messages and published files are as with the real one.

use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use multi_streams_fsio::PartialFile;
use multi_streams_types::engine::LinkRequest;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::{NetworkId, StreamId};
use multi_streams_types::state::{
    self, AttemptKind, BlockStatus, Claim, NetworkStatus, Probe, Stream, StreamStatus, Streams,
};
use multi_streams_types::transfer::{
    AttemptId, HostAction, NetworkFilter, Run, Stop, Transfer, TransferCx, Worker, WorkerEvent,
    WorkerMessage, Workers,
};

use crate::{Http, HttpJob, HttpTransfer, NewLink, SameFile, SameFileRequest};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The byte every pretend file has at `offset`.
pub fn byte_at(offset: u64) -> u8 {
    (offset ^ (offset >> 8) ^ (offset >> 16)) as u8
}

/// What a pretend file holds in `size` bytes from `offset` on.
pub fn content(offset: u64, size: u64) -> Vec<u8> {
    (offset..offset + size).map(byte_at).collect()
}

/// A pretend engine. Clones are the same one.
///
/// Links it wasn't told about give a 404. Every download goes through whole, a block at a time over
/// its first network that is on, until [`Self::hold`] or [`Self::fail_next`] says otherwise. It
/// doesn't look at which networks are there: the manager marks those that aren't.
#[derive(Clone, Default)]
pub struct FakeHttp(Arc<Mutex<Script>>);

struct Script {
    probes: BTreeMap<String, Result<Probe, Error>>,
    same_file: SameFile,
    /// How many more blocks may be written; `None` for no end.
    blocks_left: Option<u64>,
    /// Asked for once each, in place of fetching a block.
    failures: Vec<HostAction>,
    said: Vec<String>,
    /// The links looked at, with whether a sign-in came along.
    looked_at: Vec<(String, bool)>,
    /// Looks at links never end.
    stalls: bool,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            probes: BTreeMap::new(),
            same_file: SameFile::Same,
            blocks_left: None,
            failures: Vec::new(),
            said: Vec::new(),
            looked_at: Vec::new(),
            stalls: false,
        }
    }
}

impl FakeHttp {
    pub fn set_probe(&self, url: &str, found: Result<Probe, Error>) {
        lock(&self.0).probes.insert(url.to_owned(), found);
    }

    pub fn set_same_file(&self, same: SameFile) {
        lock(&self.0).same_file = same;
    }

    /// Lets only this many more blocks through, all downloads together. A download notices more on
    /// its next tick.
    pub fn hold(&self, blocks_left: Option<u64>) {
        lock(&self.0).blocks_left = blocks_left;
    }

    /// Has the next block asked for not be fetched, and this asked of the manager instead.
    pub fn fail_next(&self, action: HostAction) {
        lock(&self.0).failures.push(action);
    }

    /// Which calls the transfers had since the last time, but for those that repeat by themselves:
    /// "reset", "stop Paused", "streams Auto", "wake", "resumed", "link", "file".
    pub fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.0).said)
    }

    /// Which links were looked at since the last time, and whether each came with a sign-in.
    pub fn take_looks(&self) -> Vec<(String, bool)> {
        std::mem::take(&mut lock(&self.0).looked_at)
    }

    /// Has no look at a link that begins from now on ever come to an end.
    pub fn stall_looks(&self, on: bool) {
        lock(&self.0).stalls = on;
    }

    fn say(&self, call: impl Into<String>) {
        lock(&self.0).said.push(call.into());
    }
}

impl Http for FakeHttp {
    fn probe(&self, link: LinkRequest) -> BoxFuture<'static, Result<Probe, Error>> {
        let mut script = lock(&self.0);
        let look = (link.url.clone(), link.browser.is_some());
        script.looked_at.push(look);
        let found = script.probes.get(&link.url).cloned();
        if script.stalls {
            return Box::pin(std::future::pending());
        }
        drop(script);
        let found = found.unwrap_or_else(|| Err(Error::http_status(404)));
        Box::pin(std::future::ready(found))
    }

    fn same_file(&self, request: SameFileRequest) -> BoxFuture<'static, SameFile> {
        self.say(format!("same_file over {}", request.network));
        Box::pin(std::future::ready(lock(&self.0).same_file.clone()))
    }

    fn transfer(&self, job: HttpJob) -> Box<dyn HttpTransfer> {
        Box::new(FakeTransfer {
            engine: self.clone(),
            file: Some(job.file),
            workers: Workers::default(),
            line: None,
            fetching: None,
            next_attempt: 0,
            next_stream: 0,
        })
    }
}

struct FakeTransfer {
    engine: FakeHttp,
    /// Let go of as a run ends.
    file: Option<Arc<PartialFile>>,
    workers: Workers,
    /// To the one worker there is. Dropping it stops the worker.
    line: Option<Sender<Order>>,
    fetching: Option<Fetch>,
    next_attempt: u64,
    next_stream: u32,
}

/// What the worker is to write.
struct Order {
    attempt: AttemptId,
    offset: u64,
    size: u64,
}

/// What it says once that is on the disk, or isn't.
struct Written(Result<u64, Error>);

struct Fetch {
    attempt: AttemptId,
    block: usize,
    network: NetworkId,
    stream: StreamId,
}

fn work(worker: Worker, file: Arc<PartialFile>, orders: Receiver<Order>) {
    // The worker's end of the line is dropped last, once the file is let go of.
    let worker = worker;
    let file = file;
    for order in orders {
        let written = file.write_at(order.offset, &content(order.offset, order.size));
        worker.send(order.attempt, Written(written.map(|()| order.size)));
    }
}

impl FakeTransfer {
    /// Gives the worker its next block, if there is one, a network for it, and leave to go on.
    fn fetch(&mut self, cx: &mut TransferCx) {
        let state::Transfer::Http(http) = &mut cx.download.transfer else {
            return;
        };
        if !self.workers.is_open() || self.fetching.is_some() {
            return;
        }
        let networks = &cx.download.info.networks;
        let on = networks.iter().find(|n| n.status == NetworkStatus::On);
        let block = http.blocks.iter_mut().find(|block| !block.is_done());
        let (Some(network), Some(block)) = (on, block) else {
            return;
        };
        let network = network.id.clone();
        {
            let mut script = lock(&self.engine.0);
            if !script.failures.is_empty() {
                let action = script.failures.remove(0);
                cx.outbox.actions.push(action);
                return;
            }
            match &mut script.blocks_left {
                Some(0) => return,
                Some(left) => *left -= 1,
                None => {}
            }
        }
        if self.line.is_none() {
            let (Some(worker), Some(file)) = (self.workers.start(), self.file.clone()) else {
                return;
            };
            let (line, orders) = channel();
            std::thread::spawn(move || work(worker, file, orders));
            self.line = Some(line);
        }
        let attempt = AttemptId(self.next_attempt);
        self.next_attempt += 1;
        let stream = StreamId(self.next_stream);
        self.next_stream += 1;
        block.status = BlockStatus::Downloading;
        block.network = Some(network.clone());
        let mut shown = Stream::new(stream, network.clone());
        shown.status = StreamStatus::Downloading(Claim {
            block: block.index,
            kind: AttemptKind::Primary,
        });
        http.streams = vec![shown];
        http.details.peak_streams = 1;
        let order = Order {
            attempt,
            offset: block.range.first() + block.downloaded(),
            size: block.size().unwrap_or(0) - block.downloaded(),
        };
        self.fetching = Some(Fetch {
            attempt,
            block: block.index,
            network,
            stream,
        });
        if let Some(line) = &self.line {
            // It can only be gone if it panicked, which its last message says.
            let _ = line.send(order);
        }
    }

    /// The disk has it: credits everything it counts for in one step.
    fn credit(&mut self, attempt: AttemptId, bytes: u64, cx: &mut TransferCx) {
        // Late, after a stop too, still counts: what is on the disk is there.
        let Some(fetch) = self.fetching.take_if(|fetch| fetch.attempt == attempt) else {
            return;
        };
        let state::Transfer::Http(http) = &mut cx.download.transfer else {
            return;
        };
        let block = &mut http.blocks[fetch.block];
        block.progress.credit(&fetch.network, bytes);
        block.status = BlockStatus::Completed;
        block.network = Some(fetch.network.clone());
        for stream in &mut http.streams {
            if stream.id == fetch.stream {
                stream.bytes_downloaded += bytes;
                if stream.claim().is_some() {
                    stream.status = StreamStatus::Pending;
                }
            }
        }
        let info = &mut cx.download.info;
        info.bytes_downloaded += bytes;
        for network in &mut info.networks {
            if network.id == fetch.network {
                network.bytes_downloaded += bytes;
            }
        }
        cx.arrived(fetch.stream, &fetch.network, bytes);
        cx.changed();
    }
}

impl Transfer for FakeTransfer {
    fn reset(&mut self, run: Run) {
        self.engine.say("reset");
        self.workers.reset(run);
        self.fetching = None;
    }

    fn reconcile(&mut self, cx: &mut TransferCx) {
        self.fetch(cx);
    }

    fn tick(&mut self, cx: &mut TransferCx) {
        self.fetch(cx);
    }

    fn on_event(&mut self, event: WorkerEvent, cx: &mut TransferCx) {
        match event.message {
            WorkerMessage::Own { attempt, body } => match body.downcast::<Written>().map(|w| w.0) {
                Ok(Ok(bytes)) => {
                    self.credit(attempt, bytes, cx);
                    self.fetch(cx);
                }
                Ok(Err(error)) => cx.ask(HostAction::FailDownload {
                    error,
                    discard: false,
                }),
                Err(_) => unreachable!("only this crate's own messages come here"),
            },
            WorkerMessage::Ended { panicked } => {
                self.workers.ended(event.worker);
                self.line = None;
                if panicked {
                    cx.ask(HostAction::FailDownload {
                        error: Error::other("The pretend worker panicked"),
                        discard: false,
                    });
                }
            }
        }
    }

    fn wake(&mut self, _which: &NetworkFilter, reconnect: bool, cx: &mut TransferCx) {
        self.engine
            .say(if reconnect { "reconnect" } else { "wake" });
        self.fetch(cx);
    }

    fn system_resumed(&mut self, _cx: &mut TransferCx) {
        self.engine.say("resumed");
    }

    fn set_streams(&mut self, choice: Streams, cx: &mut TransferCx) -> Result<(), Error> {
        self.engine.say(format!("streams {choice:?}"));
        let state::Transfer::Http(http) = &cx.download.transfer else {
            return Err(Error::other("Not a web download"));
        };
        if http.details.streams_per_network.is_none() {
            return Err(Error::new(
                ErrorKind::InvalidRequest,
                "This download can’t be split.",
            ));
        }
        Ok(())
    }

    fn stop(&mut self, why: Stop, cx: &mut TransferCx) {
        if !self.workers.is_open() {
            return;
        }
        self.engine.say(format!("stop {why:?}"));
        self.workers.close();
        self.line = None;
        self.file = None;
        if let state::Transfer::Http(http) = &mut cx.download.transfer {
            for block in &mut http.blocks {
                if !block.is_done() {
                    block.status = BlockStatus::Pending;
                }
            }
            for stream in &mut http.streams {
                stream.status = match why {
                    Stop::Finished => StreamStatus::Completed,
                    Stop::Paused | Stop::Failed => StreamStatus::Paused,
                    Stop::Cancelled => StreamStatus::Cancelled,
                };
            }
        }
        cx.changed();
    }

    fn workers(&self) -> usize {
        self.workers.count()
    }
}

impl HttpTransfer for FakeTransfer {
    fn use_file(&mut self, file: Arc<PartialFile>) {
        self.engine.say("file");
        self.file = Some(file);
    }

    fn link_refreshed(&mut self, _refused: &str, _fresh: Option<NewLink>, cx: &mut TransferCx) {
        self.engine.say("link");
        self.fetch(cx);
    }

    fn use_link(&mut self, _link: NewLink) {
        self.engine.say("link");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_fsio::names::SafeFileName;
    use multi_streams_testkit::folder::TestFolder;
    use multi_streams_types::fakes::download;
    use multi_streams_types::state::{Download, DownloadNetwork, FileValidators};
    use multi_streams_types::transfer::{EventSink, Outbox, RunId};
    use std::time::{Duration, Instant};

    struct ToChannel(Sender<WorkerEvent>);

    impl EventSink for ToChannel {
        fn send(&self, event: WorkerEvent) {
            let _ = self.0.send(event);
        }
    }

    /// As little of a manager as the contract needs.
    struct Manager {
        download: Download,
        transfer: Box<dyn HttpTransfer>,
        outbox: Outbox,
        events: Receiver<WorkerEvent>,
        sink: Arc<ToChannel>,
    }

    impl Manager {
        fn call<T>(&mut self, call: impl FnOnce(&mut dyn HttpTransfer, &mut TransferCx) -> T) -> T {
            let mut cx = TransferCx {
                download: &mut self.download,
                now: Instant::now(),
                wall: 0,
                present: None,
                outbox: &mut self.outbox,
            };
            call(&mut *self.transfer, &mut cx)
        }

        fn begin(&mut self, run: u64) {
            self.transfer.reset(Run {
                download: self.download.id(),
                id: RunId(run),
                events: self.sink.clone(),
            });
            self.call(|transfer, cx| transfer.reconcile(cx));
        }

        fn next(&mut self) {
            let event = self.events.recv_timeout(Duration::from_secs(10)).unwrap();
            self.call(|transfer, cx| transfer.on_event(event, cx));
        }

        fn wind_down(&mut self, why: Stop) {
            self.call(|transfer, cx| transfer.stop(why, cx));
            while self.transfer.workers() > 0 {
                self.next();
            }
        }

        fn done(&self) -> usize {
            let state::Transfer::Http(http) = &self.download.transfer else {
                panic!("not HTTP");
            };
            // As the contract has it: every count adds up at all times.
            let blocks: u64 = http.blocks.iter().map(|block| block.downloaded()).sum();
            assert_eq!(self.download.info.bytes_downloaded, blocks);
            assert_eq!(self.download.info.networks[0].bytes_downloaded, blocks);
            http.blocks.iter().filter(|block| block.is_done()).count()
        }
    }

    #[test]
    fn a_pretend_download_pauses_resumes_and_ends_with_the_whole_file() {
        let folder = TestFolder::new();
        let name = SafeFileName::new("file.bin");
        let file = Arc::new(PartialFile::reserve(folder.path(), &name).unwrap());
        let http = FakeHttp::default();
        http.hold(Some(3));
        let (sender, events) = channel();
        let mut download = download(1, 0);
        let network = multi_streams_net::fakes::network("Wi-Fi", 1);
        download.info.networks = vec![DownloadNetwork::new(&network, true)];
        let transfer = http.transfer(HttpJob {
            url: download.info.url.clone(),
            validators: FileValidators::default(),
            browser: None,
            streams: Streams::Auto,
            file: file.clone(),
        });
        let mut manager = Manager {
            download,
            transfer,
            outbox: Outbox::default(),
            events,
            sink: Arc::new(ToChannel(sender)),
        };

        manager.begin(1);
        assert_eq!(manager.transfer.workers(), 1);
        for _ in 0..2 {
            manager.next();
        }
        assert_eq!(manager.done(), 2);
        // The third is on its way: what the disk takes after the stop counts too.
        manager.wind_down(Stop::Paused);
        assert_eq!(manager.done(), 3);
        // Nobody but the manager holds the file once a run is over.
        assert_eq!(Arc::strong_count(&file), 1);

        http.hold(None);
        manager.transfer.use_file(file.clone());
        manager.begin(2);
        while manager.done() < 10 {
            manager.next();
        }
        manager.wind_down(Stop::Finished);
        let arrived: u64 = manager.outbox.arrived.iter().map(|a| a.bytes).sum();
        assert_eq!(arrived, 10_000_000);
        let path = file.publish(Some(10_000_000), |_| Ok(())).unwrap();
        assert!(std::fs::read(path).unwrap() == content(0, 10_000_000));
        assert_eq!(
            http.take_calls(),
            ["reset", "stop Paused", "file", "reset", "stop Finished"]
        );
    }
}
