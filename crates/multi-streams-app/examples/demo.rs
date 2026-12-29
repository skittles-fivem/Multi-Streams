//! The window over a pretend engine: nothing is downloaded, and nothing on this PC is changed.
//!
//! `cargo run --profile gui -p multi-streams-app --example demo`, with `-- 2` for look 2 and so on; `hidden` as well
//! keeps the window off the desktop. The app
//! itself never shows any of this.

#[path = "../tests/support/scene.rs"]
#[allow(dead_code)]
mod scene;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use multi_streams_app::app::{Mailbox, Plan, run};
use multi_streams_app::desk::Parts;
use multi_streams_types::clock::{Clock, SystemClock};
use multi_streams_types::engine::{
    Change, Command, EngineApi, EngineHandle, EventStream, Probed, Reply, ServersCommand, Snapshot,
};
use multi_streams_types::error::Error;
use multi_streams_types::fakes::{FakeEngine, FakeShell, finished};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::DownloadId;
use multi_streams_types::schedule::TimeStyle;
use multi_streams_types::state::{
    BlockStatus, Download, DownloadStatus, DownloadUpdate, FileBlock, FileValidators, Probe,
    ProbeSource, SpeedUnit, Transfer,
};

fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
struct Pretend {
    fake: FakeEngine,
    state: Arc<Mutex<Snapshot>>,
}

impl Pretend {
    fn new(look: Option<std::num::NonZeroU8>) -> Self {
        let mut state = scene::with_uploads();
        let wall = SystemClock.wall();
        state.settings.settings.look = look;
        for held in &mut state.downloads {
            held.info.started_at += wall - scene::NOW;
        }
        Self {
            fake: FakeEngine::new(state.clone()),
            state: Arc::new(Mutex::new(state)),
        }
    }

    fn tell(&self, held: &mut Download) {
        held.seq += 1;
        self.fake.change(Change::Download(Box::new(DownloadUpdate {
            seq: held.seq,
            info: held.info.clone(),
            total_blocks: held.transfer.block_count(),
            transfer: held.transfer.clone(),
        })));
    }

    /// A fifth of a second of downloading.
    fn step(&self) {
        let mut state = lock(&self.state);
        let mut done: Vec<DownloadId> = Vec::new();
        for held in &mut state.downloads {
            if held.info.status != DownloadStatus::Downloading {
                continue;
            }
            advance(held);
            self.tell(held);
            if held.info.bytes_downloaded >= held.info.total_bytes {
                done.push(held.id());
            }
        }
        for id in done {
            if let Some(at) = state.downloads.iter().position(|held| held.id() == id) {
                let held = state.downloads.remove(at);
                let past = finished(&held);
                state.history.insert(0, past.clone());
                self.fake.change(Change::Finished(Box::new(past)));
            }
        }
    }

