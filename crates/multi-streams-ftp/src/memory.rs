//! What is remembered of a server for as long as the app runs, by all uploads that use it: refused
//! logins, how many are logged in, and what it was found to do.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use multi_streams_types::remote::{Greeting, RemotePath, ServerAddress};
use multi_streams_types::state::Secret;

use crate::software::FITS_31_BITS;

/// No more than [`MOST_REFUSED`] refused logins in this time, over all networks and uploads. Many
/// servers shut someone out who tries more often.
const REFUSED_FOR: Duration = Duration::from_secs(600);
const MOST_REFUSED: usize = 2;
/// Two refusals to go on count as one until they are this far apart.
const DOUBT: Duration = Duration::from_secs(60);
/// A server that has not answered in this time isn't going to do it any more.
const UNANSWERED_FOR: Duration = Duration::from_secs(120);
/// So many servers are remembered while nothing uses them.
const MOST_UNUSED: usize = 100;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// All servers used since the app began.
#[derive(Default)]
pub(crate) struct Servers {
    all: Mutex<HashMap<ServerAddress, Arc<Server>>>,
    names: Mutex<HashMap<NameKey, Arc<NameLock>>>,
}

/// A server, whoever is logged in, and a path on it in small letters: some don't tell `a` from `A`,
/// and where they do, waiting for the other does no harm.
type NameKey = (String, String);

/// Held by whoever gives a file that name, from the look whether it is free until the server has
/// answered. The servers of a PS5 replace without a word, so of two who both saw it free, one would
/// lose his file.
type NameLock = tokio::sync::Mutex<Option<Unanswered>>;

/// The server was asked to give a file the name, and nobody knows whether it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unanswered {
    pub from: RemotePath,
    pub at: Instant,
}

impl Unanswered {
    /// How long another has to leave the name alone still. Not at all if he is the one who asked.
    pub fn bars(&self, from: &RemotePath, now: Instant) -> Option<Duration> {
        let left = UNANSWERED_FOR.saturating_sub(now.saturating_duration_since(self.at));
        (self.from != *from && left > Duration::ZERO).then_some(left)
    }
}

impl Servers {
    pub fn of(&self, address: &ServerAddress) -> Arc<Server> {
        let mut key = address.clone();
        key.host.make_ascii_lowercase();
        let mut servers = lock(&self.all);
        if servers.len() > MOST_UNUSED && !servers.contains_key(&key) {
            servers.retain(|_, server| Arc::strong_count(server) > 1);
        }
        servers.entry(key).or_default().clone()
    }

    /// The right to give a file that name. Waits for whoever has it.
    pub async fn name(
        &self,
        server: &str,
        path: &RemotePath,
    ) -> tokio::sync::OwnedMutexGuard<Option<Unanswered>> {
        let own = {
            let mut names = lock(&self.names);
            // What nobody holds and nobody is unsure of is of no use any more.
            names.retain(|_, name| {
                let is_unsure = |held: &Option<Unanswered>| {
                    let at = held.as_ref().map(|held| held.at);
                    at.is_some_and(|at| at.elapsed() < UNANSWERED_FOR)
                };
                Arc::strong_count(name) > 1 || name.try_lock().is_ok_and(|held| is_unsure(&held))
            });
            let key = (server.to_owned(), path.to_string().to_lowercase());
            names.entry(key).or_default().clone()
        };
        own.lock_owned().await
    }
}

/// One server, as one user.
#[derive(Default)]
pub(crate) struct Server {
    /// Held while a login is tried: one at a time, so that a wrong password is sent once and not by
    /// everyone who wanted in.
    pub gate: tokio::sync::Mutex<()>,
    known: Mutex<Known>,
}

#[derive(Default)]
struct Known {
    refused: Refused,
    logged_in: usize,
    writing: usize,
    sessions: u64,
    learned: Learned,
}

#[derive(Default)]
struct Refused {
    password: Option<Secret>,
    at: Vec<Instant>,
}

/// What holds only for as long as the same program answers.
#[derive(Default)]
struct Learned {
    program: Option<(multi_streams_types::remote::ServerSoftware, Option<String>)>,
    /// Whether `EPSV` leads anywhere.
    extended_passive: Option<bool>,
    reads: Reads,
    /// A test showed that `REST` and `STOR` write where they should, before the end of a file too.
    steps_back: bool,
    /// It won't go on with an upload.
    refuses_resume: bool,
    /// In which session it last didn't know a command that going on needs.
    unknown_in: Option<u64>,
    /// When it first said no to going on, without saying why.
    doubted_at: Option<Instant>,
}

/// Whether reading begins where it is told to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Reads {
    #[default]
    Untried,
    FromTheStart,
    /// Tried at this offset.
    Anywhere {
        tried: u64,
    },
}

/// A login may not be tried now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Barred {
    /// Someone else is logged in, so the server may only be full.
    pub others_are_in: bool,
    pub wait: Duration,
}

