//! `history.json`: the finished downloads, newest first.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::format::link_without_login;
use multi_streams_types::identity::FileIdentity;
use multi_streams_types::ids::DownloadId;
use multi_streams_types::protocol::Direction;
use multi_streams_types::state::{Details, DownloadKind, DownloadStatus, FinishedDownload};
use multi_streams_types::upload::{FileUpload, UploadStep};
use serde_json::{Value, json};

use crate::Loaded;
use crate::disk::Disk;
use crate::json::{Fields, Object, put};
use crate::json_file::{JsonFile, KeepCopy, Limits, Next, Shape, cost};
use crate::secret::SecretStore;
use crate::{links, record};

/// The oldest beyond this many are dropped.
const MAX_ENTRIES: usize = 500;

/// How many files are looked for at once. A drive that is gone can take seconds to say so.
const LOOKUPS: usize = 16;

pub struct HistoryStore {
    file: JsonFile,
    secrets: Arc<dyn SecretStore>,
}

impl HistoryStore {
    pub(crate) fn new(folder: &Path, secrets: Arc<dyn SecretStore>, disk: Arc<dyn Disk>) -> Self {
        Self {
            file: JsonFile::new(
                folder.join("history.json"),
                Shape::List,
                Limits::HISTORY,
                disk,
            ),
            secrets,
        }
    }

    /// Every finished download, newest first, each with whether its file is gone.
    pub fn list(&self) -> Loaded<Vec<FinishedDownload>> {
        let (value, notice) = self.file.load();
        let mut found: Vec<_> = (list(value.as_ref()).iter())
            .filter_map(|entry| Some((entry, read(entry)?)))
            .collect();
        let each = found.len().div_ceil(LOOKUPS).max(1);
        thread::scope(|scope| {
            for entries in found.chunks_mut(each) {
                scope.spawn(|| {
                    for (saved, entry) in entries {
                        self.open_links(saved, entry);
                        look_for_file(entry);
                    }
                });
            }
        });
        Loaded {
            value: found.into_iter().map(|(_, entry)| entry).collect(),
            notice,
        }
    }

    /// Which there are, without looking for any file.
    pub fn ids(&self) -> Loaded<BTreeSet<DownloadId>> {
        let (value, notice) = self.file.load();
        let entries = read_all(value.as_ref());
        Loaded {
            value: entries.iter().map(|entry| entry.info.id).collect(),
            notice,
        }
    }

    /// One finished download, looking for its file alone.
    pub fn find(&self, id: DownloadId) -> Loaded<Option<FinishedDownload>> {
        let (value, notice) = self.file.load();
        let mut with_id = (list(value.as_ref()).iter()).filter(|entry| id_of(entry) == Some(id));
        let found = with_id.find_map(|saved| {
            let mut entry = read(saved)?;
            self.open_links(saved, &mut entry);
            look_for_file(&mut entry);
            Some(entry)
        });
        Loaded {
            value: found,
            notice,
        }
    }

    /// Puts the whole links back in what was read from `saved`. They stay cut if that can't be done:
    /// the entry is still of use without.
    fn open_links(&self, saved: &Value, entry: &mut FinishedDownload) {
        let opened = (saved.as_object())
            .and_then(|saved| links::open(saved, links::ENTRY, &*self.secrets))
            .and_then(|opened| read(&opened.record.into()));
        if let Some(opened) = opened {
            *entry = opened;
        }
    }

    /// Links that an earlier version left readable are sealed, unless that would lose them.
    fn seal_links(&self, entry: &mut Value) {
        let Some(saved) = entry.as_object_mut() else {
            return;
        };
        // Most have nothing secret, and this looks at all of them at every change.
        if links::is_sealed(saved) || !links::has_secret(saved, links::ENTRY) {
            return;
        }
        let mut sealed = saved.clone();
        links::seal(&mut sealed, links::ENTRY, &*self.secrets);
        let is_lost =
            links::open(&sealed, links::ENTRY, &*self.secrets).is_some_and(|opened| opened.is_cut);
        if !is_lost {
            *saved = sealed;
        }
    }

    /// Puts a download first, in place of any entry with its id. Forget its manifest only once
    /// this has succeeded.
    pub fn add(&self, download: &FinishedDownload) -> Result<(), Error> {
        let mut entry = write(download)?;
        if let Value::Object(entry) = &mut entry {
            links::seal(entry, links::ENTRY, &*self.secrets);
        }
        self.change(|entries| {
            entries.retain(|other| id_of(other) != Some(download.info.id));
            entries.insert(0, entry);
            entries.truncate(MAX_ENTRIES);
        })
    }

