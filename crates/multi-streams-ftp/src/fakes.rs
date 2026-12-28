//! A pretend FTP engine, for the manager's tests. Built only with the feature `fakes`.
//!
//! It opens no connection: its server is multi-streams-transfer's [`FakeServer`], in memory. The files are
//! real ones, read by a real thread, so runs, late messages and records are as with the real one.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use multi_streams_fsio::UploadSource;
use multi_streams_transfer::fakes::FakeServer;
use multi_streams_transfer::remote::{RemoteSession, Remotes, Removable};
use multi_streams_transfer::upload::{UploadJob, UploadTransfer};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::{NetworkId, StreamId};
use multi_streams_types::protocol::Direction;
use multi_streams_types::remote::{
    FilesAtOnce, Listing, RemotePath, ResumeSupport, ServerLogin, ServerTest,
};
use multi_streams_types::state::{
    self, AttemptKind, Claim, NetworkStatus, Stream, StreamStatus, Streams,
};
use multi_streams_types::transfer::{
    AttemptId, HostAction, NetworkFilter, Run, SaveTicket, Stop, Transfer, TransferCx, Worker,
    WorkerEvent, WorkerMessage, Workers,
};
use multi_streams_types::upload::{
    Answer, CheckAgain, Checked, FileState, FileUpload, IfExists, MARK_STEP, Question, QuestionId,
    QuestionKind, SourceFile, UploadDetails, UploadPlan, UploadStep,
};

use crate::{Ftp, Reached, ServerCall};

/// How much of a file goes at a time.
pub const PIECE: u64 = 1_000_000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A pretend engine. Clones are the same one.
///
/// Every upload goes through whole, a file and a [`PIECE`] at a time over its first network that is
/// on, until [`Self::hold`] or [`Self::fail_next`] says otherwise. As the real one it saves the mark
/// first, asks when a name is taken, and leaves the source alone.
#[derive(Clone, Default)]
pub struct FakeFtp {
    /// What it sends to, and lists.
    pub server: FakeServer,
    script: Arc<Mutex<Script>>,
}

#[derive(Default)]
struct Script {
    /// How many more pieces may go; `None` for no end.
    pieces_left: Option<u64>,
    /// Asked for once each, in place of sending a piece.
    failures: Vec<HostAction>,
    said: Vec<String>,
}

impl FakeFtp {
    /// Lets only this many more pieces through, all uploads together. An upload notices more on its
    /// next tick.
    pub fn hold(&self, pieces_left: Option<u64>) {
        lock(&self.script).pieces_left = pieces_left;
    }

    /// Has the next piece not be sent, and this asked of the manager instead.
    pub fn fail_next(&self, action: HostAction) {
        lock(&self.script).failures.push(action);
    }

    /// Which calls the transfers had since the last time, but for those that repeat by themselves:
    /// "reset", "stop Paused", "saved", "not saved", "answer KeepBoth", "login", "check", "retry",
    /// "files 3", "wake", "reconnect", "resumed".
    pub fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.script).said)
    }

    fn say(&self, call: impl Into<String>) {
        lock(&self.script).said.push(call.into());
    }

    /// A session, and the network it goes over.
    async fn session(self, call: ServerCall) -> Result<(NetworkId, Box<dyn RemoteSession>), Error> {
        self.server.use_login(call.login);
        let mut failed = Error::new(ErrorKind::NoRoute, "No network to reach the server over");
        for network in call.networks {
            match self.server.open(&network, Instant::now()).await {
                Ok(session) => return Ok((network, session)),
                Err(error) => failed = error.into_error(),
            }
            if failed.kind() == ErrorKind::LoginRefused {
                break;
            }
        }
        Err(failed)
    }
}

