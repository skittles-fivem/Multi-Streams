//! What the engine's thread owns, and the ways in to it.
//!
//! Everything runs on that one thread, as tasks of one [`tokio::task::LocalSet`]. So the code
//! between two awaits is never interrupted, and [`Core::state`] is borrowed only within it. After
//! an await a download may be gone or in another state: look it up again.

use std::cell::{RefCell, RefMut};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::IpAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::task::Poll;
use std::time::Instant;

use multi_streams_bridge::Bridge;
use multi_streams_fsio::PartialFile;
use multi_streams_ftp::Ftp;
use multi_streams_http::{Http, HttpTransfer};
use multi_streams_net::{ByteLimits, Limits, Monitor};
use multi_streams_store::{Publication, Store, Usage, WaitingDownload};
use multi_streams_transfer::upload::UploadTransfer;
use multi_streams_types::engine::{BrowserAccess, Change, LinkId, NetworkList, Notice, NoticeId};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::identity::FileIdentity;
use multi_streams_types::ids::{DownloadId, NetworkId};
use multi_streams_types::remote::SavedServer;
use multi_streams_types::schedule::schedule_window;
use multi_streams_types::state::{
    Download, DownloadStatus, FileBlock, Settings, StartRequest, Transfer, UnixMillis,
};
use multi_streams_types::taskbar::{TaskbarDownload, TaskbarProgress, taskbar_progress};
use multi_streams_types::transfer::{
    EventSink, HostAction, Outbox, RunId, Stop, Transfer as Transferring, TransferCx,
};
use multi_streams_types::upload::UploadDetails;
use tokio::runtime::Handle;
use tokio::sync::{Mutex as Turn, Notify, watch};
use tokio::task::AbortHandle;

use crate::EngineParts;
use crate::hub::Hub;
use crate::links::WaitingLink;
use crate::log::Log;
use crate::speeds::{Meters, Peak, end_upload_streams};
use crate::uploads::UploadPart;

/// More than anyone reads. The log has them all.
pub(crate) const MOST_NOTICES: usize = 30;

pub(crate) struct Core {
    pub parts: EngineParts,
    pub store: Arc<Store>,
    pub http: Arc<dyn Http>,
    pub ftp: Arc<dyn Ftp>,
    pub workers: Handle,
    pub monitor: Monitor,
    pub limits: Arc<ByteLimits>,
    pub hub: Arc<Hub>,
    pub log: Log,
    pub sink: Arc<dyn EventSink>,
    /// Asks for a [`Self::reconcile`] once the call under way is over.
    pub ask_reconcile: Box<dyn Fn(DownloadId, RunId)>,
    /// Changes of the settings go one at a time, each whole.
    pub settings_turn: Turn<()>,
    /// As do the saves of the data use.
    pub usage_turn: Turn<()>,
    /// And whatever takes an entry out of the history: one that is being looked at again must not be
    /// removed meanwhile, and the other way round.
    pub history_turn: Turn<()>,
    /// And the saves of the links that wait.
    pub links_turn: Turn<()>,
    pub schedule_changed: Notify,
    /// Turns true when the engine is to end.
    pub quitting: watch::Sender<bool>,
    /// Something that quitting waits for may have ended.
    pub settled: Notify,
    state: RefCell<State>,
}

