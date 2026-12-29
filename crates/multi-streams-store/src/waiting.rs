//! `waiting.json`: the downloads the browser has let go of that still wait for the user. Nobody else
//! has them any more. Links and sign-ins work for anybody who reads them, so each is sealed whole.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use multi_streams_types::error::Error;
use multi_streams_types::state::{BrowserContext, FileValidators, Probe, ProbeSource, Secret};
use serde_json::Value;

use crate::disk::Disk;
use crate::json::{Fields, Object, put};
use crate::json_file::{JsonFile, Limits, Next, Shape};
use crate::record::{read_error, write_error};
use crate::secret::SecretStore;
use crate::{Loaded, browser};

#[derive(Clone, PartialEq)]
pub struct WaitingDownload {
    pub url: String,
    /// Of a web link: nothing else comes from the browser.
    pub probe: Probe,
    /// Why it didn't start by itself.
    pub problem: Option<Error>,
    pub browser: Option<BrowserContext>,
    pub signed_in_to: Option<String>,
}

/// Without its link.
impl fmt::Debug for WaitingDownload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaitingDownload")
            .field("probe", &self.probe)
            .field("problem", &self.problem)
            .finish_non_exhaustive()
    }
}

pub struct WaitingStore {
    file: JsonFile,
    secrets: Arc<dyn SecretStore>,
}

impl WaitingStore {
    pub(crate) fn new(folder: &Path, secrets: Arc<dyn SecretStore>, disk: Arc<dyn Disk>) -> Self {
        Self {
            file: JsonFile::new(
                folder.join("waiting.json"),
                Shape::List,
                Limits::HISTORY,
                disk,
            ),
            secrets,
        }
    }

    /// Those that can be opened, in the order they were saved in.
    pub fn load(&self) -> Loaded<Vec<WaitingDownload>> {
        let (value, notice) = self.file.load();
        let entries = value.as_ref().and_then(Value::as_array);
        let sealed = entries.into_iter().flatten().filter_map(Value::as_str);
        let opened = sealed.filter_map(|text| read(&self.secrets.unseal(text).ok()?));
        Loaded {
            value: opened.collect(),
            notice,
        }
    }

    /// Saves these in place of those before. Fails rather than write one in the clear.
    pub fn save(&self, downloads: &[WaitingDownload]) -> Result<(), Error> {
        let sealed: Vec<Value> = downloads
            .iter()
            .map(|download| self.secrets.seal(&write(download)).map(Value::from))
            .collect::<Result<_, _>>()
            .map_err(|error| Error::other(format!("The link couldn’t be sealed: {error}")))?;
        self.file.update(|before| {
            // Most users never have one, and need no file for it.
            let is_needed = before.is_some() || !sealed.is_empty();
            Ok(is_needed.then(|| Next::from(Value::from(sealed))))
        })
    }
}

fn write(download: &WaitingDownload) -> Secret {
    let WaitingDownload {
        url,
        probe,
        problem,
        browser,
        signed_in_to,
    } = download;
    let mut object = Object::new();
    let out = &mut object;
    put(out, "url", Some(url.as_str()));
    put(out, "requestedUrl", Some(probe.requested_url.as_str()));
    put(out, "finalUrl", Some(probe.final_url.as_str()));
    put(out, "supportsRanges", Some(probe.supports_ranges));
    put(out, "totalBytes", probe.total_bytes);
    put(out, "fileName", Some(probe.suggested_file_name.as_str()));
    put(out, "contentType", probe.content_type.as_deref());
    put(out, "etag", probe.validators.etag.as_deref());
    put(
        out,
        "lastModified",
        probe.validators.last_modified.as_deref(),
    );
    put(out, "problem", problem.as_ref().map(write_error));
    let sign_in = browser.as_ref().map(browser::write);
    put(out, "browser", sign_in.as_ref().map(Secret::reveal));
    put(out, "signedInTo", signed_in_to.as_deref());
    Secret::new(Value::Object(object).to_string())
}

fn read(text: &Secret) -> Option<WaitingDownload> {
    let value: Value = serde_json::from_str(text.reveal()).ok()?;
    let saved = value.as_object()?;
    Some(WaitingDownload {
        url: saved.owned("url")?,
        probe: Probe {
            requested_url: saved.owned("requestedUrl")?,
            final_url: saved.owned("finalUrl")?,
            supports_ranges: saved.flag("supportsRanges")?,
            total_bytes: saved.count("totalBytes"),
            suggested_file_name: saved.owned("fileName")?,
            content_type: saved.owned("contentType"),
            validators: FileValidators {
                etag: saved.owned("etag"),
                last_modified: saved.owned("lastModified"),
            },
            source: ProbeSource::Http,
        },
        problem: read_error(saved.get("problem")),
        browser: (saved.owned("browser")).and_then(|text| browser::read(&Secret::new(text))),
        signed_in_to: saved.owned("signedInTo"),
    })
}
