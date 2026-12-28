//! Speed limits, and how much may still come in over a network.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use multi_streams_types::clock::Clock;
use multi_streams_types::ids::NetworkId;

use crate::{ChangeSender, ChangeStream};

/// What every byte that comes in is reported to, by the worker that read it, and every byte of a file
/// that is sent, by the worker about to send it.
///
/// This is the only place that counts bytes for the speed limits, the data limits and the data use
/// shown: each byte once, whether or not it was needed. It says nothing of a download's progress.
///
/// Workers call it straight after each read, on any thread. It never blocks for longer than it
/// takes to add up. (99 sketched it as the engine thread's. But then a stream would learn that it
/// has to wait only with the engine's next message, long after reading on.)
pub trait Limits: Send + Sync {
    /// Books bytes that arrived over a network, or that are about to be sent over it, and says how
    /// long to wait before going on. Bytes sent again count again.
    ///
    /// Reading nothing makes TCP slow the server down. A wait must end at once when the worker is
    /// stopped, and silence during it says nothing about the server. Wait for a second at the
    /// most, then ask again with 0 bytes: a limit may have been raised meanwhile.
    fn take(&self, network: &NetworkId, bytes: u64) -> Duration;

    /// Whether it is a speed limit that sets the pace over a network, now or a moment ago. Then more
    /// requests bring nothing sooner, and a slow one says nothing about its connection.
    fn is_pacing(&self, network: &NetworkId) -> bool;

    /// Whether a network has used up its data. The manager then stops the network; a worker need
    /// not ask, and bytes under way still count.
    fn limit_reached(&self, network: &NetworkId) -> bool;
}

/// The app's [`Limits`]: one bucket for all downloads and one for each limited network, holding at
/// most a second's worth and starting empty (02, 12.1).
pub struct ByteLimits {
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
    reached: ChangeSender,
}

#[derive(Default)]
struct State {
    all: Option<Bucket>,
    speeds: BTreeMap<NetworkId, Bucket>,
    /// How many bytes may still come in, as of the last `take_counted`.
    allowances: BTreeMap<NetworkId, u64>,
    /// What came in since then.
    counted: BTreeMap<NetworkId, u64>,
}

impl State {
    fn is_reached(&self, network: &NetworkId) -> bool {
        let counted = self.counted.get(network).copied().unwrap_or_default();
        self.allowances
            .get(network)
            .is_some_and(|left| counted >= *left)
    }
}

/// For how long after the last wait a limit still counts as what sets the pace. It lets go of
/// everybody for a moment again and again.
const PACES_FOR: Duration = Duration::from_secs(1);

/// Fills at `rate` bytes a second. Taking more than it holds leaves it in debt, and the debt is the
/// wait.
struct Bucket {
    rate: f64,
    holds: f64,
    at: Instant,
    /// The end of the last wait there was.
    owes_until: Option<Instant>,
}

impl Bucket {
    fn new(rate: NonZeroU64, now: Instant) -> Self {
        Self {
            rate: rate.get() as f64,
            holds: 0.0,
            at: now,
            owes_until: None,
        }
    }

    fn fill(&mut self, now: Instant) {
        let passed = now.saturating_duration_since(self.at).as_secs_f64();
        self.holds = (self.holds + passed * self.rate).min(self.rate);
        // Two threads can come in another order than they looked at the clock.
        self.at = self.at.max(now);
    }

    fn take(&mut self, bytes: u64, now: Instant) -> Duration {
        self.fill(now);
        self.holds -= bytes as f64;
        if self.holds >= 0.0 {
            return Duration::ZERO;
        }
        let wait = Duration::try_from_secs_f64(-self.holds / self.rate).unwrap_or(Duration::MAX);
        // It is asked again every second.
        self.owes_until = Some(now + wait.min(PACES_FOR));
        wait
    }

    fn is_pacing(&self, now: Instant) -> bool {
        self.owes_until.is_some_and(|until| now < until + PACES_FOR)
    }

    /// What passed until now passed at the old rate.
    fn set_rate(&mut self, rate: NonZeroU64, now: Instant) {
        self.fill(now);
        self.rate = rate.get() as f64;
    }
}

impl ByteLimits {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            state: Mutex::default(),
            reached: ChangeSender::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The speed limits now, in bytes a second. A bucket whose limit only changes keeps its debt.
    pub fn set_speeds(&self, all: Option<NonZeroU64>, networks: BTreeMap<NetworkId, NonZeroU64>) {
        let now = self.clock.now();
        let adjusted = |old: Option<Bucket>, rate| match old {
            Some(mut bucket) => {
                bucket.set_rate(rate, now);
                bucket
            }
            None => Bucket::new(rate, now),
        };
        let mut state = self.lock();
        state.all = all.map(|rate| adjusted(state.all.take(), rate));
        let mut old = std::mem::take(&mut state.speeds);
        state.speeds = networks
            .into_iter()
            .map(|(network, rate)| {
                let bucket = adjusted(old.remove(&network), rate);
                (network, bucket)
            })
            .collect();
    }

