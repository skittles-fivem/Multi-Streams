//! Files that are sent to a server: what is kept of an upload, what it asks the user, and what can
//! be said of it once it is done (08, 10 to 15).
//!
//! The file on this computer is the user's own. Nothing here holds a path that a delete, a rename
//! or a write may be given: [`SourceFile::path`] is for reading, showing and opening only.
//!
//! # Offsets of one file
//!
//! `confirmed <= sent_mark <= source.size`. What was handed to the socket and is not confirmed lies
//! between the two, and is only counted ([`DownloadInfo::bytes_sent`]), not saved.
//!
//! [`DownloadInfo::bytes_sent`]: crate::state::DownloadInfo::bytes_sent

use std::fmt;
use std::path::PathBuf;

use crate::error::Error;
use crate::identity::FileIdentity;
use crate::ids::{NetworkId, ServerId};
use crate::remote::{FilesAtOnce, Greeting, RemoteName, RemotePath, ServerAddress};
use crate::state::{Secret, Stream, UnixMillis};

/// `sent_mark` moves ahead in steps of this.
pub const MARK_STEP: u64 = 64 << 20;
/// How much of the source each [`BlockHash`] is of; the last one has the rest.
pub const HASH_BLOCK: u64 = 16 << 20;
/// Compared before going on, if the server has surely run all along.
pub const TAIL: u64 = 4 << 20;
/// Compared if it may have been started again.
pub const TAIL_AFTER_RESTART: u64 = 64 << 20;

// --- the source ---------------------------------------------------------------------------------

/// The user's file as it was when its upload began, to tell whether it still is the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    pub path: PathBuf,
    pub identity: FileIdentity,
    pub size: u64,
    /// When it was last written to, as Windows counts: 100 ns since 1601. Not for showing.
    pub modified: i64,
    /// When anything about it last changed. `None` on drives that don't keep it (FAT, exFAT):
    /// there its bytes have to be compared.
    pub changed: Option<i64>,
}

/// How a source compares with what it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SameSource {
    /// Nothing about it differs.
    Yes,
    /// Only its hashes can tell: a time differs, or the drive keeps none that would.
    CompareHashes,
    No,
}

impl SourceFile {
    pub fn compare(&self, now: &Self) -> SameSource {
        if self.identity != now.identity || self.size != now.size {
            SameSource::No
        } else if self.modified == now.modified
            && self.changed.is_some()
            && self.changed == now.changed
        {
            SameSource::Yes
        } else {
            SameSource::CompareHashes
        }
    }
}

/// The SHA-256 of one [`HASH_BLOCK`] of the source, taken as it was read for sending.
pub type BlockHash = [u8; 32];

/// Where the hashes of one upload are kept, beside its record. For disk workers, on any thread: every
/// call blocks.
///
/// A record that moves `sent_mark` is only saved after [`Self::sync`]. So after a crash there can
/// be blocks without a hash, but never a hash that is wrong.
pub trait HashStore: Send + Sync {
    /// Of the blocks of the file with this [`FileUpload::index`], from the first on. It ends at the
    /// first block without one. A damaged store reads as an empty one.
    fn read(&self, file: u32) -> Result<Vec<BlockHash>, Error>;
    /// Sets the hash of a block, also of one that has one.
    fn put(&self, file: u32, block: u64, hash: &BlockHash) -> Result<(), Error>;
    /// Has them on the disk, power cuts included, when it returns.
    fn sync(&self) -> Result<(), Error>;
}

// --- one file -----------------------------------------------------------------------------------

/// What to do about a file of the same name on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum IfExists {
    /// Ask, with "keep both" offered first.
    #[default]
    Ask,
    /// The new one gets another name: [`RemoteName::numbered`].
    KeepBoth,
    /// The old one goes, and only as the new one is whole and gets its name. Never chosen for the
    /// user.
    Replace,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum UploadStep {
    #[default]
    Sending,
    Checking,
    /// Saved before the rename is asked for.
    Renaming,
    Done,
}

/// Where another connection went on writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResumePoint {
    pub from: u64,
    /// How far the connection before it may have got: it may cut the file up to here.
    pub old_writer_up_to: u64,
    /// Read back since, and right.
    pub checked: bool,
}

/// The ends of a data connection, for telling the old writer apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DataPorts {
    pub local: u16,
    pub remote: u16,
}

