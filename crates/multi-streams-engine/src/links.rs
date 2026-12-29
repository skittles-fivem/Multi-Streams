//! Links that wait for the user (02, 13.3): those that the desktop hands over, and those of the
//! browser that didn't start by themselves.

use std::path::Path;
use std::rc::Rc;

use multi_streams_store::WaitingDownload;
use multi_streams_types::engine::{Change, LinkId, OfferedLink, PendingLink};
use multi_streams_types::error::Error;
use multi_streams_types::ids::DownloadId;
use multi_streams_types::state::{BrowserContext, StartRequest, StartSource};

use crate::bridge::Found;
use crate::core::{Core, State, refused};
use crate::relink::NewSource;

/// More than anyone would open, but a page or program could go on and on.
const MOST: usize = 100;

/// A waiting link, with what the window must not have.
pub(crate) struct WaitingLink {
    shown: PendingLink,
    browser: Option<BrowserContext>,
    /// It is being started, or given to a download.
    is_in_use: bool,
}

impl WaitingLink {
    /// As it is saved. `None` for one that didn't come from the browser.
    fn saved(&self) -> Option<WaitingDownload> {
        Some(WaitingDownload {
            url: self.shown.url.clone(),
            probe: self.shown.probe.clone()?,
            problem: self.shown.problem.clone(),
            browser: self.browser.clone(),
            signed_in_to: self.shown.signed_in_to.clone(),
        })
    }
}

fn no_longer_waiting() -> Error {
    refused("That download is no longer waiting.")
}

