//! Stand-ins for the traits of this crate, for tests. Built only with the feature `fakes`.

pub mod check;

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use crate::clock::Clock;
use crate::engine::{
    Change, Command, EngineApi, EngineEvent, EventSource, EventStream, Mirror, Reply, Snapshot,
    engine_is_gone,
};
use crate::error::Error;
use crate::future::BoxFuture;
use crate::identity::FileIdentity;
use crate::ids::{DownloadId, ServerId};
use crate::layout::plan_blocks;
use crate::protocol::Direction;
use crate::remote::{RemoteName, RemotePath, ServerAddress};
use crate::secret::{SecretError, SecretStore};
use crate::shell::{Shell, Toast};
use crate::state::{
    Applied, Details, Download, DownloadInfo, DownloadStatus, FinishedDownload, HttpDetails,
    HttpTransfer, Secret, Streams, Transfer, UnixMillis,
};
use crate::taskbar::TaskbarProgress;
use crate::upload::{
    BlockHash, Checked, FileUpload, HashStore, IfExists, SourceFile, UploadDetails, UploadStep,
    UploadTransfer,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// --- the clock ----------------------------------------------------------------------------------

/// A clock that stands still until it is told to go on.
#[derive(Debug)]
pub struct ManualClock(Mutex<(Instant, UnixMillis)>);

impl ManualClock {
    pub fn at(wall: UnixMillis) -> Self {
        Self(Mutex::new((Instant::now(), wall)))
    }

    /// Lets time pass, on both clocks.
    pub fn advance(&self, by: Duration) {
        let mut time = lock(&self.0);
        time.0 += by;
        time.1 += by.as_millis() as UnixMillis;
    }

    /// The user sets the clock: nothing else moves.
    pub fn set_wall(&self, wall: UnixMillis) {
        lock(&self.0).1 = wall;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        lock(&self.0).0
    }

    fn wall(&self) -> UnixMillis {
        lock(&self.0).1
    }
}

// --- secrets ------------------------------------------------------------------------------------

/// Seals by reversing, and can be told to refuse, as in a session whose keys can't be used.
#[derive(Debug, Default)]
pub struct FakeSecrets {
    refuses: Mutex<bool>,
}

impl FakeSecrets {
    const TAG: &str = "fake:";

    pub fn refuse(&self, refuse: bool) {
        *lock(&self.refuses) = refuse;
    }

    fn check(&self) -> Result<(), SecretError> {
        if *lock(&self.refuses) {
            Err(SecretError::Refused { code: None })
        } else {
            Ok(())
        }
    }
}

impl SecretStore for FakeSecrets {
    fn seal(&self, secret: &Secret) -> Result<String, SecretError> {
        self.check()?;
        let reversed: String = secret.reveal().chars().rev().collect();
        Ok(format!("{}{reversed}", Self::TAG))
    }

    fn unseal(&self, sealed: &str) -> Result<Secret, SecretError> {
        self.check()?;
        let reversed = sealed
            .strip_prefix(Self::TAG)
            .ok_or(SecretError::UnknownFormat)?;
        Ok(Secret::new(reversed.chars().rev().collect::<String>()))
    }
}

// --- the desktop --------------------------------------------------------------------------------

/// One call of a [`Shell`] method.
#[derive(Debug, Clone, PartialEq)]
pub enum ShellCall {
    Toast(Toast),
    Taskbar(TaskbarProgress),
    KeepAwake(bool),
    Recycle(Vec<PathBuf>),
    Reveal(PathBuf),
    Open(PathBuf),
    OpenLink(String),
    OpenNetworkSettings,
}

/// Writes down what it is asked, and touches nothing.
#[derive(Debug, Default)]
pub struct FakeShell {
    calls: Mutex<Vec<ShellCall>>,
    failure: Mutex<Option<Error>>,
}

impl FakeShell {
    /// What it was asked since the last time, in order.
    pub fn take_calls(&self) -> Vec<ShellCall> {
        std::mem::take(&mut lock(&self.calls))
    }

    /// Has every method that can fail do so from now on, or work again.
    pub fn fail_with(&self, failure: Option<Error>) {
        *lock(&self.failure) = failure;
    }

    fn note(&self, call: ShellCall) -> Result<(), Error> {
        lock(&self.calls).push(call);
        lock(&self.failure).clone().map_or(Ok(()), Err)
    }
}

impl Shell for FakeShell {
    fn toast(&self, toast: Toast) {
        let _ = self.note(ShellCall::Toast(toast));
    }

    fn taskbar(&self, progress: TaskbarProgress) {
        let _ = self.note(ShellCall::Taskbar(progress));
    }

    fn keep_awake(&self, on: bool) {
        let _ = self.note(ShellCall::KeepAwake(on));
    }

    fn recycle(&self, files: &[PathBuf]) -> Result<(), Error> {
        self.note(ShellCall::Recycle(files.to_vec()))
    }

    fn reveal(&self, path: &Path) -> Result<(), Error> {
        self.note(ShellCall::Reveal(path.to_owned()))
    }

    fn open(&self, path: &Path) -> Result<(), Error> {
        self.note(ShellCall::Open(path.to_owned()))
    }

    fn open_link(&self, link: &str) -> Result<(), Error> {
        self.note(ShellCall::OpenLink(link.to_owned()))
    }

    fn open_network_settings(&self) -> Result<(), Error> {
        self.note(ShellCall::OpenNetworkSettings)
    }
}

// --- the engine ---------------------------------------------------------------------------------

type Answer = Box<dyn FnMut(&Command) -> Result<Reply, Error> + Send>;

/// An engine that does nothing but what its test says: for the window. Clones are the same engine.
///
/// It writes down the commands, answers them with [`Reply::Done`] or as [`Self::answer_with`]
/// says, and sends the changes it is given to every open stream.
#[derive(Clone)]
pub struct FakeEngine(Arc<Mutex<FakeState>>);

struct FakeState {
    commands: Vec<Command>,
    answer: Answer,
    state: Mirror,
    streams: Vec<Arc<Mutex<Queue>>>,
    ended: bool,
}

#[derive(Default)]
struct Queue {
    events: VecDeque<EngineEvent>,
    waker: Option<Waker>,
    ended: bool,
}

impl FakeEngine {
    pub fn new(state: Snapshot) -> Self {
        let mut mirror = Mirror::default();
        let _ = mirror.apply(EngineEvent::Snapshot(Box::new(state)));
        Self(Arc::new(Mutex::new(FakeState {
            commands: Vec::new(),
            answer: Box::new(|_| Ok(Reply::Done)),
            state: mirror,
            streams: Vec::new(),
            ended: false,
        })))
    }

    pub fn answer_with(
        &self,
        answer: impl FnMut(&Command) -> Result<Reply, Error> + Send + 'static,
    ) {
        lock(&self.0).answer = Box::new(answer);
    }

    /// The commands since the last time, in order.
    pub fn take_commands(&self) -> Vec<Command> {
        std::mem::take(&mut lock(&self.0).commands)
    }

    /// Makes a change, and sends it with the next number. Panics if it doesn't follow from the
    /// state before.
    pub fn change(&self, change: Change) {
        let mut fake = lock(&self.0);
        let number = fake.state.state().map_or(0, |state| state.number) + 1;
        let event = EngineEvent::Change { number, change };
        assert_eq!(fake.state.apply(event.clone()), Applied::Yes, "{event:?}");
        fake.post(&event);
    }

    /// Sends an event as it is, such as one with a gap before it.
    pub fn send_raw(&self, event: &EngineEvent) {
        lock(&self.0).post(event);
    }
}

impl FakeState {
    fn post(&mut self, event: &EngineEvent) {
        // One whose other end is gone is held here alone.
        self.streams.retain(|stream| Arc::strong_count(stream) > 1);
        for stream in &self.streams {
            lock(stream).update(|queue| queue.events.push_back(event.clone()));
        }
    }
}

impl Queue {
    fn update(&mut self, change: impl FnOnce(&mut Self)) {
        change(self);
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

struct FakeStream(Arc<Mutex<Queue>>);

impl EventSource for FakeStream {
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<EngineEvent>> {
        let mut queue = lock(&self.0);
        match queue.events.pop_front() {
            Some(event) => Poll::Ready(Some(event)),
            None if queue.ended => Poll::Ready(None),
            None => {
                queue.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl EngineApi for FakeEngine {
    fn send(&self, command: Command) -> BoxFuture<'static, Result<Reply, Error>> {
        let mut fake = lock(&self.0);
        let answer = if fake.ended {
            Err(engine_is_gone())
        } else {
            let answer = (fake.answer)(&command);
            fake.commands.push(command);
            answer
        };
        Box::pin(std::future::ready(answer))
    }

    fn events(&self) -> EventStream {
        let mut fake = lock(&self.0);
        let mut queue = Queue {
            ended: fake.ended,
            ..Queue::default()
        };
        if let Some(state) = fake.state.state() {
            let snapshot = EngineEvent::Snapshot(Box::new(state.clone()));
            queue.events.push_back(snapshot);
        }
        let queue = Arc::new(Mutex::new(queue));
        fake.streams.push(queue.clone());
        EventStream::new(FakeStream(queue))
    }

    fn shutdown(&self) -> BoxFuture<'static, ()> {
        let mut fake = lock(&self.0);
        fake.ended = true;
        for stream in &fake.streams {
            lock(stream).update(|queue| queue.ended = true);
        }
        Box::pin(std::future::ready(()))
    }
}

// --- downloads ----------------------------------------------------------------------------------

/// A web download that has only just begun: 10 MB in blocks of 1 MB, named after `id`.
pub fn download(id: u8, started_at: UnixMillis) -> Download {
    let block_size = 1_000_000;
    let total_bytes = 10 * block_size;
    Download {
        info: DownloadInfo {
            id: DownloadId::from_random_bytes([id; 16]),
            direction: Direction::Download,
            url: format!("http://127.0.0.1/file-{id}.bin"),
            file_name: format!("file-{id}.bin"),
            destination_path: Some(format!(r"C:\Downloads\file-{id}.bin").into()),
            total_bytes,
            bytes_downloaded: 0,
            bytes_sent: 0,
            speed: 0.0,
            time_left_seconds: None,
            status: DownloadStatus::Downloading,
            started_at,
            total_paused_ms: 0,
            failed_at: None,
            scheduled: false,
            networks: Vec::new(),
            speed_history: Default::default(),
            peak_speed: None,
        },
        transfer: Transfer::Http(HttpTransfer {
            details: HttpDetails {
                block_size,
                streams_per_network: Some(Streams::Auto),
                ..HttpDetails::default()
            },
            streams: Vec::new(),
            blocks: plan_blocks(total_bytes, block_size).unwrap_or_default(),
        }),
        seq: 1,
    }
}

/// The same download or upload, complete. An upload of one file only.
pub fn finished(download: &Download) -> FinishedDownload {
    let mut info = download.info.clone();
    info.bytes_downloaded = info.total_bytes;
    info.status = DownloadStatus::Completed {
        at: info.started_at + 60_000,
    };
    let mut details = download.transfer.clone().into_details();
    if let Details::Upload(upload) = &mut details {
        for file in &mut upload.files {
            let size = file.source.size;
            file.partial_name = file.final_name.partial("abcd1234");
            (file.step, file.sent_mark) = (UploadStep::Done, size);
            (file.confirmed, file.compared_to) = (size, size);
            file.result = Some(file.result_with(Checked::ResumePoints));
        }
    }
    FinishedDownload {
        info,
        units_written: download.transfer.block_count() as u32,
        details,
        file_missing: false,
        downloaded_files: Vec::new(),
        file: None,
    }
}

// --- uploads ------------------------------------------------------------------------------------

/// The pretend source of [`upload`].
pub fn source(id: u8, size: u64) -> SourceFile {
    SourceFile {
        path: format!(r"C:\Mine\file-{id}.bin").into(),
        identity: FileIdentity::new(1, u128::from(id) + 1),
        size,
        modified: 1,
        changed: Some(1),
    }
}

/// An upload of one file that has only just begun: 10 MB to `/data` on 127.0.0.1:2121.
pub fn upload(id: u8, started_at: UnixMillis) -> Download {
    let total_bytes = 10_000_000;
    let address = ServerAddress::ftp("127.0.0.1", 2121);
    let folder = RemotePath::parse("/data").expect("a path");
    let name = RemoteName::new(format!("file-{id}.bin")).expect("a name");
    let file = FileUpload::new(
        0,
        source(id, total_bytes),
        folder.clone(),
        name.clone(),
        IfExists::Ask,
    );
    let mut upload = download(id, started_at);
    upload.info.direction = Direction::Upload;
    upload.info.url = address.link(&folder.join(name.clone()));
    upload.info.destination_path = None;
    upload.transfer = Transfer::Upload(Box::new(UploadTransfer {
        details: UploadDetails {
            server: Some(ServerId::from_random_bytes([1; 16])),
            address,
            folder,
            name,
            if_exists: IfExists::Ask,
            check_whole: false,
            greeting: None,
            progress: None,
            files: vec![file],
            question: None,
            waiting: None,
        },
        streams: Vec::new(),
    }));
    upload
}

/// Keeps an upload's hashes in memory.
#[derive(Debug, Default)]
pub struct FakeHashes {
    hashes: Mutex<BTreeMap<(u32, u64), BlockHash>>,
    syncs: Mutex<u32>,
    failure: Mutex<Option<Error>>,
    /// Before a sync is through: a slow disk.
    pause: Mutex<std::time::Duration>,
}

impl FakeHashes {
    pub fn sync_takes(&self, time: std::time::Duration) {
        *lock(&self.pause) = time;
    }

    /// How often it was forced to the disk.
    pub fn syncs(&self) -> u32 {
        *lock(&self.syncs)
    }

    /// Has every call fail from now on, or work again.
    pub fn fail_with(&self, failure: Option<Error>) {
        *lock(&self.failure) = failure;
    }

    fn check(&self) -> Result<(), Error> {
        lock(&self.failure).clone().map_or(Ok(()), Err)
    }
}

impl HashStore for FakeHashes {
    fn read(&self, file: u32) -> Result<Vec<BlockHash>, Error> {
        self.check()?;
        let hashes = lock(&self.hashes);
        let unbroken = (0..).map_while(|block| hashes.get(&(file, block)).copied());
        Ok(unbroken.collect())
    }

    fn put(&self, file: u32, block: u64, hash: &BlockHash) -> Result<(), Error> {
        self.check()?;
        lock(&self.hashes).insert((file, block), *hash);
        Ok(())
    }

    fn sync(&self) -> Result<(), Error> {
        self.check()?;
        let pause = *lock(&self.pause);
        std::thread::sleep(pause);
        *lock(&self.syncs) += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::EngineHandle;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Wake;

    struct Woken(AtomicBool);

    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn now<T>(future: BoxFuture<'_, T>) -> T {
        let mut future = future;
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("not ready"),
        }
    }

    #[test]
    fn a_window_can_be_run_against_the_fake_engine() {
        let fake = FakeEngine::new(Snapshot::default());
        let engine = EngineHandle::new(fake.clone());
        let mut events = engine.events();
        let mut mirror = Mirror::default();
        assert_eq!(mirror.apply(events.try_next().unwrap()), Applied::Yes);
        assert_eq!(events.try_next(), None);

        // A waiting window is woken by a change.
        let woken = Arc::new(Woken(AtomicBool::new(false)));
        let waker = Waker::from(woken.clone());
        {
            let mut next = Box::pin(events.next());
            let poll = next.as_mut().poll(&mut Context::from_waker(&waker));
            assert!(poll.is_pending());
        }
        let started = download(1, 10);
        fake.change(Change::Removed(started.id()));
        assert!(woken.0.load(Ordering::SeqCst));
        assert_eq!(mirror.apply(events.try_next().unwrap()), Applied::Yes);
        // A stream opened later has it in its snapshot.
        let Some(EngineEvent::Snapshot(late)) = engine.events().try_next() else {
            panic!("no snapshot");
        };
        assert_eq!(late.number, 1);

        let id = started.id();
        assert_eq!(now(engine.send(Command::Pause(id))), Ok(Reply::Done));
        // The wrong kind of answer is an error, not a panic.
        assert!(now(engine.free_space("C:/".into())).is_err());
        fake.answer_with(|_| Ok(Reply::FreeSpace(Some(7))));
        assert_eq!(now(engine.free_space("C:/".into())), Ok(Some(7)));
        let commands = fake.take_commands();
        assert!(matches!(commands[0], Command::Pause(paused) if paused == id));
        assert_eq!(commands.len(), 3);

        now(engine.shutdown());
        assert!(now(engine.send(Command::Pause(id))).is_err());
        let end = std::pin::pin!(events.next()).poll(&mut Context::from_waker(Waker::noop()));
        assert_eq!(end, Poll::Ready(None));
    }

    #[test]
    fn a_manual_clock_moves_only_when_told() {
        let clock = ManualClock::at(1_000);
        let start = clock.now();
        assert_eq!(clock.now(), start);
        clock.advance(Duration::from_secs(2));
        assert_eq!(clock.now() - start, Duration::from_secs(2));
        assert_eq!(clock.wall(), 3_000);
        clock.set_wall(0);
        assert_eq!(clock.now() - start, Duration::from_secs(2));
        assert_eq!(clock.wall(), 0);
    }

    #[test]
    fn fake_secrets_come_back_or_are_refused() {
        let secrets = FakeSecrets::default();
        let sealed = secrets.seal(&Secret::new("abc")).unwrap();
        assert_eq!(secrets.unseal(&sealed), Ok(Secret::new("abc")));
        assert_eq!(secrets.unseal("abc"), Err(SecretError::UnknownFormat));
        secrets.refuse(true);
        assert_eq!(
            secrets.unseal(&sealed),
            Err(SecretError::Refused { code: None })
        );
    }

    #[test]
    fn fake_hashes_end_at_the_first_gap_and_can_fail() {
        let hashes = FakeHashes::default();
        for block in [0, 1, 3] {
            hashes.put(7, block, &[block as u8; 32]).unwrap();
        }
        assert_eq!(hashes.read(7), Ok(vec![[0; 32], [1; 32]]));
        assert_eq!(hashes.read(8), Ok(vec![]));
        hashes.sync().unwrap();
        hashes.fail_with(Some(Error::other("full")));
        assert!(hashes.sync().is_err());
        assert_eq!(hashes.syncs(), 1);
    }

    #[test]
    fn a_fake_shell_remembers_and_fails_on_demand() {
        let shell = FakeShell::default();
        shell.keep_awake(true);
        shell.fail_with(Some(Error::other("no")));
        assert!(shell.reveal(Path::new("a")).is_err());
        let calls = shell.take_calls();
        assert_eq!(
            calls,
            [ShellCall::KeepAwake(true), ShellCall::Reveal("a".into())]
        );
        assert!(shell.take_calls().is_empty());
    }
}
