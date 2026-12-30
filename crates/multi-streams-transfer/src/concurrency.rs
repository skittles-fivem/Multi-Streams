//! How many streams each network runs. Deliberately simple, after Gopeed and aria2: no timers and
//! no speed comparisons, so noise on a flaky network can't move it.
//!
//! - A network starts with [`START_STREAMS_PER_NETWORK`](crate::plan::START_STREAMS_PER_NETWORK),
//!   or with the count the user picked, which it then keeps rather than grows.
//! - Once every one of its streams has received data, it doubles, up to the limit. Another
//!   connection costs little when the link is already full, and a server that caps each
//!   connection's speed is only outrun by more of them.
//! - A server that refuses some of a network's streams (503, 429, 403, or leaves them unanswered)
//!   while it is sending data down others is saying it wants fewer connections from this address:
//!   the refused streams close, and the network stays at the ones left. After [`RECOVER_MS`]
//!   without another refusal it tries half as many again, and once those are served too, twice that
//!   many more, and so on back up to the limit: a server that was only briefly unwell has all its
//!   streams back within half a minute. If it refuses the ones that were tried, it is left alone
//!   for twice as long and then tried with half as many: one that meant it soon costs one refused
//!   request each [`LONGEST_RECOVER_MS`]. A trial of many streams survives a few refusals, under a
//!   quarter of those tried. Only the streams refused count against it: one that
//!   failed some other way, or hasn't been answered yet, isn't a refusal.
//! - A server that refuses while sending nothing isn't limiting connections: it is busy, or the
//!   link has expired or been denied. That is waited out or reported elsewhere, and the count
//!   stays. The network doesn't grow meanwhile.
//! - A disk that can't keep up holds each stream's reading until its writes catch up. Streams
//!   writing to scattered places are what slow a hard drive down, so while the disk has been
//!   behind for [`DISK_PATIENCE_MS`] (see [`DiskWatch`]) no network grows, and every network is
//!   cut to half the most any runs; each [`DISK_RECOVER_MS`] it keeps up at the cap, the cap
//!   doubles. A hard drive behind at every count is down to the one stream it writes fastest with
//!   in seconds, and a disk that was only busy for a moment soon has its streams back. The disk is
//!   decided for the whole download, not per network: a stream only fills its writer when it
//!   receives fast, so a fast network would read as held and a slow one wouldn't, and the fast one
//!   alone would be cut while the slow one's streams kept writing all over the disk. The cap is
//!   the disk's own: a server's refusals keep their ceiling and pace beside it, and each network
//!   runs the lower of the two. The user's own pick is kept, as it is for everything but refusals.
//! - Each download has the whole limit to itself: another one starting doesn't lower it.
//! - Otherwise each network is decided on its own, so one that drops out or comes back never
//!   disturbs the others.
//!
//! No I/O and no clock of its own: it reads a snapshot, time included, and says what to do, so
//! every rule can be checked against exact situations.

use std::collections::BTreeMap;

use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::Streams;

use crate::plan::AutoStreams;

/// Milliseconds on a clock that only goes forward, counted from any fixed moment. Not the time of
/// day, which the user can change: that would stretch or cut short every wait here.
pub type Millis = u64;

/// How long a lowered limit holds before it is tried with more, at first.
pub const RECOVER_MS: Millis = 5_000;
/// How long it holds at most, for a server that keeps refusing more.
pub const LONGEST_RECOVER_MS: Millis = 60_000;
/// How long the disk must stay behind before streams are cut.
pub const DISK_PATIENCE_MS: Millis = 500;
/// How long the disk must keep up before the cap it set rises: long against [`DISK_PATIENCE_MS`],
/// so a count the disk fell behind at isn't tried again until it has shown it keeps up, and short
/// enough that a disk busy for a moment has its streams back within seconds.
pub const DISK_RECOVER_MS: Millis = 10_000;
/// No write landed for this long: the disk has stopped rather than slowed down. A working hard
/// drive lands a writer's worth (512 KiB) in tens of ms.
pub const DISK_STALLED_MS: Millis = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkSnapshot {
    pub id: NetworkId,
    /// Its streams, not counting any retiring.
    pub streams: u32,
    /// Its streams that have received data.
    pub answered: u32,
    /// Its streams the server refused a request from since the last snapshot.
    pub refused: u32,
    /// Its streams that received data since the last snapshot.
    pub served: u32,
    /// The server asked not to be sent new requests yet.
    pub held: bool,
}

/// What [`DiskWatch`] reads, and since when without a break.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiskSnapshot {
    pub reading: DiskReading,
    pub since: Millis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot<'a> {
    pub now: Millis,
    /// The networks in use: the ones it may grow.
    pub networks: &'a [NetworkSnapshot],
    /// How many more streams the waiting blocks could keep busy.
    pub spare_work: usize,
    /// `None`: the disk isn't judged.
    pub disk: Option<DiskSnapshot>,
}

