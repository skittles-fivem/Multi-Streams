//! The original app's saved downloads (version 7), for importing them. Read only: nothing here
//! can write, rename or delete.

use std::fmt;
use std::path::{Path, PathBuf};

use multi_streams_types::error::Error;
use multi_streams_types::ids::DownloadId;

use crate::disk::{Disk, SystemDisk};
use crate::json::Fields;
use crate::json_file::{Contents, Limits, read_json};
use crate::manifest::{LARGEST_SOURCE, Manifest, SourceFile, id_in};

const OLD_VERSION: u64 = 7;

/// The original app's downloads, in its data folder. Read them only while it isn't running.
pub struct OldDownloads {
    root: PathBuf,
}

/// One of them.
#[derive(Debug)]
pub struct OldDownload {
    pub id: DownloadId,
    /// Never with its sign-in: the original sealed those with a key of its own.
    pub manifest: Result<Manifest, OldProblem>,
}

/// Why one can't be imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OldProblem {
    /// From another version of the original, or a file that isn't one of its manifests.
    OtherVersion,
    Damaged {
        reason: String,
    },
    Unreadable {
        error: Error,
    },
}

impl fmt::Display for OldProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherVersion => f.write_str("another version of the app saved it"),
            Self::Damaged { reason } => write!(f, "it is damaged: {reason}"),
            Self::Unreadable { error } => write!(f, "it could not be read: {error}"),
        }
    }
}

impl OldDownloads {
    /// In the original's data folder.
    pub fn new(data_folder: &Path) -> Self {
        Self {
            root: data_folder.join("downloads"),
        }
    }

    /// Every download there, by id. An error if the folder can't be read, or isn't there.
    pub fn load(&self) -> Result<Vec<OldDownload>, Error> {
        let entries = SystemDisk
            .list(&self.root)
            .map_err(|error| Error::from_disk(&error))?;
        let mut ids: Vec<DownloadId> = entries
            .iter()
            .filter(|entry| entry.is_folder)
            .filter_map(|entry| entry.name.to_str()?.parse().ok())
            .collect();
        ids.sort_unstable();
        Ok(ids
            .into_iter()
            .map(|id| OldDownload {
                id,
                manifest: self.read(id),
            })
            .collect())
    }

    fn read(&self, id: DownloadId) -> Result<Manifest, OldProblem> {
        let damaged = |reason: &str| {
            Err(OldProblem::Damaged {
                reason: reason.to_owned(),
            })
        };
        let path = self.root.join(id.to_string()).join("manifest.json");
        let manifest = match read_json(&SystemDisk, &path, Limits::MANIFEST) {
            Err(error) => {
                return Err(OldProblem::Unreadable {
                    error: Error::from_disk(&error),
                });
            }
            Ok(Contents::Missing) => return damaged("it has no manifest"),
            Ok(Contents::Damaged(reason)) => return damaged(&reason),
            // A name cut through a character, say. Node wrote those with the same replacement.
            Ok(Contents::Json(value) | Contents::Repaired(value)) => value,
        };
        let Some(manifest) = manifest
            .as_object()
            .filter(|manifest| manifest.count("version") == Some(OLD_VERSION))
        else {
            return Err(OldProblem::OtherVersion);
        };
        if id_in(manifest) != Some(id) {
            return damaged("it is for another download");
        }
        Manifest::read(manifest, true, None).or_else(damaged)
    }

    /// The .torrent or .nzb it was made from; `None` if there is none.
    pub fn read_source(
        &self,
        id: DownloadId,
        source: SourceFile,
    ) -> Result<Option<Vec<u8>>, Error> {
        let path = self.root.join(id.to_string()).join(source.name());
        match SystemDisk.read(&path, LARGEST_SOURCE) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(Error::from_disk(&error)),
        }
    }
}
