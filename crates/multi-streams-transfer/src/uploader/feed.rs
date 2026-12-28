//! The user's file on its way to the server: read, hashed and held back at the saved mark.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use multi_streams_fsio::UploadSource;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::transfer::{AttemptId, Worker};
use multi_streams_types::upload::FileUpload;
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::Instant;

use super::shared::{Break, Counts, Halt, Said, Tools, Watch, lock};
use crate::remote::Source;
use crate::session::{SessionError, Sink};

/// The longest wait for a limit before asking it again.
const LIMIT_LOOK: Duration = Duration::from_secs(1);
/// Given to the socket at a time: more where nothing slows it, less under a limit, so that the line
/// is never silent for long.
const SMALLEST_PIECE: usize = 4 << 10;
const LARGEST_PIECE: usize = 256 << 10;
/// The least time between two messages about what was sent.
const REPORT_EVERY: Duration = Duration::from_millis(50);

/// The user's file, open for reading alone, for jobs on disk threads.
#[derive(Clone)]
pub struct Local {
    source: Arc<UploadSource>,
    /// Dropped after the file: a worker has only ended once its jobs have.
    _worker: Arc<Worker>,
}

impl Local {
    /// Can take minutes, for a file that is only in the cloud.
    pub async fn open(path: std::path::PathBuf, worker: Arc<Worker>) -> Result<Self, Error> {
        let opened = spawn_blocking(move || {
            let opened = UploadSource::open(&path);
            opened.map(|source| Self {
                source: Arc::new(source),
                _worker: worker,
            })
        });
        opened.await.unwrap_or_else(|_| Err(broke_down()))
    }

    pub fn info(&self) -> &multi_streams_types::upload::SourceFile {
        self.source.info()
    }

    pub async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&UploadSource) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let own = self.clone();
        let done = spawn_blocking(move || {
            // As a whole, so that it goes in its own order.
            let own = own;
            job(&own.source)
        });
        done.await.unwrap_or_else(|_| Err(broke_down()))
    }

    pub async fn read(&self, offset: u64, size: u64) -> Result<Vec<u8>, Error> {
        self.run(move |source| read(source, offset, size)).await
    }
}

fn broke_down() -> Error {
    Error::other("Reading the file failed")
}

fn read(source: &UploadSource, offset: u64, size: u64) -> Result<Vec<u8>, Error> {
    let mut data = vec![0; size as usize];
    match source.read_at(offset, &mut data)? {
        read if read == data.len() => Ok(data),
        _ => {
            let text = "The file on this PC is shorter than it was";
            Err(Error::new(ErrorKind::SourceChanged, text))
        }
    }
}

/// Sends the record to the engine's thread and waits until it is on the disk.
pub async fn save(
    worker: &Worker,
    attempt: AttemptId,
    file: &Mutex<FileUpload>,
) -> Result<(), Halt> {
    let (saved, answer) = oneshot::channel();
    let file = Box::new(lock(file).clone());
    worker.send(
        attempt,
        Said::File {
            file,
            by: None,
            saved: Some(saved),
        },
    );
    match answer.await {
        Ok(result) => result.map_err(Halt::FailAll),
        // The run is over.
        Err(_) => Err(Halt::Off(Break::Stop)),
    }
}

/// Reads one part after the other, and hashes them.
struct Reader {
    local: Local,
    tools: Arc<Tools>,
    index: u32,
    at: u64,
    size: u64,
    /// Of the block that `at` is in, up to there.
    hash: Sha256,
}

enum ReadError {
    Source(Error),
    Hashes(Error),
}

impl Reader {
    /// `None` at the end of the file. Blocks.
    fn next(&mut self) -> Result<Bytes, ReadError> {
        let sizes = &self.tools.sizes;
        let block = self.at / sizes.block;
        let end = ((block + 1) * sizes.block).min(self.size);
        let size = sizes.read.min(end - self.at);
        let data = read(&self.local.source, self.at, size).map_err(ReadError::Source)?;
        self.hash.update(&data);
        self.at += size;
        if self.at == end {
            let hash = self.hash.finalize_reset().into();
            let kept = self.tools.hashes.put(self.index, block, &hash);
            kept.map_err(ReadError::Hashes)?;
        }
        Ok(data.into())
    }

    /// Hashes what of the first block comes before the place it begins at.
    fn catch_up(&mut self) -> Result<(), ReadError> {
        let from = self.at - self.at % self.tools.sizes.block;
        let mut at = from;
        while at < self.at {
            let size = self.tools.sizes.read.min(self.at - at);
            let data = read(&self.local.source, at, size).map_err(ReadError::Source)?;
            self.hash.update(&data);
            at += size;
        }
        Ok(())
    }
}

type Reading = JoinHandle<Result<(Bytes, Reader), ReadError>>;

fn read_on(mut reader: Reader, is_first: bool) -> Reading {
    spawn_blocking(move || {
        if is_first {
            reader.catch_up()?;
        }
        Ok((reader.next()?, reader))
    })
}

