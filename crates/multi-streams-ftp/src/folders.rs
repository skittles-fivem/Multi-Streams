//! Listing and making folders, and looking whether something is there.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use multi_streams_transfer::remote::{RemoteFolder, RemoteInfo};
use multi_streams_transfer::session::SessionError;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::remote::{EntryKind, Listing, RemoteName, RemotePath};
use tokio::io::AsyncReadExt;

use crate::command::Command;
use crate::listing::{Format, Lines, Listed, facts_of_reply};
use crate::refusal::{At, broken, no};
use crate::session::{FtpSession, within};

/// No listing of as many entries as may be is longer.
const LONGEST_LISTING: u64 = 64 << 20;

/// For how long a listing can show that a name was free. Each new file needs a few looks, and in a
/// folder with thousands of files each listing takes a while.
const FRESH_FOR: Duration = Duration::from_secs(5);

/// What was in a folder, and what this session has put there since.
pub(crate) struct Seen {
    folder: RemotePath,
    names: HashSet<RemoteName>,
    at: Instant,
}

/// How sure it has to be that nothing is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sure {
    Now,
    /// A few seconds ago will do, if the server doesn't say that there is something.
    Lately,
}

/// How ftpsrv says that what it was to go into is there, and no folder.
fn is_a_file(text: &str) -> bool {
    text.to_ascii_lowercase().contains("no such directory")
}

impl FtpSession {
    pub(crate) async fn read_folder(
        &mut self,
        folder: &RemotePath,
    ) -> Result<Listed, SessionError> {
        self.check_path(folder)?;
        // Going there first works everywhere: ftpsrv's MLSD looks only at the folder it is in.
        let reply = self.ask(Command::Cwd(folder)).await?;
        if !reply.is_ok() {
            return Err(self.refused(&reply, folder, At::Command));
        }
        if self.traits().has_mlsd
            && let Some(listed) = self.read_listing(folder, Format::Mlsd).await?
        {
            return Ok(listed);
        }
        let listed = self.read_listing(folder, Format::List).await?;
        listed.ok_or_else(|| SessionError::Final(Error::unexpected_reply(self.host())))
    }

    /// `None` if the server doesn't know the command.
    async fn read_listing(
        &mut self,
        folder: &RemotePath,
        format: Format,
    ) -> Result<Option<Listed>, SessionError> {
        let (mut data, _) = self.open_data(None).await?;
        let command = match format {
            Format::Mlsd => Command::Mlsd,
            Format::List => Command::List,
        };
        let reply = self.start(command).await?;
        match reply.code {
            100..=199 => {}
            500 | 502 | 504 => return Ok(None),
            // etaHEN goes "into" a file too.
            501 => return Err(self.not_found(folder)),
            _ => return Err(self.refused(&reply, folder, At::Command)),
        }
        let mut lines = Lines::new(folder, format);
        let mut buffer = vec![0; 64 << 10];
        let mut length = 0;
        let is_whole = loop {
            let limit = self.shared.timings.stall;
            let read = within(limit, self.host(), data.stream.read(&mut buffer)).await?;
            if read == 0 {
                break true;
            }
            self.book(read as u64).await;
            length += read as u64;
            if !lines.feed(&buffer[..read]) {
                break false;
            }
            if length > LONGEST_LISTING {
                return Err(SessionError::WrongAnswer(Error::unexpected_reply(
                    self.host(),
                )));
            }
        };
        drop(data);
        if !is_whole {
            self.stopped_early().await;
            return Ok(Some(lines.finish()));
        }
        // A connection that broke looks like the end. Only the last word says that this was all.
        let limit = self.shared.timings.stall;
        let control = &mut self.line.control;
        let reply = control.read_within(limit).await;
        let reply = reply.map_err(|lost| self.lost(lost))?;
        match reply.is_ok() {
            true => Ok(Some(lines.finish())),
            false => Err(self.refused(&reply, folder, At::Command)),
        }
    }

    /// etaHEN says the same whatever is wrong with a folder. Whether it is there is asked for then:
    /// one that is missing can be made.
    async fn why_not_listed(&mut self, folder: &RemotePath, error: SessionError) -> SessionError {
        let is_denied = matches!(&error, SessionError::Final(error)
            if error.kind() == ErrorKind::RemoteDenied);
        if !is_denied || !self.traits().is_etahen() {
            return error;
        }
        match self.look(folder).await {
            Ok(None) => self.not_found(folder),
            Err(SessionError::Final(other)) if other.kind() == ErrorKind::RemoteNotFound => {
                self.not_found(folder)
            }
            Ok(Some(_)) | Err(SessionError::Final(_)) => error,
            // The session is gone.
            Err(lost) => lost,
        }
    }

