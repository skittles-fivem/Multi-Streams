//! Uploads: what is to be sent, their runs, questions, and the place in the queue they give back
//! (08, 10 to 15).
//!
//! The file on this computer is the user's own. Nothing here writes to it, renames or deletes it:
//! an upload's [`Runtime`] has no partial file, no request and no destination, so what downloads do
//! with theirs can't happen to it.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use multi_streams_fsio::UploadSource;
use multi_streams_fsio::source::{FolderContents, look, read_folder};
use multi_streams_ftp::ServerCall;
use multi_streams_store::{Saved, UploadRecord, plan_of_one};
use multi_streams_transfer::upload::UploadJob;
use multi_streams_transfer::uploader::rename_folder;
use multi_streams_types::engine::Change;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::{DownloadId, NetworkId};
use multi_streams_types::protocol::Direction;
use multi_streams_types::remote::{
    FilesAtOnce, RemoteName, RemotePath, ResumeSupport, ServerAddress, ServerLogin,
};
use multi_streams_types::shell::{Toast, ToastClick};
use multi_streams_types::state::{
    Details, Download, DownloadInfo, DownloadNetwork, DownloadStatus, NetworkStatus, Secret,
    Transfer, UnixMillis,
};
use multi_streams_types::transfer::{RunId, SaveTicket, Stop};
use multi_streams_types::upload::{
    Answer, CheckAgain, FileState, FileUpload, FolderProgress, Leftover, PlannedFile, Question,
    QuestionId, QuestionKind, SourceFile, SourceSummary, UploadDetails, UploadPlan, UploadRequest,
    UploadStep, UploadTransfer, WaitReason, Waiting,
};
use tokio::sync::{Notify, watch};

use crate::core::{Core, Runtime, Working, no_such_download, refused};
use crate::run::next;
use crate::speeds::clear_speeds;
use crate::start::new_id;
use crate::step::step;
use crate::turns::Turns;

const NO_SUCH_QUESTION: &str = "That question isn’t there any more.";

/// What only the manager knows of an upload.
pub(crate) struct UploadPart {
    /// Every file, and where it stands. Of a single file it is only what the upload began with: see
    /// [`plan_of_one`].
    pub plan: Arc<UploadPlan>,
    /// The folder got another name since the plan was saved, or a file in it was another when it was
    /// sent.
    pub plan_is_unsaved: bool,
    /// Files that are over, or not over any more, which the plan on the disk doesn't say yet.
    ended: Vec<(u32, FileState)>,
    /// Never saved with the upload, nor shown.
    password: Option<Secret>,
    /// The user typed in a login that the saved server doesn't have.
    has_own_login: bool,
    /// Its transfer has said that no file is left, in this run.
    pub has_ended: bool,
    /// The next run looks at finished files again.
    check: Option<CheckAgain>,
    /// For whoever looks now and then whether it can go on.
    look: Rc<Notify>,
    /// Counts the times it began to wait, so that only the last look goes on.
    waits: u64,
    /// What was there when it last gave its place back to wait for its server.
    had: Option<(u64, u32)>,
    /// How often in a row it has given its place back since, with no more there each time.
    in_vain: u32,
    /// The user stopped it for good, and that is on the disk: whatever happens, it doesn't go on.
    pub stopped: Option<Leftover>,
    /// Its record is written by one at a time: what the plan says must be on the disk before the
    /// record that counts on it.
    pub saving: Rc<Turns>,
}

impl UploadPart {
    pub fn new(plan: UploadPlan, password: Option<Secret>) -> Self {
        Self {
            plan: Arc::new(plan),
            plan_is_unsaved: false,
            ended: Vec::new(),
            password,
            has_own_login: false,
            has_ended: false,
            check: None,
            look: Rc::default(),
            waits: 0,
            had: None,
            in_vain: 0,
            stopped: None,
            saving: Rc::default(),
        }
    }
}

/// Whether two paths name the same file, as Windows sees them.
fn is_same_path(one: &Path, other: &Path) -> bool {
    one.to_string_lossy().to_lowercase() == other.to_string_lossy().to_lowercase()
}

/// Whether the server may be there later, or have room then.
fn is_worth_waiting(error: &Error) -> bool {
    error.is_connection()
        || matches!(
            error.kind(),
            ErrorKind::TooManyConnections | ErrorKind::NoRoute
        )
}

/// Whether the next file would hear the same: nobody answers, or nobody gets in.
fn concerns_the_server(error: &Error) -> bool {
    is_worth_waiting(error)
        || matches!(
            error.kind(),
            ErrorKind::LoginRefused | ErrorKind::LoginNeeded
        )
}

/// How long one leaves its place to others that want it, after so many runs that brought nothing.
fn leaves_its_place_for(give_back: Duration, in_vain: u32) -> Duration {
    match in_vain {
        0 => Duration::ZERO,
        times => give_back * (1 << (times - 1).min(4)),
    }
}

/// The name that is asked for when nothing else is given: `None` for a drive.
fn offered_name(path: &Path) -> Option<RemoteName> {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(RemoteName::new)
}

enum Source {
    File(SourceFile),
    Folder(FolderContents),
}

/// Blocks.
fn read_source(path: &Path) -> Result<Source, Error> {
    if !path.is_absolute() {
        return Err(refused("Choose a file or folder on this PC."));
    }
    let seen = std::fs::metadata(path).map_err(|error| Error::from_source(&error))?;
    match seen.is_dir() {
        true => read_folder(path).map(Source::Folder),
        false => look(path).map(Source::File),
    }
}

fn plan_of(contents: FolderContents, top: &RemotePath) -> UploadPlan {
    let inside = |folders: &[RemoteName]| {
        let folders = folders.iter().cloned();
        folders.fold(top.clone(), |path, folder| path.join(folder))
    };
    let folders = contents.folders.iter().map(|folders| inside(folders));
    UploadPlan {
        folders: std::iter::once(top.clone()).chain(folders).collect(),
        files: contents
            .files
            .into_iter()
            .map(|file| PlannedFile {
                folder: inside(&file.folders),
                source: file.source,
                name: file.name,
                state: FileState::Unfinished,
            })
            .collect(),
        left_out: contents.left_out,
    }
}

