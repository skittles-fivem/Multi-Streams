//! What a launch makes of the downloads that were saved (02, 8.4).

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;

use multi_streams_fsio::identity_of;
use multi_streams_store::{FoundUpload, Manifest, SavedIdentity, UploadRecord};
use multi_streams_types::identity::FileIdentity;
use multi_streams_types::ids::DownloadId;
use multi_streams_types::progress::restore_blocks;
use multi_streams_types::protocol::Direction;
use multi_streams_types::state::{
    Details, Download, DownloadStatus, HttpTransfer, StartSource, Transfer,
};
use multi_streams_types::upload::UploadTransfer;

use crate::core::{Runtime, is_drive_there, partial_is_missing, partial_is_replaced, recount};
use crate::speeds::{clear_speeds, end_upload_streams};
use crate::uploads::UploadPart;

pub(crate) enum Restored {
    Download(Box<Seed>),
    /// Its numbers make no sense, and it can't be used. Nothing was deleted.
    Damaged(DownloadId),
    /// Another version's, which can use it. It stays as it is.
    NotOurs(DownloadId),
}

/// A [`Runtime`] to be. That one can't come from another thread.
pub(crate) struct Seed {
    manifest: Manifest,
    download: Download,
    identity: Option<FileIdentity>,
    is_unchecked: bool,
}

impl Seed {
    pub fn id(&self) -> DownloadId {
        self.download.id()
    }

    pub fn is_completed(&self) -> bool {
        matches!(self.download.info.status, DownloadStatus::Completed { .. })
    }

    pub fn into_runtime(self) -> Runtime {
        let Manifest {
            request,
            partial_path,
            publication,
            partial,
            ..
        } = self.manifest;
        let mut runtime = Runtime::new(self.download, request, partial_path);
        runtime.identity = self.identity.or(partial);
        runtime.is_unchecked = self.is_unchecked;
        runtime.publication = publication;
        runtime
    }
}

/// An upload as it was saved. It comes back paused, or in line if the schedule had started it. The
/// server is only asked once it goes on, and the source is looked at then too.
pub(crate) fn restore_upload(found: FoundUpload) -> Runtime {
    let UploadRecord {
        saved_at,
        info,
        details,
    } = found.record;
    let mut download = Download {
        info,
        transfer: Transfer::Upload(Box::new(UploadTransfer {
            details,
            streams: Vec::new(),
        })),
        seq: 0,
    };
    clear_speeds(&mut download);
    end_upload_streams(&mut download);
    let Transfer::Upload(upload) = &mut download.transfer else {
        unreachable!("it was made just now");
    };
    let details = &mut upload.details;
    let info = &mut download.info;
    let is_over = matches!(info.status, DownloadStatus::Completed { .. });
    if is_over {
        details.question = None;
    } else {
        info.speed_history.clear();
        // One that asks something waits for the answer, whatever the schedule says.
        let goes_on = info.scheduled && details.question.is_none();
        info.status = match info.status.clone() {
            DownloadStatus::Queued { place, since } if goes_on => {
                DownloadStatus::Queued { place, since }
            }
            DownloadStatus::Paused { since } if goes_on => DownloadStatus::Queued {
                place: info.started_at,
                since,
            },
            DownloadStatus::Downloading | DownloadStatus::Cancelled if goes_on => {
                DownloadStatus::Queued {
                    place: info.started_at,
                    since: saved_at,
                }
            }
            DownloadStatus::Queued { since, .. } | DownloadStatus::Paused { since } => {
                DownloadStatus::Paused { since }
            }
            DownloadStatus::Downloading | DownloadStatus::Cancelled => {
                DownloadStatus::Paused { since: saved_at }
            }
            other => other,
        };
    }
    if !matches!(info.status, DownloadStatus::Queued { .. }) {
        details.waiting = None;
    }
    let mut upload = UploadPart::new(found.plan, None);
    upload.plan_is_unsaved = found.plan_is_unsaved;
    upload.stopped = found.stopped;
    Runtime::new_upload(download, upload)
}

/// What is at a path.
enum Look {
    There {
        identity: FileIdentity,
        size: u64,
    },
    Gone,
    /// The drive isn't connected, or doesn't say.
    Unknown,
}

fn look(path: &Path) -> Look {
    let seen = identity_of(path).and_then(|identity| {
        let file = fs::symlink_metadata(path)?;
        if !file.is_file() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok((identity, file.len()))
    });
    match seen {
        Ok((identity, size)) => Look::There { identity, size },
        Err(error) if error.kind() == io::ErrorKind::NotFound && is_drive_there(path) => Look::Gone,
        Err(_) => Look::Unknown,
    }
}

