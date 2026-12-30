//! The contract between the manager (`multi-streams-engine`) and what moves one download's bytes
//! (`multi-streams-http`, `multi-streams-ftp`, and later one crate for each other kind).
//!
//! # Threads
//!
//! The engine's one thread owns every [`Download`] and every [`Transfer`]. All of [`Transfer`]'s
//! methods run there, one at a time, and return at once: they never wait for the disk, a socket or
//! a lock held during either. So "pick a block and register who fetches it" can't be interrupted.
//!
//! Workers do the waiting. They run on other threads, own no state of the download, and only send
//! [`WorkerEvent`]s, which the engine hands to [`Transfer::on_event`] in the order each worker sent
//! them. A worker sends at most one message about progress every 50 ms, plus one as each attempt
//! ends: nothing else holds the queue down, as sending never blocks. Data never travels in a
//! message.
//!
//! # Runs
//!
//! A run is one stretch of downloading, from a start or resume to a pause, failure or the end. The
//! manager goes through it like this:
//!
//! 1. [`Transfer::reset`] with a new [`Run`]. Only when [`Transfer::workers`] is 0: two runs of one
//!    download never overlap.
//! 2. [`Transfer::reconcile`], which starts the first workers.
//! 3. [`Transfer::on_event`] for each message, [`Transfer::tick`] every 500 ms, and
//!    [`Transfer::reconcile`] whenever its networks change.
//! 4. [`Transfer::stop`], once every block is done, or it is paused, cancelled or has failed.
//! 5. [`Transfer::on_event`] still, until [`Transfer::workers`] is 0. **Only then is the run over**:
//!    nothing is written any more, and the file may be published, deleted or opened by another run.
//!    What the disk took in the meantime counts, so save the download after this and not before.
//!
//! The manager drops a message whose run isn't the current one. By the above there can be none.
//!
//! # Who counts bytes
//!
//! - **Limits and data use**: the worker, as bytes arrive, whether or not they turn out to be
//!   needed (`Limits::take` in `multi-streams-net`). Nobody else tells the limits anything.
//! - **Speeds**: the transfer reports what arrived, with [`TransferCx::arrived`]. The manager keeps
//!   the meters, and writes every speed, the time left, the history and the peak.
//! - **Progress**: the transfer alone, and only what the disk has taken. It credits a block, its
//!   network, its stream and the download in one step, so that they always add up. For an upload it
//!   is what the server has confirmed.
//!
//! # Who writes what
//!
//! | In [`Download`] | Written by |
//! |---|---|
//! | the blocks, streams, `peak_streams`, `disk_limited` | the transfer |
//! | `bytes_downloaded`, everywhere; a network's `retries` | the transfer |
//! | [`NetworkStatus::Unreachable`], and from there back to `On` | the transfer |
//! | every other network status, and which networks there are | the manager |
//! | the download's status, speeds, times, names, links, `streams_per_network` | the manager |
//!
//! # Uploads
//!
//! An upload ([`state::Transfer::Upload`](crate::state::Transfer::Upload)) goes through the same
//! runs, with these differences:
//!
//! - It has no blocks and no partial file. It is over when it says [`HostAction::AllEnded`].
//! - [`TransferCx::arrived`] reports what was handed to the socket. `bytes_downloaded` is what the
//!   server has confirmed and `bytes_sent` what it hasn't yet, for the whole and for each network;
//!   the transfer writes all four. What is taken back comes off the networks that sent it.
//! - Before a byte at or past a file's `sent_mark` is sent, the transfer raises the mark, asks for
//!   [`HostAction::Save`] and **waits** for the answer. If saving fails, it stops there.
//! - It never fails for want of a connection. It asks for [`HostAction::GiveBackPlace`] instead, and
//!   for [`HostAction::Ask`] when only the user can decide. Both end the run.
//!
//! | In [`UploadDetails`](crate::upload::UploadDetails) | Written by |
//! |---|---|
//! | `files`, `greeting`, the counts and bytes in `progress`, and the streams | the transfer |
//! | `question`, `waiting`, `server`, `address`, `files_at_once`, and all else | the manager |
//!
//! [`NetworkStatus::Unreachable`]: crate::state::NetworkStatus::Unreachable