impl Ftp for FakeFtp {
    fn reach(&self, call: ServerCall) -> BoxFuture<'static, Result<Reached, Error>> {
        let session = self.clone().session(call);
        Box::pin(async move {
            let (network, session) = session.await?;
            Ok(Reached {
                network,
                greeting: session.greeting().clone(),
            })
        })
    }

    fn list(
        &self,
        call: ServerCall,
        folder: RemotePath,
    ) -> BoxFuture<'static, Result<Listing, Error>> {
        let session = self.clone().session(call);
        Box::pin(async move {
            let (_, mut session) = session.await?;
            let listed = session.list(&folder).await;
            listed.map_err(|error| error.into_error())
        })
    }

    fn make_folder(
        &self,
        call: ServerCall,
        folder: RemotePath,
    ) -> BoxFuture<'static, Result<(), Error>> {
        let session = self.clone().session(call);
        Box::pin(async move {
            let (_, mut session) = session.await?;
            let mut missing = vec![folder];
            while let Some(above) = missing.last().and_then(RemotePath::parent) {
                let there = session.stat(&above).await;
                if there.map_err(|error| error.into_error())?.is_some() {
                    break;
                }
                missing.push(above);
            }
            for folder in missing.iter().rev() {
                let made = session.make(folder).await;
                made.map_err(|error| error.into_error())?;
            }
            Ok(())
        })
    }

    fn test(
        &self,
        call: ServerCall,
        write: Option<RemotePath>,
    ) -> BoxFuture<'static, Result<ServerTest, Error>> {
        let is_open = call.login.password.is_none();
        let session = self.clone().session(call);
        Box::pin(async move {
            let (network, session) = session.await?;
            Ok(ServerTest {
                greeting: session.greeting().clone(),
                is_encrypted: false,
                is_open,
                resume: match write {
                    Some(_) => ResumeSupport::Proven,
                    None => ResumeSupport::Unknown,
                },
                network,
            })
        })
    }

    fn remove_partial(
        &self,
        call: ServerCall,
        file: FileUpload,
    ) -> BoxFuture<'static, Result<bool, Error>> {
        let session = self.clone().session(call);
        Box::pin(async move {
            let Some(partial) = file.partial_path().filter(|_| !file.in_place) else {
                return Ok(false);
            };
            let (_, mut session) = session.await?;
            let removed = async {
                let there = session.stat(&partial).await?;
                if there.is_none_or(|there| there.size > file.sent_mark) {
                    return Ok(there.is_none());
                }
                session.remove(&Removable::Partial(partial)).await?;
                Ok(true)
            };
            let removed: Result<_, multi_streams_transfer::session::SessionError> = removed.await;
            removed.map_err(|error| error.into_error())
        })
    }

    fn upload(&self, job: UploadJob) -> Box<dyn UploadTransfer> {
        self.server.use_login(job.login);
        Box::new(FakeUpload {
            ftp: self.clone(),
            plan: UploadPlan::clone(&job.plan),
            workers: Workers::default(),
            line: None,
            sending: None,
            saving: None,
            has_ended: false,
            checks: None,
            next: 0,
        })
    }
}

struct FakeUpload {
    ftp: FakeFtp,
    plan: UploadPlan,
    workers: Workers,
    /// To the one worker there is. Dropping it stops the worker.
    line: Option<Sender<Order>>,
    sending: Option<Sending>,
    /// The mark was raised, and isn't on the disk yet.
    saving: Option<SaveTicket>,
    has_ended: bool,
    checks: Option<CheckAgain>,
    /// For attempts, streams, tickets and questions alike.
    next: u32,
}

/// What the worker is to send.
struct Order {
    attempt: AttemptId,
    source: SourceFile,
    to: RemotePath,
    offset: u64,
    size: u64,
}

struct Sent(Result<u64, Error>);

struct Sending {
    attempt: AttemptId,
    file: u32,
    network: NetworkId,
    stream: StreamId,
}

fn work(worker: Worker, server: FakeServer, orders: Receiver<Order>) {
    // The worker's end of the line is dropped last, once the file is closed.
    let worker = worker;
    for order in orders {
        let sent = || -> Result<u64, Error> {
            let file = UploadSource::open(&order.source.path)?;
            let mut data = vec![0; order.size as usize];
            let read = file.read_at(order.offset, &mut data)?;
            if read < data.len() || *file.info() != order.source {
                return Err(Error::new(ErrorKind::SourceChanged, "The source changed"));
            }
            server.write_at(&order.to, order.offset, &data);
            Ok(order.size)
        };
        worker.send(order.attempt, Sent(sent()));
    }
}

fn upload_of<'a>(cx: &'a mut TransferCx) -> Option<&'a mut state::UploadTransfer> {
    match &mut cx.download.transfer {
        state::Transfer::Upload(upload) => Some(upload),
        _ => None,
    }
}

