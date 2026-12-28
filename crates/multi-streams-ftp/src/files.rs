//! Writing, reading back, naming and deleting files (08, 11).

use std::ops::Range;
use std::time::{Duration, Instant};

use bytes::Bytes;
use multi_streams_net::Conn;
use multi_streams_transfer::remote::{
    RemoteFile, RemoteInfo, Removable, Renamed, Source, WriteMode, WriterState, Written,
};
use multi_streams_transfer::session::{SessionError, Sink};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::remote::{Greeting, RemotePath};
use multi_streams_types::upload::DataPorts;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use crate::command::Command;
use crate::control::Lost;
use crate::folders::Sure;
use crate::memory::{Reads, Unanswered};
use crate::refusal::{At, broken, crowded, forbids_resume, no, silent};
use crate::reply::Reply;
use crate::session::{FtpSession, Writer, within};
use crate::software::FITS_31_BITS;

/// The most the system takes to send before the server has it. Enough for a fast home network, and
/// little to send again after a failure.
const SEND_BUFFER: u32 = 1 << 20;
/// What a slow line carries in a second at the least, in bytes: for how long what is still in the
/// buffer may take.
const SLOW: u64 = 32 << 10;
const LONGEST_DRAIN: u64 = 300;
/// How much is read at a time.
const READ: usize = 256 << 10;
/// Fewer bytes than this are no program of the console.
const SMALLEST_PROGRAM: u64 = 64;

/// How a file is taken up again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoOn {
    /// `REST` and `STOR`: from exactly there.
    At(u64),
    /// `APPE`: from its end, wherever that is.
    AtEnd(u64),
}

/// How sending the bytes ended.
enum Sent {
    /// There were no more.
    All,
    /// The connection broke. The server may still say why.
    Broken,
    /// Nothing went out for too long.
    Stalled,
    /// The server gave its last word before it had everything.
    CutShort(Reply),
    /// The source failed.
    NoSource(SessionError),
}

impl FtpSession {
    fn cannot_resume(&self) -> SessionError {
        SessionError::Final(Error::cannot_resume(self.host()))
    }

    /// How to go on at `from` in a file of `size` bytes. `None` if this server can't.
    fn way_on(&self, from: u64, size: u64) -> Option<GoOn> {
        let traits = self.traits();
        if from == 0 || from > size || !traits.is_plain || self.server.refuses_resume() {
            return None;
        }
        let at_end = (from == size).then_some(GoOn::AtEnd(from));
        if traits.is_known() {
            return match traits.usable_offset(from) == from {
                true => Some(GoOn::At(from)),
                false => at_end,
            };
        }
        // What an unknown server does with REST and STOR has to be tried first: one that forgets the
        // offset leaves only the end of the file. APPE can't do that.
        let steps_back = self.server.steps_back() && !traits.is_pure_ftpd && from <= FITS_31_BITS;
        at_end.or(steps_back.then_some(GoOn::At(from)))
    }

    fn furthest(&self, wanted: u64, size: u64) -> Option<u64> {
        let wanted = wanted.min(size);
        if wanted == 0 {
            return Some(0);
        }
        let nearest = [
            wanted,
            self.traits().usable_offset(wanted),
            wanted.min(FITS_31_BITS),
        ];
        let mut nearest = nearest.into_iter();
        nearest.find(|at| self.way_on(*at, size).is_some())
    }

    // --- writing ---------------------------------------------------------------------------------

    async fn write_file(
        &mut self,
        path: &RemotePath,
        how: WriteMode,
        data: &mut dyn Source,
    ) -> Result<Written, SessionError> {
        self.check_path(path)?;
        let from = match how {
            // That would empty it.
            WriteMode::GoOn { from: 0 } => return Err(self.cannot_resume()),
            WriteMode::GoOn { from } => from,
            WriteMode::Create => {
                // STOR would empty it without a word. It was looked for a moment ago, but to ask again
                // costs little, and a file that is lost costs much.
                if self.look_for(path, Sure::Lately).await?.is_some() {
                    let text = format!("{path} is on {} already.", self.host());
                    return Err(no(ErrorKind::RemoteExists, text));
                }
                0
            }
            WriteMode::StartAgain => {
                self.empty(path).await?;
                0
            }
        };
        let way = match from {
            0 => None,
            _ => {
                let size = self.size_to_go_on(path).await?;
                Some(
                    self.way_on(from, size)
                        .ok_or_else(|| self.cannot_resume())?,
                )
            }
        };
        self.write_from(path, way, from, data).await
    }

