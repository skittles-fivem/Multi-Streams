//! What the window and the engine say to each other.
//!
//! The window sends [`Command`]s and gets a [`Reply`] to each. What changes comes back as
//! [`EngineEvent`]s: first a [`Snapshot`] of everything, then changes numbered one after the other,
//! which [`Mirror`] puts together again. So the window never waits for the engine and never looks
//! into its state.
//!
//! Nothing here needs a certain runtime: the futures and the stream can be polled on any thread, by
//! the window's own executor too.

use std::collections::BTreeMap;
use std::fmt;
use std::future::poll_fn;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Context, Poll};

use crate::error::{Error, ErrorKind};
use crate::future::BoxFuture;
use crate::ids::{DownloadId, NetworkId, ServerId};
use crate::remote::{
    FilesAtOnce, Listing, RemotePath, ServerDraft, ServerPlace, ServerTest, ServerView,
};
use crate::settings::{SettingsPatch, SettingsView};
use crate::state::{
    Applied, BrowserContext, Download, DownloadUpdate, FinishedDownload, NetworkInterface, Probe,
    StartRequest, Streams,
};
use crate::upload::{
    Answer, CheckAgain, Leftover, QuestionId, SourceSummary, UploadPlan, UploadRequest,
};

// --- commands -----------------------------------------------------------------------------------

/// What the window, or anything else that speaks for the user, asks of the engine.
///
/// One that can't be done now is refused with an error to show ([`Error::user_text`]) and changes
/// nothing, unless it says otherwise. One about a download that is gone is refused too, with
/// [`ErrorKind::InvalidRequest`].
#[derive(Debug, Clone)]
pub enum Command {
    /// Looks at a link without downloading it. Answered by [`Reply::Probed`].
    Probe(LinkRequest),
    /// Starts a download, or queues it if there is no room. Answered by [`Reply::Started`] once it
    /// is saved. A refused one leaves nothing on the disk.
    Start {
        request: Box<StartRequest>,
        /// The waiting link it came from, whose sign-in it gets, and which is let go of once the
        /// download has started. Refused if that link isn't there any more.
        link: Option<LinkId>,
    },
    /// Answered at once; the download shows as paused at once too. Nothing to do unless it is
    /// downloading or queued.
    Pause(DownloadId),
    /// Goes on with a paused or failed download, or queues it first in line. Nothing to do for one
    /// that is running or queued.
    Resume(DownloadId),
    /// Puts a queued one first in line. It never pauses another.
    StartNext(DownloadId),
    MoveInQueue {
        id: DownloadId,
        to: QueueStep,
    },
    /// Stops an unfinished download and deletes what it had. Answered once that is done.
    Cancel(DownloadId),
    /// Takes a download off the list. An unfinished one is cancelled. A finished one's file stays,
    /// unless `recycle` says to move it to the Recycle Bin; if that fails, it stays on the list.
    Remove {
        id: DownloadId,
        recycle: bool,
    },
    /// Gives a download a new link to the same file, and resumes it. Answered once the link has
    /// been checked.
    Relink {
        id: DownloadId,
        link: LinkRequest,
        /// Takes the link even if its bytes differ from those on the disk, though never if its
        /// size does.
        force: bool,
    },
    SetNetwork {
        id: DownloadId,
        network: NetworkId,
        on: bool,
    },
    /// How many streams it runs on each network, while it is unfinished. A running one follows at
    /// once and restarts nothing.
    SetStreams {
        id: DownloadId,
        streams: Streams,
    },
    /// Hides a network everywhere, under the name it had, or shows it again (`None`). It works for
    /// one that isn't connected. Refused for the last visible one.
    SetNetworkHidden {
        network: NetworkId,
        name: Option<String>,
    },
    /// Answered once saved.
    UpdateSettings(Box<SettingsPatch>),
    /// Starts counting a network's data again from 0, in the period its limit goes by.
    ResetUsage(NetworkId),
    /// Looks for networks now rather than within the second. Answered once it has.
    RefreshNetworks,
    /// Looks again which finished files are still there. For when the window is shown again.
    RefreshHistory,
    /// Forgets the finished downloads. Their files stay.
    ClearHistory,
    /// Shows a download's file in its folder. Answered by [`Reply::Shown`].
    Reveal(DownloadId),
    /// Opens a finished file. Answered by [`Reply::Shown`].
    Open(DownloadId),
    /// Room on the drive a folder is on. Answered by [`Reply::FreeSpace`].
    FreeSpace(PathBuf),
    /// Something from outside, such as an argument the app was started with. It waits to be looked
    /// at if it is a link the app takes from there, and is ignored if not: never started by itself.
    /// Answered by [`Reply::Offered`].
    OfferLink(OfferedLink),
    /// Gives a failed download this waiting link, and resumes it. The link isn't looked at again, but
    /// its bytes are compared with those on the disk. If that fails the link stays.
    ResumeFromLink {
        link: LinkId,
        id: DownloadId,
    },
    DismissLink(LinkId),
    DismissNotice(NoticeId),
    /// The computer woke up. Harmless when repeated.
    SystemResumed,

