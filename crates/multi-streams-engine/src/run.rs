//! A download's life: taking it up, its run, publishing it, pausing, failing (02, 4.6 to 4.8 and
//! 5).

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use multi_streams_fsio::PartialFile;
use multi_streams_http::HttpJob;
use multi_streams_store::{Publication, SavedIdentity};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::{DownloadId, NetworkId};
use multi_streams_types::shell::{Toast, ToastClick};
use multi_streams_types::state::{
    BlockStatus, DownloadStatus, NetworkStatus, StartSource, Streams, Transfer,
};
use multi_streams_types::transfer::{Run, RunId, Stop};
use tokio::time::MissedTickBehavior;

use crate::core::{
    Core, LiveRun, Runtime, State, Working, is_drive_there, no_such_download,
    partial_is_unavailable, refused,
};
use crate::networks::list_networks;
use crate::restore::drop_unwritten;
use crate::speeds::{Meters, clear_speeds, end_upload_streams, sample_speeds};
use crate::step::step;

impl Core {
    // --- beginning ------------------------------------------------------------------------------

    /// Lets a download run, if the schedule does; else it waits in line.
    pub fn begin(self: &Rc<Self>, id: DownloadId) {
        let may_run = self.may_run(&self.state());
        if !may_run {
            self.enqueue(id, false);
            self.push(id);
            let core = self.clone();
            self.spawn(async move {
                core.save_now(id).await;
                core.let_go_of_file(id).await;
            });
            return;
        }
        self.take_up(id);
        self.push(id);
        self.look_after(id);
    }

    /// Makes it a running one, with everything but a run.
    pub fn take_up(&self, id: DownloadId) {
        let listed = self.monitor.current();
        let present = listed.clone().unwrap_or_default();
        let is_present = |network: &_| present.iter().any(|there| there.id == *network);
        let wall = self.wall();
        let mut state = self.state();
        let is_scheduled = state.settings.download_schedule.enabled;
        let State {
            downloads,
            settings,
            ..
        } = &mut *state;
        let Some(runtime) = downloads.get_mut(&id) else {
            return;
        };
        runtime.is_busy = true;
        runtime.paused_in_session = false;
        runtime.paused_for_no_network = false;
        runtime.discard = false;
        if let Some(present) = &listed {
            list_networks(runtime, present);
        }
        let info = &mut runtime.download.info;
        info.scheduled = is_scheduled;
        if let Some(since) = info.stopped_at() {
            let paused = wall.saturating_sub(since).max(0).unsigned_abs();
            info.total_paused_ms = info.total_paused_ms.saturating_add(paused);
        }
        info.status = DownloadStatus::Downloading;
        info.failed_at = None;

        if !info.networks.iter().any(|network| network.is_enabled()) {
            let preferences = &settings.network_preferences;
            let is_hidden =
                |id: &NetworkId| preferences.get(id).is_some_and(|p| p.hidden.is_some());
            let last = runtime.last_switched_off.as_ref();
            // In order of preference. Even one that isn't there: the download then waits for it.
            let mut wanted: Vec<_> = (info.networks.iter_mut())
                .filter(|network| !is_hidden(&network.id))
                .collect();
            wanted.sort_by_key(|network| {
                let was_last = Some(&network.id) == last;
                (!is_present(&network.id), !was_last)
            });
            if let Some(network) = wanted.into_iter().next() {
                network.set_enabled(true);
            }
        }
        for network in &mut info.networks {
            if matches!(
                network.status,
                NetworkStatus::Failed(_) | NetworkStatus::Unreachable
            ) {
                network.status = NetworkStatus::On;
            }
        }
        match &mut runtime.download.transfer {
            Transfer::Http(http) => {
                http.streams.clear();
                for block in &mut http.blocks {
                    if block.status == BlockStatus::Downloading {
                        block.status = BlockStatus::Pending;
                    }
                }
            }
            Transfer::Upload(upload) => {
                upload.streams.clear();
                upload.details.waiting = None;
            }
            _ => {}
        }
    }