/// What a session writes from. No state of it is lost if the future of [`Source::next`] is dropped.
pub struct Feed {
    tools: Arc<Tools>,
    worker: Arc<Worker>,
    attempt: AttemptId,
    watch: Watch,
    network: NetworkId,
    file: Arc<Mutex<FileUpload>>,
    counts: Arc<Counts>,
    size: u64,
    /// One part is read ahead.
    reading: Option<Reading>,
    chunk: Bytes,
    /// Booked with the limits, and waiting for them.
    booked: Option<Bytes>,
    wait: Duration,
    piece: usize,
    /// After the last byte that was given out.
    at: u64,
    /// The mark that is on the disk.
    allowed: u64,
    raising: Option<JoinHandle<Result<u64, Halt>>>,
    last_report: Instant,
    /// Why it ended early, unless that was wanted.
    pub why: Option<Halt>,
}

pub struct FeedParts {
    pub tools: Arc<Tools>,
    pub worker: Arc<Worker>,
    pub attempt: AttemptId,
    pub watch: Watch,
    pub network: NetworkId,
    pub local: Local,
    /// Its record, with the mark as saved.
    pub file: Arc<Mutex<FileUpload>>,
    pub counts: Arc<Counts>,
    pub from: u64,
}

impl Feed {
    pub fn new(parts: FeedParts) -> Self {
        let (index, size, allowed) = {
            let file = lock(&parts.file);
            (file.index, file.source.size, file.sent_mark)
        };
        let reader = Reader {
            local: parts.local,
            tools: parts.tools.clone(),
            index,
            at: parts.from,
            size,
            hash: Sha256::new(),
        };
        parts.counts.up_to.store(parts.from, Ordering::Release);
        Self {
            tools: parts.tools,
            worker: parts.worker,
            attempt: parts.attempt,
            watch: parts.watch,
            network: parts.network,
            file: parts.file,
            counts: parts.counts,
            size,
            reading: (parts.from < size).then(|| read_on(reader, true)),
            chunk: Bytes::new(),
            booked: None,
            wait: Duration::ZERO,
            piece: LARGEST_PIECE,
            at: parts.from,
            allowed,
            raising: None,
            last_report: Instant::now(),
            why: None,
        }
    }

    /// How far any byte may have got.
    pub fn at(&self) -> u64 {
        self.at
    }

    /// Nothing of it goes on in the background any more, so the record is the caller's again.
    pub async fn finish(&mut self) {
        if let Some(raising) = self.raising.take() {
            raising.abort();
            let _ = raising.await;
        }
        self.counts.up_to.store(0, Ordering::Release);
    }

    async fn give(&mut self) -> Result<Option<Bytes>, Halt> {
        loop {
            match self.watch.now() {
                Some(Break::Cut) => return Err(Halt::Off(Break::Cut)),
                // A proper end: the server keeps all it got.
                Some(_) => return Ok(None),
                None => {}
            }
            if self.booked.is_none() {
                if self.at == self.size {
                    return Ok(None);
                }
                if self.chunk.is_empty() {
                    self.fetch().await?;
                    continue;
                }
                self.raise_ahead();
                if self.at == self.allowed {
                    self.wait_for_mark().await?;
                    continue;
                }
                let room = usize::try_from(self.allowed - self.at).unwrap_or(usize::MAX);
                let size = self.piece.min(self.chunk.len()).min(room);
                let piece = self.chunk.split_to(size);
                self.wait = self.tools.limits.take(&self.network, size as u64);
                self.piece = match self.wait {
                    Duration::ZERO => (self.piece * 2).min(LARGEST_PIECE),
                    wait if wait > LIMIT_LOOK => (self.piece / 2).max(SMALLEST_PIECE),
                    _ => self.piece,
                };
                self.booked = Some(piece);
            }
            while self.wait > Duration::ZERO {
                let watch = self.watch.clone();
                let nap = tokio::time::sleep(self.wait.min(LIMIT_LOOK));
                if watch.unless(nap).await.is_err() {
                    break;
                }
                self.wait = self.tools.limits.take(&self.network, 0);
            }
            if self.wait > Duration::ZERO {
                // Broken off: the top of the loop says how.
                continue;
            }
            if let Some(piece) = self.booked.take() {
                self.at += piece.len() as u64;
                return Ok(Some(piece));
            }
        }
    }

    async fn fetch(&mut self) -> Result<(), Halt> {
        let Some(reading) = &mut self.reading else {
            return Err(Halt::Source(broke_down()));
        };
        let read = match self.watch.unless(reading).await {
            Ok(read) => read,
            Err(_) => return Ok(()),
        };
        self.reading = None;
        match read {
            Ok(Ok((chunk, reader))) => {
                self.chunk = chunk;
                self.reading = (reader.at < reader.size).then(|| read_on(reader, false));
                Ok(())
            }
            Ok(Err(ReadError::Source(error))) => Err(Halt::Source(error)),
            Ok(Err(ReadError::Hashes(error))) => Err(Halt::FailAll(error)),
            Err(_) => Err(Halt::Source(broke_down())),
        }
    }

