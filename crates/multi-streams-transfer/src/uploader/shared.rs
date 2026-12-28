//! What the engine's thread and the workers of one upload have in common.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use multi_streams_net::Limits;
use multi_streams_types::error::Error;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::remote::Greeting;
use multi_streams_types::state::{NetworkInterface, UnixMillis};
use multi_streams_types::upload::{
    CheckAgain, FileUpload, HASH_BLOCK, HashStore, MARK_STEP, QuestionKind, TAIL,
    TAIL_AFTER_RESTART, UploadResult, WaitReason,
};
use tokio::sync::{oneshot, watch};

use crate::remote::Remotes;
use crate::session::SessionError;
use crate::upload::UploadTimings;

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How much of what. The app has only the defaults; tests make everything smaller, so that small
/// files go through all of it.
#[derive(Debug, Clone, Copy)]
pub struct Sizes {
    /// See [`MARK_STEP`].
    pub mark: u64,
    /// See [`HASH_BLOCK`].
    pub block: u64,
    pub tail: u64,
    pub tail_after_restart: u64,
    /// Read back past the furthest place an old writer may have reached.
    pub margin: u64,
    /// Less than this in front of a difference may be the same by chance.
    pub enough: u64,
    /// Read from the disk at a time.
    pub read: u64,
}

impl Default for Sizes {
    fn default() -> Self {
        Self {
            mark: MARK_STEP,
            block: HASH_BLOCK,
            tail: TAIL,
            tail_after_restart: TAIL_AFTER_RESTART,
            margin: 1 << 20,
            enough: 64 << 10,
            read: 1 << 20,
        }
    }
}

/// What all workers of an upload use.
pub struct Tools {
    pub remotes: Arc<dyn Remotes>,
    pub limits: Arc<dyn Limits>,
    pub hashes: Arc<dyn HashStore>,
    pub timings: UploadTimings,
    pub sizes: Sizes,
    pub routes: Mutex<Routes>,
    pub runs: Mutex<ServerRuns>,
}

// --- the server's runs --------------------------------------------------------------------------

/// Counts how often the server was seen to have been started again: by another pid.
#[derive(Debug, Default)]
pub struct ServerRuns {
    pid: Option<u32>,
    count: u64,
    /// It turned the login away. Nobody tries it again until the user typed another.
    pub login_refused: Option<Error>,
}

impl ServerRuns {
    pub fn new(greeting: Option<&Greeting>) -> Self {
        Self {
            pid: greeting.and_then(|greeting| greeting.pid),
            ..Self::default()
        }
    }

    /// Which run of the server says this. The same number proves nothing.
    pub fn seen(&mut self, greeting: &Greeting) -> u64 {
        if let Some(pid) = greeting.pid {
            if self.pid.is_some_and(|was| was != pid) {
                self.count += 1;
            }
            self.pid = Some(pid);
        }
        self.count
    }

    pub fn now(&self) -> u64 {
        self.count
    }
}

// --- the ways there -----------------------------------------------------------------------------

/// The networks an upload may use, and which get to the server.
#[derive(Debug, Default)]
pub struct Routes(Vec<Route>);

#[derive(Debug, Clone)]
struct Route {
    network: NetworkId,
    /// `None` until one login over it has shown.
    reaches: Option<bool>,
    /// Somebody is finding that out.
    is_tried: bool,
    users: usize,
}

impl Routes {
    /// The ones that may be used, in the order to try them. What is known of the others is
    /// forgotten: they may be better when they come back.
    pub fn set(&mut self, networks: impl Iterator<Item = NetworkId>) {
        let mut old = std::mem::take(&mut self.0);
        self.0 = networks
            .map(|network| {
                let known = old.iter().position(|route| route.network == network);
                match known {
                    Some(at) => old.remove(at),
                    None => Route {
                        network,
                        reaches: None,
                        is_tried: false,
                        users: 0,
                    },
                }
            })
            .collect();
    }

    pub fn has(&self, network: &NetworkId) -> bool {
        self.0.iter().any(|route| route.network == *network)
    }