    // Uploads and the servers they go to. Pause, Resume, StartNext, MoveInQueue, SetNetwork, Remove,
    // Reveal and Open work for an upload as for a download, with these differences: Remove touches
    // neither file (`recycle` is refused), and Reveal and Open show the user's own file.
    // Cancel is refused for one: see `StopUpload`.
    /// Counts what would be sent. Answered by [`Reply::Source`].
    LookAtSource(PathBuf),
    /// Answered by [`Reply::Started`] once it is saved. The same file to the same place twice gives
    /// the upload there is.
    StartUpload(Box<UploadRequest>),
    /// Stops an unfinished upload for good, and takes it off the list. The user's file stays.
    /// Answered by [`Reply::Stopped`].
    StopUpload {
        id: DownloadId,
        leftover: Leftover,
    },
    /// Refused if that question isn't there any more, or the answer isn't one of its
    /// [choices](crate::upload::Question::choices).
    Answer {
        id: DownloadId,
        question: QuestionId,
        answer: Answer,
    },
    SetFilesAtOnce {
        id: DownloadId,
        files: FilesAtOnce,
    },
    /// Looks at a finished upload again. It is unfinished while that goes on.
    CheckUpload {
        id: DownloadId,
        how: CheckAgain,
    },
    /// Every file of an upload. Answered by [`Reply::Plan`].
    UploadPlan(DownloadId),
    /// What is in a folder on a server. Answered by [`Reply::Listing`].
    ListRemote(ServerPlace),
    /// Makes that folder. Its parent has to be there.
    MakeRemoteFolder(ServerPlace),
    Servers(ServersCommand),
}

/// The servers the user has saved.
#[derive(Debug, Clone)]
pub enum ServersCommand {
    /// Adds one (`None`) or changes it. Answered by [`Reply::Server`] once saved.
    Save {
        id: Option<ServerId>,
        draft: Box<ServerDraft>,
    },
    /// Reaches one, and only then adds it (`None`) or changes it. Without a password in the draft the
    /// saved one is used, if it is still for the same login. Answered by [`Reply::Connected`].
    Connect {
        id: Option<ServerId>,
        draft: Box<ServerDraft>,
    },
    /// Its password goes too. Its uploads stay.
    Remove(ServerId),
    /// Logs in and lists. Answered by [`Reply::Tested`]. Changes nothing there unless `write` names
    /// a folder, which the user has agreed to: then a small file is sent, read back and deleted.
    Test {
        id: ServerId,
        write: Option<RemotePath>,
    },
}

/// Up is earlier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueueStep {
    Earlier,
    Later,
}

/// A web link to look at, with the browser's sign-in if it came from one.
#[derive(Clone, PartialEq, Eq)]
pub struct LinkRequest {
    pub url: String,
    pub browser: Option<BrowserContext>,
}

/// Without the link.
impl fmt::Debug for LinkRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkRequest")
            .field("browser", &self.browser)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct OfferedLink(pub String);

impl fmt::Debug for OfferedLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OfferedLink(..)")
    }
}

