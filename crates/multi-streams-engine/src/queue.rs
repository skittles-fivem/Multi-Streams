//! The queue and the schedule (02, 4.4, 4.9 and 7).

use std::rc::Rc;
use std::time::Duration;

use multi_streams_types::engine::QueueStep;
use multi_streams_types::error::Error;
use multi_streams_types::ids::DownloadId;
use multi_streams_types::schedule::schedule_window;
use multi_streams_types::state::{DownloadStatus, UnixMillis};

use crate::core::{Core, Runtime, State, no_such_download};

/// The clock is looked at this often even if nothing is due: the user may set it, or travel.
const LONGEST_LOOK: Duration = Duration::from_secs(1);

fn place(runtime: &Runtime) -> Option<i64> {
    match runtime.status() {
        DownloadStatus::Queued { place, .. } => Some(*place),
        _ => None,
    }
}

/// Those that wait and can be moved about, next one first.
fn in_line(state: &State) -> Vec<DownloadId> {
    let runtimes = state.downloads.values();
    let mut line: Vec<_> = runtimes
        .filter(|rt| rt.cancel.is_none())
        .filter_map(|rt| {
            let info = &rt.download.info;
            Some((place(rt)?, info.started_at, info.id))
        })
        .collect();
    line.sort_unstable();
    line.into_iter().map(|(_, _, id)| id).collect()
}

impl Core {
    /// Puts a download in line, first or last.
    pub fn enqueue(&self, id: DownloadId, first: bool) {
        let new_place = if first {
            let wall = self.wall();
            let state = self.state();
            let others = state.downloads.values();
            let others = others.filter(|rt| rt.download.id() != id).filter_map(place);
            others.fold(wall, i64::min).saturating_sub(1)
        } else {
            self.last_place()
        };
        self.enqueue_at(id, new_place);
    }

    /// The place behind all others, those included that were given away and not taken yet.
    pub fn last_place(&self) -> UnixMillis {
        let wall = self.wall();
        let mut state = self.state();
        let taken = state.downloads.values().filter_map(place);
        let last = taken.fold(state.last_place, i64::max);
        state.last_place = wall.max(last.saturating_add(1));
        state.last_place
    }

    pub fn enqueue_at(&self, id: DownloadId, new_place: UnixMillis) {
        let wall = self.wall();
        let mut state = self.state();
        let is_scheduled = state.settings.download_schedule.enabled;
        let Some(runtime) = state.downloads.get_mut(&id) else {
            return;
        };
        let info = &mut runtime.download.info;
        let since = info.stopped_at().unwrap_or(wall);
        info.status = DownloadStatus::Queued {
            place: new_place,
            since,
        };
        info.scheduled = is_scheduled;
        runtime.paused_for_no_network = false;
        runtime.paused_in_session = false;
    }

    /// Lets those that wait begin, in order, while there is room.
    pub fn pump(self: &Rc<Self>) {
        loop {
            let next = {
                let state = self.state();
                if !self.has_room(&state) {
                    return;
                }
                // One that is still stopping has its turn when it has stopped.
                let is_ready = |id: &DownloadId| {
                    let runtime = state.downloads.get(id);
                    runtime.is_some_and(|rt| !rt.is_busy && !rt.is_waiting())
                };
                in_line(&state).into_iter().find(is_ready)
            };
            let Some(next) = next else {
                return;
            };
            self.begin(next);
        }
    }

    /// Puts a waiting download first in line. It takes nobody's place who runs already.
    pub async fn start_next(self: &Rc<Self>, id: DownloadId) -> Result<(), Error> {
        let can_move = self.with(id, |rt| rt.is_queued() && rt.cancel.is_none());
        if !can_move.ok_or_else(no_such_download)? {
            return Ok(());
        }
        self.stop_waiting(id);
        self.enqueue(id, true);
        self.push(id);
        self.pump();
        self.save_now(id).await;
        Ok(())
    }

    /// Swaps a waiting download with its neighbour. At an end of the line it stays.
    pub async fn move_in_queue(
        self: &Rc<Self>,
        id: DownloadId,
        to: QueueStep,
    ) -> Result<(), Error> {
        let neighbour = {
            let mut state = self.state();
            if !state.downloads.contains_key(&id) {
                return Err(no_such_download());
            }
            let line = in_line(&state);
            let neighbour = line.iter().position(|other| *other == id).and_then(|at| {
                let other = match to {
                    QueueStep::Earlier => at.checked_sub(1)?,
                    QueueStep::Later => at + 1,
                };
                line.get(other).copied()
            });
            let Some(neighbour) = neighbour else {
                return Ok(());
            };
            // Two saved with the same place would not change by swapping, so all get a new one.
            let places = line
                .iter()
                .map(|id| state.downloads.get(id).and_then(place));
            let mut places: Vec<_> = places.flatten().collect();
            for at in 1..places.len() {
                places[at] = places[at].max(places[at - 1].saturating_add(1));
            }
            for (other, new_place) in line.iter().zip(places) {
                let other = if *other == id {
                    neighbour
                } else if *other == neighbour {
                    id
                } else {
                    *other
                };
                if let Some(runtime) = state.downloads.get_mut(&other)
                    && let DownloadStatus::Queued { place, .. } = &mut runtime.download.info.status
                {
                    *place = new_place;
                }
            }
            neighbour
        };
        self.push(id);
        self.push(neighbour);
        self.save_now(id).await;
        self.save_now(neighbour).await;
        Ok(())
    }

    // --- the schedule ---------------------------------------------------------------------------

    /// Stops what runs if the schedule has closed, before anything waiting could start; else lets
    /// what waits begin.
    pub fn refresh_schedule(self: &Rc<Self>) {
        let running: Vec<_> = {
            let state = self.state();
            if state.is_suspending || !state.is_configured {
                return;
            }
            if self.schedule_allows(&state) {
                Vec::new()
            } else {
                let running = state.downloads.values().filter(|rt| rt.is_downloading());
                running.map(|rt| rt.download.id()).collect()
            }
        };
        for id in running {
            self.pause(id, true);
        }
        self.pump();
    }

    /// Looks at the clock for as long as a schedule is on.
    pub async fn watch_schedule(self: Rc<Self>) {
        loop {
            let changed = self.schedule_changed.notified();
            let wait = {
                let state = self.state();
                let schedule = &state.settings.download_schedule;
                schedule.enabled.then(|| {
                    let wall = self.wall();
                    let window = schedule_window(schedule, wall, &*self.parts.zone);
                    let longest = LONGEST_LOOK.min(self.parts.timings.look);
                    let left = window
                        .next_change()
                        .map(|at| at.saturating_sub(wall).max(1));
                    left.map_or(longest, |left| {
                        Duration::from_millis(left.unsigned_abs()).min(longest)
                    })
                })
            };
            match wait {
                None => changed.await,
                Some(wait) => {
                    tokio::select! {
                        () = changed => {}
                        () = tokio::time::sleep(wait) => {}
                    }
                }
            }
            self.refresh_schedule();
        }
    }
}
