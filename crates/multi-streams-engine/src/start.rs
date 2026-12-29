//! Checking links, and starting downloads (02, 4.5).

use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use multi_streams_fsio::PartialFile;
use multi_streams_fsio::names::SafeFileName;
use multi_streams_fsio::space::ensure_space;
use multi_streams_transfer::plan::{PlanRequest, plan_download};
use multi_streams_types::engine::{LinkId, LinkRequest, Probed, engine_is_gone};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::{DownloadId, NetworkId};
use multi_streams_types::layout::plan_blocks;
use multi_streams_types::protocol::Direction;
use multi_streams_types::state::{
    Download, DownloadInfo, DownloadNetwork, DownloadStatus, HttpDetails, HttpTransfer, Probe,
    ProbeSource, StartRequest, StartSource, Transfer,
};
use url::Url;

use crate::browser;
use crate::core::{Core, Runtime, refused};

const NOT_A_FILE: &str = "That isn’t a link to a file";

pub(crate) fn not_a_file() -> Error {
    Error::new(ErrorKind::InvalidRequest, NOT_A_FILE)
}

/// Whether a link is one of the web's, with a host.
pub(crate) fn web_link(link: &str) -> Option<Url> {
    let url = Url::parse(link).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.host().is_some()).then_some(url)
}

/// An ETag without what differs between servers that send the same bytes: the mark of a weak one,
/// the quotes, and what some add for a compressed copy.
fn plain_etag(etag: &str) -> &str {
    let etag = etag.trim();
    let etag = match etag.get(..2) {
        Some("W/" | "w/") => &etag[2..],
        _ => etag,
    };
    let inner = etag.strip_prefix('"').and_then(|e| e.strip_suffix('"'));
    let etag = inner.unwrap_or(etag);
    let ends = ["gzip", "br", "deflate", "zstd"].iter().find_map(|kind| {
        let at = etag.len().checked_sub(kind.len() + 1)?;
        let end = etag.get(at..)?;
        let is_one = end.starts_with(['-', ';']) && end[1..].eq_ignore_ascii_case(kind);
        is_one.then_some(at)
    });
    &etag[..ends.unwrap_or(etag.len())]
}

fn strong_etag(etag: Option<&String>) -> Option<&str> {
    let etag = etag?;
    let is_weak = matches!(etag.trim().get(..2), Some("W/" | "w/"));
    (!is_weak).then(|| plain_etag(etag))
}

/// The folders of `folder` that aren't there yet, innermost first. Blocks.
fn missing_folders(folder: &Path) -> Vec<PathBuf> {
    let missing = folder.ancestors().take_while(|folder| !folder.exists());
    missing.map(Path::to_owned).collect()
}

impl Core {
    pub async fn probe(self: &Rc<Self>, link: LinkRequest) -> Result<Probed, Error> {
        if web_link(&link.url).is_none() {
            return Err(not_a_file());
        }
        check_browser(link.browser.as_ref())?;
        let probe = self.http.probe(link).await?;
        let failed_match = self.failed_match(&probe);
        Ok(Probed {
            probe,
            failed_match,
        })
    }

    /// A failed download that this link seems to lead to the same file as. Only a suggestion: if
    /// the user takes it, the bytes are compared.
    pub fn failed_match(&self, probe: &Probe) -> Option<DownloadId> {
        let etag = strong_etag(probe.validators.etag.as_ref())?;
        let total = probe.total_bytes.filter(|total| *total > 0)?;
        if probe.source != ProbeSource::Http {
            return None;
        }
        let state = self.state();
        let mut failed = state.downloads.values().filter(|rt| rt.is_retryable());
        let same = failed.find(|rt| {
            let Some(request) = &rt.request else {
                return false;
            };
            let StartSource::Http(source) = &request.source else {
                return false;
            };
            rt.download.info.total_bytes == total
                && request.suggested_file_name == probe.suggested_file_name
                && strong_etag(source.validators.etag.as_ref()) == Some(etag)
        });
        same.map(|rt| rt.download.id())
    }