impl FakeUpload {
    fn number(&mut self) -> u32 {
        self.next += 1;
        self.next
    }

    /// Goes on with whatever comes next, until something is under way or it is over.
    fn go(&mut self, cx: &mut TransferCx) {
        while self.workers.is_open()
            && self.sending.is_none()
            && self.saving.is_none()
            && !self.has_ended
        {
            if !self.step(cx) {
                return;
            }
        }
    }

    /// Whether there may be more to do at once.
    fn step(&mut self, cx: &mut TransferCx) -> bool {
        let on = cx.download.info.networks.iter();
        let network = on.clone().find(|n| n.status == NetworkStatus::On);
        let Some(network) = network.map(|network| network.id.clone()) else {
            return false;
        };
        let failure = {
            let mut script = lock(&self.ftp.script);
            (!script.failures.is_empty()).then(|| script.failures.remove(0))
        };
        if let Some(action) = failure {
            cx.ask(action);
            return false;
        }
        if let Some(how) = self.checks.take() {
            self.check(how, cx);
        }
        let Some(upload) = upload_of(cx) else {
            return false;
        };
        let details = &mut upload.details;
        let running = details
            .files
            .iter()
            .position(|f| f.step != UploadStep::Done);
        let Some(at) = running.or_else(|| begin_next(&self.plan, details)) else {
            self.has_ended = true;
            cx.ask(HostAction::AllEnded);
            return false;
        };
        let file = &mut details.files[at];
        if file.partial_name.is_none() && !self.name(at, cx) {
            return false;
        }
        if self.has_ended {
            return false;
        }
        let Some(upload) = upload_of(cx) else {
            return false;
        };
        let Some(file) = upload.details.files.get_mut(at) else {
            // It was skipped.
            return true;
        };
        if file.step == UploadStep::Done {
            return true;
        }
        if file.confirmed == file.source.size {
            self.finish(at, cx);
            return true;
        }
        if file.confirmed == file.sent_mark {
            file.sent_mark = (file.sent_mark + MARK_STEP).min(file.source.size);
            let ticket = SaveTicket(self.number().into());
            self.saving = Some(ticket);
            cx.ask(HostAction::Save { ticket });
            return false;
        }
        match &mut lock(&self.ftp.script).pieces_left {
            Some(0) => return false,
            Some(left) => *left -= 1,
            None => {}
        }
        self.send(at, network, cx);
        false
    }

    /// Finds a name for a file's end, or asks. Whether it can go on.
    fn name(&mut self, at: usize, cx: &mut TransferCx) -> bool {
        let number = self.number();
        let Some(upload) = upload_of(cx) else {
            return false;
        };
        let file = &mut upload.details.files[at];
        if self.ftp.server.has(&file.final_path()) {
            match file.if_exists {
                IfExists::Ask => {
                    let kind = QuestionKind::NameTaken {
                        name: file.final_name.clone(),
                        is_folder: false,
                        size: self
                            .ftp
                            .server
                            .file(&file.final_path())
                            .map(|f| f.len() as u64),
                        modified: None,
                    };
                    let question = Question {
                        id: QuestionId(number.into()),
                        file: Some(file.index),
                        kind,
                    };
                    cx.ask(HostAction::Ask { question });
                    return false;
                }
                IfExists::KeepBoth => {
                    let names = (1..).map(|number| file.final_name.numbered(number));
                    let free = |name: &multi_streams_types::remote::RemoteName| {
                        !self.ftp.server.has(&file.folder.join(name.clone()))
                    };
                    if let Some(name) = names.into_iter().find(free) {
                        file.final_name = name;
                    }
                }
                IfExists::Replace => {}
                IfExists::Skip => {
                    self.end(at, FileState::Skipped, cx);
                    return true;
                }
            }
        }
        file.partial_name = file.final_name.partial(&format!("fake{:04}", file.index));
        true
    }

