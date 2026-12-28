//! Trying out whether a server goes on with an upload, with a small file of our own (08, 11.8).

use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use multi_streams_net::Limits;
use multi_streams_transfer::remote::{RemoteFile, Removable, Source, WriteMode};
use multi_streams_transfer::session::{SessionError, Sink};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::remote::{RemoteName, RemotePath, ResumeSupport};

use crate::refusal::no;
use crate::session::{FtpRemotes, FtpSession, book};

const SIZE: usize = 64 << 10;
/// Sent first.
const FIRST: usize = 32 << 10;
/// Where the second part begins: before the end of the first, which tells a server that uses the
/// offset from one that only adds to the end.
const BACK: usize = 24 << 10;

pub(crate) async fn run(
    remotes: &FtpRemotes,
    session: &mut FtpSession,
    folder: &RemotePath,
) -> Result<ResumeSupport, SessionError> {
    let seed = RandomState::new().build_hasher().finish();
    let path = folder.join(name(seed));
    if session.stat(&path).await?.is_some() {
        let text = "A file of a test is there already. Try again.";
        return Err(no(ErrorKind::RemoteExists, text));
    }
    let trial = Trial {
        remotes,
        network: session.network.clone(),
        path,
        data: content(seed),
    };
    let found = trial.find_out(session).await;
    match trial.clean_up(session).await {
        Ok(()) => found,
        // Nothing was left there, as nothing could be written.
        Err(_) if matches!(&found, Err(SessionError::Final(_))) => found,
        Err(_) => {
            let path = &trial.path;
            let host = session.host();
            let text = format!("The test’s own small file couldn’t be deleted: {path} on {host}.");
            Err(SessionError::Final(Error::other(text)))
        }
    }
}

/// One that Multi Streams may delete.
fn name(seed: u64) -> RemoteName {
    const LETTERS: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let letter = |at: u32| LETTERS[(seed >> (8 * at)) as usize % LETTERS.len()] as char;
    let tag: String = (0..8).map(letter).collect();
    RemoteName::new("multi-streams-test")
        .and_then(|name| name.partial(&tag))
        .expect("made of letters")
}

/// Bytes that are nowhere the same as elsewhere.
fn content(seed: u64) -> Bytes {
    let mut state = seed | 1;
    let next = |_| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 32) as u8
    };
    (0..SIZE).map(next).collect()
}

struct Trial<'a> {
    remotes: &'a FtpRemotes,
    network: NetworkId,
    path: RemotePath,
    data: Bytes,
}

/// What came of sending the second part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Came {
    Right,
    Wrong,
    /// The size is right, and nobody may read.
    Unread,
}

