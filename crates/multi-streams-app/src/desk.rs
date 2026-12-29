//! What the window shows and everything it can do, without drawing any of it.
//!
//! The engine owns the truth: a [`Mirror`] of it is all that is held here. Nothing here waits. An
//! answer comes back as a task on the window's thread, and work that blocks goes to another.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroU8;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{App, AppContext as _, ClipboardItem, Context, EventEmitter, Task};
use multi_streams_types::clock::Clock;
use multi_streams_types::combine::{FlowChangeKind, FlowSample, FlowTracker};
use multi_streams_types::display_path::accepted_link;
use multi_streams_types::engine::{
    Change, Command, EngineEvent, EngineHandle, LinkId, Mirror, NoticeId, OfferedLink, QueueStep,
    Reply, Snapshot,
};
use multi_streams_types::error::Error;
use multi_streams_types::format::{format_speed, link_without_login};
use multi_streams_types::ids::{DownloadId, NetworkId, ServerId};
use multi_streams_types::protocol::{Direction, Protocol};
use multi_streams_types::remote::{FilesAtOnce, ServerView};
use multi_streams_types::schedule::{TimeStyle, TimeZone, schedule_message, schedule_window};
use multi_streams_types::search::SearchQuery;
use multi_streams_types::settings::SettingsPatch;
use multi_streams_types::shell::Shell;
use multi_streams_types::state::{Applied, DownloadStatus, Settings, SpeedUnit, Streams, Theme};

use crate::actions::Action;
use crate::item::{Item, Now, plain};
use crate::listing::{Filter, Listing};
use crate::look::{Contrast, Design, Look};
use crate::networks::Faces;

/// What Windows can be told about the app. All of it is off until the user switches it on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Entry {
    /// Opening `multistreams://` links, which start the app.
    Links,
    /// Starting with Windows.
    Startup,
}

/// Every call blocks.
pub trait Registration: Send + Sync {
    fn is_on(&self, entry: Entry) -> Result<bool, Error>;
    fn set(&self, entry: Entry, on: bool) -> Result<(), Error>;
    fn add_shortcut(&self) -> Result<(), Error>;
}

/// Everything outside the window. Tests put pretend ones in.
#[derive(Clone)]
pub struct Parts {
    pub engine: EngineHandle,
    pub shell: Arc<dyn Shell>,
    pub clock: Arc<dyn Clock>,
    pub zone: Arc<dyn TimeZone + Send + Sync>,
    pub style: TimeStyle,
    /// Where downloads go until the user picks a folder.
    pub downloads_folder: PathBuf,
    /// The user's own folder, shown as `~`.
    pub home: String,
    pub registration: Option<Arc<dyn Registration>>,
    /// Where the browser's extension is put for the user.
    pub extension_folder: PathBuf,
    /// The colours of Windows' high contrast mode, while that is on.
    pub contrast: fn() -> Option<Contrast>,
    pub version: String,
    /// How long after the last key a pasted link is looked at.
    pub probe_after: Duration,
    /// The text that was copied last. What the user really has there is nothing for a test.
    pub copied: fn(&App) -> Option<String>,
}