    /// How many bytes may still come in over each network that has a data limit; those left out
    /// have none. As of the last [`Self::take_counted`]: what was booked since comes off it.
    pub fn set_allowances(&self, left: BTreeMap<NetworkId, u64>) {
        let mut state = self.lock();
        let is_reached = |state: &State| -> Vec<NetworkId> {
            let limited = state.allowances.keys();
            limited.filter(|id| state.is_reached(id)).cloned().collect()
        };
        let before = is_reached(&state);
        state.allowances = left;
        let any_new = is_reached(&state).iter().any(|id| !before.contains(id));
        drop(state);
        if any_new {
            self.reached.notify();
        }
    }

    /// What came in over each network since the last call, for the data use that is saved.
    pub fn take_counted(&self) -> Vec<(NetworkId, u64)> {
        let mut state = self.lock();
        let counted = std::mem::take(&mut state.counted);
        // Until the new allowances come, what is left is still right.
        for (network, bytes) in &counted {
            if let Some(left) = state.allowances.get_mut(network) {
                *left = left.saturating_sub(*bytes);
            }
        }
        counted.into_iter().collect()
    }

    /// Says when a network has used up its allowance.
    pub fn reached(&self) -> ChangeStream {
        self.reached.subscribe()
    }
}

impl Limits for ByteLimits {
    fn take(&self, network: &NetworkId, bytes: u64) -> Duration {
        let now = self.clock.now();
        let mut state = self.lock();
        let mut just_reached = false;
        if bytes > 0 {
            let before = state.is_reached(network);
            match state.counted.get_mut(network) {
                Some(counted) => *counted = counted.saturating_add(bytes),
                None => {
                    state.counted.insert(network.clone(), bytes);
                }
            }
            just_reached = !before && state.is_reached(network);
        }
        let all = state.all.as_mut().map(|bucket| bucket.take(bytes, now));
        let own = state.speeds.get_mut(network);
        let own = own.map(|bucket| bucket.take(bytes, now));
        drop(state);
        if just_reached {
            self.reached.notify();
        }
        all.max(own).unwrap_or_default()
    }

    fn is_pacing(&self, network: &NetworkId) -> bool {
        let now = self.clock.now();
        let state = self.lock();
        let own = state.speeds.get(network);
        let mut buckets = state.all.iter().chain(own);
        buckets.any(|bucket| bucket.is_pacing(now))
    }