/// Brings the name and the link that are shown in line with what it is called on the server.
fn show_names(runtime: &mut Runtime) {
    let Some(details) = runtime.upload_details() else {
        return;
    };
    let path = match (details.is_folder(), details.files.first()) {
        (false, Some(file)) => file.final_path(),
        _ => details.folder.join(details.name.clone()),
    };
    let link = details.address.link(&path);
    let info = &mut runtime.download.info;
    if let Some(name) = path.name() {
        info.file_name = name.to_string();
    }
    info.url = link;
}

/// What is saved of it, beside its plan. `None` for a download.
fn record_of(runtime: &Runtime, saved_at: i64) -> Option<UploadRecord> {
    Some(UploadRecord {
        saved_at,
        info: runtime.download.info.clone(),
        details: runtime.upload_details()?.clone(),
    })
}

/// How an upload ended, from what each of its files came to.
enum End {
    Completed(Toast),
    /// Every file was skipped.
    Skipped,
    Failed(Error),
}

fn files(count: usize) -> String {
    match count {
        1 => "1 file".into(),
        count => format!("{count} files"),
    }
}

/// Never says done unless each file is, and the server has all that there is to send.
fn end_of(runtime: &Runtime) -> End {
    let id = runtime.download.id();
    let incomplete = || {
        let text = "The upload stopped before every file was sent. Try again.";
        End::Failed(Error::new(ErrorKind::Incomplete, text))
    };
    let (Some(details), Some(upload)) = (runtime.upload_details(), &runtime.upload) else {
        return incomplete();
    };
    if !upload.has_ended {
        return incomplete();
    }
    let info = &runtime.download.info;
    let (mut done, mut skipped, mut failed, mut left) = (0, 0, 0, 0);
    let mut first_error = None;
    for file in &upload.plan.files {
        match &file.state {
            FileState::Done { .. } => done += 1,
            FileState::Skipped => skipped += 1,
            FileState::Unfinished => left += 1,
            FileState::Failed(error) => {
                failed += 1;
                first_error.get_or_insert(error);
            }
        }
    }
    if let Some(error) = first_error {
        let text = match (failed, upload.plan.files.len()) {
            (1, 1) => return End::Failed(error.clone()),
            (failed, _) => format!(
                "{} couldn’t be uploaded: {}",
                files(failed),
                error.user_text()
            ),
        };
        return End::Failed(Error::other(text));
    }
    if left > 0 {
        return incomplete();
    }
    if done == 0 && skipped > 0 {
        return End::Skipped;
    }
    let is_whole = details.confirmed() == info.total_bytes
        && info.bytes_downloaded == info.total_bytes
        && details
            .files
            .iter()
            .all(|file| file.step == UploadStep::Done && file.result.is_some());
    if !is_whole {
        return incomplete();
    }
    let host = &details.address.host;
    let result = details.files.first().and_then(|file| file.result);
    let text = match (&details.progress, result) {
        (None, Some(result)) => format!("{}: {}", info.file_name, result.text(host)),
        (Some(folder), _) => {
            let mut text = format!("{}: {} uploaded.", info.file_name, files(done));
            if skipped > 0 {
                text.push_str(&format!(" {} skipped.", files(skipped)));
            }
            if folder.unsettled > 0 {
                let unsettled = files(folder.unsettled as usize);
                text.push_str(&format!(" {unsettled} should be checked again."));
            }
            text
        }
        (None, None) => return incomplete(),
    };
    let is_settled = match &details.progress {
        Some(folder) => folder.unsettled == 0,
        None => result.is_some_and(|result| result.is_settled()),
    };
    let title = match is_settled {
        true => "Uploaded",
        // As the window says it.
        false => "Uploaded, but something may be missing",
    };
    End::Completed(Toast {
        title: title.into(),
        body: text,
        on_click: ToastClick::Reveal(id),
    })
}

impl Core {
    pub fn is_upload(&self, id: DownloadId) -> bool {
        self.with(id, |rt| rt.is_upload()) == Some(true)
    }

    // --- starting -------------------------------------------------------------------------------

    pub async fn look_at_source(&self, path: PathBuf) -> Result<SourceSummary, Error> {
        self.disk(move || {
            let source = read_source(&path)?;
            let name = offered_name(&path);
            let bytes = |file: &SourceFile| file.size;
            Ok(match source {
                Source::File(file) => SourceSummary {
                    path,
                    name,
                    is_folder: false,
                    files: 1,
                    bytes: file.size,
                    left_out: Vec::new(),
                },
                Source::Folder(contents) => SourceSummary {
                    path,
                    name,
                    is_folder: true,
                    files: contents.files.len() as u32,
                    bytes: contents.files.iter().map(|file| bytes(&file.source)).sum(),
                    left_out: contents.left_out,
                },
            })
        })
        .await
    }

    /// The unfinished upload of that file or folder to that very place, if there is one.
    fn same_upload(
        &self,
        source: &Path,
        address: &ServerAddress,
        request: &UploadRequest,
    ) -> Option<DownloadId> {
        let state = self.state();
        let mut uploads = state.downloads.values().filter(|rt| rt.cancel.is_none());
        let same = uploads.find(|rt| {
            let Some(details) = rt.upload_details() else {
                return false;
            };
            let place = |address: &ServerAddress| {
                (address.protocol, address.host.to_lowercase(), address.port)
            };
            !rt.is_completed()
                && place(&details.address) == place(address)
                && details.folder == request.folder
                && details.name == request.name
                && details
                    .source()
                    .is_some_and(|own| is_same_path(own, source))
        });
        same.map(|rt| rt.download.id())
    }

