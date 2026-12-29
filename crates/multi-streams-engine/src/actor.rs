//! The engine's thread: starting it, the line of what it is asked, and ending it.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::future::poll_fn;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use multi_streams_ftp::FtpServices;
use multi_streams_http::HttpServices;
use multi_streams_net::{ByteLimits, Limits, Monitor};
use multi_streams_store::{Loaded, Notice, Store};
use multi_streams_types::engine::{
    Command, EngineApi, EngineHandle, EventStream, Reply, ServersCommand, Snapshot, engine_is_gone,
};
use multi_streams_types::error::Error;
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::DownloadId;
use multi_streams_types::settings::SettingsPatch;
use multi_streams_types::state::{DownloadStatus, Settings};
use multi_streams_types::transfer::{EventSink, RunId, WorkerEvent, WorkerMessage};
use tokio::runtime;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::LocalSet;

use crate::EngineParts;
use crate::bridge::Asked;
use crate::core::{Core, Runtime, no_such_download};
use crate::hub::{Hub, listen};
use crate::relink::NewSource;
use crate::restore::{Restored, Seed, drop_shared, restore, restore_upload};
use crate::servers::server_views;
use crate::settings::view;
use crate::usage::shown;

/// How long quitting may take, even with a drive that no longer answers. Being cut off is as safe as
/// being killed, which loses at most what came in since the last save.
const LONGEST_QUIT: Duration = Duration::from_secs(3);

/// How many are saved at once then. Each waits for the disk several times, which takes many such
/// requests together in little more time than one.
const SAVES_AT_ONCE: usize = 32;

/// Does all of `works`, no more than `most` of them at once.
async fn several<W: Future<Output = ()>>(most: usize, works: impl Iterator<Item = W>) {
    let mut works = works.fuse();
    let mut under_way: Vec<Pin<Box<W>>> = Vec::new();
    poll_fn(|cx| {
        loop {
            let free = most.saturating_sub(under_way.len());
            under_way.extend(works.by_ref().take(free).map(Box::pin));
            let before = under_way.len();
            under_way.retain_mut(|work| work.as_mut().poll(cx).is_pending());
            if under_way.len() == before {
                return match before {
                    0 => Poll::Ready(()),
                    _ => Poll::Pending,
                };
            }
        }
    })
    .await;
}

/// How long workers still at the disk may hold up the end. Quitting has already waited for
/// everything that matters.
const LAST_WAIT: Duration = Duration::from_millis(500);

const WITHOUT_SETTINGS: &str = "Your proxies, speed and data limits, hidden networks and schedule are not in force. Set them again before you resume your downloads, which stay paused until then. Downloads from the browser wait for you until you press Save in Settings or close this notice.";
const STILL_WITHOUT: &str = "Multi Streams still lacks the settings it lost: your proxies, speed and data limits, hidden networks and schedule. Downloads from the browser wait for you until you press Save in Settings or close this notice.";

fn were_lost(were_lost: bool) -> SettingsPatch {
    SettingsPatch {
        were_lost: Some(were_lost),
        ..SettingsPatch::default()
    }
}

pub(crate) type Answer = oneshot::Sender<Result<Reply, Error>>;

pub(crate) enum Message {
    Command(Box<Command>, Answer),
    Worker(WorkerEvent),
    Reconcile(DownloadId, RunId),
    Browser(Asked),
    Shutdown,
}

/// The engine as everyone else has it.
struct Remote {
    line: mpsc::UnboundedSender<Message>,
    hub: Arc<Hub>,
    ended: watch::Receiver<bool>,
}

impl EngineApi for Remote {
    fn send(&self, command: Command) -> BoxFuture<'static, Result<Reply, Error>> {
        let (answer, answered) = oneshot::channel();
        // If the line is closed the answer is dropped, which says so.
        let _ = self.line.send(Message::Command(Box::new(command), answer));
        Box::pin(async move { answered.await.unwrap_or_else(|_| Err(engine_is_gone())) })
    }

    fn events(&self) -> EventStream {
        listen(&self.hub)
    }

    fn shutdown(&self) -> BoxFuture<'static, ()> {
        let _ = self.line.send(Message::Shutdown);
        let mut ended = self.ended.clone();
        Box::pin(async move {
            // An error means that the thread is gone, which is what was asked for.
            let _ = ended.wait_for(|ended| *ended).await;
        })
    }
}

