//! What the combine diagram draws for each network, worked out from the speeds a download reports
//! (about five times a second): how big a share of the total the network carries, snapped to a few
//! steps, and the moments a network starts or stops carrying any of it.

use std::collections::BTreeMap;

use crate::ids::NetworkId;

/// Steps a flowing network's path can be drawn at, 1 (a trickle) to this (nearly all of it). 0 is a
/// network carrying nothing, drawn still.
pub const FLOW_STEPS: u8 = 4;

/// Where each step starts, as a share of the total. Two networks splitting the load evenly sit at
/// 50%, in the middle of step 3 rather than on an edge, and one network on its own is at the top.
const STEP_FLOORS: [f64; FLOW_STEPS as usize] = [0.0, 0.2, 0.45, 0.7];

/// How far past a step's edge the share must go before the path changes step. Shares wobble by a
/// few percent from one sample to the next; without this a network sitting near an edge would flip
/// between two steps every update, and each flip changes its animation's speed.
const STEP_HYSTERESIS: f64 = 0.05;

/// Below this, in bytes a second, a network counts as carrying nothing: a stream that is connected
/// but stalled, or the last trickle of one that was switched off.
pub const CONTRIBUTING_FLOOR: f64 = 32.0 * 1024.0;

/// How long a network must keep carrying (or not carrying) bytes before it counts as having joined
/// (or dropped out of) the download: long enough that a flapping link, or one stalled stream,
/// doesn't mark a change every few seconds.
pub const SUSTAIN_MS: u64 = 2500;

/// A network's speed is averaged over the last few seconds, so one that stops winds down to nothing
/// over about that long. What it carried before it began to stop is read from this far back before
/// its speed fell below the floor.
const DROP_LOOKBACK_MS: u64 = 2 * SUSTAIN_MS;

/// How long its speeds are kept: that look-back, plus the time it takes to confirm the drop, plus a
/// little.
const RECENT_MS: u64 = DROP_LOOKBACK_MS + SUSTAIN_MS + 1000;