    fn not_found(&self, path: &RemotePath) -> SessionError {
        let text = format!("{path} isn’t on {}.", self.host());
        no(ErrorKind::RemoteNotFound, text)
    }

    /// What is at `path`, or `None` if it is proven that nothing is.
    ///
    /// The size may be missing if the server can't tell the exact one.
    pub(crate) async fn look(&mut self, path: &RemotePath) -> Result<Option<Found>, SessionError> {
        self.look_for(path, Sure::Now).await
    }

    pub(crate) async fn look_for(
        &mut self,
        path: &RemotePath,
        sure: Sure,
    ) -> Result<Option<Found>, SessionError> {
        self.check_path(path)?;
        let Some(parent) = path.parent() else {
            return Ok(Some(Found::folder()));
        };
        if self.traits().has_mlst {
            let reply = self.ask(Command::Mlst(path)).await?;
            let facts = Some(&reply).filter(|reply| reply.is_ok());
            if let Some(facts) = facts.and_then(|reply| facts_of_reply(&reply.text)) {
                match (facts.kind, facts.size) {
                    (Some(EntryKind::Folder), _) => return Ok(Some(Found::folder())),
                    (Some(EntryKind::File), Some(size)) => {
                        return Ok(Some(Found {
                            size: Some(size),
                            is_folder: false,
                            modified: facts.modified,
                        }));
                    }
                    _ => {}
                }
            }
            if self.traits().is_etahen() && reply.code == 550 {
                // It says the same whatever is wrong. But if it can still look at the folder above,
                // it only doesn't find this. Its listing would tell no more: it leaves out what it
                // can't look at.
                let above = self.ask(Command::Mlst(&parent)).await?;
                let above = Some(above).filter(|reply| reply.is_ok());
                let above = above.and_then(|reply| facts_of_reply(&reply.text));
                return match above.and_then(|facts| facts.kind) {
                    Some(EntryKind::Folder) => Ok(None),
                    _ => Err(self.not_found(&parent)),
                };
            }
        }
        let mut size = self.ask(Command::Size(path)).await?;
        // SIZE may be answered for a folder too, and then with a number that means nothing. Going
        // there tells. (etaHEN goes "into" files, but it has MLST.)
        let folder = self.ask(Command::Cwd(path)).await?;
        if folder.is_ok() && !self.traits().is_etahen() {
            return Ok(Some(Found::folder()));
        }
        if size.code != 213 && self.traits().is_ftpsrv() && is_a_file(&folder.text) {
            // It came between the two questions.
            size = self.ask(Command::Size(path)).await?;
        }
        if size.code == 213 {
            let number = size.text.split_whitespace().next();
            let number = number.and_then(|number| number.parse().ok());
            let Some(number) = number else {
                let error = Error::unexpected_reply(self.host()).with_reply(&size.text);
                return Err(SessionError::WrongAnswer(error));
            };
            return Ok(Some(Found {
                size: Some(number),
                is_folder: false,
                modified: None,
            }));
        }
        if self.traits().is_ftpsrv() {
            // To CWD it gives the system's own reason, unlike to SIZE. Its listing would tell no more: it leaves out what it can't look
            // at.
            let text = folder.text.to_ascii_lowercase();
            let is_gone = ["no such file or directory", "not a directory"];
            return match is_gone.iter().any(|gone| text.contains(gone)) {
                true => Ok(None),
                false => Err(self.refused(&folder, path, At::Command)),
            };
        }
        // Not being told a size proves nothing: look at what is in the folder above.
        let name = path.name();
        if sure == Sure::Lately && self.was_free(&parent, name) {
            return Ok(None);
        }
        let at = Instant::now();
        self.seen = None;
        let listed = self.read_folder(&parent).await?;
        let mut entries = listed.listing.entries.iter();
        if let Some(entry) = entries.find(|entry| Some(&entry.name) == name) {
            return Ok(Some(Found {
                // Those of a LIST are made for people, but a number is a number.
                size: entry.size.filter(|_| self.traits().has_mlsd),
                is_folder: entry.kind == EntryKind::Folder,
                modified: entry.modified,
            }));
        }
        if listed.is_unclear {
            let text = format!(
                "{} doesn’t say clearly whether {path} is there.",
                self.host()
            );
            return Err(no(ErrorKind::UnexpectedReply, text));
        }
        let names = listed.listing.entries.into_iter();
        self.seen = Some(Seen {
            folder: parent,
            names: names.map(|entry| entry.name).collect(),
            at,
        });
        Ok(None)
    }