    fn send(&mut self, at: usize, network: NetworkId, cx: &mut TransferCx) {
        let (attempt, stream) = (self.number(), self.number());
        let (attempt, stream) = (AttemptId(attempt.into()), StreamId(stream));
        let Some(upload) = upload_of(cx) else {
            return;
        };
        let file = &upload.details.files[at];
        let Some(to) = file.partial_path() else {
            return;
        };
        if self.line.is_none() {
            let Some(worker) = self.workers.start() else {
                return;
            };
            let (line, orders) = channel();
            let server = self.ftp.server.clone();
            std::thread::spawn(move || work(worker, server, orders));
            self.line = Some(line);
        }
        let order = Order {
            attempt,
            source: file.source.clone(),
            to,
            offset: file.confirmed,
            size: PIECE.min(file.sent_mark - file.confirmed),
        };
        let mut shown = Stream::new(stream, network.clone());
        shown.status = StreamStatus::Downloading(Claim {
            block: file.index as usize,
            kind: AttemptKind::Primary,
        });
        self.sending = Some(Sending {
            attempt,
            file: file.index,
            network,
            stream,
        });
        upload.streams = vec![shown];
        if let Some(line) = &self.line {
            // It can only be gone if it panicked, which its last message says.
            let _ = line.send(order);
        }
    }

    /// The server has it: credits everything it counts for in one step. Late, after a stop too, it
    /// still counts: what is there is there.
    fn credit(&mut self, attempt: AttemptId, bytes: u64, cx: &mut TransferCx) {
        let Some(sending) = self.sending.take_if(|sending| sending.attempt == attempt) else {
            return;
        };
        let Some(upload) = upload_of(cx) else {
            return;
        };
        let mut files = upload.details.files.iter_mut();
        if let Some(file) = files.find(|file| file.index == sending.file) {
            file.confirmed += bytes;
            file.compared_to = file.confirmed;
        }
        for stream in &mut upload.streams {
            stream.bytes_downloaded += bytes;
            if stream.claim().is_some() {
                stream.status = StreamStatus::Pending;
            }
        }
        let info = &mut cx.download.info;
        info.bytes_downloaded += bytes;
        let networks = info.networks.iter_mut();
        for network in networks.filter(|network| network.id == sending.network) {
            network.bytes_downloaded += bytes;
        }
        cx.arrived(sending.stream, &sending.network, bytes);
        cx.changed();
    }

    /// Gives a whole file its name.
    fn finish(&mut self, at: usize, cx: &mut TransferCx) {
        let Some(upload) = upload_of(cx) else {
            return;
        };
        let file = &mut upload.details.files[at];
        if let Some(partial) = file.partial_path() {
            // An empty one was never written to.
            let data = self.ftp.server.take(&partial).unwrap_or_default();
            self.ftp.server.put(&file.final_path(), data);
        }
        let result = file.result_with(Checked::ResumePoints);
        file.step = UploadStep::Done;
        file.result = Some(result);
        let name = file.final_name.clone();
        self.end(at, FileState::Done { name, result }, cx);
    }

    /// A file is over: it goes from the running ones to the plan. A single one stays.
    fn end(&mut self, at: usize, state: FileState, cx: &mut TransferCx) {
        let Some(upload) = upload_of(cx) else {
            return;
        };
        let details = &mut upload.details;
        let (index, size) = (details.files[at].index, details.files[at].source.size);
        let is_skipped = state == FileState::Skipped;
        if let Some(progress) = &mut details.progress {
            details.files.remove(at);
            if is_skipped {
                progress.skipped += 1;
            } else {
                progress.done += 1;
                progress.done_bytes += size;
            }
        }
        let is_single = details.progress.is_none();
        self.plan.files[index as usize].state = state.clone();
        if is_skipped {
            cx.download.info.total_bytes -= size;
            self.has_ended = is_single;
        }
        cx.ask(HostAction::FileEnded { index, state });
        if self.has_ended {
            cx.ask(HostAction::AllEnded);
        }
        cx.changed();
    }

    fn check(&mut self, how: CheckAgain, cx: &mut TransferCx) {
        let Some(upload) = upload_of(cx) else {
            return;
        };
        if let Some(progress) = &mut upload.details.progress {
            progress.unsettled = 0;
        }
        for file in &mut upload.details.files {
            if how.server_restarted {
                file.old_writer = None;
            }
            if let Some(result) = file.result {
                let checked = match how.whole {
                    true => Checked::WholeFile,
                    false => result.checked,
                };
                file.result = Some(file.result_with(checked));
            }
        }
        cx.changed();
    }
}

