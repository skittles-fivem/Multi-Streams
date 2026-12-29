//! Downloads the browser hands over (06, A). The extension speaks to the bridge, which is here told
//! what the engine makes of it.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use multi_streams_bridge::{Host, Offer};
use multi_streams_fsio::names::SafeFileName;
use multi_streams_http::is_signed_in;
use multi_streams_store::WaitingDownload;
use multi_streams_types::engine::{BrowserAccess, Change, LinkRequest, engine_is_gone};
use multi_streams_types::error::Error;
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::settings::SettingsPatch;
use multi_streams_types::state::{
    BrowserContext, HttpSource, Probe, ProbeSource, StartRequest, StartSource, Streams,
};
use tokio::sync::{mpsc, oneshot};

use crate::actor::Message;
use crate::core::{Core, refused};
use crate::relink::NewSource;
use crate::start::web_link;

/// How often the ports are tried again while other programs have them: one may be another copy of the
/// app that is just quitting.
const TRY_AGAIN: Duration = Duration::from_secs(10);

/// How long quitting waits for links the browser has just let go of to be saved as downloads.
const LAST_LINKS: Duration = Duration::from_secs(1);

/// Whose names the browser keeps back until the user has agreed, however the file came. Programs load
/// such a file from their own folder without being told to, so it must not lie there by itself.
const ASKED_ABOUT: [&str; 1] = [".dll"];

/// A link from the browser that was looked at. The probe is all there will be: some links work once.
#[derive(Clone)]
pub(crate) struct Found {
    pub url: String,
    pub probe: Probe,
    pub browser: Option<BrowserContext>,
    pub signed_in_to: Option<String>,
}

impl Found {
    pub fn waiting(self, problem: Option<Error>) -> WaitingDownload {
        WaitingDownload {
            url: self.url,
            probe: self.probe,
            problem,
            browser: self.browser,
            signed_in_to: self.signed_in_to,
        }
    }
}

/// What the bridge asks of the engine's thread.
pub(crate) enum Asked {
    IsHere,
    Look(Box<Offer>, oneshot::Sender<Result<Found, String>>),
    Take(Box<Found>, oneshot::Sender<bool>),
}

/// The engine as the bridge has it.
struct Browser(mpsc::UnboundedSender<Message>);

impl Browser {
    fn ask<T>(&self, ask: impl FnOnce(oneshot::Sender<T>) -> Asked) -> oneshot::Receiver<T> {
        let (answer, answered) = oneshot::channel();
        // Once the engine is gone the answer is dropped, which says so.
        let _ = self.0.send(Message::Browser(ask(answer)));
        answered
    }
}

impl Host for Browser {
    type Found = Found;

    fn extension_is_here(&self) {
        let _ = self.0.send(Message::Browser(Asked::IsHere));
    }

    fn look(&self, offer: Offer) -> BoxFuture<'static, Result<Found, String>> {
        let found = self.ask(|answer| Asked::Look(Box::new(offer), answer));
        Box::pin(async move {
            let gone = |_| Err(engine_is_gone().user_text().to_owned());
            found.await.unwrap_or_else(gone)
        })
    }

    fn take(&self, found: Found) -> BoxFuture<'static, bool> {
        let taken = self.ask(|answer| Asked::Take(Box::new(found), answer));
        Box::pin(async move { taken.await.unwrap_or(false) })
    }
}

/// The site the user is signed in to, if that is what the sign-in is for: the page's, as the file
/// itself may come from a host nobody has heard of.
fn signed_in_to(offer: &Offer, probe: &Probe) -> Option<String> {
    let browser = offer.browser.as_ref()?;
    if !is_signed_in(&probe.final_url, browser) {
        return None;
    }
    let pages = [&offer.page_url, &browser.referer].into_iter().flatten();
    let page = pages.chain([&probe.final_url]).next()?;
    web_link(page)?.host_str().map(str::to_owned)
}

fn is_page(kind: &str) -> bool {
    let kind = kind.split(';').next().unwrap_or_default().trim();
    let pages = ["text/html", "application/xhtml+xml"];
    pages.iter().any(|page| kind.eq_ignore_ascii_case(page))
}

fn ends_with(name: &str, endings: &[&str]) -> bool {
    let name = name.to_ascii_lowercase();
    endings.iter().any(|ending| name.ends_with(ending))
}

/// Why the app would get something else than the browser has begun to receive. A sign-in the app can't
/// repeat, a link that has run out by now: many sites then answer with a page, as if all were well.
fn difference(offer: &Offer, probe: &Probe) -> Option<&'static str> {
    let expects_page = match (&offer.mime_type, &offer.file_name) {
        (Some(kind), _) => is_page(kind),
        (None, Some(name)) => ends_with(name, &[".html", ".htm", ".xhtml", ".xht"]),
        // From the menu, where the browser knows no more than the link.
        (None, None) => true,
    };
    if !expects_page && probe.content_type.as_deref().is_some_and(is_page) {
        return Some("The site gave Multi Streams a web page in place of the file.");
    }
    let sizes = offer.total_bytes.zip(probe.total_bytes);
    (sizes.is_some_and(|(browsers, ours)| browsers != ours))
        .then_some("The site gave Multi Streams another file than the browser.")
}