use std::any::Any;
use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use crate::error::Error;
use crate::ids::{DownloadId, NetworkId, StreamId};
use crate::protocol::Direction;
use crate::state::{Download, NetworkInterface, Streams, UnixMillis};
use crate::upload::{FileState, Question, SourceFile, WaitReason};

/// Moves the bytes of one download. See the [module](self) for threads, runs and who counts what.
///
/// Not to be mixed up with [`state::Transfer`](crate::state::Transfer), the plain data it works on.
///
/// No method calls the manager back. What a transfer wants of it goes in the [`TransferCx`], and is
/// done after the method has returned.
pub trait Transfer {
    fn direction(&self) -> Direction {
        Direction::Download
    }

    /// Before every run. Forgets what belonged to the last one (segments, who avoids which block,
    /// what became of a link's refresh), and keeps what was learned about the server (its ceilings
    /// and holds, the versions accepted). Starts nothing.
    ///
    /// Panics if a worker of the last run is still there.
    fn reset(&mut self, run: Run);

    /// Brings its workers in line with the download's networks as they now are: starts those that
    /// are missing, retires those too many. Called for every relevant change and on every tick, so
    /// it does nothing when nothing changed. Outside a run it does nothing at all.
    fn reconcile(&mut self, cx: &mut TransferCx);

    /// Every 500 ms of a run: replaces stuck connections, reconciles, and sizes the networks.
    fn tick(&mut self, cx: &mut TransferCx);

    /// A worker of this run sent something. [`WorkerMessage::Ended`] is always its last.
    fn on_event(&mut self, event: WorkerEvent, cx: &mut TransferCx);

    /// Has the workers of these networks try again now rather than wait out a retry. `reconnect`
    /// also drops their connections, for when the address or proxy they use is gone.
    fn wake(&mut self, which: &NetworkFilter, reconnect: bool, cx: &mut TransferCx);

    /// The computer was asleep. Starts every clock over, as time asleep is not a silent server. The
    /// manager wakes all networks with `reconnect` next.
    fn system_resumed(&mut self, cx: &mut TransferCx);

    /// The user changed the streams for each network; the manager has checked the count, and stores
    /// it once this succeeds. In a run it takes effect at once and restarts nothing. Outside one it
    /// is for the next. Refused for a file that can't be split, and for a kind without streams.
    fn set_streams(&mut self, choice: Streams, cx: &mut TransferCx) -> Result<(), Error>;

    /// Ends the run: tells every worker to stop, takes the blocks they held back to pending and
    /// marks the streams. Returns at once. Again, or outside a run, it does nothing.
    ///
    /// Workers write out what they had queued, close their files and connections, and end. That
    /// waits for no server, retry or limit.
    fn stop(&mut self, why: Stop, cx: &mut TransferCx);

    /// Those started and not known to have ended.
    fn workers(&self) -> usize;
}

/// Why a run ends, which decides how its streams show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stop {
    /// Every block is done.
    Finished,
    /// By the user, the schedule or a quit.
    Paused,
    Cancelled,
    Failed,
}

/// Which of a download's networks something is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkFilter {
    All,
    Only(BTreeSet<NetworkId>),
}

impl NetworkFilter {
    pub fn includes(&self, network: &NetworkId) -> bool {
        match self {
            Self::All => true,
            Self::Only(networks) => networks.contains(network),
        }
    }
}

// --- what a transfer is given -------------------------------------------------------------------

/// What a transfer works with during one call.
pub struct TransferCx<'a> {
    /// See the [module](self) for which parts of it a transfer may write.
    pub download: &'a mut Download,
    /// The time now, the same for the whole call.
    pub now: Instant,
    /// The same moment by the user's clock, for a date a server sent.
    pub wall: UnixMillis,
    /// The networks this computer has, hidden ones left out. `None` until the first look is done:
    /// then nothing is known to be gone.
    pub present: Option<&'a [NetworkInterface]>,
    /// Emptied by the manager after each call.
    pub outbox: &'a mut Outbox,
}

