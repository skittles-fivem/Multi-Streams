//! What one stream does off the engine's thread: it reads from its session, writes to the disk and
//! waits. It decides nothing: [`crate::download`] gives it one order after the other.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use multi_streams_net::Limits;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::transfer::{AttemptId, Worker};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::samples;
use crate::session::{ReadEnd, Reads, Session, SessionError, Sessions, SharedEnd, Sink, Verdict};
use crate::storage::Storage;
use crate::timings::TransferTimings;

/// Small reads are gathered into one write of this much, for no longer than [`GATHER_FOR`]. Each write
/// costs a task on another thread, and many slow streams would otherwise make one of every packet.
const GATHER_BYTES: usize = 128 * 1024;
const GATHER_FOR: Duration = Duration::from_millis(100);
/// A stream stops reading while this much waits for the disk.
const WRITER_BYTES: usize = 512 * 1024;
/// Writes under way at once, for each download. Each takes a thread while it lasts, and a file has
/// no more handles than this.
pub const WRITES_AT_ONCE: usize = 8;
/// The least time between two messages about an attempt's progress.
const REPORT_EVERY: Duration = Duration::from_millis(50);
/// The longest wait for a limit before asking it again.
const LIMIT_LOOK: Duration = Duration::from_secs(1);
const GOODBYE: Duration = Duration::from_secs(1);

/// An order to a worker. A new one ends a rest; nothing else is ever interrupted by one.
pub enum Order {
    Fetch {
        attempt: AttemptId,
        /// In the file.
        from: u64,
        counts: Arc<Counts>,
        cancel: Cancel,
    },
    /// Finds out whether it is still the same file. `parts` are the parts of it to compare.
    Compare {
        attempt: AttemptId,
        parts: Vec<(u64, usize)>,
        cancel: Cancel,
    },
    Rest {
        attempt: AttemptId,
        time: Duration,
    },
    /// Its connection is of no use any more.
    Reconnect,
}

/// What a worker says. The numbers are in the attempt's [`Counts`].
pub enum Said {
    Progress,
    /// The attempt is over, and nothing of it is still being written.
    Over {
        outcome: Outcome,
        /// From the request to its last byte.
        took: Duration,
    },
    Compared(Verdict),
    Rested,
}

#[derive(Debug)]
pub enum Outcome {
    /// Everything up to the end is on the disk.
    Completed,
    CalledOff,
    Failed(SessionError),
}

/// How far an attempt is. Shared, so that the engine's thread has the latest whenever it decides
/// something, however long ago the last message was.
#[derive(Debug)]
pub struct Counts {
    pub end: SharedEnd,
    arrived: AtomicU64,
    written: AtomicU64,
    write_waiting: AtomicBool,
    limit_waiting: AtomicBool,
}

impl Counts {
    pub fn new(end: u64) -> Self {
        Self {
            end: SharedEnd::new(end),
            arrived: AtomicU64::new(0),
            written: AtomicU64::new(0),
            write_waiting: AtomicBool::new(false),
            limit_waiting: AtomicBool::new(false),
        }
    }

    /// Bytes that came in.
    pub fn arrived(&self) -> u64 {
        self.arrived.load(Ordering::Acquire)
    }

    /// Bytes that are on the disk.
    pub fn written(&self) -> u64 {
        self.written.load(Ordering::Acquire)
    }

    /// The disk, not the server, is what it waits for.
    pub fn write_waiting(&self) -> bool {
        self.write_waiting.load(Ordering::Acquire)
    }

    /// A speed limit is what it waits for.
    pub fn limit_waiting(&self) -> bool {
        self.limit_waiting.load(Ordering::Acquire)
    }
}

/// Calls one attempt off, once `true` or gone.
pub type Cancel = watch::Receiver<bool>;

async fn called_off(mut cancel: Cancel) {
    // An error means that nobody is left to call it off, or to want it.
    let _ = cancel.wait_for(|off| *off).await;
}

/// What all workers of a download share.
pub struct Tools {
    pub sessions: Arc<dyn Sessions>,
    pub limits: Arc<dyn Limits>,
    pub timings: TransferTimings,
    pub writes: Semaphore,
}