/// What to change on one network. The count is never 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Add { network: NetworkId, count: u32 },
    Retire { network: NetworkId, count: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum DiskReading {
    /// Most of the download's writing streams hold bytes the disk hasn't taken, while writes land.
    Behind,
    /// Most don't.
    KeepingUp,
    /// No stream writing, or held while nothing lands: a disk that has stopped altogether (another
    /// program, a drive waking up) is waited out, as fewer streams wouldn't help it.
    #[default]
    Unknown,
}

/// Whether the disk is what holds a download back, judged by the clock rather than by how often it
/// is looked at: a look between two others only extends a reading or breaks it.
#[derive(Debug, Clone, Default)]
pub struct DiskWatch {
    seen: DiskSnapshot,
    landed_at: Option<Millis>,
}

impl DiskWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// A write reached the disk.
    pub fn landed(&mut self, now: Millis) {
        self.landed_at = Some(now);
    }

    /// One look at the download: its streams that are fetching a block, and how many of those hold
    /// bytes the disk hasn't taken. One between blocks, or waiting to retry, says nothing either
    /// way.
    pub fn sample(&mut self, now: Millis, writing: u32, held: u32) {
        let landing = self
            .landed_at
            .is_some_and(|at| now.saturating_sub(at) < DISK_STALLED_MS);
        let reading = if writing == 0 {
            DiskReading::Unknown
        } else if u64::from(held) * 2 <= u64::from(writing) {
            DiskReading::KeepingUp
        } else if landing {
            DiskReading::Behind
        } else {
            DiskReading::Unknown
        };
        if reading != self.seen.reading {
            self.seen = DiskSnapshot {
                reading,
                since: now,
            };
        }
    }

    /// What it reads now, for [`Snapshot::disk`].
    pub fn snapshot(&self) -> DiskSnapshot {
        self.seen
    }

    /// How long it has read `reading` without a break; 0 if it doesn't now.
    pub fn lasted(&self, reading: DiskReading, now: Millis) -> Millis {
        if self.seen.reading == reading {
            now.saturating_sub(self.seen.since)
        } else {
            0
        }
    }

    /// Forgets the reading, when the download stops. A write that landed still did.
    pub fn reset(&mut self) {
        self.seen = DiskSnapshot::default();
    }
}

/// The most streams a network may run since its server refused some.
#[derive(Debug, Clone, Copy)]
struct Ceiling {
    limit: u32,
    /// When it was last raised, or a trial refused.
    since: Millis,
    /// How long it holds from then.
    wait: Millis,
    /// By how much it rises next.
    step: u32,
    /// It was raised, and whether the server goes along isn't known yet.
    is_trial: bool,
    /// Streams refused since it was raised.
    refused: u32,
}

/// Sizes the networks of one download. Each download has its own, kept while it is paused; a new
/// one replaces it when the user changes the stream count, forgetting what had lowered the old.
#[derive(Debug, Clone)]
pub struct ConcurrencyController {
    /// The most streams a network may run.
    max_per_network: u32,
    /// `false`: keep each network at `max_per_network` (the user's pick) rather than doubling to it.
    grows: bool,
    /// Networks a server has refused on. One that leaves the download keeps its ceiling for when it
    /// comes back.
    ceilings: BTreeMap<NetworkId, Ceiling>,
    /// The most streams any network may run while the disk can't keep up.
    disk_cap: Option<u32>,
    /// From when what the disk does counts toward moving the cap: when it last moved, or when the
    /// streams last ran below it.
    disk_from: Millis,
}

impl ConcurrencyController {
    /// For the count the user chose: Auto grows each network up to [`AutoStreams::most`], and
    /// a pick is kept.
    pub fn new(streams: Streams, auto: AutoStreams) -> Self {
        match streams.picked() {
            None => Self::with_max(auto.most, true),
            Some(count) => Self::with_max(count, false),
        }
    }

    fn with_max(max_per_network: u32, grows: bool) -> Self {
        Self {
            max_per_network,
            grows,
            ceilings: BTreeMap::new(),
            disk_cap: None,
            disk_from: 0,
        }
    }

    /// What to change now: at most one action per network, in the order the networks are given.
    pub fn tick(&mut self, snapshot: &Snapshot) -> Vec<Action> {
        let now = snapshot.now;
        // The waiting blocks are shared: the first network takes what it can use.
        let mut spare = u32::try_from(snapshot.spare_work).unwrap_or(u32::MAX);
        if self.grows {
            self.judge_disk(snapshot);
        }
        let disk_holds = self.grows
            && snapshot
                .disk
                .is_some_and(|disk| disk.reading != DiskReading::KeepingUp);

        let mut actions = Vec::new();
        for network in snapshot.networks {
            let streams = network.streams;
            self.judge_server(network, now);
            let limit = self.limit(&network.id);
            if streams > limit {
                actions.push(Action::Retire {
                    network: network.id.clone(),
                    count: streams - limit,
                });
                continue;
            }
            // Not while the server is turning requests away, or the disk isn't keeping up.
            if network.refused > 0 || disk_holds || streams == 0 {
                continue;
            }
            // A pick only makes up for what it lost, and one stream that gets no answer must not
            // keep the others from it. Were most of them without one, more wouldn't help.
            if network.answered < streams && (self.grows || !mostly_answered(network)) {
                continue;
            }
            let most = if self.grows { streams } else { u32::MAX };
            let count = most.min(limit - streams).min(spare);
            if count == 0 {
                continue;
            }
            spare -= count;
            actions.push(Action::Add {
                network: network.id.clone(),
                count,
            });
        }
        actions
    }

    /// The most streams a network may run now: the lowest of a server's ceiling, the disk's cap and
    /// the limit. Also what a network joining the download starts with at most.
    pub fn limit(&self, network: &NetworkId) -> u32 {
        let ceiling = self.ceilings.get(network).map(|ceiling| ceiling.limit);
        [ceiling, self.disk_cap]
            .into_iter()
            .flatten()
            .fold(self.max_per_network, u32::min)
    }