    /// Starts the one task that sees a download through its run and what comes after.
    pub fn look_after(self: &Rc<Self>, id: DownloadId) {
        let core = self.clone();
        self.spawn(async move { core.run(id).await });
    }

    async fn run(self: &Rc<Self>, id: DownloadId) {
        if self.is_upload(id) {
            // What the last run was about to send counts as sent, so it is on the disk before this
            // one sends anything.
            if let Err(error) = self.write_upload(id).await {
                self.log(format!("Upload {id} could not be saved: {error}"));
                self.fail_download(id, error, false);
            }
            // It may have been paused meanwhile.
            if self.with(id, |rt| rt.is_downloading()) == Some(true) {
                self.launch_upload(id);
                self.follow(id).await;
                self.wind_down(id).await;
            }
            self.after_run(id).await;
            return;
        }
        let file = self.open_file(id).await;
        // It may have been paused meanwhile.
        if self.with(id, |rt| rt.is_downloading()) == Some(true) {
            match file {
                Err(error) => {
                    self.log(format!("Download {id} has no partial file: {error}"));
                    self.fail_download(id, partial_is_unavailable(), false);
                }
                Ok(file) => {
                    // One whose last part, publishing, failed goes straight back to it.
                    let is_done = self.with(id, |rt| rt.all_done()) == Some(true);
                    if !is_done {
                        self.launch(id, file);
                        self.follow(id).await;
                        self.wind_down(id).await;
                    }
                }
            }
        }
        self.after_run(id).await;
    }

    fn launch(self: &Rc<Self>, id: DownloadId, file: Arc<PartialFile>) {
        let Some(run) = self.new_run(id) else {
            return;
        };
        let job = self.with(id, |rt| match rt.transfer {
            Some(_) => None,
            None => job_for(rt, file.clone()),
        });
        if let Some(job) = job.flatten() {
            let transfer = self.http.transfer(job);
            self.with(id, |rt| rt.transfer = Some(Working::Http(transfer)));
        } else {
            self.call_http(id, |transfer, _| transfer.use_file(file));
        }
        self.call(id, |transfer, _| transfer.reset(run));
        self.reconcile(id);
    }

    /// Makes a run the live one. The transfer still has to be told.
    pub fn new_run(&self, id: DownloadId) -> Option<Run> {
        let now = self.now();
        let mut state = self.state();
        let run = RunId(state.next_run);
        state.next_run += 1;
        let runtime = state.downloads.get_mut(&id)?;
        let bytes = runtime.download.info.bytes_downloaded;
        runtime.peak.resume(now, bytes);
        runtime.run = Some(LiveRun {
            id: run,
            meters: Meters::new(now),
            is_stopped: false,
            is_broken: false,
        });
        Some(Run {
            download: id,
            id: run,
            events: self.sink.clone(),
        })
    }

    /// Until every block is in, or it is no longer a running download.
    async fn follow(self: &Rc<Self>, id: DownloadId) {
        let Some(wake) = self.with(id, |rt| rt.wake.clone()) else {
            return;
        };
        let mut ticks = tokio::time::interval(self.parts.timings.tick);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ticks.tick().await;
        let goes_on = |rt: &mut Runtime| rt.is_running() && rt.is_downloading() && !rt.all_done();
        while self.with(id, goes_on) == Some(true) {
            tokio::select! {
                () = wake.notified() => {}
                // Both can be due at once, and what was just stopped has no speed any more.
                _ = ticks.tick() => if self.with(id, goes_on) == Some(true) {
                    self.tick(id);
                }
            }
        }
    }

    fn tick(self: &Rc<Self>, id: DownloadId) {
        let (now, wall) = (self.now(), self.wall());
        self.with(id, |rt| {
            let Some(run) = &mut rt.run else {
                return;
            };
            run.meters.read(&mut rt.download, now);
            if run.meters.is_sample_due(now) {
                sample_speeds(&mut rt.download.info);
                rt.peak.sample(&mut rt.download.info, now, wall);
            }
        });
        self.update_soon(id);
        self.call(id, |transfer, cx| transfer.tick(cx));
    }

