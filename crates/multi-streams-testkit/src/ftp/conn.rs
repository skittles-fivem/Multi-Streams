//! One control connection: sockets, transfers and faults. What the commands do is in
//! `ftpsrv.rs` and `etahen.rs`.

use crate::ftp::store::{self, ECONNRESET, ENOSPC, Errno};
use crate::ftp::{Action, Flavor, Login, RestMode, Srv, Trigger, Upload, UploadEnd, lock};
use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::thread;
use std::time::{Duration, Instant};

/// The connection must end now, without another word.
#[derive(Debug)]
pub struct Gone;
pub type Res = Result<(), Gone>;

/// Why receiving or sending stopped.
pub enum End {
    Eof,
    /// The data connection broke.
    Net(Errno),
    /// The disk refused.
    Disk(Errno),
}

pub struct Conn {
    pub srv: Arc<Srv>,
    id: u64,
    generation: u64,
    ctrl: Arc<TcpStream>,
    /// Set by a fault: no reply is sent any more.
    mute: bool,
    /// Set by a fault: end the connection after the command that is running.
    cut: bool,
    pub passive: Option<TcpListener>,
    /// From PORT.
    pub active: Option<SocketAddr>,
    data: Option<Arc<TcpStream>>,
    /// Set by a fault for the SIZE command that is about to run.
    size_fault: Option<Action>,
}

pub fn run(srv: Arc<Srv>, ctrl: Arc<TcpStream>, id: u64, generation: u64, silent: bool) {
    let mut c = Conn {
        srv,
        id,
        generation,
        ctrl,
        mute: false,
        cut: false,
        passive: None,
        active: None,
        data: None,
        size_fault: None,
    };
    if silent {
        // Over the limit, without a greeting: keep the connection until the client gives up.
        while c.read_ctrl(&mut [0; 512], None).is_ok() {}
        return;
    }
    let Ok(go) = c.command_faults(&Trigger::Greeting) else {
        return;
    };
    let flavor = c.srv.cfg(|c| c.flavor);
    let _ = match flavor {
        Flavor::FtpSrv023 => crate::ftp::ftpsrv::run(&mut c, go),
        Flavor::EtaHen25b => crate::ftp::etahen::run(&mut c, go),
    };
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.close_data();
        self.srv.forget(self.id);
    }
}

impl Conn {
    fn check_alive(&self) -> Res {
        if self.srv.alive(self.generation) {
            Ok(())
        } else {
            Err(Gone)
        }
    }

    /// Send a reply.
    pub fn say(&mut self, text: &str) -> Res {
        self.check_alive()?;
        if self.mute {
            return Ok(());
        }
        self.write_all(&self.ctrl, text.as_bytes())?
            .map_err(|_| Gone)
    }

    /// One recv() of the control connection. Err(Gone) also if nothing came for that long.
    pub fn read_ctrl(&self, buf: &mut [u8], idle: Option<Duration>) -> Result<usize, Gone> {
        match self.read(&self.ctrl, buf, idle)? {
            Ok(n) if n > 0 => Ok(n),
            _ => Err(Gone),
        }
    }

    pub fn idle_limit(&self) -> Option<Duration> {
        self.srv.cfg(|c| c.control_idle)
    }

    pub fn peer(&self) -> Option<IpAddr> {
        self.ctrl.peer_addr().ok().map(|a| a.ip())
    }

    // The sockets do not block, and are asked again and again: on Windows a thread that waits
    // inside recv() is not woken when another thread shuts the socket down.

    fn read(
        &self,
        mut s: &TcpStream,
        buf: &mut [u8],
        limit: Option<Duration>,
    ) -> Result<io::Result<usize>, Gone> {
        let mut wait = Wait::new();
        loop {
            self.check_alive()?;
            match s.read(buf) {
                Err(e) if is_wait(&e) => {
                    if limit.is_some_and(|l| wait.start.elapsed() >= l) {
                        return Ok(Err(ErrorKind::TimedOut.into()));
                    }
                    wait.pause();
                }
                r => return Ok(r),
            }
        }
    }