    pub async fn start_upload(
        self: &Rc<Self>,
        request: UploadRequest,
    ) -> Result<DownloadId, Error> {
        let server = self.server(request.server)?;
        let address = server.login.address.clone();
        if let Some(same) = self.same_upload(&request.source, &address, &request) {
            return Ok(same);
        }
        // Many can be on their way at once, and they wait in the order they were asked for in,
        // whichever is on the disk first.
        let place = self.last_place();
        let path = request.source.clone();
        let source = self.disk(move || read_source(&path)).await?;
        self.refresh_networks().await;
        let present = self.monitor.current().unwrap_or_default();
        if !present.iter().any(|n| request.networks.contains(&n.id)) {
            return Err(refused("Select at least one network"));
        }
        let id = new_id()?;
        let wall = self.wall();
        let whole = request.folder.join(request.name.clone());
        let (plan, progress, files) = match source {
            Source::File(source) => {
                let file = FileUpload::new(
                    0,
                    source,
                    request.folder.clone(),
                    request.name.clone(),
                    request.if_exists,
                );
                (plan_of_one(&file), None, vec![file])
            }
            Source::Folder(contents) => {
                let plan = plan_of(contents, &whole);
                let progress = FolderProgress {
                    source: request.source.clone(),
                    files_at_once: request.files_at_once,
                    total: plan.files.len() as u32,
                    ..FolderProgress::default()
                };
                (plan, Some(progress), Vec::new())
            }
        };
        let is_folder = progress.is_some();
        let networks = present.iter();
        let networks = networks.map(|n| DownloadNetwork::new(n, request.networks.contains(&n.id)));
        let info = DownloadInfo {
            id,
            direction: Direction::Upload,
            url: address.link(&whole),
            file_name: request.name.to_string(),
            total_bytes: plan.total_bytes(),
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
            destination_path: None,
        };
        let details = UploadDetails {
            server: Some(server.id),
            address: address.clone(),
            folder: request.folder.clone(),
            name: request.name.clone(),
            if_exists: request.if_exists,
            check_whole: request.check_whole,
            greeting: server.greeting.clone(),
            progress,
            files,
            question: None,
            waiting: None,
        };
        let download = Download {
            info,
            transfer: Transfer::Upload(Box::new(UploadTransfer {
                details,
                streams: Vec::new(),
            })),
            seq: 0,
        };
        let upload = UploadPart::new(plan, server.login.password.clone());
        let plan = upload.plan.clone();
        let runtime = Runtime::new_upload(download, upload);
        // It is there for good before anyone is told, and before anything is sent.
        let revision = next(&runtime.revision);
        let store = self.store.clone();
        let record = record_of(&runtime, wall).ok_or_else(no_such_download)?;
        let saving = self.disk(move || {
            let saved = (|| {
                if is_folder {
                    store.downloads.save_plan(id, &plan)?;
                }
                step("upload: plan written");
                store.downloads.save_upload(&record, revision)
            })();
            if saved.is_err() {
                let _ = store.downloads.remove(id);
            }
            saved
        });
        saving.await?;
        step("upload: saved");
        // The same may have been asked for twice at once.
        if let Some(same) = self.same_upload(&request.source, &address, &request) {
            let store = self.store.clone();
            self.disk(move || store.downloads.remove(id)).await?;
            return Ok(same);
        }
        let goes_on = {
            let mut state = self.state();
            state.downloads.insert(id, runtime);
            // Else the next launch has it, paused.
            !state.is_suspending && !state.is_broken
        };
        if goes_on {
            self.go_on(id, Some(place)).await;
        }
        Ok(id)
    }

    /// Lets an upload run if there is room, else puts it in line: at `place`, or first.
    async fn go_on(self: &Rc<Self>, id: DownloadId, place: Option<UnixMillis>) {
        let has_room = self.has_room(&self.state());
        if has_room {
            self.begin(id);
            self.save_soon(id);
            return;
        }
        match place {
            Some(place) => self.enqueue_at(id, place),
            None => self.enqueue(id, true),
        }
        self.push(id);
        self.save_now(id).await;
        // Its turn may have come while it was saved.
        self.pump();
    }

    // --- its run --------------------------------------------------------------------------------

    /// The saved server may have got another address or password since.
    fn follow_server(self: &Rc<Self>, id: DownloadId) {
        let (login, moved) = {
            let mut state = self.state();
            let state = &mut *state;
            let Some(runtime) = state.downloads.get_mut(&id) else {
                return;
            };
            let Some(details) = runtime.upload_details() else {
                return;
            };
            let server = (state.servers.iter()).find(|server| Some(server.id) == details.server);
            let own = details.address.clone();
            let (Some(server), Some(upload)) = (server, &mut runtime.upload) else {
                return;
            };
            let login = &server.login;
            let as_user = ServerAddress {
                user: own.user.clone(),
                ..login.address.clone()
            };
            // What the user typed for this one stays, as long as it is for the same server.
            if (upload.has_own_login && own.is_same_login(&as_user))
                || (own == login.address && upload.password == login.password)
            {
                return;
            }
            upload.has_own_login = false;
            upload.password.clone_from(&login.password);
            let is_done = |file: &&PlannedFile| matches!(file.state, FileState::Done { .. });
            let done = upload.plan.files.iter().filter(is_done).count();
            let place = |address: &ServerAddress| (address.host.to_lowercase(), address.port);
            // It is most likely the same console with another address, but only the user knows.
            let moved = (done > 0 && place(&own) != place(&login.address)).then(|| {
                format!(
                    "{} goes on at {}, port {}. {} of it had already gone to {}, port {}, and won’t be sent again.",
                    runtime.download.info.file_name,
                    login.address.host,
                    login.address.port,
                    files(done),
                    own.host,
                    own.port,
                )
            });
            if let Some(details) = runtime.upload_details_mut() {
                details.address = login.address.clone();
            }
            show_names(runtime);
            (login.clone(), moved)
        };
        if let Some(moved) = moved {
            self.log(&moved);
            self.notice(moved);
        }
        self.call_upload(id, |transfer, _| transfer.use_login(login));
    }

    /// Makes what sends it, if there is none.
    fn make_uploader(&self, id: DownloadId) {
        let hashes = self.store.downloads.hashes(id);
        let job = self.with(id, |rt| {
            if rt.transfer.is_some() {
                return None;
            }
            let (details, upload) = (rt.upload_details()?, rt.upload.as_ref()?);
            Some(UploadJob {
                login: ServerLogin {
                    address: details.address.clone(),
                    password: upload.password.clone(),
                },
                plan: upload.plan.clone(),
                hashes,
                greeting: details.greeting.clone(),
            })
        });
        if let Some(job) = job.flatten() {
            let transfer = self.ftp.upload(job);
            self.with(id, |rt| rt.transfer = Some(Working::Upload(transfer)));
        }
    }