/// Where workers put what they have to say. It never waits.
struct Sink(mpsc::UnboundedSender<Message>);

impl EventSink for Sink {
    fn send(&self, event: WorkerEvent) {
        let _ = self.0.send(Message::Worker(event));
    }
}

pub(crate) fn start(parts: EngineParts) -> Result<EngineHandle, Error> {
    let store = Arc::new(Store::new(&parts.data_folder, parts.secrets.clone())?);
    let (line, received) = mpsc::unbounded_channel();
    let hub = Arc::new(Hub::default());
    let (ended, has_ended) = watch::channel(false);
    let remote = Remote {
        line,
        hub: hub.clone(),
        ended: has_ended,
    };
    std::thread::Builder::new()
        .name("multi-streams-engine".into())
        .spawn(move || {
            let log = parts.data_folder.clone();
            let run = AssertUnwindSafe(|| run(parts, store, hub.clone(), received));
            if catch_unwind(run).is_err() {
                let log = crate::log::Log::new(log.join("logs"));
                log.write(0, "The engine's thread panicked");
            }
            hub.end();
            ended.send_replace(true);
        })
        .map_err(|error| Error::from_disk(&error))?;
    Ok(EngineHandle::new(remote))
}

fn run(
    parts: EngineParts,
    store: Arc<Store>,
    hub: Arc<Hub>,
    received: mpsc::UnboundedReceiver<Message>,
) {
    let workers = runtime::Builder::new_multi_thread()
        .thread_name("multi-streams-worker")
        .enable_all()
        .build();
    let own = runtime::Builder::new_current_thread().enable_time().build();
    let (Ok(workers), Ok(own)) = (workers, own) else {
        hub.begin(Snapshot::default());
        return;
    };
    let limits = Arc::new(ByteLimits::new(parts.clock.clone()));
    let as_limits: Arc<dyn Limits> = limits.clone();
    let ftp = (parts.ftp)(FtpServices {
        connector: parts.connector.clone(),
        limits: as_limits.clone(),
        workers: workers.handle().clone(),
        timings: parts.timings.uploads,
    });
    let http = (parts.http)(HttpServices {
        connector: parts.connector.clone(),
        limits: as_limits,
        workers: workers.handle().clone(),
        timings: parts.timings.http,
    });
    let look = parts.timings.look;
    let monitor = Monitor::start(parts.networks.clone(), workers.handle(), look);
    let (events, worker_events) = mpsc::unbounded_channel();
    let sink = Arc::new(Sink(events.clone()));
    let from_browser = events.clone();
    let ask_reconcile = Box::new(move |id, run| {
        let _ = events.send(Message::Reconcile(id, run));
    });
    let core = Rc::new(Core::new(
        parts,
        store,
        http,
        ftp,
        workers.handle().clone(),
        monitor,
        limits,
        hub,
        sink,
        ask_reconcile,
    ));
    let tasks = LocalSet::new();
    tasks.block_on(
        &own,
        serve(core.clone(), received, worker_events, from_browser),
    );
    // The tasks hold the engine, and it the store: all of it goes before the end is told, so that
    // the next copy of the app can have the folder.
    drop(tasks);
    drop(core);
    drop(own);
    workers.shutdown_timeout(LAST_WAIT);
}