    fn was_free(&self, folder: &RemotePath, name: Option<&RemoteName>) -> bool {
        let seen = self.seen.as_ref();
        let seen = seen.filter(|seen| seen.folder == *folder && seen.at.elapsed() < FRESH_FOR);
        seen.zip(name)
            .is_some_and(|(seen, name)| !seen.names.contains(name))
    }

    /// To be called before anything gets this name.
    pub(crate) fn puts(&mut self, path: &RemotePath) {
        if let (Some(seen), Some(name)) = (&mut self.seen, path.name())
            && path.parent().as_ref() == Some(&seen.folder)
        {
            seen.names.insert(name.clone());
        }
    }

    pub(crate) async fn stat_at(
        &mut self,
        path: &RemotePath,
    ) -> Result<Option<RemoteInfo>, SessionError> {
        let Some(found) = self.look(path).await? else {
            return Ok(None);
        };
        Ok(Some(RemoteInfo {
            size: self.size_of(&found)?,
            is_folder: found.is_folder,
            modified: found.modified,
        }))
    }

    pub(crate) fn size_of(&self, found: &Found) -> Result<u64, SessionError> {
        found.size.ok_or_else(|| {
            let text = format!(
                "{} can’t tell how large a file is, so an upload couldn’t be checked.",
                self.host()
            );
            no(ErrorKind::UnexpectedReply, text)
        })
    }

    async fn make_folder(&mut self, folder: &RemotePath) -> Result<(), SessionError> {
        if folder.parent().is_none() {
            return Ok(());
        }
        self.check_path(folder)?;
        self.puts(folder);
        let reply = self.ask(Command::Mkd(folder)).await?;
        if reply.is_ok() {
            return Ok(());
        }
        let refused = self.refused(&reply, folder, At::Command);
        if matches!(
            refused,
            SessionError::Connection(_) | SessionError::Login(_)
        ) {
            return Err(refused);
        }
        // "There already" has no code of its own.
        match self.look(folder).await? {
            Some(found) if found.is_folder => Ok(()),
            Some(_) => {
                let name = folder.name().map(Error::remote_exists);
                Err(name.map_or(refused, SessionError::Final))
            }
            None => Err(refused),
        }
    }

    /// Sends a command that uses a data connection, and gives the first answer.
    pub(crate) async fn start(
        &mut self,
        command: Command<'_>,
    ) -> Result<crate::reply::Reply, SessionError> {
        let limit = self.shared.timings.stall;
        let answer = self.line.control.ask(command, limit).await;
        let reply = answer.map_err(|lost| self.lost(lost))?;
        if reply.code == 421 {
            return Err(broken(format!("{} closed the connection", self.host())));
        }
        if reply.is_first() {
            self.line.rest_pending = false;
        }
        Ok(reply)
    }
}

/// Something that is on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Found {
    pub size: Option<u64>,
    pub is_folder: bool,
    pub modified: Option<multi_streams_types::state::UnixMillis>,
}

impl Found {
    fn folder() -> Self {
        Self {
            size: Some(0),
            is_folder: true,
            modified: None,
        }
    }
}

impl RemoteFolder for FtpSession {
    fn list<'a>(
        &'a mut self,
        folder: &'a RemotePath,
    ) -> BoxFuture<'a, Result<Listing, SessionError>> {
        Box::pin(async move {
            self.begin()?;
            let listed = match self.read_folder(folder).await {
                Err(error) => Err(self.why_not_listed(folder, error).await),
                listed => listed,
            };
            self.end(listed.map(|listed| listed.listing))
        })
    }

    fn make<'a>(&'a mut self, folder: &'a RemotePath) -> BoxFuture<'a, Result<(), SessionError>> {
        Box::pin(async move {
            self.begin()?;
            let made = self.make_folder(folder).await;
            self.end(made)
        })
    }
}
