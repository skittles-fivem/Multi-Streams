//! Keeping unfinished downloads on the disk (02, 8.3).

use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use multi_streams_store::Manifest;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::DownloadId;
use multi_streams_types::progress::save_blocks;
use multi_streams_types::state::{BrowserContext, DownloadStatus, StartRequest, StartSource};

use crate::core::{Core, Runtime, is_drive_there, partial_is_missing, partial_is_unavailable};
use crate::run::next;
use crate::step::step;

impl Core {
    /// What is saved of a download as it is now. `None` for an upload: see [`Self::write_upload`].
    pub fn manifest_of(&self, runtime: &Runtime) -> Option<Manifest> {
        let blocks = runtime.blocks();
        let mut request = runtime.request.clone()?;
        if runtime.is_completed() {
            // It is done with its sign-in.
            forget_browser(&mut request);
        }
        Some(Manifest {
            saved_at: self.wall(),
            info: runtime.download.info.clone(),
            details: runtime.download.transfer.clone().into_details(),
            units: blocks.len() as u64,
            progress: save_blocks(blocks),
            missing: Vec::new(),
            partial_path: runtime.partial_path.clone()?,
            partial: runtime.identity,
            files: Vec::new(),
            publication: runtime.publication.clone(),
            request,
            custom_trackers: Vec::new(),
        })
    }

    /// Saves a download as it is now. A failure is told once, until a save works again; the
    /// download goes on regardless.
    pub async fn save_now(self: &Rc<Self>, id: DownloadId) {
        let Some(saving) = self.with(id, |rt| rt.saving.clone()) else {
            return;
        };
        let _turn = saving.lock().await;
        self.save_in_turn(id).await;
    }

    /// With `saving` held.
    async fn save_in_turn(self: &Rc<Self>, id: DownloadId) {
        // The publishing that is under way saves it itself, with where to.
        if self.with(id, |rt| rt.is_publishing) == Some(true) {
            return;
        }
        let saved = self.write_manifest(id, false).await;
        match saved {
            Ok(()) => {
                let notice = self.state().save_notice.take();
                if let Some(notice) = notice {
                    self.dismiss_notice(notice);
                }
            }
            Err(error) => {
                let is_first = self.state().save_notice.is_none();
                if is_first && self.with(id, |_| ()).is_some() {
                    self.log(format!("Download {id} could not be saved: {error}"));
                    let notice = self.notice(format!(
                        "Multi Streams can’t save its downloads, so they may start over after a restart: {}",
                        error.user_text()
                    ));
                    self.state().save_notice = Some(notice);
                }
                // Nothing else would save one that no longer changes.
                self.save_later(id);
            }
        }
    }

    pub fn save_soon(self: &Rc<Self>, id: DownloadId) {
        let core = self.clone();
        self.spawn(async move { core.save_now(id).await });
    }

    /// Saves a download some time from now, unless something else saves it before.
    pub fn save_later(self: &Rc<Self>, id: DownloadId) {
        if self.with(id, |rt| rt.checkpoint.is_some()) != Some(false) {
            return;
        }
        let core = self.clone();
        let checkpoint = self.spawn(async move {
            tokio::time::sleep(core.parts.timings.checkpoint).await;
            let Some(saving) = core.with(id, |rt| rt.saving.clone()) else {
                return;
            };
            // One at most waits here, however slow the drive is: it saves what there is by then.
            let _turn = saving.lock().await;
            let is_saving = core.with(id, |rt| {
                rt.checkpoint = None;
                (rt.upload.as_ref()).is_some_and(|upload| upload.saving.try_lock().is_err())
            });
            if is_saving == Some(true) {
                // While the disk refuses, a save takes seconds. More of them in line would keep the
                // transfer, which waits for its own, from being told.
                return core.save_later(id);
            }
            core.save_in_turn(id).await;
        });
        self.with(id, |rt| rt.checkpoint = Some(checkpoint));
    }

    /// The state is taken first, then the partial file is flushed, and only then is the state
    /// written: it must never claim bytes that a power cut could still take. `saving` is held.
    pub async fn write_manifest(
        self: &Rc<Self>,
        id: DownloadId,
        is_publishing: bool,
    ) -> Result<(), Error> {
        if self.state().is_broken {
            return Ok(());
        }
        if self.is_upload(id) {
            return self.write_upload(id).await.map(drop);
        }
        if self.with(id, |rt| rt.is_savable()) == Some(false) {
            self.save_later(id);
            return Ok(());
        }
        let taken = self.with(id, |rt| {
            if let Some(checkpoint) = rt.checkpoint.take() {
                checkpoint.abort();
            }
            // One that is being removed is saved again only if that fails.
            if rt.cancel.is_some() && !is_publishing {
                return None;
            }
            let manifest = self.manifest_of(rt)?;
            Some((manifest, next(&rt.revision), rt.file.clone()))
        });
        let Some((manifest, revision, file)) = taken.flatten() else {
            return Ok(());
        };
        let store = self.store.clone();
        // Why the partial file could not be flushed, as against the save going wrong.
        let lost = Arc::new(Mutex::new(None));
        let lost_too = lost.clone();
        let saving = self.disk(move || {
            step("save: state taken");
            let needs_flush = matches!(
                manifest.info.status,
                DownloadStatus::Downloading
                    | DownloadStatus::Paused { .. }
                    | DownloadStatus::Queued { .. }
            );
            let saved = store.downloads.save(&manifest, revision, || {
                let flushed = file.as_ref().map_or(Ok(()), |file| file.sync());
                step("save: flushed");
                let Err(error) = flushed else {
                    return Ok(());
                };
                if !needs_flush {
                    return Ok(());
                }
                if error.kind() == ErrorKind::FileNotFound {
                    let is_gone = is_drive_there(&manifest.partial_path);
                    *lost_too.lock().unwrap_or_else(PoisonError::into_inner) = Some(is_gone);
                }
                Err(error)
            });
            step("save: written");
            saved.map(|_| ())
        });
        let saved = saving.await;
        // Writing to a file that was deleted goes on without an error, so this is where it shows.
        let lost = *lost.lock().unwrap_or_else(PoisonError::into_inner);
        match lost {
            Some(true) => self.fail_download(id, partial_is_missing(), true),
            Some(false) => self.fail_download(id, partial_is_unavailable(), false),
            None => return saved,
        }
        // That is about this download, and not about saving.
        Ok(())
    }
}

fn forget_browser(request: &mut StartRequest) {
    if let StartSource::Http(source) = &mut request.source {
        source.browser = None::<BrowserContext>;
    }
}