pub(crate) struct State {
    pub downloads: BTreeMap<DownloadId, Runtime>,
    pub settings: Settings,
    /// The settings are in force. Nothing starts before.
    pub is_configured: bool,
    /// The app is quitting: nothing starts any more.
    pub is_suspending: bool,
    /// The last place in line that was given away, which may not be taken yet.
    pub last_place: UnixMillis,
    /// Something here panicked. What is known may be wrong, so nothing is saved any more.
    pub is_broken: bool,
    /// `None` while it is being saved. What comes in meanwhile waits in [`Core::limits`].
    pub usage: Option<Usage>,
    pub usage_is_unsaved: bool,
    pub usage_is_unsent: bool,
    pub usage_saved_at: Instant,
    pub usage_sent_at: Option<Instant>,
    /// It was to be counted while it was being saved.
    pub count_is_due: bool,
    /// The networks whose data was used up at the last look.
    pub used_up: BTreeSet<NetworkId>,
    /// Each network's addresses at the last look.
    pub addresses: BTreeMap<NetworkId, BTreeSet<IpAddr>>,
    /// With their passwords. The window gets only [`SavedServer::view`].
    pub servers: Vec<SavedServer>,
    pub links: Vec<WaitingLink>,
    /// Those the browser has let go of that are being started. On the disk they are among the ones
    /// that wait, as the app could end before they are downloads.
    pub starting: Vec<(LinkId, WaitingDownload)>,
    /// How often what is to be saved of the links has changed, and up to which change it is saved.
    pub links_changes: u64,
    pub links_saved: u64,
    pub next_link: u64,
    /// Listens for the browser's extension.
    pub bridge: Option<Bridge>,
    pub browser_access: BrowserAccess,
    /// That there is an extension is being saved.
    pub is_noting_extension: bool,
    /// Links the browser has let go of that aren't a download yet, nor wait for the user.
    pub links_under_way: usize,
    /// The browser is told no from here on.
    pub is_leaving: bool,
    pub notices: Vec<Notice>,
    pub next_notice: u64,
    /// The notice that downloads can't be saved, while they can't.
    pub save_notice: Option<NoticeId>,
    /// The notice that the settings are lost.
    pub lost_notice: Option<NoticeId>,
    /// The last notice that the history can't be saved.
    pub history_notice: Option<NoticeId>,
    pub next_run: u64,
    /// Commands under way that quitting waits for.
    pub commands: usize,
    pub taskbar: TaskbarProgress,
    pub is_awake: bool,
}

impl State {
    pub fn new(now: Instant) -> Self {
        Self {
            downloads: BTreeMap::new(),
            settings: Settings::default(),
            is_configured: false,
            is_suspending: false,
            last_place: UnixMillis::MIN,
            is_broken: false,
            usage: None,
            usage_is_unsaved: false,
            usage_is_unsent: false,
            usage_saved_at: now,
            usage_sent_at: None,
            count_is_due: false,
            used_up: BTreeSet::new(),
            addresses: BTreeMap::new(),
            servers: Vec::new(),
            links: Vec::new(),
            starting: Vec::new(),
            links_changes: 0,
            links_saved: 0,
            next_link: 1,
            bridge: None,
            browser_access: BrowserAccess::Closed,
            is_noting_extension: false,
            links_under_way: 0,
            is_leaving: false,
            notices: Vec::new(),
            next_notice: 1,
            save_notice: None,
            lost_notice: None,
            history_notice: None,
            next_run: 1,
            commands: 0,
            taskbar: TaskbarProgress::None,
            is_awake: false,
        }
    }
}

/// How a cancel ended, for everyone who waits for it. `None` until it has.
pub(crate) type Outcome = watch::Receiver<Option<Result<(), Error>>>;

/// What does the work of a download, or of an upload.
pub(crate) enum Working {
    Http(Box<dyn HttpTransfer>),
    Upload(Box<dyn UploadTransfer>),
}

impl Working {
    pub fn any(&self) -> &dyn Transferring {
        match self {
            Self::Http(transfer) => &**transfer,
            Self::Upload(transfer) => &**transfer,
        }
    }

    fn http_mut(&mut self) -> Option<&mut (dyn HttpTransfer + 'static)> {
        match self {
            Self::Http(transfer) => Some(&mut **transfer),
            Self::Upload(_) => None,
        }
    }

    fn upload_mut(&mut self) -> Option<&mut (dyn UploadTransfer + 'static)> {
        match self {
            Self::Upload(transfer) => Some(&mut **transfer),
            Self::Http(_) => None,
        }
    }

    fn any_mut(&mut self) -> &mut (dyn Transferring + 'static) {
        match self {
            Self::Http(transfer) => &mut **transfer,
            Self::Upload(transfer) => &mut **transfer,
        }
    }
}