/// Something the window has to open.
#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    Problem {
        title: String,
        text: String,
    },
    /// The form for a new download, in place of this failed one.
    DownloadAgain {
        id: DownloadId,
        link: String,
    },
    FixLink {
        id: DownloadId,
        forced: bool,
    },
    Confirm(Confirm),
    /// The upload's own question.
    Answer(DownloadId),
    StopUploads(Vec<DownloadId>),
    CheckUpload(DownloadId),
    ShowFiles(DownloadId),
    /// The form for a new upload, with these to send.
    Upload(Vec<PathBuf>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removal {
    Cancel,
    Remove,
    Recycle,
    ClearHistory,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Confirm {
    pub removal: Removal,
    pub ids: Vec<DownloadId>,
    /// How many of them failed, and so lose the part they have.
    pub failed: usize,
    /// How many of them are uploads, of which no file goes.
    pub uploads: usize,
    /// The unfinished files that they have on a server, which stay there.
    pub left_there: Vec<String>,
}

/// What can be picked while a transfer runs: the streams of a download, the files at once of an
/// upload.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pick {
    Streams(Streams),
    Files(FilesAtOnce),
}

impl Pick {
    fn of(item: Item<'_>) -> Option<Self> {
        if let Some(upload) = item.upload() {
            return Some(Self::Files(upload.progress.as_ref()?.files_at_once));
        }
        item.http()?.streams_per_network.map(Self::Streams)
    }
}

#[derive(Clone, Copy)]
struct Asked {
    pick: Pick,
    /// Which pick it was. Answers to earlier ones mean nothing.
    number: u64,
    is_answered: bool,
}

pub struct Desk {
    pub parts: Parts,
    mirror: Mirror,
    /// Shown until the engine's first snapshot.
    nothing: Snapshot,
    listing: Listing,
    filter: Filter,
    search: SearchQuery,
    /// Ticked, for actions on several.
    chosen: BTreeSet<DownloadId>,
    /// The row the keyboard is on, which the details show.
    current: Option<DownloadId>,
    /// Where a range of rows began.
    anchor: Option<DownloadId>,
    working: BTreeMap<DownloadId, Action>,
    /// What was picked and the engine doesn't show yet.
    asked: BTreeMap<DownloadId, Asked>,
    free: Option<u64>,
    room: Option<Room>,
    flow: FlowTracker,
    /// What was last told aloud: a network that joined, a download that finished.
    news: Option<String>,
    news_number: u64,
    look: Design,
    has_stopped: bool,
    _events: Option<Task<()>>,
}

impl EventEmitter<Ask> for Desk {}

/// The last question for the free space. A drive that is off can take long to answer, and each
/// question keeps a thread of the engine's until then.
struct Room {
    folder: PathBuf,
    is_answered: bool,
    /// Something has changed since it was asked.
    is_outdated: bool,
}

/// How long a speed change stays on screen.
const NEWS_LASTS: Duration = Duration::from_millis(2000);

impl Desk {
    pub fn new(parts: Parts, cx: &mut Context<Self>) -> Self {
        let mut desk = Self {
            parts,
            mirror: Mirror::default(),
            nothing: Snapshot::default(),
            listing: Listing::default(),
            filter: Filter::All,
            search: SearchQuery::new(""),
            chosen: BTreeSet::new(),
            current: None,
            anchor: None,
            working: BTreeMap::new(),
            asked: BTreeMap::new(),
            free: None,
            room: None,
            flow: FlowTracker::default(),
            news: None,
            news_number: 0,
            look: Design::default(),
            has_stopped: false,
            _events: None,
        };
        desk._events = Some(desk.listen(cx));
        desk
    }

    // --- the engine's news ----------------------------------------------------------------------

    fn listen(&self, cx: &mut Context<Self>) -> Task<()> {
        let engine = self.parts.engine.clone();
        cx.spawn(async move |this, cx| {
            loop {
                // The first event of a stream is a whole snapshot.
                let mut events = engine.events();
                loop {
                    let Some(first) = events.next().await else {
                        let _ = this.update(cx, |desk, cx| {
                            desk.has_stopped = true;
                            cx.notify();
                        });
                        return;
                    };
                    // Whatever has piled up is drawn once.
                    let mut batch = vec![first];
                    while batch.len() < 256
                        && let Some(event) = events.try_next()
                    {
                        batch.push(event);
                    }
                    match this.update(cx, |desk, cx| desk.take(batch, cx)) {
                        Ok(Applied::NeedsSnapshot) => break,
                        Ok(_) => {}
                        Err(_) => return,
                    }
                }
            }
        })
    }

    fn take(&mut self, batch: Vec<EngineEvent>, cx: &mut Context<Self>) -> Applied {
        // What decides a row's place. Everything else of a download only redraws it.
        let place = |state: Option<&Snapshot>, id: DownloadId| {
            let status = &state?.download(id)?.info.status;
            let order = match status {
                DownloadStatus::Queued { place, .. } => *place,
                _ => 0,
            };
            let asks = Item::Live(state?.download(id)?).question().is_some();
            Some((std::mem::discriminant(status), order, asks))
        };
        let look = |desk: &Self| (desk.settings().theme, desk.settings().look);
        let look_before = look(self);
        let mut result = Applied::Yes;
        let (mut relist, mut current_changed, mut new_room) = (false, false, false);
        for event in batch {
            let mut checked = None;
            match &event {
                EngineEvent::Snapshot(_) => (relist, new_room) = (true, true),
                EngineEvent::Change { change, .. } => match change {
                    Change::Download(update) => {
                        let id = update.info.id;
                        current_changed |= self.current == Some(id);
                        checked = Some((id, place(self.mirror.state(), id)));
                    }
                    Change::Finished(finished) => {
                        let name = plain(&finished.info.file_name);
                        let past = Item::Past(finished);
                        let news = if past.is_unsure() {
                            format!("Uploaded, but something may be missing: {name}")
                        } else if past.is_upload() {
                            format!("Uploaded: {name}")
                        } else {
                            format!("Download complete: {name}")
                        };
                        self.tell(news, cx);
                        (relist, new_room) = (true, true);
                    }
                    Change::Removed(_) | Change::History(_) => (relist, new_room) = (true, true),
                    _ => {}
                },
            }
            result = self.mirror.apply(event);
            if let Some((id, before)) = checked {
                self.settle_asked(id);
                relist |= before != place(self.mirror.state(), id);
            }
            if result == Applied::NeedsSnapshot {
                break;
            }
        }
        if relist {
            self.relist();
        }
        if current_changed {
            self.follow_flow(cx);
        }
        // Where nothing could be told, only the clock asks again.
        let is_asked = |room: &Room| room.folder == self.destination();
        if new_room || !self.room.as_ref().is_some_and(is_asked) {
            self.look_for_room(cx);
        }
        if look_before != look(self) {
            self.look = Design::chosen(self.settings().look);
            self.show_look(cx);
        }
        cx.notify();
        result
    }

    /// Forgets what was picked once the engine shows it, or has answered and shows something else.
    fn settle_asked(&mut self, id: DownloadId) {
        let Some(asked) = self.asked.get(&id) else {
            return;
        };
        let now = self.find(id).and_then(Pick::of);
        if asked.is_answered || now == Some(asked.pick) {
            self.asked.remove(&id);
        }
    }

    /// Makes the rows anew, and keeps the keyboard's row and the ticks to what exists.
    fn relist(&mut self) {
        let was_at = self.current.and_then(|id| self.listing.place_of(id));
        let state = self.mirror.state().unwrap_or(&self.nothing);
        self.listing = Listing::new(state, self.filter, &self.search);
        let shown: BTreeSet<DownloadId> = self.listing.ids().collect();
        self.chosen.retain(|id| shown.contains(id));
        let exists = self.current.is_some_and(|id| self.find(id).is_some());
        if !exists {
            self.current = self.listing.nearest(was_at.unwrap_or(0), true);
            self.flow = FlowTracker::default();
        }
    }

    /// Notices when a network starts or stops contributing to the download on show.
    fn follow_flow(&mut self, cx: &mut Context<Self>) {
        let held = self.current.and_then(|id| self.state().download(id));
        let samples: Vec<FlowSample> = match held {
            Some(held) if held.info.status == DownloadStatus::Downloading => held
                .by_network()
                .iter()
                .map(|group| FlowSample {
                    network: group.network.id.clone(),
                    bytes_per_second: group.network.speed,
                    active: group.is_active(),
                })
                .collect(),
            _ => {
                self.flow = FlowTracker::default();
                return;
            }
        };
        let now = self.parts.clock.wall().max(0) as u64;
        let changes = self.flow.sample(&samples, now);
        let faces = self.faces();
        let unit = self.settings().speed_unit;
        for change in changes {
            let face = faces.get(&change.network);
            let Some(face) = face.filter(|face| !face.hidden) else {
                continue;
            };
            let speed = format_speed(change.bytes_per_second, unit);
            let news = match change.kind {
                FlowChangeKind::Joined => format!("{} joined: +{speed}", face.name),
                FlowChangeKind::Dropped => format!("{} dropped out: −{speed}", face.name),
            };
            self.tell(news, cx);
        }
    }

    fn tell(&mut self, news: String, cx: &mut Context<Self>) {
        self.news = Some(news);
        self.news_number += 1;
        let number = self.news_number;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NEWS_LASTS).await;
            let _ = this.update(cx, |desk, cx| {
                if desk.news_number == number {
                    desk.news = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // --- reading --------------------------------------------------------------------------------

    pub fn state(&self) -> &Snapshot {
        self.mirror.state().unwrap_or(&self.nothing)
    }

    /// Whether the engine has said anything yet.
    pub fn parts(&self) -> &Parts {
        &self.parts
    }

    pub fn home(&self) -> &str {
        &self.parts.home
    }

    pub fn is_ready(&self) -> bool {
        self.mirror.state().is_some()
    }

    pub fn has_stopped(&self) -> bool {
        self.has_stopped
    }

    pub fn settings(&self) -> &Settings {
        &self.state().settings.settings
    }

    pub fn unit(&self) -> SpeedUnit {
        self.settings().speed_unit
    }

    pub fn listing(&self) -> &Listing {
        &self.listing
    }

    pub fn filter(&self) -> Filter {
        self.filter
    }

    pub fn search(&self) -> &SearchQuery {
        &self.search
    }

    pub fn chosen(&self) -> &BTreeSet<DownloadId> {
        &self.chosen
    }

    pub fn current(&self) -> Option<DownloadId> {
        self.current
    }

    pub fn news(&self) -> Option<&str> {
        self.news.as_deref()
    }

    pub fn free(&self) -> Option<u64> {
        self.free
    }

    pub fn design(&self) -> Design {
        self.look
    }

    pub fn working(&self, id: DownloadId) -> Option<Action> {
        self.working.get(&id).copied()
    }

    pub fn asked_streams(&self, id: DownloadId) -> Option<Streams> {
        match self.asked.get(&id)?.pick {
            Pick::Streams(streams) => Some(streams),
            Pick::Files(_) => None,
        }
    }

    pub fn asked_files(&self, id: DownloadId) -> Option<FilesAtOnce> {
        match self.asked.get(&id)?.pick {
            Pick::Files(files) => Some(files),
            Pick::Streams(_) => None,
        }
    }

    pub fn servers(&self) -> &[ServerView] {
        &self.state().servers
    }

    pub fn server(&self, id: ServerId) -> Option<&ServerView> {
        self.servers().iter().find(|server| server.id == id)
    }

    /// The server the newest upload went to, or the first one there is.
    pub fn last_server(&self) -> Option<ServerId> {
        let state = self.state();
        let live = state.downloads.iter().map(Item::Live);
        let past = state.history.iter().map(Item::Past);
        let used = live.chain(past).filter_map(|item| {
            let id = item.upload()?.server?;
            self.server(id)?;
            Some((item.info().started_at, id))
        });
        used.max_by_key(|(at, _)| *at)
            .map(|(_, id)| id)
            .or_else(|| Some(self.servers().first()?.id))
    }

    /// Whether any download, and whether any upload, is running or waits for its turn.
    pub fn at_work(&self) -> (bool, bool) {
        let mut found = (false, false);
        for held in &self.state().downloads {
            use DownloadStatus::{Downloading, Queued};
            if matches!(held.info.status, Downloading | Queued { .. }) {
                match held.info.direction {
                    Direction::Download => found.0 = true,
                    Direction::Upload => found.1 = true,
                }
            }
        }
        found
    }

    /// The first upload in the list that asks something.
    pub fn asking(&self) -> Option<Item<'_>> {
        let mut live = self.state().downloads.iter().map(Item::Live);
        live.find(|item| item.question().is_some())
    }

    pub fn find(&self, id: DownloadId) -> Option<Item<'_>> {
        let state = self.state();
        let past = || state.history.iter().find(|held| held.info.id == id);
        state
            .download(id)
            .map(Item::Live)
            .or_else(|| past().map(Item::Past))
    }

    pub fn current_item(&self) -> Option<Item<'_>> {
        self.find(self.current?)
    }

    pub fn items(&self, ids: &[DownloadId]) -> Vec<Item<'_>> {
        // Looking for each means going through all there are.
        const FEW: usize = 8;
        if ids.len() <= FEW {
            return ids.iter().filter_map(|id| self.find(*id)).collect();
        }
        let state = self.state();
        let past = state.history.iter().map(Item::Past);
        // Of two with one id the later stands, which is the live one, as in `find`.
        let all = past.chain(state.downloads.iter().map(Item::Live));
        let all: HashMap<_, _> = all.map(|item| (item.info().id, item)).collect();
        ids.iter().filter_map(|id| all.get(id).copied()).collect()
    }

    /// The ticked ones in the order of the list or, with none, the keyboard's row.
    pub fn targets(&self) -> Vec<DownloadId> {
        if self.chosen.is_empty() {
            let current = self.current.into_iter();
            return current
                .filter(|id| self.listing.place_of(*id).is_some())
                .collect();
        }
        self.listing
            .ids()
            .filter(|id| self.chosen.contains(id))
            .collect()
    }

    pub fn faces(&self) -> Faces {
        Faces::new(self.state(), self.look)
    }

    pub fn now(&self) -> Now<'_> {
        Now {
            wall: self.parts.clock.wall(),
            zone: &*self.parts.zone,
            style: self.parts.style,
        }
    }

    pub fn schedule_message(&self) -> Option<String> {
        let now = self.now();
        schedule_message(
            &self.settings().download_schedule,
            now.wall,
            now.zone,
            now.style,
        )
    }

    /// What the schedule says while it holds downloads back.
    pub fn schedule_wait(&self) -> Option<String> {
        let schedule = &self.settings().download_schedule;
        let now = self.now();
        let open = schedule_window(schedule, now.wall, now.zone).is_allowed();
        if open { None } else { self.schedule_message() }
    }

    /// Where a new download goes.
    pub fn destination(&self) -> PathBuf {
        let settings = self.settings();
        settings
            .folder_for_new(&self.parts.downloads_folder)
            .to_owned()
    }

    pub fn has_running(&self) -> bool {
        let running = |status: &DownloadStatus| *status == DownloadStatus::Downloading;
        self.state()
            .downloads
            .iter()
            .any(|held| running(&held.info.status))
    }

    // --- the list -------------------------------------------------------------------------------

    pub fn set_filter(&mut self, filter: Filter, cx: &mut Context<Self>) {
        self.filter = filter;
        self.chosen.clear();
        self.relist();
        cx.notify();
    }

    pub fn set_search(&mut self, typed: &str, cx: &mut Context<Self>) {
        self.search = SearchQuery::new(typed);
        self.relist();
        cx.notify();
    }

    pub fn show(&mut self, id: DownloadId, cx: &mut Context<Self>) {
        if self.current != Some(id) {
            self.current = Some(id);
            self.flow = FlowTracker::default();
        }
        self.anchor = Some(id);
        cx.notify();
    }

    pub fn tick(&mut self, id: DownloadId, on: bool, cx: &mut Context<Self>) {
        if on {
            self.chosen.insert(id);
        } else {
            self.chosen.remove(&id);
        }
        self.anchor = Some(id);
        cx.notify();
    }

    pub fn tick_all(&mut self, ids: Vec<DownloadId>, on: bool, cx: &mut Context<Self>) {
        if on {
            self.chosen.extend(ids);
        } else {
            for id in ids {
                self.chosen.remove(&id);
            }
        }
        cx.notify();
    }

    /// Ticks everything from where the last choice was up to here.
    pub fn tick_up_to(&mut self, id: DownloadId, cx: &mut Context<Self>) {
        let from = self.anchor.or(self.current).unwrap_or(id);
        let places = (self.listing.place_of(from), self.listing.place_of(id));
        if let (Some(a), Some(b)) = places {
            let range = &self.listing.rows[a.min(b)..=a.max(b)];
            self.chosen = range.iter().filter_map(|row| row.id()).collect();
        }
        self.current = Some(id);
        self.anchor = Some(from);
        cx.notify();
    }

    pub fn clear_ticks(&mut self, cx: &mut Context<Self>) {
        self.chosen.clear();
        cx.notify();
    }

    /// Moves the keyboard's row by so many rows, headings left out.
    pub fn step(&mut self, by: isize, extend: bool, cx: &mut Context<Self>) {
        let at = self.current.and_then(|id| self.listing.place_of(id));
        let next = match at {
            Some(at) => self.listing.nearest(at.saturating_add_signed(by), by > 0),
            None => self.listing.nearest(0, true),
        };
        let Some(next) = next else { return };
        if extend {
            self.tick_up_to(next, cx);
        } else {
            self.show(next, cx);
        }
    }

    // --- doing ----------------------------------------------------------------------------------

    pub fn problem(&self, title: &str, error: &Error, cx: &mut Context<Self>) {
        cx.emit(Ask::Problem {
            title: title.into(),
            text: plain(error.user_text()),
        });
    }

    /// Sends a command, and shows a dialog if it is refused.
    pub fn send(&self, command: Command, title: &'static str, cx: &mut Context<Self>) {
        let answer = self.parts.engine.send(command);
        cx.spawn(async move |this, cx| {
            if let Err(error) = answer.await {
                let _ = this.update(cx, |desk, cx| desk.problem(title, &error, cx));
            }
        })
        .detach();
    }

    pub fn run(&mut self, action: Action, ids: Vec<DownloadId>, cx: &mut Context<Self>) {
        // It may have moved on since the button was drawn.
        let items = self.items(&ids).into_iter();
        let fitting = items.filter(|item| action.applies_to(*item));
        let ids: Vec<DownloadId> = fitting.map(|item| item.info().id).collect();
        let Some(&first) = ids.first() else { return };
        match action {
            Action::Pause => self.run_all(action, ids, Command::Pause, cx),
            Action::Resume | Action::Retry => self.run_all(action, ids, Command::Resume, cx),
            Action::StartNext => {
                // Each goes to the front, so the last one sent ends up first.
                for id in ids.into_iter().rev() {
                    self.send(Command::StartNext(id), action.failure(), cx);
                }
            }
            Action::MoveUp | Action::MoveDown => {
                let to = if action == Action::MoveUp {
                    QueueStep::Earlier
                } else {
                    QueueStep::Later
                };
                self.send(Command::MoveInQueue { id: first, to }, action.failure(), cx);
            }
            Action::FixLink | Action::RefreshLink => cx.emit(Ask::FixLink {
                id: first,
                forced: action == Action::RefreshLink,
            }),
            Action::DownloadAgain => {
                let link = self.find(first).map(|item| {
                    // Where it led may have been for once only, as signed links are.
                    let requested = item.http().and_then(|http| http.requested_url.clone());
                    requested.unwrap_or_else(|| item.info().url.clone())
                });
                // It stays in the list until the new one is started.
                if let Some(link) = link {
                    cx.emit(Ask::DownloadAgain { id: first, link });
                }
            }
            Action::Open => self.show_file(action, Command::Open(first), cx),
            Action::Reveal => self.show_file(action, Command::Reveal(first), cx),
            Action::CopyLink => {
                let links: Vec<String> = self
                    .items(&ids)
                    .iter()
                    .map(|item| match item.is_upload() {
                        // The web needs the login in a link; for a server it is kept apart.
                        true => link_without_login(&item.info().url),
                        false => item.info().url.clone(),
                    })
                    .collect();
                cx.write_to_clipboard(ClipboardItem::new_string(links.join("\n")));
            }
            Action::Answer => cx.emit(Ask::Answer(first)),
            Action::StopUpload => cx.emit(Ask::StopUploads(ids)),
            Action::CheckAgain => cx.emit(Ask::CheckUpload(first)),
            Action::ShowFiles => cx.emit(Ask::ShowFiles(first)),
            Action::UploadAgain => {
                let source = self.find(first).and_then(|item| item.upload()?.source());
                if let Some(source) = source.cloned() {
                    cx.emit(Ask::Upload(vec![source]));
                }
            }
            Action::Cancel => self.confirm(Removal::Cancel, ids, cx),
            Action::Remove => self.confirm(Removal::Remove, ids, cx),
            Action::Recycle => self.confirm(Removal::Recycle, ids, cx),
        }
    }

    pub fn confirm(&self, removal: Removal, ids: Vec<DownloadId>, cx: &mut Context<Self>) {
        cx.emit(Ask::Confirm(self.what_goes(removal, ids)));
    }

    pub fn what_goes(&self, removal: Removal, ids: Vec<DownloadId>) -> Confirm {
        let items = self.items(&ids);
        let count = |of: fn(&Item<'_>) -> bool| items.iter().filter(|item| of(item)).count();
        Confirm {
            removal,
            failed: count(|item| item.is_failed() && !item.is_upload()),
            uploads: count(|item| item.is_upload()),
            left_there: items.iter().flat_map(|item| item.left_there()).collect(),
            ids,
        }
    }

    /// All at once; the first failure is told.
    fn run_all(
        &mut self,
        action: Action,
        ids: Vec<DownloadId>,
        command: fn(DownloadId) -> Command,
        cx: &mut Context<Self>,
    ) {
        self.working.extend(ids.iter().map(|id| (*id, action)));
        cx.notify();
        let engine = &self.parts.engine;
        let answers: Vec<_> = ids.iter().map(|id| engine.send(command(*id))).collect();
        cx.spawn(async move |this, cx| {
            let mut failure = None;
            for (id, answer) in ids.into_iter().zip(answers) {
                let answer = answer.await;
                failure = failure.or(answer.err());
                let _ = this.update(cx, |desk, cx| {
                    desk.working.remove(&id);
                    cx.notify();
                });
            }
            if let Some(error) = failure {
                let _ = this.update(cx, |desk, cx| desk.problem(action.failure(), &error, cx));
            }
        })
        .detach();
    }

    fn show_file(&self, action: Action, command: Command, cx: &mut Context<Self>) {
        let answer = self.parts.engine.send(command);
        cx.spawn(async move |this, cx| {
            let error = match answer.await {
                Ok(Reply::Shown(false)) => {
                    Error::other("That file is no longer where it was saved.")
                }
                Ok(_) => return,
                Err(error) => error,
            };
            let _ = this.update(cx, |desk, cx| desk.problem(action.failure(), &error, cx));
        })
        .detach();
    }

    pub fn set_streams(&mut self, id: DownloadId, streams: Streams, cx: &mut Context<Self>) {
        let command = Command::SetStreams { id, streams };
        self.pick(id, Pick::Streams(streams), command, cx);
    }

    pub fn set_files(&mut self, id: DownloadId, files: FilesAtOnce, cx: &mut Context<Self>) {
        let command = Command::SetFilesAtOnce { id, files };
        self.pick(id, Pick::Files(files), command, cx);
    }

    fn pick(&mut self, id: DownloadId, pick: Pick, command: Command, cx: &mut Context<Self>) {
        let number = self.asked.get(&id).map_or(0, |asked| asked.number + 1);
        let asked = Asked {
            pick,
            number,
            is_answered: false,
        };
        self.asked.insert(id, asked);
        cx.notify();
        let answer = self.parts.engine.send(command);
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |desk, cx| {
                let is_last = |asked: &&mut Asked| asked.number == number;
                if let Some(asked) = desk.asked.get_mut(&id).filter(is_last) {
                    // The engine's news of it may come before the answer or after it.
                    asked.is_answered = true;
                    let now = desk.find(id).and_then(Pick::of);
                    if answer.is_err() || now == Some(pick) || now.is_none() {
                        desk.asked.remove(&id);
                    }
                }
                if let Err(error) = answer {
                    let title = match pick {
                        Pick::Streams(_) => "Couldn’t change the streams",
                        Pick::Files(_) => "Couldn’t change the files at the same time",
                    };
                    desk.problem(title, &error, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn set_network(
        &self,
        id: DownloadId,
        network: NetworkId,
        on: bool,
        cx: &mut Context<Self>,
    ) {
        let command = Command::SetNetwork { id, network, on };
        self.send(command, "Couldn’t change the network", cx);
    }

    pub fn set_hidden(&self, network: NetworkId, name: Option<String>, cx: &mut Context<Self>) {
        let title = if name.is_some() {
            "Couldn’t hide the network"
        } else {
            "Couldn’t show the network"
        };
        self.send(Command::SetNetworkHidden { network, name }, title, cx);
    }

    /// Changes a setting that needs no "Save".
    pub fn change(&self, patch: SettingsPatch, cx: &mut Context<Self>) {
        let command = Command::UpdateSettings(Box::new(patch));
        self.send(command, "Couldn’t save the setting", cx);
    }

    pub fn dismiss_link(&self, link: LinkId, cx: &mut Context<Self>) {
        self.send(Command::DismissLink(link), "Something went wrong", cx);
    }

    pub fn dismiss_notice(&self, notice: NoticeId, cx: &mut Context<Self>) {
        self.send(Command::DismissNotice(notice), "Something went wrong", cx);
    }

    /// Something from outside, such as an argument of a second start. The engine decides whether
    /// it takes it.
    pub fn offer(&self, text: String, cx: &mut Context<Self>) {
        let command = Command::OfferLink(OfferedLink(text));
        self.send(command, "Couldn’t open the link", cx);
    }

    pub fn look_for_networks(&self, cx: &mut Context<Self>) {
        self.send(Command::RefreshNetworks, "Couldn’t look for networks", cx);
    }

    pub fn look_for_room(&mut self, cx: &mut Context<Self>) {
        let folder = self.destination();
        if let Some(room) = &mut self.room
            && !room.is_answered
            && room.folder == folder
        {
            room.is_outdated = true;
            return;
        }
        self.room = Some(Room {
            folder: folder.clone(),
            is_answered: false,
            is_outdated: false,
        });
        let answer = self.parts.engine.free_space(folder.clone());
        cx.spawn(async move |this, cx| {
            // A drive that can't be asked has no number to show.
            let free = answer.await.ok().flatten();
            let _ = this.update(cx, |desk, cx| {
                // Another folder may have been chosen meanwhile.
                let Some(room) = desk.room.as_mut().filter(|room| room.folder == folder) else {
                    return;
                };
                room.is_answered = true;
                let is_outdated = std::mem::take(&mut room.is_outdated);
                if desk.free != free {
                    desk.free = free;
                    cx.notify();
                }
                if is_outdated {
                    desk.look_for_room(cx);
                }
            });
        })
        .detach();
    }

    /// Does something of the desktop's that blocks, away from the window's thread.
    pub fn with_shell(
        &self,
        title: &'static str,
        work: impl FnOnce(&dyn Shell) -> Result<(), Error> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let shell = self.parts.shell.clone();
        let work = cx.background_spawn(async move { work(&*shell) });
        cx.spawn(async move |this, cx| {
            if let Err(error) = work.await {
                let _ = this.update(cx, |desk, cx| desk.problem(title, &error, cx));
            }
        })
        .detach();
    }

    // --- the look -------------------------------------------------------------------------------

    pub fn set_look(&mut self, look: Design, cx: &mut Context<Self>) {
        if self.look == look {
            return;
        }
        // At once. Should the engine refuse to keep it, it stays until the app ends.
        self.look = look;
        self.show_look(cx);
        let patch = SettingsPatch {
            look: Some(NonZeroU8::new(look.number())),
            ..SettingsPatch::default()
        };
        self.change(patch, cx);
    }

    pub fn is_dark(&self, cx: &gpui_kit::App) -> bool {
        use gpui_kit::WindowAppearance::{Dark, VibrantDark};
        match self.settings().theme {
            Some(theme) => theme == Theme::Dark,
            None => matches!(cx.window_appearance(), Dark | VibrantDark),
        }
    }

    pub fn show_look(&self, cx: &mut Context<Self>) {
        let dark = self.is_dark(cx);
        let look = Look::new(self.look, dark);
        match (self.parts.contrast)() {
            Some(colours) => look.in_contrast(colours),
            None => look,
        }
        .install(cx);
        cx.notify();
    }
}

/// A link the app can do something with today: a web link, or none.
pub fn web_link(text: &str) -> Option<&str> {
    let link = accepted_link(text)?;
    let web = matches!(Protocol::of(link), Some(Protocol::Http | Protocol::Https));
    (web && !link.contains(['\n', '\r'])).then_some(link)
}

/// Whether it would change nothing.
pub fn is_empty(patch: &SettingsPatch) -> bool {
    // Taken apart by name, so that a new setting can't be forgotten here.
    let SettingsPatch {
        welcome_done,
        download_schedule,
        theme,
        look,
        destination_dir,
        default_destination_dir,
        network_preferences,
        proxy_passwords,
        downloads_at_once,
        speed_limit,
        slow_mode,
        slow_mode_speed,
        speed_unit,
        browser_extension_used,
        start_from_browser,
        were_lost,
    } = patch;
    welcome_done.is_none()
        && download_schedule.is_none()
        && theme.is_none()
        && look.is_none()
        && destination_dir.is_none()
        && default_destination_dir.is_none()
        && network_preferences.is_none()
        && proxy_passwords.is_empty()
        && downloads_at_once.is_none()
        && speed_limit.is_none()
        && slow_mode.is_none()
        && slow_mode_speed.is_none()
        && speed_unit.is_none()
        && browser_extension_used.is_none()
        && start_from_browser.is_none()
        && were_lost.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_links_are_taken() {
        for (text, link) in [
            (" https://a.test/x \n", Some("https://a.test/x")),
            ("HTTP://a.test/x", Some("HTTP://a.test/x")),
            ("https://a.test/x\nhttps://a.test/y", None),
            ("magnet:?xt=urn:btih:00", None),
            (r"C:\a.torrent", None),
            ("ftp://a.test/x", None),
            ("hello", None),
        ] {
            assert_eq!(web_link(text), link, "{text:?}");
        }
    }
}
