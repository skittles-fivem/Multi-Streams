//! Watches the networks come and go.

use std::collections::BTreeSet;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::NetworkInterface;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::sleep;

use crate::{ChangeSender, ChangeStream, NetworkSource};

/// Looks at once, then at every hint and every `poll`, one look at a time, until it is dropped.
///
/// Any thread may ask it, and only [`Self::refresh`] takes time. What it gives leaves out the hidden
/// networks, and it compares what it gives: hiding or showing one is a change like any other (99,
/// E2).
pub struct Monitor {
    seen: Arc<Seen>,
    /// How many looks were asked for, and how many of those are done.
    asked: watch::Sender<u64>,
    done: watch::Receiver<u64>,
    task: JoinHandle<()>,
}

impl Monitor {
    /// `workers` is where it looks. Looking every second is what the app does.
    pub fn start(source: Arc<dyn NetworkSource>, workers: &Handle, poll: Duration) -> Self {
        let seen = Arc::new(Seen::default());
        let (asked, asks) = watch::channel(0);
        let (finished, done) = watch::channel(0);
        // From before the first look, so that nothing falls between.
        let hints = source.changes();
        let look = look_on(source, seen.clone(), poll, hints, asks, finished);
        Self {
            seen,
            asked,
            done,
            task: workers.spawn(look),
        }
    }

    /// The visible networks as last seen. `None` until the first look is done, if it worked; after
    /// a failed one, the last list there was, or an empty one.
    pub fn current(&self) -> Option<Arc<[NetworkInterface]>> {
        self.seen.lock().visible.clone()
    }

    /// Why the last look failed, if it did.
    pub fn last_error(&self) -> Option<Error> {
        self.seen.lock().error.clone()
    }

    /// In force before this returns, for networks that aren't there too.
    pub fn set_hidden(&self, hidden: BTreeSet<NetworkId>) {
        self.seen.change(|state| state.hidden = hidden);
    }

    /// Looks now. Ready once a look that began after the call is done, whether it worked or not.
    pub async fn refresh(&self) {
        let mut number = 0;
        self.asked.send_modify(|asked| {
            *asked += 1;
            number = *asked;
        });
        // An error means that its runtime is gone, and no look will ever come.
        let _ = self.done.clone().wait_for(|done| *done >= number).await;
    }

    /// Says when [`Self::current`] or [`Self::last_error`] differs.
    pub fn changes(&self) -> ChangeStream {
        self.seen.changes.subscribe()
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default)]
struct Seen {
    state: Mutex<State>,
    changes: ChangeSender,
}

#[derive(Default)]
struct State {
    /// Hidden ones too.
    all: Option<Vec<NetworkInterface>>,
    hidden: BTreeSet<NetworkId>,
    /// `all` without the hidden ones.
    visible: Option<Arc<[NetworkInterface]>>,
    error: Option<Error>,
}

impl Seen {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.lock();
        let error = state.error.clone();
        change(&mut state);
        let visible: Option<Vec<_>> = state.all.as_ref().map(|all| {
            let shown = all.iter().filter(|it| !state.hidden.contains(&it.id));
            shown.cloned().collect()
        });
        let differs = visible.as_deref() != state.visible.as_deref();
        if differs {
            state.visible = visible.map(Arc::from);
        }
        let differs = differs || state.error != error;
        drop(state);
        if differs {
            self.changes.notify();
        }
    }

    fn looked(&self, result: io::Result<Vec<NetworkInterface>>) {
        self.change(|state| match result {
            Ok(list) => {
                state.all = Some(list);
                state.error = None;
            }
            Err(error) => {
                state.all.get_or_insert_default();
                state.error = Some(Error::new(ErrorKind::Other, error.to_string()));
            }
        });
    }
}

