//! A pretend server to send files to, for tests. Built only with the feature `fakes`.
//!
//! It is in memory and opens no connection. What can go wrong is what a test says, and it does then
//! what the servers of a PS5 do: bytes that arrived stay, and an old writer cuts the file later.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use bytes::Bytes;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::remote::{
    EntryKind, Greeting, Listing, RemoteEntry, RemotePath, ServerAddress, ServerLogin,
    ServerSoftware,
};
use multi_streams_types::upload::DataPorts;

use crate::remote::{
    RemoteFile, RemoteFolder, RemoteInfo, RemoteSession, Remotes, Removable, Renamed, Source,
    WriteMode, WriterState, Written,
};
use crate::session::{SessionError, Sink};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How a pretend server goes wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// Nobody gets in, for this reason. Until it is taken back.
    Closed(SessionError),
    /// The connection breaks once a write has brought this many more bytes. Once.
    BreaksAfter {
        bytes: u64,
        /// The server doesn't notice, and has the file open still. See [`FakeServer::old_writer_ends`].
        unnoticed: bool,
    },
    /// The last of these bytes are lost when the next write breaks, though the server had them. Once.
    LosesTail(u64),
    /// No renaming, for this reason. Until it is taken back.
    NoRename(Error),
    /// Nobody may read. Until it is taken back.
    NoReading,
}

/// A server on which nothing is real. Clones are the same one.
#[derive(Clone)]
pub struct FakeServer(Arc<Mutex<State>>);

struct State {
    entries: BTreeMap<RemotePath, Entry>,
    faults: Vec<Fault>,
    password: Option<ServerLogin>,
    login: ServerLogin,
    greeting: Greeting,
    said: Vec<String>,
    /// Files an old connection has open, and where it had got to.
    old_writers: Vec<(RemotePath, u64)>,
}

enum Entry {
    Folder,
    File(Vec<u8>),
}

impl Default for FakeServer {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(State {
            entries: BTreeMap::from([(RemotePath::ROOT, Entry::Folder)]),
            faults: Vec::new(),
            password: None,
            login: ServerLogin {
                address: ServerAddress::ftp("127.0.0.1", 2121),
                password: None,
            },
            greeting: Greeting {
                software: ServerSoftware::Ftpsrv,
                version: Some("v0.23".into()),
                pid: Some(81),
            },
            said: Vec::new(),
            old_writers: Vec::new(),
        })))
    }
}

impl FakeServer {
    pub fn fault(&self, fault: Fault) {
        lock(&self.0).faults.push(fault);
    }

    /// Everything works again.
    pub fn heal(&self) {
        lock(&self.0).faults.clear();
    }

    pub fn is_software(&self, software: ServerSoftware) {
        lock(&self.0).greeting.software = software;
    }

    /// From now on only this login gets in.
    pub fn wants(&self, login: ServerLogin) {
        lock(&self.0).password = Some(login);
    }

    /// Puts a file there, with its folders.
    pub fn put(&self, path: &RemotePath, data: impl Into<Vec<u8>>) {
        let mut state = lock(&self.0);
        let mut above = path.parent();
        while let Some(folder) = above {
            above = folder.parent();
            state.entries.entry(folder).or_insert(Entry::Folder);
        }
        state.entries.insert(path.clone(), Entry::File(data.into()));
    }

    pub fn file(&self, path: &RemotePath) -> Option<Vec<u8>> {
        match lock(&self.0).entries.get(path) {
            Some(Entry::File(data)) => Some(data.clone()),
            _ => None,
        }
    }

    /// The paths of all files, in order.
    pub fn files(&self) -> Vec<String> {
        let state = lock(&self.0);
        let files = state.entries.iter();
        let files = files.filter(|(_, entry)| matches!(entry, Entry::File(_)));
        files.map(|(path, _)| path.to_string()).collect()
    }

    /// Writes a part of a file, as a server does that gets one. It is there from then on.
    pub fn write_at(&self, path: &RemotePath, offset: u64, data: &[u8]) {
        let mut state = lock(&self.0);
        let entry = state.entries.entry(path.clone());
        if let Entry::File(file) = entry.or_insert_with(|| Entry::File(Vec::new())) {
            let (at, end) = (offset as usize, offset as usize + data.len());
            file.resize(file.len().max(end), 0);
            file[at..end].copy_from_slice(data);
        }
    }

