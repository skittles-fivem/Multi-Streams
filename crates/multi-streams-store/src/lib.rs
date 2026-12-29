//! What the app keeps on disk: settings, saved servers, unfinished downloads and uploads, history,
//! data use, and what the browser left waiting.
//!
//! The rules every file here follows:
//!
//! - A save writes a temporary file, flushes it and renames it over the old one, so that stopping
//!   at any moment leaves the old contents or the new ones.
//! - Everything read back is untrusted, and checked before it is used.
//! - A damaged file is moved aside, never deleted or written over, and never stops the app from
//!   starting: the caller gets defaults and a [`Notice`].
//! - A file that can't be read just now (locked, no permission) is left alone, and a save never
//!   replaces it.
//! - Passwords and sign-ins are sealed by a [`SecretStore`], or not written at all.
//!
//! Every call blocks on the disk, and some wait a few seconds for a locked file: call them from a
//! worker thread. One [`Store`] at a time may have a data folder open, in any process.

#[cfg(not(windows))]
compile_error!("multi-streams-store seals secrets with DPAPI, and so is for Windows only");

mod browser;
mod disk;
mod history;
mod json;
mod json_file;
mod links;
mod manifest;
mod old_data;
mod old_manifest;
mod progress;
mod record;
mod request;
mod secret;
mod servers;
mod settings;
#[cfg(test)]
mod tests;
mod upload_record;
mod uploads;
mod usage;
mod waiting;
mod win;

use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use multi_streams_types::error::{Error, ErrorKind};

pub use browser::browser_context_from;
use disk::{Disk, SystemDisk};
pub use history::HistoryStore;
pub use manifest::{
    Downloads, FoundDownloads, Manifest, Problem, ProblemKind, Publication, Saved, SavedIdentity,
    SourceFile,
};
pub use old_data::OldData;
pub use old_manifest::{OldDownload, OldDownloads, OldProblem};
pub use secret::{Dpapi, SecretError, SecretStore};
pub use servers::ServerStore;
pub use settings::{PasswordChange, SettingsPatch, SettingsStore, for_window};
pub use uploads::{FoundUpload, UploadRecord, plan_of_one};
pub use usage::{Usage, UsageStore};
pub use waiting::{WaitingDownload, WaitingStore};

/// The data folder's name, under the user's application data.
pub const DEFAULT_FOLDER_NAME: &str = "Multi Streams";

/// Everything in one data folder.
pub struct Store {
    pub settings: SettingsStore,
    pub history: HistoryStore,
    pub usage: UsageStore,
    pub servers: ServerStore,
    pub downloads: Downloads,
    pub waiting: WaitingStore,
    /// Held open: see [`Self::new`].
    _lock: Option<File>,
}

/// What a second copy of the app finds taken. Empty, and left there.
const LOCK: &str = "lock";

impl Store {
    /// The store in `folder`, which is made if need be. Reads nothing yet.
    ///
    /// Refuses a relative path, and a folder that another copy of the app is using: neither would
    /// know what the other saves. Keep all of the result for as long as any part of it is used.
    pub fn new(folder: &Path, secrets: Arc<dyn SecretStore>) -> Result<Self, Error> {
        check_folder(folder)?;
        let lock = lock(folder)?;
        let mut store = Self::on_disk(folder, secrets, Arc::new(SystemDisk))?;
        store._lock = lock;
        Ok(store)
    }

    /// Without taking the folder for itself.
    fn on_disk(
        folder: &Path,
        secrets: Arc<dyn SecretStore>,
        disk: Arc<dyn Disk>,
    ) -> Result<Self, Error> {
        check_folder(folder)?;
        json_file::clear_temporaries(&*disk, folder);
        Ok(Self {
            settings: SettingsStore::new(folder, secrets.clone(), disk.clone()),
            history: HistoryStore::new(folder, secrets.clone(), disk.clone()),
            usage: UsageStore::new(folder, disk.clone()),
            servers: ServerStore::new(folder, secrets.clone(), disk.clone()),
            downloads: Downloads::new(folder, secrets.clone(), disk.clone()),
            waiting: WaitingStore::new(folder, secrets, disk),
            _lock: None,
        })
    }
}

fn check_folder(folder: &Path) -> Result<(), Error> {
    if !folder.is_absolute() {
        let why = "The data folder must be a full path";
        return Err(Error::new(ErrorKind::InvalidRequest, why));
    }
    Ok(())
}

/// Takes the folder for as long as the result is open; Windows gives it back when the app ends,
/// however it does. `None` where it can't be: a folder that can't be written to mustn't keep the
/// app from starting, and nothing can be saved there anyway.
fn lock(folder: &Path) -> Result<Option<File>, Error> {
    /// A copy that is just quitting gets this long.
    const TRIES: u32 = 10;
    let open = || {
        fs::create_dir_all(folder)?;
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        options.open(folder.join(LOCK))
    };
    let Ok(file) = open() else {
        return Ok(None);
    };
    for _ in 0..TRIES {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(100)),
            Err(TryLockError::Error(_)) => return Ok(None),
        }
    }
    Err(Error::from_disk(&io::Error::new(
        io::ErrorKind::ResourceBusy,
        "Another copy of Multi Streams is already running",
    )))
}

/// What was read, and what went wrong if it isn't all that was saved.
#[derive(Debug)]
#[must_use = "a notice says that what was saved could not be used"]
pub struct Loaded<T> {
    pub value: T,
    pub notice: Option<Notice>,
}

/// Why a file's contents could not be used. Holds none of them, so it is safe to log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// It was damaged, and was moved to `to`.
    SetAside {
        file: PathBuf,
        to: PathBuf,
        reason: String,
    },
    /// It is damaged and could not be moved. It is still there, and saving fails until it can be.
    Stuck {
        file: PathBuf,
        reason: String,
        error: Error,
    },
    /// It could not be read just now. It is untouched, and a later try may work.
    Unreadable { file: PathBuf, error: Error },
}

impl fmt::Display for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SetAside { file, to, reason } => write!(
                f,
                "{} is damaged ({reason}) and was kept as {}",
                file.display(),
                to.display()
            ),
            Self::Stuck {
                file,
                reason,
                error,
            } => write!(
                f,
                "{} is damaged ({reason}) and could not be moved aside: {error}",
                file.display()
            ),
            Self::Unreadable { file, error } => {
                write!(f, "{} could not be read: {error}", file.display())
            }
        }
    }
}