/// The upload of one file: all that its record needs so that it can go on after a crash. The
/// upload loop alone changes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileUpload {
    /// Its place in the [`UploadPlan`].
    pub index: u32,
    pub source: SourceFile,
    /// The folder it goes into.
    pub folder: RemotePath,
    pub final_name: RemoteName,
    /// `None` until it is chosen, and nothing is sent before. Never one that was there already.
    pub partial_name: Option<RemoteName>,
    /// It is written under its final name: the repair of a finished file, which the user said yes to.
    /// `partial_name` is of no more use then.
    pub in_place: bool,
    /// Never [`IfExists::Ask`] by the time it is renamed over something.
    pub if_exists: IfExists,
    pub step: UploadStep,
    /// No byte at or past it was ever sent. Saved before one is.
    pub sent_mark: u64,
    /// What the server has, by its own word. It can go down.
    pub confirmed: u64,
    /// Up to here the server's bytes were read back or are vouched for by an unbroken connection.
    pub compared_to: u64,
    /// It went back below the server's size: until this writer has ended, that size includes old
    /// data and proves nothing.
    pub rewriting: bool,
    /// The lowest offset sent to a server that may have been started again since, and not compared
    /// after that. While set, only a check of the whole file can rule out a gap.
    pub suspect_from: Option<u64>,
    /// The server was seen to have been started again: another pid.
    pub restart_seen: bool,
    pub resume_points: Vec<ResumePoint>,
    /// An old connection may still have the file open, and may cut it later (08, 11.3). Only proof
    /// that it is gone clears it.
    pub old_writer: Option<DataPorts>,
    /// Set once, as `step` becomes [`UploadStep::Done`].
    pub result: Option<UploadResult>,
}

impl FileUpload {
    /// One that has sent nothing.
    pub fn new(
        index: u32,
        source: SourceFile,
        folder: RemotePath,
        name: RemoteName,
        if_exists: IfExists,
    ) -> Self {
        Self {
            index,
            source,
            folder,
            final_name: name,
            partial_name: None,
            in_place: false,
            if_exists,
            step: UploadStep::Sending,
            sent_mark: 0,
            confirmed: 0,
            compared_to: 0,
            rewriting: false,
            suspect_from: None,
            restart_seen: false,
            resume_points: Vec::new(),
            old_writer: None,
            result: None,
        }
    }

    pub fn final_path(&self) -> RemotePath {
        self.folder.join(self.final_name.clone())
    }

    /// What is written to. `None` until that is chosen.
    pub fn partial_path(&self) -> Option<RemotePath> {
        if self.in_place {
            return Some(self.final_path());
        }
        Some(self.folder.join(self.partial_name.clone()?))
    }

    /// What can be said of it, given how much was read back at the end.
    pub fn result_with(&self, checked: Checked) -> UploadResult {
        UploadResult {
            checked,
            interrupted: !self.resume_points.is_empty(),
            restart_seen: self.restart_seen,
            suspect: self.suspect_from.is_some(),
            old_writer: self.old_writer.is_some(),
        }
    }
}

// --- the result ---------------------------------------------------------------------------------

/// How much of a finished file was compared with the source, beside its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Checked {
    /// Nothing: the server lets nobody read.
    SizeOnly,
    /// Its last part, and wherever another connection had gone on.
    ResumePoints,
    /// All of it, or a checksum the server made.
    WholeFile,
}

/// How sure it is that a finished file is whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UploadResult {
    pub checked: Checked,
    pub interrupted: bool,
    pub restart_seen: bool,
    /// See [`FileUpload::suspect_from`].
    pub suspect: bool,
    /// See [`FileUpload::old_writer`].
    pub old_writer: bool,
}

impl UploadResult {
    /// Nothing is left that could have damaged it, or still could.
    pub fn is_settled(&self) -> bool {
        !self.old_writer
            && (self.checked == Checked::WholeFile
                || (self.checked == Checked::ResumePoints && !self.restart_seen && !self.suspect))
    }

