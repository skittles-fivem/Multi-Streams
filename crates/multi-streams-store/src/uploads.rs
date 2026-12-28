//! The uploads: records of version 9 beside those of the downloads, each with the list of a
//! folder's files, where each of them stands, and the hashes of what was read. A finished one keeps
//! these too, so that it can be looked at again.
//!
//! Nothing here has a path that is deleted or written to outside the data folder: the file that is
//! sent is only ever named.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::DownloadId;
use multi_streams_types::protocol::Direction;
use multi_streams_types::state::{Details, DownloadInfo, DownloadKind, UnixMillis};
use multi_streams_types::upload::{
    BlockHash, FileState, FileUpload, HashStore, Leftover, PlannedFile, Question, UploadDetails,
    UploadPlan, UploadStep,
};
use serde_json::Value;

use crate::disk::{Disk, MANIFEST_TRIES, TRIES, refuse_link, replace_file, retry};
use crate::json::{Fields, Object, put};
use crate::json_file::{Contents, Limits, read_json};
use crate::manifest::{Downloads, Saved, Written, print_of};
use crate::{record, upload_record};

/// The version of every record of an upload. Those of downloads stay [`crate::manifest`]'s, so that
/// the version before this one still reads them, and leaves these alone.
pub(crate) const UPLOAD_VERSION: u64 = 9;

/// A folder's files, as its upload began.
pub(crate) const PLAN: &str = "files.json";
/// Where each of them stands, one line for every change. The last one counts.
pub(crate) const STATES: &str = "files.log";
/// The user stopped it for good, and that isn't through yet. It holds what is to become of the
/// unfinished files on the server.
pub(crate) const STOPPED: &str = "stopped";
/// One line for every hash: file, block, hash. The last one of a block counts.
pub(crate) const HASHES: &str = "hashes.log";

const DELETE: &str = "delete";

/// One unfinished upload as saved. It holds no login, and never one path that may be deleted.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadRecord {
    pub saved_at: UnixMillis,
    /// Its speeds, what is on its way and its time left aren't saved, and come back as none.
    pub info: DownloadInfo,
    pub details: UploadDetails,
}

/// One that a launch finds.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundUpload {
    pub record: UploadRecord,
    /// With where each file stands. For a single file made from the record.
    pub plan: UploadPlan,
    /// The list on the disk has another version of some file than was sent. It is to be saved again.
    pub plan_is_unsaved: bool,
    /// It was being stopped for good when Multi Streams ended: that is to be finished, whatever else the record
    /// says.
    pub stopped: Option<Leftover>,
}

/// The list of an upload of one file, which isn't kept apart from its record.
pub fn plan_of_one(file: &FileUpload) -> UploadPlan {
    let state = match file.result {
        Some(result) if file.step == UploadStep::Done => FileState::Done {
            name: file.final_name.clone(),
            result,
        },
        _ => FileState::Unfinished,
    };
    UploadPlan {
        folders: Vec::new(),
        files: vec![PlannedFile {
            source: file.source.clone(),
            folder: file.folder.clone(),
            name: file.final_name.clone(),
            state,
        }],
        left_out: Vec::new(),
    }
}

impl UploadRecord {
    /// Fails for one that would not read back as it is.
    fn write(&self) -> Result<Written, Error> {
        record::check_sizes(&self.info)?;
        let details = Details::Upload(Box::new(self.details.clone()));
        let mut object = Object::new();
        put(&mut object, "version", Some(UPLOAD_VERSION));
        put(
            &mut object,
            "state",
            Some(record::write(&self.info, &details)?),
        );
        let print = print_of([Value::from(object.clone()).to_string().as_str()]);
        put(&mut object, "savedAt", Some(self.saved_at));
        let reads_back = Self::read(&object).is_ok_and(|read| {
            read.details == self.details
                && read.info.bytes_downloaded == self.info.bytes_downloaded
                && read.info.networks.len() == self.info.networks.len()
        });
        let bytes = Value::Object(object).to_string().into_bytes();
        if !reads_back || !Limits::MANIFEST.allow(&bytes) {
            return Err(Error::new(
                ErrorKind::InvalidRequest,
                "This upload can’t be saved",
            ));
        }
        Ok(Written { bytes, print })
    }

    pub(crate) fn read(object: &Object) -> Result<Self, &'static str> {
        let state = object.object("state").ok_or("it has no state")?;
        let saved_at = object.millis("savedAt").unwrap_or(0);
        if state.text("kind").and_then(record::kind_from) != Some(DownloadKind::Ftp) {
            return Err("it is of an unknown kind");
        }
        let info = record::read_info(state, saved_at)?;
        if info.direction != Direction::Upload {
            return Err("it isn’t an upload");
        }
        match record::read_details(state, DownloadKind::Ftp) {
            Some(Details::Upload(details)) => Ok(Self {
                saved_at,
                info,
                details: *details,
            }),
            _ => Err("its files make no sense"),
        }
    }
}