    /// Takes a file away, and gives what was in it.
    pub fn take(&self, path: &RemotePath) -> Option<Vec<u8>> {
        let mut state = lock(&self.0);
        match state.entries.remove(path)? {
            Entry::File(data) => Some(data),
            Entry::Folder => {
                state.entries.insert(path.clone(), Entry::Folder);
                None
            }
        }
    }

    /// Whether anything has that name.
    pub fn has(&self, path: &RemotePath) -> bool {
        lock(&self.0).entries.contains_key(path)
    }

    /// The old connections end at last, and each cuts its file to where it had got to, as ftpsrv's
    /// do. The file keeps its later name.
    pub fn old_writer_ends(&self) {
        let mut state = lock(&self.0);
        for (path, up_to) in std::mem::take(&mut state.old_writers) {
            if let Some(Entry::File(data)) = state.entries.get_mut(&path) {
                data.truncate(up_to as usize);
            }
        }
    }

    /// Started again: another pid, and nobody has a file open any more.
    pub fn restart(&self) {
        let mut state = lock(&self.0);
        state.greeting.pid = state.greeting.pid.map(|pid| pid + 1);
        state.old_writers.clear();
    }

    /// What changed something, since the last time: "create /a", "go on /a at 5", "start again /a",
    /// "make /a", "rename /a to /b", "remove /a".
    pub fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.0).said)
    }
}

impl Remotes for FakeServer {
    fn open<'a>(
        &'a self,
        _network: &'a NetworkId,
        _deadline: Instant,
    ) -> BoxFuture<'a, Result<Box<dyn RemoteSession>, SessionError>> {
        let opened = {
            let state = lock(&self.0);
            let closed = state.faults.iter().find_map(|fault| match fault {
                Fault::Closed(error) => Some(error.clone()),
                _ => None,
            });
            let is_in = state
                .password
                .as_ref()
                .is_none_or(|own| *own == state.login);
            match closed {
                Some(error) => Err(error),
                None if !is_in => {
                    let error = Error::login_refused(&state.login.address.host);
                    Err(SessionError::Login(error))
                }
                None => Ok(state.greeting.clone()),
            }
        };
        let session = opened.map(|greeting| {
            let session = FakeSession {
                server: self.clone(),
                greeting,
                writer: WriterState::Gone,
                is_broken: false,
            };
            Box::new(session) as Box<dyn RemoteSession>
        });
        Box::pin(std::future::ready(session))
    }

    fn use_login(&self, login: ServerLogin) {
        lock(&self.0).login = login;
    }
}

struct FakeSession {
    server: FakeServer,
    greeting: Greeting,
    writer: WriterState,
    is_broken: bool,
}

fn broken() -> SessionError {
    let text = "The pretend connection broke";
    SessionError::Connection(Error::new(ErrorKind::ConnectionInterrupted, text))
}

fn refused(kind: ErrorKind, text: &str) -> SessionError {
    SessionError::Final(Error::new(kind, text))
}

fn info(entry: &Entry) -> RemoteInfo {
    RemoteInfo {
        size: match entry {
            Entry::Folder => 0,
            Entry::File(data) => data.len() as u64,
        },
        is_folder: matches!(entry, Entry::Folder),
        modified: None,
    }
}