    /// For the test of a server alone: at `from`, whatever is known of it.
    pub(crate) async fn write_at_any_rate(
        &mut self,
        path: &RemotePath,
        from: u64,
        data: &mut dyn Source,
    ) -> Result<Written, SessionError> {
        self.write_from(path, Some(GoOn::At(from)), from, data)
            .await
    }

    async fn size_to_go_on(&mut self, path: &RemotePath) -> Result<u64, SessionError> {
        match self.look(path).await? {
            Some(found) if !found.is_folder => self.size_of(&found),
            _ => Err(self.missing(path)),
        }
    }

    fn missing(&self, path: &RemotePath) -> SessionError {
        let text = format!("{path} isn’t on {}.", self.host());
        no(ErrorKind::RemoteNotFound, text)
    }

    /// Has nothing be left of a file. ftpsrv keeps what was in it until the new upload ends: if the
    /// console went off meanwhile, the old and the new would be joined.
    async fn empty(&mut self, path: &RemotePath) -> Result<(), SessionError> {
        if !self.traits().is_ftpsrv() {
            return Ok(());
        }
        let found = self.look(path).await?;
        if found.is_none_or(|found| found.size == Some(0) && !found.is_folder) {
            return Ok(());
        }
        self.write_from(path, None, 0, &mut Nothing).await?;
        // The answer to this also shows that the cut is over.
        match self.size_to_go_on(path).await? {
            0 => Ok(()),
            _ => Err(SessionError::WrongAnswer(Error::unexpected_reply(
                self.host(),
            ))),
        }
    }

    async fn write_from(
        &mut self,
        path: &RemotePath,
        way: Option<GoOn>,
        from: u64,
        data: &mut dyn Source,
    ) -> Result<Written, SessionError> {
        if matches!(way, Some(GoOn::AtEnd(_))) && self.line.rest_sent && !self.traits().is_known() {
            // One that remembers an old REST would write there.
            self.make_stale();
        }
        let (conn, ports) = self.open_data(Some(SEND_BUFFER)).await?;
        let mut appends = matches!(way, Some(GoOn::AtEnd(_)));
        if !appends {
            // The last thing before STOR, as etaHEN forgets it at any other command.
            if !self.restart_at(from).await? {
                // It knows no REST. The end of the file can still be reached.
                if from == 0 {
                    // Nothing was pending, then.
                } else if self.size_to_go_on(path).await? == from && self.traits().is_known() {
                    appends = true;
                } else {
                    return Err(self.does_not_know());
                }
            }
        }
        if appends && self.size_to_go_on(path).await? != from {
            // APPE would write wherever the end is now.
            return Err(broken(format!("{path} changed at the last moment")));
        }
        let command = match appends {
            true => Command::Appe(path),
            false => Command::Stor(path),
        };
        let writing = self.server.begin_write();
        self.line.asked_again = false;
        self.writer = Writer::Open {
            ports,
            is_finished: false,
            appends,
        };
        self.readable = None;
        self.puts(path);
        let begun = self.start(command).await;
        let reply = match begun {
            Ok(reply) => reply,
            Err(error) => {
                // It may have begun all the same.
                self.data = Some(conn);
                return Err(error);
            }
        };
        if !reply.is_first() {
            drop(conn);
            drop(writing);
            self.writer = Writer::LastWord(ports);
            return Err(match from {
                0 => self.refused(&reply, path, At::Command),
                _ => self.not_going_on(&reply, path),
            });
        }
        let written = self.send(conn, ports, path, from, data).await;
        if from > 0 && written.as_ref().is_ok_and(|written| written.confirmed) {
            self.server.resumed(false);
        }
        written
    }