/// Takes up the next file of the plan. Its place among the running ones.
fn begin_next(plan: &UploadPlan, details: &mut UploadDetails) -> Option<usize> {
    // A single file has been there from the start.
    details.progress.as_ref()?;
    let mut waiting = plan.files.iter().enumerate();
    let (index, file) = waiting.find(|(_, file)| file.state == FileState::Unfinished)?;
    details.files.push(FileUpload::new(
        index as u32,
        file.source.clone(),
        file.folder.clone(),
        file.name.clone(),
        details.if_exists,
    ));
    Some(details.files.len() - 1)
}

impl Transfer for FakeUpload {
    fn direction(&self) -> Direction {
        Direction::Upload
    }

    fn reset(&mut self, run: Run) {
        self.ftp.say("reset");
        self.workers.reset(run);
        (self.sending, self.saving, self.has_ended) = (None, None, false);
    }

    fn reconcile(&mut self, cx: &mut TransferCx) {
        self.go(cx);
    }

    fn tick(&mut self, cx: &mut TransferCx) {
        self.go(cx);
    }

    fn on_event(&mut self, event: WorkerEvent, cx: &mut TransferCx) {
        let fail = |error, cx: &mut TransferCx| {
            cx.ask(HostAction::FailDownload {
                error,
                discard: false,
            });
        };
        match event.message {
            WorkerMessage::Own { attempt, body } => match body.downcast::<Sent>().map(|s| s.0) {
                Ok(Ok(bytes)) => {
                    self.credit(attempt, bytes, cx);
                    self.go(cx);
                }
                Ok(Err(error)) => fail(error, cx),
                Err(_) => unreachable!("only this crate's own messages come here"),
            },
            WorkerMessage::Ended { panicked } => {
                self.workers.ended(event.worker);
                self.line = None;
                if panicked {
                    fail(Error::other("The pretend worker panicked"), cx);
                }
            }
        }
    }

    fn wake(&mut self, _which: &NetworkFilter, reconnect: bool, cx: &mut TransferCx) {
        self.ftp.say(if reconnect { "reconnect" } else { "wake" });
        self.go(cx);
    }

    fn system_resumed(&mut self, _cx: &mut TransferCx) {
        self.ftp.say("resumed");
    }

    fn set_streams(&mut self, _choice: Streams, _cx: &mut TransferCx) -> Result<(), Error> {
        let text = "One file uses one connection.";
        Err(Error::new(ErrorKind::InvalidRequest, text))
    }