/// Brings the record and the list in line, as a crash can come between saving the two. A file the
/// record still has goes on, even if the list says that it ended: looking at one again costs little,
/// and calling one whole that was found damaged since would be wrong. Only the user's own choice to
/// skip one stands. A file can have changed before its turn, and then the record knows which one was
/// sent. Then every sum is made again from what it is of. Whether the list has another file now than on
/// the disk.
fn reconcile(record: &mut UploadRecord, plan: &mut UploadPlan) -> Result<bool, &'static str> {
    let mut has_changed = false;
    let UploadRecord { info, details, .. } = record;
    if let Some(folder) = &mut details.progress {
        let is_known = |file: &FileUpload| {
            let planned = plan.files.get(file.index as usize);
            planned.is_some_and(|planned| planned.source.path == file.source.path)
        };
        if !details.files.iter().all(is_known) {
            return Err("its files aren’t the ones on its list");
        }
        details.files.retain(|file| {
            let planned = plan.files.get_mut(file.index as usize);
            let planned = planned.filter(|planned| planned.state != FileState::Skipped);
            planned.is_some_and(|planned| {
                planned.state = FileState::Unfinished;
                if planned.source != file.source {
                    planned.source = file.source.clone();
                    has_changed = true;
                }
                true
            })
        });
        let asks_of = |at: u32| details.files.iter().any(|file| file.index == at);
        let is_moot = |question: &Question| question.file.is_some_and(|at| !asks_of(at));
        if details.question.as_ref().is_some_and(is_moot) {
            details.question = None;
        }
        (folder.done, folder.skipped, folder.failed) = (0, 0, 0);
        (folder.done_bytes, folder.unsettled) = (0, 0);
        folder.total = u32::try_from(plan.files.len()).map_err(|_| "it has too many files")?;
        info.total_bytes = 0;
        for file in &plan.files {
            if file.state != FileState::Skipped {
                info.total_bytes += file.source.size;
            }
            match &file.state {
                FileState::Unfinished => {}
                FileState::Done { result, .. } => {
                    folder.done += 1;
                    folder.done_bytes += file.source.size;
                    folder.unsettled += u32::from(!result.is_settled());
                }
                FileState::Skipped => folder.skipped += 1,
                FileState::Failed(_) => folder.failed += 1,
            }
        }
    } else if let [file] = &details.files[..] {
        info.total_bytes = file.source.size;
    }
    info.bytes_downloaded = details.confirmed();
    share_out(info);
    Ok(has_changed)
}

/// Has what the networks sent add up to what the server has: what is too much comes off the last
/// ones, and what is missing counts for the first.
fn share_out(info: &mut DownloadInfo) {
    let mut left = info.bytes_downloaded;
    for network in &mut info.networks {
        network.bytes_downloaded = network.bytes_downloaded.min(left);
        left -= network.bytes_downloaded;
    }
    if let Some(first) = info.networks.first_mut() {
        first.bytes_downloaded += left;
    }
}

impl Downloads {
    fn finished_folder(&self, id: DownloadId) -> PathBuf {
        self.finished.join(id.to_string())
    }

    /// Saves an upload, on the disk itself when it returns. For `revision` see [`Self::save`].
    pub fn save_upload(&self, record: &UploadRecord, revision: u64) -> Result<Saved, Error> {
        self.save_written(record.info.id, revision, || record.write(), || Ok(()))
    }

    /// Keeps the list of a folder's files. Once, before the first [`Self::save_upload`]: without it
    /// the upload can't be restored.
    pub fn save_plan(&self, id: DownloadId, plan: &UploadPlan) -> Result<(), Error> {
        let bytes = Value::Object(upload_record::write_plan(plan)?)
            .to_string()
            .into_bytes();
        if !Limits::MANIFEST.allow(&bytes) {
            return Err(Error::new(
                ErrorKind::InvalidRequest,
                "This folder has too many files for one upload",
            ));
        }
        self.write_beside_record(id, PLAN, |disk, path| {
            replace_file(disk, path, &bytes, TRIES)
        })
    }

    /// Keeps where some of the files stand now, on the disk itself when it returns. Before the
    /// record that no longer has them.
    pub fn save_states(&self, id: DownloadId, states: &[(u32, FileState)]) -> Result<(), Error> {
        let mut lines = Vec::new();
        for (index, state) in states {
            // First, so that a line cut short by a crash spoils no other.
            lines.push(b'\n');
            lines.extend(
                upload_record::write_state(*index, state)
                    .to_string()
                    .bytes(),
            );
        }
        lines.push(b'\n');
        self.write_beside_record(id, STATES, |disk, path| {
            retry(disk, MANIFEST_TRIES, || disk.append(path, &lines))?;
            retry(disk, MANIFEST_TRIES, || disk.flush(path))
        })
    }