    /// `false` if the server knows no `REST`.
    async fn restart_at(&mut self, offset: u64) -> Result<bool, SessionError> {
        // For a new file only to take back an earlier one, but always where it is known to be
        // remembered.
        if offset == 0 && !self.line.rest_pending && !self.traits().is_known() {
            return Ok(true);
        }
        self.line.rest_pending = true;
        self.line.rest_sent = true;
        let reply = self.ask(Command::Rest(offset)).await?;
        if reply.wants_more() {
            return Ok(true);
        }
        self.line.rest_pending = false;
        match reply.code {
            500..=504 | 554 => Ok(false),
            _ => Err(self.refused(&reply, &RemotePath::ROOT, At::Command)),
        }
    }

    /// The server doesn't know a command that going on needs.
    fn does_not_know(&self) -> SessionError {
        match self.server.did_not_know(self.line.session) {
            true => self.cannot_resume(),
            false => self.busy(),
        }
    }

    fn busy(&self) -> SessionError {
        SessionError::Busy {
            error: Error::cannot_resume(self.host()),
            retry_after: None,
        }
    }

    /// What a "no" to going on means. That a server never allows it is only believed if it says so,
    /// or says no again later: many say the same when they are only busy (08, 11.8).
    fn not_going_on(&self, reply: &Reply, path: &RemotePath) -> SessionError {
        if forbids_resume(reply) {
            self.server.set_refuses_resume();
            let error = Error::cannot_resume(self.host()).with_reply(&reply.text);
            return SessionError::Final(error);
        }
        let meaning = self.refused(reply, path, At::Command);
        if self.traits().is_known() {
            return meaning;
        }
        match reply.code {
            500..=504 => self.does_not_know(),
            451 | 550 | 554 => {
                let is_about_this =
                    matches!(&meaning, SessionError::Busy { .. } | SessionError::Final(_));
                let is_full = matches!(&meaning, SessionError::Final(error)
                    if error.kind() == ErrorKind::RemoteFull);
                if !is_about_this || is_full {
                    meaning
                } else if self.server.writing() > 0 {
                    crowded(self.host())
                } else if self.server.may_not_resume(Instant::now()) {
                    self.cannot_resume()
                } else {
                    self.busy()
                }
            }
            _ => meaning,
        }
    }

    async fn send(
        &mut self,
        mut conn: Conn,
        ports: DataPorts,
        path: &RemotePath,
        from: u64,
        data: &mut dyn Source,
    ) -> Result<Written, SessionError> {
        let started = Instant::now();
        let mut up_to = from;
        let sent = self.pump(&mut conn, &mut up_to, data).await;
        let bytes = up_to - from;
        let timings = self.shared.timings;
        match sent {
            Sent::CutShort(reply) => {
                drop(conn);
                self.writer = Writer::LastWord(ports);
                Err(self.ended_early(&reply, path))
            }
            Sent::Stalled => {
                // The network may be gone. Then the server can only be told later.
                self.data = Some(conn);
                Err(silent(format!("{} takes no more data", self.host())))
            }
            Sent::Broken => {
                drop(conn);
                let what = format!("The connection to {} broke", self.host());
                match self.last_word(ports, timings.reply).await {
                    Ok(reply) => Err(self.ended_early(&reply, path)),
                    Err(_) => Err(broken(what)),
                }
            }
            Sent::NoSource(error) => {
                // In good order, so that the server keeps all that is on its way.
                let closed = timeout(timings.pause, conn.stream.shutdown()).await;
                if matches!(closed, Ok(Ok(()))) {
                    let _ = self.last_word(ports, timings.pause).await;
                }
                Err(error)
            }
            Sent::All => {
                within(timings.stall, self.host(), conn.stream.shutdown()).await?;
                // What the system still holds has to go out first.
                let held = bytes.min(SEND_BUFFER.into());
                let passed = bytes.saturating_sub(SEND_BUFFER.into());
                let took = started.elapsed().as_millis().max(1) as u64;
                let speed = match passed > u64::from(SEND_BUFFER) {
                    true => (passed.saturating_mul(1000) / took).max(1),
                    false => SLOW,
                };
                let drain = Duration::from_millis(
                    (held.saturating_mul(1000) / speed).min(LONGEST_DRAIN * 1000),
                );
                match self.last_word(ports, timings.reply + drain).await {
                    Ok(reply) if reply.is_ok() => {
                        conn.reset.set(false);
                        Ok(Written {
                            up_to,
                            confirmed: true,
                        })
                    }
                    Ok(reply) => Err(self.ended_early(&reply, path)),
                    // Whether it has everything is to be seen over another connection. What may
                    // still be on its way isn't held up.
                    Err(_) => {
                        conn.reset.set(false);
                        self.data = Some(conn);
                        if let Writer::Open { is_finished, .. } = &mut self.writer {
                            *is_finished = true;
                        }
                        self.is_mute = true;
                        Ok(Written {
                            up_to,
                            confirmed: false,
                        })
                    }
                }
            }
        }
    }

