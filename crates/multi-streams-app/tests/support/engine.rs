//! A fake engine whose answers can be chosen, and held back until the test lets them go.

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use multi_streams_types::engine::{
    Change, Command, EngineApi, EventStream, LinkRequest, PendingLink, Probed, Reply,
    ServersCommand, Snapshot,
};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::fakes::FakeEngine;
use multi_streams_types::future::BoxFuture;
use multi_streams_types::remote::RemotePath;
use multi_streams_types::state::{FileValidators, Probe, ProbeSource};

use super::scene;

fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Slot {
    open: bool,
    waker: Option<Waker>,
}

/// An answer that waits to be let go.
struct Held(Arc<Mutex<Slot>>);

impl Future for Held {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut slot = lock(&self.0);
        if slot.open {
            return Poll::Ready(());
        }
        slot.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[derive(Default)]
struct Choices {
    /// Fails every command but the harmless ones.
    refuse: Option<Error>,
    free: Option<u64>,
    /// Whether the next answers are held back.
    holds: bool,
    held: Vec<Arc<Mutex<Slot>>>,
    /// Folders that aren't on the pretend server.
    missing_folder: bool,
    /// What reaching the server ends with, if not well.
    unreachable: Option<Error>,
    /// Where the unfinished file still is after a stop.
    leftover: Option<RemotePath>,
    /// How many files the plan of a folder has, if not the usual two.
    planned: Option<usize>,
    /// Only this many uploads can be started, and then the engine says no.
    starts: Option<u32>,
}

#[derive(Clone)]
pub struct Engine {
    pub fake: FakeEngine,
    choices: Arc<Mutex<Choices>>,
}

/// What a look at a link finds. The link's own words say what it is.
fn probe(request: &LinkRequest) -> Result<Probed, Error> {
    if request.url.contains("missing") {
        return Err(Error::http_status(404));
    }
    let single = request.url.contains("single");
    let name = request.url.rsplit('/').next().unwrap_or_default();
    Ok(Probed {
        probe: Probe {
            requested_url: request.url.clone(),
            final_url: request.url.replace("redirect", "final"),
            supports_ranges: !single,
            total_bytes: Some(3 << 30),
            suggested_file_name: name.to_owned(),
            content_type: None,
            validators: FileValidators::default(),
            source: ProbeSource::Http,
        },
        failed_match: request.url.contains("again").then(|| scene::id(5)),
    })
}

impl Engine {
    pub fn new(state: Snapshot) -> Self {
        let fake = FakeEngine::new(state);
        let choices = Arc::new(Mutex::new(Choices {
            free: Some(500 << 30),
            ..Choices::default()
        }));
        let chosen = choices.clone();
        fake.answer_with(move |command| {
            let mut chosen = lock(&chosen);
            match command {
                Command::FreeSpace(_) => Ok(Reply::FreeSpace(chosen.free)),
                Command::Probe(link) => probe(link).map(|probed| Reply::Probed(Box::new(probed))),
                Command::RefreshHistory | Command::DismissLink(_) => Ok(Reply::Done),
                Command::LookAtSource(path) => scene::look_at(path),
                Command::ListRemote(place) => match &chosen.unreachable {
                    Some(error) => Err(error.clone()),
                    None if chosen.missing_folder => Err(Error::new(ErrorKind::RemoteNotFound, "")),
                    None => Ok(Reply::Listing(scene::listing(&place.folder))),
                },
                Command::Servers(ServersCommand::Test { .. }) => match &chosen.unreachable {
                    Some(error) => Err(error.clone()),
                    None => Ok(Reply::Tested(Box::new(scene::server_test()))),
                },
                Command::Servers(ServersCommand::Connect { id, .. }) => match &chosen.unreachable {
                    Some(error) => Err(error.clone()),
                    None => Ok(Reply::Connected(
                        id.unwrap_or(scene::server_id(9)),
                        Box::new(scene::server_test()),
                    )),
                },
                Command::StopUpload { .. } if chosen.refuse.is_none() => {
                    Ok(Reply::Stopped(chosen.leftover.clone()))
                }
                Command::UploadPlan(_) => {
                    let mut plan = scene::plan();
                    if let Some(count) = chosen.planned {
                        plan.files = vec![plan.files[0].clone(); count];
                    }
                    Ok(Reply::Plan(Arc::new(plan)))
                }
                Command::StartUpload(_) if chosen.starts == Some(0) => {
                    Err(Error::other("The history can’t be written"))
                }
                Command::StartUpload(_) => {
                    chosen.starts = chosen.starts.map(|left| left - 1);
                    Ok(Reply::Started(scene::id(20)))
                }
                Command::Servers(ServersCommand::Save { id, .. }) if chosen.refuse.is_none() => {
                    Ok(Reply::Server(id.unwrap_or(scene::server_id(9))))
                }
                _ if chosen.refuse.is_some() => Err(chosen
                    .refuse
                    .clone()
                    .unwrap_or_else(|| unreachable!("just checked"))),
                Command::Start { .. } => Ok(Reply::Started(scene::id(20))),
                Command::Open(_) | Command::Reveal(_) => Ok(Reply::Shown(true)),
                Command::OfferLink(_) => Ok(Reply::Offered(None)),
                _ => Ok(Reply::Done),
            }
        });
        Self { fake, choices }
    }

