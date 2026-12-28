//! The networks inside each download, and what happens to them (02, 4.10 to 4.12 and 6).

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Duration;

use multi_streams_types::engine::Change;
use multi_streams_types::error::Error;
use multi_streams_types::ids::{DownloadId, NetworkId};
use multi_streams_types::state::{
    DownloadNetwork, DownloadStatus, NetworkInterface, NetworkStatus, StartRequest, StartSource,
    StreamStatus, Streams, Transfer,
};
use multi_streams_types::transfer::NetworkFilter;

use crate::core::{Core, Runtime, no_such_download};

/// Windows can take its time to list the networks. A download then goes on with the last list.
const LONGEST_REFRESH: Duration = Duration::from_secs(5);

/// What a look at a download's networks leads to.
enum Verdict {
    Nothing,
    /// The schedule has closed.
    Close,
    NoneOn,
    Fail(Error),
    Go,
}

/// Brings the list of networks up to date with those there are.
pub(crate) fn list_networks(runtime: &mut Runtime, present: &[NetworkInterface]) {
    // Until a run is over, what its networks brought can still come to be counted, also after a stop.
    let run = runtime.run.as_ref();
    let streams = match &runtime.download.transfer {
        Transfer::Http(http) if run.is_some() => &http.streams[..],
        Transfer::Upload(upload) if run.is_some() => &upload.streams[..],
        _ => &[],
    };
    let live = streams.iter().filter(|stream| {
        run.is_some_and(|run| run.is_stopped)
            || !matches!(
                stream.status,
                StreamStatus::Completed | StreamStatus::Cancelled
            )
    });
    let mut in_use: BTreeSet<_> = live.map(|stream| stream.network.clone()).collect();
    in_use.extend(run.into_iter().flat_map(|run| run.meters.networks_used()));
    let there: BTreeMap<_, _> = present.iter().map(|n| (&n.id, n)).collect();
    let networks = &mut runtime.download.info.networks;
    networks.retain(|network| {
        network.is_enabled()
            || network.bytes_downloaded > 0
            || network.bytes_uploaded > 0
            || there.contains_key(&network.id)
            || in_use.contains(&network.id)
    });
    for interface in present {
        match networks.iter_mut().find(|n| n.id == interface.id) {
            Some(network) => {
                network.label.clone_from(&interface.display_name);
                network.kind = interface.kind;
            }
            None => networks.push(DownloadNetwork::new(interface, false)),
        }
    }
}

impl Core {
    pub async fn refresh_networks(&self) {
        let _ = tokio::time::timeout(LONGEST_REFRESH, self.monitor.refresh()).await;
    }

    /// Looks at a download's networks again, and does what follows. Right at any time, however
    /// often.
    pub fn reconcile(self: &Rc<Self>, id: DownloadId) {
        let present = self.monitor.current();
        let verdict = {
            let mut state = self.state();
            let schedule_allows = self.schedule_allows(&state);
            let Some(runtime) = state.downloads.get_mut(&id) else {
                return;
            };
            if !(runtime.is_downloading() || runtime.is_paused() || runtime.is_queued()) {
                return;
            }
            // Until the first look nothing is known to be gone.
            if let Some(present) = &present {
                list_networks(runtime, present);
            }
            for network in &mut runtime.download.info.networks {
                let is_gone = || {
                    let present = present.as_ref();
                    present.is_some_and(|present| !present.iter().any(|n| n.id == network.id))
                };
                let next = if !network.is_enabled() {
                    NetworkStatus::Off
                } else if is_gone() {
                    NetworkStatus::Offline
                } else if self.is_used_up(&network.id) {
                    NetworkStatus::LimitReached
                } else if matches!(
                    network.status,
                    NetworkStatus::Offline | NetworkStatus::LimitReached
                ) {
                    NetworkStatus::On
                } else {
                    continue;
                };
                network.status = next;
            }
            let enabled = runtime.download.info.networks.iter();
            let enabled: Vec<_> = enabled.filter(|network| network.is_enabled()).collect();
            let failure = |network: &&DownloadNetwork| match &network.status {
                NetworkStatus::Failed(error) => Some(error.clone()),
                _ => None,
            };
            if !(runtime.is_downloading() && runtime.is_running()) {
                Verdict::Nothing
            } else if !schedule_allows {
                Verdict::Close
            } else if enabled.is_empty() {
                Verdict::NoneOn
            } else if enabled.iter().all(|network| failure(network).is_some()) {
                let first = enabled.iter().find_map(failure);
                Verdict::Fail(
                    first.unwrap_or_else(|| Error::other("No network could reach the server")),
                )
            } else {
                Verdict::Go
            }
        };
        match verdict {
            Verdict::Nothing => {}
            Verdict::Close => self.pause(id, true),
            Verdict::NoneOn => self.pause_without_network(id),
            Verdict::Fail(error) => self.fail_download(id, error, false),
            Verdict::Go => {
                self.call(id, |transfer, cx| transfer.reconcile(cx));
            }
        }
    }