    /// One to log in over, not among those just tried. What surely gets there comes first, and of
    /// those the least used, but one that nobody knows yet gets one try: that login is its test,
    /// before any file is given to it.
    pub fn pick(&mut self, tried: &[NetworkId]) -> Option<NetworkId> {
        let free = self.0.iter_mut().filter(|r| !tried.contains(&r.network));
        let best = free.min_by_key(|route| match route.reaches {
            None if !route.is_tried => (0, 0),
            Some(true) => (1, route.users),
            None => (2, route.users),
            Some(false) => (3, route.users),
        })?;
        best.is_tried = true;
        Some(best.network.clone())
    }

    pub fn learned(&mut self, network: &NetworkId, reaches: Option<bool>) {
        for route in self.0.iter_mut().filter(|r| r.network == *network) {
            route.is_tried = false;
            route.reaches = reaches.or(route.reaches);
        }
    }

    pub fn use_one(&mut self, network: &NetworkId, more: bool) {
        for route in self.0.iter_mut().filter(|r| r.network == *network) {
            route.users = match more {
                true => route.users + 1,
                false => route.users.saturating_sub(1),
            };
        }
    }

    /// Have all of them tested again: something changed.
    pub fn forget(&mut self) {
        for route in &mut self.0 {
            (route.reaches, route.is_tried) = (None, false);
        }
    }
}

/// Whether `host` is an address in the network this interface is in: then no router is needed, and it
/// comes before the others.
pub fn is_neighbour(interface: &NetworkInterface, host: &str) -> bool {
    let Ok(host) = host.parse::<IpAddr>() else {
        return false;
    };
    interface.addresses.iter().any(|address| {
        let Some(length) = address
            .prefix_len
            .map(u32::from)
            .filter(|length| *length > 0)
        else {
            return false;
        };
        match (address.ip, host) {
            (IpAddr::V4(own), IpAddr::V4(host)) if length <= 32 => {
                (own.to_bits() ^ host.to_bits()).checked_shr(32 - length) == Some(0)
            }
            (IpAddr::V6(own), IpAddr::V6(host)) if length <= 128 => {
                (own.to_bits() ^ host.to_bits()).checked_shr(128 - length) == Some(0)
            }
            _ => false,
        }
    })
}

// --- telling a worker ---------------------------------------------------------------------------

/// What the engine's thread wants of one worker, beside its orders. The numbers only go up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Wanted {
    /// End what is under way properly, and then for good.
    pub stop: bool,
    /// Its network may no longer be used: end properly, and go on over another.
    pub leave: u64,
    /// Its connections are dead, whatever they look like.
    pub cut: u64,
    /// Don't wait out a retry.
    pub wake: u64,
}

/// A worker's view of that. A clone sees the same changes as new.
#[derive(Debug, Clone)]
pub struct Watch {
    wanted: watch::Receiver<Wanted>,
    seen: Wanted,
}

/// What a worker is to break off for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Break {
    Stop,
    Leave,
    Cut,
}

impl Watch {
    pub fn new(wanted: watch::Receiver<Wanted>) -> Self {
        let seen = Wanted {
            stop: false,
            ..*wanted.borrow()
        };
        Self { wanted, seen }
    }

    fn judge(seen: &Wanted, now: &Wanted) -> Option<Break> {
        if now.stop {
            Some(Break::Stop)
        } else if now.cut != seen.cut {
            Some(Break::Cut)
        } else if now.leave != seen.leave {
            Some(Break::Leave)
        } else {
            None
        }
    }

    pub fn now(&self) -> Option<Break> {
        match self.wanted.has_changed() {
            Ok(_) => Self::judge(&self.seen, &self.wanted.borrow()),
            // Nobody is left who wants anything.
            Err(_) => Some(Break::Stop),
        }
    }

    /// Resolves once there is something to break off for.
    pub async fn broken_off(&mut self) -> Break {
        let seen = self.seen;
        let changed = self
            .wanted
            .wait_for(|now| Self::judge(&seen, now).is_some())
            .await;
        match changed {
            Ok(now) => Self::judge(&seen, &now).unwrap_or(Break::Stop),
            Err(_) => Break::Stop,
        }
    }