/// The answer to a [`Command`]: [`Reply::Done`] unless the command names another.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Done,
    Probed(Box<Probed>),
    Started(DownloadId),
    /// Whether the file was there to show.
    Shown(bool),
    /// `None` if the drive can't say.
    FreeSpace(Option<u64>),
    /// The link that now waits, or `None` if it isn't one the app takes.
    Offered(Option<LinkId>),
    Source(Box<SourceSummary>),
    Plan(Arc<UploadPlan>),
    /// Where the unfinished file still is, if it wasn't deleted.
    Stopped(Option<RemotePath>),
    Listing(Listing),
    Server(ServerId),
    Tested(Box<ServerTest>),
    Connected(ServerId, Box<ServerTest>),
}

/// What checking a link found.
#[derive(Debug, Clone, PartialEq)]
pub struct Probed {
    pub probe: Probe,
    /// A failed download that looks to be of the same file, to offer to go on with. Only a guess:
    /// [`Command::Relink`] compares the bytes.
    pub failed_match: Option<DownloadId>,
}

// --- events -------------------------------------------------------------------------------------

/// Everything the window shows, as of one moment.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    /// The number of the last change that is in it.
    pub number: u64,
    /// The unfinished ones, the first started first.
    pub downloads: Vec<Download>,
    /// The finished ones, newest first. None of them is in `downloads`.
    pub history: Vec<FinishedDownload>,
    pub networks: NetworkList,
    pub settings: SettingsView,
    /// Bytes received over each network, in the period its data limit goes by.
    pub usage: BTreeMap<NetworkId, u64>,
    /// Links waiting to be looked at, oldest first. The window shows the newest.
    pub links: Vec<PendingLink>,
    pub notices: Vec<Notice>,
    /// The saved servers, by name.
    pub servers: Vec<ServerView>,
    pub browser: BrowserAccess,
}

/// Whether the browser extension can reach the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrowserAccess {
    /// Not yet, or not any more.
    #[default]
    Closed,
    Open {
        port: u16,
    },
    /// Other programs have all the ports it could be reached at. The engine keeps trying.
    PortsTaken,
}

/// This computer's networks, without the hidden ones: their names are in the settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkList {
    /// The last list there was. `None` until the first look is done.
    pub found: Option<Vec<NetworkInterface>>,
    /// Why the last look failed, if it did.
    pub error: Option<Error>,
    /// Connections can be tied to one network. If not, the system picks the way for all of them,
    /// and the window says so.
    pub can_pin: bool,
}

impl Default for NetworkList {
    fn default() -> Self {
        Self {
            found: None,
            error: None,
            can_pin: true,
        }
    }
}

/// One link waiting to be looked at. Unique for as long as the app runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LinkId(pub u64);

/// One from the browser that could start by itself never shows here. So the window comes forward for
/// each new one.
#[derive(Clone, PartialEq)]
pub struct PendingLink {
    pub id: LinkId,
    pub url: String,
    /// What the look at it found, for one from the browser. Don't look again: some links work only
    /// once, and the window doesn't have the sign-in.
    pub probe: Option<Probe>,
    /// Why it couldn't start by itself, if it was to.
    pub problem: Option<Error>,
    /// The browser it came from.
    pub from_browser: Option<String>,
    /// Whose sign-in came with it. The sign-in itself stays in the engine.
    pub signed_in_to: Option<String>,
    /// As for [`Probed::failed_match`].
    pub failed_match: Option<DownloadId>,
}

/// Without the link.
impl fmt::Debug for PendingLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingLink")
            .field("id", &self.id)
            .field("from_browser", &self.from_browser)
            .field("problem", &self.problem)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NoticeId(pub u64);

/// Something to tell the user that belongs to no download: a damaged settings file, or a saved
/// download that can't be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub id: NoticeId,
    pub text: String,
}