    /// Moves a server's ceiling (see the rules above).
    fn judge_server(&mut self, network: &NetworkSnapshot, now: Millis) {
        let ceiling = self.ceilings.get(&network.id).copied();
        if network.refused > 0 {
            // Refusing everyone is being busy, not limiting connections.
            if network.served == 0 {
                return;
            }
            let left = network.streams.saturating_sub(network.refused);
            let limit = ceiling
                .map_or(left, |ceiling| ceiling.limit.min(left))
                .max(1);
            let refused = network
                .refused
                .saturating_add(ceiling.map_or(0, |ceiling| ceiling.refused));
            // A server that means it refuses most of those that were tried. One that turns away a
            // request now and then would else fail every trial of many streams.
            let is_trial = ceiling.is_some_and(|ceiling| {
                ceiling.is_trial && refused.saturating_mul(4) < ceiling.step
            });
            let (since, wait, step) = match ceiling {
                Some(ceiling) if is_trial => (ceiling.since, ceiling.wait, ceiling.step),
                Some(ceiling) if ceiling.is_trial => (
                    now,
                    ceiling.wait.saturating_mul(2).min(LONGEST_RECOVER_MS),
                    ceiling.step / 2,
                ),
                // More of the same. The wait goes on: started over each time, it would never end at
                // a server that turns away one now and then, and each would cost a stream for good.
                Some(ceiling) => (
                    ceiling.since,
                    ceiling.wait,
                    ceiling.step.min(limit.div_ceil(2)),
                ),
                None => (now, RECOVER_MS, limit.div_ceil(2)),
            };
            self.ceilings.insert(
                network.id.clone(),
                Ceiling {
                    limit,
                    since,
                    wait,
                    step: step.max(1),
                    is_trial,
                    refused: if is_trial { refused } else { 0 },
                },
            );
            return;
        }
        let Some(mut ceiling) = ceiling else { return };
        // The ones that were added haven't asked yet, so the time until they may doesn't count.
        if network.held {
            ceiling.since = now;
            self.ceilings.insert(network.id.clone(), ceiling);
            return;
        }
        // Below it, or with streams that are still waiting for an answer, nothing is known of how
        // the server takes this many.
        // A server that means it refuses a trial at once, so that one is judged soon however long
        // the wait for it was.
        let wait = match ceiling.is_trial {
            true => RECOVER_MS,
            false => ceiling.wait,
        };
        if now.saturating_sub(ceiling.since) < wait
            || network.streams < ceiling.limit
            || !mostly_answered(network)
        {
            return;
        }
        // The old ones must not answer for the ones that were added.
        let unanswered = network.streams.saturating_sub(network.answered);
        if ceiling.is_trial && unanswered.saturating_mul(4) > ceiling.step {
            return;
        }
        if ceiling.limit >= self.max_per_network {
            self.ceilings.remove(&network.id);
            return;
        }
        if ceiling.is_trial {
            ceiling.wait = RECOVER_MS;
            ceiling.step = ceiling.step.saturating_mul(2);
        }
        ceiling.limit = ceiling
            .limit
            .saturating_add(ceiling.step)
            .min(self.max_per_network);
        ceiling.since = now;
        ceiling.is_trial = true;
        ceiling.refused = 0;
        self.ceilings.insert(network.id.clone(), ceiling);
    }

    /// Moves the disk's cap (see the rules above).
    fn judge_disk(&mut self, snapshot: &Snapshot) {
        let Some(disk) = snapshot.disk else { return };
        let now = snapshot.now;
        let most = snapshot.networks.iter().map(|network| network.streams);
        let most = most.max().unwrap_or(0);
        // Only what was seen since the cap last moved says anything about the count it allows.
        let lasted = now.saturating_sub(disk.since.max(self.disk_from));
        match (disk.reading, self.disk_cap) {
            (DiskReading::Behind, _) if lasted >= DISK_PATIENCE_MS && most > 1 => {
                self.disk_cap = Some(most.div_ceil(2));
            }
            // Keeping up below the cap (a server's ceiling, or too few blocks left) says nothing
            // about it: the wait starts once the streams are back at it.
            (DiskReading::KeepingUp, Some(cap)) if most < cap => {}
            (DiskReading::KeepingUp, Some(cap)) if lasted >= DISK_RECOVER_MS => {
                self.disk_cap = cap
                    .checked_mul(2)
                    .filter(|raised| *raised < self.max_per_network);
            }
            _ => return,
        }
        self.disk_from = now;
    }
}