/// Whether a link is one to take: a magnet link, or the full path of a .torrent or .nzb file that
/// is there. Blocks.
fn is_acceptable(link: &str) -> bool {
    let is_magnet = link
        .get(..8)
        .is_some_and(|start| start.eq_ignore_ascii_case("magnet:?"));
    if is_magnet {
        return true;
    }
    let path = Path::new(link);
    let extension = path.extension().and_then(|extension| extension.to_str());
    let is_known = extension.is_some_and(|extension| {
        ["torrent", "nzb"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    });
    is_known && path.is_absolute() && path.is_file()
}

impl Core {
    pub async fn offer_link(&self, link: OfferedLink) -> Result<Option<LinkId>, Error> {
        let OfferedLink(url) = link;
        let look = self.disk(move || Ok(is_acceptable(&url).then_some(url)));
        let Some(url) = look.await? else {
            return Ok(None);
        };
        if self.has_most_links() {
            return Ok(None);
        }
        let link = |id| PendingLink {
            id,
            url,
            probe: None,
            problem: None,
            from_browser: None,
            signed_in_to: None,
            failed_match: None,
        };
        Ok(Some(self.wait_for_user(link, None)))
    }

    pub fn has_most_links(&self) -> bool {
        self.state().links.len() >= MOST
    }

    /// One from the browser, which has let go of it. So it is kept however many there are.
    /// Saved before the browser hears that it is safe here.
    pub async fn keep_link(&self, found: Found, problem: Option<Error>) {
        self.show_browsers(found.waiting(problem));
        self.save_links().await;
    }

    /// Has a link on the disk while it is being started, though it doesn't wait for the user. False
    /// if it couldn't be saved.
    pub async fn hold_link(&self, found: &Found) -> (LinkId, bool) {
        // How it will show if the app ends before that is through.
        let problem = Error::other("Multi Streams closed before it could start this download.");
        let id = {
            let mut state = self.state();
            let id = state.new_link();
            let held = found.clone().waiting(Some(problem));
            state.starting.push((id, held));
            id
        };
        (id, self.save_links().await)
    }

    /// It is a download now, or waits for the user, or went back to the browser.
    pub async fn let_go_of_link(&self, id: LinkId) {
        self.state().starting.retain(|(held, _)| *held != id);
        self.save_links().await;
    }

    /// It didn't start, so now it does wait for the user.
    pub async fn offer_held_link(&self, id: LinkId, problem: Error) {
        let held = {
            let mut state = self.state();
            let at = state.starting.iter().position(|(held, _)| *held == id);
            at.map(|at| state.starting.remove(at).1)
        };
        if let Some(held) = held {
            self.show_browsers(WaitingDownload {
                problem: Some(problem),
                ..held
            });
            self.save_links().await;
        }
    }

    /// Those that still waited when the app ended.
    pub fn restore_links(&self, waiting: Vec<WaitingDownload>) {
        for download in waiting {
            self.show_browsers(download);
        }
    }

    fn show_browsers(&self, download: WaitingDownload) {
        let WaitingDownload {
            url,
            probe,
            problem,
            browser,
            signed_in_to,
        } = download;
        let failed_match = self.failed_match(&probe);
        let name = browser.as_ref().map(|browser| browser.name.clone());
        let link = |id| PendingLink {
            id,
            url,
            probe: Some(probe),
            problem,
            from_browser: name.map(|name| name.unwrap_or("your browser".into())),
            signed_in_to,
            failed_match,
        };
        self.wait_for_user(link, browser);
    }

    /// Keeps the browser's links on the disk, as nobody else has them. After each change: those that
    /// come while one is being saved are then saved together. False if it failed.
    async fn save_links(&self) -> bool {
        let change = {
            let mut state = self.state();
            state.links_changes += 1;
            state.links_changes
        };
        let _turn = self.links_turn.lock().await;
        let (up_to, waiting) = {
            let state = self.state();
            if state.is_broken {
                return false;
            }
            if state.links_saved >= change {
                return true;
            }
            let starting = state.starting.iter().map(|(_, held)| held.clone());
            let waiting = state.links.iter().filter_map(WaitingLink::saved);
            let all: Vec<_> = waiting.chain(starting).collect();
            (state.links_changes, all)
        };
        let store = self.store.clone();
        match self.disk(move || store.waiting.save(&waiting)).await {
            Ok(()) => {
                self.state().links_saved = up_to;
                true
            }
            Err(error) => {
                self.log(format!("Links that wait couldn't be saved: {error}"));
                false
            }
        }
    }

    fn wait_for_user(
        &self,
        link: impl FnOnce(LinkId) -> PendingLink,
        browser: Option<BrowserContext>,
    ) -> LinkId {
        let id = {
            let mut state = self.state();
            let id = state.new_link();
            state.links.push(WaitingLink {
                shown: link(id),
                browser,
                is_in_use: false,
            });
            id
        };
        self.show_links();
        id
    }

    fn show_links(&self) {
        let links = self.state().shown_links();
        self.hub.change(Change::Links(links));
    }

    pub async fn drop_link(&self, id: LinkId) {
        self.state().links.retain(|link| link.shown.id != id);
        self.show_links();
        self.save_links().await;
    }

    /// Takes a link into use, so that it can't be used twice. It stays until [`Self::drop_link`],
    /// or can be used again after [`Self::release_link`].
    fn use_link<T>(
        &self,
        id: LinkId,
        read: impl FnOnce(&WaitingLink) -> Option<T>,
    ) -> Result<T, Error> {
        let mut state = self.state();
        let link = state.links.iter_mut().find(|link| link.shown.id == id);
        let link = link.ok_or_else(no_longer_waiting)?;
        if link.is_in_use {
            return Err(refused("That download is being started already."));
        }
        let read = read(link).ok_or_else(no_longer_waiting)?;
        link.is_in_use = true;
        Ok(read)
    }

    /// After what it was used for: then it is over, or as before.
    async fn release_link(&self, id: LinkId, is_over: bool) {
        if is_over {
            self.drop_link(id).await;
            return;
        }
        let mut state = self.state();
        if let Some(link) = state.links.iter_mut().find(|link| link.shown.id == id) {
            link.is_in_use = false;
        }
    }

    /// Starts a download from a waiting link, with its sign-in.
    pub async fn start_from_link(
        self: &Rc<Self>,
        mut request: StartRequest,
        id: LinkId,
    ) -> Result<DownloadId, Error> {
        let browser = self.use_link(id, |link| Some(link.browser.clone()))?;
        if let StartSource::Http(source) = &mut request.source {
            // The window never has it. Each cookie still only goes where it belongs.
            source.browser = source.browser.take().or(browser);
        }
        let started = self.start_download(request).await;
        self.release_link(id, started.is_ok()).await;
        started
    }

    /// Goes on with a failed download from a waiting link, if the bytes are the same. It isn't looked
    /// at again: that could use it up.
    pub async fn resume_from_link(
        self: &Rc<Self>,
        link: LinkId,
        id: DownloadId,
    ) -> Result<(), Error> {
        let source = self.use_link(link, |link| {
            Some(NewSource::Checked {
                probe: Box::new(link.shown.probe.clone()?),
                browser: link.browser.clone(),
            })
        })?;
        let resumed = self.relink(id, source, false).await;
        self.release_link(link, resumed.is_ok()).await;
        resumed
    }
}

impl State {
    fn new_link(&mut self) -> LinkId {
        let id = LinkId(self.next_link);
        self.next_link += 1;
        id
    }

    pub fn shown_links(&self) -> Vec<PendingLink> {
        self.links.iter().map(|link| link.shown.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::folder::TestFolder;
    use std::fs;

    #[test]
    fn only_magnets_and_files_that_are_there_are_taken() {
        let folder = TestFolder::new();
        let path = |name: &str| folder.join(name).to_str().unwrap().to_owned();
        for name in ["ein Größe.TORRENT", "a.nzb", "a.txt"] {
            fs::write(folder.join(name), "").unwrap();
        }
        fs::create_dir(folder.join("folder.torrent")).unwrap();
        assert!(is_acceptable("MAGNET:?xt=urn:btih:1"));
        assert!(is_acceptable(&path("ein Größe.TORRENT")));
        assert!(is_acceptable(&path("a.nzb")));
        for link in [
            &path("a.txt"),
            &path("gone.torrent"),
            &path("folder.torrent"),
            "a.nzb",
            "https://example.com/a.torrent",
            "multistreams://open",
            "--flag",
            "",
        ] {
            assert!(!is_acceptable(link), "{link}");
        }
    }
}