    /// What the user is told: never more than is known.
    pub fn text(&self, host: &str) -> String {
        let again = format!("Restart the FTP server on {host}, then choose Check again.");
        match (self.old_writer, self.checked) {
            (true, Checked::SizeOnly) => format!(
                "Uploaded, but only the size could be checked, and an old connection may still change it. {again}"
            ),
            (true, _) => {
                format!("Uploaded and checked, but an old connection may still change it. {again}")
            }
            (false, Checked::SizeOnly) => "Uploaded. Only the size could be checked.".into(),
            (false, Checked::WholeFile) => "Uploaded. Whole file checked.".into(),
            (false, Checked::ResumePoints) if self.restart_seen => format!(
                "Uploaded. Size and resume points checked. {host} restarted on the way, so check the whole file to be sure."
            ),
            (false, Checked::ResumePoints) if self.interrupted || self.suspect => {
                "Uploaded. Size and resume points checked.".into()
            }
            (false, Checked::ResumePoints) => "Uploaded. Size and last part checked.".into(),
        }
    }

    /// What the details add. `None` if nothing needs to be.
    pub fn note(&self, host: &str) -> Option<String> {
        (self.suspect && self.checked != Checked::WholeFile).then(|| {
            format!(
                "{host} may have restarted on the way. Only a check of the whole file can rule out a gap."
            )
        })
    }
}

// --- the plan: one file, or a folder of them ----------------------------------------------------

/// Everything an upload is to send, decided once as it is created. One file is a plan of one.
///
/// It is kept in a file of its own beside the record, as it can have thousands of entries: written
/// when a file begins or ends, by the engine. The window gets it only on asking.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UploadPlan {
    /// To be there before any file is sent, parents before children.
    pub folders: Vec<RemotePath>,
    pub files: Vec<PlannedFile>,
    /// Links and junctions, which aren't followed, and what couldn't be read or named.
    pub left_out: Vec<LeftOut>,
}

impl UploadPlan {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.source.size).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    pub source: SourceFile,
    pub folder: RemotePath,
    pub name: RemoteName,
    pub state: FileState,
}

/// Where one file of an upload stands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FileState {
    /// Not begun, or begun and not ended: then it is among [`UploadDetails::files`].
    #[default]
    Unfinished,
    Done {
        /// The name it got in the end.
        name: RemoteName,
        result: UploadResult,
    },
    /// The user's choice, as something had its name.
    Skipped,
    Failed(Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOut {
    pub path: PathBuf,
    /// For the user.
    pub why: String,
}

/// Of a folder, how its files are doing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FolderProgress {
    /// The folder on this computer. For showing and opening only.
    pub source: PathBuf,
    pub files_at_once: FilesAtOnce,
    pub total: u32,
    pub done: u32,
    pub skipped: u32,
    pub failed: u32,
    /// Bytes of the files that are done, for the sum: see [`UploadDetails::confirmed`].
    pub done_bytes: u64,
    /// The done ones whose result isn't [settled](UploadResult::is_settled).
    pub unsettled: u32,
    /// The folder on the server may be used: there was none before this upload, or the user said
    /// so. Saved before it is made there.
    pub is_ours: bool,
}

// --- what is kept -------------------------------------------------------------------------------

/// What lasts of an upload, beside its [`DownloadInfo`](crate::state::DownloadInfo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadDetails {
    /// `None` once the server was taken off the list. The upload can still go on, with the address.
    pub server: Option<ServerId>,
    pub address: ServerAddress,
    /// The folder on the server that the file, or the folder, goes into.
    pub folder: RemotePath,
    /// What the user called it there. The final name of a file is in [`FileUpload::final_name`].
    pub name: RemoteName,
    pub if_exists: IfExists,
    /// Read the whole file back at the end.
    pub check_whole: bool,
    /// As of the last connection.
    pub greeting: Option<Greeting>,
    /// `None` for a single file.
    pub progress: Option<FolderProgress>,
    /// The files begun and not ended, each at most once, by `index`. For a single file always
    /// exactly that one, also when it is done.
    pub files: Vec<FileUpload>,
    /// What it needs to be told before it can go on. Its status is not `Downloading` then.
    pub question: Option<Question>,
    /// What it waits for while it has given its place back. Its status is `Queued` then.
    pub waiting: Option<Waiting>,
}

impl UploadDetails {
    /// What the server has of all its files. `bytes_downloaded` is always this.
    pub fn confirmed(&self) -> u64 {
        let done = self.progress.as_ref().map_or(0, |all| all.done_bytes);
        done + self.files.iter().map(|file| file.confirmed).sum::<u64>()
    }

