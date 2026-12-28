//! One worker of an upload, which has at most one session to write with, and makes the folders. Files
//! are sent by a [`Job`] of its own each.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::NetworkId;
use multi_streams_types::remote::RemotePath;
use multi_streams_types::transfer::{AttemptId, Worker};
use multi_streams_types::upload::{QuestionKind, WaitReason};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::job::Job;
use super::shared::{Break, Counts, Ending, Halt, Order, Said, Tools, Watch, lock};
use crate::remote::{RemoteInfo, RemoteSession};
use crate::session::SessionError;

const GOODBYE: Duration = Duration::from_secs(1);
/// So many answers in a row that make no sense end a file.
const MOST_NONSENSE: u32 = 3;

/// A session, and where it goes.
pub struct Open {
    pub session: Box<dyn RemoteSession>,
    pub network: NetworkId,
    /// See [`ServerRuns`](super::shared::ServerRuns).
    pub run: u64,
}

/// What came of getting a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Got {
    TheSame,
    Another,
}

/// Everything one worker has. In the order it is let go of: the last thing to go is what says that
/// the worker has ended.
pub struct Lane {
    pub session: Option<Open>,
    pub orders: UnboundedReceiver<(AttemptId, Order)>,
    pub tools: Arc<Tools>,
    pub watch: Watch,
    pub counts: Arc<Counts>,
    pub attempt: AttemptId,
    pub patience: Patience,
    pub worker: Arc<Worker>,
}

/// How often something failed since there was any progress.
#[derive(Debug, Default)]
pub struct Patience {
    tries: u32,
    nonsense: u32,
    source_failures: u32,
}

/// Works until nobody can give it an order any more.
pub async fn work(mut lane: Lane) {
    while let Some((attempt, order)) = lane.orders.recv().await {
        lane.attempt = attempt;
        lane.patience = Patience::default();
        let (ending, run) = match order {
            Order::Folders { folders, ask } => (lane.folders(&folders, ask).await, 0),
            Order::Send(order) => {
                let mut job = Job::to_send(&mut lane, order);
                let ending = job.send_file().await;
                (ending, job.run())
            }
            Order::Check(order) => {
                let (how, was) = (order.how, order.result);
                let mut job = Job::to_check(&mut lane, order);
                let ending = job.look_again(how, was).await;
                (ending, job.run())
            }
        };
        lane.worker.send(attempt, Said::Over { ending, run });
        if lane.watch.now() == Some(Break::Stop) {
            break;
        }
    }
    lane.close().await;
}

impl Lane {
    pub fn say(&self, said: Said) {
        self.worker.send(self.attempt, said);
    }

    /// Lets go of the session at once, without a word.
    pub fn drop_session(&mut self) -> Option<Open> {
        let open = self.session.take()?;
        lock(&self.tools.routes).use_one(&open.network, false);
        Some(open)
    }

    /// Says goodbye, if there is time.
    pub async fn close(&mut self) {
        if let Some(open) = self.drop_session() {
            let _ = timeout(GOODBYE, open.session.close()).await;
        }
    }

    /// The session, which is there.
    pub fn open(&mut self) -> Result<&mut Open, Halt> {
        self.session.as_mut().ok_or(Halt::Again)
    }

