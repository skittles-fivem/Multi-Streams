//! The manager: every download's life, the queue, the schedule, the networks, saving and
//! restoring. It runs without a window or a desktop.
//!
//! [`Engine::start`] puts it on a thread of its own, which owns all state (99, 6.3), and gives back
//! an [`EngineHandle`]: the only way to talk to it. The [contract with what
//! downloads](multi_streams_types::transfer) and the [one with the window](multi_streams_types::engine) are in
//! `multi-streams-types`.

#[cfg(not(windows))]
compile_error!(
    "multi-streams-engine keeps its files as multi-streams-store and multi-streams-fsio do, for Windows only"
);

mod actor;
mod bridge;
mod browser;
mod core;
mod hub;
mod links;
mod log;
mod networks;
mod queue;
mod relink;
mod remove;
mod restore;
mod run;
mod save;
mod servers;
mod settings;
mod speeds;
mod start;
mod step;
#[cfg(test)]
mod tests;
mod turns;
mod uploads;
mod usage;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use multi_streams_bridge::BridgeTimings;
use multi_streams_ftp::FtpEngine;
use multi_streams_http::{HttpEngine, HttpTimings};
use multi_streams_net::{
    Connector, NetTimings, NetworkSource, PinnedConnector, ProxyTable, SystemNetworks,
};
use multi_streams_store::Dpapi;
use multi_streams_transfer::upload::UploadTimings;
use multi_streams_types::clock::{Clock, SystemClock};
use multi_streams_types::engine::EngineHandle;
use multi_streams_types::error::Error;
use multi_streams_types::schedule::TimeZone;
use multi_streams_types::secret::SecretStore;
use multi_streams_types::shell::Shell;

/// Everything outside the engine that it works with. Tests put pretend ones in.
#[derive(Clone)]
pub struct EngineParts {
    /// Where it keeps what it knows: made if need be, and its alone. See `multi_streams_store::Store::new`
    /// for which folders are refused.
    pub data_folder: PathBuf,
    /// Where downloads go until the user picks a folder.
    pub downloads_folder: PathBuf,
    pub secrets: Arc<dyn SecretStore>,
    pub shell: Arc<dyn Shell>,
    pub clock: Arc<dyn Clock>,
    pub zone: Arc<dyn TimeZone + Send + Sync>,
    pub networks: Arc<dyn NetworkSource>,
    pub connector: Arc<dyn Connector>,
    /// The same one `connector` asks. The engine fills it from the settings before anything
    /// connects.
    pub proxies: Arc<ProxyTable>,
    /// Whether `connector` can tie a connection to its network, for the window to know.
    pub can_pin: bool,
    pub http: HttpMaker,
    pub ftp: FtpMaker,
    /// Where the browser's extension can reach it: the first of them that is free. None: nowhere.
    pub browser_ports: Vec<u16>,
    pub timings: EngineTimings,
}

/// Makes the HTTP engine once the workers' runtime and the limits are there.
/// `|services| Arc::new(HttpEngine::new(services))`, or a pretend one.
pub type HttpMaker = Arc<
    dyn Fn(multi_streams_http::HttpServices) -> Arc<dyn multi_streams_http::Http> + Send + Sync,
>;

/// Makes the FTP engine, as [`HttpMaker`] does that of HTTP.
pub type FtpMaker =
    Arc<dyn Fn(multi_streams_ftp::FtpServices) -> Arc<dyn multi_streams_ftp::Ftp> + Send + Sync>;

/// Tests bring shorter ones; the app has only the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineTimings {
    /// How often a run looks at itself.
    pub tick: Duration,
    /// The least time between two updates of one download that nobody asked for.
    pub update: Duration,
    /// How often a running download is saved.
    pub checkpoint: Duration,
    /// How long after they change the counts of data use are saved.
    pub save_usage: Duration,
    /// How often the networks are looked at without a hint.
    pub look: Duration,
    pub http: HttpTimings,
    pub uploads: UploadTimings,
    pub browser: BridgeTimings,
}

impl Default for EngineTimings {
    fn default() -> Self {
        Self {
            tick: Duration::from_millis(500),
            update: Duration::from_millis(200),
            checkpoint: Duration::from_secs(15),
            save_usage: Duration::from_secs(10),
            look: Duration::from_secs(1),
            http: HttpTimings::default(),
            uploads: UploadTimings::default(),
            browser: BridgeTimings::default(),
        }
    }
}

impl EngineParts {
    /// This computer's own networks, clock, secrets and HTTP. It blocks for a moment.
    pub fn system(
        data_folder: PathBuf,
        downloads_folder: PathBuf,
        shell: Arc<dyn Shell>,
        zone: Arc<dyn TimeZone + Send + Sync>,
    ) -> Result<Self, Error> {
        let networks = SystemNetworks::new().map_err(|error| Error::from_connection(&error))?;
        let proxies = Arc::new(ProxyTable::default());
        let connector = PinnedConnector::new(proxies.clone(), NetTimings::default())?;
        Ok(Self {
            data_folder,
            downloads_folder,
            secrets: Arc::new(Dpapi),
            shell,
            clock: Arc::new(SystemClock),
            zone,
            networks: Arc::new(networks),
            can_pin: connector.can_pin(),
            connector: Arc::new(connector),
            proxies,
            http: Arc::new(|services| Arc::new(HttpEngine::new(services))),
            ftp: Arc::new(|services| Arc::new(FtpEngine::new(services))),
            browser_ports: multi_streams_bridge::PORTS.to_vec(),
            timings: EngineTimings::default(),
        })
    }
}

pub struct Engine;

impl Engine {
    /// Starts it, and returns at once: what was saved is read on its own thread. Until that is done
    /// the first [snapshot](multi_streams_types::engine::EngineEvent::Snapshot) and every answer wait.
    ///
    /// Fails if the data folder can't be used, such as when another copy of the app has it. That
    /// takes a second to find out, as the other may just be quitting.
    ///
    /// It ends with [`EngineHandle::shutdown`], or when the last handle is dropped.
    pub fn start(parts: EngineParts) -> Result<EngineHandle, Error> {
        actor::start(parts)
    }
}

/// The data folder of the app: `Multi Streams` in the user's application data, which `roaming` is.
pub fn data_folder(roaming: &Path) -> PathBuf {
    roaming.join(multi_streams_store::DEFAULT_FOLDER_NAME)
}