    /// Ends the run and waits for its workers. Only then is the file nobody else's.
    async fn wind_down(self: &Rc<Self>, id: DownloadId) {
        let (now, wall) = (self.now(), self.wall());
        self.with(id, |rt| rt.peak.sample(&mut rt.download.info, now, wall));
        let why = self.with(id, |rt| match rt.status() {
            DownloadStatus::Downloading | DownloadStatus::Completed { .. } => Stop::Finished,
            DownloadStatus::Queued { .. } | DownloadStatus::Paused { .. } => Stop::Paused,
            DownloadStatus::Failed { .. } => Stop::Failed,
            DownloadStatus::Cancelled => Stop::Cancelled,
        });
        if let Some(why) = why {
            self.stop(id, why);
        }
        loop {
            let left = self.with(id, |rt| {
                let is_broken = rt.run.as_ref().is_some_and(|run| run.is_broken);
                match &rt.transfer {
                    // Each worker holds the file until it ends. That is all there is to go by.
                    None if is_broken => rt.file.as_ref().map_or(0, Arc::strong_count) > 1,
                    None => false,
                    Some(transfer) => transfer.any().workers() > 0,
                }
            });
            let Some(wake) = self.with(id, |rt| rt.wake.clone()) else {
                return;
            };
            if left != Some(true) {
                break;
            }
            tokio::select! {
                () = wake.notified() => {}
                () = tokio::time::sleep(self.parts.timings.tick) => {}
            }
        }
        self.with(id, |rt| {
            rt.run = None;
            clear_speeds(&mut rt.download);
            end_upload_streams(&mut rt.download);
        });
        step("run: over");
    }

    /// Whatever the end of a run leads to.
    async fn after_run(self: &Rc<Self>, id: DownloadId) {
        let is_upload = self.is_upload(id);
        if is_upload {
            self.learn_from(id);
        }
        if self.with(id, |rt| rt.is_downloading()) == Some(true) {
            match is_upload {
                true => self.conclude_upload(id).await,
                false => self.publish(id).await,
            }
        }
        let thrown_away = self.with(id, |rt| {
            let is_failed = matches!(rt.status(), DownloadStatus::Failed { .. });
            (is_failed && rt.discard && rt.cancel.is_none()).then(|| rt.file.take())
        });
        if let Some(file) = thrown_away.flatten().flatten() {
            if let Err(error) = self.disk(move || file.discard()).await {
                self.log(format!("The partial file of {id} is still there: {error}"));
            }
            step("fail: discarded");
        }
        if self.with(id, |rt| rt.is_completed()) == Some(true) {
            self.move_to_history(id).await;
        } else {
            self.push(id);
        }
        self.with(id, |rt| rt.is_schedule_stopping = false);
        self.set_idle(id);
        // Another may have its turn now, whatever the disk takes to save this one.
        self.pump();
        self.save_now(id).await;
        self.let_go_of_file(id).await;
    }

    // --- its file -------------------------------------------------------------------------------

    /// The partial file, opened if it isn't open. Fails if it is gone, or its drive is.
    pub async fn open_file(&self, id: DownloadId) -> Result<Arc<PartialFile>, Error> {
        let turn = self.with(id, |rt| rt.opening.clone());
        let turn = turn.ok_or_else(no_such_download)?;
        let _turn = turn.lock().await;
        let held = self.with(id, |rt| {
            (rt.file.clone(), rt.partial_path.clone(), rt.identity)
        });
        let (held, path, identity) = held.ok_or_else(no_such_download)?;
        // The user's own file is never opened as one of ours.
        let path = path.ok_or_else(|| refused("An upload has no partial file on this PC."))?;
        if let Some(file) = held {
            // It stays the download's meanwhile, so that a save finds it.
            let look = self.disk(move || Ok(file.size().is_ok().then_some(file)));
            if let Some(file) = look.await? {
                return Ok(file);
            }
            // It has to be closed before it is opened again.
            let useless = self.with(id, |rt| rt.file.take()).flatten();
            let closing = self.disk(move || {
                if let Some(file) = useless {
                    close(file);
                }
                Ok(())
            });
            closing.await?;
        }
        let opened = self.disk(move || {
            let identity = match identity {
                Some(identity) => identity,
                None => multi_streams_fsio::identity_of(&path)
                    .map_err(|error| Error::from_disk(&error))?,
            };
            let file = PartialFile::open(&path, &identity)?;
            let size = file.size()?;
            Ok((Arc::new(file), size))
        });
        let (file, size) = opened.await?;
        self.with(id, |rt| {
            if std::mem::take(&mut rt.is_unchecked) {
                drop_unwritten(&mut rt.download, size);
            }
            rt.identity = Some(*file.identity());
            rt.file = Some(file.clone());
        });
        Ok(file)
    }