/// Rebuilds one download from its manifest and what is on the disk. Changes nothing. Blocks.
pub(crate) fn restore(manifest: Manifest) -> Restored {
    let id = manifest.info.id;
    let (Details::Http(details), StartSource::Http(_), Direction::Download) = (
        &manifest.details,
        &manifest.request.source,
        manifest.info.direction,
    ) else {
        return Restored::NotOurs(id);
    };
    let Some(blocks) = restore_blocks(manifest.plan(), &manifest.progress) else {
        return Restored::Damaged(id);
    };
    let mut download = Download {
        info: manifest.info.clone(),
        transfer: Transfer::Http(HttpTransfer {
            details: details.clone(),
            streams: Vec::new(),
            blocks,
        }),
        seq: 0,
    };
    clear_speeds(&mut download);
    let mut place = None;
    let info = &mut download.info;
    match info.status {
        DownloadStatus::Queued {
            place: saved,
            since,
        } => {
            place = Some(saved);
            info.status = DownloadStatus::Paused { since };
        }
        DownloadStatus::Downloading | DownloadStatus::Cancelled => {
            info.status = DownloadStatus::Paused {
                since: manifest.saved_at,
            };
        }
        _ => {}
    }
    let mut seed = Seed {
        manifest,
        download,
        identity: None,
        is_unchecked: false,
    };
    if seed.is_completed() {
        return Restored::Download(Box::new(seed));
    }
    seed.download.info.speed_history.clear();
    seed.compare_with_disk();
    let info = &mut seed.download.info;
    if let DownloadStatus::Paused { since } = info.status
        && info.scheduled
    {
        info.status = DownloadStatus::Queued {
            place: place.unwrap_or(info.started_at),
            since,
        };
    }
    Restored::Download(Box::new(seed))
}

impl Seed {
    /// The manifest is from before the app ended, so the files have the last word. A failed one is
    /// looked at too: it can be resumed as well.
    fn compare_with_disk(&mut self) {
        if let DownloadStatus::Failed {
            error,
            resumable: false,
        } = &self.download.info.status
        {
            // Its folder may only have been away.
            if ![partial_is_missing(), partial_is_replaced()].contains(error) {
                return;
            }
            let info = &mut self.download.info;
            let since = info.stopped_at().unwrap_or(self.manifest.saved_at);
            info.status = DownloadStatus::Paused { since };
        }
        let partial = look(&self.manifest.partial_path);
        if self.take_up_published(&partial) {
            return;
        }
        let error = match partial {
            // Another's that has its name by now, the original app's for one, is neither written
            // to nor deleted.
            Look::There { identity, .. }
                if (self.manifest.partial).is_some_and(|own| own != identity) =>
            {
                partial_is_replaced()
            }
            Look::There { identity, size } => {
                self.identity = Some(identity);
                drop_unwritten(&mut self.download, size);
                return;
            }
            Look::Gone => partial_is_missing(),
            // It is compared once its drive is back.
            Look::Unknown => {
                self.is_unchecked = true;
                return;
            }
        };
        let saved_at = self.manifest.saved_at;
        self.download.info.fail(error, false, saved_at);
    }

    /// Whether the app ended after the finished file had got its name, but before that was saved.
    /// The file under that name must be the very one that was being written.
    fn take_up_published(&mut self, partial: &Look) -> bool {
        let Transfer::Http(http) = &self.download.transfer else {
            return false;
        };
        let info = &mut self.download.info;
        if !http.blocks.iter().all(|block| block.is_done()) {
            return false;
        }
        let publication = self.manifest.publication.as_ref();
        let path = publication.map(|publication| &publication.path);
        let Some(path) = path.or(info.destination_path.as_ref()) else {
            return false;
        };
        let Look::There { identity, size } = look(path) else {
            return false;
        };
        let expected = match info.total_bytes {
            0 => info.bytes_downloaded,
            total => total,
        };
        let is_same = match partial {
            Look::There { identity: own, .. } => identity == *own,
            Look::Gone | Look::Unknown => {
                let saved = publication.and_then(|publication| publication.identity);
                saved.is_some_and(|saved: SavedIdentity| saved.matches(&identity))
            }
        };
        if !is_same || size != expected {
            return false;
        }
        if let Some(name) = path.file_name() {
            info.file_name = name.to_string_lossy().into_owned();
        }
        info.destination_path = Some(path.clone());
        info.status = DownloadStatus::Completed {
            at: self.manifest.saved_at,
        };
        info.bytes_downloaded = expected;
        self.identity = Some(identity);
        true
    }
}

/// Fetches again whatever isn't in a file of `size` bytes, and anything that calls itself complete
/// without being so.
pub(crate) fn drop_unwritten(download: &mut Download, size: u64) {
    let Transfer::Http(http) = &mut download.transfer else {
        return;
    };
    for block in &mut http.blocks {
        let written = block.downloaded();
        let end = block.range.first().saturating_add(written);
        // One without an end can't be checked, so it starts over.
        let length = block.size().unwrap_or(0);
        if (written > 0 && end > size) || (block.is_completed() && written != length) {
            block.reset();
        }
    }
    recount(download);
}

/// Of several unfinished ones that write to the same file, keeps the one whose file it is, or else the one started
/// last: the clock can have been wrong. The others would scramble it. Returns those to forget, without touching
/// the file.
pub(crate) fn drop_shared(seeds: &mut Vec<Seed>) -> Vec<DownloadId> {
    seeds.sort_by_key(|seed| {
        // Known by its number, or at least there.
        let is_own = seed.identity.is_some() && seed.identity == seed.manifest.partial;
        let claim = (is_own, seed.identity.is_some());
        std::cmp::Reverse((claim, seed.download.info.started_at))
    });
    let mut taken = BTreeSet::new();
    let mut dropped = Vec::new();
    seeds.retain(|seed| {
        if seed.is_completed() {
            return true;
        }
        let path = &seed.manifest.partial_path;
        // Windows takes no notice of case.
        let is_first = taken.insert(path.to_string_lossy().to_lowercase());
        if !is_first {
            dropped.push(seed.id());
        }
        is_first
    });
    dropped
}