impl FakeSession {
    fn state(&self) -> Result<MutexGuard<'_, State>, SessionError> {
        match self.is_broken {
            true => Err(broken()),
            false => Ok(lock(&self.server.0)),
        }
    }

    /// Opens the file, and says where the first byte goes.
    fn begin(&self, path: &RemotePath, how: WriteMode) -> Result<u64, SessionError> {
        let mut state = self.state()?;
        let parent = path.parent().and_then(|folder| state.entries.get(&folder));
        if !matches!(parent, Some(Entry::Folder)) {
            return Err(refused(ErrorKind::RemoteNotFound, "No such folder"));
        }
        let size = match state.entries.get(path) {
            Some(Entry::Folder) => return Err(refused(ErrorKind::RemoteDenied, "A folder")),
            Some(Entry::File(data)) => Some(data.len() as u64),
            None => None,
        };
        match (how, size) {
            // The real ones would empty it. A loop that lets it come to that has a mistake.
            (WriteMode::Create, Some(_)) => {
                return Err(refused(ErrorKind::RemoteExists, "It is there already"));
            }
            (WriteMode::Create, None) => state.said.push(format!("create {path}")),
            (WriteMode::StartAgain, _) => state.said.push(format!("start again {path}")),
            (WriteMode::GoOn { from }, Some(size)) if from > 0 && from <= size => {
                state.said.push(format!("go on {path} at {from}"));
                return Ok(from);
            }
            (WriteMode::GoOn { .. }, _) => {
                return Err(refused(ErrorKind::CannotResume, "Not from there"));
            }
        }
        let empty = Entry::File(Vec::new());
        state.entries.insert(path.clone(), empty);
        Ok(0)
    }

    /// Bytes arrive. How many the server takes before the connection breaks, if it does.
    fn arrive(&mut self, path: &RemotePath, at: u64, left: &mut Option<u64>, data: &[u8]) -> usize {
        let taken = left.map_or(data.len(), |left| data.len().min(left as usize));
        if let Some(left) = left {
            *left -= taken as u64;
        }
        if let Some(Entry::File(file)) = lock(&self.server.0).entries.get_mut(path) {
            let (at, end) = (at as usize, at as usize + taken);
            file.resize(file.len().max(end), 0);
            file[at..end].copy_from_slice(&data[..taken]);
        }
        taken
    }

    fn break_off(&mut self, path: &RemotePath, up_to: u64, unnoticed: bool) {
        self.is_broken = true;
        let mut state = lock(&self.server.0);
        let lost = state
            .faults
            .iter()
            .position(|f| matches!(f, Fault::LosesTail(_)));
        let lost = match lost.map(|at| state.faults.remove(at)) {
            Some(Fault::LosesTail(bytes)) => bytes,
            _ => 0,
        };
        if unnoticed {
            state.old_writers.push((path.clone(), up_to));
        }
        if let Some(Entry::File(file)) = state.entries.get_mut(path) {
            // What notices the break cuts the file to its own end at once.
            let end = if unnoticed { file.len() as u64 } else { up_to };
            file.truncate(end.saturating_sub(lost) as usize);
        }
        drop(state);
        self.writer = match unnoticed {
            true => WriterState::MayBeOpen(DataPorts {
                local: 50_000,
                remote: 49_000,
            }),
            false => WriterState::Gone,
        };
    }
}

impl RemoteFile for FakeSession {
    fn greeting(&self) -> &Greeting {
        &self.greeting
    }

    fn can_go_on_at(&self, wanted: u64, size: u64) -> Option<u64> {
        Some(wanted.min(size))
    }