    /// Closes the file of one that doesn't run, so that its drive can be taken out.
    pub async fn let_go_of_file(&self, id: DownloadId) {
        // Whoever wants to open it meanwhile waits until it is closed: only one may have it.
        let Some(turn) = self.with(id, |rt| rt.opening.clone()) else {
            return;
        };
        let _turn = turn.lock().await;
        let file = self.with(id, |rt| {
            let is_ours = rt.file.as_ref().is_some_and(|f| Arc::strong_count(f) == 1);
            (!rt.is_busy && is_ours).then(|| rt.file.take())
        });
        if let Some(Some(file)) = file {
            // Closing can wait for a slow drive.
            let closing = self.disk(move || {
                drop(file);
                Ok(())
            });
            let _ = closing.await;
        }
    }

    // --- publishing -----------------------------------------------------------------------------

    async fn publish(self: &Rc<Self>, id: DownloadId) {
        self.with(id, |rt| rt.is_publishing = true);
        let published = self.publish_file(id).await;
        let mut toast = None;
        match published {
            Ok(path) => {
                let wall = self.wall();
                self.with(id, |rt| {
                    let info = &mut rt.download.info;
                    if let Some(name) = path.file_name() {
                        info.file_name = name.to_string_lossy().into_owned();
                    }
                    info.destination_path = Some(path);
                    if info.total_bytes > 0 {
                        info.bytes_downloaded = info.total_bytes;
                    }
                    info.peak_speed = info.peak_speed.or_else(|| rt.peak.overall());
                    info.status = DownloadStatus::Completed { at: wall };
                    // It is closed, and its name is the finished file's now.
                    rt.file = None;
                    toast = Some(Toast {
                        title: "Download complete".into(),
                        body: format!(
                            "{} has finished downloading. Click to show in folder.",
                            info.file_name
                        ),
                        on_click: ToastClick::Reveal(id),
                    });
                });
            }
            Err(error) => {
                self.log(format!("Download {id} could not be published: {error}"));
                let is_quitting = self.state().is_suspending;
                self.with(id, |rt| rt.is_publishing = false);
                if !is_quitting {
                    self.fail_download(id, error, false);
                }
            }
        }
        self.with(id, |rt| rt.is_publishing = false);
        if let Some(toast) = toast {
            self.save_now(id).await;
            step("publish: completed saved");
            self.parts.shell.toast(toast);
        }
    }