    pub async fn start(
        self: &Rc<Self>,
        request: StartRequest,
        link: Option<LinkId>,
    ) -> Result<DownloadId, Error> {
        match link {
            Some(link) => self.start_from_link(request, link).await,
            None => self.start_download(request).await,
        }
    }

    pub async fn start_download(
        self: &Rc<Self>,
        mut request: StartRequest,
    ) -> Result<DownloadId, Error> {
        let StartSource::Http(source) = &mut request.source else {
            return Err(refused(
                "This version of Multi Streams can only download from the web so far.",
            ));
        };
        let host = web_link(&request.url).ok_or_else(not_a_file)?;
        source.requested_url = source
            .requested_url
            .take()
            .filter(|l| web_link(l).is_some());
        check_browser(source.browser.as_ref())?;
        if !request.destination_dir.is_absolute() {
            return Err(refused("Choose a folder to save the download in."));
        }
        let source = source.clone();

        let usable = self.unless_quitting(self.usable_networks(&host, &request.networks));
        let mut usable = usable.await.ok_or_else(engine_is_gone)??;
        let total_bytes = request.total_bytes;
        let is_splittable = source.supports_ranges && total_bytes > 0;
        if !is_splittable {
            // It is one request, and that goes over one network.
            usable.truncate(1);
        }
        let plan = plan_download(&PlanRequest {
            total_bytes,
            splittable: is_splittable,
            network_count: usable.len(),
            max_block_bytes: None,
        });
        // First, as the blocks of an absurd size take hundreds of megabytes.
        let folder = request.destination_dir.clone();
        self.disk(move || ensure_space(&folder, total_bytes))
            .await?;
        let blocks = plan_blocks(total_bytes, plan.block_size)
            .ok_or_else(|| Error::other("The server gives a size that can’t be right."))?;

        let id = new_id()?;
        let folder = request.destination_dir.clone();
        let name = SafeFileName::new(&request.suggested_file_name);
        let file = self
            .disk(move || reserve(&folder, &name, total_bytes))
            .await?;

        // From here to the end of the borrow nothing else runs. Others may have started meanwhile,
        // so only now is it known whether there is room.
        let wall = self.wall();
        let present = self.monitor.current().unwrap_or_default();
        if !present.iter().any(|network| usable.contains(&network.id)) {
            // It would be taken up over one that nobody picked.
            self.disk(move || file.discard()).await?;
            return Err(refused(
                "The network you picked isn’t there any more. Pick another and try again.",
            ));
        }
        let networks = present.iter();
        let networks = networks.map(|n| DownloadNetwork::new(n, usable.contains(&n.id)));
        let destination = file.destination();
        let name = destination.file_name().unwrap_or_default();
        let info = DownloadInfo {
            id,
            direction: Direction::Download,
            url: request.url.clone(),
            file_name: name.to_string_lossy().into_owned(),
            total_bytes,
            bytes_downloaded: 0,
            bytes_sent: 0,
            speed: 0.0,
            time_left_seconds: None,
            status: DownloadStatus::Paused { since: wall },
            started_at: wall,
            total_paused_ms: 0,
            failed_at: None,
            scheduled: false,
            networks: networks.collect(),
            speed_history: Default::default(),
            peak_speed: None,
            destination_path: Some(destination),
        };
        let from_browser = source.browser.as_ref();
        let details = HttpDetails {
            requested_url: source.requested_url.clone(),
            block_size: plan.block_size,
            streams_per_network: is_splittable.then_some(source.streams),
            from_browser: from_browser.map(|b| b.name.clone().unwrap_or("your browser".into())),
            ..HttpDetails::default()
        };
        let transfer = Transfer::Http(HttpTransfer {
            details,
            streams: Vec::new(),
            blocks,
        });
        let download = Download {
            info,
            transfer,
            seq: 0,
        };
        let mut runtime = Runtime::new(download, request, file.path().to_owned());
        runtime.identity = Some(*file.identity());
        let file = Arc::new(file);
        runtime.file = Some(file.clone());
        let is_too_late = {
            let mut state = self.state();
            let is_too_late = state.is_suspending || state.is_broken;
            if !is_too_late {
                state.downloads.insert(id, runtime);
            }
            is_too_late
        };
        if is_too_late {
            self.disk(move || file.discard()).await?;
            return Err(engine_is_gone());
        }
        drop(file);
        crate::step::step("start: reserved");
        let has_room = self.has_room(&self.state());
        if has_room {
            self.take_up(id);
        } else {
            self.enqueue(id, false);
        }
        self.push(id);
        // It is saved before its first request.
        self.save_now(id).await;
        if has_room {
            self.look_after(id);
        } else {
            self.let_go_of_file(id).await;
            // Its turn may have come while it was saved.
            self.pump();
        }
        Ok(id)
    }