    pub fn is_folder(&self) -> bool {
        self.progress.is_some()
    }

    /// The user's own file or folder. For showing and opening only.
    pub fn source(&self) -> Option<&PathBuf> {
        match &self.progress {
            Some(folder) => Some(&folder.source),
            None => self.files.first().map(|file| &file.source.path),
        }
    }
}

/// An unfinished upload: what lasts, and its connections.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadTransfer {
    pub details: UploadDetails,
    /// One for each file being sent or checked. Its [`Claim::block`](crate::state::Claim) is that
    /// file's [`FileUpload::index`], and its `bytes_downloaded` what it has sent.
    pub streams: Vec<Stream>,
}

/// Why an upload has given its place in the queue back, though the user didn't pause it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub reason: WaitReason,
    pub since: UnixMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitReason {
    /// The server can't be reached, for this reason.
    Server(Error),
    /// The file, or its drive, isn't there.
    SourceMissing(PathBuf),
    /// Another program has it open for writing.
    SourceInUse(PathBuf),
}

impl WaitReason {
    /// For the user.
    pub fn text(&self, host: &str) -> String {
        let name = |path: &PathBuf| match path.file_name() {
            Some(name) => name.to_string_lossy().into_owned(),
            None => path.to_string_lossy().into_owned(),
        };
        match self {
            Self::Server(_) => {
                format!("Waiting for {host}. Is it on and is its FTP server running?")
            }
            Self::SourceMissing(path) => format!("{} can’t be found on this PC.", name(path)),
            Self::SourceInUse(path) => format!(
                "{} is being changed by another program. Close it there to go on.",
                name(path)
            ),
        }
    }
}

// --- questions ----------------------------------------------------------------------------------

/// Counts an upload's questions, so that an answer never lands on another one than was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QuestionId(pub u64);

/// Something only the user can decide. It is part of the upload's record, so it is still there after
/// a restart. Never holds a password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub id: QuestionId,
    /// Which file it is about, by [`FileUpload::index`]. `None` if about all of it.
    pub file: Option<u32>,
    pub kind: QuestionKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionKind {
    /// The server wants a user and password; `refused` if it turned those it was given away.
    LogIn { refused: bool },
    /// Something has the final name.
    NameTaken {
        name: RemoteName,
        is_folder: bool,
        size: Option<u64>,
        modified: Option<UnixMillis>,
    },
    /// The folder to be made is there already.
    FolderTaken { name: RemoteName },
    /// The file on this computer isn't the one the upload began with.
    SourceChanged,
    /// The unfinished file is gone from the server.
    PartMissing,
    /// It isn't what was sent: larger, or no part of it matches.
    PartChanged,
    /// The server won't let it go on where it stopped.
    CannotResume,
    /// The server lets nobody read, so what is there can't be compared.
    CannotReadBack,
    /// After several repairs it still differs.
    KeepsChanging,
    /// The whole file is there, but the server won't give it its name.
    RenameRefused { partial: RemoteName, error: Error },
    /// The finished file has changed since: an old connection cut it.
    DamagedLater,
}

/// What a [`Question`] can be answered with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Checked against the server by using it.
    LogIn {
        user: String,
        password: Secret,
        /// Save it with the server.
        remember: bool,
    },
    KeepBoth,
    /// The one there goes, once the new one is whole.
    Replace,
    /// This file isn't sent, or not renamed. What is on the server stays.
    Skip,
    NewName(RemoteName),
    /// Into the folder that is there, with this for every file whose name is taken.
    Merge(IfExists),
    /// Go on from what the server has: by its size only, or once more, as the question says.
    GoOn,
    /// From the first byte, in a new unfinished file. Only ever said by the user.
    StartAgain,
    /// It stays under the name it has.
    LeaveAsIs,
}

impl Answer {
    pub fn choice(&self) -> Choice {
        match self {
            Self::LogIn { .. } => Choice::LogIn,
            Self::KeepBoth => Choice::KeepBoth,
            Self::Replace => Choice::Replace,
            Self::Skip => Choice::Skip,
            Self::NewName(_) => Choice::NewName,
            Self::Merge(_) => Choice::Merge,
            Self::GoOn => Choice::GoOn,
            Self::StartAgain => Choice::StartAgain,
            Self::LeaveAsIs => Choice::LeaveAsIs,
        }
    }
}