    /// Notes that the user has stopped it for good, before anything is done about it: however Multi Streams
    /// ends, it doesn't come back. [`Self::remove`] takes this away with the rest.
    pub fn save_stopped(&self, id: DownloadId, leftover: Leftover) -> Result<(), Error> {
        let how = match leftover {
            Leftover::Keep => "keep",
            Leftover::Delete => DELETE,
        };
        self.write_beside_record(id, STOPPED, |disk, path| {
            replace_file(disk, path, how.as_bytes(), TRIES)
        })
    }

    /// It could not be removed, and stays after all.
    pub fn clear_stopped(&self, id: DownloadId) -> Result<(), Error> {
        self.write_beside_record(id, STOPPED, |disk, path| match disk.remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        })
    }

    fn read_stopped(&self, folder: &Path) -> io::Result<Option<Leftover>> {
        match retry(&*self.disk, TRIES, || {
            self.disk
                .read(&folder.join(STOPPED), Limits::MANIFEST.bytes)
        }) {
            Ok(how) if how == DELETE.as_bytes() => Ok(Some(Leftover::Delete)),
            // Whatever it says, it says that it was stopped.
            Ok(_) => Ok(Some(Leftover::Keep)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn write_beside_record(
        &self,
        id: DownloadId,
        name: &str,
        write: impl FnOnce(&dyn Disk, &Path) -> io::Result<()>,
    ) -> Result<(), Error> {
        let turn = self.turn(id);
        let turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        if turn.removed {
            return Ok(());
        }
        let folder = self.folder(id);
        refuse_link(&folder)
            .and_then(|()| write(&*self.disk, &folder.join(name)))
            .map_err(|error| Error::from_disk(&error))
    }

    /// Where the hashes of an unfinished upload are kept. They go nowhere once it is finished or
    /// removed.
    pub fn hashes(&self, id: DownloadId) -> Arc<dyn HashStore> {
        Arc::new(Hashes {
            path: self.folder(id).join(HASHES),
            disk: self.disk.clone(),
            known: Mutex::default(),
        })
    }

    pub(crate) fn read_upload(
        &self,
        folder: &Path,
        object: &Object,
    ) -> io::Result<Result<FoundUpload, String>> {
        let mut record = match UploadRecord::read(object) {
            Ok(record) => record,
            Err(reason) => return Ok(Err(reason.to_owned())),
        };
        let mut plan = match (&record.details.progress, &record.details.files[..]) {
            (None, [file]) => plan_of_one(file),
            _ => match self.read_plan(folder)? {
                Ok(plan) => plan,
                Err(reason) => return Ok(Err(reason)),
            },
        };
        Ok(match reconcile(&mut record, &mut plan) {
            Ok(plan_is_unsaved) => Ok(FoundUpload {
                record,
                plan,
                plan_is_unsaved,
                stopped: self.read_stopped(folder)?,
            }),
            Err(reason) => Err(reason.to_owned()),
        })
    }

    fn read_plan(&self, folder: &Path) -> io::Result<Result<UploadPlan, String>> {
        let plan = match read_json(&*self.disk, &folder.join(PLAN), Limits::MANIFEST)? {
            Contents::Json(Value::Object(plan)) => upload_record::read_plan(&plan),
            Contents::Damaged(reason) => return Ok(Err(format!("its list of files: {reason}"))),
            Contents::Missing => return Ok(Err("its list of files is gone".into())),
            _ => None,
        };
        let Some(mut plan) = plan else {
            return Ok(Err("its list of files makes no sense".into()));
        };
        for line in self
            .read_lines(&folder.join(STATES))?
            .split(|b| *b == b'\n')
        {
            // One cut short was never relied on.
            if let Some((index, state)) = upload_record::read_state(line)
                && let Some(file) = plan.files.get_mut(index as usize)
            {
                file.state = state;
            }
        }
        Ok(Ok(plan))
    }

    fn read_lines(&self, path: &Path) -> io::Result<Vec<u8>> {
        read_lines(&*self.disk, path)
    }

    /// Puts what is kept of an upload with the finished ones, once it is in the history. If it
    /// fails, the next launch finds it in both, and does it then.
    pub fn finish_upload(&self, id: DownloadId) -> Result<(), Error> {
        self.move_upload(id, &self.folder(id), &self.finished_folder(id), true)
    }

    /// Takes a finished upload's things back, to look at it again. The history keeps it until it is
    /// taken out of there: before that, a crash leaves it finished.
    pub fn reopen_upload(&self, id: DownloadId) -> Result<(), Error> {
        self.move_upload(id, &self.finished_folder(id), &self.folder(id), false)
    }

    /// `finish`: no save brings it back after this. Otherwise it can be saved again.
    fn move_upload(
        &self,
        id: DownloadId,
        from: &Path,
        to: &Path,
        finish: bool,
    ) -> Result<(), Error> {
        let turn = self.turn(id);
        let mut turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        if finish {
            turn.removed = true;
        }
        let moved = (|| {
            refuse_link(from)?;
            refuse_link(to)?;
            if let Some(parent) = to.parent() {
                self.disk.make_folder(parent)?;
            }
            if from.is_dir() && to.is_dir() {
                self.disk.remove_folder(to)?;
            }
            match retry(&*self.disk, TRIES, || self.disk.rename_new(from, to)) {
                // Of one that was finished without them, or whose things are there already.
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                moved => moved,
            }
        })();
        moved.map_err(|error| Error::from_disk(&error))?;
        if !finish {
            (turn.removed, turn.revision) = (false, None);
        }
        Ok(())
    }

    /// The list of a finished folder's files. `None` if it isn't kept any more.
    pub fn finished_plan(&self, id: DownloadId) -> Result<Option<UploadPlan>, Error> {
        let turn = self.turn(id);
        let _turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        let read = self.read_plan(&self.finished_folder(id));
        read.map(Result::ok)
            .map_err(|error| Error::from_disk(&error))
    }

    /// Deletes what was kept of finished uploads that the history doesn't have any more. Best
    /// effort: the next launch does the rest. `is_kept` says which it does have.
    pub fn clear_finished(&self, is_kept: impl Fn(DownloadId) -> bool) {
        for entry in self.disk.list(&self.finished).unwrap_or_default() {
            let id: Option<DownloadId> = entry.name.to_str().and_then(|name| name.parse().ok());
            if entry.is_folder
                && let Some(id) = id
                && !is_kept(id)
            {
                let turn = self.turn(id);
                let _turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = self.disk.remove_folder(&self.finished_folder(id));
            }
        }
    }
}

/// Empty if it isn't there, or can't be what was written.
fn read_lines(disk: &dyn Disk, path: &Path) -> io::Result<Vec<u8>> {
    match retry(disk, TRIES, || disk.read(path, Limits::MANIFEST.bytes)) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::FileTooLarge
            ) =>
        {
            Ok(Vec::new())
        }
        read => read,
    }
}