    /// Resolves once it is not to wait any longer.
    async fn woken(&mut self) {
        let seen = self.seen;
        let is_gone = {
            let changed = self.wanted.wait_for(|now| now.wake != seen.wake);
            changed.await.is_err()
        };
        if is_gone {
            std::future::pending::<()>().await;
        }
    }

    /// It was woken, and waits again from now on.
    pub fn awake(&mut self) {
        self.seen.wake = self.wanted.borrow().wake;
    }

    /// Everything said so far is taken care of.
    pub fn catch_up(&mut self) {
        self.seen = *self.wanted.borrow();
    }

    /// `work`, unless there is something to break off for first.
    pub async fn unless<T>(&self, work: impl Future<Output = T>) -> Result<T, Halt> {
        let mut watch = self.clone();
        tokio::select! {
            biased;
            why = watch.broken_off() => Err(Halt::Off(why)),
            done = work => Ok(done),
        }
    }

    /// Whether it was woken before the time was over.
    pub async fn sleep(&self, time: std::time::Duration) -> Result<bool, Halt> {
        let mut watch = self.clone();
        self.unless(async {
            tokio::select! {
                () = watch.woken() => true,
                () = tokio::time::sleep(time) => false,
            }
        })
        .await
    }
}

/// Why a try at a file ended before the file did.
#[derive(Debug)]
pub enum Halt {
    Off(Break),
    /// Look again at once: something is no longer as it was judged.
    Again,
    Lost(SessionError),
    /// The file on this computer can't be read.
    Source(Error),
    Ask(QuestionKind),
    Skip,
    /// This file can't be sent; others may.
    Fail(Error),
    /// Nothing can: the server is full, or our own record can't be saved.
    FailAll(Error),
    /// The server lets nobody read.
    Unreadable,
}

// --- what is said -------------------------------------------------------------------------------

/// How far a write is. Shared, so that the engine's thread has the latest at any time.
#[derive(Debug, Default)]
pub struct Counts {
    /// Handed to sockets by this worker, ever.
    pub sent: AtomicU64,
    /// Where in its file it is. 0 when nothing is being written.
    pub up_to: AtomicU64,
}

impl Counts {
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Acquire)
    }

    pub fn up_to(&self) -> u64 {
        self.up_to.load(Ordering::Acquire)
    }
}

/// What a worker is to do.
pub enum Order {
    /// Makes the folders. `ask`: look first whether this one is there.
    Folders {
        folders: Vec<multi_streams_types::remote::RemotePath>,
        ask: Option<multi_streams_types::remote::RemotePath>,
    },
    Send(SendOrder),
    Check(CheckOrder),
}

pub struct SendOrder {
    pub file: FileUpload,
    /// The name it was to have at first, which "keep both" numbers.
    pub name: multi_streams_types::remote::RemoteName,
    /// [`ServerRuns`] as this file last saw it. `None` if this process hasn't sent any of it yet: then
    /// nobody knows how its last connection ended, but for what the record says.
    pub run: Option<u64>,
    /// The user said to begin again.
    pub start_again: bool,
    /// The user said to go on by the size alone.
    pub by_size: bool,
    pub check_whole: bool,
    /// Another file of this upload has the same name but for upper and lower case. Neither may
    /// replace the other.
    pub has_twin: bool,
}

pub struct CheckOrder {
    /// As it was when it was done. A copy: nothing of it is written back.
    pub file: FileUpload,
    pub result: UploadResult,
    pub run: u64,
    pub how: CheckAgain,
}

pub enum Said {
    /// The file's record, changed. With `saved` it has to be on the disk before the worker goes on.
    File {
        file: Box<FileUpload>,
        /// Over which network the newly confirmed bytes went.
        by: Option<NetworkId>,
        saved: Option<oneshot::Sender<Result<(), Error>>>,
    },
    /// The folder that is sent isn't there yet, so what is made there is ours. It has to be on the
    /// disk before anything is made.
    FolderIsFree {
        saved: oneshot::Sender<Result<(), Error>>,
    },
    /// More was sent: see [`Counts`].
    Sent,
    Connected {
        network: NetworkId,
        greeting: Greeting,
    },
    Unreached {
        network: NetworkId,
        /// The server wants fewer connections.
        is_crowded: bool,
    },
    Waiting(WaitReason),
    /// It gets on: what failed before counts no longer.
    Moved,
    /// The file on this computer can be read again.
    HasSource,
    Over {
        ending: Ending,
        /// For [`SendOrder::run`] of the next order.
        run: u64,
    },
}