/// An [`Answer`] without what is typed in: a button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Choice {
    LogIn,
    KeepBoth,
    Replace,
    Skip,
    NewName,
    Merge,
    GoOn,
    StartAgain,
    LeaveAsIs,
}

impl Question {
    /// What it can be answered with, the one offered first in front. Cancelling the upload is always
    /// possible beside them.
    pub fn choices(&self) -> &'static [Choice] {
        use Choice::*;
        match &self.kind {
            QuestionKind::LogIn { .. } => &[LogIn],
            // A folder is never replaced by a file.
            QuestionKind::NameTaken {
                is_folder: true, ..
            } => &[KeepBoth, NewName, Skip],
            QuestionKind::NameTaken { .. } => &[KeepBoth, NewName, Replace, Skip],
            QuestionKind::FolderTaken { .. } => &[NewName, Merge],
            QuestionKind::SourceChanged => &[GoOn, StartAgain, Skip],
            QuestionKind::PartMissing => &[GoOn, StartAgain, Skip],
            QuestionKind::PartChanged => &[StartAgain, Skip],
            QuestionKind::CannotResume => &[GoOn, StartAgain, Skip],
            QuestionKind::CannotReadBack => &[GoOn, StartAgain, Skip],
            QuestionKind::KeepsChanging => &[GoOn, StartAgain, Skip],
            QuestionKind::RenameRefused { .. } => &[GoOn, LeaveAsIs],
            QuestionKind::DamagedLater => &[GoOn, LeaveAsIs],
        }
    }

    /// Whether this is the answer to it. The engine refuses any other.
    pub fn takes(&self, id: QuestionId, answer: &Answer) -> bool {
        self.id == id && self.choices().contains(&answer.choice())
    }

    /// Whether the first choice may stand out. Not where any of them loses something.
    pub fn has_default(&self) -> bool {
        matches!(
            self.kind,
            QuestionKind::LogIn { .. }
                | QuestionKind::NameTaken { .. }
                | QuestionKind::FolderTaken { .. }
        )
    }
}

// --- what the user asks for ---------------------------------------------------------------------

/// One file or one folder to send. Several dropped at once are as many of these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadRequest {
    pub source: PathBuf,
    pub server: ServerId,
    pub folder: RemotePath,
    /// Its name there.
    pub name: RemoteName,
    pub if_exists: IfExists,
    pub check_whole: bool,
    /// Counts for a folder only.
    pub files_at_once: FilesAtOnce,
    /// The networks to start on. Every other one starts switched off. For a single file, the first
    /// that gets there is used.
    pub networks: Vec<NetworkId>,
}

/// What is at a path the user picked, before anything is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSummary {
    pub path: PathBuf,
    /// The name offered for it on the server. `None` if no server could take it as it is.
    pub name: Option<RemoteName>,
    pub is_folder: bool,
    pub files: u32,
    pub bytes: u64,
    pub left_out: Vec<LeftOut>,
}

/// What becomes of the unfinished file on the server when an upload is stopped for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Leftover {
    Keep,
    /// Only if it is surely the one that was sent, and otherwise it stays and is named.
    Delete,
}

/// How to look at finished files again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CheckAgain {
    /// Read all of them back, not only what may have been damaged.
    pub whole: bool,
    /// The user says that the FTP server was started again since: no old connection is left.
    pub server_restarted: bool,
}

/// As a button.
impl fmt::Display for Leftover {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Keep => "Stop and keep it",
            Self::Delete => "Stop and delete",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> SourceFile {
        SourceFile {
            path: r"D:\a.pkg".into(),
            identity: FileIdentity::new(1, 2),
            size: 10,
            modified: 5,
            changed: Some(6),
        }
    }

    #[test]
    fn a_source_is_the_same_only_if_nothing_differs() {
        let was = source();
        assert_eq!(was.compare(&source()), SameSource::Yes);
        let with = |change: fn(&mut SourceFile)| {
            let mut now = source();
            change(&mut now);
            was.compare(&now)
        };
        assert_eq!(with(|s| s.size = 11), SameSource::No);
        let other = |s: &mut SourceFile| s.identity = FileIdentity::new(1, 3);
        assert_eq!(with(other), SameSource::No);
        assert_eq!(with(|s| s.modified = 9), SameSource::CompareHashes);
        assert_eq!(with(|s| s.changed = Some(9)), SameSource::CompareHashes);
        // A drive that keeps no such time never proves anything by it.
        let mut fat = source();
        fat.changed = None;
        assert_eq!(fat.compare(&fat.clone()), SameSource::CompareHashes);
    }