impl Server {
    /// Whether a login with `password` may be tried, by someone who has wanted to since `asked`.
    pub fn may_log_in(
        &self,
        password: &Option<Secret>,
        asked: Instant,
        now: Instant,
    ) -> Result<(), Barred> {
        let mut known = lock(&self.known);
        if known.refused.password != *password {
            return Ok(());
        }
        let is_recent = |at: &Instant| now.saturating_duration_since(*at) < REFUSED_FOR;
        known.refused.at.retain(is_recent);
        let at = &known.refused.at;
        // Refused while this one waited for its turn: it would only be refused again.
        let since = at.last().filter(|at| **at >= asked);
        let since = since.or_else(|| at.len().checked_sub(MOST_REFUSED).map(|first| &at[first]));
        match since {
            None => Ok(()),
            Some(at) => Err(Barred {
                others_are_in: known.logged_in > 0,
                wait: REFUSED_FOR.saturating_sub(now.saturating_duration_since(*at)),
            }),
        }
    }

    /// The server turned `password` away.
    pub fn was_refused(&self, password: &Option<Secret>, now: Instant) -> Barred {
        let mut known = lock(&self.known);
        if known.refused.password != *password {
            known.refused = Refused {
                password: password.clone(),
                at: Vec::new(),
            };
        }
        known.refused.at.push(now);
        Barred {
            others_are_in: known.logged_in > 0,
            wait: REFUSED_FOR,
        }
    }

    /// Someone is logged in, until this is dropped.
    pub fn enter(self: &Arc<Self>) -> LoggedIn {
        let mut known = lock(&self.known);
        known.logged_in += 1;
        known.sessions += 1;
        LoggedIn {
            server: self.clone(),
            session: known.sessions,
        }
    }

    /// A file is being written, until this is dropped.
    pub fn begin_write(self: &Arc<Self>) -> Writing {
        lock(&self.known).writing += 1;
        Writing(self.clone())
    }

    /// How many files are being written now.
    pub fn writing(&self) -> usize {
        lock(&self.known).writing
    }

    /// Forgets what was learned if another program answers now.
    pub fn answered(&self, greeting: &Greeting) {
        let mut known = lock(&self.known);
        let program = Some((greeting.software.clone(), greeting.version.clone()));
        if known.learned.program != program {
            known.learned = Learned {
                program,
                ..Learned::default()
            };
        }
    }

    pub fn extended_passive(&self) -> Option<bool> {
        lock(&self.known).learned.extended_passive
    }

    pub fn set_extended_passive(&self, works: bool) {
        lock(&self.known).learned.extended_passive = Some(works);
    }

    pub fn reads(&self) -> Reads {
        lock(&self.known).learned.reads
    }

    pub fn set_reads(&self, reads: Reads) {
        lock(&self.known).learned.reads = reads;
    }

    pub fn steps_back(&self) -> bool {
        lock(&self.known).learned.steps_back
    }

    pub fn refuses_resume(&self) -> bool {
        lock(&self.known).learned.refuses_resume
    }

    pub fn set_refuses_resume(&self) {
        lock(&self.known).learned.refuses_resume = true;
    }

    /// Going on worked, or a test showed that it does.
    pub fn resumed(&self, steps_back: bool) {
        let learned = &mut lock(&self.known).learned;
        learned.steps_back |= steps_back;
        learned.refuses_resume = false;
        learned.unknown_in = None;
        learned.doubted_at = None;
    }

    /// It didn't know a command that going on needs. Whether that settles it: it does so the second
    /// time, in another session.
    pub fn did_not_know(&self, session: u64) -> bool {
        let learned = &mut lock(&self.known).learned;
        let is_second = learned.unknown_in.is_some_and(|last| last != session);
        learned.unknown_in = Some(session);
        learned.refuses_resume |= is_second;
        learned.refuses_resume
    }

    /// It said no to going on, for a reason that may pass. Whether that settles it: it does so the
    /// second time, a while later.
    pub fn may_not_resume(&self, now: Instant) -> bool {
        let learned = &mut lock(&self.known).learned;
        let first = *learned.doubted_at.get_or_insert(now);
        learned.refuses_resume |= now.saturating_duration_since(first) >= DOUBT;
        learned.refuses_resume
    }
}

impl Reads {
    /// Whether it is known that reading can begin at `offset`. Some servers count with 32 bits, so
    /// what works below 2 or 4 GiB says nothing of what is past it.
    pub fn known_at(self, offset: u64) -> Option<bool> {
        match self {
            Self::Untried => None,
            Self::FromTheStart => Some(false),
            Self::Anywhere { tried } => (offset <= tried
                || offset / (FITS_31_BITS + 1) == tried / (FITS_31_BITS + 1))
                .then_some(true),
        }
    }
}

pub(crate) struct LoggedIn {
    server: Arc<Server>,
    /// Its number, which no other has.
    pub session: u64,
}

impl Drop for LoggedIn {
    fn drop(&mut self) {
        lock(&self.server.known).logged_in -= 1;
    }
}

pub(crate) struct Writing(Arc<Server>);