/// One download or upload, and what only the manager knows of it.
pub(crate) struct Runtime {
    pub download: Download,
    /// Only of an upload. One with this has none of what a download keeps on this disk: no request,
    /// no partial file, no publication.
    pub upload: Option<Box<UploadPart>>,
    pub request: Option<StartRequest>,
    pub partial_path: Option<PathBuf>,
    /// `None` until the file has been seen, after a launch without its drive.
    pub identity: Option<FileIdentity>,
    pub file: Option<Arc<PartialFile>>,
    /// Opening the file goes one at a time: it can be open only once.
    pub opening: Rc<Turn<()>>,
    pub publication: Option<Publication>,
    /// `None` before the first run, and after one that panicked.
    pub transfer: Option<Working>,
    /// From the reset of the transfer until its last worker has ended.
    pub run: Option<LiveRun>,
    /// A task looks after its run, from before that begins until after it is dealt with. There is
    /// never a second.
    pub is_busy: bool,
    pub is_publishing: bool,
    pub cancel: Option<Outcome>,
    pub is_relinking: bool,
    /// The run that asked for a fresh link while another was being checked, and the link it was
    /// refused.
    pub refresh_waiting: Option<(RunId, String)>,
    /// It is stopping because the schedule closed, and stays in the queue.
    pub is_schedule_stopping: bool,
    /// It was paused because its last network was switched off; switching one on resumes it.
    pub paused_for_no_network: bool,
    /// Paused since the launch, not before: only such a one shows on the taskbar.
    pub paused_in_session: bool,
    pub last_switched_off: Option<NetworkId>,
    /// Counts what the user asked for, so that a resume that is still waiting knows that it has
    /// been overtaken.
    pub intent: u64,
    /// Restored without its drive, so what was saved of it is still to be compared with the file.
    pub is_unchecked: bool,
    /// It failed for good, and its partial file goes.
    pub discard: bool,
    pub peak: Peak,
    /// Counts the states taken for saving.
    pub revision: Arc<AtomicU64>,
    /// A regular save that waits for its time or its turn, but has not begun.
    pub checkpoint: Option<AbortHandle>,
    /// Held while it is saved. The state is taken only once it is held.
    pub saving: Rc<Turn<()>>,
    pub update_is_due: bool,
    /// The run needs looking at. For the task that looks after it.
    pub wake: Rc<Notify>,
    /// `is_busy` has ended.
    pub idle: Rc<Notify>,
}

pub(crate) struct LiveRun {
    pub id: RunId,
    pub meters: Meters,
    pub is_stopped: bool,
    /// Its transfer panicked, and nobody counts its workers any more.
    pub is_broken: bool,
}

impl Runtime {
    pub fn new(download: Download, request: StartRequest, partial_path: PathBuf) -> Self {
        Self {
            request: Some(request),
            partial_path: Some(partial_path),
            ..Self::bare(download, None)
        }
    }

    pub fn new_upload(download: Download, upload: UploadPart) -> Self {
        Self::bare(download, Some(Box::new(upload)))
    }

    fn bare(download: Download, upload: Option<Box<UploadPart>>) -> Self {
        Self {
            download,
            upload,
            request: None,
            partial_path: None,
            identity: None,
            file: None,
            opening: Rc::default(),
            publication: None,
            transfer: None,
            run: None,
            is_busy: false,
            is_publishing: false,
            cancel: None,
            is_relinking: false,
            refresh_waiting: None,
            is_schedule_stopping: false,
            paused_for_no_network: false,
            paused_in_session: false,
            last_switched_off: None,
            intent: 0,
            is_unchecked: false,
            discard: false,
            peak: Peak::default(),
            revision: Arc::new(AtomicU64::new(0)),
            checkpoint: None,
            saving: Rc::default(),
            update_is_due: false,
            wake: Rc::default(),
            idle: Rc::default(),
        }
    }