#[derive(Debug)]
pub enum Ending {
    /// All folders are there.
    FoldersMade,
    /// The record that came before says how.
    Done,
    Skipped,
    Ask(QuestionKind),
    Failed(Error),
    FailedAll(Error),
    /// Broken off. The record is as far as it got.
    Stopped,
    /// A finished file, looked at again.
    Checked(UploadResult),
    /// A finished file couldn't be compared with the one on this computer. It stays what it was.
    NotCompared(Error),
    /// A finished file is no longer whole. The server has so many bytes of it.
    Damaged(u64),
}

/// Gives numbers to questions, so that they go up over restarts too.
pub fn next_question(last: u64, wall: UnixMillis) -> u64 {
    u64::try_from(wall).unwrap_or(0).max(last + 1)
}

/// Which bytes were read back and right, since the server last could have changed them.
#[derive(Debug, Default)]
pub struct Proven(BTreeMap<u64, u64>);

impl Proven {
    pub fn add(&mut self, mut from: u64, mut to: u64) {
        if from >= to {
            return;
        }
        let touching: Vec<_> = self
            .0
            .range(..=to)
            .filter(|(_, end)| **end >= from)
            .map(|(start, end)| (*start, *end))
            .collect();
        for (start, end) in touching {
            self.0.remove(&start);
            (from, to) = (from.min(start), to.max(end));
        }
        self.0.insert(from, to);
    }

    /// Where the unbroken stretch from there ends.
    pub fn end_of(&self, from: u64) -> u64 {
        let before = self.0.range(..=from).next_back();
        before.map_or(from, |(_, end)| from.max(*end))
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proven_stretches_join() {
        let mut proven = Proven::default();
        proven.add(10, 20);
        proven.add(30, 40);
        assert_eq!((proven.end_of(10), proven.end_of(5)), (20, 5));
        proven.add(20, 30);
        assert_eq!((proven.end_of(10), proven.end_of(35)), (40, 40));
        assert_eq!(proven.end_of(40), 40);
    }

    #[test]
    fn a_network_is_tested_once_and_the_ones_that_get_there_share() {
        let mut routes = Routes::default();
        let (a, b): (NetworkId, NetworkId) = ("a".into(), "b".into());
        routes.set([a.clone(), b.clone()].into_iter());
        assert_eq!(routes.pick(&[]), Some(a.clone()));
        assert_eq!(routes.pick(&[]), Some(b.clone()));
        routes.learned(&a, Some(false));
        routes.learned(&b, Some(true));
        routes.use_one(&b, true);
        // The one that doesn't get there stays out of it, however busy the other is.
        assert_eq!(routes.pick(&[]), Some(b.clone()));
        assert_eq!(routes.pick(std::slice::from_ref(&b)), Some(a.clone()));
        assert_eq!(routes.pick(&[a, b]), None);
    }

    #[test]
    fn a_neighbour_is_in_the_same_network() {
        let wifi = multi_streams_net::fakes::network("Wi-Fi", 7);
        assert!(is_neighbour(&wifi, "10.0.0.99"));
        assert!(!is_neighbour(&wifi, "10.0.1.99"));
        assert!(!is_neighbour(&wifi, "ps5.local"));
        assert!(!is_neighbour(&wifi, "fe80::1"));
    }

    #[test]
    fn only_another_pid_is_another_run() {
        let greeting = |pid| Greeting {
            pid,
            ..Greeting::default()
        };
        let mut runs = ServerRuns::new(Some(&greeting(Some(5))));
        assert_eq!(runs.seen(&greeting(Some(5))), 0);
        assert_eq!(runs.seen(&greeting(None)), 0);
        assert_eq!(runs.seen(&greeting(Some(6))), 1);
    }
}