    pub fn launch_upload(self: &Rc<Self>, id: DownloadId) {
        self.follow_server(id);
        self.make_uploader(id);
        let prepared = self.with(id, |rt| {
            let upload = rt.upload.as_mut()?;
            upload.has_ended = false;
            let is_failed = |file: &PlannedFile| matches!(file.state, FileState::Failed(_));
            let tries_again = upload.plan.files.iter().any(is_failed);
            if tries_again {
                for file in &mut Arc::make_mut(&mut upload.plan).files {
                    if is_failed(file) {
                        file.state = FileState::Unfinished;
                    }
                }
            }
            Some((tries_again, upload.check.take()))
        });
        let Some((tries_again, check)) = prepared.flatten() else {
            return;
        };
        if tries_again {
            self.call_upload(id, |transfer, cx| transfer.retry_failed(cx));
        }
        if let Some(how) = check {
            self.call_upload(id, |transfer, _| transfer.check_again(how));
        }
        let Some(run) = self.new_run(id) else {
            return;
        };
        self.call(id, |transfer, _| transfer.reset(run));
        self.reconcile(id);
    }

    pub fn file_ended(&self, id: DownloadId, index: u32, state: FileState) {
        self.with(id, |rt| {
            let is_folder = rt.upload_details().is_some_and(UploadDetails::is_folder);
            let Some(upload) = &mut rt.upload else {
                return;
            };
            let plan = Arc::make_mut(&mut upload.plan);
            if let Some(file) = plan.files.get_mut(index as usize) {
                file.state = state.clone();
            }
            // A single file's record says it all.
            if is_folder {
                upload.ended.push((index, state));
            }
        });
    }

    /// The file of a folder had changed before its turn, and this one was sent.
    pub fn source_sent(&self, id: DownloadId, index: u32, source: SourceFile) {
        self.with(id, |rt| {
            let is_folder = rt.upload_details().is_some_and(UploadDetails::is_folder);
            let Some(upload) = rt.upload.as_mut().filter(|_| is_folder) else {
                return;
            };
            let plan = Arc::make_mut(&mut upload.plan);
            if let Some(file) = plan.files.get_mut(index as usize)
                && file.source != source
            {
                file.source = source;
                upload.plan_is_unsaved = true;
            }
        });
    }

    /// A check is through, and has nothing new to say of some files.
    pub fn not_compared(&self, id: DownloadId, count: u32, error: &Error) {
        let Some(name) = self.with(id, |rt| rt.download.info.file_name.clone()) else {
            return;
        };
        let what = match self.with(id, |rt| rt.upload_details().map(UploadDetails::is_folder)) {
            Some(Some(true)) => format!("{} of {name}", files(count as usize)),
            _ => name,
        };
        self.log(format!("{what} could not be compared: {error}"));
        self.notice(format!(
            "{what} couldn’t be compared with what is on this PC, so nothing more is known than before. {}",
            error.user_text()
        ));
    }

    /// A run is over, and nothing is left to send.
    pub async fn conclude_upload(self: &Rc<Self>, id: DownloadId) {
        let wall = self.wall();
        let end = self.with(id, |rt| {
            show_names(rt);
            let end = end_of(rt);
            let info = &mut rt.download.info;
            match &end {
                End::Completed(_) => {
                    info.peak_speed = info.peak_speed.or_else(|| rt.peak.overall());
                    info.status = DownloadStatus::Completed { at: wall };
                }
                End::Skipped => info.status = DownloadStatus::Cancelled,
                End::Failed(_) => {}
            }
            end
        });
        match end {
            None => {}
            Some(End::Completed(toast)) => {
                self.save_now(id).await;
                step("upload: completed saved");
                self.parts.shell.toast(toast);
            }
            Some(End::Failed(error)) => self.fail_download(id, error, false),
            Some(End::Skipped) => {
                self.push(id);
                let store = self.store.clone();
                let removed = self.disk(move || store.downloads.remove(id)).await;
                if let Err(error) = removed {
                    self.log(format!("The record of {id} is still there: {error}"));
                }
                self.forget(id);
                self.hub.change(Change::Removed(id));
            }
        }
    }

    // --- its record -----------------------------------------------------------------------------

    /// Saves an upload as it is now. Whether that is on the disk now: `false` for one that is being
    /// stopped for good, or if something is wrong inside Multi Streams.
    pub async fn write_upload(self: &Rc<Self>, id: DownloadId) -> Result<bool, Error> {
        let turns = self.with(id, |rt| rt.upload.as_ref().map(|u| u.saving.clone()));
        let Some(turns) = turns.flatten() else {
            return Ok(false);
        };
        turns.save(async || self.write_upload_now(id).await).await
    }

    /// With its turn.
    async fn write_upload_now(self: &Rc<Self>, id: DownloadId) -> Result<bool, Error> {
        if self.state().is_broken {
            return Ok(false);
        }
        let wall = self.wall();
        let taken = self.with(id, |rt| {
            if let Some(checkpoint) = rt.checkpoint.take() {
                checkpoint.abort();
            }
            if rt.cancel.is_some() {
                return None;
            }
            let record = record_of(rt, wall)?;
            let revision = next(&rt.revision);
            let upload = rt.upload.as_mut()?;
            let renamed = std::mem::take(&mut upload.plan_is_unsaved);
            let plan = renamed.then(|| upload.plan.clone());
            Some((record, revision, plan, std::mem::take(&mut upload.ended)))
        });
        let Some((record, revision, plan, ended)) = taken.flatten() else {
            return Ok(false);
        };
        let has_new_plan = plan.is_some();
        let store = self.store.clone();
        let states = ended.clone();
        let saving = self.disk(move || {
            step("save: state taken");
            if let Some(plan) = plan {
                store.downloads.save_plan(id, &plan)?;
            }
            if !states.is_empty() {
                store.downloads.save_states(id, &states)?;
                step("upload: files written");
            }
            let saved = store.downloads.save_upload(&record, revision)?;
            step("save: written");
            Ok(saved == Saved::Yes)
        });
        let saved = saving.await;
        if saved.is_err() {
            // The next save makes up for it.
            self.with(id, |rt| {
                if let Some(upload) = &mut rt.upload {
                    upload.plan_is_unsaved |= has_new_plan;
                    upload.ended.splice(0..0, ended);
                }
            });
        }
        saved
    }

