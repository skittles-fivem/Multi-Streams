//! One download over HTTP: the shared loop, with this protocol's sessions and links.

use std::sync::Arc;

use multi_streams_fsio::PartialFile;
use multi_streams_transfer::download::{Downloader, DownloaderParts, LinkAnswer, Links};
use multi_streams_transfer::plan::AutoStreams;
use multi_streams_types::error::Error;
use multi_streams_types::state::{self, Download, Streams};
use multi_streams_types::transfer::{
    HostAction, NetworkFilter, Run, Stop, Transfer, TransferCx, WorkerEvent,
};

use crate::engine::{HttpJob, HttpServices, HttpTransfer, NewLink};
use crate::session::{HttpSessions, Source};

pub struct Fetcher {
    source: Arc<Source>,
    downloader: Downloader<FreshLinks>,
    /// A run was announced, and hasn't been looked at yet.
    begins: bool,
}

/// Asks the manager for a fresh link when one has run out: a signed one, most often, for which the
/// address it came from has another.
struct FreshLinks {
    source: Arc<Source>,
    /// The last link asked about in this run.
    asked: Option<Asked>,
}

struct Asked {
    link: u64,
    url: String,
    waiting: bool,
}

impl Links for FreshLinks {
    fn refused(&mut self, link: u64, cx: &mut TransferCx) -> LinkAnswer {
        let current = self.source.link();
        if link != current.number {
            return LinkAnswer::GoAgain;
        }
        match &self.asked {
            // However many streams it refuses, it is asked about once.
            Some(asked) if asked.link == link && asked.waiting => return LinkAnswer::Wait,
            Some(asked) if asked.link == link => return LinkAnswer::GiveUp,
            // One refused from the start: where it came from must not be asked over and over.
            Some(_) if !self.source.has_served() => return LinkAnswer::GiveUp,
            _ => {}
        }
        cx.ask(HostAction::RefreshLink {
            refused: current.url.clone(),
        });
        self.asked = Some(Asked {
            link,
            url: current.url,
            waiting: true,
        });
        LinkAnswer::Wait
    }

    fn reset(&mut self) {
        self.asked = None;
    }
}

/// Whether what comes is put behind what is there already. Without parts all of it comes again.
fn goes_on(download: &Download) -> bool {
    let state::Transfer::Http(http) = &download.transfer else {
        return false;
    };
    let has_data = |block: &state::FileBlock| block.downloaded() > 0;
    http.details.streams_per_network.is_some() && http.blocks.iter().any(has_data)
}

impl Fetcher {
    pub fn new(services: &HttpServices, job: HttpJob) -> Self {
        let timings = services.timings.transfer;
        let source = Arc::new(Source::new(
            services.connector.clone(),
            services.limits.clone(),
            timings,
            job.url,
            job.browser,
            job.validators,
        ));
        let downloader = Downloader::new(DownloaderParts {
            sessions: Arc::new(HttpSessions(source.clone())),
            links: FreshLinks {
                source: source.clone(),
                asked: None,
            },
            limits: services.limits.clone(),
            handle: services.workers.clone(),
            timings,
            streams: job.streams,
            auto: AutoStreams::default(),
            file: job.file,
        });
        Self {
            source,
            downloader,
            begins: false,
        }
    }

    fn adopt(&self, link: NewLink) {
        self.source.set_link(link.url, link.browser, link.only);
    }
}

impl Transfer for Fetcher {
    fn reset(&mut self, run: Run) {
        self.downloader.reset(run);
        self.begins = true;
    }

    fn reconcile(&mut self, cx: &mut TransferCx) {
        let total = cx.download.info.total_bytes;
        self.source
            .set_total(Some(total).filter(|total| *total > 0));
        if std::mem::take(&mut self.begins) {
            self.source.begin(goes_on(cx.download));
        }
        self.downloader.reconcile(cx);
    }

    fn tick(&mut self, cx: &mut TransferCx) {
        self.downloader.tick(cx);
    }

    fn on_event(&mut self, event: WorkerEvent, cx: &mut TransferCx) {
        self.downloader.on_event(event, cx);
    }

    fn wake(&mut self, which: &NetworkFilter, reconnect: bool, cx: &mut TransferCx) {
        self.downloader.wake(which, reconnect, cx);
    }

    fn system_resumed(&mut self, cx: &mut TransferCx) {
        self.downloader.system_resumed(cx);
    }

    fn set_streams(&mut self, choice: Streams, cx: &mut TransferCx) -> Result<(), Error> {
        self.downloader.set_streams(choice, cx)
    }

    fn stop(&mut self, why: Stop, cx: &mut TransferCx) {
        self.downloader.stop(why, cx);
    }

    fn workers(&self) -> usize {
        self.downloader.workers()
    }
}

impl HttpTransfer for Fetcher {
    fn use_file(&mut self, file: Arc<PartialFile>) {
        self.downloader.use_file(file);
    }

    fn link_refreshed(&mut self, refused: &str, fresh: Option<NewLink>, cx: &mut TransferCx) {
        let found = fresh.is_some();
        if let Some(fresh) = fresh {
            self.adopt(fresh);
        }
        let asked = &mut self.downloader.links.asked;
        let Some(asked) = asked.as_mut().filter(|a| a.waiting && a.url == refused) else {
            return;
        };
        asked.waiting = false;
        self.downloader.link_answered(found, cx);
    }

    fn use_link(&mut self, link: NewLink) {
        self.adopt(link);
    }
}
