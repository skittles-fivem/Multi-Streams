//! A server in front of the pretend one, which does what that can't: stop everything at a given
//! step, answer wrongly, be slow, and watch what is asked of it.

use super::*;

type OnOpen = Box<dyn FnMut(u64, &FakeServer) -> Option<SessionError> + Send>;

pub struct Tricks {
    pub server: FakeServer,
    /// Steps until everything stops, as if Multi Streams was killed. Below 0 for never.
    pub fuse: AtomicI64,
    pub is_dead: AtomicBool,
    pub on_open: Mutex<OnOpen>,
    pub opens: AtomicU64,
    /// Starts of the server. No connection outlives one.
    pub starts: Arc<AtomicU64>,
    /// Bytes handed out by the loop, over all writes.
    pub handed: AtomicU64,
    pub no_resume: AtomicBool,
    /// It only ever adds to the end of a file, as with `APPE`.
    pub only_adds: AtomicBool,
    /// Asked for once each, instead of writing or after it.
    pub write_errors: Mutex<Vec<SessionError>>,
    /// The next write that ends is cut to this, though the server says that all is well.
    pub cut_after_write: Mutex<Option<u64>>,
    /// An old connection cuts the file to the second once a write has got to the first.
    pub cut_at: Mutex<Option<(u64, u64)>>,
    /// The next write that ends well has its last word lost.
    pub lose_last_word: AtomicBool,
    pub pace: Mutex<Duration>,
    /// Before each time something is read back or a folder is made.
    pub pace_reads: Mutex<Duration>,
    /// Done once, right after something was deleted.
    pub on_remove: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Asked for with every write, in place of it.
    pub never_writes: Mutex<Option<SessionError>>,
    /// How far each file may be sent, by what is on our disk.
    pub marks: Mutex<BTreeMap<RemotePath, u64>>,
    /// More at once than ever should be on one file.
    pub writing: Mutex<BTreeSet<RemotePath>>,
    /// Files that are over. Nothing more may be written to what they were.
    pub most_at_once: AtomicU64,
    /// What a killed Multi Streams was writing, and how far it had got: the server has it open still.
    pub cut_off: Mutex<BTreeMap<RemotePath, u64>>,
    /// There was one.
    pub was_cut_off: AtomicBool,
    /// It cuts the file to there in the middle of the next write.
    pub cuts_later: AtomicBool,
    pub refused: AtomicU64,
}

impl Tricks {
    pub fn new(server: FakeServer) -> Self {
        Self {
            server,
            fuse: AtomicI64::new(-1),
            is_dead: AtomicBool::new(false),
            on_open: Mutex::new(Box::new(|_, _| None)),
            opens: AtomicU64::new(0),
            starts: Arc::default(),
            handed: AtomicU64::new(0),
            no_resume: AtomicBool::new(false),
            only_adds: AtomicBool::new(false),
            write_errors: Mutex::default(),
            cut_after_write: Mutex::default(),
            cut_at: Mutex::default(),
            lose_last_word: AtomicBool::new(false),
            pace: Mutex::default(),
            pace_reads: Mutex::default(),
            on_remove: Mutex::default(),
            never_writes: Mutex::default(),
            marks: Mutex::default(),
            writing: Mutex::default(),
            most_at_once: AtomicU64::new(0),
            cut_off: Mutex::default(),
            was_cut_off: AtomicBool::new(false),
            cuts_later: AtomicBool::new(false),
            refused: AtomicU64::new(0),
        }
    }

    /// Whether everything is over now.
    pub fn burns(&self) -> bool {
        if self.fuse.load(Ordering::SeqCst) >= 0 && self.fuse.fetch_sub(1, Ordering::SeqCst) == 0 {
            self.is_dead.store(true, Ordering::SeqCst);
        }
        self.is_dead.load(Ordering::SeqCst)
    }

    /// That start of the server is still the last.
    fn is_up(&self, start: u64) -> Result<(), SessionError> {
        match self.starts.load(Ordering::SeqCst) == start {
            true => Ok(()),
            false => Err(broken()),
        }
    }