    /// Forgets the entries with these ids. Their files stay.
    pub fn remove(&self, ids: &[DownloadId]) -> Result<(), Error> {
        self.change(|entries| {
            entries.retain(|entry| id_of(entry).is_none_or(|id| !ids.contains(&id)));
        })
    }

    /// Forgets every entry. Their files stay.
    pub fn clear(&self) -> Result<(), Error> {
        self.change(Vec::clear)
    }

    /// Entries are changed as they are in the file, so that one keeps fields only a newer version
    /// knows. One of a kind that only a newer version knows stays too, though it isn't listed (99,
    /// C21). Malformed ones are dropped, and the first time, a copy of the file is kept.
    fn change(&self, change: impl FnOnce(&mut Vec<Value>)) -> Result<(), Error> {
        self.file.update(|current| {
            let all = list(current.as_ref());
            let sound = (all.iter()).filter(|entry| read(entry).is_some() || is_newer(entry));
            let mut entries: Vec<Value> = sound.cloned().collect();
            let keep_copy = entries.len() < all.len();
            let before = entries.clone();
            change(&mut entries);
            // Those of a newer version are left as they are.
            let known = entries.iter_mut().filter(|entry| !is_newer(entry));
            known.for_each(|entry| self.seal_links(entry));
            keep_what_fits(&mut entries);
            if entries == before && !keep_copy {
                return Ok(None);
            }
            Ok(Some(Next {
                value: entries.into(),
                copy: if keep_copy {
                    KeepCopy::AsItIs
                } else {
                    KeepCopy::No
                },
            }))
        })
    }
}

fn list(value: Option<&Value>) -> &[Value] {
    value
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

pub(crate) fn read_all(value: Option<&Value>) -> Vec<FinishedDownload> {
    list(value).iter().filter_map(read).collect()
}

/// Drops the oldest entries if together they would be more than can be read back. The newest stays.
fn keep_what_fits(entries: &mut Vec<Value>) {
    let limits = Limits::HISTORY;
    // Entries are saved with their lines indented, which these leave room for.
    let (most_bytes, most_memory) = (limits.bytes / 4, limits.memory / 2);
    let (mut bytes, mut memory) = (0, 0);
    let fits = entries.iter().take_while(|entry| {
        let entry = entry.to_string();
        bytes += entry.len() as u64;
        memory += cost(entry.as_bytes());
        bytes <= most_bytes && memory <= most_memory
    });
    let fits = fits.count().max(1);
    entries.truncate(fits);
}

pub(crate) fn look_for_file(entry: &mut FinishedDownload) {
    entry.file_missing = {
        let path = entry.info.destination_path.as_ref();
        path.is_some_and(|path| path.metadata().is_err())
    };
}

fn id_of(entry: &Value) -> Option<DownloadId> {
    let id = entry.as_object()?.text("id")?;
    Some(id.parse().unwrap_or_else(|_| made_up_id(id)))
}

/// Whether this is an entry that only a newer version can read: a transfer of a kind or in a
/// direction that this one doesn't know.
fn is_newer(entry: &Value) -> bool {
    let says_other = |key, is_known: fn(&str) -> bool| {
        let said = entry.as_object().and_then(|entry| entry.text(key));
        said.is_some_and(|said| !said.is_empty() && !is_known(said))
    };
    id_of(entry).is_some()
        && (says_other("kind", |kind| record::kind_from(kind).is_some())
            || says_other("direction", |way| matches!(way, "download" | "upload"))
            || is_ftp(entry) != is_upload(entry))
}

/// Over FTP there are only uploads yet, and uploads only there.
fn is_ftp(entry: &Value) -> bool {
    let kind = entry.as_object().and_then(|entry| entry.text("kind"));
    kind.and_then(record::kind_from) == Some(DownloadKind::Ftp)
}

fn is_upload(entry: &Value) -> bool {
    let way = entry.as_object().and_then(|entry| entry.text("direction"));
    way == Some("upload")
}

/// The original took any text for an id. This one stands for `text`, always the same.
fn made_up_id(text: &str) -> DownloadId {
    // FNV-1a, once from each end.
    fn hash<'a>(bytes: impl Iterator<Item = &'a u8>) -> [u8; 8] {
        let hash = bytes.fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
        hash.to_be_bytes()
    }
    let mut bytes = [0; 16];
    let (first, second) = bytes.split_at_mut(8);
    first.copy_from_slice(&hash(text.as_bytes().iter()));
    second.copy_from_slice(&hash(text.as_bytes().iter().rev()));
    DownloadId::from_random_bytes(bytes)
}

