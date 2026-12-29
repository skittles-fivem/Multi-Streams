//! Giving a download another link to the same file (02, 4.13).

use std::rc::Rc;

use multi_streams_http::{NewLink, SameFile, SameFileRequest};
use multi_streams_types::engine::LinkRequest;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::DownloadId;
use multi_streams_types::progress::rewind_blocks;
use multi_streams_types::state::{
    BlockStatus, BrowserContext, DownloadNetwork, FileValidators, NetworkStatus, Probe,
    ProbeSource, StartSource, Transfer,
};
use multi_streams_types::transfer::RunId;

use crate::browser;
use crate::core::{Core, Runtime, Working, no_such_download, recount, refused};
use crate::start::{not_a_file, web_link};

/// How many whole blocks a forced link fetches again: a file that went wrong did so near where it
/// stopped.
const REWIND: usize = 4;

const CHANGED: &str = "The download changed while its new link was checked.";

/// What a download is to go on with.
pub(crate) enum NewSource {
    Link(LinkRequest),
    /// It was looked at already, and must not be again: some links work only once.
    Checked {
        probe: Box<Probe>,
        browser: Option<BrowserContext>,
    },
}

fn gigabytes(bytes: u64) -> String {
    format!("{:.2} GB", bytes as f64 / f64::from(1 << 30))
}

/// Whether a link may take the place of the one it has.
fn is_replaceable(runtime: &Runtime) -> bool {
    (runtime.is_paused() || runtime.is_retryable()) && runtime.cancel.is_none()
}

/// Whether that is the run under way.
fn is_live(runtime: &Runtime, run: RunId) -> bool {
    let is_same = runtime.run.as_ref().is_some_and(|live| live.id == run);
    is_same && runtime.is_running() && runtime.is_downloading()
}

impl Core {
    pub async fn relink(
        self: &Rc<Self>,
        id: DownloadId,
        link: NewSource,
        force: bool,
    ) -> Result<(), Error> {
        let must_pause = {
            let mut state = self.state();
            let runtime = state.downloads.get_mut(&id).ok_or_else(no_such_download)?;
            if runtime.is_upload() {
                return Err(refused("An upload has no link to replace."));
            }
            let is_for_good = matches!(
                runtime.status(),
                multi_streams_types::state::DownloadStatus::Failed {
                    resumable: false,
                    ..
                }
            );
            if is_for_good {
                return Err(refused("This download can’t resume. Start it again."));
            }
            let is_live = runtime.is_downloading() || runtime.is_queued();
            let must_pause = force && is_live && runtime.cancel.is_none();
            if !is_replaceable(runtime) && !must_pause {
                return Err(refused("Pause the download before replacing its link."));
            }
            if runtime.is_relinking {
                return Err(refused("A new link for this download is being checked."));
            }
            runtime.is_relinking = true;
            must_pause
        };
        let replaced = self.replace_link(id, link, force, must_pause).await;
        self.end_check(id, None);
        if let Err(error) = replaced {
            // It was opened to compare it.
            self.let_go_of_file(id).await;
            return Err(error);
        }
        self.resume(id, false)
    }

    /// The check of a link is over. A run that began meanwhile, and was refused too, has waited for
    /// that: the check wasn't for it, so nobody has answered it. `asked` is the run it was for.
    fn end_check(self: &Rc<Self>, id: DownloadId, asked: Option<RunId>) {
        let waiting = self.with(id, |rt| {
            rt.is_relinking = false;
            let (run, refused) = rt.refresh_waiting.take()?;
            (is_live(rt, run) && asked != Some(run)).then_some((run, refused))
        });
        if let Some((run, refused)) = waiting.flatten() {
            self.refresh_link(id, run, refused);
        }
    }

    async fn replace_link(
        self: &Rc<Self>,
        id: DownloadId,
        link: NewSource,
        force: bool,
        must_pause: bool,
    ) -> Result<(), Error> {
        if must_pause {
            self.pause(id, false);
        }
        // A link changes only between two runs.
        self.until_idle(id).await;
        if self.with(id, |rt| is_replaceable(rt)) != Some(true) {
            return Err(refused(
                "The download changed before its link could be replaced.",
            ));
        }
        let is_current = |rt: &Runtime| is_replaceable(rt) && !rt.is_busy;
        let new = self.adopt_link(id, link, force, is_current).await?;
        self.with(id, |rt| {
            if let Some(Working::Http(transfer)) = &mut rt.transfer {
                transfer.use_link(new);
            }
        });
        self.save_now(id).await;
        if force {
            self.push(id);
        }
        Ok(())
    }