    async fn publish_file(self: &Rc<Self>, id: DownloadId) -> Result<std::path::PathBuf, Error> {
        if self.with(id, |rt| rt.all_done()) != Some(true) {
            return Err(Error::new(
                ErrorKind::Incomplete,
                "Download is incomplete — refusing to publish the file",
            ));
        }
        let file = self.open_file(id).await?;
        let saving = self.with(id, |rt| rt.saving.clone());
        let saving = saving.ok_or_else(no_such_download)?;
        {
            let _turn = saving.lock().await;
            // A download that was all there is as good as published, so this one may fail.
            self.write_manifest(id, true).await.unwrap_or_else(|error| {
                self.log(format!("Download {id} could not be saved: {error}"));
            });
        }
        let taken = self.with(id, |rt| {
            Some((
                self.manifest_of(rt)?,
                rt.revision.clone(),
                match rt.download.info.total_bytes {
                    0 => rt.download.info.bytes_downloaded,
                    total => total,
                },
            ))
        });
        let taken = taken.flatten().ok_or_else(no_such_download)?;
        let (mut manifest, revision, total) = taken;
        let store = self.store.clone();
        let publishing = self.disk(move || {
            let mut publication = None;
            let path = file.publish(Some(total), |path| {
                // Which name is being tried, and what file it is, must be on the disk before the
                // rename: it is all a restart in between can tell a finished download by.
                manifest.publication = Some(Publication {
                    path: path.to_owned(),
                    identity: Some(SavedIdentity::Exact(*file.identity())),
                });
                publication.clone_from(&manifest.publication);
                step("publish: before the name is saved");
                store
                    .downloads
                    .save(&manifest, next(&revision), || Ok(()))?;
                step("publish: before the rename");
                Ok(())
            });
            step("publish: after the rename");
            Ok((path, publication))
        });
        let (path, publication) = publishing.await?;
        self.with(id, |rt| rt.publication = publication);
        path
    }

    // --- pausing and failing --------------------------------------------------------------------

    /// Stops a download that runs or waits. It shows as stopped at once; its run ends after.
    ///
    /// For the schedule, it stays in line. Does nothing to one in any other state, or one whose
    /// file is just getting its name.
    pub fn pause(self: &Rc<Self>, id: DownloadId, for_schedule: bool) {
        let wall = self.wall();
        let Some(was_running) = self.with(id, |rt| {
            if !for_schedule {
                // Also overtakes a resume that is still waiting.
                rt.intent += 1;
            }
            if rt.cancel.is_some() || rt.is_publishing {
                return None;
            }
            match *rt.status() {
                DownloadStatus::Downloading => Some(true),
                DownloadStatus::Queued { .. } if !for_schedule => Some(false),
                _ => None,
            }
        }) else {
            return;
        };
        let Some(was_running) = was_running else {
            return;
        };
        if for_schedule {
            self.enqueue(id, false);
            self.with(id, |rt| rt.is_schedule_stopping = true);
        } else {
            self.stop_waiting(id);
            self.with(id, |rt| {
                let since = match *rt.status() {
                    DownloadStatus::Queued { since, .. } => since,
                    _ => wall,
                };
                rt.download.info.status = DownloadStatus::Paused { since };
                rt.download.info.scheduled = false;
                rt.paused_in_session = true;
            });
        }
        self.with(id, |rt| clear_speeds(&mut rt.download));
        self.stop(id, Stop::Paused);
        self.push(id);
        if !was_running {
            self.save_soon(id);
        }
    }

    /// A download can't go on. With `discard` it never can, and its partial file goes.
    pub fn fail_download(self: &Rc<Self>, id: DownloadId, error: Error, discard: bool) {
        let wall = self.wall();
        let toast = self.with(id, |rt| {
            if !rt.is_downloading() || rt.is_publishing {
                return None;
            }
            // Nothing of an upload is on this disk but the user's own file.
            let discard = discard && !rt.is_upload();
            let info = &mut rt.download.info;
            info.fail(error.clone(), !discard, wall);
            rt.discard = discard;
            rt.paused_in_session = false;
            clear_speeds(&mut rt.download);
            let what = match rt.is_upload() {
                true => "Upload failed",
                false => "Download failed",
            };
            Some(Toast {
                title: what.into(),
                body: format!("{}: {}", rt.download.info.file_name, error.user_text()),
                on_click: ToastClick::ShowWindow,
            })
        });
        let Some(toast) = toast.flatten() else {
            return;
        };
        self.log(format!("Download {id} failed: {error}"));
        self.stop(id, Stop::Failed);
        self.push(id);
        self.parts.shell.toast(toast);
    }

    // --- resuming -------------------------------------------------------------------------------