/// One thing that changed. Each stands for the new state, not for the difference, but for a
/// download's blocks.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// A new download, whole, or what changed of one. At most every 200 ms for each, unless the
    /// user did something.
    Download(Box<DownloadUpdate>),
    /// An unfinished download is gone.
    Removed(DownloadId),
    /// A download is complete: it goes from the unfinished ones to the top of the finished ones.
    Finished(Box<FinishedDownload>),
    /// The finished ones, all of them.
    History(Vec<FinishedDownload>),
    Networks(NetworkList),
    Settings(Box<SettingsView>),
    /// At most every 2 seconds.
    Usage(BTreeMap<NetworkId, u64>),
    Links(Vec<PendingLink>),
    Notices(Vec<Notice>),
    Servers(Vec<ServerView>),
    Browser(BrowserAccess),
}

#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    /// Replaces everything. Always the first; another may come at any time, such as to a window
    /// that fell too far behind for the changes to be kept.
    Snapshot(Box<Snapshot>),
    Change {
        /// One more than that of the change before.
        number: u64,
        change: Change,
    },
}

/// The window's copy of the engine's state.
#[derive(Debug, Default)]
pub struct Mirror {
    held: Option<Snapshot>,
}

impl Mirror {
    /// `None` until the first snapshot.
    pub fn state(&self) -> Option<&Snapshot> {
        self.held.as_ref()
    }

    /// Takes in an event. After [`Applied::NeedsSnapshot`] nothing has changed, and nothing will
    /// until a snapshot comes: ask for a new stream with [`EngineHandle::events`].
    pub fn apply(&mut self, event: EngineEvent) -> Applied {
        let (number, change) = match event {
            EngineEvent::Snapshot(snapshot) => {
                self.held = Some(*snapshot);
                return Applied::Yes;
            }
            EngineEvent::Change { number, change } => (number, change),
        };
        let Some(held) = &mut self.held else {
            return Applied::NeedsSnapshot;
        };
        if number <= held.number {
            return Applied::Stale;
        }
        if held.number.checked_add(1) != Some(number) || !held.take(change) {
            return Applied::NeedsSnapshot;
        }
        held.number = number;
        Applied::Yes
    }
}

impl Snapshot {
    pub fn download(&self, id: DownloadId) -> Option<&Download> {
        self.downloads.iter().find(|download| download.id() == id)
    }

    /// Whether closing the window should leave the app in the tray, for the browser to reach it.
    pub fn stays_for_browser(&self) -> bool {
        self.browser != BrowserAccess::Closed && self.settings.settings.browser_extension_used
    }

    /// False if something before it is missing, and then nothing has changed.
    fn take(&mut self, change: Change) -> bool {
        match change {
            Change::Download(update) => return self.take_update(*update),
            Change::Removed(id) => self.downloads.retain(|download| download.id() != id),
            Change::Finished(finished) => {
                let id = finished.info.id;
                self.downloads.retain(|download| download.id() != id);
                self.history.retain(|other| other.info.id != id);
                self.history.insert(0, *finished);
            }
            Change::History(history) => self.history = history,
            Change::Networks(networks) => self.networks = networks,
            Change::Settings(settings) => self.settings = *settings,
            Change::Usage(usage) => self.usage = usage,
            Change::Links(links) => self.links = links,
            Change::Notices(notices) => self.notices = notices,
            Change::Servers(servers) => self.servers = servers,
            Change::Browser(browser) => self.browser = browser,
        }
        true
    }

    fn take_update(&mut self, update: DownloadUpdate) -> bool {
        let id = update.info.id;
        // One that is finished never comes back.
        if self.history.iter().any(|finished| finished.info.id == id) {
            return true;
        }
        let at = self.downloads.iter().position(|held| held.id() == id);
        let mut held = at.map(|at| self.downloads.remove(at));
        let applied = update.apply_to(&mut held);
        if let Some(download) = held {
            let started = download.info.started_at;
            let at = at.unwrap_or_else(|| {
                self.downloads
                    .partition_point(|other| other.info.started_at <= started)
            });
            self.downloads.insert(at, download);
        }
        applied != Applied::NeedsSnapshot
    }
}

// --- the handle ---------------------------------------------------------------------------------

/// What is behind an [`EngineHandle`]: the engine, or a stand-in for the window's tests.
///
/// Any thread may call it, and no call blocks.
pub trait EngineApi: Send + Sync {
    /// The command is in line when this returns: commands are taken up in the order they were sent,
    /// though a slow one doesn't hold up the next. Dropping the future doesn't take it back, it
    /// only leaves the answer unheard.
    fn send(&self, command: Command) -> BoxFuture<'static, Result<Reply, Error>>;