impl Core {
    // --- being reached --------------------------------------------------------------------------

    /// Listens for the extension until the app quits.
    pub async fn listen_for_browser(self: Rc<Self>, line: mpsc::UnboundedSender<Message>) {
        let ports = &self.parts.browser_ports;
        if ports.is_empty() {
            return;
        }
        let browser = Arc::new(Browser(line));
        let version = env!("CARGO_PKG_VERSION");
        let mut quitting = self.quitting.subscribe();
        while !self.is_ending() {
            let opened = {
                // Sockets belong to the workers' runtime.
                let _workers = self.workers.enter();
                let timings = self.parts.timings.browser;
                multi_streams_bridge::open(browser.clone(), ports, version, timings)
            };
            match opened {
                Ok(bridge) => {
                    let port = bridge.port();
                    self.state().bridge = Some(bridge);
                    self.show_access(BrowserAccess::Open { port });
                    return;
                }
                Err(error) => {
                    if self.state().browser_access != BrowserAccess::PortsTaken {
                        self.log(format!(
                            "The browser can't reach the app, as ports {ports:?} are taken: {error}"
                        ));
                    }
                    self.show_access(BrowserAccess::PortsTaken);
                }
            }
            tokio::select! {
                () = tokio::time::sleep(TRY_AGAIN) => {}
                _ = quitting.wait_for(|quitting| *quitting) => return,
            }
        }
    }

    fn show_access(&self, access: BrowserAccess) {
        let before = std::mem::replace(&mut self.state().browser_access, access);
        if before != access {
            self.hub.change(Change::Browser(access));
        }
    }

    fn is_ending(&self) -> bool {
        let state = self.state();
        state.is_leaving || state.is_suspending || state.is_broken
    }

    /// The browser keeps its downloads from here on. Those it has let go of already are saved first,
    /// as nobody else has them.
    pub async fn leave_browser(&self) {
        let bridge = {
            let mut state = self.state();
            state.is_leaving = true;
            state.bridge.take()
        };
        if let Some(bridge) = bridge {
            bridge.stop();
        }
        self.show_access(BrowserAccess::Closed);
        let taken_in = async {
            loop {
                let settled = self.settled.notified();
                let is_done = {
                    let state = self.state();
                    state.links_under_way == 0 || state.is_broken
                };
                if is_done {
                    return;
                }
                settled.await;
            }
        };
        if tokio::time::timeout(LAST_LINKS, taken_in).await.is_err() {
            self.log("Quit while downloads from the browser were still being started");
        }
    }

    // --- being asked ----------------------------------------------------------------------------

    pub fn browser_asks(self: &Rc<Self>, asked: Asked) {
        match asked {
            Asked::IsHere => self.note_extension(),
            Asked::Look(offer, mut answer) => {
                let core = self.clone();
                self.spawn(async move {
                    let found = tokio::select! {
                        found = core.look_at_offer(*offer) => found,
                        // The browser went, or its time is up.
                        () = answer.closed() => return,
                    };
                    let _ = answer.send(found.map_err(|error| error.user_text().to_owned()));
                });
            }
            Asked::Take(found, answer) => {
                {
                    let mut state = self.state();
                    if state.is_suspending || state.is_broken {
                        let _ = answer.send(false);
                        return;
                    }
                    state.links_under_way += 1;
                }
                let core = self.clone();
                self.spawn(async move {
                    core.take_in(*found, answer).await;
                    core.state().links_under_way -= 1;
                    core.settled.notify_waiters();
                });
            }
        }
    }

    /// Remembers that there is an extension, the first time it is heard of.
    fn note_extension(self: &Rc<Self>) {
        {
            let mut state = self.state();
            let is_known = state.settings.browser_extension_used || state.is_noting_extension;
            if is_known || state.is_suspending || state.is_broken {
                return;
            }
            state.is_noting_extension = true;
        }
        let core = self.clone();
        self.spawn(async move {
            let patch = SettingsPatch {
                browser_extension_used: Some(true),
                ..SettingsPatch::default()
            };
            // If it fails, the extension soon asks again.
            let _ = core.update_settings(patch).await;
            core.state().is_noting_extension = false;
        });
    }