    /// One whose last network is off. Switching one on lets it go on, unlike one that the user
    /// paused.
    fn pause_without_network(self: &Rc<Self>, id: DownloadId) {
        self.pause(id, false);
        self.with(id, |rt| rt.paused_for_no_network = rt.is_paused());
    }

    /// Looks at every download that isn't finished or failed.
    pub fn reconcile_all(self: &Rc<Self>) {
        for id in self.unfinished() {
            self.reconcile(id);
            self.update_soon(id);
        }
    }

    fn unfinished(&self) -> Vec<DownloadId> {
        let state = self.state();
        let runtimes = state.downloads.values();
        let live = runtimes.filter(|rt| rt.is_downloading() || rt.is_paused() || rt.is_queued());
        live.map(|rt| rt.download.id()).collect()
    }

    pub fn fail_network(&self, id: DownloadId, network: &NetworkId, error: Error) {
        self.log(format!("Download {id}: a network failed: {error}"));
        self.with(id, |rt| {
            let mut networks = rt.download.info.networks.iter_mut();
            if let Some(network) = networks.find(|n| n.id == *network && n.is_enabled()) {
                network.status = NetworkStatus::Failed(error);
            }
        });
    }

    /// Switches a network on or off in one download.
    pub fn set_network(
        self: &Rc<Self>,
        id: DownloadId,
        network: &NetworkId,
        on: bool,
    ) -> Result<(), Error> {
        let changed = self.with(id, |rt| {
            let can = match rt.status() {
                DownloadStatus::Downloading
                | DownloadStatus::Paused { .. }
                | DownloadStatus::Queued { .. } => true,
                // So that a hidden network isn't tried again.
                DownloadStatus::Failed { .. } => !on,
                DownloadStatus::Completed { .. } | DownloadStatus::Cancelled => false,
            };
            if !can || rt.cancel.is_some() {
                return false;
            }
            let moves_over = on && rt.moves_over();
            let networks = &mut rt.download.info.networks;
            let Some(changing) = networks.iter_mut().find(|n| n.id == *network) else {
                return false;
            };
            if changing.is_enabled() == on {
                return false;
            }
            changing.set_enabled(on);
            if moves_over {
                // It can only come over one.
                for other in networks.iter_mut().filter(|n| n.id != *network) {
                    other.set_enabled(false);
                }
            }
            if !on {
                rt.last_switched_off = Some(network.clone());
            }
            true
        });
        if !changed.ok_or_else(no_such_download)? {
            return Ok(());
        }
        let (is_last, resumes) = self
            .with(id, |rt| {
                let mut networks = rt.download.info.networks.iter();
                let none_on = !networks.any(DownloadNetwork::is_enabled);
                (
                    none_on && rt.is_downloading(),
                    on && rt.is_paused() && rt.paused_for_no_network,
                )
            })
            .unwrap_or_default();
        if is_last {
            self.pause_without_network(id);
            return Ok(());
        }
        self.reconcile(id);
        self.update_soon(id);
        self.look_again(Some(id));
        if resumes {
            self.resume(id, true)?;
        }
        Ok(())
    }

    /// Changes how many streams each network gets. One that can't be split, or is over, is left
    /// as it is.
    pub async fn set_streams(
        self: &Rc<Self>,
        id: DownloadId,
        streams: Streams,
    ) -> Result<(), Error> {
        let can = self.with(id, |rt| {
            let is_open = rt.is_downloading() || rt.is_paused() || rt.is_queued();
            is_open && rt.is_splittable() && rt.cancel.is_none() && !rt.is_publishing
        });
        if !can.ok_or_else(no_such_download)? {
            return Ok(());
        }
        let has_transfer = self.with(id, |rt| rt.transfer.is_some()) == Some(true);
        if has_transfer
            && let Some(set) = self.call(id, |transfer, cx| transfer.set_streams(streams, cx))
        {
            set?;
        }
        self.with(id, |rt| {
            if let Transfer::Http(http) = &mut rt.download.transfer {
                http.details.streams_per_network = Some(streams);
            }
            if let Some(StartRequest {
                source: StartSource::Http(source),
                ..
            }) = &mut rt.request
            {
                source.streams = streams;
            }
        });
        self.push(id);
        self.save_now(id).await;
        Ok(())
    }

    // --- networks that come and go --------------------------------------------------------------