    fn answer(&self, command: &Command) -> Result<Reply, Error> {
        let mut state = lock(&self.state);
        match command {
            Command::FreeSpace(_) => return Ok(Reply::FreeSpace(Some(500 << 30))),
            Command::Probe(link) => {
                let name = link.url.rsplit('/').next().unwrap_or("file").to_owned();
                return Ok(Reply::Probed(Box::new(Probed {
                    probe: Probe {
                        requested_url: link.url.clone(),
                        final_url: link.url.clone(),
                        supports_ranges: true,
                        total_bytes: Some(960 * 8_000_000),
                        suggested_file_name: name,
                        content_type: None,
                        validators: FileValidators::default(),
                        source: ProbeSource::Http,
                    },
                    failed_match: None,
                })));
            }
            Command::Start { request, .. } => {
                let number = 100 + state.downloads.len() as u8;
                let mut held = scene::running(number, &request.suggested_file_name, 0.0);
                held.info.started_at = SystemClock.wall();
                held.info.url.clone_from(&request.url);
                let id = held.id();
                held.seq = 0;
                self.tell(&mut held);
                state.downloads.insert(0, held);
                return Ok(Reply::Started(id));
            }
            Command::LookAtSource(path) => return scene::look_at(path),
            Command::ListRemote(place) => {
                return Ok(Reply::Listing(scene::listing(&place.folder)));
            }
            Command::UploadPlan(_) => return Ok(Reply::Plan(Arc::new(scene::plan()))),
            Command::Servers(command) => {
                let reply = match command {
                    ServersCommand::Test { .. } => {
                        return Ok(Reply::Tested(Box::new(scene::server_test())));
                    }
                    ServersCommand::Remove(id) => {
                        state.servers.retain(|server| server.id != *id);
                        Reply::Done
                    }
                    ServersCommand::Save { id, draft } | ServersCommand::Connect { id, draft } => {
                        let new = || scene::server_id(100 + state.servers.len() as u8);
                        let id = id.unwrap_or_else(new);
                        let mut server = scene::servers().remove(1);
                        server.id = id;
                        server.name.clone_from(&draft.name);
                        server.address.clone_from(&draft.address);
                        server.start_folder.clone_from(&draft.start_folder);
                        server.files_at_once = draft.files_at_once;
                        state.servers.retain(|server| server.id != id);
                        state.servers.push(server);
                        match command {
                            ServersCommand::Connect { .. } => {
                                Reply::Connected(id, Box::new(scene::server_test()))
                            }
                            _ => Reply::Server(id),
                        }
                    }
                };
                self.fake.change(Change::Servers(state.servers.clone()));
                return Ok(reply);
            }
            Command::StartUpload(request) => {
                let number = 100 + state.downloads.len() as u8;
                let mut held = scene::uploading(number, &request.name.text(), 0.0);
                held.info.started_at = SystemClock.wall();
                let id = held.id();
                self.tell(&mut held);
                state.downloads.insert(0, held);
                return Ok(Reply::Started(id));
            }
            Command::StopUpload { id, .. } => {
                state.downloads.retain(|held| held.id() != *id);
                self.fake.change(Change::Removed(*id));
                return Ok(Reply::Stopped(None));
            }
            Command::Answer { id, .. } => {
                if let Some(held) = state.downloads.iter_mut().find(|held| held.id() == *id) {
                    scene::details_of(held).question = None;
                    held.info.status = DownloadStatus::Downloading;
                    held.info.speed = 5_000_000.0;
                    held.info.networks[0].speed = 5_000_000.0;
                    self.tell(held);
                }
            }
            Command::Open(_) | Command::Reveal(_) => return Ok(Reply::Shown(true)),
            Command::Cancel(id) | Command::Remove { id, .. } => {
                if state.downloads.iter().any(|held| held.id() == *id) {
                    state.downloads.retain(|held| held.id() != *id);
                    self.fake.change(Change::Removed(*id));
                } else {
                    state.history.retain(|past| past.info.id != *id);
                    self.fake.change(Change::History(state.history.clone()));
                }
            }
            Command::ClearHistory => {
                state.history.clear();
                self.fake.change(Change::History(Vec::new()));
            }
            Command::SetNetworkHidden { network, name } => {
                let all = &mut state.settings.settings.network_preferences;
                all.entry(network.clone())
                    .or_default()
                    .hidden
                    .clone_from(name);
                self.fake
                    .change(Change::Settings(Box::new(state.settings.clone())));
            }
            Command::UpdateSettings(patch) => {
                let settings = &mut state.settings.settings;
                if let Some(theme) = patch.theme {
                    settings.theme = theme;
                }
                if let Some(look) = patch.look {
                    settings.look = look;
                }
                settings.speed_unit = patch.speed_unit.unwrap_or(match settings.speed_unit {
                    SpeedUnit::Bits => SpeedUnit::Bits,
                    SpeedUnit::Bytes => SpeedUnit::Bytes,
                });
                if let Some(all) = &patch.network_preferences {
                    settings.network_preferences.clone_from(all);
                }
                if let Some(limit) = patch.speed_limit {
                    settings.speed_limit = limit;
                }
                settings.slow_mode = patch.slow_mode.unwrap_or(settings.slow_mode);
                self.fake
                    .change(Change::Settings(Box::new(state.settings.clone())));
            }
            Command::Pause(id)
            | Command::Resume(id)
            | Command::SetNetwork { id, .. }
            | Command::SetStreams { id, .. } => {
                if let Some(held) = state.downloads.iter_mut().find(|held| held.id() == *id) {
                    scene::obey(command, held);
                    self.tell(held);
                }
            }
            _ => {}
        }
        Ok(Reply::Done)
    }
}