    async fn look_at_offer(self: &Rc<Self>, offer: Offer) -> Result<Found, Error> {
        if self.is_ending() {
            return Err(engine_is_gone());
        }
        if self.has_most_links() {
            return Err(refused("Too many links are waiting in Multi Streams."));
        }
        let link = LinkRequest {
            url: offer.url.clone(),
            browser: offer.browser.clone(),
        };
        let mut probe = self.probe(link).await?.probe;
        if probe.source != ProbeSource::Http {
            return Err(crate::start::not_a_file());
        }
        let least = offer.min_bytes.unwrap_or(0);
        if probe.total_bytes.is_some_and(|bytes| bytes < least) {
            return Err(refused("It’s smaller than the smallest file to take."));
        }
        if let Some(difference) = difference(&offer, &probe) {
            return Err(refused(difference));
        }
        let signed_in_to = signed_in_to(&offer, &probe);
        if let Some(name) = &offer.file_name {
            // Most often it is the server's, so it gets the same care.
            probe.suggested_file_name = SafeFileName::from_server(name).into_string();
        }
        if ends_with(&probe.suggested_file_name, &ASKED_ABOUT) {
            return Err(refused(
                "The browser asks you about files of this kind before it keeps them.",
            ));
        }
        Ok(Found {
            url: offer.url,
            probe,
            browser: offer.browser,
            signed_in_to,
        })
    }

    /// The browser's own copy is gone. The answer is false if the app can't answer for the link: it
    /// is quitting.
    async fn take_in(self: &Rc<Self>, found: Found, answer: oneshot::Sender<bool>) {
        let (starts, were_lost) = {
            let settings = &self.state().settings;
            (settings.start_from_browser, settings.were_lost)
        };
        if !starts || were_lost {
            // They may have had a proxy or a data limit for the networks.
            let problem = were_lost.then(|| {
                Error::other(
                    "Multi Streams lost its settings, so it asks before it starts anything. Press \
                     Save in Settings once they are right again.",
                )
            });
            self.keep_link(found, problem.filter(|_| starts)).await;
            let _ = answer.send(true);
            return;
        }
        // Starting can take long, with a server's name to look up and a disk to wake. The browser
        // waits only until the link can't be lost any more, whenever the app ends.
        let (id, is_saved) = self.hold_link(&found).await;
        let answer = match is_saved {
            true => {
                let _ = answer.send(true);
                None
            }
            false => Some(answer),
        };
        let started = self.start_by_itself(&found).await;
        let is_ending = {
            let state = self.state();
            state.is_suspending || state.is_broken
        };
        let is_safe = match started {
            Ok(()) => {
                self.let_go_of_link(id).await;
                true
            }
            Err(error) => {
                self.log(format!("A download from the browser didn't start: {error}"));
                if !is_ending {
                    self.offer_held_link(id, error).await;
                } else if answer.is_some() {
                    // The browser downloads it.
                    self.let_go_of_link(id).await;
                }
                !is_ending
            }
        };
        if let Some(answer) = answer {
            let _ = answer.send(is_safe);
        }
    }

    // --- starting by itself ---------------------------------------------------------------------

    async fn start_by_itself(self: &Rc<Self>, found: &Found) -> Result<(), Error> {
        if let Some(id) = self.failed_match(&found.probe) {
            // One without a byte on the disk has nothing that would prove it is the same file.
            let has_bytes = self.with(id, |rt| !rt.is_empty()) == Some(true);
            let source = NewSource::Checked {
                probe: Box::new(found.probe.clone()),
                browser: found.browser.clone(),
            };
            if has_bytes {
                match self.relink(id, source, false).await {
                    Ok(()) => return Ok(()),
                    Err(error) => self.log(format!(
                        "A download from the browser doesn't go on with {id}: {error}"
                    )),
                }
            }
        }
        let request = self.usual_request(found)?;
        self.start_download(request).await.map(drop)
    }

    /// As the New download form would start it with nothing changed there.
    fn usual_request(&self, found: &Found) -> Result<StartRequest, Error> {
        let probe = &found.probe;
        let total_bytes = probe.total_bytes.unwrap_or(0);
        let is_splittable = probe.supports_ranges && total_bytes > 0;
        let present = self.monitor.current().unwrap_or_default();
        let state = self.state();
        let settings = &state.settings;
        let usable = || present.iter().filter(|n| !self.is_used_up(&n.id));
        let set = &settings.network_preferences;
        let is_on = |id: &NetworkId| set.get(id).is_none_or(|set| !set.off);
        let mut networks: Vec<_> = usable().map(|n| n.id.clone()).filter(is_on).collect();
        if networks.is_empty() {
            // One always takes part.
            networks.extend(usable().next().map(|n| n.id.clone()));
        }
        if networks.is_empty() {
            return Err(refused(
                "No network can be used now. Connect one, or raise its data limit.",
            ));
        }
        if !is_splittable {
            networks.truncate(1);
        }
        let is_redirected = probe.final_url != probe.requested_url;
        Ok(StartRequest {
            url: probe.final_url.clone(),
            destination_dir: settings
                .folder_for_new(&self.parts.downloads_folder)
                .to_owned(),
            suggested_file_name: probe.suggested_file_name.clone(),
            total_bytes,
            networks,
            source: StartSource::Http(HttpSource {
                requested_url: is_redirected.then(|| probe.requested_url.clone()),
                supports_ranges: probe.supports_ranges,
                validators: probe.validators.clone(),
                streams: Streams::Auto,
                browser: found.browser.clone(),
            }),
        })
    }
}