    fn ended_early(&self, reply: &Reply, path: &RemotePath) -> SessionError {
        match reply.is_ok() {
            true => broken(format!("{} ended the upload early", self.host())),
            false => self.refused(reply, path, At::Writing),
        }
    }

    /// The server's last word on the file being written.
    async fn last_word(&mut self, ports: DataPorts, limit: Duration) -> Result<Reply, Lost> {
        let said = timeout(limit, self.line.control.read_final()).await;
        let reply = said.unwrap_or(Err(Lost::Silent))?;
        self.writer = Writer::LastWord(ports);
        Ok(reply)
    }

    /// Hands the socket what `data` gives, and listens to the server meanwhile: it may say that its
    /// disk is full long before the connection breaks. That it closes the control connection doesn't
    /// stop the file.
    async fn pump(&mut self, conn: &mut Conn, up_to: &mut u64, data: &mut dyn Source) -> Sent {
        let stall = self.shared.timings.stall;
        let control = &mut self.line.control;
        loop {
            let next = {
                let mut next = data.next();
                loop {
                    tokio::select! {
                        biased;
                        said = control.read(), if !control.is_lost() => {
                            if let Ok(reply) = said && !reply.is_first() {
                                return Sent::CutShort(reply);
                            }
                        }
                        next = &mut next => break next,
                    }
                }
            };
            let mut bytes: Bytes = match next {
                Ok(Some(bytes)) => bytes,
                Ok(None) => return Sent::All,
                Err(error) => return Sent::NoSource(error),
            };
            while !bytes.is_empty() {
                let wrote = tokio::select! {
                    biased;
                    said = control.read(), if !control.is_lost() => {
                        match said {
                            Ok(reply) if !reply.is_first() => return Sent::CutShort(reply),
                            _ => continue,
                        }
                    }
                    wrote = timeout(stall, conn.stream.write(&bytes)) => wrote,
                };
                match wrote {
                    Ok(Ok(count)) if count > 0 => {
                        data.sent(count as u64);
                        *up_to += count as u64;
                        let _ = bytes.split_to(count);
                    }
                    Ok(_) => return Sent::Broken,
                    Err(_) => return Sent::Stalled,
                }
            }
        }
    }

    // --- reading back ----------------------------------------------------------------------------