    fn limit_reached(&self, network: &NetworkId) -> bool {
        self.lock().is_reached(network)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::fakes::ManualClock;

    fn limits() -> (Arc<ManualClock>, ByteLimits) {
        let clock = Arc::new(ManualClock::at(0));
        (clock.clone(), ByteLimits::new(clock))
    }

    fn rate(rate: u64) -> Option<NonZeroU64> {
        NonZeroU64::new(rate)
    }

    fn millis(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn networks() -> (NetworkId, NetworkId) {
        ("Wi-Fi".into(), "Phone".into())
    }

    #[test]
    fn a_bucket_starts_empty_and_holds_one_second() {
        let (clock, limits) = limits();
        let (wifi, phone) = networks();
        assert_eq!(limits.take(&wifi, u64::MAX), Duration::ZERO, "no limit yet");
        limits.set_speeds(rate(1000), BTreeMap::new());
        assert_eq!(limits.take(&wifi, 500), millis(500));
        // All downloads and networks share it.
        assert_eq!(limits.take(&phone, 500), millis(1000));
        clock.advance(millis(400));
        assert_eq!(limits.take(&wifi, 0), millis(600));
        clock.advance(millis(600));
        assert_eq!(limits.take(&wifi, 0), Duration::ZERO);
        // A long pause doesn't buy a burst.
        clock.advance(Duration::from_secs(3600));
        assert_eq!(limits.take(&wifi, 1000), Duration::ZERO);
        assert_eq!(limits.take(&wifi, 250), millis(250));
        limits.set_speeds(None, BTreeMap::new());
        assert_eq!(limits.take(&wifi, 1 << 40), Duration::ZERO);
    }

    #[test]
    fn the_longer_wait_counts_and_a_network_has_its_own() {
        let (_, limits) = limits();
        let (wifi, phone) = networks();
        let own = BTreeMap::from([(wifi.clone(), rate(100).unwrap())]);
        limits.set_speeds(rate(1000), own.clone());
        assert_eq!(limits.take(&wifi, 100), millis(1000));
        assert_eq!(limits.take(&phone, 100), millis(200));
        limits.set_speeds(None, own);
        assert_eq!(limits.take(&phone, 100), Duration::ZERO);
        assert_eq!(limits.take(&wifi, 0), millis(1000), "it lost its debt");
        limits.set_speeds(None, BTreeMap::new());
        assert_eq!(limits.take(&wifi, 100), Duration::ZERO);
    }

    #[test]
    fn a_limit_sets_the_pace_only_where_somebody_waits_for_it() {
        let (clock, limits) = limits();
        let (wifi, phone) = networks();
        limits.take(&wifi, 1 << 40);
        assert!(!limits.is_pacing(&wifi), "there is none");
        let own = BTreeMap::from([(wifi.clone(), rate(1000).unwrap())]);
        limits.set_speeds(rate(1_000_000), own);
        clock.advance(millis(1000));
        limits.take(&phone, 500);
        limits.take(&wifi, 500);
        assert!(!limits.is_pacing(&wifi), "slower than it may be");
        limits.take(&wifi, 1000);
        assert!(limits.is_pacing(&wifi) && !limits.is_pacing(&phone));
        // Between two waits too, but not for long.
        clock.advance(millis(1400));
        assert!(limits.is_pacing(&wifi));
        clock.advance(millis(200));
        assert!(!limits.is_pacing(&wifi));
        // The one for all counts for each.
        limits.take(&phone, 2_000_000);
        assert!(limits.is_pacing(&wifi) && limits.is_pacing(&phone));
        limits.set_speeds(None, BTreeMap::new());
        assert!(!limits.is_pacing(&wifi) && !limits.is_pacing(&phone));
    }

    #[test]
    fn another_limit_keeps_the_debt() {
        let (clock, limits) = limits();
        let (wifi, _) = networks();
        limits.set_speeds(rate(1000), BTreeMap::new());
        limits.take(&wifi, 2000);
        clock.advance(millis(1000));
        // 1000 bytes were paid back at the old rate, and 1000 are left.
        limits.set_speeds(rate(100), BTreeMap::new());
        assert_eq!(limits.take(&wifi, 0), Duration::from_secs(10));
        limits.set_speeds(rate(4000), BTreeMap::new());
        assert_eq!(limits.take(&wifi, 0), millis(250));
    }

    #[test]
    fn the_rate_is_kept_whatever_the_reads() {
        let (clock, limits) = limits();
        let (wifi, phone) = networks();
        limits.set_speeds(rate(1_000_000), BTreeMap::new());
        let mut random = multi_streams_testkit::Random(5);
        let (mut bytes, mut passed) = (0, Duration::ZERO);
        while passed < Duration::from_secs(100) {
            let size = random.below(200_000);
            bytes += size;
            let network = if random.below(2) == 0 { &wifi } else { &phone };
            let wait = limits.take(network, size);
            clock.advance(wait);
            passed += wait;
        }
        let per_second = bytes as f64 / passed.as_secs_f64();
        assert!((per_second - 1_000_000.0).abs() < 1_000.0, "{per_second}");
        // No wait is too long to tell.
        limits.set_speeds(rate(1), BTreeMap::new());
        assert_eq!(limits.take(&wifi, u64::MAX), Duration::MAX);
    }

    fn is_told(stream: &mut ChangeStream) -> bool {
        use std::task::{Context, Poll, Waker};
        let mut changed = std::pin::pin!(stream.changed());
        changed
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            == Poll::Ready(())
    }

    #[test]
    fn data_is_counted_once_and_a_limit_is_told_once() {
        let (_, limits) = limits();
        let (wifi, phone) = networks();
        let mut reached = limits.reached();
        limits.take(&wifi, 40);
        limits.take(&phone, 7);
        limits.take(&phone, 0);
        limits.set_allowances([(wifi.clone(), 100)].into());
        limits.take(&wifi, 59);
        assert!(!limits.limit_reached(&wifi) && !is_told(&mut reached));
        limits.take(&wifi, 1);
        assert!(limits.limit_reached(&wifi) && is_told(&mut reached));
        assert!(!limits.limit_reached(&phone));
        // Bytes under way still count, and say nothing new.
        limits.take(&wifi, 5);
        assert!(!is_told(&mut reached));
        let mut counted = limits.take_counted();
        counted.sort();
        assert_eq!(counted, [(phone, 7), (wifi.clone(), 105)]);
        assert_eq!(limits.take_counted(), []);
        // It stays reached until the manager says otherwise.
        assert!(limits.limit_reached(&wifi));
        limits.set_allowances([(wifi.clone(), 0)].into());
        assert!(limits.limit_reached(&wifi) && !is_told(&mut reached));
        limits.set_allowances(BTreeMap::new());
        assert!(!limits.limit_reached(&wifi));
    }

    #[test]
    fn a_limit_set_below_what_came_in_is_reached_at_once() {
        let (_, limits) = limits();
        let (wifi, _) = networks();
        let mut reached = limits.reached();
        limits.take(&wifi, 10);
        limits.set_allowances([(wifi.clone(), 11)].into());
        assert!(!is_told(&mut reached));
        limits.set_allowances([(wifi.clone(), 10)].into());
        assert!(limits.limit_reached(&wifi) && is_told(&mut reached));
    }

    #[test]
    fn nothing_is_lost_between_threads() {
        let (_, limits) = limits();
        let (wifi, _) = networks();
        let sum = Mutex::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    (0..5000).for_each(|_| {
                        limits.take(&wifi, 3);
                    })
                });
            }
            for _ in 0..200 {
                let counted = limits.take_counted();
                *sum.lock().unwrap() += counted.iter().map(|(_, bytes)| bytes).sum::<u64>();
            }
        });
        let rest: u64 = limits.take_counted().iter().map(|(_, bytes)| bytes).sum();
        assert_eq!(sum.into_inner().unwrap() + rest, 8 * 5000 * 3);
    }
}
