//! What the manager asks of this crate.

use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use multi_streams_fsio::source::UploadSource;
use multi_streams_net::{Connector, Limits};
use multi_streams_transfer::remote::{RemoteFile, RemoteFolder, RemoteSession, Removable};
use multi_streams_transfer::session::SessionError;
use multi_streams_transfer::upload::{UploadJob, UploadTimings, UploadTransfer, UploaderParts};
use multi_streams_transfer::uploader::Uploader;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::remote::{
    Greeting, Listing, RemotePath, ResumeSupport, ServerLogin, ServerTest,
};
use multi_streams_types::upload::{FileUpload, SameSource, SourceFile, TAIL};
use tokio::runtime::Handle;
use tokio::task::{JoinHandle, spawn_blocking};

use crate::session::{FtpRemotes, FtpSession, Shared};
use crate::trial::{self, Compare};

/// FTP, as the manager knows it. One serves every upload, from any thread.
///
/// Its futures do their work on the workers' runtime, however they are polled, and stop it when they
/// are dropped. None of them changes a download's state. An error never holds a password.
pub trait Ftp: Send + Sync {
    /// Logs in over each network in turn, and stops at the first that is let in. For finding out
    /// which way a server can be reached, and whether an upload that waits for it can go on.
    ///
    /// A refused login is said at once and not tried over the next.
    fn reach(&self, call: ServerCall) -> BoxFuture<'static, Result<Reached, Error>>;

    fn list(
        &self,
        call: ServerCall,
        folder: RemotePath,
    ) -> BoxFuture<'static, Result<Listing, Error>>;

    /// With those above it that are missing.
    fn make_folder(
        &self,
        call: ServerCall,
        folder: RemotePath,
    ) -> BoxFuture<'static, Result<(), Error>>;

    /// Changes nothing on the server unless `write` names a folder: then a small file of our own is
    /// sent there in two parts, read back and deleted.
    fn test(
        &self,
        call: ServerCall,
        write: Option<RemotePath>,
    ) -> BoxFuture<'static, Result<ServerTest, Error>>;

    /// Deletes the unfinished file of an upload that is over, if it is surely the one that was sent:
    /// no larger than its mark, and its last part the same as the source's. Whether it is gone;
    /// `false` if it was left alone.
    fn remove_partial(
        &self,
        call: ServerCall,
        file: FileUpload,
    ) -> BoxFuture<'static, Result<bool, Error>>;

    /// What will send one upload's files, for as long as the app knows it. It does nothing until its
    /// first run.
    fn upload(&self, job: UploadJob) -> Box<dyn UploadTransfer>;
}

/// Which server, as whom, and over which networks, the first to be tried first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCall {
    pub login: ServerLogin,
    pub networks: Vec<NetworkId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reached {
    pub network: NetworkId,
    pub greeting: Greeting,
}

/// What an FTP engine works with.
#[derive(Clone)]
pub struct FtpServices {
    pub connector: Arc<dyn Connector>,
    pub limits: Arc<dyn Limits>,
    /// Where the workers run: sockets as tasks, the disk as blocking tasks. Never the engine's own
    /// runtime.
    pub workers: Handle,
    pub timings: UploadTimings,
}

/// The app's [`Ftp`].
pub struct FtpEngine {
    shared: Arc<Shared>,
    workers: Handle,
}

impl FtpEngine {
    pub fn new(services: FtpServices) -> Self {
        let FtpServices {
            connector,
            limits,
            workers,
            timings,
        } = services;
        let shared = Shared {
            connector,
            limits,
            timings,
            servers: Arc::default(),
        };
        Self {
            shared: Arc::new(shared),
            workers,
        }
    }

    pub(crate) fn remotes(&self, login: ServerLogin) -> FtpRemotes {
        FtpRemotes::with(self.shared.clone(), login)
    }

    /// Does `work` with a session on the workers' runtime, and stops it if the future is dropped.
    fn run<T, F>(
        &self,
        call: ServerCall,
        work: impl FnOnce(FtpRemotes, FtpSession) -> F + Send + 'static,
    ) -> BoxFuture<'static, Result<T, Error>>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, SessionError>> + Send,
    {
        let (shared, workers) = (self.shared.clone(), self.workers.clone());
        Box::pin(async move {
            let task = workers.spawn(async move {
                let (remotes, session) = first_in(shared, call).await?;
                work(remotes, session).await
            });
            let mut task = AbortOnDrop(task);
            match (&mut task.0).await {
                Ok(done) => done.map_err(SessionError::into_error),
                Err(_) => Err(Error::other(
                    "Something went wrong in Multi Streams itself.",
                )),
            }
        })
    }
}

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A session over the first of the networks that is let in.
async fn first_in(
    shared: Arc<Shared>,
    call: ServerCall,
) -> Result<(FtpRemotes, FtpSession), SessionError> {
    let remotes = FtpRemotes::with(shared.clone(), call.login);
    let mut failed = None;
    for network in &call.networks {
        let deadline = Instant::now() + shared.timings.connect;
        match remotes.session(network, deadline).await {
            Ok(session) => return Ok((remotes, session)),
            // The next would hear the same, and a login refused once more may lock the user out.
            Err(error @ (SessionError::Login(_) | SessionError::Final(_))) => return Err(error),
            // That a network has no way there says less than what another one met.
            Err(error @ SessionError::NoRoute(_)) => failed = failed.or(Some(error)),
            Err(error) => match &failed {
                None | Some(SessionError::NoRoute(_)) => failed = Some(error),
                Some(_) => {}
            },
        }
    }
    Err(failed.unwrap_or_else(|| {
        let text = "There is no network to reach the server over.";
        SessionError::NoRoute(Error::new(ErrorKind::NoRoute, text))
    }))
}