/// An entry, if it has what the original asked of one. A number that makes no sense counts as 0,
/// and so does the rest that is missing.
fn read(value: &Value) -> Option<FinishedDownload> {
    let id = id_of(value)?;
    let mut entry = value.as_object()?.clone();
    let kind = entry.text("kind").and_then(record::kind_from)?;
    let is_number = |key| entry.get(key).is_some_and(Value::is_number);
    let numbers = [
        "totalBytes",
        "bytesDownloaded",
        "startedAt",
        "completedAt",
        "unitsWritten",
    ];
    if !numbers.into_iter().all(is_number) || !entry.list("networks")?.iter().all(Value::is_object)
    {
        return None;
    }
    let at = entry
        .millis("completedAt")
        .or_else(|| entry.millis("startedAt"))
        .unwrap_or(0);
    let downloaded_files = entry.texts("downloadedFiles");
    put(&mut entry, "id", Some(id.to_string()));
    // In the history it can be nothing else.
    put(&mut entry, "status", Some("completed"));
    if entry.count("totalBytes").is_none() {
        put(&mut entry, "totalBytes", Some(0));
    }
    let details = record::read_details(&entry, kind).or_else(|| {
        // A torrent that doesn't say which of its files were chosen: all that it has.
        let total = downloaded_files.len().max(1);
        put(&mut entry, "files", Some(json!({ "total": total })));
        record::read_details(&entry, kind)
    })?;
    let mut info = record::read_info(&entry, at).ok()?;
    let mut file = (entry.text("fileIdentity"))
        .and_then(|file| file.split_once(':'))
        .and_then(|(volume, file)| FileIdentity::from_saved(volume, file));
    let mut downloaded_files = downloaded_files;
    match &details {
        Details::Upload(upload) => {
            let is_done = |file: &FileUpload| file.step == UploadStep::Done;
            if info.direction != Direction::Upload
                || !upload.files.iter().all(is_done)
                || upload.confirmed() != info.total_bytes
                || upload.question.is_some()
                || upload.waiting.is_some()
            {
                return None;
            }
            // Its only file here is the user's own, which must not be offered for the Recycle Bin.
            file = None;
            downloaded_files.clear();
        }
        _ if info.direction != Direction::Download => return None,
        _ => {}
    }
    info.status = DownloadStatus::Completed { at };
    Some(FinishedDownload {
        info,
        details,
        units_written: entry
            .count("unitsWritten")
            .unwrap_or(0)
            .try_into()
            .unwrap_or(u32::MAX),
        file_missing: false,
        downloaded_files,
        file,
    })
}

fn write(download: &FinishedDownload) -> Result<Value, Error> {
    if !matches!(download.info.status, DownloadStatus::Completed { .. }) {
        return Err(Error::new(
            ErrorKind::Other,
            "Only a finished download goes in the history",
        ));
    }
    record::check_sizes(&download.info)?;
    // Nothing is asked of its server any more, so its login needn't outlive it.
    let mut info = download.info.clone();
    info.url = link_without_login(&info.url);
    let mut details = download.details.clone();
    if let Details::Http(http) = &mut details {
        http.requested_url = http.requested_url.as_deref().map(link_without_login);
    }
    if matches!(details, Details::Upload(_))
        && (download.file.is_some() || !download.downloaded_files.is_empty())
    {
        return Err(Error::other("An upload has no file of its own here"));
    }
    let mut entry: Object = record::write(&info, &details)?;
    put(&mut entry, "unitsWritten", Some(download.units_written));
    if !download.downloaded_files.is_empty() {
        let files = download.downloaded_files.clone();
        put(&mut entry, "downloadedFiles", Some(files));
    }
    let file = download.file.as_ref();
    let file = file.map(|file| format!("{}:{}", file.volume(), file.file()));
    put(&mut entry, "fileIdentity", file);
    let entry = Value::from(entry);
    if read(&entry).is_none() {
        return Err(Error::other("This download can’t be put in the history"));
    }
    Ok(entry)
}