    fn write_all(&self, mut s: &TcpStream, mut bytes: &[u8]) -> Result<io::Result<()>, Gone> {
        let mut wait = Wait::new();
        while !bytes.is_empty() {
            self.check_alive()?;
            match s.write(bytes) {
                Ok(0) => return Ok(Err(ErrorKind::BrokenPipe.into())),
                Ok(n) => {
                    bytes = &bytes[n..];
                    wait = Wait::new();
                }
                Err(e) if is_wait(&e) => wait.pause(),
                Err(e) => return Ok(Err(e)),
            }
        }
        Ok(Ok(()))
    }

    fn stall(&mut self, time: Option<Duration>) -> Res {
        let epoch = self.srv.stall_epoch.load(SeqCst);
        let start = Instant::now();
        while time.is_none_or(|t| start.elapsed() < t) && self.srv.stall_epoch.load(SeqCst) == epoch
        {
            self.check_alive()?;
            thread::sleep(Duration::from_millis(2));
        }
        self.check_alive()
    }

    /// Carry out the faults for a trigger outside a transfer.
    /// Ok(false): a reply was sent in place of what should have happened.
    fn command_faults(&mut self, t: &Trigger) -> Result<bool, Gone> {
        let mut go = true;
        for a in self.srv.fire(t) {
            match a {
                Action::DropControl | Action::DropConnection => return Err(Gone),
                Action::DropData => {
                    self.close_data();
                    self.passive = None;
                }
                Action::Stall(d) => self.stall(d)?,
                Action::Mute => self.mute = true,
                Action::Restart(d) => {
                    self.srv.request_restart(d);
                    return Err(Gone);
                }
                Action::Reply(text) => {
                    self.say(&format!("{text}\r\n"))?;
                    go = false;
                }
                a @ (Action::SizeFixed(_) | Action::SizeOffset(_)) => self.size_fault = Some(a),
                Action::LoseTail(_) | Action::ZeroTail(_) => {}
            }
        }
        Ok(go)
    }

    /// Note a command and run its faults, the login check and the REST switch.
    /// Ok(false): it has been answered already.
    pub fn before(&mut self, name: &str, arg: &str, unknown: &str) -> Result<bool, Gone> {
        let name = name.to_uppercase();
        let shown = match (name.as_str(), arg) {
            (_, "") => name.clone(),
            ("PASS", _) => "PASS ***".into(),
            _ => format!("{name} {arg}"),
        };
        lock(&self.srv.counters).commands.push(shown);
        self.size_fault = None;
        if !self.command_faults(&Trigger::Command(name.clone()))? {
            return Ok(false);
        }
        if name == "REST" && self.srv.cfg(|c| c.rest) == RestMode::Refused {
            self.say(unknown)?;
            return Ok(false);
        }
        Ok(true)
    }

    /// The login that the configuration asks for. `state` is the name given, and whether it is in.
    /// Ok(false): the command has been answered already.
    pub fn login(
        &mut self,
        state: &mut (String, bool),
        name: &str,
        arg: &str,
    ) -> Result<bool, Gone> {
        let reply = match (self.srv.cfg(|c| c.login.clone()), name) {
            (Login::Open, _) | (_, "QUIT") => return Ok(true),
            (Login::Password { .. }, "USER") => {
                *state = (arg.to_string(), false);
                "331 User name okay, need password.\r\n"
            }
            (Login::Password { user, pass }, "PASS") if state.0 == user && arg == pass => {
                state.1 = true;
                "230 User logged in, proceed.\r\n"
            }
            (Login::Password { .. }, _) if state.1 && name != "PASS" => return Ok(true),
            _ => "530 Not logged in.\r\n",
        };
        self.say(reply)?;
        Ok(false)
    }

    pub fn local(&self, ftp: &str) -> Result<PathBuf, Errno> {
        store::local(&self.srv.root, ftp)
    }

    /// As `local`, for commands that change something.
    pub fn local_for_change(&self, ftp: &str) -> Result<PathBuf, Errno> {
        if self
            .srv
            .cfg(|c| c.denied.iter().any(|d| store::is_below(ftp, d)))
        {
            return Err(store::EACCES);
        }
        self.local(ftp)
    }