    pub fn refuse(&self, error: Option<Error>) {
        lock(&self.choices).refuse = error;
    }

    pub fn miss_folders(&self, on: bool) {
        lock(&self.choices).missing_folder = on;
    }

    pub fn be_unreachable(&self, error: Option<Error>) {
        lock(&self.choices).unreachable = error;
    }

    pub fn leave_behind(&self, path: Option<RemotePath>) {
        lock(&self.choices).leftover = path;
    }

    pub fn plan_files(&self, count: usize) {
        lock(&self.choices).planned = Some(count);
    }

    pub fn allow_starts(&self, starts: Option<u32>) {
        lock(&self.choices).starts = starts;
    }

    pub fn set_free(&self, free: Option<u64>) {
        lock(&self.choices).free = free;
    }

    /// Holds back the answers to everything asked from now on, or stops doing so.
    pub fn hold(&self, on: bool) {
        lock(&self.choices).holds = on;
    }

    /// Lets go of the answers that are held, all or the one with this number.
    pub fn release(&self, which: Option<usize>) {
        let held = lock(&self.choices).held.clone();
        let one = |at: usize| which.is_none_or(|which| which == at);
        for slot in held
            .iter()
            .enumerate()
            .filter(|(at, _)| one(*at))
            .map(|(_, slot)| slot)
        {
            let mut slot = lock(slot);
            slot.open = true;
            if let Some(waker) = slot.waker.take() {
                waker.wake();
            }
        }
        if which.is_none() {
            lock(&self.choices).held.clear();
        }
    }

    pub fn held(&self) -> usize {
        lock(&self.choices).held.len()
    }

    pub fn links(&self, links: Vec<PendingLink>) {
        self.fake.change(Change::Links(links));
    }
}

impl EngineApi for Engine {
    fn send(&self, command: Command) -> BoxFuture<'static, Result<Reply, Error>> {
        // Asked for all the time, and never what a test waits for.
        let quiet = matches!(command, Command::FreeSpace(_) | Command::RefreshHistory);
        let answer = self.fake.send(command);
        let mut choices = lock(&self.choices);
        if quiet || !choices.holds {
            return answer;
        }
        let slot = Arc::new(Mutex::new(Slot::default()));
        choices.held.push(slot.clone());
        Box::pin(async move {
            Held(slot).await;
            answer.await
        })
    }

    fn events(&self) -> EventStream {
        self.fake.events()
    }

    fn shutdown(&self) -> BoxFuture<'static, ()> {
        self.fake.shutdown()
    }
}