impl Trial<'_> {
    async fn find_out(&self, session: &mut FtpSession) -> Result<ResumeSupport, SessionError> {
        // What was believed of it is what is to be found out.
        session.server.resumed(false);
        let mut may_go_back = !session.traits().is_pure_ftpd;
        loop {
            self.renew(session).await?;
            let mut first = self.part(session, 0, FIRST);
            // From nothing, whatever the last try left.
            let how = match session.stat(&self.path).await? {
                None => WriteMode::Create,
                Some(_) => WriteMode::StartAgain,
            };
            session.write(&self.path, how, &mut first).await?;
            if session.stat(&self.path).await?.map(|there| there.size) != Some(FIRST as u64) {
                return Err(no(
                    ErrorKind::UnexpectedReply,
                    format!(
                        "{} didn’t keep a small file as it was sent.",
                        session.host()
                    ),
                ));
            }
            let second = match may_go_back {
                true => self.go_back(session).await,
                false => {
                    let mut rest = self.part(session, FIRST, SIZE);
                    let how = WriteMode::GoOn { from: FIRST as u64 };
                    session.write(&self.path, how, &mut rest).await.map(drop)
                }
            };
            let came = match second {
                Ok(()) => self.compare(session).await?,
                Err(SessionError::Final(error)) if error.kind() == ErrorKind::RemoteFull => {
                    return Err(SessionError::Final(error));
                }
                // It says no.
                Err(SessionError::Final(_) | SessionError::Busy { .. }) => Came::Wrong,
                Err(error) => return Err(error),
            };
            match came {
                Came::Right => {
                    session.server.resumed(may_go_back);
                    return Ok(ResumeSupport::Proven);
                }
                Came::Unread => return Ok(ResumeSupport::Unknown),
                Came::Wrong if may_go_back && !session.traits().is_known() => may_go_back = false,
                Came::Wrong => {
                    session.server.set_refuses_resume();
                    return Ok(ResumeSupport::Refused);
                }
            }
        }
    }

    async fn go_back(&self, session: &mut FtpSession) -> Result<(), SessionError> {
        let mut rest = self.part(session, BACK, SIZE);
        session.begin()?;
        let written = session.write_at_any_rate(&self.path, BACK as u64, &mut rest);
        let written = written.await;
        session.end(written).map(drop)
    }

    async fn compare(&self, session: &mut FtpSession) -> Result<Came, SessionError> {
        let there = session.stat(&self.path).await?;
        if there.map(|there| there.size) != Some(SIZE as u64) {
            return Ok(Came::Wrong);
        }
        let shared = session.shared.clone();
        let mut same = Compare::new(self.data.clone(), &*shared.limits, &self.network);
        match session
            .read_back(&self.path, 0..SIZE as u64, &mut same)
            .await
        {
            Ok(()) if same.is_whole() => Ok(Came::Right),
            Ok(()) => Ok(Came::Wrong),
            Err(SessionError::Final(_)) => Ok(Came::Unread),
            Err(error) => Err(error),
        }
    }

    /// A new session in place of one that an error has ended.
    async fn renew(&self, session: &mut FtpSession) -> Result<(), SessionError> {
        if session.is_spent {
            let deadline = Instant::now() + session.shared.timings.connect;
            *session = self.remotes.session(&self.network, deadline).await?;
        }
        Ok(())
    }

    async fn clean_up(&self, session: &mut FtpSession) -> Result<(), SessionError> {
        self.renew(session).await?;
        if session.stat(&self.path).await?.is_none() {
            return Ok(());
        }
        session.remove(&Removable::Partial(self.path.clone())).await
    }

    fn part(&self, session: &FtpSession, from: usize, to: usize) -> Part {
        Part {
            data: Some(self.data.slice(from..to)),
            limits: session.shared.limits.clone(),
            network: self.network.clone(),
        }
    }
}

/// Bytes to send from memory.
struct Part {
    data: Option<Bytes>,
    limits: Arc<dyn Limits>,
    network: NetworkId,
}

impl Source for Part {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, SessionError>> {
        Box::pin(async move {
            let data = self.data.take();
            if let Some(data) = &data {
                book(&*self.limits, &self.network, data.len() as u64).await;
            }
            Ok(data)
        })
    }

    fn sent(&mut self, _: u64) {}
}

/// Holds what is read back against what it should be.
pub(crate) struct Compare<'a> {
    expected: Bytes,
    is_same: bool,
    limits: &'a dyn Limits,
    network: &'a NetworkId,
}

impl<'a> Compare<'a> {
    pub fn new(expected: Bytes, limits: &'a dyn Limits, network: &'a NetworkId) -> Self {
        Self {
            expected,
            is_same: true,
            limits,
            network,
        }
    }

    /// All of it came, and it is right.
    pub fn is_whole(&self) -> bool {
        self.is_same && self.expected.is_empty()
    }
}

impl Sink for Compare<'_> {
    fn take(&mut self, bytes: Bytes) -> BoxFuture<'_, Result<(), SessionError>> {
        Box::pin(async move {
            book(self.limits, self.network, bytes.len() as u64).await;
            let expected = self.expected.split_to(bytes.len().min(self.expected.len()));
            self.is_same &= expected == bytes;
            Ok(())
        })
    }
}