/// The step a network's path is drawn at.
///
/// A network that isn't `active` (fetching nothing) is still, whatever its last speed. One that is
/// active but has no speed sampled yet flows at the lowest step, so the diagram agrees with the
/// network rows, which go by connection status too. `previous` is the step it was drawn at last
/// time, kept while the share stays near its band.
pub fn flow_step(share: f64, active: bool, previous: Option<u8>) -> u8 {
    if !active {
        return 0;
    }
    let share = if share.is_finite() {
        share.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if let Some(previous) = previous
        && let Some(index) = usize::from(previous).checked_sub(1)
        && let Some(floor) = STEP_FLOORS.get(index)
    {
        let next_floor = STEP_FLOORS.get(index + 1).copied().unwrap_or(f64::INFINITY);
        if share >= floor - STEP_HYSTERESIS && share < next_floor + STEP_HYSTERESIS {
            return previous;
        }
    }
    (1..)
        .zip(STEP_FLOORS)
        .take_while(|(_, floor)| share >= *floor)
        .last()
        .map_or(1, |(step, _)| step)
}

/// One network as the tracker sees it at one sample.
#[derive(Debug, Clone, PartialEq)]
pub struct FlowSample {
    pub network: NetworkId,
    pub bytes_per_second: f64,
    /// Whether it has a connection fetching right now: see
    /// [`NetworkGroup::is_active`](crate::format::NetworkGroup::is_active).
    pub active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowChangeKind {
    Joined,
    Dropped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlowChange {
    pub network: NetworkId,
    pub kind: FlowChangeKind,
    /// The speed it brought, or the speed it was carrying before it stopped.
    pub bytes_per_second: f64,
}

#[derive(Debug, Clone)]
struct NetworkFlow {
    /// Whether it counts as carrying part of the download, once [`SUSTAIN_MS`] has confirmed it.
    contributing: bool,
    /// When `contributing` last changed, or it was first seen.
    since: u64,
    /// When its speed first disagreed with `contributing`, while that lasts.
    pending_since: Option<u64>,
    /// When and how fast, over the last [`RECENT_MS`], oldest first.
    recent: Vec<(u64, f64)>,
    step: u8,
}

/// Follows one download's networks from sample to sample. Start a new one whenever the download
/// isn't downloading.
#[derive(Debug, Clone, Default)]
pub struct FlowTracker {
    networks: BTreeMap<NetworkId, NetworkFlow>,
}

impl FlowTracker {
    /// The step a network's path is drawn at (see [`flow_step`]), if it was in the last sample.
    pub fn step(&self, network: &str) -> Option<u8> {
        self.networks.get(network).map(|flow| flow.step)
    }

    /// Takes in one sample of a download's networks, `now` milliseconds into any steady count, and
    /// returns those that joined or dropped out, in the order sampled. A change counts only once it
    /// has held for [`SUSTAIN_MS`].
    ///
    /// Only a network joining a download others were already carrying is a change worth marking: the
    /// download starting (or resuming) brings every network in together, so a join is only reported
    /// when another network was already confirmed before this one picked up. Likewise a drop is only
    /// reported while another network is still carrying bytes, so the download finishing or every
    /// network going quiet together (a server that stopped answering) doesn't read as one leaving.
    pub fn sample(&mut self, samples: &[FlowSample], now: u64) -> Vec<FlowChange> {
        // The largest of the two is the 0 if the speed isn't a number.
        let total: f64 = samples.iter().map(|s| s.bytes_per_second.max(0.0)).sum();
        let mut changes = Vec::new();
        let mut networks = BTreeMap::new();
        for sample in samples {
            let before = self.networks.get(&sample.network);
            let (flow, changed) = follow(before, sample, total, now);
            if let Some((change, pending_since)) = changed
                && self.is_worth_marking(change.kind, &sample.network, samples, pending_since)
                && (change.kind == FlowChangeKind::Joined || change.bytes_per_second > 0.0)
            {
                changes.push(change);
            }
            networks.insert(sample.network.clone(), flow);
        }
        self.networks = networks;
        changes
    }

    /// Whether another network was carrying the download when this one, which picked up at
    /// `pending_since`, joined; or still is as this one drops out.
    fn is_worth_marking(
        &self,
        kind: FlowChangeKind,
        network: &NetworkId,
        samples: &[FlowSample],
        pending_since: u64,
    ) -> bool {
        samples
            .iter()
            .filter(|other| other.network != *network)
            .filter_map(|other| Some((other, self.networks.get(&other.network)?)))
            .any(|(other, flow)| {
                flow.contributing
                    && match kind {
                        FlowChangeKind::Joined => flow.since <= pending_since,
                        FlowChangeKind::Dropped => is_carrying(other),
                    }
            })
    }
}

fn is_carrying(sample: &FlowSample) -> bool {
    sample.bytes_per_second >= CONTRIBUTING_FLOOR
}

/// One network after a sample, and whether that confirmed a change, with when the change began.
fn follow(
    before: Option<&NetworkFlow>,
    sample: &FlowSample,
    total: f64,
    now: u64,
) -> (NetworkFlow, Option<(FlowChange, u64)>) {
    let speed = sample.bytes_per_second;
    let share = if total > 0.0 { speed / total } else { 0.0 };
    let carrying = is_carrying(sample);
    let earlier = before.map_or(&[][..], |flow| &flow.recent);
    let mut flow = NetworkFlow {
        // First seen: nothing has been confirmed about it yet, so it starts as not carrying bytes,
        // and one that already is has to hold that for as long as any other.
        contributing: before.is_some_and(|flow| flow.contributing),
        since: before.map_or(now, |flow| flow.since),
        pending_since: None,
        recent: earlier
            .iter()
            .filter(|(at, _)| now.saturating_sub(*at) < RECENT_MS)
            .copied()
            .chain([(now, speed)])
            .collect(),
        step: flow_step(share, sample.active, before.map(|flow| flow.step)),
    };
    if carrying == flow.contributing {
        return (flow, None);
    }
    let pending_since = before.and_then(|flow| flow.pending_since).unwrap_or(now);
    if now.saturating_sub(pending_since) < SUSTAIN_MS {
        flow.pending_since = Some(pending_since);
        return (flow, None);
    }
    flow.contributing = carrying;
    flow.since = now;
    let (kind, bytes_per_second) = if carrying {
        (FlowChangeKind::Joined, speed)
    } else {
        // What it carried before it began to stop: a network switched off winds down over a few
        // seconds, through speeds that are neither what it was doing nor nothing, so its last speed
        // above the floor would undersell it.
        let look_back = pending_since.saturating_sub(DROP_LOOKBACK_MS)..pending_since;
        let carried = earlier
            .iter()
            .filter(|(at, _)| look_back.contains(at))
            .fold(0.0, |most: f64, (_, speed)| most.max(*speed));
        (FlowChangeKind::Dropped, carried)
    };
    let change = FlowChange {
        network: sample.network.clone(),
        kind,
        bytes_per_second,
    };
    (flow, Some((change, pending_since)))
}

#[cfg(test)]
mod tests {
    use super::FlowChangeKind::{Dropped, Joined};
    use super::*;
    use multi_streams_testkit::Random;

    const MIB: f64 = 1024.0 * 1024.0;
    /// How often these runs feed the tracker: faster than the window hears about a download (every
    /// 200 ms), so each change lands on the exact time it's due.
    const UPDATE_MS: u64 = 100;

    /// From when, and each network's speed until the next entry; a network left out isn't in play.
    type Timeline<'a> = Vec<(u64, Vec<(&'a str, f64)>)>;

    fn sample(network: &str, bytes_per_second: f64) -> FlowSample {
        FlowSample {
            network: NetworkId::from(network),
            bytes_per_second,
            active: bytes_per_second > 0.0,
        }
    }

    /// Feeds `timeline` to the tracker one update at a time, as the screen would, and returns every
    /// change it marked with when.
    fn run(timeline: &Timeline, until: u64) -> Vec<(String, FlowChangeKind, f64, u64)> {
        let mut tracker = FlowTracker::default();
        let mut changes = Vec::new();
        for now in (0..=until).step_by(UPDATE_MS as usize) {
            let samples: Vec<_> = timeline
                .iter()
                .rfind(|(at, _)| *at <= now)
                .into_iter()
                .flat_map(|(_, speeds)| speeds)
                .map(|(network, speed)| sample(network, *speed))
                .collect();
            for change in tracker.sample(&samples, now) {
                changes.push((
                    change.network.to_string(),
                    change.kind,
                    change.bytes_per_second,
                    now,
                ));
            }
        }
        changes
    }

    // --- e2e/combineFlow.spec.ts ---

    #[test]
    fn a_path_s_step_follows_its_share_of_the_total_in_a_few_steps() {
        for (share, active, step) in [
            (0.6, false, 0), // Fetching nothing: still, whatever its share.
            (0.0, true, 1),  // Fetching with no speed yet: the slowest flow.
            (0.1, true, 1),
            (0.3, true, 2),
            (0.5, true, 3),  // An even split between two.
            (0.33, true, 2), // An even split between three.
            (1.0, true, 4),  // Carrying it alone.
            (f64::NAN, true, 1),
            (1.5, true, 4),
        ] {
            assert_eq!(flow_step(share, active, None), step, "{share}");
        }
    }

    #[test]
    fn a_share_wobbling_around_a_step_s_edge_keeps_its_step() {
        for (share, previous, step) in [
            // Step 3 runs from 45% to 70%: just under its floor, a network already there stays.
            (0.42, 3, 3),
            (0.42, 2, 2),
            (0.47, 2, 2), // Just over, from below.
            // Well past the edge, it moves.
            (0.38, 3, 2),
            (0.52, 2, 3),
            (0.95, 2, 4), // More than one step at once.
            // From still, or a step that doesn't exist, it goes by the share alone.
            (0.42, 0, 2),
            (0.42, 9, 2),
        ] {
            assert_eq!(
                flow_step(share, true, Some(previous)),
                step,
                "{share} from {previous}"
            );
        }
    }

    #[test]
    fn networks_starting_together_are_no_change_one_switched_on_later_joins_once() {
        let together = run(
            &vec![
                (0, vec![("a", 0.0), ("b", 0.0)]),
                (400, vec![("a", 2.0 * MIB), ("b", 0.0)]),
                (600, vec![("a", 2.0 * MIB), ("b", MIB)]),
            ],
            10_000,
        );
        assert_eq!(together, []);

        let later = run(
            &vec![
                (0, vec![("a", 2.0 * MIB)]),
                (6000, vec![("a", 2.0 * MIB), ("b", 0.0)]),
                (6400, vec![("a", 2.0 * MIB), ("b", 1.5 * MIB)]),
            ],
            15_000,
        );
        assert_eq!(
            later,
            [("b".to_owned(), Joined, 1.5 * MIB, 6400 + SUSTAIN_MS)]
        );
    }

    #[test]
    fn a_link_that_keeps_flapping_is_never_marked() {
        let mut timeline = vec![(0, vec![("a", 2.0 * MIB), ("b", 0.0)])];
        // b on for a second, off for a second, from 5 s on: never long enough either way.
        for second in 5..20 {
            let b = if second % 2 == 1 { MIB } else { 0.0 };
            timeline.push((second * 1000, vec![("a", 2.0 * MIB), ("b", b)]));
        }
        assert_eq!(run(&timeline, 20_000), []);
    }

    #[test]
    fn a_network_that_stops_while_another_carries_on_drops_out_once_with_what_it_carried() {
        let changes = run(
            &vec![
                (0, vec![("a", 2.0 * MIB), ("b", MIB)]),
                (3000, vec![("a", 2.0 * MIB), ("b", 1.2 * MIB)]),
                // Switched off, it winds down over a few seconds: what it took away is what it
                // carried before that, not the last speed it had on the way down.
                (8000, vec![("a", 2.5 * MIB), ("b", 0.8 * MIB)]),
                (9000, vec![("a", 2.5 * MIB), ("b", 0.4 * MIB)]),
                (10_000, vec![("a", 2.5 * MIB), ("b", 0.1 * MIB)]),
                (
                    10_800,
                    vec![("a", 2.5 * MIB), ("b", CONTRIBUTING_FLOOR / 2.0)],
                ),
                (11_000, vec![("a", 2.5 * MIB), ("b", 0.0)]),
            ],
            15_000,
        );
        assert_eq!(
            changes,
            [("b".to_owned(), Dropped, 1.2 * MIB, 10_800 + SUSTAIN_MS)]
        );
    }

    #[test]
    fn every_network_going_quiet_together_is_no_drop() {
        let changes = run(
            &vec![
                (0, vec![("a", 2.0 * MIB), ("b", MIB)]),
                (8000, vec![("a", 0.0), ("b", 0.0)]),
            ],
            15_000,
        );
        assert_eq!(changes, []);
    }

    #[test]
    fn a_network_back_after_dropping_out_joins_again() {
        let changes = run(
            &vec![
                (0, vec![("a", 2.0 * MIB), ("b", MIB)]),
                (5000, vec![("a", 2.0 * MIB), ("b", 0.0)]),
                (10_000, vec![("a", 2.0 * MIB), ("b", MIB)]),
            ],
            15_000,
        );
        let when: Vec<_> = changes
            .iter()
            .map(|(_, kind, _, at)| (*kind, *at))
            .collect();
        assert_eq!(
            when,
            [(Dropped, 5000 + SUSTAIN_MS), (Joined, 10_000 + SUSTAIN_MS)]
        );
    }

    #[test]
    fn the_tracker_keeps_a_path_s_step_between_samples() {
        // Two networks near an even split: b's share wobbles 42-48% around step 3's floor.
        let mut tracker = FlowTracker::default();
        for (now, b) in (0..).step_by(100).zip([0.48, 0.42, 0.47, 0.43, 0.46, 0.42]) {
            tracker.sample(&[sample("a", (1.0 - b) * MIB), sample("b", b * MIB)], now);
            assert_eq!(tracker.step("b"), Some(3), "{b}");
        }
        assert_eq!(tracker.step("c"), None);
    }

    // --- new ---

    #[test]
    fn whatever_the_speeds_changes_take_turns_and_leave_another_network_carrying() {
        for seed in 0..300 {
            let mut random = Random(seed);
            let mut tracker = FlowTracker::default();
            let mut last = BTreeMap::new();
            let mut speeds = [0.0; 3];
            let mut now = 0;
            for _ in 0..200 {
                now += random.below(1500);
                let at = random.below(3) as usize;
                speeds[at] = match random.below(12) {
                    0 => f64::NAN,
                    1 => f64::INFINITY,
                    2 => -MIB,
                    3..7 => 0.0,
                    _ => random.below(1 << 24) as f64,
                };
                let samples: Vec<_> = ["a", "b", "c"]
                    .into_iter()
                    .zip(speeds)
                    .map(|(network, speed)| sample(network, speed))
                    .collect();
                for change in tracker.sample(&samples, now) {
                    // A start or a finish goes unmarked, so two of a kind may follow each other,
                    // but never sooner than a change there and back takes.
                    if let Some((kind, at)) =
                        last.insert(change.network.clone(), (change.kind, now))
                    {
                        let changes = if kind == change.kind { 2 } else { 1 };
                        assert!(now - at >= changes * SUSTAIN_MS, "seed {seed}");
                    }
                    assert!(change.bytes_per_second > 0.0);
                    let others = samples.iter().filter(|s| s.network != change.network);
                    let still_carried = others.into_iter().any(is_carrying);
                    assert!(change.kind == Joined || still_carried, "seed {seed}");
                }
                for sample in &samples {
                    let step = tracker.step(sample.network.as_str()).unwrap();
                    assert!(step <= FLOW_STEPS);
                    assert_eq!(step == 0, !sample.active);
                }
            }
        }
    }
}
