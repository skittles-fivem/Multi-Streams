//! The manager's part: runs, saving, and what lasts of an upload when Multi Streams is killed.

use super::*;

pub const KIB: u64 = 1024;
const PATIENCE: Duration = Duration::from_secs(40);

pub fn sizes() -> Sizes {
    Sizes {
        mark: 64 * KIB,
        block: 16 * KIB,
        tail: 4 * KIB,
        tail_after_restart: 64 * KIB,
        margin: KIB,
        enough: 256,
        read: 4 * KIB,
    }
}

pub fn timings() -> UploadTimings {
    let ms = Duration::from_millis;
    UploadTimings {
        connect: ms(2_000),
        stall: ms(5_000),
        reply: ms(500),
        old_writer: ms(2_000),
        pause: ms(1_000),
        settle: ms(1),
        missing: [ms(1); 3],
        retry: [ms(1), ms(2), ms(2), ms(3), ms(3)],
        progress: ms(3),
        give_back: PATIENCE,
        recover: ms(10_000),
    }
}

pub fn path(path: &str) -> RemotePath {
    RemotePath::parse(path).unwrap()
}

pub fn name(name: &str) -> RemoteName {
    RemoteName::new(name).unwrap()
}

pub fn random(size: u64, seed: u64) -> Vec<u8> {
    let mut random = Random(seed);
    let words = (0..size.div_ceil(8)).flat_map(|_| random.next_u64().to_le_bytes());
    words.take(size as usize).collect()
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum End {
    AllEnded,
    Asked(QuestionKind),
    Failed(Error),
    GaveBack(WaitReason),
    Killed,
    /// Stopped by the test.
    Paused,
}

struct ToChannel(Sender<WorkerEvent>);

impl EventSink for ToChannel {
    fn send(&self, event: WorkerEvent) {
        let _ = self.0.send(event);
    }
}

type Then = Box<dyn FnOnce(&mut Rig)>;

pub struct Rig {
    pub folder: TestFolder,
    /// What each file on this computer has, and when it was written.
    sources: Vec<(std::path::PathBuf, Vec<u8>)>,
    pub tricks: Arc<Tricks>,
    pub server: FakeServer,
    pub hashes: Arc<FakeHashes>,
    pub limits: Arc<FakeLimits>,
    pub timings: UploadTimings,
    pub sizes: Sizes,
    /// On the disk: the upload and its plan.
    disk: (Download, UploadPlan),
    pub download: Download,
    pub plan: UploadPlan,
    pub uploader: Uploader,
    runtime: Option<Runtime>,
    events: Receiver<WorkerEvent>,
    sink: Arc<ToChannel>,
    outbox: Outbox,
    run: u64,
    question: Option<Question>,
    end: Option<End>,
    /// Saving fails with this.
    pub no_saving: Option<Error>,
    pub saves: u64,
    /// The bytes said to have gone out.
    pub arrived: u64,
    /// Every file that was over, and how.
    pub ended: Vec<(u32, FileState)>,
    /// How many files a check could compare with nothing, and why.
    pub not_compared: Vec<(u32, ErrorKind)>,
    /// The most confirmed that was seen while a run was on.
    pub seen_confirmed: Vec<u64>,
    /// Looks at the state on every change. Ends the run if it says so.
    pub watch: Box<dyn FnMut(&Download) -> bool>,
    then: Option<Then>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

fn runtime() -> Runtime {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all().build().unwrap()
}

impl Rig {
    /// One file, to /data/a.pkg.
    pub fn single(data: Vec<u8>) -> Self {
        Self::new(vec![("a.pkg", data)], false)
    }

    /// One file as [`Self::single`], with nothing made smaller.
    pub fn at_real_size(size: u64) -> Self {
        let mut rig = Self::single(vec![0; size as usize]);
        rig.sizes = Sizes::default();
        rig.restart();
        rig
    }

    /// Files into /data/game, some of them in folders.
    pub fn folder(files: Vec<(&str, Vec<u8>)>) -> Self {
        Self::new(files, true)
    }

    fn new(files: Vec<(&str, Vec<u8>)>, is_folder: bool) -> Self {
        let folder = TestFolder::new();
        let server = FakeServer::default();
        server.put(&path("/data/other.txt"), "somebody else’s");
        server.take_calls();
        let top = match is_folder {
            true => path("/data/game"),
            false => path("/data"),
        };
        let mut plan = UploadPlan::default();
        if is_folder {
            plan.folders.push(top.clone());
        }
        let mut sources = Vec::new();
        for (file, data) in files {
            let local = folder.join(file);
            std::fs::create_dir_all(local.parent().unwrap()).unwrap();
            std::fs::write(&local, &data).unwrap();
            let into = match file.rsplit_once('/') {
                Some((into, _)) => path(&format!("{top}/{into}")),
                None => top.clone(),
            };
            if !plan.folders.contains(&into) && is_folder {
                plan.folders.push(into.clone());
            }
            plan.files.push(PlannedFile {
                source: multi_streams_fsio::source::look(&local).unwrap(),
                folder: into,
                name: name(file.rsplit('/').next().unwrap()),
                state: FileState::Unfinished,
            });
            sources.push((local, data));
        }
        let mut download = multi_streams_types::fakes::upload(1, 0);
        download.info.total_bytes = plan.total_bytes();
        download.info.networks = vec![DownloadNetwork::new(&network("Wi-Fi", 1), true)];
        let details = &mut upload(&mut download).details;
        details.address = ServerAddress::ftp("127.0.0.1", 2121);
        if is_folder {
            details.name = name("game");
            details.files.clear();
            details.progress = Some(FolderProgress {
                source: folder.path().to_owned(),
                files_at_once: FilesAtOnce::Auto,
                total: plan.files.len() as u32,
                ..FolderProgress::default()
            });
        } else {
            let file = &plan.files[0];
            details.name = file.name.clone();
            details.files = vec![FileUpload::new(
                0,
                file.source.clone(),
                file.folder.clone(),
                file.name.clone(),
                IfExists::Ask,
            )];
        }
        let tricks = Arc::new(Tricks::new(server.clone()));
        let hashes = Arc::new(FakeHashes::default());
        let limits = Arc::new(FakeLimits::default());
        let runtime = runtime();
        let (sender, events) = channel();
        let uploader = make(
            &tricks,
            &hashes,
            &limits,
            (timings(), sizes()),
            &download,
            &plan,
            &runtime,
        );
        Self {
            folder,
            sources,
            tricks,
            server,
            hashes,
            limits,
            timings: timings(),
            sizes: sizes(),
            disk: (download.clone(), plan.clone()),
            download,
            plan,
            uploader,
            runtime: Some(runtime),
            events,
            sink: Arc::new(ToChannel(sender)),
            outbox: Outbox::default(),
            run: 0,
            question: None,
            end: None,
            no_saving: None,
            saves: 0,
            arrived: 0,
            ended: Vec::new(),
            not_compared: Vec::new(),
            seen_confirmed: Vec::new(),
            watch: Box::new(|_| false),
            then: None,
        }
    }

    pub fn details(&mut self) -> &mut multi_streams_types::upload::UploadDetails {
        &mut upload(&mut self.download).details
    }

    pub fn file(&self) -> &FileUpload {
        match &self.download.transfer {
            state::Transfer::Upload(upload) => &upload.details.files[0],
            _ => unreachable!(),
        }
    }

    pub fn partial(&self) -> RemotePath {
        self.file().partial_path().unwrap()
    }

    pub fn result(&self) -> UploadResult {
        self.file().result.unwrap()
    }

    pub fn source(&self) -> std::path::PathBuf {
        self.sources[0].0.clone()
    }

    pub fn change_source(&mut self, data: Vec<u8>) {
        std::fs::write(self.source(), &data).unwrap();
        self.sources[0].1 = data;
    }

    /// The transfer as after a start of Multi Streams, from what is on the disk. Without `timings` the ones
    /// it has.
    pub fn restart(&mut self) {
        for path in std::mem::take(&mut *self.tricks.writing.lock().unwrap()) {
            if let Some(data) = self.server.file(&path) {
                self.tricks.was_cut_off.store(true, Ordering::SeqCst);
                let mut cut_off = self.tricks.cut_off.lock().unwrap();
                cut_off.insert(path, data.len() as u64);
            }
        }
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_secs(10));
        }
        self.tricks.fuse.store(-1, Ordering::SeqCst);
        self.tricks.is_dead.store(false, Ordering::SeqCst);
        self.tricks.writing.lock().unwrap().clear();
        let (sender, events) = channel();
        (self.sink, self.events) = (Arc::new(ToChannel(sender)), events);
        (self.download, self.plan) = self.disk.clone();
        self.download.info.status = DownloadStatus::Paused { since: 0 };
        self.download.info.bytes_sent = 0;
        for network in &mut self.download.info.networks {
            network.bytes_sent = 0;
        }
        upload(&mut self.download).streams.clear();
        let runtime = runtime();
        self.uploader = make(
            &self.tricks,
            &self.hashes,
            &self.limits,
            (self.timings, self.sizes),
            &self.download,
            &self.plan,
            &runtime,
        );
        self.runtime = Some(runtime);
        (self.outbox, self.end, self.run) = (Outbox::default(), None, 0);
    }

    pub fn call<T>(&mut self, call: impl FnOnce(&mut Uploader, &mut TransferCx) -> T) -> T {
        let mut cx = TransferCx {
            download: &mut self.download,
            now: Instant::now(),
            wall: 1_000,
            present: None,
            outbox: &mut self.outbox,
        };
        let result = call(&mut self.uploader, &mut cx);
        let snapshot = Snapshot {
            downloads: vec![self.download.clone()],
            ..Snapshot::default()
        };
        // One that says it is over isn't taken for running any more.
        let found = check::problems(None, &snapshot);
        assert_eq!(found, [""; 0], "{:#?}", self.download);
        result
    }

    /// What the test has set up is on the disk too.
    pub fn save_now(&mut self) {
        self.save();
        self.saves = 0;
    }

    fn save(&mut self) {
        self.saves += 1;
        self.disk = (self.download.clone(), self.plan.clone());
        let mut marks = self.tricks.marks.lock().unwrap();
        for file in &upload(&mut self.download).details.files {
            if let Some(partial) = file.partial_path() {
                marks.insert(partial, file.sent_mark);
            }
        }
    }

    fn act(&mut self) {
        while !self.outbox.actions.is_empty() || !self.outbox.arrived.is_empty() {
            let outbox = std::mem::take(&mut self.outbox);
            self.arrived += outbox.arrived.iter().map(|a| a.bytes).sum::<u64>();
            for action in outbox.actions {
                if self.end.is_some() && action != HostAction::Changed {
                    // Said after the end: nobody listens any more.
                    continue;
                }
                match action {
                    HostAction::Changed | HostAction::Reconcile => {}
                    HostAction::Save { ticket } => {
                        if self.tricks.burns() {
                            return;
                        }
                        let result = match self.no_saving.clone() {
                            Some(error) => Err(error),
                            None => {
                                self.save();
                                Ok(())
                            }
                        };
                        if self.tricks.burns() {
                            return;
                        }
                        self.call(|uploader, cx| uploader.saved(ticket, result, cx));
                    }
                    HostAction::SourceSent { index, source } => {
                        self.plan.files[index as usize].source = source;
                    }
                    HostAction::NotCompared { files, error } => {
                        self.not_compared.push((files, error.kind()));
                    }
                    HostAction::FileEnded { index, state } => {
                        self.plan.files[index as usize].state = state.clone();
                        self.ended.push((index, state));
                    }
                    HostAction::AllEnded => self.end = Some(End::AllEnded),
                    HostAction::Ask { question } => {
                        assert!(question.id.0 > 999, "it goes up over restarts");
                        self.end = Some(End::Asked(question.kind.clone()));
                        self.question = Some(question);
                    }
                    HostAction::GiveBackPlace { reason } => {
                        self.end = Some(End::GaveBack(reason));
                    }
                    HostAction::FailDownload { error, discard } => {
                        assert!(!discard, "nothing of an upload is ours to throw away");
                        self.end = Some(End::Failed(error));
                    }
                    other => panic!("{other:?}"),
                }
            }
        }
    }

    /// One run. Where [`Self::watch`] would end it, `then` is done instead, once.
    pub fn go_and(&mut self, then: impl FnOnce(&mut Self) + 'static) -> End {
        self.then = Some(Box::new(then));
        self.go()
    }

    /// One run, to its end.
    pub fn go(&mut self) -> End {
        assert_eq!(self.uploader.workers(), 0);
        self.end = None;
        self.run += 1;
        self.download.info.status = DownloadStatus::Downloading;
        let run = Run {
            download: self.download.id(),
            id: RunId(self.run),
            events: self.sink.clone(),
        };
        self.uploader.reset(run);
        self.call(|uploader, cx| uploader.reconcile(cx));
        let until = Instant::now() + PATIENCE;
        let mut next_tick = Instant::now();
        let end = loop {
            self.act();
            if self.tricks.is_dead.load(Ordering::SeqCst) {
                return End::Killed;
            }
            if let Some(end) = self.end.clone() {
                break end;
            }
            let waiting = self.uploader.lanes.values().map(|lane| &lane.waiting);
            let waiting: Vec<_> = waiting.collect();
            assert!(
                Instant::now() < until,
                "it hangs: {waiting:?} {:#?}",
                self.download
            );
            if (self.watch)(&self.download) {
                if let Some(then) = self.then.take() {
                    self.watch = Box::new(|_| false);
                    then(self);
                    continue;
                }
                break End::Paused;
            }
            if Instant::now() >= next_tick {
                next_tick = Instant::now() + Duration::from_millis(10);
                self.call(|uploader, cx| uploader.tick(cx));
                continue;
            }
            self.next_event(Duration::from_millis(5));
            let confirmed = self.download.info.bytes_downloaded;
            if self.seen_confirmed.last() != Some(&confirmed) {
                self.seen_confirmed.push(confirmed);
            }
        };
        self.end = Some(end.clone());
        let why = match &end {
            End::AllEnded => Stop::Finished,
            End::Failed(_) => Stop::Failed,
            _ => Stop::Paused,
        };
        self.call(|uploader, cx| uploader.stop(why, cx));
        while self.uploader.workers() > 0 {
            assert!(Instant::now() < until, "a worker never ends");
            self.act();
            if self.tricks.is_dead.load(Ordering::SeqCst) {
                return End::Killed;
            }
            self.next_event(Duration::from_millis(5));
        }
        self.act();
        self.download.info.status = DownloadStatus::Paused { since: 0 };
        self.call(|uploader, cx| uploader.reconcile(cx));
        self.save();
        end
    }

    fn next_event(&mut self, wait: Duration) {
        match self.events.recv_timeout(wait) {
            Ok(event) => self.call(|uploader, cx| uploader.on_event(event, cx)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => unreachable!("the rig has one end itself"),
        }
    }

    /// The user's answer to the last question.
    pub fn answer(&mut self, answer: Answer) {
        let question = self.question.take().expect("nothing was asked");
        assert!(question.takes(question.id, &answer), "{question:?}");
        self.call(|uploader, cx| uploader.answered(&question, &answer, cx));
        self.save();
    }

    /// Nothing anybody did may touch the user's own files, or another's on the server.
    pub fn check_untouched(&self) {
        for (path, data) in &self.sources {
            assert!(std::fs::read(path).unwrap() == *data, "{path:?} changed");
        }
        let other = self.server.file(&path("/data/other.txt")).unwrap();
        assert_eq!(other, "somebody else’s".as_bytes());
    }

    /// The single file is there, whole, under this name.
    pub fn check_whole(&self, at: &str) {
        let there = self.server.file(&path(at));
        assert!(
            there.as_ref() == Some(&self.sources[0].1),
            "{at} isn’t whole"
        );
        self.check_untouched();
    }
}

fn make(
    tricks: &Arc<Tricks>,
    hashes: &Arc<FakeHashes>,
    limits: &Arc<FakeLimits>,
    (timings, sizes): (UploadTimings, Sizes),
    download: &Download,
    plan: &UploadPlan,
    runtime: &Runtime,
) -> Uploader {
    let state::Transfer::Upload(upload) = &download.transfer else {
        unreachable!()
    };
    let parts = UploaderParts {
        job: UploadJob {
            login: ServerLogin {
                address: upload.details.address.clone(),
                password: None,
            },
            plan: Arc::new(plan.clone()),
            hashes: hashes.clone(),
            greeting: upload.details.greeting.clone(),
        },
        remotes: Arc::new(TrickyRemotes(tricks.clone())),
        limits: limits.clone(),
        handle: runtime.handle().clone(),
        timings,
    };
    Uploader::with_sizes(parts, sizes)
}