    pub async fn step(&self) {
        if self.burns() {
            std::future::pending::<()>().await;
        }
    }
}

pub struct TrickyRemotes(pub Arc<Tricks>);

impl Remotes for TrickyRemotes {
    fn open<'a>(
        &'a self,
        network: &'a NetworkId,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Box<dyn RemoteSession>, SessionError>> {
        Box::pin(async move {
            let tricks = &self.0;
            tricks.step().await;
            let count = tricks.opens.fetch_add(1, Ordering::SeqCst);
            let refused = (tricks.on_open.lock().unwrap())(count, &tricks.server);
            if let Some(error) = refused {
                tricks.refused.fetch_add(1, Ordering::SeqCst);
                return Err(error);
            }
            let session = tricks.server.open(network, deadline).await;
            if matches!(session, Err(SessionError::Login(_))) {
                tricks.refused.fetch_add(1, Ordering::SeqCst);
            }
            let session = session?;
            let start = tricks.starts.load(Ordering::SeqCst);
            Ok(Box::new(TrickySession(session, self.0.clone(), start)) as Box<dyn RemoteSession>)
        })
    }

    fn use_login(&self, login: ServerLogin) {
        self.0.server.use_login(login);
    }
}

/// With the start of the server it belongs to.
struct TrickySession(Box<dyn RemoteSession>, Arc<Tricks>, u64);

impl TrickySession {
    async fn step(&mut self) -> Result<(), SessionError> {
        self.1.step().await;
        self.1.is_up(self.2)
    }
}

/// Marks a file as being written for as long as it is.
struct Writing<'a>(&'a Tricks, RemotePath);

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.0.writing.lock().unwrap().remove(&self.1);
    }
}

struct Watched<'a> {
    data: &'a mut dyn Source,
    tricks: &'a Tricks,
    path: &'a RemotePath,
    at: u64,
    start: u64,
}

impl Source for Watched<'_> {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, SessionError>> {
        Box::pin(async move {
            self.tricks.step().await;
            let next = self.data.next().await?;
            if let Some(bytes) = &next {
                self.at += bytes.len() as u64;
                self.tricks
                    .handed
                    .fetch_add(bytes.len() as u64, Ordering::SeqCst);
                let mark = self.tricks.marks.lock().unwrap().get(self.path).copied();
                assert!(
                    mark.unwrap_or(0) >= self.at,
                    "sent up to {} with {mark:?} on the disk",
                    self.at
                );
            }
            if self.tricks.cuts_later.load(Ordering::SeqCst)
                && let Some(end) = self.tricks.cut_off.lock().unwrap().remove(self.path)
                && let Some(mut all) = self.tricks.server.file(self.path)
            {
                all.truncate(end as usize);
                self.tricks.server.put(self.path, all);
            }
            let is_due = |cut: &mut (u64, u64)| self.at >= cut.0;
            if let Some((_, end)) = self.tricks.cut_at.lock().unwrap().take_if(is_due) {
                let mut all = self.tricks.server.file(self.path).unwrap();
                all.truncate(end as usize);
                self.tricks.server.put(self.path, all);
            }
            let pace = *self.tricks.pace.lock().unwrap();
            if pace > Duration::ZERO {
                tokio::time::sleep(pace).await;
            }
            self.tricks.step().await;
            self.tricks.is_up(self.start)?;
            Ok(next)
        })
    }

    fn sent(&mut self, bytes: u64) {
        self.data.sent(bytes);
    }
}

impl RemoteFile for TrickySession {
    fn greeting(&self) -> &Greeting {
        self.0.greeting()
    }

    fn can_go_on_at(&self, wanted: u64, size: u64) -> Option<u64> {
        if self.1.only_adds.load(Ordering::SeqCst) && wanted != size {
            return None;
        }
        match self.1.no_resume.load(Ordering::SeqCst) {
            true => None,
            false => self.0.can_go_on_at(wanted, size),
        }
    }