async fn look_on(
    source: Arc<dyn NetworkSource>,
    seen: Arc<Seen>,
    poll: Duration,
    mut hints: ChangeStream,
    mut asks: watch::Receiver<u64>,
    done: watch::Sender<u64>,
) {
    loop {
        // Asked for from here on, it has to be another look.
        let number = *asks.borrow_and_update();
        let source = source.clone();
        let result = spawn_blocking(move || source.list()).await;
        seen.looked(result.map_err(io::Error::other).flatten());
        done.send_replace(number);
        tokio::select! {
            () = sleep(poll) => {}
            () = hints.changed() => {}
            asked = asks.changed() => if asked.is_err() { return },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::{FakeNetworks, network};
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::time::timeout;

    const POLL: Duration = Duration::from_secs(1);

    fn start(source: &Arc<FakeNetworks>, poll: Duration) -> Monitor {
        Monitor::start(source.clone(), &Handle::current(), poll)
    }

    fn names(monitor: &Monitor) -> Vec<String> {
        let list = monitor.current().expect("no look is done yet");
        list.iter().map(|network| network.id.to_string()).collect()
    }

    fn hide(ids: &[&str]) -> BTreeSet<NetworkId> {
        ids.iter().map(|id| NetworkId::from(*id)).collect()
    }

    async fn changed(changes: &mut ChangeStream, within: Duration) -> bool {
        timeout(within, changes.changed()).await.is_ok()
    }

    #[tokio::test(start_paused = true)]
    async fn networks_come_and_go_with_a_hint_and_without() {
        let source = Arc::new(FakeNetworks::new(vec![network("Wi-Fi", 1)]));
        let monitor = start(&source, POLL);
        let mut changes = monitor.changes();
        assert_eq!(monitor.current(), None);
        assert!(changed(&mut changes, POLL / 2).await);
        assert_eq!(names(&monitor), ["Wi-Fi"]);
        // Ends between two looks.
        let a_while = 5 * POLL + POLL / 2;
        assert!(!changed(&mut changes, a_while).await, "nothing differed");

        source.set(vec![network("Phone", 2), network("Wi-Fi", 1)]);
        assert!(changed(&mut changes, POLL / 10).await, "the hint was lost");
        assert_eq!(names(&monitor), ["Phone", "Wi-Fi"]);
        source.set_quietly(vec![network("Phone", 3), network("Wi-Fi", 1)]);
        assert!(changed(&mut changes, POLL + POLL / 10).await);
        // Another order is another list.
        source.set_quietly(vec![network("Wi-Fi", 1), network("Phone", 3)]);
        assert!(changed(&mut changes, POLL + POLL / 10).await);
        assert_eq!(names(&monitor), ["Wi-Fi", "Phone"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_look_keeps_the_list_and_is_told_once() {
        let source = Arc::new(FakeNetworks::default());
        source.fail_with(Some(io::ErrorKind::PermissionDenied));
        let monitor = start(&source, POLL);
        let mut changes = monitor.changes();
        assert!(changed(&mut changes, POLL / 2).await);
        assert_eq!(names(&monitor), [""; 0]);
        assert!(monitor.last_error().is_some());
        assert!(!changed(&mut changes, 10 * POLL).await, "told again");

        source.fail_with(None);
        source.set(vec![network("Wi-Fi", 1)]);
        monitor.refresh().await;
        assert_eq!(monitor.last_error(), None);
        source.fail_with(Some(io::ErrorKind::PermissionDenied));
        monitor.refresh().await;
        assert_eq!(names(&monitor), ["Wi-Fi"]);
        assert!(monitor.last_error().is_some());
        // Hiding works on the list there is, and is no success.
        monitor.set_hidden(hide(&["Wi-Fi"]));
        assert_eq!(names(&monitor), [""; 0]);
        assert!(monitor.last_error().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn hiding_and_showing_count_at_once_as_a_change() {
        let both = vec![network("Wi-Fi", 1), network("vEthernet", 2)];
        let source = Arc::new(FakeNetworks::new(both.clone()));
        let monitor = start(&source, POLL);
        monitor.set_hidden(hide(&["Gone"]));
        assert_eq!(monitor.current(), None, "nobody has looked yet");
        monitor.refresh().await;
        let mut changes = monitor.changes();

        monitor.set_hidden(hide(&["Gone", "vEthernet"]));
        assert_eq!(names(&monitor), ["Wi-Fi"]);
        assert!(changed(&mut changes, Duration::ZERO).await);
        // Hidden ones and those that aren't there change nothing anybody sees.
        monitor.set_hidden(hide(&["vEthernet"]));
        source.set(vec![network("Wi-Fi", 1), network("vEthernet", 9)]);
        source.set(vec![network("Wi-Fi", 1)]);
        source.set(both);
        assert!(!changed(&mut changes, 3 * POLL).await);
        assert_eq!(names(&monitor), ["Wi-Fi"]);
        monitor.set_hidden(BTreeSet::new());
        assert_eq!(names(&monitor), ["Wi-Fi", "vEthernet"]);
        assert!(changed(&mut changes, Duration::ZERO).await);
    }

    /// Takes a while, and says how many look at once and how often.
    #[derive(Default)]
    struct Slow {
        now: AtomicU32,
        most: AtomicU32,
        looks: AtomicU32,
        panics: bool,
    }

    impl NetworkSource for Slow {
        fn list(&self) -> io::Result<Vec<NetworkInterface>> {
            let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(30));
            // The address says which look it was. The look that began last must be the one seen.
            let look = self.looks.fetch_add(1, Ordering::SeqCst);
            self.now.fetch_sub(1, Ordering::SeqCst);
            assert!(!self.panics, "a look that goes wrong");
            Ok(vec![network("Wi-Fi", look as u8)])
        }

        fn changes(&self) -> ChangeStream {
            ChangeSender::default().subscribe()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn looks_never_overlap_and_a_refresh_waits_for_one_of_its_own() {
        let source = Arc::new(Slow::default());
        let monitor = Monitor::start(source.clone(), &Handle::current(), POLL * 1000);
        let monitor = Arc::new(monitor);
        let mut waiting = Vec::new();
        for at in 0..20 {
            let (monitor, source) = (monitor.clone(), source.clone());
            waiting.push(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(at * 7)).await;
                // One may be under way, which doesn't count.
                let before = source.looks.load(Ordering::SeqCst);
                let under_way = source.now.load(Ordering::SeqCst);
                monitor.refresh().await;
                assert!(source.looks.load(Ordering::SeqCst) > before + under_way);
            }));
        }
        for refresh in waiting {
            refresh.await.unwrap();
        }
        assert_eq!(source.most.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_look_that_panics_has_failed_and_a_dropped_monitor_looks_no_more() {
        let source = Arc::new(Slow {
            panics: true,
            ..Slow::default()
        });
        let monitor = Monitor::start(source.clone(), &Handle::current(), Duration::ZERO);
        monitor.refresh().await;
        monitor.refresh().await;
        assert!(monitor.last_error().is_some());
        drop(monitor);
        // One may still be under way.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let looks = source.looks.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(source.looks.load(Ordering::SeqCst), looks);
    }

    #[test]
    fn a_refresh_does_not_hang_once_the_runtime_is_gone() {
        let runtime = || tokio::runtime::Runtime::new().unwrap();
        let source = Arc::new(FakeNetworks::default());
        let workers = runtime();
        let monitor = Monitor::start(source, workers.handle(), POLL);
        workers.shutdown_background();
        let done =
            runtime().block_on(async { timeout(Duration::from_secs(5), monitor.refresh()).await });
        assert!(done.is_ok());
    }

    /// The real list, with the real hints.
    #[tokio::test]
    async fn this_computers_networks_are_watched() {
        let source = Arc::new(crate::SystemNetworks::new().unwrap());
        let monitor = Monitor::start(source, &Handle::current(), POLL);
        monitor.refresh().await;
        assert_eq!(monitor.last_error(), None);
        for network in monitor.current().unwrap().iter() {
            assert!(!network.addresses.is_empty());
            assert_eq!(network.id.as_str(), network.device);
        }
    }
}
