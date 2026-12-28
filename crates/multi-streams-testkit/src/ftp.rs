//! A local FTP server for tests. It answers like the two FTP servers that run on a PS5:
//!
//! * [`Flavor::FtpSrv023`]: ftpsrv v0.23 (`cmd.c`, `srv.c`, `io.c`, `self.c`), normally on port 2121.
//! * [`Flavor::EtaHen25b`]: the server that etaHEN 2.5B starts (`Source Code/util/source/ftp.c`),
//!   normally on port 1337. `john_ftp.c` is compiled into etaHEN too, but the line that starts it
//!   is commented out (`main.cpp:260`), so it is not imitated.
//!
//! It only ever listens on, and connects to, 127.0.0.1. Faults can be switched on while it runs.
//!
//! ```no_run
//! use multi_streams_testkit::ftp::*;
//! let server = start(Config::new(Flavor::FtpSrv023, "some/folder")).unwrap();
//! server.add_fault(Fault::once(Trigger::UploadBytes(100_000), Action::DropConnection));
//! println!("127.0.0.1:{}", server.port());
//! ```

mod conn;
mod etahen;
mod ftpsrv;
mod store;

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub use store::make_sparse;

/// Which real server to imitate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavor {
    FtpSrv023,
    EtaHen25b,
}

/// Neither real server ever asks for a password; `Refuse` and `Password` are faults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Login {
    /// USER is answered with 230 at once, as both real servers do. No login is needed at all.
    Open,
    /// Every login is answered with 530.
    Refuse,
    /// USER gives 331, and PASS gives 230 or 530.
    Password { user: String, pass: String },
}

/// What happens to connections above [`Config::max_connections`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverLimit {
    /// `421`, then the connection is closed.
    Reply421,
    /// Closed without a word.
    Close,
    /// Accepted, but the greeting never comes.
    NoGreeting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestMode {
    /// As in the real server.
    Normal,
    /// REST gets the 502 reply that this flavor gives to unknown commands.
    Refused,
    /// REST gets its normal 350, but STOR starts at 0 all the same.
    IgnoredByStor,
    /// REST gets its normal 350, but RETR sends the whole file (as `john_ftp.c` does).
    IgnoredByRetr,
}

/// Everything here can also be changed while the server runs, with [`Handle::configure`].
#[derive(Clone, Debug)]
pub struct Config {
    pub flavor: Flavor,
    /// The local folder that clients see as `/`. Must exist.
    pub root: PathBuf,
    /// 0 picks a free port. Not changeable after the start.
    pub port: u16,
    pub login: Login,
    pub max_connections: Option<usize>,
    pub over_limit: OverLimit,
    pub rest: RestMode,
    /// The address to put in PASV replies in place of the right one.
    pub pasv_address: Option<[u8; 4]>,
    /// The disk is full: no file can grow past this many bytes.
    pub disk_full_at: Option<u64>,
    /// FTP paths (and all below them) that cannot be written: "Permission denied".
    pub denied: Vec<String>,
    /// A control connection that sends nothing for this long, while no transfer runs, is closed.
    /// etaHEN: 300 s (`ftp.c:2255`). ftpsrv: never.
    pub control_idle: Option<Duration>,
    /// Bytes per second for each transfer.
    pub throttle: Option<u64>,
    /// Mark files made by uploads as sparse, so that a high offset costs no disk space.
    pub sparse_files: bool,
    /// etaHEN only: imitate a console below system software 3.00, where SIZE of a SELF file is
    /// that of the decrypted file (`ftp.c:1903`).
    pub etahen_old_firmware: bool,
}

impl Config {
    pub fn new(flavor: Flavor, root: impl Into<PathBuf>) -> Config {
        Config {
            flavor,
            root: root.into(),
            port: 0,
            login: Login::Open,
            max_connections: None,
            over_limit: OverLimit::Reply421,
            rest: RestMode::Normal,
            pasv_address: None,
            disk_full_at: None,
            denied: Vec::new(),
            control_idle: match flavor {
                Flavor::FtpSrv023 => None,
                Flavor::EtaHen25b => Some(Duration::from_secs(300)),
            },
            throttle: None,
            sparse_files: false,
            etahen_old_firmware: false,
        }
    }
}