    /// Has a session that is logged in. Tries each network once.
    pub async fn connect(&mut self) -> Result<Got, Halt> {
        if let Some(open) = &self.session {
            if lock(&self.tools.routes).has(&open.network) {
                return Ok(Got::TheSame);
            }
            self.close().await;
        }
        let mut tried: Vec<NetworkId> = Vec::new();
        let mut failed = None;
        loop {
            let refused = lock(&self.tools.runs).login_refused.clone();
            if let Some(error) = refused {
                return Err(Halt::Lost(SessionError::Login(error)));
            }
            let network = lock(&self.tools.routes).pick(&tried);
            let Some(network) = network else {
                let text = "No network to reach the server over";
                let none = || SessionError::NoRoute(Error::new(ErrorKind::NoRoute, text));
                return Err(Halt::Lost(failed.unwrap_or_else(none)));
            };
            let deadline = Instant::now() + self.tools.timings.connect;
            let opened = {
                let open = self.tools.remotes.open(&network, deadline);
                let open = timeout(self.tools.timings.connect + GOODBYE, open);
                self.watch.unless(open).await
            };
            let opened = match opened {
                Ok(opened) => opened.unwrap_or_else(|_| Err(silent())),
                Err(halt) => {
                    lock(&self.tools.routes).learned(&network, None);
                    return Err(halt);
                }
            };
            let error = match opened {
                Ok(session) => {
                    lock(&self.tools.routes).learned(&network, Some(true));
                    lock(&self.tools.routes).use_one(&network, true);
                    let greeting = session.greeting().clone();
                    let run = lock(&self.tools.runs).seen(&greeting);
                    self.say(Said::Connected {
                        network: network.clone(),
                        greeting,
                    });
                    self.session = Some(Open {
                        session,
                        network,
                        run,
                    });
                    return Ok(Got::Another);
                }
                Err(error) => error,
            };
            // Who answered is there: only silence, or no way, speaks against the network.
            let is_lost = matches!(
                error,
                SessionError::Connection(_) | SessionError::NoRoute(_)
            );
            lock(&self.tools.routes).learned(&network, Some(!is_lost));
            if let SessionError::Login(error) = &error {
                lock(&self.tools.runs).login_refused = Some(error.clone());
            }
            let is_crowded = matches!(error, SessionError::Refused { .. });
            if is_lost || is_crowded {
                self.say(Said::Unreached {
                    network: network.clone(),
                    is_crowded,
                });
            }
            if !is_lost {
                return Err(Halt::Lost(error));
            }
            failed = Some(error);
            tried.push(network);
        }
    }

    /// A short command, which must not hang.
    pub async fn stat(&mut self, path: &RemotePath) -> Result<Option<RemoteInfo>, Halt> {
        let (watch, stall) = (self.watch.clone(), self.tools.timings.stall);
        let answer = timeout(stall, self.open()?.session.stat(path));
        let answer = watch
            .unless(answer)
            .await?
            .unwrap_or_else(|_| Err(silent()));
        answer.map_err(Halt::Lost)
    }

    /// Whether a new file can have this name. See [`RemoteFile::is_free`].
    ///
    /// [`RemoteFile::is_free`]: crate::remote::RemoteFile::is_free
    pub async fn is_free(&mut self, path: &RemotePath) -> Result<bool, Halt> {
        let (watch, stall) = (self.watch.clone(), self.tools.timings.stall);
        let answer = timeout(stall, self.open()?.session.is_free(path));
        let answer = watch
            .unless(answer)
            .await?
            .unwrap_or_else(|_| Err(silent()));
        answer.map_err(Halt::Lost)
    }

    /// There is progress: failures so far don't count any more.
    pub fn moved(&mut self) {
        self.patience = Patience::default();
        self.say(Said::Moved);
    }

    /// Deals with a try that came to nothing. Waits if that may help, and then gives `None`: try
    /// again. Otherwise it says how the order ends. `source` is the file it is about.
    pub async fn after(&mut self, halt: Halt, source: &Path) -> Option<Ending> {
        let (reason, wait) = match halt {
            Halt::Again => return None,
            Halt::Off(Break::Stop) => return Some(Ending::Stopped),
            Halt::Off(Break::Leave | Break::Cut) => {
                self.drop_session();
                self.watch.catch_up();
                return None;
            }
            Halt::Ask(kind) => return Some(Ending::Ask(kind)),
            Halt::Skip => return Some(Ending::Skipped),
            Halt::Fail(error) => return Some(Ending::Failed(error)),
            Halt::FailAll(error) => return Some(Ending::FailedAll(error)),
            Halt::Unreadable => return Some(Ending::Ask(QuestionKind::CannotReadBack)),
            Halt::Source(error) => {
                let path = source.to_owned();
                match error.kind() {
                    ErrorKind::SourceInUse => (WaitReason::SourceInUse(path), None),
                    ErrorKind::SourceMissing => (WaitReason::SourceMissing(path), None),
                    _ => {
                        self.patience.source_failures += 1;
                        if self.patience.source_failures >= MOST_NONSENSE {
                            return Some(Ending::Failed(error));
                        }
                        (WaitReason::SourceMissing(path), None)
                    }
                }
            }
            Halt::Lost(error) => {
                if !matches!(error, SessionError::Final(_)) {
                    self.drop_session();
                }
                let wait = match &error {
                    SessionError::Refused { retry_after, .. }
                    | SessionError::Busy { retry_after, .. } => *retry_after,
                    SessionError::Connection(_) | SessionError::NoRoute(_) => None,
                    SessionError::Login(error) => {
                        let refused = error.kind() != ErrorKind::LoginNeeded;
                        return Some(Ending::Ask(QuestionKind::LogIn { refused }));
                    }
                    SessionError::Trust(error) => return Some(Ending::FailedAll(error.clone())),
                    SessionError::Final(error) if error.kind() == ErrorKind::RemoteFull => {
                        return Some(Ending::FailedAll(error.clone()));
                    }
                    SessionError::Final(error) => return Some(Ending::Failed(error.clone())),
                    _ => {
                        self.patience.nonsense += 1;
                        if self.patience.nonsense >= MOST_NONSENSE {
                            return Some(Ending::Failed(error.into_error()));
                        }
                        None
                    }
                };
                (WaitReason::Server(error.into_error()), wait)
            }
        };
        self.wait(reason, wait).await
    }