    async fn read_part(
        &mut self,
        path: &RemotePath,
        range: Range<u64>,
        to: &mut dyn Sink,
    ) -> Result<(), SessionError> {
        if range.is_empty() {
            return Ok(());
        }
        let size = match self.look(path).await? {
            Some(found) if !found.is_folder => self.size_of(&found)?,
            _ => return Err(self.missing(path)),
        };
        if range.end > size {
            return Err(SessionError::WrongAnswer(self.ends_before()));
        }
        if !self.traits().is_plain || self.traits().is_unreadable(path) {
            return Err(self.may_not_read(path));
        }
        let start = match self.can_read_from(path, range.start, size).await? {
            true => self.traits().usable_offset(range.start),
            false => 0,
        };
        let guards = self.traits().is_etahen()
            && size >= SMALLEST_PROGRAM
            && self.readable.as_ref() != Some(path);
        if guards && start > 0 {
            self.retrieve(path, 0, 0..4, size, true, &mut Nowhere)
                .await?;
        }
        let guards = guards && start == 0;
        self.retrieve(path, start, range, size, guards, to).await?;
        if self.traits().is_etahen() {
            self.readable = Some(path.clone());
        }
        Ok(())
    }

    fn ends_before(&self) -> Error {
        Error::new(
            ErrorKind::UnexpectedReply,
            format!("On {} the file ends before that", self.host()),
        )
    }

    fn may_not_read(&self, path: &RemotePath) -> SessionError {
        let folder = path.parent().unwrap_or_default();
        SessionError::Final(Error::remote_denied(self.host(), &folder))
    }

    /// Whether reading begins where it is told to. A server may say yes to `REST` and send all of the
    /// file, so it is tried with the last byte: exactly one must come.
    async fn can_read_from(
        &mut self,
        path: &RemotePath,
        from: u64,
        size: u64,
    ) -> Result<bool, SessionError> {
        if from == 0 {
            return Ok(true);
        }
        if let Some(can) = self.server.reads().known_at(from) {
            return Ok(can);
        }
        let last = size - 1;
        if self.traits().usable_offset(last) != last {
            // It can't be tried there. This is etaHEN, which is known to do it elsewhere, and too
            // many bytes would show it.
            return Ok(true);
        }
        let Some(mut data) = self.open_read(path, last).await? else {
            self.server.set_reads(Reads::FromTheStart);
            return Ok(false);
        };
        let mut buffer = [0; 64];
        let mut count = 0;
        while count <= 1 {
            let limit = self.shared.timings.stall;
            let read = within(limit, self.host(), data.stream.read(&mut buffer)).await?;
            self.book(read as u64).await;
            count += read;
            if read == 0 {
                break;
            }
        }
        drop(data);
        let reads = match count {
            1 => {
                self.end_read(path).await?;
                Reads::Anywhere { tried: last }
            }
            0 => {
                self.end_read(path).await?;
                return Err(SessionError::WrongAnswer(self.ends_before()));
            }
            _ => {
                self.stopped_early().await;
                Reads::FromTheStart
            }
        };
        self.server.set_reads(reads);
        Ok(count == 1)
    }

    /// The server has begun to send the file from `start` on. `None` if it knows no `REST`.
    async fn open_read(
        &mut self,
        path: &RemotePath,
        start: u64,
    ) -> Result<Option<Conn>, SessionError> {
        let (conn, _) = self.open_data(None).await?;
        if !self.restart_at(start).await? && start > 0 {
            return Ok(None);
        }
        let reply = self.start(Command::Retr(path)).await?;
        match reply.is_first() {
            true => Ok(Some(conn)),
            false => Err(self.refused(&reply, path, At::Read)),
        }
    }

    /// After all of a file has come.
    async fn end_read(&mut self, path: &RemotePath) -> Result<(), SessionError> {
        let limit = self.shared.timings.stall;
        let said = timeout(limit, self.line.control.read_final()).await;
        let reply = said
            .unwrap_or(Err(Lost::Silent))
            .map_err(|lost| self.lost(lost))?;
        match reply.is_ok() {
            true => Ok(()),
            false => Err(self.refused(&reply, path, At::Read)),
        }
    }