struct Hashes {
    path: PathBuf,
    disk: Arc<dyn Disk>,
    known: Mutex<Known>,
}

#[derive(Default)]
struct Known {
    /// `None` until it is read.
    hashes: Option<BTreeMap<(u32, u64), BlockHash>>,
    is_unflushed: bool,
}

impl Hashes {
    fn known(&self) -> Result<MutexGuard<'_, Known>, Error> {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.hashes.is_none() {
            let lines =
                read_lines(&*self.disk, &self.path).map_err(|error| Error::from_disk(&error))?;
            // A crash may have left them in the system's memory only.
            known.is_unflushed = !lines.is_empty();
            let hashes = lines.split(|byte| *byte == b'\n').filter_map(read_hash);
            known.hashes = Some(hashes.collect());
        }
        Ok(known)
    }
}

/// `None` for a line that a crash cut short: only a whole one ends in 64 digits.
fn read_hash(line: &[u8]) -> Option<((u32, u64), BlockHash)> {
    let mut parts = std::str::from_utf8(line).ok()?.split(' ');
    let (file, block, digits) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || digits.len() != 64 {
        return None;
    }
    let mut hash = BlockHash::default();
    for (at, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(digits.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    Some(((file.parse().ok()?, block.parse().ok()?), hash))
}

impl HashStore for Hashes {
    fn read(&self, file: u32) -> Result<Vec<BlockHash>, Error> {
        let known = self.known()?;
        let hashes = known.hashes.as_ref();
        let of_block = |block| hashes?.get(&(file, block)).copied();
        Ok((0..).map_while(of_block).collect())
    }

    fn put(&self, file: u32, block: u64, hash: &BlockHash) -> Result<(), Error> {
        let mut known = self.known()?;
        let mut line = format!("\n{file} {block} ");
        for byte in hash {
            line.push_str(&format!("{byte:02x}"));
        }
        line.push('\n');
        // Fails where the upload was removed, as its folder is gone.
        retry(&*self.disk, TRIES, || {
            self.disk.append(&self.path, line.as_bytes())
        })
        .map_err(|error| Error::from_disk(&error))?;
        known.is_unflushed = true;
        if let Some(hashes) = &mut known.hashes {
            hashes.insert((file, block), *hash);
        }
        Ok(())
    }

    fn sync(&self) -> Result<(), Error> {
        let mut known = self.known()?;
        if known.is_unflushed {
            retry(&*self.disk, TRIES, || self.disk.flush(&self.path))
                .map_err(|error| Error::from_disk(&error))?;
            known.is_unflushed = false;
        }
        Ok(())
    }
}