    pub fn status(&self) -> &DownloadStatus {
        &self.download.info.status
    }

    pub fn is_upload(&self) -> bool {
        self.upload.is_some()
    }

    /// What lasts of an upload. `None` for a download.
    pub fn upload_details(&self) -> Option<&UploadDetails> {
        match &self.download.transfer {
            Transfer::Upload(upload) => Some(&upload.details),
            _ => None,
        }
    }

    pub fn upload_details_mut(&mut self) -> Option<&mut UploadDetails> {
        match &mut self.download.transfer {
            Transfer::Upload(upload) => Some(&mut upload.details),
            _ => None,
        }
    }

    /// Whether it has given its place back until its server or its file is there again.
    pub fn is_waiting(&self) -> bool {
        self.upload_details().is_some_and(|d| d.waiting.is_some())
    }

    pub fn is_downloading(&self) -> bool {
        matches!(self.status(), DownloadStatus::Downloading)
    }

    pub fn is_queued(&self) -> bool {
        matches!(self.status(), DownloadStatus::Queued { .. })
    }

    pub fn is_paused(&self) -> bool {
        matches!(self.status(), DownloadStatus::Paused { .. })
    }

    pub fn is_completed(&self) -> bool {
        matches!(self.status(), DownloadStatus::Completed { .. })
    }

    /// Failed, but not for good.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.status(),
            DownloadStatus::Failed {
                resumable: true,
                ..
            }
        )
    }

    /// Whether it can be fetched in parts. One that can't starts over when it is interrupted.
    pub fn is_splittable(&self) -> bool {
        match &self.download.transfer {
            Transfer::Http(http) => http.details.streams_per_network.is_some(),
            _ => false,
        }
    }

    /// Whether switching a network on switches the others off: it can only go over one.
    pub fn moves_over(&self) -> bool {
        match self.upload_details() {
            Some(details) => !details.is_folder(),
            None => !self.is_splittable(),
        }
    }

    pub fn blocks(&self) -> &[FileBlock] {
        match &self.download.transfer {
            Transfer::Http(http) => &http.blocks,
            _ => &[],
        }
    }

    pub fn all_done(&self) -> bool {
        if let Some(upload) = &self.upload {
            // Bytes prove nothing here: only the transfer knows that each file is whole.
            return upload.has_ended;
        }
        let info = &self.download.info;
        // Quick to rule out, as this is asked with every message of a worker.
        (info.total_bytes == 0 || info.bytes_downloaded >= info.total_bytes)
            && self.blocks().iter().all(FileBlock::is_done)
    }

    pub fn is_running(&self) -> bool {
        self.run.as_ref().is_some_and(|run| !run.is_stopped)
    }

    /// Whether its progress may be saved. While its file is being opened again there is nothing to
    /// flush, and what isn't flushed must not be claimed.
    pub fn is_savable(&self) -> bool {
        self.run.is_none() || self.file.is_some() || self.is_upload()
    }

    /// Whether nothing of it has come in yet.
    pub fn is_empty(&self) -> bool {
        self.blocks().iter().all(|block| block.downloaded() == 0)
    }

    fn workers(&self) -> usize {
        self.transfer.as_ref().map_or(0, |t| t.any().workers())
    }

    /// Whether the task that looks after the run has something to do.
    fn needs_looking_at(&self) -> bool {
        match &self.run {
            Some(run) if run.is_stopped => self.workers() == 0,
            Some(_) => !self.is_downloading() || self.all_done(),
            None => false,
        }
    }
}

/// The blocks were changed other than by the transfer: brings every count in line with them.
pub(crate) fn recount(download: &mut Download) {
    let Transfer::Http(http) = &download.transfer else {
        return;
    };
    let info = &mut download.info;
    info.bytes_downloaded = http.blocks.iter().map(FileBlock::downloaded).sum();
    for network in &mut info.networks {
        let shares = http.blocks.iter().map(|b| b.progress.share_of(&network.id));
        network.bytes_downloaded = shares.sum();
    }
}