    fn stat<'a>(
        &'a mut self,
        path: &'a RemotePath,
    ) -> BoxFuture<'a, Result<Option<RemoteInfo>, SessionError>> {
        let found = self.state().map(|state| state.entries.get(path).map(info));
        Box::pin(std::future::ready(found))
    }

    fn write<'a>(
        &'a mut self,
        path: &'a RemotePath,
        how: WriteMode,
        data: &'a mut dyn Source,
    ) -> BoxFuture<'a, Result<Written, SessionError>> {
        Box::pin(async move {
            let mut at = self.begin(path, how)?;
            let (mut left, mut unnoticed) = (None, false);
            {
                let mut state = lock(&self.server.0);
                let breaks = |fault: &Fault| matches!(fault, Fault::BreaksAfter { .. });
                if let Some(next) = state.faults.iter().position(breaks)
                    && let Fault::BreaksAfter {
                        bytes,
                        unnoticed: quietly,
                    } = state.faults.remove(next)
                {
                    (left, unnoticed) = (Some(bytes), quietly);
                }
            }
            while let Some(bytes) = data.next().await? {
                let taken = self.arrive(path, at, &mut left, &bytes);
                // The socket takes them all, whatever arrives.
                data.sent(bytes.len() as u64);
                at += taken as u64;
                if left == Some(0) {
                    self.break_off(path, at, unnoticed);
                    return Err(broken());
                }
            }
            // Its own end is the file's end.
            if let Some(Entry::File(file)) = lock(&self.server.0).entries.get_mut(path) {
                file.truncate(at as usize);
            }
            self.writer = WriterState::Gone;
            Ok(Written {
                up_to: at,
                confirmed: true,
            })
        })
    }

    fn settle(&mut self, _deadline: Instant) -> BoxFuture<'_, WriterState> {
        Box::pin(std::future::ready(self.writer))
    }

    fn read_back<'a>(
        &'a mut self,
        path: &'a RemotePath,
        range: Range<u64>,
        to: &'a mut dyn Sink,
    ) -> BoxFuture<'a, Result<(), SessionError>> {
        Box::pin(async move {
            let data = {
                let state = self.state()?;
                if state.faults.contains(&Fault::NoReading) {
                    return Err(refused(ErrorKind::RemoteDenied, "Nobody may read"));
                }
                let Some(Entry::File(data)) = state.entries.get(path) else {
                    return Err(refused(ErrorKind::RemoteNotFound, "No such file"));
                };
                let range = range.start as usize..range.end as usize;
                let part = data.get(range).map(Bytes::copy_from_slice);
                part.ok_or_else(|| {
                    SessionError::WrongAnswer(Error::other("The file ends before that"))
                })?
            };
            for at in (0..data.len()).step_by(READ) {
                to.take(data.slice(at..data.len().min(at + READ))).await?;
            }
            Ok(())
        })
    }

    fn rename<'a>(
        &'a mut self,
        from: &'a RemotePath,
        to: &'a RemotePath,
        replace: bool,
    ) -> BoxFuture<'a, Result<Renamed, SessionError>> {
        let rename = || {
            let mut state = self.state()?;
            let no = state.faults.iter().find_map(|fault| match fault {
                Fault::NoRename(error) => Some(error.clone()),
                _ => None,
            });
            if let Some(error) = no {
                return Ok(Renamed::Refused(error));
            }
            if let Some(there) = state.entries.get(to).map(info)
                && (!replace || there.is_folder)
            {
                return Ok(Renamed::Taken(there));
            }
            let Some(entry) = state.entries.remove(from) else {
                return Err(refused(ErrorKind::RemoteNotFound, "No such file"));
            };
            state.entries.insert(to.clone(), entry);
            // An open file is open whatever it is called.
            for (path, _) in &mut state.old_writers {
                if path == from {
                    *path = to.clone();
                }
            }
            state.said.push(format!("rename {from} to {to}"));
            Ok(Renamed::Done)
        };
        let renamed = rename();
        Box::pin(std::future::ready(renamed))
    }

    fn remove<'a>(&'a mut self, what: &'a Removable) -> BoxFuture<'a, Result<(), SessionError>> {
        let remove = || {
            let Some(path) = what.path() else {
                return Err(refused(ErrorKind::Other, "That isn’t a file of ours"));
            };
            let mut state = self.state()?;
            match state.entries.get(path) {
                Some(Entry::File(_)) => {
                    state.entries.remove(path);
                    state.said.push(format!("remove {path}"));
                    Ok(())
                }
                _ => Err(refused(ErrorKind::RemoteNotFound, "No such file")),
            }
        };
        let removed = remove();
        Box::pin(std::future::ready(removed))
    }
}

/// How much is handed on at a time when reading back.
const READ: usize = 64 << 10;