    async fn wait(&mut self, reason: WaitReason, wait: Option<Duration>) -> Option<Ending> {
        let own = self.tools.timings.retry_after(self.patience.tries);
        self.patience.tries += 1;
        self.say(Said::Waiting(reason));
        let slept = self.watch.sleep(wait.unwrap_or_default().max(own)).await;
        match slept {
            Ok(false) => None,
            Ok(true) => {
                self.watch.awake();
                self.patience.tries = 0;
                None
            }
            Err(Halt::Off(Break::Stop)) => Some(Ending::Stopped),
            Err(_) => {
                self.drop_session();
                self.watch.catch_up();
                None
            }
        }
    }

    // --- folders --------------------------------------------------------------------------------

    async fn folders(&mut self, folders: &[RemotePath], ask: Option<RemotePath>) -> Ending {
        let mut made = 0;
        let mut ask = ask;
        loop {
            match self.make(folders, &mut made, &mut ask).await {
                Ok(()) => return Ending::FoldersMade,
                Err(halt) => {
                    if let Some(ending) = self.after(halt, Path::new("")).await {
                        return ending;
                    }
                }
            }
        }
    }

    async fn make(
        &mut self,
        folders: &[RemotePath],
        made: &mut usize,
        ask: &mut Option<RemotePath>,
    ) -> Result<(), Halt> {
        self.connect().await?;
        if let Some(top) = ask {
            if self.stat(top).await?.is_some()
                && let Some(name) = top.name().cloned()
            {
                return Err(Halt::Ask(QuestionKind::FolderTaken { name }));
            }
            let (saved, answer) = oneshot::channel();
            self.say(Said::FolderIsFree { saved });
            match answer.await {
                Ok(result) => result.map_err(Halt::FailAll)?,
                // The run is over.
                Err(_) => return Err(Halt::Off(Break::Stop)),
            }
            *ask = None;
        }
        while let Some(folder) = folders.get(*made) {
            let (watch, stall) = (self.watch.clone(), self.tools.timings.stall);
            let answer = timeout(stall, self.open()?.session.make(folder));
            let answer = watch
                .unless(answer)
                .await?
                .unwrap_or_else(|_| Err(silent()));
            match answer {
                Ok(()) => {}
                // Without the first there is nowhere to send to. What goes into another one fails by
                // itself, and the rest is sent.
                Err(SessionError::Final(error))
                    if *made > 0 && error.kind() != ErrorKind::RemoteFull => {}
                Err(SessionError::Final(error)) => return Err(Halt::FailAll(error)),
                Err(error) => return Err(Halt::Lost(error)),
            }
            *made += 1;
            self.moved();
        }
        Ok(())
    }
}

pub fn silent() -> SessionError {
    let text = "The server doesn’t answer";
    SessionError::Connection(Error::new(ErrorKind::ConnectionTimedOut, text))
}