    /// Has the next mark saved while there is still something to send up to this one.
    fn raise_ahead(&mut self) {
        let step = self.tools.sizes.mark;
        let is_near = self.at + step / 2 >= self.allowed;
        if self.raising.is_some() || self.allowed >= self.size || !is_near {
            return;
        }
        let mark = (self.allowed + step).min(self.size);
        let (tools, worker, file) = (self.tools.clone(), self.worker.clone(), self.file.clone());
        let attempt = self.attempt;
        self.raising = Some(tokio::spawn(async move {
            sync(&tools, &worker).await?;
            lock(&file).sent_mark = mark;
            save(&worker, attempt, &file).await?;
            Ok(mark)
        }));
    }

    async fn wait_for_mark(&mut self) -> Result<(), Halt> {
        let Some(raising) = &mut self.raising else {
            return Err(Halt::Again);
        };
        let raised = match self.watch.unless(raising).await {
            Ok(raised) => raised,
            Err(_) => return Ok(()),
        };
        self.raising = None;
        match raised {
            Ok(mark) => self.allowed = mark?,
            Err(_) => return Err(Halt::FailAll(Error::other("Saving the upload failed"))),
        }
        Ok(())
    }
}

/// Forces the hashes to the disk, which comes before every record that moves the mark. But for
/// the first one of a new file, as nothing was sent then that they could vouch for.
pub async fn sync(tools: &Arc<Tools>, worker: &Arc<Worker>) -> Result<(), Halt> {
    let share = (tools.hashes.clone(), worker.clone());
    let synced = spawn_blocking(move || {
        let share = share;
        share.0.sync()
    });
    let synced = synced.await;
    let synced = synced.unwrap_or_else(|_| Err(Error::other("Saving the hashes failed")));
    synced.map_err(Halt::FailAll)
}

impl Source for Feed {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, SessionError>> {
        Box::pin(async move {
            match self.give().await {
                Ok(piece) => Ok(piece),
                // The upload was stopped while it waited.
                Err(Halt::Off(Break::Stop | Break::Leave)) => Ok(None),
                Err(why) => {
                    self.why = Some(why);
                    Err(SessionError::Disk(Error::other("Nothing more to send")))
                }
            }
        })
    }

    fn sent(&mut self, bytes: u64) {
        self.counts.sent.fetch_add(bytes, Ordering::AcqRel);
        self.counts.up_to.fetch_add(bytes, Ordering::AcqRel);
        if self.last_report.elapsed() >= REPORT_EVERY {
            self.last_report = Instant::now();
            self.worker.send(self.attempt, Said::Sent);
        }
    }
}

/// Compares what the server gives back with the user's file.
pub struct Comparer<'a> {
    pub tools: &'a Tools,
    pub watch: &'a Watch,
    pub network: &'a NetworkId,
    pub local: &'a Local,
    /// Up to here it is the same.
    pub at: u64,
    pub end: u64,
    /// The first byte that isn't.
    pub difference: Option<u64>,
    pub why: Option<Halt>,
    /// Of the user's file, from `at` on.
    pub ahead: Bytes,
}

impl Comparer<'_> {
    async fn compare(&mut self, mut bytes: Bytes) -> Result<(), SessionError> {
        let over = SessionError::WrongAnswer(Error::other("The comparison is over"));
        let mut wait = self.tools.limits.take(self.network, bytes.len() as u64);
        while !bytes.is_empty() {
            if self.at == self.end {
                let text = "The server gave back more than was asked for";
                return Err(SessionError::WrongAnswer(Error::other(text)));
            }
            if self.ahead.is_empty() {
                let size = self.tools.sizes.read.min(self.end - self.at);
                match self.local.read(self.at, size).await {
                    Ok(data) => self.ahead = data.into(),
                    Err(error) => {
                        self.why = Some(Halt::Source(error));
                        return Err(over);
                    }
                }
            }
            let size = bytes.len().min(self.ahead.len());
            let (theirs, ours) = (bytes.split_to(size), self.ahead.split_to(size));
            if theirs != ours {
                let same = theirs.iter().zip(&ours).take_while(|(a, b)| a == b);
                self.at += same.count() as u64;
                self.difference = Some(self.at);
                return Err(over);
            }
            self.at += size as u64;
        }
        while wait > Duration::ZERO {
            let nap = tokio::time::sleep(wait.min(LIMIT_LOOK));
            if self.watch.unless(nap).await.is_err() {
                break;
            }
            wait = self.tools.limits.take(self.network, 0);
        }
        Ok(())
    }
}

impl Sink for Comparer<'_> {
    fn take(&mut self, bytes: Bytes) -> BoxFuture<'_, Result<(), SessionError>> {
        Box::pin(self.compare(bytes))
    }
}