impl RemoteFolder for FakeSession {
    fn list<'a>(
        &'a mut self,
        folder: &'a RemotePath,
    ) -> BoxFuture<'a, Result<Listing, SessionError>> {
        let list = || {
            let state = self.state()?;
            if !matches!(state.entries.get(folder), Some(Entry::Folder)) {
                return Err(refused(ErrorKind::RemoteNotFound, "No such folder"));
            }
            let inside = state.entries.iter();
            let inside = inside.filter(|(path, _)| path.parent().as_ref() == Some(folder));
            let entries = inside.filter_map(|(path, entry)| {
                let info = info(entry);
                Some(RemoteEntry {
                    name: path.name()?.clone(),
                    kind: match info.is_folder {
                        true => EntryKind::Folder,
                        false => EntryKind::File,
                    },
                    size: (!info.is_folder).then_some(info.size),
                    modified: None,
                })
            });
            Ok(Listing {
                folder: folder.clone(),
                entries: entries.collect(),
                ..Listing::default()
            })
        };
        let listed = list();
        Box::pin(std::future::ready(listed))
    }

    fn make<'a>(&'a mut self, folder: &'a RemotePath) -> BoxFuture<'a, Result<(), SessionError>> {
        let make = || {
            let mut state = self.state()?;
            let parent = folder.parent().and_then(|above| state.entries.get(&above));
            let has_parent = matches!(parent, Some(Entry::Folder));
            match state.entries.get(folder) {
                Some(Entry::Folder) => Ok(()),
                Some(Entry::File(_)) => Err(refused(ErrorKind::RemoteExists, "A file")),
                None if !has_parent => Err(refused(ErrorKind::RemoteNotFound, "No parent")),
                None => {
                    state.entries.insert(folder.clone(), Entry::Folder);
                    state.said.push(format!("make {folder}"));
                    Ok(())
                }
            }
        };
        let made = make();
        Box::pin(std::future::ready(made))
    }
}

impl RemoteSession for FakeSession {
    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(std::future::ready(()))
    }
}

/// Bytes from memory, to write to a server.
#[derive(Debug, Clone)]
pub struct FakeSource {
    pub data: Bytes,
    pub at: u64,
    /// The most it gives at a time.
    pub step: usize,
    /// What was handed to the socket.
    pub sent: u64,
}

impl FakeSource {
    /// `data` from `at` on.
    pub fn new(data: impl Into<Bytes>, at: u64) -> Self {
        Self {
            data: data.into(),
            at,
            step: 64 << 10,
            sent: 0,
        }
    }
}

impl Source for FakeSource {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, SessionError>> {
        let start = self.data.len().min(self.at as usize);
        let next = self
            .data
            .slice(start..self.data.len().min(start + self.step));
        self.at += next.len() as u64;
        let next = Some(next).filter(|next| !next.is_empty());
        Box::pin(std::future::ready(Ok(next)))
    }

    fn sent(&mut self, bytes: u64) {
        self.sent += bytes;
    }
}

/// Keeps what is read back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FakeSink(pub Vec<u8>);