    /// A new stream, beginning with a snapshot. Whatever happens after the call is in it. Any
    /// number may be open, each with the same numbers.
    fn events(&self) -> EventStream;

    /// Pauses what runs, saves it all, and ends the engine. Ready once that is done; again, it is
    /// ready with the first. Commands sent later fail. The caller decides how long it waits.
    fn shutdown(&self) -> BoxFuture<'static, ()>;
}

/// The engine, for whoever talks to it. Cheap to clone. Dropping the last one doesn't end it: see
/// [`Self::shutdown`].
#[derive(Clone)]
pub struct EngineHandle(Arc<dyn EngineApi>);

impl EngineHandle {
    pub fn new(engine: impl EngineApi + 'static) -> Self {
        Self(Arc::new(engine))
    }

    /// See [`EngineApi::send`].
    pub fn send(&self, command: Command) -> BoxFuture<'static, Result<Reply, Error>> {
        self.0.send(command)
    }

    /// See [`EngineApi::events`].
    pub fn events(&self) -> EventStream {
        self.0.events()
    }

    /// See [`EngineApi::shutdown`].
    pub fn shutdown(&self) -> BoxFuture<'static, ()> {
        self.0.shutdown()
    }

    /// For [`Command::Probe`].
    pub fn probe(&self, link: LinkRequest) -> BoxFuture<'static, Result<Probed, Error>> {
        self.ask(Command::Probe(link), |reply| match reply {
            Reply::Probed(probed) => Some(*probed),
            _ => None,
        })
    }

    /// For [`Command::Start`].
    pub fn start(
        &self,
        request: StartRequest,
        link: Option<LinkId>,
    ) -> BoxFuture<'static, Result<DownloadId, Error>> {
        let request = Box::new(request);
        self.ask(Command::Start { request, link }, |reply| match reply {
            Reply::Started(id) => Some(id),
            _ => None,
        })
    }

    /// For [`Command::FreeSpace`].
    pub fn free_space(&self, folder: PathBuf) -> BoxFuture<'static, Result<Option<u64>, Error>> {
        self.ask(Command::FreeSpace(folder), |reply| match reply {
            Reply::FreeSpace(bytes) => Some(bytes),
            _ => None,
        })
    }

    /// For [`Command::LookAtSource`].
    pub fn look_at_source(
        &self,
        path: PathBuf,
    ) -> BoxFuture<'static, Result<SourceSummary, Error>> {
        self.ask(Command::LookAtSource(path), |reply| match reply {
            Reply::Source(source) => Some(*source),
            _ => None,
        })
    }

    /// For [`Command::StartUpload`].
    pub fn start_upload(
        &self,
        request: UploadRequest,
    ) -> BoxFuture<'static, Result<DownloadId, Error>> {
        self.ask(
            Command::StartUpload(Box::new(request)),
            |reply| match reply {
                Reply::Started(id) => Some(id),
                _ => None,
            },
        )
    }

    /// For [`Command::StopUpload`].
    pub fn stop_upload(
        &self,
        id: DownloadId,
        leftover: Leftover,
    ) -> BoxFuture<'static, Result<Option<RemotePath>, Error>> {
        self.ask(Command::StopUpload { id, leftover }, |reply| match reply {
            Reply::Stopped(left) => Some(left),
            _ => None,
        })
    }

    /// For [`Command::UploadPlan`].
    pub fn upload_plan(
        &self,
        id: DownloadId,
    ) -> BoxFuture<'static, Result<Arc<UploadPlan>, Error>> {
        self.ask(Command::UploadPlan(id), |reply| match reply {
            Reply::Plan(plan) => Some(plan),
            _ => None,
        })
    }

    /// For [`Command::ListRemote`].
    pub fn list_remote(&self, place: ServerPlace) -> BoxFuture<'static, Result<Listing, Error>> {
        self.ask(Command::ListRemote(place), |reply| match reply {
            Reply::Listing(listing) => Some(listing),
            _ => None,
        })
    }

    /// For [`ServersCommand::Save`].
    pub fn save_server(
        &self,
        id: Option<ServerId>,
        draft: ServerDraft,
    ) -> BoxFuture<'static, Result<ServerId, Error>> {
        let draft = Box::new(draft);
        let command = Command::Servers(ServersCommand::Save { id, draft });
        self.ask(command, |reply| match reply {
            Reply::Server(id) => Some(id),
            _ => None,
        })
    }

    /// For [`ServersCommand::Connect`].
    pub fn connect_server(
        &self,
        id: Option<ServerId>,
        draft: ServerDraft,
    ) -> BoxFuture<'static, Result<(ServerId, ServerTest), Error>> {
        let draft = Box::new(draft);
        let command = Command::Servers(ServersCommand::Connect { id, draft });
        self.ask(command, |reply| match reply {
            Reply::Connected(id, test) => Some((id, *test)),
            _ => None,
        })
    }

    /// For [`ServersCommand::Test`].
    pub fn test_server(
        &self,
        id: ServerId,
        write: Option<RemotePath>,
    ) -> BoxFuture<'static, Result<ServerTest, Error>> {
        let command = Command::Servers(ServersCommand::Test { id, write });
        self.ask(command, |reply| match reply {
            Reply::Tested(test) => Some(*test),
            _ => None,
        })
    }

    fn ask<T: 'static>(
        &self,
        command: Command,
        read: fn(Reply) -> Option<T>,
    ) -> BoxFuture<'static, Result<T, Error>> {
        let reply = self.send(command);
        Box::pin(async move {
            read(reply.await?).ok_or_else(|| Error::other("The engine gave the wrong answer"))
        })
    }
}

