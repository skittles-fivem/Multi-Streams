//! The original app's settings, history and data use, for importing them. Read only, as
//! [`crate::OldDownloads`] is.

use std::path::{Path, PathBuf};

use multi_streams_types::error::Error;
use multi_streams_types::schedule::TimeZone;
use multi_streams_types::state::{FinishedDownload, Settings, UnixMillis};
use serde_json::Value;

use crate::disk::SystemDisk;
use crate::json_file::{Contents, Limits, read_json};
use crate::old_manifest::OldProblem;
use crate::usage::Usage;
use crate::{history, settings};

/// The original app's data folder. Read it only while that app isn't running.
///
/// Its news server (`usenet-server.json`) isn't read here.
pub struct OldData {
    folder: PathBuf,
}

impl OldData {
    pub fn new(folder: &Path) -> Self {
        Self {
            folder: folder.to_owned(),
        }
    }

    /// Its settings; `None` if it saved none. Proxy passwords come as
    /// [`Unreadable`](multi_streams_types::state::SavedPassword::Unreadable), as the original sealed them
    /// with a key of its own: ask the user for those.
    pub fn settings(&self) -> Result<Option<Settings>, OldProblem> {
        let saved = self.read("app-settings.json", Limits::SETTINGS, Value::is_object)?;
        // From before 1.0, and merged by the original when it starts.
        let older = self.read(
            "network-preferences.json",
            Limits::SETTINGS,
            Value::is_object,
        );
        let older = older.ok().flatten();
        if saved.is_none() && older.is_none() {
            return Ok(None);
        }
        Ok(Some(settings::read_old(saved.as_ref(), older.as_ref())))
    }

    /// Its finished downloads, newest first, each with whether its file is gone.
    pub fn history(&self) -> Result<Vec<FinishedDownload>, OldProblem> {
        let saved = self.read("history.json", Limits::HISTORY, Value::is_array)?;
        let mut entries = history::read_all(saved.as_ref());
        entries.iter_mut().for_each(history::look_for_file);
        Ok(entries)
    }

    /// What it counted in the periods that `now` is in.
    pub fn usage(&self, now: UnixMillis, zone: &dyn TimeZone) -> Result<Usage, OldProblem> {
        let mut usage = Usage::new(now, zone);
        if let Some(saved) = self.read("network-usage.json", Limits::USAGE, Value::is_object)? {
            usage.add_saved(&saved);
        }
        Ok(usage)
    }

    fn read(
        &self,
        name: &str,
        limits: Limits,
        is_it: fn(&Value) -> bool,
    ) -> Result<Option<Value>, OldProblem> {
        match read_json(&SystemDisk, &self.folder.join(name), limits) {
            Ok(Contents::Missing) => Ok(None),
            Ok(Contents::Json(value) | Contents::Repaired(value)) if is_it(&value) => {
                Ok(Some(value))
            }
            Ok(Contents::Damaged(reason)) => Err(OldProblem::Damaged { reason }),
            Ok(_) => Err(OldProblem::Damaged {
                reason: "it holds something else".to_owned(),
            }),
            Err(error) => Err(OldProblem::Unreadable {
                error: Error::from_disk(&error),
            }),
        }
    }
}