/// Three in four of its streams or more have received data.
fn mostly_answered(network: &NetworkSnapshot) -> bool {
    u64::from(network.answered) * 4 >= u64::from(network.streams) * 3
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    const MAX: u32 = 32;
    const LOOK_MS: Millis = 500;

    fn auto() -> ConcurrencyController {
        ConcurrencyController::new(Streams::Auto, AutoStreams::default())
    }

    fn picked(count: u32) -> ConcurrencyController {
        ConcurrencyController::new(Streams::fixed(count).unwrap(), AutoStreams::default())
    }

    fn network(id: &str, streams: u32) -> NetworkSnapshot {
        NetworkSnapshot {
            id: id.into(),
            streams,
            answered: streams,
            refused: 0,
            served: streams,
            held: false,
        }
    }

    fn answered(id: &str, streams: u32, answered: u32) -> NetworkSnapshot {
        NetworkSnapshot {
            answered,
            ..network(id, streams)
        }
    }

    fn refusing(id: &str, streams: u32, served: u32, refused: u32) -> NetworkSnapshot {
        NetworkSnapshot {
            served,
            refused,
            ..network(id, streams)
        }
    }

    fn add(id: &str, count: u32) -> Action {
        Action::Add {
            network: id.into(),
            count,
        }
    }

    fn retire(id: &str, count: u32) -> Action {
        Action::Retire {
            network: id.into(),
            count,
        }
    }

    /// A look with plenty of blocks waiting and no disk to judge.
    fn look(
        controller: &mut ConcurrencyController,
        now: Millis,
        networks: &[NetworkSnapshot],
    ) -> Vec<Action> {
        look_with(controller, now, networks, 1000, None)
    }

    fn look_with(
        controller: &mut ConcurrencyController,
        now: Millis,
        networks: &[NetworkSnapshot],
        spare_work: usize,
        disk: Option<DiskSnapshot>,
    ) -> Vec<Action> {
        controller.tick(&Snapshot {
            now,
            networks,
            spare_work,
            disk,
        })
    }

    fn reads(reading: DiskReading, since: Millis) -> Option<DiskSnapshot> {
        Some(DiskSnapshot { reading, since })
    }

    /// One network, looked at every `LOOK_MS` from 0 to `ms` as a transfer does: all its streams
    /// are held while `behind`, and the server refuses `refused` of them. The streams it ran after
    /// each look.
    fn run(
        mut controller: ConcurrencyController,
        mut streams: u32,
        ms: Millis,
        behind: impl Fn(Millis) -> bool,
        refused: impl Fn(Millis) -> u32,
    ) -> Vec<u32> {
        let mut watch = DiskWatch::new();
        let mut counts = Vec::new();
        for now in (0..=ms).step_by(LOOK_MS as usize) {
            watch.landed(now);
            watch.sample(now, streams, if behind(now) { streams } else { 0 });
            let refused = refused(now);
            let networks = [refusing("a", streams, streams - refused, refused)];
            let disk = Some(watch.snapshot());
            for action in look_with(&mut controller, now, &networks, 1000, disk) {
                match action {
                    Action::Add { count, .. } => streams += count,
                    Action::Retire { count, .. } => streams -= count,
                }
            }
            counts.push(streams);
        }
        counts
    }

    fn position(counts: &[u32], wanted: u32) -> usize {
        counts.iter().position(|count| *count == wanted).unwrap()
    }

    // --- ported from concurrency.spec.ts: stream count ---

    #[test]
    fn doubles_once_every_stream_is_receiving_up_to_the_limit() {
        let mut controller = auto();
        assert_eq!(look(&mut controller, 0, &[network("a", 8)]), [add("a", 8)]);
        assert_eq!(
            look(&mut controller, 0, &[network("a", 16)]),
            [add("a", 16)]
        );
        assert_eq!(look(&mut controller, 0, &[network("a", MAX)]), []);
    }

    #[test]
    fn waits_while_any_stream_has_yet_to_receive_anything() {
        assert_eq!(look(&mut auto(), 0, &[answered("a", 8, 7)]), []);
    }

    #[test]
    fn adds_no_more_streams_than_the_waiting_blocks_can_keep_busy() {
        let mut controller = auto();
        let a = [network("a", 8)];
        assert_eq!(look_with(&mut controller, 0, &a, 3, None), [add("a", 3)]);
        assert_eq!(look_with(&mut controller, 0, &a, 0, None), []);
        // The waiting blocks are shared: the first network takes what it can use.
        let both = [network("a", 8), network("b", 8)];
        assert_eq!(
            look_with(&mut controller, 0, &both, 10, None),
            [add("a", 8), add("b", 2)]
        );
    }

    #[test]
    fn streams_the_server_refuses_close_and_it_never_grows_past_the_ones_left_again() {
        let mut controller = auto();
        assert_eq!(
            look(&mut controller, 0, &[refusing("a", 16, 10, 6)]),
            [retire("a", 6)]
        );
        // All well again, but not yet for a minute: still no growth past 10.
        assert_eq!(look(&mut controller, 0, &[network("a", 10)]), []);
        // A stream lost some other way is made up for, back to the limit and no further.
        assert_eq!(look(&mut controller, 0, &[network("a", 7)]), [add("a", 3)]);
    }

    #[test]
    fn streams_that_have_yet_to_receive_anything_are_not_taken_for_refused_ones() {
        // One stream refused just after starting, while the other seven were still connecting: the
        // limit is the seven, not the none that had answered yet.
        let mut controller = auto();
        let connecting = NetworkSnapshot {
            answered: 0,
            ..refusing("a", 8, 0, 1)
        };
        assert_eq!(look(&mut controller, 0, &[connecting]), []);
        assert_eq!(
            look(&mut controller, 0, &[refusing("a", 8, 7, 1)]),
            [retire("a", 1)]
        );
        assert_eq!(look(&mut controller, 0, &[network("a", 7)]), []);
    }

    #[test]
    fn a_server_refusing_while_it_sends_nothing_is_not_limiting_connections_the_count_stays() {
        // Busy, or the link expired: waited out or reported elsewhere, not a reason to close
        // streams. Refusals spread over a few looks don't add up to a limit either.
        let mut controller = auto();
        for refused in [16, 5, 11] {
            assert_eq!(
                look(&mut controller, 0, &[refusing("a", 16, 0, refused)]),
                []
            );
        }
        // Once it serves again, the network grows as before.
        assert_eq!(
            look(&mut controller, 0, &[network("a", 16)]),
            [add("a", 16)]
        );
    }

    #[test]
    fn a_later_refusal_lowers_the_limit_further() {
        let mut controller = auto();
        look(&mut controller, 0, &[refusing("a", 16, 10, 6)]);
        // A later partial refusal on fewer streams lowers it again.
        assert_eq!(
            look(&mut controller, 0, &[refusing("a", 10, 8, 2)]),
            [retire("a", 2)]
        );
        assert_eq!(look(&mut controller, 0, &[network("a", 6)]), [add("a", 2)]);
    }

    #[test]
    fn each_network_is_decided_on_its_own() {
        let mut controller = auto();
        // b is refused and one of a's streams hasn't answered: only b changes, and a is untouched.
        assert_eq!(
            look(
                &mut controller,
                0,
                &[answered("a", 8, 7), refusing("b", 16, 8, 8)]
            ),
            [retire("b", 8)]
        );
        // A network that left and came back keeps its limit, and one that never refused grows.
        assert_eq!(
            look(&mut controller, 0, &[network("a", 8), network("b", 8)]),
            [add("a", 8)]
        );
    }

    /// A pick of `wanted` at a server that takes `takes(now)` streams and refuses the rest, for
    /// `ms`. The streams it ran after each look, and how many requests were refused in all.
    fn at_a_server(wanted: u32, ms: Millis, takes: impl Fn(Millis) -> u32) -> (Vec<u32>, u32) {
        let mut refusals = 0;
        let (mut controller, mut streams) = (picked(wanted), wanted);
        let mut counts = Vec::new();
        for now in (0..=ms).step_by(LOOK_MS as usize) {
            let refused = streams.saturating_sub(takes(now));
            refusals += refused;
            let networks = [refusing("a", streams, streams - refused, refused)];
            for action in look(&mut controller, now, &networks) {
                match action {
                    Action::Add { count, .. } => streams += count,
                    Action::Retire { count, .. } => streams -= count,
                }
            }
            counts.push(streams);
        }
        (counts, refusals)
    }

    #[test]
    fn a_server_that_refused_for_a_moment_soon_has_all_its_streams_back() {
        for left in [1, 5, 20, 100, 127] {
            let takes = |now| if now < 1_000 { left } else { 128 };
            let (counts, _) = at_a_server(128, 60_000, takes);
            assert_eq!(counts.iter().min(), Some(&left));
            let back = position(&counts[1..], 128) as Millis * LOOK_MS;
            assert!(back <= 45_000, "{left}: {back} ms");
            assert_eq!(counts.last(), Some(&128));
        }
        let (counts, _) = at_a_server(128, 60_000, |now| if now < 1_000 { 20 } else { 128 });
        assert!(position(&counts[1..], 128) as Millis * LOOK_MS <= 26_000);
    }

    #[test]
    fn a_server_that_means_it_is_soon_asked_only_once_a_minute() {
        for takes in [1, 6, 10, 64, 100] {
            let hour = 3_600_000;
            let (counts, refusals) = at_a_server(128, hour, |_| takes);
            // What it takes is used nearly all of the time.
            let full = counts.iter().filter(|count| **count >= takes).count();
            assert!(full * 10 >= counts.len() * 9, "{takes}: {full}");
            // The first ones, a few to find it out, and then one a minute.
            assert!(refusals <= 128 + 64 + 70, "{takes}: {refusals}");
        }
    }

    #[test]
    fn refusals_now_and_then_do_not_wear_the_count_down() {
        // One every 20 s, for an hour.
        let mut streams = 128;
        let mut controller = picked(128);
        let mut counts = Vec::new();
        for now in (0..3_600_000).step_by(LOOK_MS as usize) {
            let refused = u32::from(now % 20_000 == 0);
            let networks = [refusing("a", streams, streams - refused, refused)];
            for action in look(&mut controller, now, &networks) {
                match action {
                    Action::Add { count, .. } => streams += count,
                    Action::Retire { count, .. } => streams -= count,
                }
            }
            counts.push(streams);
        }
        assert!(
            counts.iter().min() >= Some(&120),
            "{:?}",
            counts.iter().min()
        );
        assert_eq!(counts.iter().max(), Some(&128));
    }

    #[test]
    fn a_count_comes_back_though_a_request_is_still_refused_now_and_then() {
        // The server took only 40 for a while, long enough for the wait to have grown to its
        // longest. Now it takes them all, but turns away some 3 requests a minute.
        for seed in 1..=20 {
            let mut random = Random(seed);
            let (mut controller, mut streams) = (picked(128), 128_u32);
            let mut counts = Vec::new();
            for now in (0..1_800_000).step_by(LOOK_MS as usize) {
                let refused = if now < 300_000 {
                    streams.saturating_sub(40)
                } else {
                    u32::from(random.within(1, 40) == 1)
                };
                let networks = [refusing("a", streams, streams - refused, refused)];
                for action in look(&mut controller, now, &networks) {
                    match action {
                        Action::Add { count, .. } => streams += count,
                        Action::Retire { count, .. } => streams -= count,
                    }
                }
                counts.push(streams);
            }
            // From five minutes after that on.
            let after = &counts[(600_000 / LOOK_MS) as usize..];
            let mean = after.iter().sum::<u32>() / after.len() as u32;
            assert!(mean >= 115, "{seed}: {mean}, last {:?}", counts.last());
        }
    }

    /// A pick of 128 for half an hour at a server that takes `most` streams and turns away some
    /// `each_minute` requests besides: the mean count, and how many it refused.
    fn half_an_hour(seed: u64, most: u32, each_minute: u64) -> (u32, u32) {
        let mut random = Random(seed);
        let (mut controller, mut streams) = (picked(128), 128_u32);
        let (mut sum, mut looks, mut all_refused) = (0, 0, 0);
        for now in (0..1_800_000).step_by(LOOK_MS as usize) {
            let stray = random.within(1, 60_000 / LOOK_MS) <= each_minute;
            let refused = (streams.saturating_sub(most) + u32::from(stray)).min(streams);
            let networks = [refusing("a", streams, streams - refused, refused)];
            for action in look(&mut controller, now, &networks) {
                match action {
                    Action::Add { count, .. } => streams += count,
                    Action::Retire { count, .. } => streams -= count,
                }
            }
            (sum, looks, all_refused) = (sum + streams, looks + 1, all_refused + refused);
        }
        (sum / looks, all_refused)
    }

    #[test]
    fn a_pick_is_kept_at_a_server_that_turns_away_many_requests_a_minute() {
        for each_minute in [3, 13, 24] {
            for seed in 1..=20 {
                let (mean, _) = half_an_hour(seed, 128, each_minute);
                assert!(mean >= 115, "{each_minute} a minute, {seed}: {mean}");
            }
        }
    }

    #[test]
    fn a_server_that_takes_only_so_many_is_not_hammered() {
        let (mean, refused) = half_an_hour(1, 40, 0);
        assert!((38..=42).contains(&mean), "{mean}");
        // The 88 at the start, the first trials, and then one a minute.
        assert!(refused <= 88 + 60 + 30, "{refused}");
    }

    #[test]
    fn a_trial_is_only_judged_once_its_streams_were_allowed_to_ask() {
        let mut controller = picked(128);
        let held = |streams, answered| NetworkSnapshot {
            held: true,
            ..super::tests::answered("a", streams, answered)
        };
        look(&mut controller, 0, &[refusing("a", 128, 100, 28)]);
        // Told to wait a minute: nothing is tried in it.
        for now in (LOOK_MS..60_000).step_by(LOOK_MS as usize) {
            assert_eq!(look(&mut controller, now, &[held(100, 100)]), []);
        }
        let tried = look(&mut controller, 60_000 + RECOVER_MS, &[network("a", 100)]);
        assert_eq!(tried, [add("a", 28)]);
        // The trial is refused, with another minute.
        let at = 60_000 + RECOVER_MS + LOOK_MS;
        look(&mut controller, at, &[refusing("a", 128, 100, 28)]);
        look(&mut controller, at + 60_000, &[held(100, 100)]);
        // So it is left alone for longer, and tried with fewer.
        let next = at + 60_000 + 2 * RECOVER_MS;
        assert_eq!(look(&mut controller, next - 1, &[network("a", 100)]), []);
        assert_eq!(
            look(&mut controller, next, &[network("a", 100)]),
            [add("a", 25)]
        );
    }

    #[test]
    fn a_trial_waits_for_the_answers_to_the_streams_it_added() {
        let mut controller = picked(128);
        look(&mut controller, 0, &[refusing("a", 128, 40, 88)]);
        assert_eq!(
            look(&mut controller, RECOVER_MS, &[network("a", 40)]),
            [add("a", 20)]
        );
        // The step is 20. Most of all streams are answered, but not most of those.
        let late = 4 * RECOVER_MS;
        assert_eq!(look(&mut controller, late, &[answered("a", 60, 50)]), []);
        assert_eq!(
            look(&mut controller, late, &[answered("a", 60, 56)]),
            [add("a", 40)]
        );
    }

    #[test]
    fn a_limit_is_only_raised_once_the_streams_are_at_it_and_served() {
        let mut controller = picked(32);
        look(&mut controller, 0, &[refusing("a", 32, 8, 24)]);
        // Below it, or still waiting for answers: nothing is known.
        look_with(&mut controller, 60_000, &[network("a", 5)], 0, None);
        look(&mut controller, 60_000, &[answered("a", 8, 5)]);
        assert_eq!(controller.limit(&"a".into()), 8);
        // One that never gets an answer doesn't hold up the others.
        assert_eq!(
            look(&mut controller, 60_000, &[answered("a", 8, 7)]),
            [add("a", 4)]
        );
    }

    #[test]
    fn a_pick_makes_up_for_lost_streams_past_one_without_an_answer() {
        let mut controller = picked(128);
        assert_eq!(
            look(&mut controller, 0, &[answered("a", 20, 19)]),
            [add("a", 108)]
        );
        // Most have none: something else is wrong.
        assert_eq!(look(&mut controller, 0, &[answered("a", 20, 14)]), []);
    }

    #[test]
    fn a_limit_recovered_all_the_way_lets_the_network_double_again() {
        let mut controller = ConcurrencyController::with_max(8, true);
        look(&mut controller, 0, &[refusing("a", 8, 7, 1)]);
        assert_eq!(
            look(&mut controller, RECOVER_MS, &[network("a", 7)]),
            [add("a", 1)]
        );
        // Back at the maximum, and served there for a while: nothing left to remember.
        look(&mut controller, RECOVER_MS + 1, &[network("a", 8)]);
        assert!(!controller.ceilings.is_empty());
        look(&mut controller, 2 * RECOVER_MS, &[network("a", 8)]);
        assert!(controller.ceilings.is_empty());
        assert_eq!(
            look(&mut controller, 2 * RECOVER_MS + 1, &[network("a", 4)]),
            [add("a", 4)]
        );
    }

    #[test]
    fn a_count_the_user_picked_is_kept_not_grown_and_still_backs_off_when_refused() {
        let mut controller = picked(4);
        assert_eq!(look(&mut controller, 0, &[network("a", 4)]), []);
        // A stream lost some other way is made up for.
        assert_eq!(look(&mut controller, 0, &[network("a", 3)]), [add("a", 1)]);
        assert_eq!(
            look(&mut controller, 0, &[refusing("a", 4, 3, 1)]),
            [retire("a", 1)]
        );
        // And recovers to the pick, never past it.
        assert_eq!(
            look(&mut controller, RECOVER_MS, &[network("a", 3)]),
            [add("a", 1)]
        );
        assert_eq!(
            look(&mut controller, 3 * RECOVER_MS, &[network("a", 4)]),
            []
        );
    }

    #[test]
    fn the_disk_is_judged_by_the_clock_looks_close_together_are_not_patience() {
        let mut controller = auto();
        let mut tick = |now, streams| {
            look_with(
                &mut controller,
                now,
                &[network("a", streams)],
                1000,
                reads(DiskReading::Behind, 0),
            )
        };
        // Not before it has lasted, and no growth meanwhile.
        assert_eq!(tick(0, 16), []);
        assert_eq!(tick(1, 16), []);
        assert_eq!(tick(DISK_PATIENCE_MS - 1, 16), []);
        assert_eq!(tick(DISK_PATIENCE_MS, 16), [retire("a", 8)]);
        // The next cut needs as long again at the new count.
        assert_eq!(tick(DISK_PATIENCE_MS + 1, 8), []);
        assert_eq!(tick(2 * DISK_PATIENCE_MS, 8), [retire("a", 4)]);
    }

    #[test]
    fn a_disk_behind_at_every_count_is_left_with_one_stream_and_keeps_it() {
        let counts = run(auto(), 32, 30_000, |_| true, |_| 0);
        let down = position(&counts, 1);
        assert!(down as Millis * LOOK_MS <= 6 * DISK_PATIENCE_MS);
        assert!(counts[down..].iter().all(|count| *count == 1));
    }

    #[test]
    fn a_disk_that_was_only_busy_for_a_moment_soon_gives_the_streams_back() {
        let counts = run(auto(), 32, 30_000, |now| now < 1_000, |_| 0);
        assert_eq!(counts.iter().min(), Some(&16));
        let back = position(&counts[1..], 32) + 1;
        assert!(back as Millis * LOOK_MS <= 2 * DISK_PATIENCE_MS + DISK_RECOVER_MS);
        assert_eq!(counts.last(), Some(&32));
    }

    #[test]
    fn keeping_up_below_the_cap_says_nothing_about_it_so_the_cap_stays() {
        let mut controller = auto();
        let mut tick = |now, streams, spare_work| {
            let disk = if now <= DISK_PATIENCE_MS {
                reads(DiskReading::Behind, 0)
            } else {
                reads(DiskReading::KeepingUp, DISK_PATIENCE_MS)
            };
            look_with(
                &mut controller,
                now,
                &[network("a", streams)],
                spare_work,
                disk,
            )
        };
        assert_eq!(tick(DISK_PATIENCE_MS, 32, 1000), [retire("a", 16)]);
        // Few blocks left to fetch keep it at 3 while the disk keeps up; then more are waiting.
        assert_eq!(tick(DISK_PATIENCE_MS + DISK_RECOVER_MS, 3, 0), []);
        assert_eq!(
            tick(DISK_PATIENCE_MS + DISK_RECOVER_MS + 1, 6, 1000),
            [add("a", 6)]
        );
        // Back at the cap, it has to keep up there before the cap rises.
        let back = DISK_PATIENCE_MS + DISK_RECOVER_MS + 2;
        assert_eq!(tick(back, 16, 1000), []);
        assert_eq!(tick(back + DISK_RECOVER_MS, 16, 1000), [add("a", 16)]);
    }

    #[test]
    fn a_disk_cut_leaves_a_server_ceiling_and_its_pace_alone() {
        let counts = run(
            auto(),
            32,
            60_000,
            |now| (500..2_000).contains(&now),
            |now| if now == 0 { 2 } else { 0 },
        );
        // Back at the 30 the server allowed at the disk's pace, and only from there on to more.
        assert_eq!(counts.iter().min(), Some(&8));
        let climb = &counts[position(&counts, 8)..];
        let back = position(climb, 30);
        assert!(back as Millis * LOOK_MS >= DISK_RECOVER_MS);
        assert!(climb[..back].iter().all(|count| *count < 30));
        assert_eq!(counts.last(), Some(&32));
    }

    #[test]
    fn a_refusal_at_the_moment_the_disk_cuts_still_counts() {
        let counts = run(
            auto(),
            32,
            60_000,
            |now| now < 2_000,
            |now| if now == DISK_PATIENCE_MS { 5 } else { 0 },
        );
        assert_eq!(counts.iter().min(), Some(&4));
        // On the way back up it stops at the 27 that were left, before it tries more.
        let climb = &counts[position(&counts, 4)..];
        let back = position(climb, 27);
        assert!(climb[..back].iter().all(|count| *count < 27));
        assert_eq!(counts.last(), Some(&32));
    }

    #[test]
    fn a_disk_behind_only_now_and_then_neither_cuts_nor_raises() {
        // Behind long enough for one cut, then every other look.
        let counts = run(
            auto(),
            32,
            60_000,
            |now| now <= DISK_PATIENCE_MS || (now / LOOK_MS) % 2 == 1,
            |_| 0,
        );
        let cut = (DISK_PATIENCE_MS / LOOK_MS) as usize;
        assert!(counts[cut..].iter().all(|count| *count == 16));
    }

    #[test]
    fn the_disk_cuts_every_network_together() {
        assert_eq!(
            look_with(
                &mut auto(),
                DISK_PATIENCE_MS,
                &[network("a", 8), network("b", 8)],
                0,
                reads(DiskReading::Behind, 0),
            ),
            [retire("a", 4), retire("b", 4)]
        );
    }

    #[test]
    fn the_disk_leaves_a_count_the_user_picked_alone() {
        let counts = run(picked(4), 4, 30_000, |_| true, |_| 0);
        assert!(counts.iter().all(|count| *count == 4));
    }

    // --- ported from concurrency.spec.ts: disk watch ---

    #[test]
    fn reads_the_download_as_a_whole_by_the_clock() {
        let mut watch = DiskWatch::new();
        watch.landed(0);
        watch.sample(0, 8, 5);
        assert_eq!(watch.snapshot().reading, DiskReading::Behind);
        watch.sample(400, 8, 6);
        assert_eq!(watch.lasted(DiskReading::Behind, 400), 400);
        // Held, but nothing has landed for a while: a stalled disk isn't judged.
        watch.sample(DISK_STALLED_MS, 8, 8);
        assert_eq!(watch.snapshot().reading, DiskReading::Unknown);
        // Half held is not most.
        watch.landed(2_000);
        watch.sample(2_000, 8, 4);
        assert_eq!(watch.snapshot().reading, DiskReading::KeepingUp);
        assert_eq!(watch.lasted(DiskReading::Behind, 2_000), 0);
    }

    // --- new ---

    #[test]
    fn a_disk_that_never_took_a_write_is_not_judged() {
        let mut watch = DiskWatch::new();
        watch.sample(0, 8, 8);
        assert_eq!(watch.snapshot().reading, DiskReading::Unknown);
        // Nor is one with nothing to write.
        watch.landed(0);
        watch.sample(0, 0, 0);
        assert_eq!(watch.snapshot().reading, DiskReading::Unknown);
        watch.sample(10, 8, 8);
        assert_eq!(watch.snapshot(), reads(DiskReading::Behind, 10).unwrap());
        watch.reset();
        assert_eq!(watch.snapshot(), DiskSnapshot::default());
    }

    #[test]
    fn every_download_has_the_whole_auto_limit_to_itself() {
        let mut downloads = [auto(), auto(), auto()];
        let mut streams = [8; 3];
        for _ in 0..5 {
            for (controller, streams) in downloads.iter_mut().zip(&mut streams) {
                for action in look(controller, 0, &[network("a", *streams)]) {
                    let Action::Add { count, .. } = action else {
                        panic!("nothing should retire")
                    };
                    *streams += count;
                }
            }
        }
        assert_eq!(streams, [32; 3]);
        // One download's refusals say nothing about another's.
        look(&mut downloads[0], 0, &[refusing("a", 32, 30, 2)]);
        assert_eq!(downloads[0].limit(&"a".into()), 30);
        assert_eq!(downloads[1].limit(&"a".into()), 32);
    }

    #[test]
    fn a_pick_goes_straight_to_its_count_up_to_128() {
        for count in [1, 4, 64, 128] {
            let mut controller = picked(count);
            assert_eq!(controller.limit(&"a".into()), count);
            if count > 1 {
                assert_eq!(
                    look(&mut controller, 0, &[network("a", 1)]),
                    [add("a", count - 1)]
                );
            }
            assert_eq!(look(&mut controller, 0, &[network("a", count)]), []);
        }
    }

    #[test]
    fn impossible_counts_and_times_do_not_panic() {
        let mut controller = auto();
        let most = u32::MAX;
        let odd = [
            refusing("a", 2, 1, most),
            network("b", most),
            network("c", 0),
        ];
        let behind = reads(DiskReading::Behind, Millis::MAX);
        look_with(&mut controller, Millis::MAX, &odd, usize::MAX, behind);
        // The server is left one stream however many it refused.
        assert_eq!(controller.limit(&"a".into()), 1);
        // The clock went backwards: nothing has lasted.
        assert_eq!(
            look_with(&mut controller, 0, &odd[1..2], usize::MAX, behind),
            [retire("b", most - MAX)]
        );
        let mut watch = DiskWatch::new();
        watch.landed(Millis::MAX);
        watch.sample(Millis::MAX, most, most);
        assert_eq!(watch.lasted(DiskReading::Behind, 0), 0);
    }

    /// From 0 to `max`, included.
    fn up_to(random: &mut Random, max: u32) -> u32 {
        random.within(0, u64::from(max)) as u32
    }

    #[test]
    fn random_downloads_keep_the_rules() {
        for seed in 0..400 {
            let mut random = Random(seed);
            let choice = match up_to(&mut random, 2) {
                0 => Streams::fixed(1 + up_to(&mut random, 127)).unwrap(),
                _ => Streams::Auto,
            };
            let max = choice.picked().unwrap_or(MAX);
            let mut controller = ConcurrencyController::new(choice, AutoStreams::default());
            let mut twin = controller.clone();
            let mut watch = DiskWatch::new();
            let mut streams: Vec<u32> = (0..=up_to(&mut random, 3))
                .map(|_| 1 + up_to(&mut random, 7))
                .collect();
            let mut now = 0;

            for _ in 0..300 {
                now += u64::from(up_to(&mut random, 5_000));
                let networks: Vec<NetworkSnapshot> = streams
                    .iter()
                    .enumerate()
                    .map(|(at, &count)| {
                        let refused = if up_to(&mut random, 9) == 0 {
                            up_to(&mut random, count)
                        } else {
                            0
                        };
                        let missing = u32::from(up_to(&mut random, 4) == 0).min(count);
                        NetworkSnapshot {
                            answered: count - missing,
                            ..refusing(
                                &format!("n{at}"),
                                count,
                                up_to(&mut random, count - refused),
                                refused,
                            )
                        }
                    })
                    .collect();
                let writing = streams.iter().sum();
                if up_to(&mut random, 5) > 0 {
                    watch.landed(now);
                }
                watch.sample(now, writing, up_to(&mut random, writing));
                let snapshot = Snapshot {
                    now,
                    networks: &networks,
                    spare_work: up_to(&mut random, 200) as usize,
                    disk: Some(watch.snapshot()),
                };

                let actions = controller.tick(&snapshot);
                assert_eq!(actions, twin.tick(&snapshot), "same input, same answer");

                let mut added = 0;
                let mut last_at = None;
                for action in &actions {
                    let (id, count) = match action {
                        Action::Add { network, count } | Action::Retire { network, count } => {
                            (network, *count)
                        }
                    };
                    let at = networks.iter().position(|n| n.id == *id).unwrap();
                    assert!(last_at < Some(at), "once per network, in the order given");
                    last_at = Some(at);
                    assert!(count >= 1);
                    let before = &networks[at];
                    if let Action::Add { .. } = action {
                        assert_eq!(before.refused, 0);
                        assert!(
                            before.answered == before.streams
                                || (choice != Streams::Auto && mostly_answered(before))
                        );
                        added += count as usize;
                        if choice == Streams::Auto {
                            assert!(count <= before.streams, "at most doubles");
                            assert_eq!(snapshot.disk.unwrap().reading, DiskReading::KeepingUp);
                        }
                        streams[at] += count;
                    } else {
                        streams[at] -= count;
                        assert!(streams[at] >= 1, "never retires the last one");
                    }
                }
                assert!(added <= snapshot.spare_work);
                for (network, &count) in networks.iter().zip(&streams) {
                    let limit = controller.limit(&network.id);
                    assert!((1..=max).contains(&limit));
                    assert!(count <= limit);
                }
                if choice != Streams::Auto {
                    assert_eq!(controller.disk_cap, None);
                }

                // A stream sometimes ends for reasons of its own.
                for count in &mut streams {
                    if up_to(&mut random, 19) == 0 {
                        *count = count.saturating_sub(1);
                    }
                }
            }
        }
    }
}