async fn serve(
    core: Rc<Core>,
    mut commands: mpsc::UnboundedReceiver<Message>,
    mut events: mpsc::UnboundedReceiver<Message>,
    from_browser: mpsc::UnboundedSender<Message>,
) {
    let loading = core.clone();
    let loaded = Rc::new(Cell::new(false));
    let is_loaded = loaded.clone();
    let done = Rc::new(tokio::sync::Notify::new());
    let is_done = done.clone();
    core.spawn(async move {
        loading.load().await;
        is_loaded.set(true);
        is_done.notify_one();
    });
    // Before all is loaded, so that a browser that has just started the app finds it. What it wants
    // waits in line.
    core.spawn(core.clone().listen_for_browser(from_browser));
    // Quitting while it loads waits for that: it is a moment, and then there is nothing to save.
    while !loaded.get() && !core.state().is_broken {
        tokio::select! {
            () = done.notified() => {}
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
    loop {
        let message = tokio::select! {
            message = commands.recv() => message.unwrap_or(Message::Shutdown),
            Some(message) = events.recv() => message,
        };
        match message {
            Message::Shutdown => break,
            message => core.guard(|| core.handle(message)),
        }
    }
    commands.close();
    while let Ok(message) = commands.try_recv() {
        drop(message);
    }
    // Workers still have things to say while they wind down.
    let quitting = core.clone();
    let quit = Rc::new(tokio::sync::Notify::new());
    let has_quit = quit.clone();
    core.spawn(async move {
        if tokio::time::timeout(LONGEST_QUIT, quitting.suspend())
            .await
            .is_err()
        {
            quitting.log("Quit without waiting any longer for the disk");
        }
        has_quit.notify_one();
    });
    loop {
        tokio::select! {
            () = quit.notified() => break,
            Some(message) = events.recv() => core.guard(|| core.handle(message)),
            () = tokio::time::sleep(Duration::from_millis(100)), if core.state().is_broken => break,
        }
    }
}

impl Core {
    /// A panic in what runs outside a task counts as one in it.
    fn guard(&self, work: impl FnOnce()) {
        if catch_unwind(AssertUnwindSafe(work)).is_err() {
            self.broke();
        }
    }

    // --- the launch -----------------------------------------------------------------------------

    /// Reads all that was saved, and only then puts the settings in force: nothing starts before.
    async fn load(self: &Rc<Self>) {
        let found = self.read_downloads().await;
        let store = self.store.clone();
        let (clock, zone) = (self.parts.clock.clone(), self.parts.zone.clone());
        let read = self.disk(move || {
            let usage = store.usage.load(clock.wall(), &*zone);
            let _ = store.settings.seal_clear_passwords();
            let (mut settings, history) = (store.settings.load(), store.history.list());
            if let Some(notice) = &settings.notice {
                settings.value.were_lost = true;
                if matches!(notice, Notice::SetAside { .. }) {
                    // At the next launch there is no damaged file any more that would say so.
                    let _ = store.settings.save(were_lost(true));
                }
            }
            let (servers, waiting) = (store.servers.load(), store.waiting.load());
            Ok((usage, settings, history, servers, waiting))
        });
        let mut has_settings = false;
        let mut settings = None;
        let mut history = Vec::new();
        let mut waiting = Vec::new();
        match read.await {
            Ok((usage, loaded, list, servers, links)) => {
                self.state().servers = self.take(servers);
                has_settings = loaded.notice.is_none();
                self.state().usage = Some(self.take(usage));
                if let Some(notice) = &loaded.notice {
                    self.log(notice.to_string());
                    let shown = self.notice(format!("{notice}. {WITHOUT_SETTINGS}"));
                    self.state().lost_notice = Some(shown);
                } else if loaded.value.were_lost {
                    let shown = self.notice(STILL_WITHOUT);
                    self.state().lost_notice = Some(shown);
                }
                settings = Some(loaded.value);
                history = self.take(list);
                waiting = self.take(links);
            }
            Err(error) => {
                self.log(format!("Nothing saved could be read: {error}"));
                let shown = self.notice(format!(
                    "Multi Streams couldn’t read its settings and history. {WITHOUT_SETTINGS}"
                ));
                self.state().lost_notice = Some(shown);
            }
        }
        let settings = settings.unwrap_or_else(|| Settings {
            were_lost: true,
            ..Settings::default()
        });
        for mut runtime in found {
            let id = runtime.download.id();
            let info = &mut runtime.download.info;
            // Without the settings nobody knows when, or over what, it was to go on. So it waits
            // for the user, at the launches after this one too.
            if let DownloadStatus::Queued { since, .. } = info.status
                && !has_settings
            {
                info.status = DownloadStatus::Paused { since };
                info.scheduled = false;
                if let Some(details) = runtime.upload_details_mut() {
                    details.waiting = None;
                }
            }
            self.state().downloads.insert(id, runtime);
        }
        self.restore_links(waiting);
        // The first look, so that the networks' settings are where they belong before anything
        // connects.
        let preferences = settings.network_preferences.iter();
        let hidden = preferences.filter(|(_, p)| p.hidden.is_some());
        self.monitor
            .set_hidden(hidden.map(|(id, _)| id.clone()).collect());
        self.refresh_networks().await;
        self.state().settings = settings.clone();

        self.hub.begin({
            let state = self.state();
            let preferences = &settings.network_preferences;
            let usage = state.usage.as_ref();
            let mut downloads: Vec<_> = state.downloads.values().collect();
            downloads.sort_by_key(|rt| rt.download.info.started_at);
            Snapshot {
                number: 0,
                downloads: downloads.iter().map(|rt| rt.download.clone()).collect(),
                history,
                networks: self.network_list(),
                settings: view(&settings),
                usage: usage
                    .map(|usage| shown(usage, preferences))
                    .unwrap_or_default(),
                servers: server_views(&state.servers),
                links: state.shown_links(),
                browser: state.browser_access,
                notices: state.notices.clone(),
            }
        });
        self.carry_over_names().await;
        let is_configured = self.state().is_configured;
        if !is_configured {
            self.configure(settings);
        }
        self.spawn(self.clone().watch_networks());
        self.spawn(self.clone().watch_schedule());
        self.spawn(self.clone().watch_usage());
        let ids: Vec<_> = self.state().downloads.keys().copied().collect();
        for id in ids {
            if self.go_on_stopping(id) {
                continue;
            }
            self.save_soon(id);
            if self.with(id, |rt| rt.is_waiting()) == Some(true) {
                self.wait_for_its_turn(id);
            }
        }
    }

    fn take<T>(&self, loaded: Loaded<T>) -> T {
        if let Some(notice) = loaded.notice {
            self.log(notice.to_string());
            self.notice(notice.to_string());
        }
        loaded.value
    }

    /// The unfinished downloads. Those that turn out to be finished go to the history here.
    async fn read_downloads(self: &Rc<Self>) -> Vec<Runtime> {
        let store = self.store.clone();
        let read = self.disk(move || {
            let found = store.downloads.load()?;
            let mut problems: Vec<_> = found.problems.iter().map(ToString::to_string).collect();
            let mut seeds = Vec::new();
            for manifest in found.manifests {
                match restore(manifest) {
                    Restored::Download(seed) => seeds.push(*seed),
                    Restored::Damaged(id) => problems.push(match store.downloads.set_aside(id) {
                        Ok(to) => format!(
                            "Saved download {id} doesn’t add up and was kept in {}",
                            to.display()
                        ),
                        Err(error) => format!(
                            "Saved download {id} doesn’t add up and could not be moved: {error}"
                        ),
                    }),
                    Restored::NotOurs(id) => problems.push(format!(
                        "Saved download {id} is of a kind this version can’t resume. It was left as it is"
                    )),
                }
            }
            for id in drop_shared(&mut seeds) {
                store.downloads.remove(id)?;
            }
            // One that is in the history too ended just before its record could go there.
            let over = store.history.ids();
            let is_over = |id| over.value.contains(&id);
            let mut uploads = Vec::new();
            for upload in found.uploads {
                let id = upload.record.info.id;
                if !is_over(id) {
                    uploads.push(upload);
                } else if let Err(error) = store.downloads.finish_upload(id) {
                    problems.push(format!("Upload {id} is finished, but could not be put away: {error}"));
                }
            }
            match over.notice {
                None => store.downloads.clear_finished(is_over),
                // Told once: it is set right by reading it.
                Some(notice) => problems.push(notice.to_string()),
            }
            Ok((seeds, uploads, problems))
        });
        let (seeds, uploads, problems) = match read.await {
            Ok(read) => read,
            Err(error) => {
                self.log(format!("The saved downloads could not be read: {error}"));
                self.notice(format!(
                    "Multi Streams couldn’t read its unfinished downloads. They are still there: {}",
                    error.user_text()
                ));
                return Vec::new();
            }
        };
        for problem in problems {
            self.log(&problem);
            self.notice(problem);
        }
        let mut unfinished = Vec::new();
        let downloads = seeds.into_iter().map(Seed::into_runtime);
        for runtime in downloads.chain(uploads.into_iter().map(restore_upload)) {
            if !runtime.is_completed() {
                unfinished.push(runtime);
                continue;
            }
            // It takes the way any finished one does, before anyone looks.
            let id = runtime.download.id();
            self.state().downloads.insert(id, runtime);
            self.move_to_history(id).await;
        }
        unfinished
    }

    // --- being asked ----------------------------------------------------------------------------

    fn handle(self: &Rc<Self>, message: Message) {
        match message {
            Message::Command(command, answer) => {
                if self.state().is_broken {
                    let _ = answer.send(Err(Error::other(
                        "Something went wrong inside Multi Streams. Restart it to go on.",
                    )));
                    return;
                }
                self.command(*command, answer);
            }
            Message::Worker(event) => self.worker_event(event),
            Message::Browser(asked) => self.browser_asks(asked),
            Message::Reconcile(id, run) => {
                let is_live = |rt: &mut crate::core::Runtime| {
                    rt.is_running() && rt.run.as_ref().is_some_and(|live| live.id == run)
                };
                if self.with(id, is_live) == Some(true) {
                    self.reconcile(id);
                    self.update_soon(id);
                }
            }
            Message::Shutdown => {}
        }
    }

    fn worker_event(self: &Rc<Self>, event: WorkerEvent) {
        let id = event.download;
        // The workers of a transfer that panicked, or of a run long over.
        let run = self.with(id, |rt| rt.run.as_ref().map(|run| run.id));
        if run.flatten() != Some(event.run) {
            return;
        }
        if matches!(event.message, WorkerMessage::Ended { panicked: true }) {
            self.log(format!("A worker of download {id} panicked"));
        }
        self.call(id, |transfer, cx| transfer.on_event(event, cx));
    }

    /// Answers at once what can be, in the order asked. The rest goes on as a task.
    fn command(self: &Rc<Self>, command: Command, answer: Answer) {
        let core = self.clone();
        let at_once = match command {
            Command::Pause(id) => match self.with(id, |_| ()) {
                Some(()) => {
                    self.pause(id, false);
                    Ok(Reply::Done)
                }
                None => Err(no_such_download()),
            },
            Command::Resume(id) => self.resume(id, false).map(|()| Reply::Done),
            Command::SetNetwork { id, network, on } => {
                self.set_network(id, &network, on).map(|()| Reply::Done)
            }
            Command::DismissLink(id) => {
                return self.answer(answer, true, async move {
                    core.drop_link(id).await;
                    Ok(Reply::Done)
                });
            }
            Command::DismissNotice(id) => {
                self.dismiss_notice(id);
                if self.state().lost_notice == Some(id) && self.state().settings.were_lost {
                    // The user knows, and leaves them as they are.
                    let patch = were_lost(false);
                    return self.answer(answer, true, async move {
                        core.update_settings(patch).await?;
                        Ok(Reply::Done)
                    });
                }
                Ok(Reply::Done)
            }
            // Quitting drops these where they are: nothing is lost with them.
            Command::LookAtSource(path) => {
                return self.answer(answer, false, async move {
                    let summary = core.look_at_source(path).await?;
                    Ok(Reply::Source(Box::new(summary)))
                });
            }
            Command::UploadPlan(id) => {
                return self.answer(answer, false, async move {
                    core.upload_plan(id).await.map(Reply::Plan)
                });
            }
            Command::ListRemote(place) => {
                return self.answer(answer, false, async move {
                    core.list_remote(place).await.map(Reply::Listing)
                });
            }
            Command::MakeRemoteFolder(place) => {
                return self.answer(answer, false, async move {
                    core.make_remote_folder(place).await.map(|()| Reply::Done)
                });
            }
            Command::Servers(ServersCommand::Connect { id, draft }) => {
                return self.answer(answer, false, async move {
                    let (id, test) = core.connect_server(id, *draft).await?;
                    Ok(Reply::Connected(id, Box::new(test)))
                });
            }
            Command::Servers(ServersCommand::Test { id, write }) => {
                return self.answer(answer, false, async move {
                    let test = core.test_server(id, write).await?;
                    Ok(Reply::Tested(Box::new(test)))
                });
            }
            Command::Probe(link) => {
                return self.answer(answer, false, async move {
                    let probed = core.probe(link).await?;
                    Ok(Reply::Probed(Box::new(probed)))
                });
            }
            Command::ResumeFromLink { link, id } => {
                return self.answer(answer, false, async move {
                    let resumed = core.resume_from_link(link, id).await;
                    resumed.map(|()| Reply::Done)
                });
            }
            Command::Relink { id, link, force } => {
                return self.answer(answer, false, async move {
                    let link = NewSource::Link(link);
                    core.relink(id, link, force).await.map(|()| Reply::Done)
                });
            }
            Command::Reveal(id) => {
                return self.answer(answer, false, async move { core.reveal(id).await });
            }
            Command::Open(id) => {
                return self.answer(answer, false, async move { core.open(id).await });
            }
            Command::FreeSpace(folder) => {
                return self.answer(answer, false, async move {
                    let look = move || Ok(multi_streams_fsio::space::free_space(&folder).ok());
                    Ok(Reply::FreeSpace(core.disk(look).await?))
                });
            }
            Command::RefreshNetworks => {
                return self.answer(answer, false, async move {
                    core.refresh_networks().await;
                    Ok(Reply::Done)
                });
            }
            Command::RefreshHistory => {
                return self.answer(answer, false, async move {
                    core.refresh_history().await.map(|()| Reply::Done)
                });
            }
            Command::OfferLink(link) => {
                return self.answer(answer, false, async move {
                    core.offer_link(link).await.map(Reply::Offered)
                });
            }
            Command::SystemResumed => {
                return self.answer(answer, false, async move {
                    core.system_resumed().await;
                    Ok(Reply::Done)
                });
            }
            // And waits for these.
            Command::StartUpload(request) => {
                return self.answer(answer, true, async move {
                    core.start_upload(*request).await.map(Reply::Started)
                });
            }
            Command::StopUpload { id, leftover } => {
                return self.answer(answer, true, async move {
                    core.stop_upload(id, leftover).await.map(Reply::Stopped)
                });
            }
            Command::Answer {
                id,
                question,
                answer: said,
            } => {
                return self.answer(answer, true, async move {
                    let answered = core.answer_question(id, question, said).await;
                    answered.map(|()| Reply::Done)
                });
            }
            Command::SetFilesAtOnce { id, files } => {
                return self.answer(answer, true, async move {
                    let set = core.set_files_at_once(id, files).await;
                    set.map(|()| Reply::Done)
                });
            }
            Command::CheckUpload { id, how } => {
                return self.answer(answer, true, async move {
                    core.check_upload(id, how).await.map(|()| Reply::Done)
                });
            }
            Command::Servers(ServersCommand::Save { id, draft }) => {
                return self.answer(answer, true, async move {
                    core.save_server(id, *draft).await.map(Reply::Server)
                });
            }
            Command::Servers(ServersCommand::Remove(id)) => {
                return self.answer(answer, true, async move {
                    core.remove_server(id).await.map(|()| Reply::Done)
                });
            }
            Command::Start { request, link } => {
                return self.answer(answer, true, async move {
                    core.start(*request, link).await.map(Reply::Started)
                });
            }
            Command::StartNext(id) => {
                return self.answer(answer, true, async move {
                    core.start_next(id).await.map(|()| Reply::Done)
                });
            }
            Command::MoveInQueue { id, to } => {
                return self.answer(answer, true, async move {
                    core.move_in_queue(id, to).await.map(|()| Reply::Done)
                });
            }
            Command::Cancel(id) => {
                return self.answer(answer, true, async move {
                    core.cancel(id).await.map(|()| Reply::Done)
                });
            }
            Command::Remove { id, recycle } => {
                return self.answer(answer, true, async move {
                    core.remove(id, recycle).await.map(|()| Reply::Done)
                });
            }
            Command::SetStreams { id, streams } => {
                return self.answer(answer, true, async move {
                    core.set_streams(id, streams).await.map(|()| Reply::Done)
                });
            }
            Command::SetNetworkHidden { network, name } => {
                return self.answer(answer, true, async move {
                    let set = core.set_network_hidden(network, name).await;
                    set.map(|()| Reply::Done)
                });
            }
            Command::UpdateSettings(patch) => {
                return self.answer(answer, true, async move {
                    core.update_settings(*patch).await.map(|()| Reply::Done)
                });
            }
            Command::ResetUsage(network) => {
                return self.answer(answer, true, async move {
                    core.reset_usage(network).await.map(|()| Reply::Done)
                });
            }
            Command::ClearHistory => {
                return self.answer(answer, true, async move {
                    core.clear_history().await.map(|()| Reply::Done)
                });
            }
        };
        let _ = answer.send(at_once);
    }

    fn answer(
        self: &Rc<Self>,
        answer: Answer,
        must_finish: bool,
        work: impl Future<Output = Result<Reply, Error>> + 'static,
    ) {
        if must_finish {
            self.state().commands += 1;
        }
        let core = self.clone();
        self.spawn(async move {
            let done = work.await;
            // Whoever asked may have stopped waiting.
            let _ = answer.send(done);
            if must_finish {
                core.state().commands -= 1;
                core.settled.notify_waiters();
            }
        });
    }

    // --- the end --------------------------------------------------------------------------------

    /// Stops every download and saves it, so that the next launch goes on from here. What the
    /// schedule started goes back in line; the rest comes back paused.
    async fn suspend(self: &Rc<Self>) {
        self.leave_browser().await;
        self.state().is_suspending = true;
        self.quitting.send_replace(true);
        let all: Vec<_> = {
            let state = self.state();
            let runtimes = state.downloads.values();
            runtimes
                .map(|rt| {
                    (
                        rt.download.id(),
                        rt.download.info.scheduled,
                        rt.is_downloading(),
                    )
                })
                .collect()
        };
        let mut were_running = BTreeSet::new();
        for (id, is_scheduled, is_running) in all {
            if is_running {
                were_running.insert(id);
                self.pause(id, is_scheduled);
            }
        }
        self.store.downloads.save_only_changes();
        // A server that has gone silent can hold up what follows until quitting is cut off.
        self.save_last_usage().await;
        // One that is being stopped for good goes on with that at the next launch. It is waited for
        // only once all others are saved.
        for waits_for_stops in [false, true] {
            loop {
                let settled = self.settled.notified();
                let is_settled = {
                    let state = self.state();
                    let mut runtimes = state.downloads.values().filter(|rt| {
                        waits_for_stops || !rt.upload.as_ref().is_some_and(|u| u.stopped.is_some())
                    });
                    let has_answered = state.commands == 0 || !waits_for_stops;
                    state.is_broken
                        || (has_answered && runtimes.all(|rt| !rt.is_busy && rt.cancel.is_none()))
                };
                if is_settled {
                    break;
                }
                settled.await;
            }
            // First what has come in since the last save, and the data it used. The others are on
            // the disk already, unless a save of theirs failed or was still to come.
            let (ran, rest): (Vec<_>, Vec<_>) = {
                let state = self.state();
                let ids = state.downloads.keys().copied();
                ids.partition(|id| were_running.contains(id))
            };
            for ids in [ran, rest] {
                several(SAVES_AT_ONCE, ids.into_iter().map(|id| self.save_now(id))).await;
                self.save_last_usage().await;
            }
        }
        self.parts.shell.keep_awake(false);
        self.log("Quit");
    }

    async fn save_last_usage(self: &Rc<Self>) {
        self.count_usage();
        let has_usage = self.state().usage_is_unsaved && !self.state().is_broken;
        if has_usage {
            self.save_usage().await;
        }
    }
}
