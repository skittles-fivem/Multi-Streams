//! Cancelling, removing, the history, and showing files (02, 4.15 and 9).

use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use multi_streams_types::engine::{Change, Reply};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::DownloadId;
use multi_streams_types::protocol::Direction;
use multi_streams_types::shell::Shell;
use multi_streams_types::state::{
    Details, DownloadStatus, FinishedDownload, StreamStatus, Transfer,
};
use multi_streams_types::transfer::Stop;
use multi_streams_types::upload::Leftover;
use tokio::sync::watch;

use crate::core::{Core, Runtime, no_such_download, partial_is_unavailable, refused};
use crate::speeds::clear_speeds;
use crate::step::step;

fn entry_of(runtime: &Runtime) -> FinishedDownload {
    FinishedDownload {
        units_written: u32::try_from(runtime.blocks().len()).unwrap_or(u32::MAX),
        info: runtime.download.info.clone(),
        details: runtime.download.transfer.clone().into_details(),
        file_missing: false,
        downloaded_files: Vec::new(),
        file: runtime.identity,
    }
}

/// Sends a finished download's file to the Recycle Bin, if it is still there. Never another that
/// has its name by now. Blocks.
fn recycle(entry: &FinishedDownload, shell: &dyn Shell) -> Result<(), Error> {
    // What was sent is the user's own file, and stays.
    let Some(path) = &entry.info.destination_path else {
        return Ok(());
    };
    let Ok(seen) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    let is_own = match entry.file {
        Some(own) => multi_streams_fsio::identity_of(path).is_ok_and(|file| file == own),
        // From the original app, or an older version.
        None => match entry.info.total_bytes {
            0 => seen.len() == entry.info.bytes_downloaded,
            total => seen.len() == total,
        },
    };
    if !(is_own && seen.is_file()) {
        return Err(refused(
            "Another file has this download’s name now, so nothing was put in the Recycle Bin. You can remove the download from the list and keep the file.",
        ));
    }
    shell.recycle(std::slice::from_ref(path))
}

/// Why a download could not be removed.
struct Uncleaned {
    error: Error,
    /// Its file is still there, and good for going on.
    has_file: bool,
}

impl Core {
    // --- cancelling -----------------------------------------------------------------------------

    /// Stops an unfinished download and deletes everything of it. Whoever asks while it is under
    /// way gets the same answer. Does nothing to one that is finished or just being published.
    ///
    /// Never for an upload, which has nothing here to delete: see [`Self::stop_upload`].
    pub async fn cancel(self: &Rc<Self>, id: DownloadId) -> Result<(), Error> {
        if self.is_upload(id) {
            return Err(refused(
                "Say what becomes of the unfinished file on the server.",
            ));
        }
        let (sender, outcome) = watch::channel(None);
        let wall = self.wall();
        enum Start {
            Not,
            Joins(crate::core::Outcome),
            Begins,
        }
        let start = self.with(id, |rt| {
            if let Some(outcome) = &rt.cancel {
                return Start::Joins(outcome.clone());
            }
            if rt.is_publishing
                || matches!(
                    rt.status(),
                    DownloadStatus::Completed { .. } | DownloadStatus::Cancelled
                )
            {
                return Start::Not;
            }
            rt.cancel = Some(outcome.clone());
            rt.intent += 1;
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
            clear_speeds(&mut rt.download);
            Start::Begins
        });
        match start.ok_or_else(no_such_download)? {
            Start::Not => return Ok(()),
            Start::Joins(outcome) => return wait_for(outcome).await,
            Start::Begins => {}
        }
        self.stop(id, Stop::Cancelled);
        self.push(id);
        let core = self.clone();
        // On its own, so that it goes on whoever stops waiting for it.
        self.spawn(async move {
            let result = core.clean_up(id).await;
            let has_file = result.as_ref().is_err_and(|failed| failed.has_file);
            let result = result.map_err(|failed| failed.error);
            match &result {
                Ok(()) => {
                    core.with(id, |rt| {
                        rt.download.info.status = DownloadStatus::Cancelled;
                        if let Transfer::Http(http) = &mut rt.download.transfer {
                            for stream in &mut http.streams {
                                stream.status = StreamStatus::Cancelled;
                            }
                        }
                    });
                    core.push(id);
                    core.forget(id);
                    core.hub.change(Change::Removed(id));
                }
                Err(error) => {
                    core.log(format!("Download {id} could not be removed: {error}"));
                    core.with(id, |rt| {
                        rt.cancel = None;
                        rt.discard = false;
                        rt.download.info.status = DownloadStatus::Failed {
                            error: error.clone(),
                            resumable: has_file,
                        };
                    });
                    core.push(id);
                    core.save_now(id).await;
                }
            }
            core.pump();
            sender.send_replace(Some(result));
        });
        wait_for(outcome).await
    }