    fn stop(&mut self, why: Stop, cx: &mut TransferCx) {
        if !self.workers.is_open() {
            return;
        }
        self.ftp.say(format!("stop {why:?}"));
        self.workers.close();
        (self.line, self.saving) = (None, None);
        cx.download.info.bytes_sent = 0;
        for network in &mut cx.download.info.networks {
            network.bytes_sent = 0;
        }
        if let Some(upload) = upload_of(cx) {
            for stream in &mut upload.streams {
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

impl UploadTransfer for FakeUpload {
    fn saved(&mut self, ticket: SaveTicket, result: Result<(), Error>, cx: &mut TransferCx) {
        if self.saving.take_if(|saving| *saving == ticket).is_none() {
            return;
        }
        match result {
            Ok(()) => {
                self.ftp.say("saved");
                self.go(cx);
            }
            Err(error) => {
                self.ftp.say("not saved");
                cx.ask(HostAction::FailDownload {
                    error,
                    discard: false,
                });
            }
        }
    }

    fn answered(&mut self, question: &Question, answer: &Answer, cx: &mut TransferCx) {
        self.ftp.say(format!("answer {:?}", answer.choice()));
        let Some(upload) = upload_of(cx) else {
            return;
        };
        let mut files = upload.details.files.iter_mut();
        let Some(file) = files.find(|file| Some(file.index) == question.file) else {
            return;
        };
        match answer {
            Answer::KeepBoth => file.if_exists = IfExists::KeepBoth,
            Answer::Replace => file.if_exists = IfExists::Replace,
            Answer::Skip => file.if_exists = IfExists::Skip,
            Answer::NewName(name) => file.final_name = name.clone(),
            Answer::StartAgain => {
                let mut lost = std::mem::take(&mut file.confirmed);
                (file.compared_to, file.sent_mark, file.partial_name) = (0, 0, None);
                file.resume_points.clear();
                let info = &mut cx.download.info;
                info.bytes_downloaded -= lost;
                for network in &mut info.networks {
                    let its = network.bytes_downloaded.min(lost);
                    network.bytes_downloaded -= its;
                    lost -= its;
                }
            }
            Answer::LogIn { .. } | Answer::Merge(_) | Answer::GoOn | Answer::LeaveAsIs => {}
        }
        cx.changed();
    }

    fn use_login(&mut self, login: ServerLogin) {
        self.ftp.say("login");
        self.ftp.server.use_login(login);
    }

    fn files_at_once_changed(&mut self, files: FilesAtOnce, _cx: &mut TransferCx) {
        self.ftp.say(format!("files {}", files.count()));
    }

    fn check_again(&mut self, how: CheckAgain) {
        self.ftp.say("check");
        self.checks = Some(how);
    }

    fn retry_failed(&mut self, cx: &mut TransferCx) {
        self.ftp.say("retry");
        for file in &mut self.plan.files {
            if matches!(file.state, FileState::Failed(_)) {
                file.state = FileState::Unfinished;
            }
        }
        let progress = upload_of(cx).and_then(|upload| upload.details.progress.as_mut());
        if let Some(progress) = progress {
            progress.failed = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::folder::TestFolder;
    use multi_streams_types::engine::Snapshot;
    use multi_streams_types::fakes::check::problems;
    use multi_streams_types::fakes::{FakeHashes, upload};
    use multi_streams_types::remote::{RemoteName, ServerAddress};
    use multi_streams_types::state::{Download, DownloadNetwork, DownloadStatus, Secret};
    use multi_streams_types::transfer::{EventSink, Outbox, RunId};
    use multi_streams_types::upload::{FolderProgress, PlannedFile};
    use std::time::Duration;

    struct ToChannel(Sender<WorkerEvent>);

    impl EventSink for ToChannel {
        fn send(&self, event: WorkerEvent) {
            let _ = self.0.send(event);
        }
    }

    type Call<'a> = Box<dyn FnOnce(&mut dyn UploadTransfer, &mut TransferCx) + 'a>;

    /// As little of a manager as the contract needs.
    struct Manager {
        download: Download,
        transfer: Box<dyn UploadTransfer>,
        plan: UploadPlan,
        events: Receiver<WorkerEvent>,
        sink: Arc<ToChannel>,
        runs: u64,
        saves: u32,
    }

    impl Manager {
        /// Files of these sizes, one alone or a folder of them.
        fn new(ftp: &FakeFtp, folder: &TestFolder, sizes: &[usize], is_folder: bool) -> Self {
            let mut download = upload(1, 0);
            let network = multi_streams_net::fakes::network("Wi-Fi", 1);
            download.info.networks = vec![DownloadNetwork::new(&network, true)];
            let state::Transfer::Upload(state) = &mut download.transfer else {
                unreachable!()
            };
            let details = &mut state.details;
            let mut plan = UploadPlan::default();
            for (at, size) in sizes.iter().enumerate() {
                let path = folder.join(&format!("{at}.bin"));
                std::fs::write(&path, content(*size)).unwrap();
                plan.files.push(PlannedFile {
                    source: multi_streams_fsio::source::look(&path).unwrap(),
                    folder: details.folder.clone(),
                    name: name(&format!("{at}.bin")),
                    state: FileState::Unfinished,
                });
            }
            let first = &plan.files[0];
            let file = FileUpload::new(
                0,
                first.source.clone(),
                first.folder.clone(),
                first.name.clone(),
                IfExists::Ask,
            );
            details.files = if is_folder { vec![] } else { vec![file] };
            details.progress = is_folder.then(|| FolderProgress {
                source: folder.path().into(),
                total: sizes.len() as u32,
                ..FolderProgress::default()
            });
            download.info.total_bytes = plan.total_bytes();
            let transfer = ftp.upload(UploadJob {
                login: login(),
                plan: Arc::new(plan.clone()),
                hashes: Arc::new(FakeHashes::default()),
                greeting: None,
            });
            let (sender, events) = channel();
            Self {
                download,
                transfer,
                plan,
                events,
                sink: Arc::new(ToChannel(sender)),
                runs: 0,
                saves: 0,
            }
        }

        /// Does the call, and what is asked for as a manager would. What is left for the test.
        fn call(
            &mut self,
            call: impl FnOnce(&mut dyn UploadTransfer, &mut TransferCx),
        ) -> Vec<HostAction> {
            self.call_boxed(Box::new(call))
        }

        fn call_boxed(&mut self, call: Call<'_>) -> Vec<HostAction> {
            let mut outbox = Outbox::default();
            let mut cx = TransferCx {
                download: &mut self.download,
                now: Instant::now(),
                wall: 0,
                present: None,
                outbox: &mut outbox,
            };
            call(&mut *self.transfer, &mut cx);
            let state = Snapshot {
                downloads: vec![self.download.clone()],
                ..Snapshot::default()
            };
            assert_eq!(problems(None, &state), [""; 0]);
            let mut left = Vec::new();
            for action in outbox.actions {
                match action {
                    HostAction::Changed => {}
                    HostAction::Save { ticket } => {
                        self.saves += 1;
                        let saved: Call = Box::new(move |t, cx| t.saved(ticket, Ok(()), cx));
                        left.extend(self.call_boxed(saved));
                    }
                    HostAction::FileEnded { index, state } => {
                        self.plan.files[index as usize].state = state;
                    }
                    action => left.push(action),
                }
            }
            left
        }

        /// A run until it asks for something this manager doesn't do, and to its end.
        fn run(&mut self) -> HostAction {
            self.runs += 1;
            self.download.info.status = DownloadStatus::Downloading;
            self.transfer.reset(Run {
                download: self.download.id(),
                id: RunId(self.runs),
                events: self.sink.clone(),
            });
            let mut left = self.call(|t, cx| t.reconcile(cx));
            while left.is_empty() {
                left = self.next();
            }
            self.stop(Stop::Paused);
            left.remove(0)
        }

        fn next(&mut self) -> Vec<HostAction> {
            let event = self.events.recv_timeout(Duration::from_secs(10)).unwrap();
            self.call(|t, cx| t.on_event(event, cx))
        }

        fn stop(&mut self, why: Stop) {
            self.call(|t, cx| t.stop(why, cx));
            while self.transfer.workers() > 0 {
                self.next();
            }
            self.download.info.status = DownloadStatus::Paused { since: 0 };
        }
    }

    fn name(name: &str) -> RemoteName {
        RemoteName::new(name).unwrap()
    }

    fn path(path: &str) -> RemotePath {
        RemotePath::parse(path).unwrap()
    }

    fn login() -> ServerLogin {
        ServerLogin {
            address: ServerAddress::ftp("127.0.0.1", 2121),
            password: None,
        }
    }

    fn content(size: usize) -> Vec<u8> {
        (0..size).map(|at| (at % 253) as u8).collect()
    }

    #[test]
    fn a_pretend_upload_saves_first_pauses_and_goes_on() {
        let (ftp, folder) = (FakeFtp::default(), TestFolder::new());
        let mut manager = Manager::new(&ftp, &folder, &[3_500_000], false);
        ftp.hold(Some(2));
        manager.runs = 1;
        manager.transfer.reset(Run {
            download: manager.download.id(),
            id: RunId(1),
            events: manager.sink.clone(),
        });
        manager.call(|t, cx| t.reconcile(cx));
        // The mark was saved before anything went out.
        assert_eq!(manager.saves, 1);
        manager.next();
        manager.stop(Stop::Paused);
        assert_eq!(manager.download.info.bytes_downloaded, 2_000_000);
        ftp.hold(None);
        assert_eq!(manager.run(), HostAction::AllEnded);
        assert_eq!(manager.download.info.bytes_downloaded, 3_500_000);
        assert!(ftp.server.file(&path("/data/0.bin")).unwrap() == content(3_500_000));
        assert_eq!(ftp.server.files(), ["/data/0.bin"]);
        // The user's own is as it was.
        assert!(std::fs::read(folder.join("0.bin")).unwrap() == content(3_500_000));
        assert!(matches!(
            manager.plan.files[0].state,
            FileState::Done { .. }
        ));
    }

    #[test]
    fn a_pretend_upload_asks_before_it_replaces() {
        for (answer, files, old) in [
            (
                Answer::KeepBoth,
                vec!["/data/0 (1).bin", "/data/0.bin"],
                true,
            ),
            (Answer::Replace, vec!["/data/0.bin"], false),
            (Answer::Skip, vec!["/data/0.bin"], true),
        ] {
            let (ftp, folder) = (FakeFtp::default(), TestFolder::new());
            ftp.server.put(&path("/data/0.bin"), "old");
            let mut manager = Manager::new(&ftp, &folder, &[10], false);
            let HostAction::Ask { question } = manager.run() else {
                panic!("it didn't ask");
            };
            assert!(question.takes(question.id, &answer));
            manager.call(|t, cx| t.answered(&question, &answer, cx));
            assert_eq!(manager.run(), HostAction::AllEnded);
            assert_eq!(ftp.server.files(), files);
            let there = ftp.server.file(&path("/data/0.bin")).unwrap();
            assert_eq!(there == b"old", old, "{answer:?}");
        }
    }

    #[test]
    fn a_pretend_folder_goes_file_by_file_and_a_failed_save_stops_it() {
        let (ftp, folder) = (FakeFtp::default(), TestFolder::new());
        let sizes = [5, 0, 1_500_000];
        let mut manager = Manager::new(&ftp, &folder, &sizes, true);
        assert_eq!(manager.run(), HostAction::AllEnded);
        assert_eq!(ftp.server.files().len(), 3);
        let state::Transfer::Upload(upload) = &manager.download.transfer else {
            panic!("not an upload");
        };
        assert!(upload.details.files.is_empty());
        assert_eq!(upload.details.progress.as_ref().unwrap().done, 3);

        let mut manager = Manager::new(&ftp, &folder, &[10], false);
        let mut outbox = Outbox::default();
        manager.transfer.reset(Run {
            download: manager.download.id(),
            id: RunId(1),
            events: manager.sink.clone(),
        });
        let mut cx = TransferCx {
            download: &mut manager.download,
            now: Instant::now(),
            wall: 0,
            present: None,
            outbox: &mut outbox,
        };
        ftp.server.take(&path("/data/0.bin"));
        manager.transfer.reconcile(&mut cx);
        let Some(HostAction::Save { ticket }) = cx.outbox.actions.pop() else {
            panic!("it didn't save first");
        };
        let full = Error::new(ErrorKind::DiskFull, "full");
        manager.transfer.saved(ticket, Err(full), &mut cx);
        assert!(matches!(
            outbox.actions[..],
            [HostAction::FailDownload { .. }]
        ));
        assert!(!ftp.server.has(&path("/data/.0.bin.fake0000.multi-part")));
    }

    #[test]
    fn a_pretend_server_is_reached_listed_and_cleaned_up() {
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        let runtime = runtime.unwrap();
        let ftp = FakeFtp::default();
        ftp.server.put(&path("/data/a"), "abc");
        let call = ServerCall {
            login: login(),
            networks: vec!["Wi-Fi".into()],
        };
        let reached = runtime.block_on(ftp.reach(call.clone())).unwrap();
        assert_eq!(reached.network, "Wi-Fi".into());
        let listed = runtime.block_on(ftp.list(call.clone(), path("/data")));
        assert_eq!(listed.unwrap().entries.len(), 1);
        let nothing = ServerCall {
            networks: vec![],
            ..call.clone()
        };
        let error = runtime.block_on(ftp.reach(nothing)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NoRoute);

        let mut download = upload(1, 0);
        let state::Transfer::Upload(state) = &mut download.transfer else {
            unreachable!()
        };
        let mut file = state.details.files.remove(0);
        file.partial_name = file.final_name.partial("abcd1234");
        let partial = file.partial_path().unwrap();
        ftp.server.put(&partial, "1234");
        // It holds more than was ever sent: not surely ours.
        file.sent_mark = 3;
        let gone = runtime.block_on(ftp.remove_partial(call.clone(), file.clone()));
        assert_eq!(gone, Ok(false));
        assert!(ftp.server.has(&partial));
        file.sent_mark = 4;
        let gone = runtime.block_on(ftp.remove_partial(call.clone(), file.clone()));
        assert_eq!(gone, Ok(true));
        assert!(!ftp.server.has(&partial));

        let mut right = login();
        right.password = Some(Secret::new("right"));
        ftp.server.wants(right);
        let error = runtime.block_on(ftp.reach(call)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::LoginRefused);
    }
}