/// What a transfer has to say to the manager.
#[derive(Debug, Default)]
pub struct Outbox {
    /// In order, to be done one after the other.
    pub actions: Vec<HostAction>,
    pub arrived: Vec<Arrived>,
}

impl TransferCx<'_> {
    /// The download changed and is worth showing again. As often as it likes: the manager joins
    /// them, and sends the window one update every 200 ms.
    pub fn changed(&mut self) {
        if !self.outbox.actions.contains(&HostAction::Changed) {
            self.outbox.actions.push(HostAction::Changed);
        }
    }

    pub fn ask(&mut self, action: HostAction) {
        self.outbox.actions.push(action);
    }

    /// Bytes came in, or for an upload went out, for the speeds shown. Report each once, when its message comes, including
    /// those another stream had already.
    pub fn arrived(&mut self, stream: StreamId, network: &NetworkId, bytes: u64) {
        if bytes > 0 {
            self.outbox.arrived.push(Arrived {
                stream,
                network: network.clone(),
                bytes,
            });
        }
    }
}

/// Bytes a stream received. See [`TransferCx::arrived`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arrived {
    pub stream: StreamId,
    pub network: NetworkId,
    pub bytes: u64,
}

/// What a transfer may ask of the manager. It is done after the call that asked has returned.
/// Asked for by a run that has been stopped since, only [`Self::Changed`] still counts.
#[derive(Clone, PartialEq, Eq)]
pub enum HostAction {
    /// See [`TransferCx::changed`].
    Changed,
    /// A network's status changed: work out again which are in use.
    Reconcile,
    /// The download can't go on. The manager gives it its status and stops the run.
    FailDownload {
        error: Error,
        /// What is on the disk is worthless too: it is deleted once the run is over, and the
        /// download can't be resumed. Never set by an upload: nothing of it is on
        /// this disk but the user's own file.
        discard: bool,
    },
    /// The server won't have this network. The download goes on over the others, and fails with
    /// the last of them.
    FailNetwork { network: NetworkId, error: Error },
    /// The server refused this link. The manager looks for a fresh one and gives the answer to the
    /// transfer, by a method of its kind. Asked once for a link; the refused streams wait.
    RefreshLink { refused: String },
    /// For the log.
    Note { text: String },

    // From uploads only.
    /// Save the record as it is now, forced to the disk, and hand this back with the result. The
    /// transfer keeps what depends on it waiting.
    Save { ticket: SaveTicket },
    /// Only the user can decide how to go on. The manager stops the run, shows and saves the
    /// question, gives its place in the queue back, and starts another run after the answer.
    Ask { question: Question },
    /// It has waited long enough for its server or its file. The manager stops the run, queues it
    /// first in line with this shown, looks now and then whether it can go on, and only then gives
    /// it a place again.
    GiveBackPlace { reason: WaitReason },
    /// The file that was sent isn't quite the one the plan has: it had changed before its turn. The
    /// manager writes this one to the plan, together with the end that is said next.
    SourceSent { index: u32, source: SourceFile },
    /// Of so many finished files, nothing could be compared with what is on this PC, for this reason
    /// among others. What is known of them stays as it was. The manager tells the user.
    NotCompared { files: u32, error: Error },
    /// A file is over, whichever way, and no longer among the running ones. The manager writes it
    /// to the plan before it saves the record next.
    FileEnded { index: u32, state: FileState },
    /// No file is left to send. With a failed one among them the upload has failed, and resuming
    /// tries those again. Skipped ones have come off `total_bytes`; if all were, it is cancelled.
    AllEnded,
}

/// Names one [`HostAction::Save`] within a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SaveTicket(pub u64);