    async fn clean_up(self: &Rc<Self>, id: DownloadId) -> Result<(), Uncleaned> {
        self.until_idle(id).await;
        step("cancel: idle");
        let kept = |error| Uncleaned {
            error,
            has_file: true,
        };
        match self.open_file(id).await {
            Ok(file) => self.disk(move || file.discard()).await.map_err(kept)?,
            // Gone already: there is nothing left to delete. But if its drive isn't there, it is
            // still on that.
            Err(error)
                if error.kind() == ErrorKind::FileNotFound
                    && self.is_partial_drive_there(id).await => {}
            Err(error) if error.kind() == ErrorKind::FileNotFound => {
                return Err(kept(partial_is_unavailable()));
            }
            Err(error) => return Err(kept(error)),
        }
        self.with(id, |rt| rt.file = None);
        step("cancel: discarded");
        let store = self.store.clone();
        let removing = self.disk(move || store.downloads.remove(id));
        removing.await.map_err(|error| Uncleaned {
            error,
            has_file: false,
        })?;
        step("cancel: record removed");
        Ok(())
    }

    /// Lets go of all that is known of a download.
    pub fn forget(&self, id: DownloadId) {
        let runtime = self.state().downloads.remove(&id);
        if let Some(runtime) = runtime {
            if let Some(checkpoint) = &runtime.checkpoint {
                checkpoint.abort();
            }
            // Whoever waits for its run to end finds it gone.
            runtime.idle.notify_waiters();
        }
        self.show_on_desktop();
    }

    // --- the history ----------------------------------------------------------------------------

    /// A finished download leaves the list for the history. Only once that is saved does its own
    /// record go, so that it is never in neither.
    pub async fn move_to_history(self: &Rc<Self>, id: DownloadId) {
        let Some(entry) = self.with(id, |rt| entry_of(rt)) else {
            return;
        };
        let is_upload = self.is_upload(id);
        let store = self.store.clone();
        let saved = entry.clone();
        let moved = self.disk(move || {
            step("history: before");
            store.history.add(&saved)?;
            step("history: added");
            // The next launch finds it completed, and moves it again.
            let _ = match is_upload {
                // Its list is kept, to look at it again.
                true => store.downloads.finish_upload(id),
                false => store.downloads.remove(id),
            };
            step("history: record removed");
            Ok(())
        });
        match moved.await {
            Ok(()) => {
                self.forget(id);
                self.hub.change(Change::Finished(Box::new(entry)));
            }
            Err(error) => {
                self.push(id);
                self.log(format!("The history could not be saved: {error}"));
                // One is enough, however many downloads it is about.
                let last = self.state().history_notice.take();
                if let Some(last) = last {
                    self.dismiss_notice(last);
                }
                let notice = self.notice(format!(
                    "Multi Streams couldn’t save its history, and tries again when it is next started: {}",
                    error.user_text()
                ));
                self.state().history_notice = Some(notice);
            }
        }
    }