    /// The server turned away the link of a running download: the one it was given at first is asked
    /// for a fresh one, once for all the streams that saw it.
    pub fn refresh_link(self: &Rc<Self>, id: DownloadId, run: RunId, refused_link: String) {
        enum Answer {
            Now(Option<NewLink>),
            Later(LinkRequest),
            /// The check under way answers for this one too, or [`Self::end_check`] asks again.
            UnderWay,
        }
        let answer = self.with(id, |rt| {
            let Some(request) = &rt.request else {
                return Answer::Now(None);
            };
            let StartSource::Http(source) = &request.source else {
                return Answer::Now(None);
            };
            if rt.is_relinking {
                rt.refresh_waiting = Some((run, refused_link.clone()));
                return Answer::UnderWay;
            }
            if request.url != refused_link {
                // It was replaced while this was on its way.
                return Answer::Now(Some(NewLink {
                    url: request.url.clone(),
                    browser: source.browser.clone(),
                    only: None,
                }));
            }
            match &source.requested_url {
                Some(first) if *first != refused_link => {
                    let link = LinkRequest {
                        url: first.clone(),
                        browser: source.browser.clone(),
                    };
                    rt.is_relinking = true;
                    Answer::Later(link)
                }
                _ => Answer::Now(None),
            }
        });
        let link = match answer {
            None | Some(Answer::UnderWay) => return,
            Some(Answer::Now(fresh)) => {
                self.call_http(id, |transfer, cx| {
                    transfer.link_refreshed(&refused_link, fresh, cx);
                });
                return;
            }
            Some(Answer::Later(link)) => link,
        };
        let core = self.clone();
        self.spawn(async move {
            let is_current = move |rt: &Runtime| is_live(rt, run);
            let adopted = core
                .adopt_link(id, NewSource::Link(link), false, is_current)
                .await;
            core.end_check(id, Some(run));
            let fresh = match adopted {
                // The same again: it is the link that is refused, not one that ran out.
                Ok(new) if new.url == refused_link => None,
                Ok(new) => Some(new),
                Err(error) => {
                    core.log(format!("The link of {id} could not be refreshed: {error}"));
                    None
                }
            };
            // The run it was for may be over, and then nobody waits.
            if core.with(id, |rt| is_current(rt)) != Some(true) {
                return;
            }
            if fresh.is_some() {
                core.save_later(id);
            }
            core.call_http(id, |transfer, cx| {
                transfer.link_refreshed(&refused_link, fresh, cx);
            });
        });
    }

