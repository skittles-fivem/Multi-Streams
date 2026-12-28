//! What the manager asks of this crate.

use std::sync::Arc;
use std::time::Duration;

use multi_streams_fsio::PartialFile;
use multi_streams_net::{Connector, Limits};
use multi_streams_transfer::samples;
use multi_streams_transfer::session::{Reads, Verdict};
use multi_streams_transfer::timings::TransferTimings;
use multi_streams_types::engine::LinkRequest;
use multi_streams_types::error::Error;
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::{BrowserContext, FileBlock, FileValidators, Probe, Streams};
use multi_streams_types::transfer::{Transfer, TransferCx};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::probe;
use crate::session::{HttpSession, Source};
use crate::transfer::Fetcher;

/// HTTP, as the manager knows it. One serves every download, from any thread.
///
/// Its futures do their work on the workers' runtime, however they are polled, and stop it when
/// they are dropped. None of them changes a download.
pub trait Http: Send + Sync {
    /// Checks a link over the system's own route, with the sign-in given. Downloads nothing.
    fn probe(&self, link: LinkRequest) -> BoxFuture<'static, Result<Probe, Error>>;

    /// Whether a link leads to the file that is partly on the disk, by fetching samples of it over
    /// one network. Whatever the server's labels say: they are no proof.
    fn same_file(&self, request: SameFileRequest) -> BoxFuture<'static, SameFile>;

    /// What will move one download's bytes, for as long as the app knows the download. It does
    /// nothing until its first run.
    fn transfer(&self, job: HttpJob) -> Box<dyn HttpTransfer>;
}

/// A [`Transfer`] over HTTP, with what only that kind has. As there, all of it is for the engine's
/// thread and returns at once.
///
/// It reads the blocks, their size and which networks to use from the download, never from the
/// job. A download whose `streams_per_network` is `None` can't be split: it runs one stream over
/// one network, and starts from the first byte again whenever that breaks.
pub trait HttpTransfer: Transfer {
    /// The file to write to from the next run on, for when the last one was closed. Never during a
    /// run.
    ///
    /// The transfer drops its own hold of the file as a run ends: once
    /// [`workers`](Transfer::workers) is 0, only the manager has it, to publish or discard.
    fn use_file(&mut self, file: Arc<PartialFile>);

    /// The manager has the answer to
    /// [`HostAction::RefreshLink`](multi_streams_types::transfer::HostAction::RefreshLink): a fresh link in
    /// place of `refused`, or none to be had. The streams that wait go on with it, or take the
    /// refusal for an ordinary failure. An answer nobody waits for any more only changes the link.
    fn link_refreshed(&mut self, refused: &str, fresh: Option<NewLink>, cx: &mut TransferCx);

    /// The user gave the download another link. Between runs only.
    fn use_link(&mut self, link: NewLink);
}

/// Everything a download is fetched with.
#[derive(Clone)]
pub struct HttpJob {
    pub url: String,
    /// What the file on the server was labelled when the download began. A response with another
    /// label is compared byte by byte before it is believed.
    pub validators: FileValidators,
    /// The sign-in for it. Sent only where each cookie belongs, and never logged.
    pub browser: Option<BrowserContext>,
    pub streams: Streams,
    pub file: Arc<PartialFile>,
}

/// A link to the same file, in place of the last.
#[derive(Clone)]
pub struct NewLink {
    pub url: String,
    pub browser: Option<BrowserContext>,
    /// For one the user insisted on: from now on only this label is the right one, and all those
    /// accepted before are forgotten.
    pub only: Option<FileValidators>,
}

#[derive(Clone)]
pub struct SameFileRequest {
    pub link: LinkRequest,
    /// How the file at the link is labelled, as its check found.
    pub validators: FileValidators,
    pub network: NetworkId,
    /// Which parts are on the disk.
    pub blocks: Vec<FileBlock>,
    pub total_bytes: u64,
    pub file: Arc<PartialFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SameFile {
    /// Also if nothing is on the disk yet, so that there is nothing to compare.
    Same,
    Different,
    /// It couldn't be found out. Why, for the log.
    Unknown(Error),
}

/// What an HTTP engine works with.
#[derive(Clone)]
pub struct HttpServices {
    pub connector: Arc<dyn Connector>,
    pub limits: Arc<dyn Limits>,
    /// Where the workers run: sockets as tasks, the disk as blocking tasks. Never the engine's own
    /// runtime.
    pub workers: Handle,
    pub timings: HttpTimings,
}

/// Tests bring shorter ones; the app has only the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpTimings {
    /// Checking a link, all its redirects together.
    pub probe: Duration,
    pub transfer: TransferTimings,
}

impl Default for HttpTimings {
    fn default() -> Self {
        Self {
            probe: Duration::from_secs(20),
            transfer: TransferTimings::default(),
        }
    }
}

/// The app's [`Http`].
pub struct HttpEngine {
    services: HttpServices,
}

impl HttpEngine {
    pub fn new(services: HttpServices) -> Self {
        Self { services }
    }

    /// Runs it on the workers' runtime. Dropping the future stops it.
    fn run<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
        failed: impl FnOnce() -> T + Send + 'static,
    ) -> BoxFuture<'static, T> {
        struct Running<T>(JoinHandle<T>);

        impl<T> Drop for Running<T> {
            fn drop(&mut self) {
                self.0.abort();
            }
        }

        let mut running = Running(self.services.workers.spawn(work));
        Box::pin(async move {
            match (&mut running.0).await {
                Ok(done) => done,
                Err(_) => failed(),
            }
        })
    }
}

fn broke() -> Error {
    Error::other("Checking the link stopped working")
}

impl Http for HttpEngine {
    fn probe(&self, link: LinkRequest) -> BoxFuture<'static, Result<Probe, Error>> {
        let (connector, timings) = (self.services.connector.clone(), self.services.timings);
        self.run(probe::probe(connector, timings, link), || Err(broke()))
    }

    fn same_file(&self, request: SameFileRequest) -> BoxFuture<'static, SameFile> {
        let work = same_file(self.services.clone(), request);
        self.run(work, || SameFile::Unknown(broke()))
    }

    fn transfer(&self, job: HttpJob) -> Box<dyn HttpTransfer> {
        Box::new(Fetcher::new(&self.services, job))
    }
}

async fn same_file(services: HttpServices, request: SameFileRequest) -> SameFile {
    let parts = samples::pick(&request.blocks);
    if parts.is_empty() {
        return SameFile::Same;
    }
    let file = request.file;
    let read = move || samples::read(&parts, |offset, buffer| file.read_at(offset, buffer));
    let samples = match tokio::task::spawn_blocking(read).await {
        Ok(samples) if !samples.is_empty() => samples,
        _ => {
            return SameFile::Unknown(Error::other("The download’s file couldn’t be read"));
        }
    };
    let LinkRequest { url, browser } = request.link;
    let source = Source::new(
        services.connector,
        services.limits,
        services.timings.transfer,
        url,
        browser,
        request.validators,
    );
    source.set_total(Some(request.total_bytes).filter(|total| *total > 0));
    let mut session = HttpSession::new(Arc::new(source), request.network, Reads::Parts);
    match session.compare_samples(&samples, None).await {
        Ok(Verdict::Same) => SameFile::Same,
        Ok(Verdict::Different) => SameFile::Different,
        Ok(Verdict::Unknown) => SameFile::Unknown(Error::other("There was nothing to compare")),
        Err(error) => SameFile::Unknown(error),
    }
}