/// A command about a download that isn't there.
pub(crate) fn no_such_download() -> Error {
    refused("That download isn’t there any more.")
}

pub(crate) fn refused(why: &str) -> Error {
    Error::new(ErrorKind::InvalidRequest, why)
}

pub(crate) fn partial_is_unavailable() -> Error {
    Error::other(
        "The partial download file is unavailable. Reconnect the destination drive and try again.",
    )
}

pub(crate) fn partial_is_missing() -> Error {
    Error::new(
        ErrorKind::Other,
        "The partial download file is missing. Remove this download and start again.",
    )
}

pub(crate) fn partial_is_replaced() -> Error {
    Error::new(
        ErrorKind::Other,
        "Another file has taken the place of the partial download file. Remove this download and start again.",
    )
}

/// Whether the drive or share that holds `path` is there, whatever has become of the file. Blocks.
pub(crate) fn is_drive_there(path: &Path) -> bool {
    path.ancestors().last().is_some_and(Path::exists)
}

impl Core {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        parts: EngineParts,
        store: Arc<Store>,
        http: Arc<dyn Http>,
        ftp: Arc<dyn Ftp>,
        workers: Handle,
        monitor: Monitor,
        limits: Arc<ByteLimits>,
        hub: Arc<Hub>,
        sink: Arc<dyn EventSink>,
        ask_reconcile: Box<dyn Fn(DownloadId, RunId)>,
    ) -> Self {
        let log = Log::new(parts.data_folder.join("logs"));
        let now = parts.clock.now();
        Self {
            parts,
            store,
            http,
            ftp,
            workers,
            monitor,
            limits,
            hub,
            log,
            sink,
            ask_reconcile,
            settings_turn: Turn::default(),
            usage_turn: Turn::default(),
            history_turn: Turn::default(),
            links_turn: Turn::default(),
            schedule_changed: Notify::new(),
            quitting: watch::Sender::new(false),
            settled: Notify::new(),
            state: RefCell::new(State::new(now)),
        }
    }

    /// Never held across an await, nor while calling anything that may ask for it again.
    pub fn state(&self) -> RefMut<'_, State> {
        self.state.borrow_mut()
    }

    pub fn with<T>(&self, id: DownloadId, look: impl FnOnce(&mut Runtime) -> T) -> Option<T> {
        self.state().downloads.get_mut(&id).map(look)
    }

    pub fn now(&self) -> Instant {
        self.parts.clock.now()
    }

    pub fn wall(&self) -> UnixMillis {
        self.parts.clock.wall()
    }

    pub fn log(&self, text: impl AsRef<str>) {
        self.log.write(self.wall(), text.as_ref());
    }

    // --- tasks ----------------------------------------------------------------------------------

    /// Starts a task on this thread. If it panics the engine is [broken](Self::broke), rather than
    /// quietly going on without it.
    pub fn spawn(self: &Rc<Self>, task: impl Future<Output = ()> + 'static) -> AbortHandle {
        let core = self.clone();
        let task = tokio::task::spawn_local(async move {
            if Unwinding(Box::pin(task)).await.is_err() {
                core.broke();
            }
        });
        task.abort_handle()
    }

    /// Does something that waits for the disk, on a worker thread.
    pub async fn disk<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        match self.workers.spawn_blocking(work).await {
            Ok(done) => done,
            Err(_) => Err(Error::other("Work on the disk broke off")),
        }
    }

    /// Waits for `work`, but no longer than until the app quits.
    pub async fn unless_quitting<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let mut quitting = self.quitting.subscribe();
        tokio::select! {
            done = work => Some(done),
            _ = quitting.wait_for(|quitting| *quitting) => None,
        }
    }

    /// Something in the manager itself panicked. What it knows may be wrong, so none of it is
    /// saved any more: what is on the disk is from before, and right.
    pub fn broke(&self) {
        let transfers: Vec<_> = {
            let mut state = self.state();
            if std::mem::replace(&mut state.is_broken, true) {
                return;
            }
            let runtimes = state.downloads.values_mut();
            runtimes.filter_map(|rt| rt.transfer.take()).collect()
        };
        // Their workers end with them.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(transfers)));
        self.log("The engine panicked. Nothing is saved from here on");
        self.notice(
            "Something went wrong inside Multi Streams. Restart it to go on with your downloads.",
        );
        self.settled.notify_waiters();
    }

    // --- transfers ------------------------------------------------------------------------------

    /// Calls a download's transfer, and does what it asks for. `None` if there is no transfer, or
    /// it panicked: then that download fails, and no other.
    pub fn call<T>(
        self: &Rc<Self>,
        id: DownloadId,
        call: impl FnOnce(&mut dyn Transferring, &mut TransferCx) -> T,
    ) -> Option<T> {
        self.call_as(id, |working| Some(working.any_mut()), |t, cx| call(t, cx))
    }

    /// The same for what only web downloads have. `None` for anything else.
    pub fn call_http<T>(
        self: &Rc<Self>,
        id: DownloadId,
        call: impl FnOnce(&mut (dyn HttpTransfer + 'static), &mut TransferCx) -> T,
    ) -> Option<T> {
        self.call_as(id, Working::http_mut, call)
    }

    /// The same for what only uploads have.
    pub fn call_upload<T>(
        self: &Rc<Self>,
        id: DownloadId,
        call: impl FnOnce(&mut (dyn UploadTransfer + 'static), &mut TransferCx) -> T,
    ) -> Option<T> {
        self.call_as(id, Working::upload_mut, call)
    }

    fn call_as<A: ?Sized + 'static, T>(
        self: &Rc<Self>,
        id: DownloadId,
        pick: fn(&mut Working) -> Option<&mut A>,
        call: impl FnOnce(&mut A, &mut TransferCx) -> T,
    ) -> Option<T> {
        let present = self.monitor.current();
        let mut outbox = Outbox::default();
        let result = {
            let mut state = self.state();
            let runtime = state.downloads.get_mut(&id)?;
            let transfer = pick(runtime.transfer.as_mut()?)?;
            let mut cx = TransferCx {
                download: &mut runtime.download,
                now: self.now(),
                wall: self.wall(),
                present: present.as_deref(),
                outbox: &mut outbox,
            };
            let result = catch_unwind(AssertUnwindSafe(|| call(transfer, &mut cx)));
            if let Some(run) = &mut runtime.run {
                for arrived in &outbox.arrived {
                    run.meters.arrived(arrived);
                }
            }
            if result.is_err() {
                let broken = runtime.transfer.take();
                let _ = catch_unwind(AssertUnwindSafe(|| drop(broken)));
                // It can't do that itself any more.
                end_upload_streams(&mut runtime.download);
                if let Some(run) = &mut runtime.run {
                    run.is_stopped = true;
                    run.is_broken = true;
                }
            }
            result
        };
        let result = match result {
            Ok(result) => Some(result),
            Err(_) => {
                self.log(format!("Download {id} panicked"));
                let error = Error::other("Something went wrong inside this download. Try again.");
                self.fail_download(id, error, false);
                None
            }
        };
        self.act(id, outbox.actions);
        let wake = self.with(id, |rt| rt.needs_looking_at().then(|| rt.wake.clone()));
        if let Some(wake) = wake.flatten() {
            wake.notify_one();
        }
        result
    }

    fn act(self: &Rc<Self>, id: DownloadId, actions: Vec<HostAction>) {
        for action in actions {
            let action = match action {
                HostAction::Changed => {
                    self.update_soon(id);
                    continue;
                }
                // It is so whether or not its run is over, and the record has it so already.
                HostAction::FileEnded { index, state } => {
                    self.file_ended(id, index, state);
                    continue;
                }
                HostAction::SourceSent { index, source } => {
                    self.source_sent(id, index, source);
                    continue;
                }
                action => action,
            };
            // What a stopped run still asks for is about a run that is over.
            let run = self.with(id, |rt| {
                let run = rt.run.as_ref().filter(|run| !run.is_stopped)?;
                rt.is_downloading().then_some(run.id)
            });
            let Some(run) = run.flatten() else {
                continue;
            };
            match action {
                HostAction::Changed
                | HostAction::FileEnded { .. }
                | HostAction::SourceSent { .. } => {}
                HostAction::Reconcile => (self.ask_reconcile)(id, run),
                HostAction::FailDownload { error, discard } => {
                    self.fail_download(id, error, discard);
                }
                HostAction::FailNetwork { network, error } => {
                    self.fail_network(id, &network, error);
                    (self.ask_reconcile)(id, run);
                }
                HostAction::RefreshLink { refused } => self.refresh_link(id, run, refused),
                HostAction::Note { text } => self.log(format!("Download {id}: {text}")),
                // Only uploads ask for these.
                HostAction::Save { ticket } => self.save_for(id, run, ticket),
                HostAction::Ask { question } => self.ask(id, question),
                HostAction::GiveBackPlace { reason } => self.give_back_place(id, reason),
                HostAction::NotCompared { files, error } => self.not_compared(id, files, &error),
                HostAction::AllEnded => {
                    self.with(id, |rt| {
                        if let Some(upload) = &mut rt.upload {
                            upload.has_ended = true;
                        }
                    });
                }
            }
        }
    }

    /// Ends the run, if there is one. It is over only once its workers are.
    pub fn stop(self: &Rc<Self>, id: DownloadId, why: Stop) {
        let is_first = self.with(id, |rt| match &mut rt.run {
            Some(run) if !run.is_stopped => {
                run.is_stopped = true;
                true
            }
            _ => false,
        });
        if is_first == Some(true) {
            self.call(id, |transfer, cx| transfer.stop(why, cx));
        }
        if let Some(wake) = self.with(id, |rt| rt.wake.clone()) {
            wake.notify_one();
        }
    }

    // --- waiting --------------------------------------------------------------------------------

    /// Waits until nothing looks after a run of the download any more.
    pub async fn until_idle(&self, id: DownloadId) {
        while let Some(idle) = self
            .with(id, |rt| rt.is_busy.then(|| rt.idle.clone()))
            .flatten()
        {
            // Nothing else runs between the look and this, so the end can't be missed.
            idle.notified().await;
        }
    }

    pub fn set_idle(&self, id: DownloadId) {
        if let Some(idle) = self.with(id, |rt| {
            rt.is_busy = false;
            rt.idle.clone()
        }) {
            idle.notify_waiters();
        }
        self.settled.notify_waiters();
    }

    // --- the schedule and the queue's limits ----------------------------------------------------

    pub fn schedule_allows(&self, state: &State) -> bool {
        let schedule = &state.settings.download_schedule;
        state.is_configured
            && schedule_window(schedule, self.wall(), &*self.parts.zone).is_allowed()
    }

    /// Whether a download may run now, but for how many already do.
    pub fn may_run(&self, state: &State) -> bool {
        !state.is_suspending && !state.is_broken && self.schedule_allows(state)
    }

    pub fn has_room(&self, state: &State) -> bool {
        let running = state.downloads.values().filter(|rt| rt.is_downloading());
        self.may_run(state) && state.settings.downloads_at_once.has_room(running.count())
    }

    // --- telling the window and the desktop -----------------------------------------------------

    /// Sends the window what is new about a download, at once.
    pub fn push(&self, id: DownloadId) {
        {
            let mut state = self.state();
            let Some(runtime) = state.downloads.get_mut(&id) else {
                return;
            };
            runtime.update_is_due = false;
            self.hub.show(&runtime.download);
        }
        self.show_on_desktop();
    }

    /// As [`Self::push`], but several changes shortly after each other are sent as one. The
    /// download is saved some time later too.
    pub fn update_soon(self: &Rc<Self>, id: DownloadId) {
        let is_first = self.with(id, |rt| !std::mem::replace(&mut rt.update_is_due, true));
        if is_first == Some(true) {
            let core = self.clone();
            self.spawn(async move {
                tokio::time::sleep(core.parts.timings.update).await;
                if core.with(id, |rt| rt.update_is_due) == Some(true) {
                    core.push(id);
                }
            });
        }
        self.save_later(id);
    }

    /// The taskbar and whether the computer is kept awake, if that has changed.
    pub fn show_on_desktop(&self) {
        let (taskbar, awake) = {
            let mut state = self.state();
            let runtimes = state.downloads.values();
            let shown = runtimes.filter(|rt| {
                // One restored as paused is no news.
                rt.is_downloading() || (rt.is_paused() && rt.paused_in_session)
            });
            let taskbar = taskbar_progress(shown.map(|rt| TaskbarDownload::from(&rt.download)));
            let is_awake = state.downloads.values().any(Runtime::is_downloading);
            let is_new = taskbar != state.taskbar;
            state.taskbar = taskbar;
            let awake = (is_awake != state.is_awake).then_some(is_awake);
            state.is_awake = is_awake;
            (is_new.then_some(taskbar), awake)
        };
        if let Some(taskbar) = taskbar {
            self.parts.shell.taskbar(taskbar);
        }
        if let Some(awake) = awake {
            self.parts.shell.keep_awake(awake);
        }
    }

    pub fn network_list(&self) -> NetworkList {
        NetworkList {
            found: self.monitor.current().map(|found| found.to_vec()),
            error: self.monitor.last_error(),
            can_pin: self.parts.can_pin,
        }
    }

    /// Whether a network has used up its data.
    pub fn is_used_up(&self, network: &NetworkId) -> bool {
        self.limits.limit_reached(network)
    }

    // --- notices --------------------------------------------------------------------------------

    pub fn notice(&self, text: impl Into<String>) -> NoticeId {
        let (id, notices) = {
            let mut state = self.state();
            let text = text.into();
            if let Some(same) = state.notices.iter().find(|notice| notice.text == text) {
                return same.id;
            }
            let id = NoticeId(state.next_notice);
            state.next_notice += 1;
            state.notices.push(Notice { id, text });
            let too_many = state.notices.len().saturating_sub(MOST_NOTICES);
            state.notices.drain(..too_many);
            (id, state.notices.clone())
        };
        self.hub.change(Change::Notices(notices));
        id
    }

    pub fn dismiss_notice(&self, id: NoticeId) {
        let notices = {
            let mut state = self.state();
            state.notices.retain(|notice| notice.id != id);
            state.notices.clone()
        };
        self.hub.change(Change::Notices(notices));
    }
}

/// A task whose panic is an answer rather than the end of whoever polls it.
struct Unwinding(Pin<Box<dyn Future<Output = ()>>>);

impl Future for Unwinding {
    type Output = Result<(), ()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        match catch_unwind(AssertUnwindSafe(|| self.0.as_mut().poll(cx))) {
            Ok(poll) => poll.map(Ok),
            Err(_) => Poll::Ready(Err(())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_not_saved_while_a_run_has_no_file_to_flush() {
        let mut runtime = Runtime::new(
            multi_streams_types::fakes::download(1, 0),
            StartRequest {
                url: String::new(),
                destination_dir: PathBuf::new(),
                suggested_file_name: String::new(),
                total_bytes: 0,
                networks: Vec::new(),
                source: multi_streams_types::state::StartSource::Http(Default::default()),
            },
            PathBuf::new(),
        );
        assert!(runtime.is_savable());
        runtime.run = Some(LiveRun {
            id: RunId(1),
            meters: Meters::new(Instant::now()),
            is_stopped: false,
            is_broken: false,
        });
        assert!(!runtime.is_savable());
        let folder = multi_streams_testkit::folder::TestFolder::new();
        let name = multi_streams_fsio::names::SafeFileName::new("a");
        let file = PartialFile::reserve(folder.path(), &name).unwrap();
        runtime.file = Some(Arc::new(file));
        assert!(runtime.is_savable());
    }
}