    /// Reads from `start` on and hands `range` to `to`. What comes before it is only counted. With
    /// `guards` it first makes sure that this isn't a program that etaHEN unpacks: what it sends of
    /// one isn't what is stored.
    async fn retrieve(
        &mut self,
        path: &RemotePath,
        start: u64,
        range: Range<u64>,
        size: u64,
        guards: bool,
        to: &mut dyn Sink,
    ) -> Result<(), SessionError> {
        let Some(mut data) = self.open_read(path, start).await? else {
            let error = Error::unexpected_reply(self.host());
            return Err(SessionError::WrongAnswer(error));
        };
        let mut head = guards.then(Vec::new);
        let mut buffer = vec![0; READ];
        let mut at = start;
        while at < range.end {
            let limit = self.shared.timings.stall;
            let read = within(limit, self.host(), data.stream.read(&mut buffer)).await?;
            if read == 0 {
                drop(data);
                // It broke off, and says so, or this is all it has.
                self.end_read(path).await?;
                return Err(SessionError::WrongAnswer(self.ends_before()));
            }
            let mut came = &buffer[..read];
            if let Some(first) = &mut head {
                first.extend_from_slice(came);
                if first.len() < 4 {
                    continue;
                }
                if first.starts_with(b"\x7fELF") {
                    drop(data);
                    self.stopped_early().await;
                    return Err(self.may_not_read(path));
                }
                came = first;
            }
            let length = came.len() as u64;
            // More than there is: it began elsewhere.
            if at + length > size {
                return Err(SessionError::WrongAnswer(Error::unexpected_reply(
                    self.host(),
                )));
            }
            let before = range.start.saturating_sub(at).min(length);
            let end = (range.end - at).min(length);
            // The sink counts what it takes, and nobody the rest.
            self.book(before + (length - end)).await;
            let wanted = &came[before as usize..end as usize];
            if !wanted.is_empty() {
                to.take(Bytes::copy_from_slice(wanted)).await?;
            }
            at += end;
            head = None;
        }
        if range.end < size {
            drop(data);
            self.stopped_early().await;
            return Ok(());
        }
        // Exactly here it must end. One more byte, and it began elsewhere.
        let limit = self.shared.timings.stall;
        let more = within(limit, self.host(), data.stream.read(&mut buffer[..1])).await?;
        if more > 0 {
            return Err(SessionError::WrongAnswer(Error::unexpected_reply(
                self.host(),
            )));
        }
        drop(data);
        self.end_read(path).await
    }

    // --- naming and deleting ---------------------------------------------------------------------

    async fn rename_file(
        &mut self,
        from: &RemotePath,
        to: &RemotePath,
        replace: bool,
    ) -> Result<Renamed, SessionError> {
        self.check_path(to)?;
        let server = {
            let info = &self.line.control.conn().info;
            match info.through_proxy {
                true => {
                    let address = self.address();
                    format!("{}:{}", address.host.to_lowercase(), address.port)
                }
                // A server can have several names.
                false => info.remote.to_string(),
            }
        };
        let servers = self.shared.servers.clone();
        // Until this function is over, no other upload can take the name.
        let mut name = servers.name(&server, to).await;
        // Both servers of a PS5 replace without a word.
        if let Some(there) = self.look(to).await?
            && (!replace || there.is_folder)
        {
            return Ok(Renamed::Taken(RemoteInfo {
                size: there.size.unwrap_or_default(),
                is_folder: there.is_folder,
                modified: there.modified,
            }));
        }
        let now = Instant::now();
        if let Some(wait) = name.as_ref().and_then(|other| other.bars(from, now)) {
            // It looks free, but the server may be giving it to another at this moment.
            let text = "Another upload is giving a file this name";
            return Err(SessionError::Busy {
                error: Error::new(ErrorKind::RemoteExists, text),
                retry_after: Some(wait),
            });
        }
        let reply = self.ask(Command::Rnfr(from)).await?;
        if !reply.wants_more() {
            let refused = self.refused(&reply, from, At::Command);
            return match self.look(from).await? {
                None => Err(self.missing(from)),
                Some(_) => as_refused(refused),
            };
        }
        // Stays if the connection breaks now, or nobody waits for the answer.
        *name = Some(Unanswered {
            from: from.clone(),
            at: now,
        });
        self.puts(to);
        let reply = self.ask(Command::Rnto(to)).await?;
        *name = None;
        match reply.is_ok() {
            true => Ok(Renamed::Done),
            false => as_refused(self.refused(&reply, to, At::Command)),
        }
    }