    /// The transfer waits for its record to be on the disk, and is told how that went.
    pub fn save_for(self: &Rc<Self>, id: DownloadId, run: RunId, ticket: SaveTicket) {
        let core = self.clone();
        self.spawn(async move {
            let saved = match core.write_upload(id).await {
                Ok(true) => Ok(()),
                Ok(false) => Err(Error::other("The upload could not be saved.")),
                Err(error) => Err(error),
            };
            if let Err(error) = &saved {
                core.log(format!("Upload {id} could not be saved: {error}"));
            }
            let is_live = core.with(id, |rt| {
                rt.is_running() && rt.run.as_ref().is_some_and(|live| live.id == run)
            });
            if is_live == Some(true) {
                step("upload: mark saved");
                core.call_upload(id, |transfer, cx| transfer.saved(ticket, saved, cx));
            }
        });
    }

    // --- questions ------------------------------------------------------------------------------

    /// Only the user knows how to go on. Until then others have its place.
    pub fn ask(self: &Rc<Self>, id: DownloadId, question: Question) {
        let wall = self.wall();
        let cannot_resume = matches!(question.kind, QuestionKind::CannotResume);
        let name = self.with(id, |rt| {
            rt.paused_in_session = true;
            rt.intent += 1;
            clear_speeds(&mut rt.download);
            if let Some(details) = rt.upload_details_mut() {
                details.question = Some(question);
            }
            let info = &mut rt.download.info;
            info.status = DownloadStatus::Paused { since: wall };
            info.scheduled = false;
            info.file_name.clone()
        });
        let Some(name) = name else {
            return;
        };
        self.stop(id, Stop::Paused);
        self.push(id);
        self.parts.shell.toast(Toast {
            title: "An upload needs an answer".into(),
            body: format!("{name} can’t go on by itself."),
            on_click: ToastClick::ShowWindow,
        });
        if cannot_resume {
            let server = self.with(id, |rt| rt.upload_details()?.server).flatten();
            let core = self.clone();
            self.spawn(async move {
                if let Some(server) = server {
                    core.learn(server, None, ResumeSupport::Refused).await;
                }
            });
        }
    }

    pub async fn answer_question(
        self: &Rc<Self>,
        id: DownloadId,
        question: QuestionId,
        answer: Answer,
    ) -> Result<(), Error> {
        let takes = |rt: &mut Runtime| {
            let details = rt.upload_details()?;
            let asked = details.question.as_ref()?;
            (rt.cancel.is_none() && asked.takes(question, &answer)).then(|| asked.clone())
        };
        let is_known = self.with(id, takes).ok_or_else(no_such_download)?;
        is_known.ok_or_else(|| refused(NO_SUCH_QUESTION))?;
        if let Answer::LogIn { user, password, .. } = &answer {
            crate::servers::check_login(user, Some(password))?;
        }
        // Whatever asked is still winding down.
        self.until_idle(id).await;
        let taken = self.with(id, |rt| {
            let asked = takes(rt)?;
            rt.upload_details_mut()?.question = None;
            rt.intent += 1;
            Some(asked)
        });
        let asked = taken.flatten().ok_or_else(|| refused(NO_SUCH_QUESTION))?;
        let mut remembers = None;
        if let Answer::LogIn {
            user,
            password,
            remember,
        } = &answer
        {
            let password = Some(password.clone()).filter(|p| !p.reveal().is_empty());
            let login = self.with(id, |rt| {
                let details = rt.upload_details_mut()?;
                details.address.user.clone_from(user);
                let login = ServerLogin {
                    address: details.address.clone(),
                    password: password.clone(),
                };
                let server = details.server.filter(|_| *remember);
                let upload = rt.upload.as_mut()?;
                upload.has_own_login = true;
                upload.password = password;
                Some((login, server))
            });
            if let Some((login, server)) = login.flatten() {
                remembers = server.map(|server| (server, login.clone()));
                self.make_uploader(id);
                self.call_upload(id, |transfer, _| transfer.use_login(login));
            }
        }
        self.make_uploader(id);
        self.call_upload(id, |transfer, cx| transfer.answered(&asked, &answer, cx));
        self.with(id, |rt| {
            if let (QuestionKind::FolderTaken { .. }, Answer::NewName(name)) =
                (&asked.kind, &answer)
                && let Some(into) = rt.upload_details().map(|details| details.folder.clone())
                && let Some(upload) = &mut rt.upload
            {
                rename_folder(Arc::make_mut(&mut upload.plan), &into, name);
                upload.plan_is_unsaved = true;
            }
            show_names(rt);
        });
        self.push(id);
        if let Some((server, login)) = remembers
            && let Err(error) = self.remember_login(server, login).await
        {
            self.log(format!("The login could not be saved: {error}"));
            self.notice(format!(
                "Multi Streams couldn’t save the login, and will ask for it again after a restart: {}",
                error.user_text()
            ));
        }
        self.save_now(id).await;
        step("upload: answer saved");
        let is_wanted = self.with(id, |rt| {
            rt.is_paused() && !rt.is_busy && rt.cancel.is_none()
        });
        if is_wanted == Some(true) && !self.state().is_suspending {
            self.go_on(id, None).await;
        }
        Ok(())
    }

    // --- giving its place back ------------------------------------------------------------------