fn total(block: &FileBlock) -> u64 {
    block.progress.shares().map(|(_, bytes)| bytes).sum()
}

/// Finishes the next blocks, by whoever's turn it is.
fn advance(held: &mut Download) {
    if let Transfer::Upload(upload) = &mut held.transfer {
        let info = &mut held.info;
        let sent = ((info.speed / 50.0) as u64).min(info.total_bytes - info.bytes_downloaded);
        info.bytes_downloaded += sent;
        info.networks[0].bytes_downloaded += sent;
        info.bytes_sent = 0;
        let file = &mut upload.details.files[0];
        file.sent_mark = file.source.size;
        file.confirmed = info.bytes_downloaded.min(file.source.size);
        return;
    }
    let speeds: Vec<_> = held
        .info
        .networks
        .iter()
        .map(|network| (network.id.clone(), network.speed))
        .collect();
    let Transfer::Http(http) = &mut held.transfer else {
        return;
    };
    for (id, speed) in speeds.iter().filter(|(_, speed)| *speed > 0.0) {
        let mut left = (speed / 5.0) as u64;
        let open = http.blocks.iter_mut().filter(|block| {
            block.status != BlockStatus::Completed
                && block.network.as_ref().is_none_or(|owner| owner == id)
        });
        for block in open {
            let size = block.size().unwrap_or(0);
            let took = left.min(size - total(block).min(size));
            block.progress.credit(id, took);
            block.network = Some(id.clone());
            block.status = if total(block) >= size {
                BlockStatus::Completed
            } else {
                BlockStatus::Downloading
            };
            left -= took;
            let part = held.info.networks.iter_mut().find(|part| part.id == *id);
            if let Some(part) = part {
                part.bytes_downloaded += took;
            }
            held.info.bytes_downloaded += took;
            if left == 0 {
                break;
            }
        }
    }
    held.info.speed = speeds.iter().map(|(_, speed)| speed).sum();
    let rest = held
        .info
        .total_bytes
        .saturating_sub(held.info.bytes_downloaded);
    held.info.time_left_seconds = (held.info.speed > 0.0).then(|| rest as f64 / held.info.speed);
}

impl EngineApi for Pretend {
    fn send(&self, command: Command) -> BoxFuture<'static, Result<Reply, Error>> {
        Box::pin(std::future::ready(self.answer(&command)))
    }

    fn events(&self) -> EventStream {
        self.fake.events()
    }

    fn shutdown(&self) -> BoxFuture<'static, ()> {
        self.fake.shutdown()
    }
}

fn main() {
    let hidden = std::env::args().any(|word| word == "hidden");
    let look = std::env::args().nth(1).and_then(|word| word.parse().ok());
    let engine = Pretend::new(look);
    let runs = engine.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(200));
            runs.step();
        }
    });
    run(Plan {
        parts: Parts {
            engine: EngineHandle::new(engine),
            shell: Arc::new(FakeShell::default()),
            clock: Arc::new(SystemClock),
            zone: Arc::new(|_| 0),
            style: TimeStyle::International,
            downloads_folder: r"C:\Users\Someone\Downloads".into(),
            home: r"C:\Users\Someone".into(),
            registration: None,
            extension_folder: r"C:\no such folder".into(),
            contrast: multi_streams_app::sys::contrast,
            version: "demo".into(),
            probe_after: Duration::from_millis(600),
            copied: |cx| cx.read_from_clipboard().and_then(|held| held.text()),
        },
        mailbox: Mailbox::default(),
        set_window: Box::new(|_| {}),
        quitting: Box::new(|| {}),
        tray: None,
        arguments: Vec::new(),
        show: !hidden,
    });
}
