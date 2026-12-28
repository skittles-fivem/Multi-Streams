//! What the download loop asks of a protocol.
//!
//! Only this crate and those that implement it know these. Whoever builds the second protocol may
//! still change them.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use multi_streams_types::error::Error;
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;

/// Opens sessions for one download, on worker threads.
pub trait Sessions: Send + Sync {
    /// What the server can do, as far as is known. Asked on the engine's thread, so it answers from
    /// memory.
    fn abilities(&self) -> Abilities;

    /// A session over that network. It may leave the connecting to its first read. Dropping the
    /// future closes what it opened.
    fn open<'a>(
        &'a self,
        network: &'a NetworkId,
        reads: Reads,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Box<dyn Session>, SessionError>>;
}

/// What a session will be asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reads {
    /// Any part of the file.
    Parts,
    /// All of it, from its first byte on. The file can't be split, so nothing may be asked that
    /// only a server which can serve parts would understand.
    Whole,
}

/// A line to the server over one network, for reading, which knows its protocol. One worker has it
/// at a time. Dropping it closes what it has open, at once and without a word.
pub trait Session: Send {
    /// Hands on the file's bytes from `from` until `end`, in order and none twice. `end` may move
    /// closer meanwhile, and what comes after it is of no more use: the sink drops it.
    ///
    /// Before the first byte it makes sure that the answer is about these bytes of this file. It
    /// waits for each [`Sink::take`] before it reads more. After an error the session is done for,
    /// but for [`SessionError::Doubtful`]; what the sink took stays good. Dropping the future does
    /// the same.
    ///
    /// An `end` of `u64::MAX` is wherever the file ends.
    fn read<'a>(
        &'a mut self,
        from: u64,
        end: &'a SharedEnd,
        to: &'a mut dyn Sink,
    ) -> BoxFuture<'a, Result<ReadEnd, SessionError>>;

    /// Settles what [`SessionError::Doubtful`] left open, by comparing what the server has now with
    /// these parts of the file, as they are on the disk. If they are the same, it won't doubt
    /// that version again.
    fn compare<'a>(&'a mut self, _samples: &'a [Sample]) -> BoxFuture<'a, Verdict> {
        Box::pin(std::future::ready(Verdict::Unknown))
    }

    /// Says goodbye, briefly.
    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(std::future::ready(()))
    }
}

/// What a server can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Abilities {
    /// Worth racing a slow block. Not where each lost race costs a login.
    pub hedges: bool,
}

/// A part of the file, as it is on the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub offset: u64,
    pub data: Vec<u8>,
}

/// Whether the server still has the file the download began with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Same,
    Different,
    /// Nothing to compare yet, or it couldn't be done.
    Unknown,
}

/// Where a read is to stop: the first byte it is not to fetch. The scheduler moves it closer when
/// another stream takes the back of the block.
#[derive(Debug)]
pub struct SharedEnd(AtomicU64);

impl SharedEnd {
    pub const fn new(end: u64) -> Self {
        Self(AtomicU64::new(end))
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    /// Never moves it further away.
    pub fn move_closer(&self, end: u64) {
        self.0.fetch_min(end, Ordering::AcqRel);
    }
}

/// Where a session puts what it reads. The loop's own: it books the bytes with the limits, waits as
/// they say, writes them, and tells the engine's thread once they are on the disk.
pub trait Sink: Send {
    /// Resolves once the first bytes may be read. For a session that opens many connections: if each
    /// took something before it was told to wait, all of them together would take far too much.
    fn ready(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    /// The next bytes. Resolves once there is room for more: silence until then is not the
    /// server's. An error ends the read.
    fn take(&mut self, bytes: Bytes) -> BoxFuture<'_, Result<(), SessionError>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadEnd {
    /// All of it came, and the session can read on elsewhere.
    Reusable,
    /// All of it came, and the session is spent.
    Spent,
}

/// What the loop acts on. Each protocol translates its own codes, so none gets past here.
///
/// The errors inside are what the user is told if it comes to that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    /// The connection broke, stalled or came to nothing. Tried again for as long as the network is
    /// there.
    Connection(Error),
    /// This network has no way to the server. Waiting won't help it.
    NoRoute(Error),
    /// Turned away, as a server does that wants fewer connections. It is waited out like
    /// [`Self::Busy`], and if others are served meanwhile, there are fewer from now on.
    Refused {
        error: Error,
        retry_after: Option<Duration>,
    },
    /// Try again later.
    Busy {
        error: Error,
        retry_after: Option<Duration>,
    },
    /// The server turns the link away. A fresh one may help, if there is one.
    LinkRefused {
        error: Error,
        /// Which link it was: see [`Links`](crate::download::Links).
        link: u64,
        /// It may as well mean that there are too many connections.
        crowded: bool,
    },
    /// It is no longer the file the download began with.
    Changed(Error),
    /// It may no longer be. [`Session::compare`] tells. Nothing of the answer was handed on.
    Doubtful(Error),
    /// An answer that makes no sense, or not to what was asked.
    WrongAnswer(Error),
    /// The server wants a login, or turned the one it was given away. Trying again by itself would
    /// only lock the user out.
    Login(Error),
    /// It can't be told whether it is the right server. For encrypted ones, which aren't built yet.
    Trust(Error),
    /// The server understood, and says no; asking again gets the same answer. The error's kind says
    /// what: no permission, no room, nothing there, no going on. The session is still good.
    Final(Error),
    /// The disk didn't take it.
    Disk(Error),
}

impl SessionError {
    pub fn into_error(self) -> Error {
        match self {
            Self::Connection(error)
            | Self::NoRoute(error)
            | Self::Refused { error, .. }
            | Self::Busy { error, .. }
            | Self::LinkRefused { error, .. }
            | Self::Changed(error)
            | Self::Doubtful(error)
            | Self::WrongAnswer(error)
            | Self::Login(error)
            | Self::Trust(error)
            | Self::Final(error)
            | Self::Disk(error) => error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_end_only_moves_closer() {
        let end = SharedEnd::new(100);
        end.move_closer(60);
        end.move_closer(80);
        assert_eq!(end.get(), 60);
    }
}