impl Sink for FakeSink {
    fn take(&mut self, bytes: Bytes) -> BoxFuture<'_, Result<(), SessionError>> {
        self.0.extend_from_slice(&bytes);
        Box::pin(std::future::ready(Ok(())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::state::Secret;

    fn path(path: &str) -> RemotePath {
        RemotePath::parse(path).unwrap()
    }

    async fn open(server: &FakeServer) -> Result<Box<dyn RemoteSession>, SessionError> {
        server.open(&"Wi-Fi".into(), Instant::now()).await
    }

    fn data(size: usize) -> Vec<u8> {
        (0..size).map(|at| (at % 251) as u8).collect()
    }

    const PART: &str = "/.a.abcd1234.multi-part";

    #[tokio::test]
    async fn a_file_is_sent_broken_off_gone_on_with_and_named() {
        let server = FakeServer::default();
        server.fault(Fault::LosesTail(5));
        server.fault(Fault::BreaksAfter {
            bytes: 100_000,
            unnoticed: false,
        });
        let (all, part) = (data(200_000), path(PART));
        let mut session = open(&server).await.unwrap();
        let mut source = FakeSource::new(all.clone(), 0);
        let sent = session.write(&part, WriteMode::Create, &mut source).await;
        assert!(matches!(sent, Err(SessionError::Connection(_))));
        assert!(source.sent >= 100_000);
        assert!(session.stat(&part).await.is_err());
        assert_eq!(session.settle(Instant::now()).await, WriterState::Gone);

        let mut session = open(&server).await.unwrap();
        let size = session.stat(&part).await.unwrap().unwrap().size;
        assert_eq!(size, 99_995);
        let mut back = FakeSink::default();
        session.read_back(&part, 0..size, &mut back).await.unwrap();
        assert!(back.0 == all[..size as usize]);
        let mut source = FakeSource::new(all.clone(), size);
        let how = WriteMode::GoOn { from: size };
        let written = session.write(&part, how, &mut source).await.unwrap();
        assert_eq!(written.up_to, 200_000);
        let named = session.rename(&part, &path("/a"), false).await;
        assert_eq!(named, Ok(Renamed::Done));
        assert!(server.file(&path("/a")).unwrap() == all);
        assert_eq!(server.files(), ["/a"]);
        assert_eq!(
            server.take_calls(),
            [
                format!("create {PART}"),
                format!("go on {PART} at 99995"),
                format!("rename {PART} to /a"),
            ]
        );
    }

    #[tokio::test]
    async fn an_old_writer_cuts_the_file_later_unless_the_server_restarts() {
        for restarts in [false, true] {
            let server = FakeServer::default();
            server.fault(Fault::BreaksAfter {
                bytes: 10,
                unnoticed: true,
            });
            let mut session = open(&server).await.unwrap();
            let part = path(PART);
            let mut source = FakeSource::new(data(50), 0);
            let sent = session.write(&part, WriteMode::Create, &mut source).await;
            assert!(sent.is_err());
            let writer = session.settle(Instant::now()).await;
            assert!(matches!(writer, WriterState::MayBeOpen(_)));
            let mut session = open(&server).await.unwrap();
            let how = WriteMode::GoOn { from: 10 };
            let mut source = FakeSource::new(data(50), 10);
            session.write(&part, how, &mut source).await.unwrap();
            session.rename(&part, &path("/a"), false).await.unwrap();
            if restarts {
                server.restart();
            }
            server.old_writer_ends();
            let size = server.file(&path("/a")).unwrap().len();
            assert_eq!(size, if restarts { 50 } else { 10 });
        }
    }

    #[tokio::test]
    async fn nothing_is_replaced_emptied_or_deleted_by_mistake() {
        let server = FakeServer::default();
        for file in ["/a", PART, "/dir/x"] {
            server.put(&path(file), "old");
        }
        let mut session = open(&server).await.unwrap();
        let mut source = FakeSource::new("new", 0);
        for how in [
            WriteMode::Create,
            WriteMode::GoOn { from: 0 },
            WriteMode::GoOn { from: 4 },
        ] {
            let sent = session.write(&path("/a"), how, &mut source).await;
            assert!(matches!(sent, Err(SessionError::Final(_))), "{how:?}");
        }
        let renamed = session.rename(&path(PART), &path("/a"), false).await;
        assert!(matches!(renamed, Ok(Renamed::Taken(there)) if there.size == 3));
        let renamed = session.rename(&path(PART), &path("/dir"), true).await;
        assert!(matches!(renamed, Ok(Renamed::Taken(there)) if there.is_folder));
        let mistaken = Removable::Partial(path("/a"));
        assert!(session.remove(&mistaken).await.is_err());
        assert_eq!(server.files(), [PART, "/a", "/dir/x"]);
        assert!(server.take_calls().is_empty());

        session
            .remove(&Removable::Partial(path(PART)))
            .await
            .unwrap();
        assert_eq!(server.files(), ["/a", "/dir/x"]);
    }

    #[tokio::test]
    async fn folders_logins_and_refusals() {
        let server = FakeServer::default();
        let mut session = open(&server).await.unwrap();
        assert!(session.make(&path("/b/c")).await.is_err());
        for _ in 0..2 {
            session.make(&path("/b")).await.unwrap();
        }
        server.put(&path("/b/f"), "123");
        assert!(session.make(&path("/b/f")).await.is_err());
        let listing = session.list(&RemotePath::ROOT).await.unwrap();
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].kind, EntryKind::Folder);
        let listing = session.list(&path("/b")).await.unwrap();
        assert_eq!(listing.entries[0].size, Some(3));
        server.fault(Fault::NoReading);
        let mut back = FakeSink::default();
        let read = session.read_back(&path("/b/f"), 0..3, &mut back).await;
        assert!(matches!(read, Err(SessionError::Final(_))));
        server.heal();

        let mut login = ServerLogin {
            address: ServerAddress::ftp("127.0.0.1", 2121),
            password: Some(Secret::new("right")),
        };
        server.wants(login.clone());
        assert!(matches!(open(&server).await, Err(SessionError::Login(_))));
        server.use_login(login.clone());
        assert!(open(&server).await.is_ok());
        login.password = None;
        server.use_login(login);
        assert!(open(&server).await.is_err());
    }
}