    /// It has waited long enough. Others have its place until it can go on.
    pub fn give_back_place(self: &Rc<Self>, id: DownloadId, reason: WaitReason) {
        let since = self.wall();
        self.enqueue(id, true);
        self.with(id, |rt| {
            clear_speeds(&mut rt.download);
            let info = &rt.download.info;
            let ended = rt.upload_details().and_then(|d| d.progress.as_ref());
            let has = (
                info.bytes_downloaded,
                ended.map_or(0, |folder| folder.done + folder.skipped),
            );
            let is_server = matches!(reason, WaitReason::Server(_));
            if let Some(upload) = &mut rt.upload {
                let was = std::mem::replace(&mut upload.had, is_server.then_some(has));
                upload.in_vain = match is_server && was == Some(has) {
                    true => upload.in_vain.saturating_add(1),
                    false => 0,
                };
            }
            if let Some(details) = rt.upload_details_mut() {
                details.waiting = Some(Waiting { reason, since });
            }
        });
        self.stop(id, Stop::Paused);
        self.push(id);
        self.wait_for_its_turn(id);
    }

    /// It is to go on whatever it waited for, or not at all.
    pub fn stop_waiting(&self, id: DownloadId) {
        self.with(id, |rt| {
            if let Some(details) = rt.upload_details_mut() {
                details.waiting = None;
            }
        });
    }

    /// Something may have changed for those that wait: they look at once. `None` for all of them.
    pub fn look_again(&self, id: Option<DownloadId>) {
        let state = self.state();
        let uploads = state.downloads.values();
        for runtime in uploads.filter(|rt| id.is_none_or(|id| rt.download.id() == id)) {
            if let Some(upload) = &runtime.upload {
                upload.look.notify_one();
            }
        }
    }

    /// Looks now and then whether one that gave its place back can go on. Then it is only one of
    /// those in line again, the first, and never takes a place from another.
    pub fn wait_for_its_turn(self: &Rc<Self>, id: DownloadId) {
        let begun = self.with(id, |rt| {
            let upload = rt.upload.as_mut()?;
            upload.waits += 1;
            // Its own, so that an earlier look doesn't take what is meant for this one.
            upload.look = Rc::default();
            Some((upload.waits, upload.look.clone(), upload.in_vain))
        });
        let Some((number, look, in_vain)) = begun.flatten() else {
            return;
        };
        // That the server lets someone in doesn't say that it takes anything. The longer it hasn't,
        // the longer others that want the place go first.
        let own_turn = leaves_its_place_for(self.parts.timings.uploads.give_back, in_vain);
        let mut own_turn = Some(self.now() + own_turn);
        let core = self.clone();
        let still_waits = move |rt: &mut Runtime| {
            let is_ours = rt.upload.as_ref().is_some_and(|u| u.waits == number);
            is_ours && rt.is_queued() && rt.is_waiting() && rt.cancel.is_none()
        };
        self.spawn(async move {
            core.until_idle(id).await;
            let mut tries = 0;
            loop {
                let pause = core.parts.timings.uploads.retry_after(tries);
                let waited = core.unless_quitting(async {
                    tokio::select! {
                        () = look.notified() => true,
                        () = tokio::time::sleep(pause) => false,
                    }
                });
                match waited.await {
                    None => return,
                    // Something is different now.
                    Some(true) => (tries, own_turn) = (0, None),
                    Some(false) => tries = tries.saturating_add(1),
                }
                if core.with(id, still_waits) != Some(true) {
                    return;
                }
                if !core.may_run(&core.state()) {
                    continue;
                }
                if own_turn.is_some_and(|at| core.now() < at) && core.others_want_a_place(id) {
                    continue;
                }
                let Some(held_up) = core.unless_quitting(core.what_holds_up(id)).await else {
                    return;
                };
                if core.with(id, still_waits) != Some(true) {
                    return;
                }
                let is_over = held_up.is_none();
                let is_new = core.with(id, |rt| {
                    let waiting = &mut rt.upload_details_mut()?.waiting;
                    let was = waiting.as_ref().map(|waiting| waiting.reason.clone());
                    match held_up {
                        None => *waiting = None,
                        Some(reason) => {
                            if let Some(waiting) = waiting {
                                waiting.reason = reason;
                            }
                        }
                    }
                    Some(was != waiting.as_ref().map(|waiting| waiting.reason.clone()))
                });
                if is_new.flatten() == Some(true) {
                    core.push(id);
                    core.save_soon(id);
                }
                if is_over {
                    core.pump();
                    return;
                }
            }
        });
    }

    fn others_want_a_place(&self, id: DownloadId) -> bool {
        let state = self.state();
        let mut others = state.downloads.values();
        others.any(|rt| rt.download.id() != id && rt.is_queued() && !rt.is_waiting())
    }

    /// Why it still can't go on. `None` if it can, or if only a run can tell.
    async fn what_holds_up(self: &Rc<Self>, id: DownloadId) -> Option<WaitReason> {
        self.follow_server(id);
        let (reason, call) = self
            .with(id, |rt| {
                let details = rt.upload_details()?;
                let networks = rt.download.info.networks.iter();
                let networks: Vec<NetworkId> = networks
                    .filter(|n| matches!(n.status, NetworkStatus::On | NetworkStatus::Unreachable))
                    .map(|network| network.id.clone())
                    .collect();
                let login = ServerLogin {
                    address: details.address.clone(),
                    password: rt.upload.as_ref()?.password.clone(),
                };
                Some((
                    details.waiting.clone()?.reason,
                    ServerCall { login, networks },
                ))
            })
            .flatten()?;
        match reason {
            WaitReason::SourceMissing(path) | WaitReason::SourceInUse(path) => {
                let file = path.clone();
                let opened = self.disk(move || UploadSource::open(&file).map(drop)).await;
                match opened.err()?.kind() {
                    ErrorKind::SourceMissing => Some(WaitReason::SourceMissing(path)),
                    ErrorKind::SourceInUse => Some(WaitReason::SourceInUse(path)),
                    _ => None,
                }
            }
            reason @ WaitReason::Server(_) if call.networks.is_empty() => Some(reason),
            WaitReason::Server(_) => {
                let reached = self.on_workers(self.ftp.reach(call)).await;
                let error = reached.err().filter(is_worth_waiting)?;
                Some(WaitReason::Server(error))
            }
        }
    }

    // --- stopping for good ----------------------------------------------------------------------