    /// The offset that STOR or RETR must use, given what REST said.
    pub fn offset(&self, rest: i64, stor: bool) -> i64 {
        match self.srv.cfg(|c| c.rest) {
            RestMode::IgnoredByStor if stor => 0,
            RestMode::IgnoredByRetr if !stor => 0,
            _ => rest,
        }
    }

    /// Open a file for STOR or APPE.
    pub fn open_for_write(&self, path: &Path, truncate: bool, append: bool) -> Result<File, Errno> {
        if path.is_dir() {
            return Err(store::EISDIR);
        }
        let new = !path.exists();
        let mut o = File::options();
        o.read(true).create(true).truncate(truncate);
        // Rust allows "append" only without "truncate" and "write".
        if append {
            o.append(true)
        } else {
            o.write(true)
        };
        let f = o.open(path)?;
        if new && self.srv.cfg(|c| c.sparse_files) {
            store::make_sparse(path)?;
        }
        Ok(f)
    }

    /// Send the answer to SIZE.
    pub fn say_size(&mut self, path: &Path, real: u64) -> Res {
        let shown = match self.size_fault.take() {
            Some(Action::SizeFixed(n)) => n,
            Some(Action::SizeOffset(d)) => real.saturating_add_signed(d),
            _ => real,
        };
        self.damage(&Trigger::SizeReported, path);
        self.say(&format!("213 {shown}\r\n"))
    }

    fn damage(&self, t: &Trigger, path: &Path) {
        for a in self.srv.fire(t) {
            let _ = match a {
                Action::LoseTail(n) => store::damage_tail(path, n, false),
                Action::ZeroTail(n) => store::damage_tail(path, n, true),
                _ => Ok(()),
            };
        }
    }