    /// Those of `picked` that are there and can reach the server.
    async fn usable_networks(
        &self,
        link: &Url,
        picked: &[NetworkId],
    ) -> Result<Vec<NetworkId>, Error> {
        self.refresh_networks().await;
        let present = self.monitor.current().unwrap_or_default();
        let picked = present.iter().filter(|n| picked.contains(&n.id));
        let picked: Vec<_> = picked.map(|n| n.id.clone()).collect();
        if picked.is_empty() {
            return Err(refused("Select at least one network"));
        }
        let host = link.host_str().unwrap_or_default();
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        let connector = self.parts.connector.clone();
        let deadline = Instant::now() + self.parts.timings.http.transfer.stall;
        // Sockets and names belong to the workers' runtime.
        let looking = self
            .workers
            .spawn(async move { connector.compatible(&host, &picked, deadline).await });
        match looking.await {
            Ok(usable) => Ok(usable?),
            Err(_) => Err(Error::other("Looking the server up broke off")),
        }
    }
}

fn check_browser(
    browser: Option<&multi_streams_types::state::BrowserContext>,
) -> Result<(), Error> {
    if browser.is_none_or(browser::is_usable) {
        return Ok(());
    }
    Err(refused(
        "The browser’s details for this download couldn’t be read.",
    ))
}

/// Takes a name for the file. If that fails nothing is left behind, not even an empty folder.
fn reserve(folder: &Path, name: &SafeFileName, total_bytes: u64) -> Result<PartialFile, Error> {
    ensure_space(folder, total_bytes)?;
    let made = missing_folders(folder);
    let file = PartialFile::reserve(folder, name);
    if file.is_err() {
        for folder in made {
            // Only an empty one goes.
            if fs::remove_dir(folder).is_err() {
                break;
            }
        }
    }
    file
}

pub(crate) fn random_bytes() -> Result<[u8; 16], Error> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|_| Error::other("Windows gave no random numbers"))?;
    Ok(bytes)
}

pub(crate) fn new_id() -> Result<DownloadId, Error> {
    random_bytes().map(DownloadId::from_random_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etags_are_compared_without_what_servers_add() {
        for etag in [
            "\"abc\"",
            "W/\"abc\"",
            "abc",
            " \"abc-gzip\" ",
            "\"abc;br\"",
        ] {
            assert_eq!(plain_etag(etag), "abc", "{etag}");
        }
        assert_eq!(plain_etag("\"é-gzip\""), "é");
        assert_eq!(plain_etag("\"gzip\""), "gzip");
        assert_eq!(strong_etag(Some(&"W/\"abc\"".to_owned())), None);
        assert_eq!(strong_etag(Some(&"\"abc\"".to_owned())), Some("abc"));
    }

    #[test]
    fn only_web_links_with_a_host_are_taken() {
        assert!(web_link("HTTPS://example.com/a").is_some());
        for link in [
            "ftp://h/a",
            "file:///C:/a",
            "magnet:?xt=1",
            "http://",
            "a.zip",
        ] {
            assert!(web_link(link).is_none(), "{link}");
        }
    }
}