    #[test]
    fn a_result_never_says_more_than_is_known() {
        let good = UploadResult {
            checked: Checked::ResumePoints,
            interrupted: false,
            restart_seen: false,
            suspect: false,
            old_writer: false,
        };
        assert_eq!(good.text("PS5"), "Uploaded. Size and last part checked.");
        assert!(good.is_settled());
        for (result, start, settled) in [
            (
                UploadResult {
                    interrupted: true,
                    ..good
                },
                "Uploaded. Size and resume points checked.",
                true,
            ),
            (
                UploadResult {
                    suspect: true,
                    ..good
                },
                "Uploaded. Size and resume points checked.",
                false,
            ),
            (
                UploadResult {
                    restart_seen: true,
                    ..good
                },
                "Uploaded. Size and resume points checked. PS5 restarted",
                false,
            ),
            (
                UploadResult {
                    checked: Checked::WholeFile,
                    restart_seen: true,
                    suspect: true,
                    ..good
                },
                "Uploaded. Whole file checked.",
                true,
            ),
            (
                UploadResult {
                    checked: Checked::SizeOnly,
                    ..good
                },
                "Uploaded. Only the size",
                false,
            ),
            // An old connection comes before everything, a whole check too.
            (
                UploadResult {
                    checked: Checked::WholeFile,
                    old_writer: true,
                    ..good
                },
                "Uploaded and checked, but an old",
                false,
            ),
            (
                UploadResult {
                    checked: Checked::SizeOnly,
                    old_writer: true,
                    ..good
                },
                "Uploaded, but only the size",
                false,
            ),
        ] {
            let text = result.text("PS5");
            assert!(text.starts_with(start), "{text}");
            assert_eq!(result.is_settled(), settled, "{result:?}");
            let has_note = result.suspect && result.checked != Checked::WholeFile;
            assert_eq!(result.note("PS5").is_some(), has_note);
        }
    }

    fn question(kind: QuestionKind) -> Question {
        Question {
            id: QuestionId(3),
            file: Some(0),
            kind,
        }
    }

    #[test]
    fn an_answer_counts_only_for_its_own_question_and_choices() {
        let taken = |is_folder| {
            question(QuestionKind::NameTaken {
                name: RemoteName::new("a").unwrap(),
                is_folder,
                size: None,
                modified: None,
            })
        };
        assert_eq!(taken(false).choices()[0], Choice::KeepBoth);
        assert!(taken(false).takes(QuestionId(3), &Answer::Replace));
        // A late answer, to a question that has gone.
        assert!(!taken(false).takes(QuestionId(2), &Answer::Replace));
        assert!(!taken(false).takes(QuestionId(3), &Answer::StartAgain));
        // A folder can't be replaced.
        assert!(!taken(true).takes(QuestionId(3), &Answer::Replace));
    }

    #[test]
    fn nothing_that_loses_data_is_offered_first() {
        let name = RemoteName::new("a").unwrap();
        for kind in [
            QuestionKind::LogIn { refused: true },
            QuestionKind::NameTaken {
                name: name.clone(),
                is_folder: false,
                size: None,
                modified: None,
            },
            QuestionKind::FolderTaken { name: name.clone() },
            QuestionKind::SourceChanged,
            QuestionKind::PartMissing,
            QuestionKind::PartChanged,
            QuestionKind::CannotResume,
            QuestionKind::CannotReadBack,
            QuestionKind::KeepsChanging,
            QuestionKind::RenameRefused {
                partial: name,
                error: Error::other("no"),
            },
            QuestionKind::DamagedLater,
        ] {
            let question = question(kind);
            let first = question.choices()[0];
            if question.has_default() {
                assert!(!matches!(first, Choice::Replace | Choice::StartAgain));
                assert!(!matches!(first, Choice::Merge), "{question:?}");
            }
        }
    }

    #[test]
    fn a_typed_password_shows_nowhere() {
        let answer = Answer::LogIn {
            user: "me".into(),
            password: Secret::new("secret"),
            remember: true,
        };
        assert!(!format!("{answer:?}").contains("secret"));
    }
}