/// Without the link.
impl fmt::Debug for HostAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changed => f.write_str("Changed"),
            Self::Reconcile => f.write_str("Reconcile"),
            Self::FailDownload { error, discard } => f
                .debug_struct("FailDownload")
                .field("error", error)
                .field("discard", discard)
                .finish(),
            Self::FailNetwork { network, error } => f
                .debug_struct("FailNetwork")
                .field("network", network)
                .field("error", error)
                .finish(),
            Self::RefreshLink { refused: _ } => f.write_str("RefreshLink(..)"),
            Self::Note { text } => f.debug_tuple("Note").field(text).finish(),
            Self::Save { ticket } => f.debug_tuple("Save").field(&ticket.0).finish(),
            Self::Ask { question } => f.debug_tuple("Ask").field(question).finish(),
            Self::GiveBackPlace { reason } => f.debug_tuple("GiveBackPlace").field(reason).finish(),
            Self::SourceSent { index, source: _ } => f
                .debug_struct("SourceSent")
                .field("index", index)
                .finish_non_exhaustive(),
            Self::NotCompared { files, error } => f
                .debug_struct("NotCompared")
                .field("files", files)
                .field("error", error)
                .finish(),
            Self::FileEnded { index, state } => f
                .debug_struct("FileEnded")
                .field("index", index)
                .field("state", state)
                .finish(),
            Self::AllEnded => f.write_str("AllEnded"),
        }
    }
}

// --- workers ------------------------------------------------------------------------------------

/// Counts a download's runs, up by one with each. Never saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct RunId(pub u64);

/// One worker. Never used again within its download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkerId(pub u64);

/// One thing a worker tried, such as fetching a block. Given out by the transfer, and never used
/// again within its run. A message of an attempt the transfer has let go of changes nothing but the
/// counts of what arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttemptId(pub u64);

/// Takes workers' messages to the engine's thread.
///
/// Any thread may call it, inside a runtime or not. It never blocks, keeps the order of what one
/// thread sends, and drops the message quietly once the engine is gone.
pub trait EventSink: Send + Sync {
    fn send(&self, event: WorkerEvent);
}

/// A run about to begin, as the manager hands it out.
#[derive(Clone)]
pub struct Run {
    pub download: DownloadId,
    pub id: RunId,
    pub events: Arc<dyn EventSink>,
}

/// What a worker tells the engine's thread.
pub struct WorkerEvent {
    pub download: DownloadId,
    pub run: RunId,
    pub worker: WorkerId,
    pub message: WorkerMessage,
}

pub enum WorkerMessage {
    /// Whatever the transfer's own crate sends; only that crate can look inside, with
    /// `downcast`.
    Own {
        attempt: AttemptId,
        body: Box<dyn Any + Send>,
    },
    /// It has ended, and holds no file or connection any more. Always sent, and always last.
    Ended {
        /// It panicked. That fails this download, and no other.
        panicked: bool,
    },
}

impl fmt::Debug for WorkerEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message: &dyn fmt::Debug = match &self.message {
            WorkerMessage::Own { attempt, .. } => attempt,
            WorkerMessage::Ended { panicked: false } => &"Ended",
            WorkerMessage::Ended { panicked: true } => &"Panicked",
        };
        f.debug_struct("WorkerEvent")
            .field("download", &self.download)
            .field("run", &self.run)
            .field("worker", &self.worker)
            .field("message", message)
            .finish()
    }
}

/// A worker's own end of the line, made by [`Workers::start`]. Dropping it says that the worker has
/// ended, also when it panics or its task is aborted.
///
/// So it has to be dropped last: take it as the worker's first local variable, before any file or
/// connection is opened, and move it into nothing.
pub struct Worker {
    run: Run,
    id: WorkerId,
}

impl Worker {
    pub fn id(&self) -> WorkerId {
        self.id
    }

    pub fn send<T: Any + Send>(&self, attempt: AttemptId, body: T) {
        self.post(WorkerMessage::Own {
            attempt,
            body: Box::new(body),
        });
    }

    fn post(&self, message: WorkerMessage) {
        self.run.events.send(WorkerEvent {
            download: self.run.download,
            run: self.run.id,
            worker: self.id,
            message,
        });
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.post(WorkerMessage::Ended {
            panicked: std::thread::panicking(),
        });
    }
}

/// The workers a transfer has. Every transfer keeps one, and answers [`Transfer::workers`] with it.
#[derive(Default)]
pub struct Workers {
    run: Option<Run>,
    live: BTreeSet<WorkerId>,
    /// Never starts over, so that an id isn't used twice.
    next: u64,
}