    /// Stops an unfinished upload and takes it off the list. The user's file isn't touched. Where
    /// the unfinished file on the server still is, if it wasn't deleted.
    pub async fn stop_upload(
        self: &Rc<Self>,
        id: DownloadId,
        leftover: Leftover,
    ) -> Result<Option<RemotePath>, Error> {
        let wall = self.wall();
        let (sender, outcome) = watch::channel(None);
        let begun = self.with(id, |rt| {
            if !rt.is_upload() {
                return Err(refused("That is a download. Cancel it instead."));
            }
            if rt.cancel.is_some() {
                return Err(refused("This upload is being stopped already."));
            }
            if rt.is_completed() || matches!(rt.status(), DownloadStatus::Cancelled) {
                return Err(refused("This upload is finished."));
            }
            rt.cancel = Some(outcome);
            rt.intent += 1;
            clear_speeds(&mut rt.download);
            let info = &mut rt.download.info;
            match info.status {
                DownloadStatus::Queued { since, .. } => {
                    info.status = DownloadStatus::Paused { since };
                }
                DownloadStatus::Downloading => {
                    info.status = DownloadStatus::Paused { since: wall };
                }
                _ => {}
            }
            info.scheduled = false;
            if let Some(details) = rt.upload_details_mut() {
                details.waiting = None;
            }
            Ok(())
        });
        begun.ok_or_else(no_such_download)??;
        self.stop(id, Stop::Cancelled);
        self.push(id);
        let core = self.clone();
        let (answer, answered) = tokio::sync::oneshot::channel();
        // On its own, so that it goes on whoever stops waiting for it.
        self.spawn(async move {
            // Before all else, as the rest can take longer than Multi Streams has if the user quits now.
            let store = core.store.clone();
            let noted = core.disk(move || store.downloads.save_stopped(id, leftover));
            match noted.await {
                Ok(()) => {
                    step("stop: noted");
                    core.with(id, |rt| {
                        if let Some(upload) = &mut rt.upload {
                            upload.stopped = Some(leftover);
                        }
                    });
                    core.settled.notify_waiters();
                }
                Err(error) => core.log(format!("That {id} is stopped could not be saved: {error}")),
            }
            let removed = core.finish_stop(id, leftover).await;
            sender.send_replace(Some(removed.clone().map(drop)));
            let _ = answer.send(removed);
        });
        let broke = || Error::other("The upload could not be removed");
        answered.await.unwrap_or_else(|_| Err(broke()))
    }

    /// Goes on with one that the user had stopped for good before Multi Streams ended. Whether it is one.
    pub fn go_on_stopping(self: &Rc<Self>, id: DownloadId) -> bool {
        let (sender, outcome) = watch::channel(None);
        let begun = self.with(id, |rt| {
            let leftover = rt.upload.as_ref()?.stopped?;
            rt.cancel = Some(outcome);
            Some((leftover, rt.download.info.file_name.clone()))
        });
        let Some((leftover, name)) = begun.flatten() else {
            return false;
        };
        let core = self.clone();
        self.spawn(async move {
            let removed = core.finish_stop(id, leftover).await;
            if let (Leftover::Delete, Ok(Some(path))) = (leftover, &removed) {
                // Nobody waits for an answer any more.
                core.notice(format!(
                    "{name} is stopped, but its unfinished file is still on the server: {path}"
                ));
            }
            sender.send_replace(Some(removed.map(drop)));
        });
        true
    }

    /// The rest of stopping one, once that is on the disk. Where its unfinished file still is.
    async fn finish_stop(
        self: &Rc<Self>,
        id: DownloadId,
        leftover: Leftover,
    ) -> Result<Option<RemotePath>, Error> {
        self.until_idle(id).await;
        step("stop: idle");
        let left = self.clear_server(id, leftover).await;
        step("stop: server cleared");
        let store = self.store.clone();
        let removed = self.disk(move || store.downloads.remove(id)).await;
        match &removed {
            Ok(()) => {
                step("stop: record removed");
                self.with(id, |rt| rt.download.info.status = DownloadStatus::Cancelled);
                self.push(id);
                self.forget(id);
                self.hub.change(Change::Removed(id));
            }
            Err(error) => {
                self.log(format!("Upload {id} could not be removed: {error}"));
                let store = self.store.clone();
                let cleared = self.disk(move || store.downloads.clear_stopped(id)).await;
                if let Err(error) = cleared {
                    self.log(format!("{id} will be removed at the next start: {error}"));
                }
                let wall = self.wall();
                self.with(id, |rt| {
                    rt.cancel = None;
                    if let Some(upload) = &mut rt.upload {
                        upload.stopped = None;
                    }
                    rt.download.info.fail(error.clone(), true, wall);
                });
                self.push(id);
                self.save_now(id).await;
            }
        }
        self.pump();
        removed.map(|()| left)
    }

    /// Deletes what an upload left unfinished on the server, if the user wants that and it surely is
    /// the one that was sent. The first that is still there.
    async fn clear_server(self: &Rc<Self>, id: DownloadId, how: Leftover) -> Option<RemotePath> {
        self.follow_server(id);
        let left = self.with(id, |rt| {
            let details = rt.upload_details()?;
            let sent = details.files.iter().filter(|file| {
                // One that has its name, or is being repaired under it, is no unfinished file.
                file.sent_mark > 0 && !file.in_place && file.step != UploadStep::Done
            });
            let sent: Vec<_> = sent.cloned().collect();
            let networks = rt.download.info.networks.iter();
            let networks = networks.filter(|network| {
                network.is_enabled()
                    && network.status != NetworkStatus::Offline
                    && !self.is_used_up(&network.id)
            });
            let call = ServerCall {
                login: ServerLogin {
                    address: details.address.clone(),
                    password: rt.upload.as_ref()?.password.clone(),
                },
                networks: networks.map(|network| network.id.clone()).collect(),
            };
            Some((call, sent))
        });
        let (call, sent) = left.flatten()?;
        let mut still_there = None;
        let mut deletes = how == Leftover::Delete;
        for file in sent {
            let path = file.partial_path();
            let is_gone = deletes && {
                let removing = self.ftp.remove_partial(call.clone(), file);
                let removed = self.on_workers(removing).await;
                removed.unwrap_or_else(|error| {
                    self.log(format!(
                        "What {id} left on the server is still there: {error}"
                    ));
                    // Asking for each of the others would only take as long again.
                    deletes = !concerns_the_server(&error);
                    false
                })
            };
            if !is_gone && still_there.is_none() {
                still_there = path;
            }
        }
        still_there
    }