/// What a command gets once the engine is gone.
pub fn engine_is_gone() -> Error {
    Error::new(ErrorKind::Other, "Multi Streams is closing")
}

/// Where an [`EventStream`] gets its events.
pub trait EventSource: Send {
    /// As a `Stream`'s: `None` once the engine has ended, and the waker is woken when there is more.
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<EngineEvent>>;
}

/// The engine's events. Dropping it ends it.
pub struct EventStream(Box<dyn EventSource>);

impl EventStream {
    pub fn new(source: impl EventSource + 'static) -> Self {
        Self(Box::new(source))
    }

    /// The next one, or `None` once the engine has ended. Dropping the future loses nothing.
    pub async fn next(&mut self) -> Option<EngineEvent> {
        poll_fn(|cx| self.0.poll_next(cx)).await
    }

    /// The next one if it is there already.
    pub fn try_next(&mut self) -> Option<EngineEvent> {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        match self.0.poll_next(&mut cx) {
            Poll::Ready(event) => event,
            Poll::Pending => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::{download, finished};

    fn update(download: &Download) -> Change {
        Change::Download(Box::new(DownloadUpdate {
            seq: download.seq,
            info: download.info.clone(),
            transfer: download.transfer.clone(),
            total_blocks: download.transfer.block_count(),
        }))
    }

    fn mirror(downloads: Vec<Download>, number: u64) -> Mirror {
        let mut mirror = Mirror::default();
        let snapshot = Snapshot {
            number,
            downloads,
            ..Snapshot::default()
        };
        let applied = mirror.apply(EngineEvent::Snapshot(Box::new(snapshot)));
        assert_eq!(applied, Applied::Yes);
        mirror
    }

    #[test]
    fn changes_are_taken_in_order_and_a_gap_asks_for_a_snapshot() {
        let change = |number| EngineEvent::Change {
            number,
            change: Change::Usage(BTreeMap::from([("Wi-Fi".into(), number)])),
        };
        assert_eq!(Mirror::default().apply(change(1)), Applied::NeedsSnapshot);

        let mut mirror = mirror(vec![], 5);
        assert_eq!(mirror.apply(change(5)), Applied::Stale);
        assert_eq!(mirror.apply(change(6)), Applied::Yes);
        assert_eq!(mirror.apply(change(8)), Applied::NeedsSnapshot);
        // Not until the gap is filled.
        assert_eq!(mirror.apply(change(9)), Applied::NeedsSnapshot);
        assert_eq!(mirror.state().unwrap().usage["Wi-Fi"], 6);
        assert_eq!(mirror.apply(change(7)), Applied::Yes);
    }

    #[test]
    fn downloads_come_in_order_change_and_finish() {
        let (first, second, third) = (download(1, 10), download(2, 20), download(3, 30));
        let mut mirror = mirror(vec![first.clone(), third.clone()], 0);
        let mut number = 0;
        let mut apply = |mirror: &mut Mirror, change| {
            number += 1;
            mirror.apply(EngineEvent::Change { number, change })
        };
        assert_eq!(apply(&mut mirror, update(&second)), Applied::Yes);
        let mut newer = first.clone();
        newer.seq += 1;
        newer.info.bytes_downloaded = 1;
        assert_eq!(apply(&mut mirror, update(&newer)), Applied::Yes);
        let ids = |mirror: &Mirror| -> Vec<_> {
            let state = mirror.state().unwrap();
            state.downloads.iter().map(Download::id).collect()
        };
        assert_eq!(ids(&mirror), [first.id(), second.id(), third.id()]);
        assert_eq!(mirror.state().unwrap().download(first.id()), Some(&newer));

        let done = Change::Finished(Box::new(finished(&second)));
        assert_eq!(apply(&mut mirror, done), Applied::Yes);
        // A late update doesn't bring it back.
        assert_eq!(apply(&mut mirror, update(&second)), Applied::Yes);
        assert_eq!(ids(&mirror), [first.id(), third.id()]);
        assert_eq!(mirror.state().unwrap().history.len(), 1);

        assert_eq!(
            apply(&mut mirror, Change::Removed(third.id())),
            Applied::Yes
        );
        assert_eq!(ids(&mirror), [first.id()]);
    }

    #[test]
    fn a_missed_update_of_one_download_changes_nothing() {
        let held = download(1, 10);
        let mut mirror = mirror(vec![held.clone()], 0);
        // Only some of its blocks, two updates on.
        let mut partial = held.clone();
        partial.seq += 2;
        let mut change = update(&partial);
        if let Change::Download(update) = &mut change
            && let crate::state::Transfer::Http(http) = &mut update.transfer
        {
            http.blocks.pop();
        }
        let event = EngineEvent::Change { number: 1, change };
        assert_eq!(mirror.apply(event), Applied::NeedsSnapshot);
        assert_eq!(mirror.state().unwrap().downloads, [held]);
        assert_eq!(mirror.state().unwrap().number, 0);
    }

    #[test]
    fn commands_show_no_link_when_logged() {
        let secret = "https://a.test/?token=secret".to_owned();
        let link = LinkRequest {
            url: secret.clone(),
            browser: None,
        };
        for command in [
            Command::Probe(link.clone()),
            Command::Relink {
                id: DownloadId::from_random_bytes([0; 16]),
                link,
                force: false,
            },
            Command::OfferLink(OfferedLink(secret.clone())),
            Command::Answer {
                id: DownloadId::from_random_bytes([0; 16]),
                question: QuestionId(1),
                answer: Answer::LogIn {
                    user: "me".into(),
                    password: crate::state::Secret::new("secret"),
                    remember: false,
                },
            },
            Command::Servers(ServersCommand::Save {
                id: None,
                draft: Box::new(ServerDraft {
                    name: "PS5".into(),
                    address: crate::remote::ServerAddress::ftp("127.0.0.1", 2121),
                    password: Some(crate::settings::PasswordChange::Set(
                        crate::state::Secret::new("secret"),
                    )),
                    start_folder: RemotePath::ROOT,
                    files_at_once: FilesAtOnce::Auto,
                }),
            }),
        ] {
            let text = format!("{command:?}");
            assert!(!text.contains("secret"), "{text}");
        }
        let link = PendingLink {
            id: LinkId(1),
            url: secret,
            probe: None,
            problem: None,
            from_browser: None,
            signed_in_to: None,
            failed_match: None,
        };
        assert!(!format!("{link:?}").contains("secret"));
    }
}
