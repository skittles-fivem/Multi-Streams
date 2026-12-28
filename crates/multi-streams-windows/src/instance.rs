//! One copy of the app for each user and data folder.
//!
//! The first copy makes a named pipe, which Windows allows only once, and keeps it: that is the
//! lock, and also the way for later copies to hand over their arguments. It goes with the process,
//! however that ends. A lock beside it would only add moments when there is one without the other.

use std::fs;
use std::io;
use std::path::{self, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use multi_streams_types::error::Error;
use multi_streams_types::shell::ShellEvent;

use crate::sys::Signal;
use crate::sys::pipe::{self, Pipe};
use crate::{AppIdentity, OnShellEvent, tell};

/// How long the other copy may take before it counts as stuck.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long one visitor may keep the others waiting.
const VISIT: Duration = Duration::from_secs(3);
/// Begins every message, and changes with its form.
const MAGIC: [u8; 4] = *b"PXR1";
const RECEIVED: u8 = 1;
/// A command line has at most 32,767 characters, so this is never reached by one.
const LARGEST: usize = 512 * 1024;

/// Being the only copy, for as long as it is held.
///
/// Drop it last when quitting: the next copy may start as soon as it is gone.
pub struct Instance {
    stop: Arc<Signal>,
    is_ending: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// What a start turned out to be.
pub enum Launch {
    First(Instance),
    /// Another copy runs. It has been given the arguments, and may come to the front: this one
    /// ends, with nothing changed.
    Second,
}

impl Instance {
    /// The first thing the app does. The names it uses are made from the identity, the user and the
    /// data folder, and only the same user can reach it.
    ///
    /// A later start comes as [`SecondLaunch`](multi_streams_types::shell::ShellEvent::SecondLaunch).
    /// `arguments` are without the program's own name.
    ///
    /// It is an error if another copy runs but doesn't answer within some seconds.
    pub fn claim(
        identity: &AppIdentity,
        data_folder: &Path,
        arguments: &[String],
        events: OnShellEvent,
    ) -> Result<Launch, Error> {
        Self::claim_within(PATIENCE, identity, data_folder, arguments, events)
    }

    fn claim_within(
        patience: Duration,
        identity: &AppIdentity,
        data_folder: &Path,
        arguments: &[String],
        events: OnShellEvent,
    ) -> Result<Launch, Error> {
        identity.check()?;
        let disk = |error: io::Error| Error::from_disk(&error);
        let user = pipe::user().map_err(disk)?;
        let name = pipe_name(identity, &user, data_folder).map_err(disk)?;
        let until = Instant::now() + patience;
        loop {
            match pipe::create(&name, &user) {
                Ok(pipe) => return Self::first(pipe, events).map(Launch::First).map_err(disk),
                Err(error) if is_taken(&error) => {}
                Err(error) => return Err(disk(error)),
            }
            match hand_over(&name, &user, arguments, until) {
                Ok(()) => return Ok(Launch::Second),
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                    return Err(disk(error));
                }
                // It may just have quit, which leaves the place to us.
                Err(_) if Instant::now() < until => thread::sleep(Duration::from_millis(20)),
                Err(error) => {
                    return Err(Error::other(format!(
                        "{} is already running, but isn’t responding ({error})",
                        identity.name
                    )));
                }
            }
        }
    }

    fn first(pipe: Pipe, events: OnShellEvent) -> io::Result<Self> {
        let stop = Arc::new(Signal::lasting()?);
        let is_ending = Arc::new(AtomicBool::new(false));
        let (stopped, ends) = (stop.clone(), is_ending.clone());
        let thread = thread::Builder::new()
            .name("multi-streams-instance".to_owned())
            .spawn(move || serve(&pipe, &stopped, &ends, &events))?;
        Ok(Self {
            stop,
            is_ending,
            thread: Some(thread),
        })
    }

    /// For when quitting begins. From then on later copies are given no answer, as nobody would act
    /// on what they hand over. They wait, and the first to find this one gone takes its place.
    pub fn stop_answering(&self) -> impl Fn() + 'static {
        let is_ending = self.is_ending.clone();
        move || is_ending.store(true, Ordering::SeqCst)
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.stop.set();
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

/// Every spelling of a folder has to lead to the same name, and to one that stays when the folder
/// is made later on.
fn pipe_name(identity: &AppIdentity, user: &str, data_folder: &Path) -> io::Result<String> {
    let folder = real_path(data_folder)?;
    // Windows takes capitals for the same in names. Two folders that differ only in them, which
    // can be set up, would share an instance: better than two copies on one folder.
    let folder = folder.to_string_lossy().to_lowercase();
    let hash = fnv(format!("{user}\n{folder}").as_bytes());
    Ok(format!(r"\\.\pipe\{}-{hash:032x}", identity.id))
}

fn real_path(folder: &Path) -> io::Result<PathBuf> {
    let whole = path::absolute(folder)?;
    let mut missing = Vec::new();
    let mut part = whole.as_path();
    loop {
        if let Ok(real) = fs::canonicalize(part) {
            return Ok(missing
                .iter()
                .rev()
                .fold(real, |path, name| path.join(name)));
        }
        let (Some(parent), Some(name)) = (part.parent(), part.file_name()) else {
            return Ok(whole);
        };
        missing.push(name.to_owned());
        part = parent;
    }
}

/// FNV-1a with 128 bits: the same in every version of the app, unlike the standard library's.
fn fnv(bytes: &[u8]) -> u128 {
    bytes
        .iter()
        .fold(0x6c62_272e_07bb_0142_62b8_2175_6295_c58d, |hash, byte| {
            (hash ^ u128::from(*byte)).wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b)
        })
}

fn serve(pipe: &Pipe, stop: &Signal, is_ending: &AtomicBool, events: &OnShellEvent) {
    loop {
        match pipe.accept(stop) {
            Ok(()) => {
                // Whoever says something else, or nothing, is only sent away.
                let _ = welcome(pipe, stop, is_ending, events);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return,
            // Such as a visitor who left before we looked. Never in a tight loop.
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
        pipe.end_visit();
    }
}

fn welcome(
    pipe: &Pipe,
    stop: &Signal,
    is_ending: &AtomicBool,
    events: &OnShellEvent,
) -> io::Result<()> {
    let until = Instant::now() + VISIT;
    let mut head = [0; 8];
    read_exact(pipe, &mut head, until, stop)?;
    let length = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
    if head[..4] != MAGIC || length > LARGEST {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; length];
    read_exact(pipe, &mut body, until, stop)?;
    let arguments = unpack(&body).ok_or(io::ErrorKind::InvalidData)?;
    if is_ending.load(Ordering::SeqCst) {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    tell(events, ShellEvent::SecondLaunch(arguments));
    pipe.write_all(&[RECEIVED], until, Some(stop))?;
    // Ending the visit would throw away what hasn't been read: wait for them to go.
    pipe.read(&mut [0], until, Some(stop)).map(drop)
}

fn read_exact(pipe: &Pipe, into: &mut [u8], until: Instant, stop: &Signal) -> io::Result<()> {
    let mut read = 0;
    while read < into.len() {
        match pipe.read(&mut into[read..], until, Some(stop))? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            more => read += more,
        }
    }
    Ok(())
}

fn hand_over(name: &str, user: &str, arguments: &[String], until: Instant) -> io::Result<()> {
    let message = pack(arguments).ok_or(io::ErrorKind::InvalidInput)?;
    let pipe = match pipe::open(name) {
        Err(error) if is_busy(&error) => {
            pipe::wait_until_free(name, until.saturating_duration_since(Instant::now()))?;
            pipe::open(name)?
        }
        other => other?,
    };
    // Another user may have made one of this name, to read what we were started with.
    if pipe.owner()? != user {
        return Err(io::Error::other("it belongs to another user"));
    }
    pipe.let_server_come_forward();
    pipe.write_all(&message, until, None)?;
    let mut answer = [0];
    if pipe.read(&mut answer, until, None)? == 1 && answer[0] == RECEIVED {
        return Ok(());
    }
    Err(io::ErrorKind::ConnectionAborted.into())
}

/// Whether a pipe can't be made because there is one: ERROR_PIPE_BUSY, or access denied if it lets
/// us do less than ours would.
fn is_taken(error: &io::Error) -> bool {
    is_busy(error) || error.kind() == io::ErrorKind::PermissionDenied
}

/// ERROR_PIPE_BUSY
fn is_busy(error: &io::Error) -> bool {
    error.raw_os_error() == Some(231)
}

/// The arguments as a message, or `None` when they are too much for one.
fn pack(arguments: &[String]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    for argument in arguments {
        body.extend(u32::try_from(argument.len()).ok()?.to_le_bytes());
        body.extend(argument.as_bytes());
    }
    if body.len() > LARGEST {
        return None;
    }
    let length = u32::try_from(body.len()).ok()?;
    Some([&MAGIC, length.to_le_bytes().as_slice(), &body].concat())
}

fn unpack(mut body: &[u8]) -> Option<Vec<String>> {
    let mut arguments = Vec::new();
    while !body.is_empty() {
        let (length, rest) = body.split_first_chunk()?;
        let (argument, rest) = rest.split_at_checked(u32::from_le_bytes(*length) as usize)?;
        arguments.push(String::from_utf8(argument.to_vec()).ok()?);
        body = rest;
    }
    Some(arguments)
}

#[cfg(test)]
mod tests;
