//! What the upload loop asks of a protocol: one server, as one upload sees it.
//!
//! The loop ([`upload`](crate::upload)) knows files, marks, checks, questions, waits and limits. A
//! protocol knows its commands, its replies and the ways of each server program. No reply code gets
//! past here: it is translated to a [`SessionError`].
//!
//! Every path is complete, from the server's root.

use std::ops::Range;
use std::time::Instant;

use bytes::Bytes;
use multi_streams_types::error::Error;
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::remote::{Greeting, Listing, RemotePath, ServerLogin};
use multi_streams_types::state::UnixMillis;
use multi_streams_types::upload::DataPorts;

use crate::session::{SessionError, Sink};

/// Opens sessions with one server for one upload, on worker threads.
pub trait Remotes: Send + Sync {
    /// Connects and logs in over that network. When this returns, the server has let us in.
    /// Dropping the future closes what it opened.
    ///
    /// Several may be open at once, but never may two write one file.
    fn open<'a>(
        &'a self,
        network: &'a NetworkId,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Box<dyn RemoteSession>, SessionError>>;

    /// For the sessions opened from now on: the user typed another.
    fn use_login(&self, login: ServerLogin);
}

/// A line to a server, logged in. One worker has it at a time. Dropping it closes it at once, without
/// a word: a file being written then ends wherever it was.
pub trait RemoteSession: RemoteFile + RemoteFolder {
    /// Says goodbye, briefly.
    fn close(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// The files on a server. After an error the session is done for, but for [`Self::settle`], unless
/// the error is a [`SessionError::Final`].
pub trait RemoteFile: Send {
    /// What the server said of itself.
    fn greeting(&self) -> &Greeting;

    /// The furthest place up to `wanted` where this server can take up writing a file that has
    /// `size` bytes there by now. It may be less than `wanted`: etaHEN misreads some offsets. `None` if it can't
    /// at all. Known from memory. 0 is no answer to start again with: only the user may say that.
    fn can_go_on_at(&self, wanted: u64, size: u64) -> Option<u64>;

    /// `None` if there is nothing: proven, not guessed from an answer that may mean something else.
    /// The size is that of the bytes stored, also of a program for the console.
    fn stat<'a>(
        &'a mut self,
        path: &'a RemotePath,
    ) -> BoxFuture<'a, Result<Option<RemoteInfo>, SessionError>>;

    /// Whether nothing has a name that a new file is to get. It may go by what was seen in the folder
    /// a few seconds ago, where the server doesn't say. So it is no proof for anything that would do
    /// harm if it were wrong: [`Self::rename`] looks for itself.
    fn is_free<'a>(
        &'a mut self,
        path: &'a RemotePath,
    ) -> BoxFuture<'a, Result<bool, SessionError>> {
        Box::pin(async move { Ok(self.stat(path).await?.is_none()) })
    }

    /// Writes what `data` gives, from `how` on, until it has no more. Then waits for the server's
    /// last word on it. An error leaves on the server whatever had arrived: [`Source::sent`] said
    /// how far that may be.
    fn write<'a>(
        &'a mut self,
        path: &'a RemotePath,
        how: WriteMode,
        data: &'a mut dyn Source,
    ) -> BoxFuture<'a, Result<Written, SessionError>>;

    /// Whether the last [`Self::write`] of this session is over for the server too, so that it can't
    /// touch the file again (08, 11.3). Allowed after an error, and the one thing that is. Takes
    /// until `deadline` at the most.
    fn settle(&mut self, deadline: Instant) -> BoxFuture<'_, WriterState>;

    /// Hands on these bytes of a file, in order. Exactly them: a server that ends early or starts
    /// elsewhere is an error. [`SessionError::Final`] with
    /// [`RemoteDenied`](multi_streams_types::error::ErrorKind::RemoteDenied) if it lets nobody read.
    fn read_back<'a>(
        &'a mut self,
        path: &'a RemotePath,
        range: Range<u64>,
        to: &'a mut dyn Sink,
    ) -> BoxFuture<'a, Result<(), SessionError>>;

    /// Gives a file its name. With `replace` off it looks first whether something has it, as some
    /// servers replace without a word. With it on, the user has said yes to that.
    fn rename<'a>(
        &'a mut self,
        from: &'a RemotePath,
        to: &'a RemotePath,
        replace: bool,
    ) -> BoxFuture<'a, Result<Renamed, SessionError>>;

    fn remove<'a>(&'a mut self, what: &'a Removable) -> BoxFuture<'a, Result<(), SessionError>>;

    /// Bytes free where that folder is. `None` if the server can't say, as neither of a PS5's can.
    fn free_space<'a>(
        &'a mut self,
        _folder: &'a RemotePath,
    ) -> BoxFuture<'a, Result<Option<u64>, SessionError>> {
        Box::pin(std::future::ready(Ok(None)))
    }

    /// A checksum the server makes of a file. `None` if it makes none.
    fn checksum<'a>(
        &'a mut self,
        _path: &'a RemotePath,
    ) -> BoxFuture<'a, Result<Option<Checksum>, SessionError>> {
        Box::pin(std::future::ready(Ok(None)))
    }
}

