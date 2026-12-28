//! Links that the desktop hands over (02, 13.3). None is ever started on its own.

use std::path::Path;

use multi_streams_types::engine::{Change, LinkId, OfferedLink, PendingLink};
use multi_streams_types::error::Error;

use crate::core::{Core, refused};

/// More than anyone would open, but a page or program could go on and on.
const MOST: usize = 100;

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
        let (id, links) = {
            let mut state = self.state();
            if state.links.len() >= MOST {
                return Ok(None);
            }
            let id = LinkId(state.next_link);
            state.next_link += 1;
            state.links.push(PendingLink {
                id,
                url,
                from_browser: None,
                signed_in_to: None,
                failed_match: None,
            });
            (id, state.links.clone())
        };
        self.hub.change(Change::Links(links));
        Ok(Some(id))
    }

    /// Only a web link picks up a download, and those come from the browser extension, which isn't
    /// built yet.
    pub fn resume_from_link(&self) -> Error {
        refused("That download is no longer waiting.")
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