/// Everything one worker has. In the order it is let go of: the last thing to go is what says that
/// the worker has ended.
pub struct Kit {
    pub session: Option<Box<dyn Session>>,
    pub orders: UnboundedReceiver<Order>,
    pub tools: Arc<Tools>,
    pub network: NetworkId,
    pub reads: Reads,
    pub file: Arc<dyn Storage>,
    /// Each thing done on another thread has a share in it, so the worker has only ended when that
    /// is over as well, even after a panic here.
    pub worker: Arc<Worker>,
}

/// Works until nobody can give it an order any more.
pub async fn work(mut kit: Kit) {
    let mut next = None;
    loop {
        let order = match next.take() {
            Some(order) => order,
            None => match kit.orders.recv().await {
                Some(order) => order,
                None => break,
            },
        };
        match order {
            Order::Fetch {
                attempt,
                from,
                counts,
                cancel,
            } => {
                let (outcome, took) = kit.fetch(attempt, from, &counts, cancel).await;
                kit.worker.send(attempt, Said::Over { outcome, took });
            }
            Order::Compare {
                attempt,
                parts,
                cancel,
            } => {
                let verdict = tokio::select! {
                    biased;
                    () = called_off(cancel) => Verdict::Unknown,
                    verdict = kit.compare(parts) => verdict,
                };
                if verdict != Verdict::Same {
                    kit.session = None;
                }
                kit.worker.send(attempt, Said::Compared(verdict));
            }
            Order::Rest { attempt, time } => tokio::select! {
                biased;
                order = kit.orders.recv() => match order {
                    Some(order) => next = Some(order),
                    None => break,
                },
                () = sleep(time) => kit.worker.send(attempt, Said::Rested),
            },
            Order::Reconnect => kit.session = None,
        }
    }
    if let Some(session) = kit.session.take() {
        let _ = timeout(GOODBYE, session.close()).await;
    }
}

impl Kit {
    async fn fetch(
        &mut self,
        attempt: AttemptId,
        from: u64,
        counts: &Arc<Counts>,
        cancel: Cancel,
    ) -> (Outcome, Duration) {
        let began = Instant::now();
        // All of it comes again, and it may be less this time.
        if self.reads == Reads::Whole
            && from == 0
            && let Err(error) = self.empty().await
        {
            return (Outcome::Failed(SessionError::Disk(error)), Duration::ZERO);
        }
        let pipe = Pipe::new(began);
        let reporter = Reporter {
            worker: &self.worker,
            attempt,
            last: Mutex::new(began),
        };
        let mut intake = Intake {
            pipe: &pipe,
            counts,
            reporter: &reporter,
            limits: &*self.tools.limits,
            network: &self.network,
            position: from,
        };
        let session = &mut self.session;
        let (tools, network, reads) = (&self.tools, &self.network, self.reads);
        let reading = async {
            let read = async {
                let session = match session {
                    Some(session) => session,
                    None => {
                        let deadline = (Instant::now() + tools.timings.connect).into_std();
                        session.insert(tools.sessions.open(network, reads, deadline).await?)
                    }
                };
                session.read(from, &counts.end, &mut intake).await
            };
            let read = tokio::select! {
                biased;
                () = called_off(cancel) => None,
                // The writer says why itself.
                () = pipe.broken.notified() => None,
                read = read => Some(read),
            };
            pipe.close(counts, matches!(read, Some(Ok(_))));
            read
        };
        let writing = pipe.write_out(from, counts, &reporter, &self.file, &tools.writes);
        // What was read is written out whatever ended the reading: it was checked, so it counts.
        let (read, written) = tokio::join!(reading, writing);

        let keeps = matches!(
            read,
            Some(Ok(ReadEnd::Reusable) | Err(SessionError::Doubtful(_)))
        );
        if !keeps {
            self.session = None;
        }
        let took = pipe.lock().last_at.duration_since(began);
        let outcome = match (written, read) {
            (Err(error), _) => Outcome::Failed(SessionError::Disk(error)),
            (_, None) => Outcome::CalledOff,
            (_, Some(Err(error))) => Outcome::Failed(error),
            (_, Some(Ok(_))) => {
                let end = counts.end.get();
                let (wanted, got) = (end.saturating_sub(from), counts.written());
                if end != u64::MAX && got < wanted {
                    // The session is wrong about its own bytes. Never call that done.
                    Outcome::Failed(SessionError::WrongAnswer(Error::other(format!(
                        "Server returned {got} bytes for a {wanted}-byte range"
                    ))))
                } else {
                    Outcome::Completed
                }
            }
        };
        (outcome, took)
    }

