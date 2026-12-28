//! Against the imitated servers of a PS5, and one that is neither.

mod files;
mod folders;
mod login;
mod looks;
mod odd;
mod quirks;
mod whole;

use std::sync::Arc;
use std::time::{Duration, Instant};

use multi_streams_net::fakes::{FakeConnector, FakeLimits};
use multi_streams_testkit::folder::TestFolder;
use multi_streams_testkit::ftp::{Config, Flavor, Handle, start};
use multi_streams_transfer::fakes::{FakeSink, FakeSource};
use multi_streams_transfer::remote::{RemoteFile, WriteMode, Written};
use multi_streams_transfer::session::SessionError;
use multi_streams_transfer::upload::UploadTimings;
use multi_streams_types::error::ErrorKind;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::remote::{RemotePath, ServerAddress, ServerLogin};
use multi_streams_types::state::Secret;

use crate::session::{FtpRemotes, FtpSession, Shared};

const BOTH: [Flavor; 2] = [Flavor::FtpSrv023, Flavor::EtaHen25b];
const PART: &str = "/.a.abcd1234.multi-part";
/// Nothing here takes as long, if it is right.
const LONG: Duration = Duration::from_secs(10);

fn millis(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn timings() -> UploadTimings {
    UploadTimings {
        connect: millis(3000),
        stall: millis(1500),
        reply: millis(1000),
        old_writer: millis(1500),
        pause: millis(1000),
        settle: millis(300),
        ..UploadTimings::default()
    }
}

fn path(path: &str) -> RemotePath {
    RemotePath::parse(path).unwrap()
}

/// Bytes that are nowhere the same as elsewhere.
fn data(size: usize) -> Vec<u8> {
    let mut random = multi_streams_testkit::Random(size as u64 + 1);
    (0..size).map(|_| random.next_u64() as u8).collect()
}

/// What a test uploads with.
struct Rig {
    connector: Arc<FakeConnector>,
    limits: Arc<FakeLimits>,
    shared: Arc<Shared>,
    address: ServerAddress,
    network: NetworkId,
}

impl Rig {
    fn to(port: u16) -> Self {
        let connector = Arc::new(FakeConnector::default());
        let limits = Arc::new(FakeLimits::default());
        Self {
            shared: Arc::new(Shared {
                connector: connector.clone(),
                limits: limits.clone(),
                timings: timings(),
                servers: Arc::default(),
            }),
            connector,
            limits,
            address: ServerAddress::ftp("console", port),
            network: "Wi-Fi".into(),
        }
    }

    fn login(&self, user: &str, password: Option<&str>) -> ServerLogin {
        ServerLogin {
            address: ServerAddress {
                user: user.into(),
                ..self.address.clone()
            },
            password: password.map(Secret::new),
        }
    }

    async fn open_as(
        &self,
        user: &str,
        password: Option<&str>,
    ) -> Result<FtpSession, SessionError> {
        let remotes = FtpRemotes::with(self.shared.clone(), self.login(user, password));
        remotes
            .session(&self.network, Instant::now() + timings().connect)
            .await
    }

    async fn open(&self) -> FtpSession {
        self.open_as("", None).await.unwrap()
    }
}

/// An imitated server of a PS5, and a rig for it.
struct Console {
    rig: Rig,
    server: Handle,
    folder: TestFolder,
}

impl std::ops::Deref for Console {
    type Target = Rig;

    fn deref(&self) -> &Rig {
        &self.rig
    }
}

impl Console {
    fn new(flavor: Flavor) -> Self {
        let folder = TestFolder::new();
        let server = start(Config::new(flavor, folder.path())).unwrap();
        Self {
            rig: Rig::to(server.port()),
            server,
            folder,
        }
    }

    fn put(&self, name: &str, data: &[u8]) {
        std::fs::write(self.folder.join(name), data).unwrap();
    }

    fn get(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.folder.join(name)).unwrap()
    }

    /// A file of zeros that takes no room.
    fn put_large(&self, name: &str, size: u64) {
        self.put(name, b"");
        multi_streams_testkit::ftp::make_sparse(&self.folder.join(name)).unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(self.folder.join(name));
        file.unwrap().set_len(size).unwrap();
    }

    /// The commands since the last time.
    fn commands(&self) -> Vec<String> {
        let commands = self.server.counters().commands;
        self.server.reset_counters();
        commands
    }
}

async fn write(
    session: &mut FtpSession,
    to: &str,
    how: WriteMode,
    data: &[u8],
) -> Result<Written, SessionError> {
    let from = match how {
        WriteMode::GoOn { from } => from,
        _ => 0,
    };
    let mut source = FakeSource::new(data.to_vec(), from);
    session.write(&path(to), how, &mut source).await
}

async fn read(
    session: &mut FtpSession,
    from: &str,
    range: std::ops::Range<u64>,
) -> Result<Vec<u8>, SessionError> {
    let mut sink = FakeSink::default();
    let read = session.read_back(&path(from), range, &mut sink).await;
    read.map(|()| sink.0)
}

async fn size(session: &mut FtpSession, of: &str) -> Option<u64> {
    session.stat(&path(of)).await.unwrap().map(|info| info.size)
}

/// The kind of an error that asking again won't change.
#[track_caller]
fn final_kind<T: std::fmt::Debug>(result: Result<T, SessionError>) -> ErrorKind {
    match result {
        Err(SessionError::Final(error)) => error.kind(),
        other => panic!("{other:?}"),
    }
}