    /// Enter passive mode and give the text between the brackets of the 227 reply.
    pub fn listen_passive(&mut self) -> Result<String, Errno> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        l.set_nonblocking(true)?;
        let port = l.local_addr()?.port();
        self.passive = Some(l);
        let [a, b, c, d] = self.srv.cfg(|c| c.pasv_address).unwrap_or([127, 0, 0, 1]);
        Ok(format!("{a},{b},{c},{d},{},{}", port >> 8, port & 255))
    }

    /// The address in a PORT command.
    pub fn parse_port(arg: &str) -> Option<SocketAddr> {
        let v: Vec<u8> = arg
            .split(',')
            .map(|x| x.trim().parse())
            .collect::<Result<_, _>>()
            .ok()?;
        let [a, b, c, d, hi, lo] = v[..] else {
            return None;
        };
        Some(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(a, b, c, d)),
            u16::from_be_bytes([hi, lo]),
        ))
    }

    /// Open the data connection. Waits for the client for ever, as both real servers do.
    pub fn open_data(&mut self) -> Result<Result<(), Errno>, Gone> {
        let stream = if let Some(to) = self.active {
            // Never leave this PC, whatever the client asks for.
            if to.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
                return Ok(Err(store::EACCES));
            }
            match TcpStream::connect_timeout(&to, Duration::from_secs(5)) {
                Ok(s) => s,
                Err(_) => return Ok(Err(Errno("Connection refused"))),
            }
        } else {
            let Some(l) = &self.passive else {
                return Ok(Err(store::EBADF));
            };
            loop {
                self.check_alive()?;
                match l.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => return Ok(Err(e.into())),
                }
            }
        };
        if stream.set_nonblocking(true).is_err() {
            return Ok(Err(store::EIO));
        }
        let stream = Arc::new(stream);
        if !self.srv.register(self.id, self.generation, &stream) {
            return Err(Gone);
        }
        self.data = Some(stream);
        lock(&self.srv.counters).data_connections += 1;
        Ok(Ok(()))
    }

    /// Close the data connection (not the passive socket).
    pub fn close_data(&mut self) {
        if let Some(d) = self.data.take() {
            // The list holds the other reference; the socket closes when both are gone.
            self.srv.unregister(self.id, &d);
        }
    }

    pub fn send_data(&mut self, bytes: &[u8]) -> Result<(), Errno> {
        let Some(d) = &self.data else {
            return Err(store::EBADF);
        };
        match self.write_all(d, bytes) {
            Ok(r) => Ok(r?),
            // The server was killed; the caller finds out by itself.
            Err(Gone) => Err(ECONNRESET),
        }
    }

    /// Faults inside a transfer. Ok(Some): the data connection is broken now.
    fn transfer_faults(&mut self, t: &Trigger) -> Result<Option<Errno>, Gone> {
        let mut broken = None;
        for a in self.srv.fire(t) {
            match a {
                Action::DropData => broken = Some(ECONNRESET),
                Action::DropConnection => {
                    self.mute = true;
                    self.cut = true;
                    broken = Some(ECONNRESET);
                }
                Action::DropControl => {
                    let _ = self.ctrl.shutdown(Shutdown::Both);
                }
                Action::Stall(d) => self.stall(d)?,
                Action::Mute => self.mute = true,
                Action::Restart(d) => {
                    self.srv.request_restart(d);
                    return Err(Gone);
                }
                _ => {}
            }
        }
        Ok(broken)
    }

    /// True if a fault wants the connection closed after the command.
    pub fn is_cut(&self) -> bool {
        self.cut
    }

    /// Receive an upload into `file`, from its current position on (or at its end, with `append`).
    /// `size` is the size of the server's buffer. The result has the number of bytes of all
    /// buffers that were written completely; a part of one more may be in the file.
    /// Err(Gone): the server was killed. The file then stays as it is.
    pub fn receive(
        &mut self,
        path: &str,
        file: &mut File,
        size: usize,
        append: bool,
    ) -> Result<(u64, End), Gone> {
        let len = |f: &File| f.metadata().map(|m| m.len()).unwrap_or(0);
        let start = if append {
            len(file)
        } else {
            file.stream_position().unwrap_or(0)
        };
        let index = {
            let mut c = lock(&self.srv.counters);
            c.uploads.push(Upload {
                path: path.into(),
                start,
                received: 0,
                end: UploadEnd::Running,
            });
            c.uploads.len() - 1
        };
        let mut got = 0;
        let r = self.receive_loop(file, size, append, start, index, &mut got);
        let end = match &r {
            Ok(End::Eof) => UploadEnd::Complete,
            Ok(End::Net(_)) => UploadEnd::Broken,
            Ok(End::Disk(_)) => UploadEnd::DiskError,
            Err(Gone) => UploadEnd::Killed,
        };
        if let Some(u) = lock(&self.srv.counters).uploads.get_mut(index) {
            u.end = end;
        }
        r.map(|e| (got, e))
    }

    fn receive_loop(
        &mut self,
        file: &mut File,
        size: usize,
        append: bool,
        start: u64,
        index: usize,
        got: &mut u64,
    ) -> Result<End, Gone> {
        let mut buf = vec![0; size];
        let mut checked = None;
        let mut pace = Pace::new();
        loop {
            self.check_alive()?;
            // Stop exactly at each byte count that has a fault.
            if self.srv.next_stop(true, checked) == Some(*got)
                && let Some(e) = self.transfer_faults(&Trigger::UploadBytes(*got))?
            {
                return Ok(End::Net(e));
            }
            checked = Some(*got);
            let mut want = size;
            if let Some(n) = self.srv.next_stop(true, checked) {
                want = want.min((n - *got).min(size as u64) as usize);
            }
            let rate = self.srv.cfg(|c| c.throttle);
            want = pace.limit(want, rate);
            let Some(d) = self.data.clone() else {
                return Ok(End::Net(store::EBADF));
            };
            let n = match self.read(&d, &mut buf[..want], None)? {
                Ok(0) => {
                    // A kill closes the socket in the same way.
                    self.check_alive()?;
                    return Ok(End::Eof);
                }
                Ok(n) => n,
                Err(e) => {
                    self.check_alive()?;
                    return Ok(End::Net(e.into()));
                }
            };
            // A killed server does not get to write what it was given just now.
            self.check_alive()?;
            {
                let mut c = lock(&self.srv.counters);
                c.bytes_received += n as u64;
                if let Some(u) = c.uploads.get_mut(index) {
                    u.received += n as u64;
                }
            }
            let at = match append {
                true => file.metadata().map(|m| m.len()).unwrap_or(0),
                false => start + *got,
            };
            let room = self
                .srv
                .cfg(|c| c.disk_full_at)
                .map_or(n as u64, |full| full.saturating_sub(at));
            let part = room.min(n as u64) as usize;
            let is_sparse = !append && self.srv.cfg(|c| c.sparse_files);
            if let Err(e) = store::write_at_end(file, at, &buf[..part], is_sparse) {
                return Ok(End::Disk(e.into()));
            }
            if part < n {
                return Ok(End::Disk(ENOSPC));
            }
            *got += n as u64;
            pace.done(n, rate, || self.check_alive())?;
        }
    }

    /// Damage that a fault wants after a broken upload.
    pub fn upload_aborted(&mut self, path: &Path) {
        self.damage(&Trigger::UploadAborted, path);
    }

    /// Send up to `limit` bytes of `from`; fewer only if `from` ends first (see the result).
    pub fn transmit(&mut self, from: &mut dyn Read, limit: u64) -> Result<(u64, End), Gone> {
        let mut buf = vec![0; 64 << 10];
        let mut sent = 0;
        let mut checked = None;
        let mut pace = Pace::new();
        loop {
            self.check_alive()?;
            if self.srv.next_stop(false, checked) == Some(sent)
                && let Some(e) = self.transfer_faults(&Trigger::DownloadBytes(sent))?
            {
                return Ok((sent, End::Net(e)));
            }
            checked = Some(sent);
            let mut want = (limit - sent).min(buf.len() as u64);
            if let Some(n) = self.srv.next_stop(false, checked) {
                want = want.min(n - sent);
            }
            let rate = self.srv.cfg(|c| c.throttle);
            let want = pace.limit(want as usize, rate);
            let n = match from.read(&mut buf[..want]) {
                Ok(0) => return Ok((sent, End::Eof)),
                Ok(n) => n,
                Err(e) => return Ok((sent, End::Disk(e.into()))),
            };
            if let Err(e) = self.send_data(&buf[..n]) {
                self.check_alive()?;
                return Ok((sent, End::Net(e)));
            }
            sent += n as u64;
            lock(&self.srv.counters).bytes_sent += n as u64;
            pace.done(n, rate, || self.check_alive())?;
        }
    }
}