    async fn empty(&mut self) -> Result<(), Error> {
        let share = Share {
            file: self.file.clone(),
            _worker: self.worker.clone(),
        };
        let emptied = tokio::task::spawn_blocking(move || {
            let share = share;
            share.file.empty()
        });
        let failed = |_| Error::new(ErrorKind::Other, "Writing to the disk failed");
        emptied.await.map_err(failed)?
    }

    async fn compare(&mut self, parts: Vec<(u64, usize)>) -> Verdict {
        let Some(session) = &mut self.session else {
            return Verdict::Unknown;
        };
        let share = Share {
            file: self.file.clone(),
            _worker: self.worker.clone(),
        };
        let samples = tokio::task::spawn_blocking(move || {
            // As a whole, so that it goes in its own order.
            let share = share;
            samples::read(&parts, |offset, buffer| share.file.read_at(offset, buffer))
        });
        match samples.await {
            Ok(samples) => session.compare(&samples).await,
            Err(_) => Verdict::Unknown,
        }
    }
}

/// What is taken to another thread. The file goes first: see [`Kit::worker`].
struct Share {
    file: Arc<dyn Storage>,
    _worker: Arc<Worker>,
}

/// Says now and then that there is progress. What it leaves out is seen on the next tick.
struct Reporter<'a> {
    worker: &'a Arc<Worker>,
    attempt: AttemptId,
    last: Mutex<Instant>,
}

impl Reporter<'_> {
    fn progress(&self) {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if last.elapsed() >= REPORT_EVERY {
            *last = Instant::now();
            self.worker.send(self.attempt, Said::Progress);
        }
    }
}

/// Between an attempt's reader and its writer, which take turns in one task.
struct Pipe {
    state: Mutex<PipeState>,
    /// There is something to write, or nothing more will come.
    filled: Notify,
    drained: Notify,
    /// The disk failed.
    broken: Notify,
}

struct PipeState {
    queue: VecDeque<Bytes>,
    /// With what is being written.
    held: usize,
    /// When the oldest byte in the queue came.
    first_at: Instant,
    last_at: Instant,
    closed: bool,
}

impl Pipe {
    fn new(now: Instant) -> Self {
        Self {
            state: Mutex::new(PipeState {
                queue: VecDeque::new(),
                held: 0,
                first_at: now,
                last_at: now,
                closed: false,
            }),
            filled: Notify::new(),
            drained: Notify::new(),
            broken: Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, PipeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Nothing more comes. `whole`: all of it was read, so only the disk is still to wait for.
    fn close(&self, counts: &Counts, whole: bool) {
        let mut state = self.lock();
        state.closed = true;
        let waiting = whole && state.held > 0;
        counts.write_waiting.store(waiting, Ordering::Release);
        self.filled.notify_one();
    }

    /// The next bytes to write, gathered. `None` at the end.
    async fn next(&self, counts: &Counts) -> Option<Vec<Bytes>> {
        let gather_until = loop {
            {
                let state = self.lock();
                if !state.queue.is_empty() {
                    break state.first_at + GATHER_FOR;
                }
                if state.closed {
                    return None;
                }
            }
            self.filled.notified().await;
        };
        loop {
            {
                let state = self.lock();
                // A reader that waits for the disk brings nothing more until this is written.
                if state.closed || state.held >= GATHER_BYTES || counts.write_waiting() {
                    break;
                }
            }
            if timeout_at(gather_until, self.filled.notified())
                .await
                .is_err()
            {
                break;
            }
        }
        Some(self.lock().queue.drain(..).collect())
    }

    /// Writes what comes, in order, until the pipe is closed and empty.
    async fn write_out(
        &self,
        mut offset: u64,
        counts: &Counts,
        reporter: &Reporter<'_>,
        file: &Arc<dyn Storage>,
        writes: &Semaphore,
    ) -> Result<(), Error> {
        let mut buffer = Vec::new();
        while let Some(batch) = self.next(counts).await {
            buffer.clear();
            for bytes in batch {
                buffer.extend_from_slice(&bytes);
            }
            let size = buffer.len();
            let share = Share {
                file: file.clone(),
                _worker: reporter.worker.clone(),
            };
            let written = {
                // It is never closed.
                let _turn = writes.acquire().await;
                let data = std::mem::take(&mut buffer);
                let write = tokio::task::spawn_blocking(move || {
                    let share = share;
                    (share.file.write_at(offset, &data), data)
                });
                write.await
            };
            let result = match written {
                Ok((result, back)) => {
                    buffer = back;
                    result
                }
                Err(_) => Err(Error::new(ErrorKind::Other, "Writing to the disk failed")),
            };
            if let Err(error) = result {
                self.broken.notify_one();
                return Err(error);
            }
            offset += size as u64;
            counts.written.fetch_add(size as u64, Ordering::AcqRel);
            {
                let mut state = self.lock();
                state.held -= size;
                if state.held == 0 {
                    counts.write_waiting.store(false, Ordering::Release);
                    self.drained.notify_one();
                }
            }
            reporter.progress();
        }
        Ok(())
    }
}

/// The end of the pipe that a session fills.
struct Intake<'a> {
    pipe: &'a Pipe,
    counts: &'a Counts,
    reporter: &'a Reporter<'a>,
    limits: &'a dyn Limits,
    network: &'a NetworkId,
    /// Of the next byte, in the file.
    position: u64,
}

impl Intake<'_> {
    async fn wait_for_limit(&self, mut wait: Duration) {
        if wait.is_zero() {
            return;
        }
        self.counts.limit_waiting.store(true, Ordering::Release);
        while wait > Duration::ZERO {
            sleep(wait.min(LIMIT_LOOK)).await;
            wait = self.limits.take(self.network, 0);
        }
        self.counts.limit_waiting.store(false, Ordering::Release);
    }
}