    // --- the rest -------------------------------------------------------------------------------

    pub async fn set_files_at_once(
        self: &Rc<Self>,
        id: DownloadId,
        files: FilesAtOnce,
    ) -> Result<(), Error> {
        let is_set = self.with(id, |rt| {
            let can = !rt.is_completed() && rt.cancel.is_none();
            let folder = rt.upload_details_mut().and_then(|d| d.progress.as_mut());
            match folder.filter(|_| can) {
                Some(folder) => {
                    folder.files_at_once = files;
                    true
                }
                None => false,
            }
        });
        if !is_set.ok_or_else(no_such_download)? {
            return Err(refused(
                "Only a folder’s upload sends several files at once.",
            ));
        }
        self.call_upload(id, |transfer, cx| transfer.files_at_once_changed(files, cx));
        self.push(id);
        self.save_now(id).await;
        Ok(())
    }

    /// Every file of an upload, finished or not.
    pub async fn upload_plan(&self, id: DownloadId) -> Result<Arc<UploadPlan>, Error> {
        let here = self.with(id, |rt| {
            let details = rt.upload_details()?;
            Some(match details.files.first() {
                Some(file) if !details.is_folder() => Arc::new(plan_of_one(file)),
                _ => rt.upload.as_ref()?.plan.clone(),
            })
        });
        match here {
            Some(Some(plan)) => Ok(plan),
            Some(None) => Err(refused("That is a download.")),
            None => {
                let store = self.store.clone();
                let found = self.disk(move || finished_plan(&store, id)).await?;
                Ok(Arc::new(found.1))
            }
        }
    }

    /// Looks at a finished upload again. It leaves the history for that, and comes back to it.
    pub async fn check_upload(
        self: &Rc<Self>,
        id: DownloadId,
        how: CheckAgain,
    ) -> Result<(), Error> {
        if self.with(id, |_| ()).is_some() {
            return Err(refused("Only a finished upload can be checked again."));
        }
        // Between this and its end, nobody takes it out of the history, or looks at it too.
        let turn = self.history_turn.lock().await;
        let store = self.store.clone();
        let wall = self.wall();
        let reopening = self.disk(move || {
            let (record, plan) = finished_plan(&store, id)?;
            let mut runtime_info = record;
            runtime_info.saved_at = wall;
            if let DownloadStatus::Completed { at } = runtime_info.info.status {
                runtime_info.info.status = DownloadStatus::Paused { since: at };
            }
            store.downloads.reopen_upload(id)?;
            step("check: reopened");
            let reopened = store.downloads.save_upload(&runtime_info, 1).and_then(|_| {
                step("check: saved");
                store.history.remove(&[id])
            });
            if let Err(error) = reopened {
                // It is still in the history, and so stays finished.
                let _ = store.downloads.finish_upload(id);
                return Err(error);
            }
            step("check: out of the history");
            Ok((runtime_info, plan))
        });
        let (record, plan) = reopening.await?;
        let mut details = record.details;
        let server = details.server.and_then(|id| self.server(id).ok());
        details.server = server.as_ref().map(|server| server.id);
        let download = Download {
            info: record.info,
            transfer: Transfer::Upload(Box::new(UploadTransfer {
                details,
                streams: Vec::new(),
            })),
            seq: 0,
        };
        let password = server.and_then(|server| server.login.password);
        let mut upload = UploadPart::new(plan, password);
        upload.check = Some(how);
        let runtime = Runtime::new_upload(download, upload);
        next(&runtime.revision);
        self.show_history_without(id);
        self.state().downloads.insert(id, runtime);
        self.push(id);
        drop(turn);
        if !self.state().is_suspending {
            self.go_on(id, None).await;
        }
        Ok(())
    }

    /// Keeps with the server what a run found out about it.
    pub fn learn_from(self: &Rc<Self>, id: DownloadId) {
        let found = self.with(id, |rt| {
            let details = rt.upload_details()?;
            Some((details.server?, details.greeting.clone()?))
        });
        if let Some((server, greeting)) = found.flatten() {
            let core = self.clone();
            self.spawn(async move {
                core.learn(server, Some(greeting), ResumeSupport::Unknown)
                    .await;
            });
        }
    }
}

/// A finished upload as the history has it, and all of its files. Blocks.
fn finished_plan(
    store: &multi_streams_store::Store,
    id: DownloadId,
) -> Result<(UploadRecord, UploadPlan), Error> {
    let entry = store.history.find(id).value.ok_or_else(no_such_download)?;
    let Details::Upload(details) = entry.details else {
        return Err(refused("That is a download."));
    };
    let plan = match details.files.first() {
        Some(file) if !details.is_folder() => plan_of_one(file),
        _ => store.downloads.finished_plan(id)?.ok_or_else(|| {
            refused("The list of this folder’s files isn’t there any more, so Multi Streams can’t do that.")
        })?,
    };
    let record = UploadRecord {
        saved_at: 0,
        info: entry.info,
        details: *details,
    };
    Ok((record, plan))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_in_vain_leaves_the_place_to_others_for_longer_each_time() {
        let minutes = |times| leaves_its_place_for(Duration::from_secs(120), times).as_secs() / 60;
        assert_eq!(
            [0, 1, 2, 3, 4, 5, 6, 900].map(minutes),
            [0, 2, 4, 8, 16, 32, 32, 32]
        );
    }

    #[test]
    fn a_server_that_says_no_is_not_waited_for() {
        assert!(is_worth_waiting(&Error::new(
            ErrorKind::ConnectionRefused,
            ""
        )));
        assert!(is_worth_waiting(&Error::too_many_connections("PS5")));
        assert!(!is_worth_waiting(&Error::login_refused("PS5")));
        assert!(!is_worth_waiting(&Error::cannot_resume("PS5")));
    }
}