impl Drop for Writing {
    fn drop(&mut self) {
        lock(&self.0.known).writing -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_password_is_refused_twice_in_ten_minutes_at_the_most() {
        let server = Arc::new(Server::default());
        let password = Some(Secret::new("wrong"));
        let start = Instant::now();
        let may = |asked, now| server.may_log_in(&password, asked, now);
        assert_eq!(may(start, start), Ok(()));
        let asked_before = start + SECOND;
        assert!(
            !server
                .was_refused(&password, start + 2 * SECOND)
                .others_are_in
        );
        // One that waited meanwhile doesn't try; one that comes later may, once.
        assert!(may(asked_before, start + 3 * SECOND).is_err());
        let later = start + 100 * SECOND;
        assert_eq!(may(later, later), Ok(()));
        server.was_refused(&password, later);
        let barred = may(later + SECOND, later + SECOND).unwrap_err();
        assert_eq!(barred.wait, 501 * SECOND);
        // Another password is another matter: the user typed it.
        assert_eq!(server.may_log_in(&None, start, later), Ok(()));
        let much_later = start + 603 * SECOND;
        assert_eq!(may(much_later, much_later), Ok(()));
        let inside = server.enter();
        assert!(server.was_refused(&password, much_later).others_are_in);
        drop(inside);
        assert!(!server.was_refused(&password, much_later).others_are_in);
    }

    #[test]
    fn one_passing_no_does_not_settle_that_a_server_cannot_go_on() {
        let server = Server::default();
        let start = Instant::now();
        assert!(!server.may_not_resume(start));
        assert!(!server.may_not_resume(start + 59 * SECOND));
        server.resumed(false);
        assert!(!server.may_not_resume(start + 61 * SECOND));
        assert!(server.may_not_resume(start + 121 * SECOND));
        assert!(server.refuses_resume());
        // Another program answers.
        server.answered(&Greeting {
            version: Some("2".into()),
            ..Greeting::default()
        });
        assert!(!server.refuses_resume());

        assert!(!server.did_not_know(1));
        assert!(!server.did_not_know(1));
        assert!(server.did_not_know(2));
    }

    #[test]
    fn what_reads_below_two_gib_is_no_proof_for_what_is_past_it() {
        const GIB: u64 = 1 << 30;
        let reads = Reads::Anywhere { tried: GIB };
        assert_eq!(reads.known_at(5), Some(true));
        assert_eq!(reads.known_at(2 * GIB - 1), Some(true));
        assert_eq!(reads.known_at(2 * GIB), None);
        let reads = Reads::Anywhere { tried: 5 * GIB };
        assert_eq!(reads.known_at(3 * GIB), Some(true));
        assert_eq!(reads.known_at(6 * GIB), None);
    }

    #[test]
    fn the_same_server_is_found_again_and_unused_ones_are_forgotten() {
        let servers = Servers::default();
        let one = servers.of(&ServerAddress::ftp("Console", 2121));
        assert!(Arc::ptr_eq(
            &one,
            &servers.of(&ServerAddress::ftp("console", 2121))
        ));
        let other = servers.of(&ServerAddress::ftp("console", 1337));
        assert!(!Arc::ptr_eq(&one, &other));
        for port in 0..1000 {
            servers.of(&ServerAddress::ftp("many", port));
        }
        assert!(lock(&servers.all).len() <= MOST_UNUSED + 2);
        assert!(Arc::ptr_eq(
            &one,
            &servers.of(&ServerAddress::ftp("console", 2121))
        ));
    }

    #[tokio::test]
    async fn a_name_belongs_to_one_at_a_time_and_is_forgotten_afterwards() {
        let servers = Servers::default();
        let path = |path: &str| RemotePath::parse(path).unwrap();
        let mut held = servers.name("a:1", &path("/data/a")).await;
        let soon = |server: &'static str, name: &str| {
            let (servers, path) = (&servers, path(name));
            async move {
                let name = servers.name(server, &path);
                tokio::time::timeout(Duration::from_millis(20), name)
                    .await
                    .is_ok()
            }
        };
        assert!(!soon("a:1", "/DATA/A").await);
        assert!(soon("a:1", "/data/b").await && soon("b:1", "/data/a").await);
        let (now, from) = (Instant::now(), path("/data/.x"));
        let unanswered = Unanswered { from, at: now };
        assert_eq!(unanswered.bars(&path("/data/.x"), now), None);
        let other = path("/data/.y");
        assert_eq!(unanswered.bars(&other, now), Some(120 * SECOND));
        assert_eq!(unanswered.bars(&other, now + 121 * SECOND), None);
        // As long as it isn't known, it is kept.
        *held = Some(unanswered);
        drop(held);
        soon("a:1", "/data/c").await;
        assert!(servers.name("a:1", &path("/data/a")).await.is_some());
        *servers.name("a:1", &path("/data/a")).await = None;
        soon("a:1", "/data/c").await;
        assert_eq!(lock(&servers.names).len(), 1);
    }
}