impl Workers {
    /// For [`Transfer::reset`]. Panics if a worker of the last run is still there.
    pub fn reset(&mut self, run: Run) {
        assert!(
            self.live.is_empty(),
            "{} workers of the last run are still there",
            self.live.len()
        );
        self.run = Some(run);
    }

    /// Counts a new worker, to be moved into the task or thread that is it. One that never gets to
    /// run is dropped with that, and so ends as well.
    ///
    /// `None` outside a run: before the first, and after [`Self::close`].
    pub fn start(&mut self) -> Option<Worker> {
        let run = self.run.clone()?;
        let id = WorkerId(self.next);
        self.next += 1;
        self.live.insert(id);
        Some(Worker { run, id })
    }

    /// For [`Transfer::stop`]: no more start in this run.
    pub fn close(&mut self) {
        self.run = None;
    }

    pub fn is_open(&self) -> bool {
        self.run.is_some()
    }

    /// For [`WorkerMessage::Ended`]. Whether it was still counted.
    pub fn ended(&mut self, worker: WorkerId) -> bool {
        self.live.remove(&worker)
    }

    pub fn is_live(&self, worker: WorkerId) -> bool {
        self.live.contains(&worker)
    }

    pub fn count(&self) -> usize {
        self.live.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Log(Mutex<Vec<WorkerEvent>>);

    impl EventSink for Log {
        fn send(&self, event: WorkerEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    fn run(log: &Arc<Log>, id: u64) -> Run {
        Run {
            download: DownloadId::from_random_bytes([1; 16]),
            id: RunId(id),
            events: log.clone(),
        }
    }

    #[test]
    fn a_worker_is_counted_until_its_last_message_which_says_how_it_ended() {
        let log = Arc::new(Log::default());
        let mut workers = Workers::default();
        assert!(workers.start().is_none());
        workers.reset(run(&log, 7));

        let first = workers.start().unwrap();
        let second = workers.start().unwrap();
        first.send(AttemptId(3), 42_u32);
        drop(first);
        catch_unwind(AssertUnwindSafe(|| {
            let _second = second;
            panic!("on purpose");
        }))
        .unwrap_err();
        assert_eq!(workers.count(), 2);

        let events = std::mem::take(&mut *log.0.lock().unwrap());
        let said: Vec<_> = events.iter().map(|event| format!("{event:?}")).collect();
        let [sent, ended, panicked] = &events[..] else {
            panic!("{said:?}");
        };
        assert!(events.iter().all(|event| event.run == RunId(7)));
        assert!(matches!(
            &sent.message,
            WorkerMessage::Own { attempt: AttemptId(3), body } if body.downcast_ref() == Some(&42_u32)
        ));
        assert!(matches!(
            ended.message,
            WorkerMessage::Ended { panicked: false }
        ));
        assert!(matches!(
            panicked.message,
            WorkerMessage::Ended { panicked: true }
        ));
        assert_ne!(ended.worker, panicked.worker);
        assert!(workers.ended(ended.worker));
        assert!(!workers.ended(ended.worker));
        assert!(workers.ended(panicked.worker));
        assert_eq!(workers.count(), 0);
    }

    #[test]
    fn a_run_cannot_begin_while_a_worker_of_the_last_is_there() {
        let log = Arc::new(Log::default());
        let mut workers = Workers::default();
        workers.reset(run(&log, 1));
        let worker = workers.start().unwrap();
        workers.close();
        assert!(workers.start().is_none());
        let again = catch_unwind(AssertUnwindSafe(|| workers.reset(run(&log, 2))));
        assert!(again.is_err());

        let id = worker.id();
        drop(worker);
        workers.ended(id);
        workers.reset(run(&log, 2));
        // The next one has a name of its own.
        assert_ne!(workers.start().unwrap().id(), id);
    }

    #[test]
    fn a_debug_text_never_shows_the_link() {
        let refused = "https://a.test/?token=secret".to_owned();
        let text = format!("{:?}", HostAction::RefreshLink { refused });
        assert!(!text.contains("secret"), "{text}");
    }
}