impl Sink for Intake<'_> {
    fn ready(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(self.wait_for_limit(self.limits.take(self.network, 0)))
    }

    fn take(&mut self, mut bytes: Bytes) -> BoxFuture<'_, Result<(), SessionError>> {
        let size = bytes.len() as u64;
        let wait = if size > 0 {
            self.limits.take(self.network, size)
        } else {
            Duration::ZERO
        };
        let left = self.counts.end.get().saturating_sub(self.position);
        bytes.truncate(usize::try_from(left).unwrap_or(usize::MAX));
        self.position += bytes.len() as u64;
        self.counts.arrived.fetch_add(size, Ordering::AcqRel);
        let full = {
            let mut state = self.pipe.lock();
            state.last_at = Instant::now();
            if !bytes.is_empty() {
                if state.queue.is_empty() {
                    state.first_at = state.last_at;
                }
                state.held += bytes.len();
                state.queue.push_back(bytes);
                self.pipe.filled.notify_one();
            }
            let full = state.held >= WRITER_BYTES;
            if full {
                self.counts.write_waiting.store(true, Ordering::Release);
            }
            full
        };
        self.reporter.progress();
        Box::pin(async move {
            if full {
                while self.pipe.lock().held > 0 {
                    self.pipe.drained.notified().await;
                }
            }
            self.wait_for_limit(wait).await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How long the writer gathers with this much in the pipe, and a reader that waits or not.
    async fn gathers_for(held: usize, reader_waits: bool) -> Duration {
        let began = Instant::now();
        let pipe = Pipe::new(began);
        let counts = Counts::new(u64::MAX);
        counts.write_waiting.store(reader_waits, Ordering::Release);
        {
            let mut state = pipe.lock();
            state.held = held;
            state.queue.push_back(vec![0; held].into());
        }
        let batch = pipe.next(&counts).await.unwrap();
        assert_eq!(batch.iter().map(Bytes::len).sum::<usize>(), held);
        began.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn a_writer_does_not_gather_while_its_reader_waits_for_it() {
        // What is left once the write that a full pipe began with is over.
        assert_eq!(
            gathers_for(GATHER_BYTES - 1, true).await,
            Duration::ZERO,
            "both stand still"
        );
        assert!(gathers_for(GATHER_BYTES - 1, false).await >= GATHER_FOR);
        assert_eq!(gathers_for(GATHER_BYTES, false).await, Duration::ZERO);
    }
}