    /// Takes a download off the list, whatever state it is in. Only with `recycle` does a finished
    /// one's file go too, to the Recycle Bin.
    ///
    /// Of an upload it touches neither the user's file, which is never recycled, nor the one on the
    /// server.
    pub async fn remove(self: &Rc<Self>, id: DownloadId, recycle: bool) -> Result<(), Error> {
        if recycle && self.is_upload(id) {
            return Err(recycles_no_source());
        }
        loop {
            // One that is just finishing is waited for: then it is known where it is.
            let is_finishing = self.with(id, |rt| rt.is_publishing || rt.is_completed());
            match is_finishing {
                None => return self.remove_finished(id, recycle).await,
                Some(true) => {
                    self.until_idle(id).await;
                    // Still there: the history could not be saved.
                    let entry = self.with(id, |rt| rt.is_completed().then(|| entry_of(rt)));
                    if let Some(entry) = entry.flatten() {
                        return self.remove_kept(id, recycle.then_some(entry)).await;
                    }
                }
                Some(false) => {
                    match self.is_upload(id) {
                        true => drop(self.stop_upload(id, Leftover::Keep).await?),
                        false => self.cancel(id).await?,
                    }
                    // It may have begun to publish just before.
                    if self.with(id, |rt| rt.is_publishing || rt.is_completed()) != Some(true) {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn remove_finished(
        self: &Rc<Self>,
        id: DownloadId,
        with_file: bool,
    ) -> Result<(), Error> {
        let _turn = self.history_turn.lock().await;
        let store = self.store.clone();
        let shell = self.parts.shell.clone();
        let removing = self.disk(move || {
            let entry = store.history.find(id).value.ok_or_else(no_such_download)?;
            let is_upload = entry.info.direction == Direction::Upload;
            if with_file {
                if is_upload {
                    return Err(recycles_no_source());
                }
                recycle(&entry, &*shell)?;
            }
            store.history.remove(&[id])?;
            if is_upload {
                store.downloads.clear_finished(|other| other != id);
            }
            Ok(())
        });
        removing.await?;
        self.show_history_without(id);
        Ok(())
    }

    async fn remove_kept(
        self: &Rc<Self>,
        id: DownloadId,
        with_file: Option<FinishedDownload>,
    ) -> Result<(), Error> {
        let store = self.store.clone();
        let shell = self.parts.shell.clone();
        let removing = self.disk(move || {
            if let Some(entry) = with_file {
                recycle(&entry, &*shell)?;
            }
            store.downloads.remove(id)?;
            // It may have got in, and only its record have stayed.
            let _ = store.history.remove(&[id]);
            Ok(())
        });
        removing.await?;
        self.forget(id);
        self.hub.change(Change::Removed(id));
        Ok(())
    }

    pub fn show_history_without(&self, id: DownloadId) {
        let left = self.hub.read(|state| {
            let entries = state.history.iter();
            entries.filter(|e| e.info.id != id).cloned().collect()
        });
        if let Some(left) = left {
            self.hub.change(Change::History(left));
        }
    }

    pub async fn refresh_history(&self) -> Result<(), Error> {
        let store = self.store.clone();
        let list = self.disk(move || Ok(store.history.list())).await?;
        if let Some(notice) = list.notice {
            self.log(notice.to_string());
        }
        self.hub.change(Change::History(list.value));
        Ok(())
    }

    /// Forgets the finished downloads. Their files stay.
    pub async fn clear_history(&self) -> Result<(), Error> {
        let finishing: Vec<_> = {
            let state = self.state();
            let runtimes = state.downloads.values().filter(|rt| rt.is_completed());
            runtimes.map(|rt| rt.download.id()).collect()
        };
        for id in finishing {
            self.until_idle(id).await;
        }
        let _turn = self.history_turn.lock().await;
        let store = self.store.clone();
        let clearing = self.disk(move || {
            store.history.clear()?;
            let is_kept = |id| store.history.find(id).value.is_some();
            store.downloads.clear_finished(is_kept);
            Ok(())
        });
        clearing.await?;
        self.hub.change(Change::History(Vec::new()));
        Ok(())
    }

    // --- its file -------------------------------------------------------------------------------

    /// Shows a download's file in its folder: the partial one while it isn't finished. Of an upload
    /// the user's own.
    pub async fn reveal(&self, id: DownloadId) -> Result<Reply, Error> {
        let paths = self.with(id, |rt| {
            if let Some(details) = rt.upload_details() {
                return Vec::from_iter(details.source().cloned());
            }
            let destination = rt.download.info.destination_path.clone();
            let partial = rt.partial_path.clone().filter(|_| !rt.is_completed());
            partial.into_iter().chain(destination).collect()
        });
        let shell = self.parts.shell.clone();
        self.show(id, paths, move |path| shell.reveal(path)).await
    }

    /// Opens a finished download's file, or the one that is uploaded.
    pub async fn open(&self, id: DownloadId) -> Result<Reply, Error> {
        // What isn't finished has no file to open, and another may have its name.
        let path = self.with(id, |rt| match (rt.upload_details(), rt.is_completed()) {
            (Some(details), _) => Vec::from_iter(details.source().cloned()),
            (None, true) => Vec::from_iter(rt.download.info.destination_path.clone()),
            (None, false) => Vec::new(),
        });
        let shell = self.parts.shell.clone();
        self.show(id, path, move |path| shell.open(path)).await
    }

    /// The first of `paths` that is there. Without any given, the one the history has. Never one
    /// that a caller names.
    async fn show(
        &self,
        id: DownloadId,
        paths: Option<Vec<PathBuf>>,
        show: impl FnOnce(&std::path::Path) -> Result<(), Error> + Send + 'static,
    ) -> Result<Reply, Error> {
        let store = self.store.clone();
        let is_in_history = paths.is_none();
        let shown = self.disk(move || {
            let paths = match paths {
                Some(paths) => paths,
                None => {
                    let entry = store.history.find(id).value.ok_or_else(no_such_download)?;
                    Vec::from_iter(match &entry.details {
                        Details::Upload(details) => details.source().cloned(),
                        _ => entry.info.destination_path,
                    })
                }
            };
            let path = paths.into_iter().find(|path| path.exists());
            Ok(path.map(|path| show(&path)))
        });
        match shown.await? {
            Some(Ok(())) => return Ok(Reply::Shown(true)),
            Some(Err(error)) => self.log(format!("The file of {id} could not be shown: {error}")),
            // So that the window marks it as missing.
            None if is_in_history => self.refresh_history().await?,
            None => {}
        }
        Ok(Reply::Shown(false))
    }
}

fn recycles_no_source() -> Error {
    refused("That is your own file, so Multi Streams doesn’t delete it.")
}

async fn wait_for(mut outcome: crate::core::Outcome) -> Result<(), Error> {
    match outcome.wait_for(Option::is_some).await {
        Ok(result) => result.clone().unwrap_or(Ok(())),
        Err(_) => Err(Error::other("The download could not be removed")),
    }
}