async fn close(session: FtpSession) {
    Box::new(session).close().await;
}

impl Ftp for FtpEngine {
    fn reach(&self, call: ServerCall) -> BoxFuture<'static, Result<Reached, Error>> {
        self.run(call, |_, session| async move {
            let reached = Reached {
                network: session.network.clone(),
                greeting: session.greeting().clone(),
            };
            close(session).await;
            Ok(reached)
        })
    }

    fn list(
        &self,
        call: ServerCall,
        folder: RemotePath,
    ) -> BoxFuture<'static, Result<Listing, Error>> {
        self.run(call, |_, mut session| async move {
            let listing = session.list(&folder).await?;
            close(session).await;
            Ok(listing)
        })
    }

    fn make_folder(
        &self,
        call: ServerCall,
        folder: RemotePath,
    ) -> BoxFuture<'static, Result<(), Error>> {
        self.run(call, |_, mut session| async move {
            // The user has said yes to this folder, and it can't be without those above it.
            let mut missing = vec![folder];
            while let Some(above) = missing.last().and_then(RemotePath::parent) {
                match session.stat(&above).await {
                    Ok(None) => {}
                    Err(SessionError::Final(error))
                        if error.kind() == ErrorKind::RemoteNotFound => {}
                    // It is there, or making the next one says what is wrong.
                    Ok(Some(_)) | Err(SessionError::Final(_)) => break,
                    Err(error) => return Err(error),
                }
                missing.push(above);
            }
            for folder in missing.iter().rev() {
                session.make(folder).await?;
            }
            close(session).await;
            Ok(())
        })
    }

    fn test(
        &self,
        call: ServerCall,
        write: Option<RemotePath>,
    ) -> BoxFuture<'static, Result<ServerTest, Error>> {
        self.run(call, |remotes, mut session| async move {
            let resume = match write {
                Some(folder) => trial::run(&remotes, &mut session, &folder).await?,
                None => ResumeSupport::Unknown,
            };
            let test = ServerTest {
                greeting: session.greeting().clone(),
                is_encrypted: false,
                is_open: session.is_open_to_all(),
                resume,
                network: session.network.clone(),
            };
            close(session).await;
            Ok(test)
        })
    }

    fn remove_partial(
        &self,
        call: ServerCall,
        file: FileUpload,
    ) -> BoxFuture<'static, Result<bool, Error>> {
        let Some(partial) = file.partial_path().filter(|_| !file.in_place) else {
            return Box::pin(std::future::ready(Ok(false)));
        };
        self.run(call, |_, mut session| async move {
            let gone = remove_ours(&mut session, &file, partial).await?;
            close(session).await;
            Ok(gone)
        })
    }

    fn upload(&self, job: UploadJob) -> Box<dyn UploadTransfer> {
        let remotes = self.remotes(job.login.clone());
        Box::new(Uploader::new(UploaderParts {
            job,
            remotes: Arc::new(remotes),
            limits: self.shared.limits.clone(),
            handle: self.workers.clone(),
            timings: self.shared.timings,
        }))
    }
}

/// Deletes an unfinished file if it is surely the one that was sent. Whether it is gone.
async fn remove_ours(
    session: &mut FtpSession,
    file: &FileUpload,
    partial: RemotePath,
) -> Result<bool, SessionError> {
    let Some(there) = session.stat(&partial).await? else {
        return Ok(true);
    };
    if there.is_folder || there.size > file.sent_mark || there.size > file.source.size {
        return Ok(false);
    }
    let from = there.size.saturating_sub(TAIL);
    let expected = {
        let was = file.source.clone();
        let read = spawn_blocking(move || read_source(&was, from..there.size));
        match read.await {
            Ok(Some(expected)) => expected,
            // The file on this PC is gone or another. Then nothing shows whose this is.
            _ => return Ok(false),
        }
    };
    let (shared, network) = (session.shared.clone(), session.network.clone());
    let mut same = Compare::new(expected, &*shared.limits, &network);
    match session
        .read_back(&partial, from..there.size, &mut same)
        .await
    {
        Ok(()) if same.is_whole() => {}
        // Another one's bytes, or nobody may read them.
        Ok(()) | Err(SessionError::Final(_)) => return Ok(false),
        Err(error) => return Err(error),
    }
    session.remove(&Removable::Partial(partial)).await?;
    Ok(true)
}

/// A part of the file on this PC, if it is still the one that was sent.
fn read_source(was: &SourceFile, range: Range<u64>) -> Option<Bytes> {
    let source = UploadSource::open(&was.path).ok()?;
    if was.compare(source.info()) == SameSource::No {
        return None;
    }
    let mut data = vec![0; (range.end - range.start) as usize];
    let read = source.read_at(range.start, &mut data).ok()?;
    (read == data.len()).then(|| data.into())
}