fn is_wait(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

/// Pauses that start short, so that a busy transfer stays fast.
struct Wait {
    start: Instant,
    turns: u32,
}

impl Wait {
    fn new() -> Wait {
        Wait {
            start: Instant::now(),
            turns: 0,
        }
    }
    fn pause(&mut self) {
        self.turns += 1;
        if self.turns < 50 {
            thread::yield_now()
        } else {
            thread::sleep(Duration::from_millis(1))
        }
    }
}

/// Holds a transfer to a number of bytes per second.
struct Pace {
    start: Instant,
    bytes: u64,
}

impl Pace {
    fn new() -> Pace {
        Pace {
            start: Instant::now(),
            bytes: 0,
        }
    }

    /// Small enough pieces to be smooth.
    fn limit(&self, want: usize, rate: Option<u64>) -> usize {
        rate.map_or(want, |r| want.min((r / 50).max(1) as usize))
    }

    fn done(&mut self, n: usize, rate: Option<u64>, alive: impl Fn() -> Res) -> Res {
        let Some(rate) = rate else {
            *self = Pace::new();
            return Ok(());
        };
        self.bytes += n as u64;
        let due = Duration::from_secs_f64(self.bytes as f64 / rate.max(1) as f64);
        while self.start.elapsed() < due {
            alive()?;
            thread::sleep((due - self.start.elapsed().min(due)).min(Duration::from_millis(20)));
        }
        Ok(())
    }
}

/// Put a file at an offset for STOR; a negative one is refused by the system.
pub fn seek(file: &mut File, offset: i64) -> Result<(), Errno> {
    let to = u64::try_from(offset).map_err(|_| store::EINVAL)?;
    file.seek(SeekFrom::Start(to))?;
    Ok(())
}