    pub async fn watch_networks(self: Rc<Self>) {
        let mut changes = self.monitor.changes();
        loop {
            self.carry_over_names().await;
            self.networks_changed();
            changes.changed().await;
        }
    }

    fn networks_changed(self: &Rc<Self>) {
        self.hub.change(Change::Networks(self.network_list()));
        let Some(present) = self.monitor.current() else {
            return;
        };
        let addresses: BTreeMap<NetworkId, BTreeSet<_>> = present
            .iter()
            .map(|n| (n.id.clone(), n.addresses.iter().map(|a| a.ip).collect()))
            .collect();
        let before = std::mem::replace(&mut self.state().addresses, addresses.clone());
        let none = BTreeSet::new();
        let mut changed = BTreeSet::new();
        let mut lost = BTreeSet::new();
        for (id, now) in &addresses {
            let was = before.get(id);
            if was != Some(now) {
                changed.insert(id.clone());
            }
            if !was.unwrap_or(&none).is_subset(now) {
                // A connection from the address that is gone would only wait for nothing.
                lost.insert(id.clone());
            }
        }
        self.reconcile_all();
        if !changed.is_empty() {
            self.look_again(None);
            self.wake(&NetworkFilter::Only(changed), false);
        }
        if !lost.is_empty() {
            self.wake(&NetworkFilter::Only(lost), true);
        }
    }

    /// Has the streams of every running download try again now, on new connections if need be.
    pub fn wake(self: &Rc<Self>, which: &NetworkFilter, reconnect: bool) {
        for id in self.running() {
            self.call(id, |transfer, cx| transfer.wake(which, reconnect, cx));
        }
    }

    fn running(&self) -> Vec<DownloadId> {
        let state = self.state();
        let live = state.downloads.values().filter(|rt| rt.is_running());
        live.map(|rt| rt.download.id()).collect()
    }

    /// The computer was asleep. Every connection may be dead without a sign of it.
    pub async fn system_resumed(self: &Rc<Self>) {
        self.refresh_schedule();
        for id in self.running() {
            self.call(id, |transfer, cx| transfer.system_resumed(cx));
        }
        self.wake(&NetworkFilter::All, true);
        self.look_again(None);
        self.refresh_networks().await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use multi_streams_types::ids::StreamId;
    use multi_streams_types::state::Stream;
    use multi_streams_types::transfer::{Arrived, RunId};

    use super::*;
    use crate::core::LiveRun;
    use crate::speeds::Meters;

    /// Whether a network that is gone and switched off stays on the list, with a stream like this and
    /// so many bytes that came over it in this run.
    fn stays(is_stopped: bool, stream: Option<StreamStatus>, bytes: u64) -> bool {
        let gone = NetworkId::from("Gone");
        let mut download = multi_streams_types::fakes::download(1, 0);
        let network = multi_streams_net::fakes::network("Gone", 9);
        download.info.networks = vec![DownloadNetwork::new(&network, false)];
        let Transfer::Http(http) = &mut download.transfer else {
            unreachable!()
        };
        http.streams = (stream.into_iter())
            .map(|status| Stream {
                status,
                ..Stream::new(StreamId(1), gone.clone())
            })
            .collect();
        let mut runtime = Runtime::new(
            download,
            StartRequest {
                url: String::new(),
                destination_dir: Default::default(),
                suggested_file_name: String::new(),
                total_bytes: 0,
                networks: Vec::new(),
                source: StartSource::Http(Default::default()),
            },
            Default::default(),
        );
        let mut meters = Meters::new(Instant::now());
        meters.arrived(&Arrived {
            stream: StreamId(1),
            network: gone.clone(),
            bytes,
        });
        runtime.run = Some(LiveRun {
            id: RunId(1),
            meters,
            is_stopped,
            is_broken: false,
        });
        list_networks(&mut runtime, &[]);
        let stays = !runtime.download.info.networks.is_empty();
        runtime.run = None;
        list_networks(&mut runtime, &[]);
        assert!(runtime.download.info.networks.is_empty(), "the run is over");
        stays
    }

    #[test]
    fn a_network_that_may_still_bring_a_run_something_stays_on_its_list() {
        assert!(stays(false, Some(StreamStatus::Pending), 0));
        // Its last write may still be on its way, and that counts for it.
        assert!(stays(true, Some(StreamStatus::Paused), 0));
        assert!(stays(true, Some(StreamStatus::Cancelled), 0));
        // What it brought may count only once what comes before it in the file is there.
        assert!(stays(false, None, 5));
        assert!(!stays(false, Some(StreamStatus::Cancelled), 0));
        assert!(!stays(false, None, 0));
    }
}