    async fn remove_file(&mut self, what: &Removable) -> Result<(), SessionError> {
        let Some(path) = what.path() else {
            let text = "Multi Streams only deletes files of its own.";
            return Err(no(ErrorKind::InvalidRequest, text));
        };
        // ftpsrv's DELE deletes empty folders too.
        match self.look(path).await? {
            Some(found) if !found.is_folder => {}
            _ => return Err(self.missing(path)),
        }
        let reply = self.ask(Command::Dele(path)).await?;
        match reply.is_ok() {
            true => Ok(()),
            false => Err(self.refused(&reply, path, At::Command)),
        }
    }
}

/// The server said no to a name, and nothing changed. Unless it is the connection that failed.
fn as_refused(error: SessionError) -> Result<Renamed, SessionError> {
    match error {
        SessionError::Final(error) | SessionError::Busy { error, .. } => {
            Ok(Renamed::Refused(error))
        }
        error => Err(error),
    }
}

/// No bytes at all.
struct Nothing;

impl Source for Nothing {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, SessionError>> {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn sent(&mut self, _: u64) {}
}

/// For bytes that are only looked at.
struct Nowhere;

impl Sink for Nowhere {
    fn take(&mut self, _: Bytes) -> BoxFuture<'_, Result<(), SessionError>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

impl RemoteFile for FtpSession {
    fn greeting(&self) -> &Greeting {
        &self.line.greeting
    }

    fn can_go_on_at(&self, wanted: u64, size: u64) -> Option<u64> {
        self.furthest(wanted, size)
    }

    fn stat<'a>(
        &'a mut self,
        path: &'a RemotePath,
    ) -> BoxFuture<'a, Result<Option<RemoteInfo>, SessionError>> {
        Box::pin(async move {
            self.begin()?;
            let found = self.stat_at(path).await;
            self.end(found)
        })
    }

    fn is_free<'a>(
        &'a mut self,
        path: &'a RemotePath,
    ) -> BoxFuture<'a, Result<bool, SessionError>> {
        Box::pin(async move {
            self.begin()?;
            let found = self.look_for(path, Sure::Lately).await;
            self.end(found.map(|found| found.is_none()))
        })
    }

    fn write<'a>(
        &'a mut self,
        path: &'a RemotePath,
        how: WriteMode,
        data: &'a mut dyn Source,
    ) -> BoxFuture<'a, Result<Written, SessionError>> {
        Box::pin(async move {
            self.begin()?;
            let written = self.write_file(path, how, data).await;
            self.end(written)
        })
    }

    fn settle(&mut self, deadline: Instant) -> BoxFuture<'_, WriterState> {
        Box::pin(async move {
            match self.settle_until(deadline).await {
                Some(ports) => WriterState::MayBeOpen(ports),
                None => WriterState::Gone,
            }
        })
    }

    fn read_back<'a>(
        &'a mut self,
        path: &'a RemotePath,
        range: Range<u64>,
        to: &'a mut dyn Sink,
    ) -> BoxFuture<'a, Result<(), SessionError>> {
        Box::pin(async move {
            self.begin()?;
            let read = self.read_part(path, range, to).await;
            self.end(read)
        })
    }

    fn rename<'a>(
        &'a mut self,
        from: &'a RemotePath,
        to: &'a RemotePath,
        replace: bool,
    ) -> BoxFuture<'a, Result<Renamed, SessionError>> {
        Box::pin(async move {
            self.begin()?;
            let renamed = self.rename_file(from, to, replace).await;
            self.end(renamed)
        })
    }

    fn remove<'a>(&'a mut self, what: &'a Removable) -> BoxFuture<'a, Result<(), SessionError>> {
        Box::pin(async move {
            self.begin()?;
            let removed = self.remove_file(what).await;
            self.end(removed)
        })
    }
}