/// When a fault happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// Exactly this many bytes of one upload have been received and written.
    UploadBytes(u64),
    /// Exactly this many bytes of one download have been sent.
    DownloadBytes(u64),
    /// This command (in capitals) arrived and has not been carried out yet.
    Command(String),
    /// A client connected; before the greeting.
    Greeting,
    /// An upload ended in an error (not by the server being killed).
    UploadAborted,
    /// SIZE has looked up the size; what happens now is not in its answer.
    SizeReported,
}

/// What happens. [`Handle::add_fault`] panics on a combination that makes no sense.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Only the data connection breaks. The server sees "connection reset" and says so.
    DropData,
    /// Only the control connection breaks. A running transfer goes on to its end.
    DropControl,
    /// Both break: the network failed. The server cleans up as it would after an error.
    DropConnection,
    /// The server does nothing more on this connection for this time, or (None) until
    /// [`Handle::release_stalls`]. It does not notice that the client has gone.
    /// After that it goes on where it was, as a real server does with a half-dead connection.
    Stall(Option<Duration>),
    /// Work goes on, but no reply is ever sent again on this control connection.
    Mute,
    /// The server is killed and starts again after this time. Files stay as they are at this
    /// moment: no clean-up is done.
    Restart(Duration),
    /// Send this line instead of carrying out the command.
    Reply(String),
    /// The last bytes of the file vanish: it gets shorter.
    LoseTail(u64),
    /// The last bytes of the file become zeros and the size stays, as after a power cut.
    ZeroTail(u64),
    /// SIZE gives this number.
    SizeFixed(u64),
    /// SIZE gives the real number plus this.
    SizeOffset(i64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fault {
    pub trigger: Trigger,
    pub action: Action,
    /// Let it pass this many times first.
    pub skip: u32,
    /// How often it happens. None: always.
    pub times: Option<u32>,
}

impl Fault {
    pub fn once(trigger: Trigger, action: Action) -> Fault {
        Fault {
            trigger,
            action,
            skip: 0,
            times: Some(1),
        }
    }
    pub fn always(trigger: Trigger, action: Action) -> Fault {
        Fault {
            trigger,
            action,
            skip: 0,
            times: None,
        }
    }
    pub fn after(mut self, skip: u32) -> Fault {
        self.skip = skip;
        self
    }

    fn makes_sense(&self) -> bool {
        use Action::*;
        let size = matches!(&self.trigger, Trigger::Command(c) if c == "SIZE");
        let tail = matches!(self.trigger, Trigger::UploadAborted | Trigger::SizeReported);
        match self.action {
            LoseTail(_) | ZeroTail(_) => tail,
            SizeFixed(_) | SizeOffset(_) => size,
            Reply(_) => matches!(self.trigger, Trigger::Command(_) | Trigger::Greeting),
            _ => !tail,
        }
    }
}

/// `[*]TRIGGER=ACTION`, where `*` means "every time" instead of once.
/// Triggers: `up:N down:N cmd:NAME greeting aborted size`.
/// Actions: `drop-data drop-control drop stall stall:SECONDS mute restart:MILLISECONDS reply:TEXT
/// lose:N zero:N size:N size-offset:N`.
impl FromStr for Fault {
    type Err = String;
    fn from_str(s: &str) -> Result<Fault, String> {
        let bad = || format!("cannot understand the fault \"{s}\"");
        let num = |t: &str| t.parse::<u64>().map_err(|_| bad());
        let (always, rest) = match s.strip_prefix('*') {
            Some(r) => (true, r),
            None => (false, s),
        };
        let (t, a) = rest.split_once('=').ok_or_else(bad)?;
        let part = |x: &str| match x.split_once(':') {
            Some((a, b)) => (a.to_string(), b.to_string()),
            None => (x.to_string(), String::new()),
        };
        let (tn, tv) = part(t);
        let trigger = match tn.as_str() {
            "up" => Trigger::UploadBytes(num(&tv)?),
            "down" => Trigger::DownloadBytes(num(&tv)?),
            "cmd" if !tv.is_empty() => Trigger::Command(tv.to_uppercase()),
            "greeting" => Trigger::Greeting,
            "aborted" => Trigger::UploadAborted,
            "size" => Trigger::SizeReported,
            _ => return Err(bad()),
        };
        let (an, av) = part(a);
        let action = match an.as_str() {
            "drop-data" => Action::DropData,
            "drop-control" => Action::DropControl,
            "drop" => Action::DropConnection,
            "stall" if av.is_empty() => Action::Stall(None),
            "stall" => Action::Stall(Some(Duration::from_secs(num(&av)?))),
            "mute" => Action::Mute,
            "restart" => Action::Restart(Duration::from_millis(num(&av)?)),
            "reply" => Action::Reply(av),
            "lose" => Action::LoseTail(num(&av)?),
            "zero" => Action::ZeroTail(num(&av)?),
            "size" => Action::SizeFixed(num(&av)?),
            "size-offset" => Action::SizeOffset(av.parse().map_err(|_| bad())?),
            _ => return Err(bad()),
        };
        let f = Fault {
            trigger,
            action,
            skip: 0,
            times: if always { None } else { Some(1) },
        };
        if f.makes_sense() { Ok(f) } else { Err(bad()) }
    }
}

/// How an upload ended, as the server sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadEnd {
    Running,
    /// The data connection was closed in the normal way. The real servers then answer 226, also
    /// when the client died and its system closed the connection: they cannot tell.
    Complete,
    /// The data connection broke.
    Broken,
    /// Writing to the disk failed.
    DiskError,
    /// The server was killed or stopped.
    Killed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upload {
    /// The path as the client sent it.
    pub path: String,
    /// Where in the file the first byte went.
    pub start: u64,
    /// Bytes received in this transfer.
    pub received: u64,
    pub end: UploadEnd,
}

/// What the server has seen since the start, restarts included.
#[derive(Clone, Debug, Default)]
pub struct Counters {
    /// File bytes received.
    pub bytes_received: u64,
    /// File bytes sent (not listings).
    pub bytes_sent: u64,
    /// Control connections accepted, refused ones included.
    pub connections: u64,
    pub refused_connections: u64,
    /// The most control connections open at one moment.
    pub peak_connections: usize,
    pub data_connections: u64,
    pub restarts: u64,
    pub faults_fired: u64,
    /// Every command line, in the order of arrival. The argument of PASS is replaced by `***`.
    pub commands: Vec<String>,
    /// Every upload for which the data connection was opened.
    pub uploads: Vec<Upload>,
}

impl Counters {
    /// How often this command (in capitals) was seen.
    pub fn count(&self, command: &str) -> usize {
        self.commands
            .iter()
            .filter(|c| c.split(' ').next() == Some(command))
            .count()
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Shared by all threads of one server.
pub(crate) struct Srv {
    pub config: Mutex<Config>,
    pub root: PathBuf,
    pub counters: Mutex<Counters>,
    faults: Mutex<Vec<Fault>>,
    /// Goes up when the server is killed; threads with an older number must end at once.
    pub generation: AtomicU64,
    stop: AtomicBool,
    pub stall_epoch: AtomicU64,
    streams: Mutex<HashMap<u64, Vec<Arc<TcpStream>>>>,
    restart: Mutex<Option<Duration>>,
}

impl Srv {
    pub fn cfg<T>(&self, f: impl FnOnce(&Config) -> T) -> T {
        f(&lock(&self.config))
    }

    pub fn alive(&self, generation: u64) -> bool {
        self.generation.load(SeqCst) == generation
    }

    /// Remember a socket, so that a kill can interrupt it.
    pub fn register(&self, id: u64, generation: u64, s: &Arc<TcpStream>) -> bool {
        let mut m = lock(&self.streams);
        if !self.alive(generation) {
            return false;
        }
        m.entry(id).or_default().push(s.clone());
        true
    }

    pub fn unregister(&self, id: u64, s: &Arc<TcpStream>) {
        if let Some(v) = lock(&self.streams).get_mut(&id) {
            v.retain(|x| !Arc::ptr_eq(x, s));
        }
    }

    pub fn forget(&self, id: u64) {
        lock(&self.streams).remove(&id);
    }

    fn active(&self) -> usize {
        lock(&self.streams).len()
    }

    /// The process dies: every connection ends, nothing is tidied up.
    fn kill(&self) {
        self.generation.fetch_add(1, SeqCst);
        for s in lock(&self.streams).values().flatten() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    pub fn request_restart(&self, down: Duration) {
        self.kill();
        *lock(&self.restart) = Some(down);
    }

    pub fn request_stop(&self) {
        self.stop.store(true, SeqCst);
        self.kill();
    }

    /// The actions that are due now.
    pub fn fire(&self, now: &Trigger) -> Vec<Action> {
        let mut out = Vec::new();
        lock(&self.faults).retain_mut(|f| {
            if f.trigger != *now {
                return true;
            }
            if f.skip > 0 {
                f.skip -= 1;
                return true;
            }
            out.push(f.action.clone());
            match &mut f.times {
                None => true,
                Some(n) => {
                    *n = n.saturating_sub(1);
                    *n > 0
                }
            }
        });
        lock(&self.counters).faults_fired += out.len() as u64;
        out
    }

    /// The next byte count above `done` at which a transfer fault may be due.
    pub fn next_stop(&self, upload: bool, done: Option<u64>) -> Option<u64> {
        lock(&self.faults)
            .iter()
            .filter_map(|f| match f.trigger {
                Trigger::UploadBytes(n) if upload => Some(n),
                Trigger::DownloadBytes(n) if !upload => Some(n),
                _ => None,
            })
            .filter(|n| done.is_none_or(|d| *n > d))
            .min()
    }
}

/// A running server. Dropping it stops the server.
pub struct Handle {
    srv: Arc<Srv>,
    port: u16,
    thread: Option<JoinHandle<()>>,
}

/// Start a server on 127.0.0.1.
pub fn start(config: Config) -> io::Result<Handle> {
    // The canonical form also lets Windows take names as they are (long, or ending in a dot).
    let root = config.root.canonicalize()?;
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "the root is not a folder",
        ));
    }
    let listener = listen(config.port)?;
    let port = listener.local_addr()?.port();
    let srv = Arc::new(Srv {
        config: Mutex::new(config),
        root,
        counters: Mutex::default(),
        faults: Mutex::default(),
        generation: AtomicU64::new(0),
        stop: AtomicBool::new(false),
        stall_epoch: AtomicU64::new(0),
        streams: Mutex::default(),
        restart: Mutex::default(),
    });
    let s = srv.clone();
    let thread = thread::Builder::new()
        .name("ftp-accept".into())
        .spawn(move || serve(&s, listener, port))?;
    Ok(Handle {
        srv,
        port,
        thread: Some(thread),
    })
}

fn listen(port: u16) -> io::Result<TcpListener> {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    l.set_nonblocking(true)?;
    Ok(l)
}

fn serve(srv: &Arc<Srv>, first: TcpListener, port: u16) {
    let mut listener = Some(first);
    let mut next_id = 0;
    while !srv.stop.load(SeqCst) {
        let restart = lock(&srv.restart).take();
        if let Some(down) = restart {
            listener = None;
            let until = Instant::now() + down;
            while Instant::now() < until && !srv.stop.load(SeqCst) {
                thread::sleep(Duration::from_millis(2));
            }
            while listener.is_none() && !srv.stop.load(SeqCst) {
                match listen(port) {
                    Ok(l) => listener = Some(l),
                    Err(_) => thread::sleep(Duration::from_millis(10)),
                }
            }
            lock(&srv.counters).restarts += 1;
            continue;
        }
        let Some(l) = &listener else { break };
        match l.accept() {
            Ok((stream, _)) => {
                next_id += 1;
                accept(srv, stream, next_id);
            }
            Err(_) => thread::sleep(Duration::from_millis(2)),
        }
    }
}

fn accept(srv: &Arc<Srv>, stream: TcpStream, id: u64) {
    if stream.set_nonblocking(true).is_err() || stream.set_nodelay(true).is_err() {
        return;
    }
    let (limit, style) = srv.cfg(|c| (c.max_connections, c.over_limit));
    let over = limit.is_some_and(|m| srv.active() >= m);
    let generation = srv.generation.load(SeqCst);
    let stream = Arc::new(stream);
    {
        let mut c = lock(&srv.counters);
        c.connections += 1;
        c.refused_connections += over as u64;
    }
    if over && style != OverLimit::NoGreeting {
        if style == OverLimit::Reply421 {
            let _ = io::Write::write_all(
                &mut &*stream,
                b"421 Service not available, closing control connection.\r\n",
            );
        }
        return;
    }
    if !srv.register(id, generation, &stream) {
        return;
    }
    if !over {
        let mut c = lock(&srv.counters);
        c.peak_connections = c.peak_connections.max(srv.active());
    }
    let s = srv.clone();
    let spawned = thread::Builder::new()
        .name(format!("ftp-client-{id}"))
        .spawn(move || conn::run(s, stream, id, generation, over));
    if spawned.is_err() {
        srv.forget(id);
    }
}

impl Handle {
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The folder that clients see as `/`.
    pub fn root(&self) -> &Path {
        &self.srv.root
    }

    /// A copy of the counters.
    pub fn counters(&self) -> Counters {
        lock(&self.srv.counters).clone()
    }

    /// Forget all counts, to look at what happens from here on. Call it when no upload runs.
    pub fn reset_counters(&self) {
        *lock(&self.srv.counters) = Counters::default();
    }

    /// Control connections open now.
    pub fn active_connections(&self) -> usize {
        self.srv.active()
    }

    /// Wait until every connection has ended and its files are closed. False: not in time.
    pub fn wait_idle(&self, limit: Duration) -> bool {
        self.wait_for(limit, |_| self.srv.active() == 0)
    }

    /// Wait until the counters look as wanted. False: not in time.
    pub fn wait_for(&self, limit: Duration, mut ok: impl FnMut(&Counters) -> bool) -> bool {
        let until = Instant::now() + limit;
        loop {
            if ok(&self.counters()) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    pub fn add_fault(&self, fault: Fault) {
        assert!(
            fault.makes_sense(),
            "this action cannot follow this trigger: {fault:?}"
        );
        lock(&self.srv.faults).push(fault);
    }

    /// Remove the faults that have not happened yet. Stalled connections stay stalled.
    pub fn clear_faults(&self) {
        lock(&self.srv.faults).clear();
    }

    /// Let every stalled connection go on.
    pub fn release_stalls(&self) {
        self.srv.stall_epoch.fetch_add(1, SeqCst);
    }

    /// Change settings of the running server. `root` and `port` have no effect here.
    pub fn configure(&self, change: impl FnOnce(&mut Config)) {
        change(&mut lock(&self.srv.config));
    }

    /// Kill the server, wait, and start it again on the same port with the same files.
    /// Returns when it listens again.
    pub fn restart(&self, down: Duration) {
        let before = self.counters().restarts;
        self.srv.request_restart(down);
        self.wait_for(down + Duration::from_secs(10), |c| c.restarts > before);
    }

    pub fn stop(self) {}
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.srv.request_stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // A connection accepted during the first kill.
        self.srv.kill();
        self.wait_idle(Duration::from_secs(5));
    }
}