/// The folders on a server.
pub trait RemoteFolder: Send {
    /// Everything in it. [`SessionError::Final`] if there is no such folder.
    fn list<'a>(
        &'a mut self,
        folder: &'a RemotePath,
    ) -> BoxFuture<'a, Result<Listing, SessionError>>;

    /// Makes it; its parent is there. "There already" is fine if it is a folder, and only then.
    fn make<'a>(&'a mut self, folder: &'a RemotePath) -> BoxFuture<'a, Result<(), SessionError>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteInfo {
    /// 0 for a folder.
    pub size: u64,
    pub is_folder: bool,
    pub modified: Option<UnixMillis>,
}

/// How to open a file for writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// A new one, from its first byte. The caller has just seen that nothing has the name.
    Create,
    /// One of ours goes on from here: at its end, or before it to write bytes again. Never from 0,
    /// which is refused before anything is sent: that would empty it.
    GoOn { from: u64 },
    /// Empties one of ours and begins again. Only after the user said so.
    StartAgain,
}

/// Where a session gets the bytes to write. The loop's own: it reads the file, hashes, waits for the
/// limits, and holds back what is past the saved mark.
pub trait Source: Send {
    /// The next bytes. `None` to stop here: the file is at its end, or the upload is paused.
    /// Silence until it resolves is not the server's fault.
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, SessionError>>;

    /// These many more of them were handed to the socket. Said right after each write.
    fn sent(&mut self, bytes: u64);
}

/// How a write ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    /// The offset after the last byte handed to the socket.
    pub up_to: u64,
    /// The server said that it has it all. No proof: look with [`RemoteFile::stat`].
    pub confirmed: bool,
}

/// Whether the last writer is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriterState {
    /// Proven, or there never was one.
    Gone,
    /// Not proven, whatever else speaks for it.
    MayBeOpen(DataPorts),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Renamed {
    Done,
    /// Something has that name. Nothing was changed.
    Taken(RemoteInfo),
    /// The server won't. Nothing was changed.
    Refused(Error),
}

/// The only things on a server that are ever deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removable {
    /// Our own unfinished file. Refused if its name isn't
    /// [one of ours](multi_streams_types::remote::RemoteName::is_partial).
    Partial(RemotePath),
    /// The file the user chose to replace, on a server that won't rename over it.
    Replaced(RemotePath),
}

impl Removable {
    /// What may be deleted. `None` if it only claims to be a partial.
    pub fn path(&self) -> Option<&RemotePath> {
        match self {
            Self::Partial(path) => Some(path).filter(|path| {
                let name = path.name();
                name.is_some_and(multi_streams_types::remote::RemoteName::is_partial)
            }),
            Self::Replaced(path) => Some(path),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checksum {
    Crc32(u32),
    Md5([u8; 16]),
    Sha1([u8; 20]),
    Sha256([u8; 32]),
}