    /// Lets a paused or failed download go on. It answers at once; the rest takes a moment.
    pub fn resume(self: &Rc<Self>, id: DownloadId, by_network: bool) -> Result<(), Error> {
        let can_resume = |rt: &Runtime| {
            let can = rt.is_paused() || rt.is_retryable();
            can && rt.cancel.is_none() && !asks(rt)
        };
        if self.with(id, |rt| asks(rt)) == Some(true) {
            return Err(refused("Answer the question about this upload first."));
        }
        if self.with(id, |rt| rt.is_waiting() && rt.is_queued()) == Some(true) {
            // It shouldn't wait any longer, but try.
            let core = self.clone();
            self.spawn(async move { drop(core.start_next(id).await) });
            return Ok(());
        }
        let intent = self.with(id, |rt| {
            can_resume(rt).then(|| {
                rt.intent += 1;
                rt.intent
            })
        });
        let Some(intent) = intent.ok_or_else(no_such_download)? else {
            return Ok(());
        };
        let core = self.clone();
        self.spawn(async move {
            core.until_idle(id).await;
            core.refresh_networks().await;
            // Not kept here, or it could not be let go of below. Whether an upload's file is there
            // is for its transfer to see, which can wait for it.
            let file = match core.is_upload(id) {
                true => Ok(()),
                false => core.open_file(id).await.map(drop),
            };
            let is_wanted = core.with(id, |rt| {
                let has_network = || {
                    let mut networks = rt.download.info.networks.iter();
                    networks.any(|network| network.is_enabled())
                };
                // Something else may have been asked for while this waited.
                can_resume(rt)
                    && rt.intent == intent
                    && !rt.is_busy
                    && (!by_network || has_network())
            });
            // Once the app quits it stays as it was saved.
            if is_wanted != Some(true) || core.state().is_suspending {
                core.let_go_of_file(id).await;
                return;
            }
            if let Err(error) = file {
                core.log(format!("Download {id} can't resume: {error}"));
                let wall = core.wall();
                core.with(id, |rt| {
                    let info = &mut rt.download.info;
                    info.fail(partial_is_unavailable(), true, wall);
                });
                core.push(id);
                core.save_now(id).await;
                return;
            }
            let has_room = core.has_room(&core.state());
            if has_room {
                core.begin(id);
            } else {
                core.enqueue(id, true);
                core.push(id);
                core.save_now(id).await;
                core.let_go_of_file(id).await;
                core.pump();
            }
        });
        Ok(())
    }

    /// Whether the partial file's drive is there: then a file that can't be found is gone for good.
    pub async fn is_partial_drive_there(&self, id: DownloadId) -> bool {
        let Some(path) = self.with(id, |rt| rt.partial_path.clone()).flatten() else {
            return false;
        };
        let look = self.disk(move || Ok(is_drive_there(&path)));
        look.await.unwrap_or(false)
    }
}

/// Closes a file, after waiting a few seconds for a save that still has it: until then the file is
/// taken, and opening it again would fail as if another copy of the app had it. Blocks.
fn close(file: Arc<PartialFile>) {
    let end = Instant::now() + Duration::from_secs(5);
    // As the last one to have it, dropping it here is what closes it.
    while Arc::strong_count(&file) > 1 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The next state's number.
pub(crate) fn next(revision: &std::sync::atomic::AtomicU64) -> u64 {
    revision.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// Whether it needs an answer before it can go on.
fn asks(runtime: &Runtime) -> bool {
    runtime
        .upload_details()
        .is_some_and(|details| details.question.is_some())
}

fn job_for(runtime: &Runtime, file: Arc<PartialFile>) -> Option<HttpJob> {
    let request = runtime.request.as_ref()?;
    let StartSource::Http(source) = &request.source else {
        return None;
    };
    let streams = match &runtime.download.transfer {
        Transfer::Http(http) => http.details.streams_per_network,
        _ => None,
    };
    Some(HttpJob {
        url: request.url.clone(),
        validators: source.validators.clone(),
        browser: source.browser.clone(),
        streams: streams.unwrap_or(Streams::Auto),
        file,
    })
}