    fn stat<'a>(
        &'a mut self,
        path: &'a RemotePath,
    ) -> BoxFuture<'a, Result<Option<RemoteInfo>, SessionError>> {
        Box::pin(async move {
            self.step().await?;
            self.0.stat(path).await
        })
    }

    fn write<'a>(
        &'a mut self,
        path: &'a RemotePath,
        how: WriteMode,
        data: &'a mut dyn Source,
    ) -> BoxFuture<'a, Result<Written, SessionError>> {
        Box::pin(async move {
            let tricks = self.1.clone();
            self.step().await?;
            let is_alone = tricks.writing.lock().unwrap().insert(path.clone());
            assert!(is_alone, "two write to {path}");
            let _writing = Writing(&tricks, path.clone());
            let count = tricks.writing.lock().unwrap().len() as u64;
            tricks.most_at_once.fetch_max(count, Ordering::SeqCst);
            let error = tricks.write_errors.lock().unwrap().pop();
            let error = error.or_else(|| tricks.never_writes.lock().unwrap().clone());
            if let Some(error) = error {
                return Err(error);
            }
            let at = match how {
                WriteMode::GoOn { from } => from,
                _ => 0,
            };
            let mut data = Watched {
                data,
                tricks: &tricks,
                path,
                at,
                start: self.2,
            };
            let written = self.0.write(path, how, &mut data).await?;
            if let Some(size) = tricks.cut_after_write.lock().unwrap().take() {
                let mut all = tricks.server.file(path).unwrap();
                all.truncate(size as usize);
                tricks.server.put(path, all);
            }
            if tricks.lose_last_word.swap(false, Ordering::SeqCst) {
                return Err(broken());
            }
            Ok(written)
        })
    }

    fn settle(&mut self, deadline: Instant) -> BoxFuture<'_, WriterState> {
        Box::pin(async move {
            match self.step().await {
                Ok(()) => self.0.settle(deadline).await,
                Err(_) => WriterState::MayBeOpen(multi_streams_types::upload::DataPorts {
                    local: 1,
                    remote: 1,
                }),
            }
        })
    }

    fn read_back<'a>(
        &'a mut self,
        path: &'a RemotePath,
        range: std::ops::Range<u64>,
        to: &'a mut dyn Sink,
    ) -> BoxFuture<'a, Result<(), SessionError>> {
        Box::pin(async move {
            self.step().await?;
            let pace = *self.1.pace_reads.lock().unwrap();
            tokio::time::sleep(pace).await;
            self.0.read_back(path, range, to).await
        })
    }

    fn rename<'a>(
        &'a mut self,
        from: &'a RemotePath,
        to: &'a RemotePath,
        replace: bool,
    ) -> BoxFuture<'a, Result<Renamed, SessionError>> {
        Box::pin(async move {
            self.step().await?;
            let renamed = self.0.rename(from, to, replace).await;
            // Its answer is lost.
            self.step().await?;
            renamed
        })
    }

    fn remove<'a>(&'a mut self, what: &'a Removable) -> BoxFuture<'a, Result<(), SessionError>> {
        Box::pin(async move {
            self.step().await?;
            let removed = self.0.remove(what).await;
            if let Some(then) = self.1.on_remove.lock().unwrap().take() {
                then();
            }
            self.step().await?;
            removed
        })
    }
}

impl RemoteFolder for TrickySession {
    fn list<'a>(
        &'a mut self,
        folder: &'a RemotePath,
    ) -> BoxFuture<'a, Result<multi_streams_types::remote::Listing, SessionError>> {
        self.0.list(folder)
    }

    fn make<'a>(&'a mut self, folder: &'a RemotePath) -> BoxFuture<'a, Result<(), SessionError>> {
        Box::pin(async move {
            self.step().await?;
            let pace = *self.1.pace_reads.lock().unwrap();
            tokio::time::sleep(pace).await;
            let made = self.0.make(folder).await;
            self.step().await?;
            made
        })
    }
}

impl RemoteSession for TrickySession {
    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        self.0.close()
    }
}

pub fn broken() -> SessionError {
    let text = "The pretend connection broke";
    SessionError::Connection(Error::new(ErrorKind::ConnectionInterrupted, text))
}

pub fn refusal(kind: ErrorKind) -> SessionError {
    SessionError::Final(Error::new(kind, "No"))
}