    /// Makes a link the download's, once it is known to lead to the same file and the download is
    /// still as `is_current` wants it.
    async fn adopt_link(
        self: &Rc<Self>,
        id: DownloadId,
        link: NewSource,
        force: bool,
        is_current: impl Fn(&Runtime) -> bool,
    ) -> Result<NewLink, Error> {
        let (url, browser) = match &link {
            NewSource::Link(link) => (&link.url, &link.browser),
            NewSource::Checked { probe, browser } => (&probe.final_url, browser),
        };
        if web_link(url).is_none() {
            return Err(not_a_file());
        }
        if browser.as_ref().is_some_and(|b| !browser::is_usable(b)) {
            return Err(refused(
                "The browser’s details for this download couldn’t be read.",
            ));
        }
        let known = self.with(id, |rt| {
            let own = match rt.request.as_ref().map(|request| &request.source) {
                Some(StartSource::Http(source)) => source.browser.clone(),
                _ => None,
            };
            (own, rt.download.info.total_bytes, rt.is_splittable())
        });
        let (own_browser, total_bytes, is_splittable) = known.ok_or_else(no_such_download)?;
        // A fresh link from the same place usually needs the same sign-in.
        let browser = browser.clone().or(own_browser);
        let probe = match link {
            NewSource::Checked { probe, .. } => *probe,
            NewSource::Link(link) => {
                let link = LinkRequest {
                    url: link.url,
                    browser: browser.clone(),
                };
                self.http.probe(link).await?
            }
        };
        if probe.source != ProbeSource::Http {
            return Err(not_a_file());
        }
        let found = probe.total_bytes.unwrap_or(0);
        if found != total_bytes {
            return Err(refused(&format!(
                "That link is to a different file: {}, not {}",
                gigabytes(found),
                gigabytes(total_bytes)
            )));
        }
        if is_splittable && !probe.supports_ranges {
            return Err(refused(
                "This server doesn’t support resuming downloads. Try another link to the same file.",
            ));
        }
        if !force {
            // However alike the two are labelled: only the bytes prove anything.
            let link = LinkRequest {
                url: probe.final_url.clone(),
                browser: browser.clone(),
            };
            match self.compare(id, link, probe.validators.clone()).await? {
                SameFile::Same => {}
                SameFile::Different => {
                    return Err(refused(
                        "That link is to a different file: its bytes don’t match what’s downloaded.",
                    ));
                }
                SameFile::Unknown(error) => {
                    self.log(format!(
                        "The new link of {id} could not be compared: {error}"
                    ));
                    return Err(Error::new(
                        ErrorKind::Other,
                        "Multi Streams couldn’t check that link against what’s downloaded. Try again.",
                    ));
                }
            }
        }
        let adopted = self.with(id, |rt| {
            if !is_current(rt) {
                return None;
            }
            // With nothing on the disk there is nothing it could differ from: its labels count from
            // now on.
            let is_first = force || (rt.run.is_none() && rt.is_empty());
            let requested = web_link(&probe.requested_url).map(|_| probe.requested_url.clone());
            let request = rt.request.as_mut()?;
            request.url.clone_from(&probe.final_url);
            rt.download.info.url.clone_from(&probe.final_url);
            if let StartSource::Http(source) = &mut request.source {
                source.requested_url.clone_from(&requested);
                source.browser.clone_from(&browser);
                if is_first {
                    source.validators = probe.validators.clone();
                }
            }
            let is_splittable = rt.is_splittable();
            if let Transfer::Http(http) = &mut rt.download.transfer {
                http.details.requested_url = requested;
                if force && is_splittable {
                    rewind_blocks(&mut http.blocks, REWIND);
                    recount(&mut rt.download);
                }
            }
            Some(NewLink {
                url: probe.final_url,
                browser,
                only: is_first.then_some(probe.validators),
            })
        });
        adopted.flatten().ok_or_else(|| refused(CHANGED))
    }

    async fn compare(
        self: &Rc<Self>,
        id: DownloadId,
        link: LinkRequest,
        validators: FileValidators,
    ) -> Result<SameFile, Error> {
        let blocks = self.with(id, |rt| rt.blocks().to_vec());
        let mut blocks = blocks.ok_or_else(no_such_download)?;
        if blocks.iter().all(|block| block.downloaded() == 0) {
            return Ok(SameFile::Same);
        }
        for block in &mut blocks {
            if block.status == BlockStatus::Downloading {
                block.status = BlockStatus::Pending;
            }
        }
        self.refresh_networks().await;
        let present = self.monitor.current().unwrap_or_default();
        let network = self.with(id, |rt| {
            let may_be_used = |network: &&DownloadNetwork| {
                network.is_enabled()
                    && present.iter().any(|there| there.id == network.id)
                    && !self.is_used_up(&network.id)
            };
            let own = rt.download.info.networks.iter().filter(may_be_used);
            // One that has just failed only if there is no other.
            let has_failed = |network: &&DownloadNetwork| {
                matches!(
                    network.status,
                    NetworkStatus::Failed(_) | NetworkStatus::Unreachable
                )
            };
            own.min_by_key(has_failed).map(|network| network.id.clone())
        });
        let Some(network) = network.flatten() else {
            return Err(refused(
                "None of this download’s networks can be used now, so Multi Streams can’t check the link. Switch another one on for it.",
            ));
        };
        let file = match self.open_file(id).await {
            Ok(file) => file,
            Err(error) => return Ok(SameFile::Unknown(error)),
        };
        let total_bytes = self.with(id, |rt| rt.download.info.total_bytes);
        let request = SameFileRequest {
            link,
            validators,
            network,
            blocks,
            total_bytes: total_bytes.unwrap_or(0),
            file,
        };
        Ok(self.http.same_file(request).await)
    }
}
