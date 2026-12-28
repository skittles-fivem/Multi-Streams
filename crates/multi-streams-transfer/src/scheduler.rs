//! Who should fetch what, decided from a snapshot of the download and nothing else, so every rule
//! here can be checked against exact situations.
//!
//! [`pick_work`] gives a free stream one of three kinds of work:
//!
//! - **primary**: a block nobody is fetching. The normal case, and the only one until the queue
//!   runs dry.
//! - **hedge**: a second attempt at a block someone else is fetching too slowly. Only handed out
//!   once no block is left waiting, so it can never take bandwidth from work that still needs
//!   doing: what it costs is bytes fetched twice at the very end, and what it buys is that one slow
//!   connection can no longer hold the whole download back. Whichever attempt finishes first wins.
//!   It is handed out as soon as it would clearly finish first, and a block whose hedge is stuck
//!   too can be raced again.
//! - **split**: the back half of what an attempt has left, once no block is waiting and racing
//!   wouldn't pay. The attempt stops where the split begins, so nothing is fetched twice, and the
//!   free streams at the end of a download share its last blocks rather than watching one
//!   connection each crawl through them. No speeds come into it: the part with the most bytes left
//!   is halved, for as long as both halves stay over the minimum.
//!
//! Splits live only in memory, as parts of a block. A block's progress is still its frontier (see
//! [`multi_streams_types::progress`]). A split's bytes count once the frontier reaches them, so saved progress is
//! unchanged, and a pause or a crash only means fetching them again.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use multi_streams_types::ids::{NetworkId, StreamId};
use multi_streams_types::state::{AttemptKind, BlockStatus, FileBlock, Stream, StreamStatus};

/// One stream's request for a block, or for a part of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptView {
    pub kind: AttemptKind,
    pub stream: StreamId,
    pub network: NetworkId,
    /// When its request was sent.
    pub started_at: Instant,
    /// Since when nothing has come in, though no speed limit kept it from reading.
    pub quiet_since: Instant,
    /// Where its part begins, as an offset into the block.
    pub start: u64,
    /// Where its part stops, exclusive. `None` runs to the end of the block, wherever that is, and
    /// is never split.
    pub end: Option<u64>,
    /// Bytes it has been sent from `start`: past these, its part can still be cut short.
    pub network_received: u64,
    /// Its reader is paused for writes, or its body ended and the writer is flushing: the disk, not
    /// the connection, sets its pace.
    pub write_waiting: bool,
    /// Called off and on its way out: its part is not split.
    pub aborted: bool,
}

/// The attempts at one block, in the order they began.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockAttempts {
    /// The block's index.
    pub block: usize,
    pub attempts: Vec<AttemptView>,
}

/// A stretch of a block, as offsets into it: from `start` up to `end`, exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub start: u64,
    pub end: u64,
}

/// The download as it is now.
#[derive(Debug, Clone, Copy)]
pub struct SchedulerState<'a> {
    /// Each at the place its index says.
    pub blocks: &'a [FileBlock],
    pub streams: &'a [Stream],
    /// The attempts in flight. One entry for each block that has any, in the order the entries were
    /// made: a block that is left without attempts loses its place. The order settles ties.
    pub attempts: &'a [BlockAttempts],
    /// By block index, for a block whose last attempt on some network delivered nothing, that
    /// network.
    pub avoid: &'a BTreeMap<usize, NetworkId>,
    /// By block index, how many hedges it has had so far.
    pub hedges_used: &'a BTreeMap<usize, u32>,
    /// By block index, what splits that have finished or stopped fetched ahead of its frontier.
    pub segments: &'a BTreeMap<usize, Vec<Segment>>,
    /// The disk can't keep up: a hedge or a split would only add writes.
    pub disk_behind: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerPolicy {
    /// A block is only raced once every attempt at it has been going this long: long enough to
    /// have measured a real speed.
    pub hedge_after: Duration,
    /// Bounds the duplicate work on a block whose hedges keep failing.
    pub max_hedges_per_block: u32,
    /// What a new request costs before its first byte arrives (connecting, the server answering),
    /// counted into how long a hedge would take.
    pub startup: Duration,
    /// The least either half of a split may be; `None` splits nothing. Each part is its own
    /// request, so below this the round trip costs more than the split saves.
    pub min_split_bytes: Option<NonZeroU64>,
}

impl Default for SchedulerPolicy {
    fn default() -> Self {
        Self {
            hedge_after: Duration::from_secs(2),
            max_hedges_per_block: 2,
            startup: Duration::from_secs(1),
            min_split_bytes: NonZeroU64::new(256 * 1024),
        }
    }
}

/// The free stream that wants work.
#[derive(Debug, Clone, Copy)]
pub struct Requester<'a> {
    pub stream: StreamId,
    pub network: &'a NetworkId,
    /// How fast it fetched its last block, in bytes a second, if it has finished one. Without it, a
    /// block is only raced once its attempts need `hedge_after` more.
    pub speed: Option<f64>,
    /// A speed limit sets the pace over its network. A split would bring nothing sooner, nor would a
    /// hedge unless the holder's connection is dead, and what is fetched twice comes off the limit.
    pub is_held_up: bool,
}

/// What a stream is to do. `block` is the block's index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    Primary {
        block: usize,
    },
    Hedge {
        block: usize,
    },
    /// Fetch only `part` of the block. Whoever is fetching across its start stops there.
    Split {
        block: usize,
        part: Segment,
    },
}

impl Work {
    pub fn block(self) -> usize {
        match self {
            Self::Primary { block } | Self::Hedge { block } | Self::Split { block, .. } => block,
        }
    }

    pub fn kind(self) -> AttemptKind {
        match self {
            Self::Primary { .. } => AttemptKind::Primary,
            Self::Hedge { .. } => AttemptKind::Hedge,
            Self::Split { .. } => AttemptKind::Split,
        }
    }
}

/// What the free stream `who` should fetch, if anything.
pub fn pick_work(
    state: &SchedulerState,
    who: Requester,
    now: Instant,
    policy: &SchedulerPolicy,
) -> Option<Work> {
    if let Some(block) = next_waiting_block(state, who.network) {
        return Some(Work::Primary { block });
    }
    if let Some(gap) = next_gap(state, who.network) {
        return Some(gap);
    }
    // The rest is only for when everything left is already being fetched, and the disk has room for
    // more. A block can still be waiting here: one this network has to leave to another.
    if state.disk_behind || state.blocks.iter().any(is_waiting) {
        return None;
    }
    let hedge = next_hedge(state, who, now, policy).map(|block| Work::Hedge { block });
    if who.is_held_up {
        return hedge;
    }
    hedge.or_else(|| next_split(state, who.network, policy.min_split_bytes?))
}

/// Where an attempt starting `from` bytes into `block` stops: where the next part someone is
/// fetching, or has fetched, begins, or else the end of the block. `None` for a block of unknown
/// length.
pub fn part_end(
    block: &FileBlock,
    attempts: &[AttemptView],
    segments: &[Segment],
    from: u64,
) -> Option<u64> {
    let size = block.size()?;
    let starts = attempts
        .iter()
        .map(|attempt| attempt.start)
        .chain(segments.iter().map(|segment| segment.start));
    Some(
        starts
            .filter(|&start| start > from)
            .fold(size, |end, start| end.min(start)),
    )
}

fn is_waiting(block: &FileBlock) -> bool {
    block.status == BlockStatus::Pending
}

impl<'a> SchedulerState<'a> {
    /// Whether some stream of a network that `fits` is waiting for work.
    fn is_free(&self, fits: impl Fn(&NetworkId) -> bool) -> bool {
        self.streams
            .iter()
            .any(|stream| stream.status == StreamStatus::Pending && fits(&stream.network))
    }

    /// Whether the last attempt at the block on `network` delivered nothing.
    fn avoids(&self, block: usize, network: &NetworkId) -> bool {
        self.avoid.get(&block) == Some(network)
    }

    /// The blocks being fetched, with their attempts.
    fn in_flight(&self) -> impl Iterator<Item = (&'a FileBlock, &'a [AttemptView])> {
        let blocks = self.blocks;
        self.attempts.iter().filter_map(move |entry| {
            let block = blocks.get(entry.block)?;
            (block.index == entry.block && block.status == BlockStatus::Downloading)
                .then_some((block, entry.attempts.as_slice()))
        })
    }

    fn speed_of(&self, stream: StreamId) -> f64 {
        self.streams
            .iter()
            .find(|other| other.id == stream)
            .map_or(0.0, |stream| stream.speed)
    }
}

/// The first waiting block, except that one whose last attempt on this network delivered nothing is
/// left to another network, for as long as a stream there is free to take it. Otherwise a network
/// that isn't answering would be handed the same block again and again, by whichever of its streams
/// asked first, while healthy networks sat idle beside it. With no other network free the block is
/// taken anyway, so it can never be stranded.
fn next_waiting_block(state: &SchedulerState, network: &NetworkId) -> Option<usize> {
    let other_network_free = state.is_free(|other| other != network);
    state
        .blocks
        .iter()
        .find(|block| {
            is_waiting(block) && !(other_network_free && state.avoids(block.index, network))
        })
        .map(|block| block.index)
}

/// A stretch of a block in flight that nobody is fetching, past its frontier: what a split left
/// behind when it stopped early. Taken like a waiting block, and left to another network by one that
/// got nothing from the block.
fn next_gap(state: &SchedulerState, network: &NetworkId) -> Option<Work> {
    let other_network_free = state.is_free(|other| other != network);
    state.in_flight().find_map(|(block, attempts)| {
        if other_network_free && state.avoids(block.index, network) {
            return None;
        }
        // Only behind someone fetching from the frontier: without one, the block goes back to the
        // queue and is taken from there.
        if !attempts.iter().any(|a| a.kind == AttemptKind::Primary) {
            return None;
        }
        let segments = state
            .segments
            .get(&block.index)
            .map_or(&[][..], Vec::as_slice);
        first_gap(block, attempts, segments)
            .filter(|gap| gap.start > block.downloaded())
            .map(|part| Work::Split {
                block: block.index,
                part,
            })
    })
}

/// The first stretch of `block` that isn't in and that nobody is fetching.
fn first_gap(block: &FileBlock, attempts: &[AttemptView], segments: &[Segment]) -> Option<Segment> {
    let size = block.size()?;
    let mut taken = vec![Segment {
        start: 0,
        end: block.downloaded(),
    }];
    taken.extend_from_slice(segments);
    taken.extend(attempts.iter().map(|attempt| Segment {
        start: attempt.start,
        end: attempt.end.unwrap_or(size),
    }));
    taken.sort_by_key(|part| part.start);

    let mut reach = 0;
    for part in taken {
        if part.start > reach {
            // The parts are in order, so this is the first one past the gap.
            let end = part.start.min(size);
            return (reach < end).then_some(Segment { start: reach, end });
        }
        reach = reach.max(part.end);
    }
    (reach < size).then_some(Segment {
        start: reach,
        end: size,
    })
}

/// The block most worth another attempt: the one that will take longest yet, if the requester would
/// clearly beat it. A block is as slow as its fastest attempt.
fn next_hedge(
    state: &SchedulerState,
    who: Requester,
    now: Instant,
    policy: &SchedulerPolicy,
) -> Option<usize> {
    let mut slowest: Option<(usize, f64)> = None;
    for (block, attempts) in state.in_flight() {
        let Some(eta) = hedge_eta(state, block, attempts, who, now, policy) else {
            continue;
        };
        // The first one stays on a tie.
        if slowest.is_none_or(|(_, latest)| eta > latest) {
            slowest = Some((block.index, eta));
        }
    }
    slowest.map(|(block, _)| block)
}

/// How many seconds `block` still needs, if it is worth `who` racing for it. Infinite when nobody
/// at it is receiving anything.
fn hedge_eta(
    state: &SchedulerState,
    block: &FileBlock,
    attempts: &[AttemptView],
    who: Requester,
    now: Instant,
    policy: &SchedulerPolicy,
) -> Option<f64> {
    let size = block.size()?;
    if attempts.iter().any(|attempt| attempt.stream == who.stream) {
        return None;
    }
    // What is raced is the part fetched from the block's frontier; any split ahead of it goes on by
    // itself.
    let racing = || attempts.iter().filter(|a| a.kind != AttemptKind::Split);
    // Nothing to race if its holder let go: the block goes back to the queue instead.
    let primary = racing().find(|a| a.kind == AttemptKind::Primary)?;
    let hedges = state.hedges_used.get(&block.index).copied();
    if hedges.unwrap_or(0) >= policy.max_hedges_per_block {
        return None;
    }
    // A network that got nothing from this block won't do better on a second try.
    if state.avoids(block.index, who.network) {
        return None;
    }
    // Speeds only mean something once every attempt has been going a while. And a holder waiting on
    // its writer is as slow as the disk, which another attempt can't beat.
    if racing().any(|attempt| {
        attempt.write_waiting
            || now.saturating_duration_since(attempt.started_at) < policy.hedge_after
    }) {
        return None;
    }
    // Under a speed limit a slow one is only waiting its turn. One that has gone quiet isn't.
    let is_quiet = |attempt: &AttemptView| {
        now.saturating_duration_since(attempt.quiet_since) >= policy.hedge_after
    };
    if who.is_held_up && !racing().all(is_quiet) {
        return None;
    }

    let remaining = primary
        .end
        .unwrap_or(size)
        .checked_sub(block.downloaded())
        .filter(|&bytes| bytes > 0)? as f64;
    let eta = racing()
        .map(|attempt| state.speed_of(attempt.stream))
        // A holder that has gone quiet has no finish time at all.
        .filter(|&speed| speed > 0.0)
        .map(|speed| remaining / speed)
        .fold(f64::INFINITY, f64::min);
    // Worth it only if the requester would finish in under half that time. One whose speed isn't
    // known yet races a block that needs at least hedge_after more.
    let bar = match who.speed.filter(|&speed| speed > 0.0) {
        Some(speed) => 2.0 * (policy.startup.as_secs_f64() + remaining / speed),
        None => policy.hedge_after.as_secs_f64(),
    };
    if eta < bar {
        return None;
    }

    // The holders' network may be what is slow, so a stream on another network gets the first go,
    // unless none of those would take it either.
    let holds = |network: &NetworkId| racing().any(|attempt| attempt.network == *network);
    if holds(who.network)
        && state.is_free(|other| !holds(other) && !state.avoids(block.index, other))
    {
        return None;
    }
    Some(eta)
}

/// The back half of the part with the most bytes left, if both halves are at least `min` bytes.
///
/// A part being raced is left whole: both racers would have to be cut short. So is one whose holder
/// is waiting on its writer: the disk sets its pace, not the connection, so a second request can't
/// finish it sooner. And its reader has stopped while the server goes on sending, so the bytes after
/// what it has read may already be on their way, all the way to the end of its part: cut there, they
/// would arrive only to be dropped, and be fetched again by the split.
fn next_split(state: &SchedulerState, network: &NetworkId, min: NonZeroU64) -> Option<Work> {
    let least = min.get().checked_mul(2)?;
    let mut largest: Option<(u64, Work)> = None;
    for (block, attempts) in state.in_flight() {
        let Some(size) = block.size() else { continue };
        // A network that got nothing from this block won't do better on a part of it.
        if state.avoids(block.index, network) {
            continue;
        }
        let raced = attempts.iter().any(|a| a.kind == AttemptKind::Hedge);
        for attempt in attempts {
            if attempt.aborted
                || attempt.write_waiting
                || (raced && attempt.kind != AttemptKind::Split)
            {
                continue;
            }
            let Some(end) = attempt.end.map(|end| end.min(size)) else {
                continue;
            };
            let reached = attempt.start.saturating_add(attempt.network_received);
            let left = end.saturating_sub(reached);
            // The first one stays on a tie.
            if left >= least && largest.is_none_or(|(most, _)| left > most) {
                let start = reached + left / 2;
                let work = Work::Split {
                    block: block.index,
                    part: Segment { start, end },
                };
                largest = Some((left, work));
            }
        }
    }
    largest.map(|(_, work)| work)
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;
    use multi_streams_types::state::{ByteRange, Claim};

    const LENGTH: u64 = 1000;
    const POLICY: SchedulerPolicy = SchedulerPolicy {
        hedge_after: Duration::from_secs(5),
        max_hedges_per_block: 2,
        startup: Duration::from_secs(1),
        min_split_bytes: None,
    };
    /// Halves down to 100 bytes a side.
    const SPLIT: SchedulerPolicy = SchedulerPolicy {
        min_split_bytes: NonZeroU64::new(100),
        ..POLICY
    };

    use AttemptKind::{Hedge, Primary, Split};
    use BlockStatus::{Completed, Downloading, Pending};

    /// A stream's status, whatever block it is on: the scheduler goes by the attempts for that.
    const BUSY: StreamStatus = StreamStatus::Downloading(Claim {
        block: 0,
        kind: Primary,
    });
    const FREE: StreamStatus = StreamStatus::Pending;

    fn block(index: usize, status: BlockStatus, bytes: u64) -> FileBlock {
        let range = ByteRange::with_size(index as u64 * LENGTH, LENGTH).unwrap();
        let mut block = FileBlock::new(index, range);
        block.status = status;
        block.progress.credit(&NetworkId::from("a"), bytes);
        block
    }

    fn open_block(bytes: u64) -> FileBlock {
        let mut block = block(0, Downloading, bytes);
        block.range = ByteRange::open(0);
        block
    }

    fn stream(id: u32, network: &str, status: StreamStatus, speed: f64) -> Stream {
        Stream {
            status,
            speed,
            ..Stream::new(StreamId(id), network.into())
        }
    }

    /// A download the scheduler can be asked about, at a moment of its own.
    #[derive(Clone)]
    struct Situation {
        now: Instant,
        blocks: Vec<FileBlock>,
        streams: Vec<Stream>,
        attempts: Vec<BlockAttempts>,
        avoid: BTreeMap<usize, NetworkId>,
        hedges_used: BTreeMap<usize, u32>,
        segments: BTreeMap<usize, Vec<Segment>>,
        disk_behind: bool,
        is_held_up: bool,
    }

    impl Situation {
        fn new(blocks: Vec<FileBlock>, streams: Vec<Stream>) -> Self {
            Self {
                // Only an origin to count from: far enough on for attempts to have begun before it.
                now: Instant::now() + Duration::from_secs(100),
                blocks,
                streams,
                attempts: Vec::new(),
                avoid: BTreeMap::new(),
                hedges_used: BTreeMap::new(),
                segments: BTreeMap::new(),
                disk_behind: false,
                is_held_up: false,
            }
        }

        /// Adds an attempt at the whole of a block, begun 10 s ago.
        fn attempt(self, block: usize, stream: u32, network: &str, kind: AttemptKind) -> Self {
            self.attempt_with(block, stream, network, kind, |_| {})
        }

        /// Adds an attempt at `start..end` of a block, `received` bytes in.
        fn part(
            self,
            block: usize,
            stream: u32,
            (start, end): (u64, u64),
            received: u64,
            kind: AttemptKind,
        ) -> Self {
            self.attempt_with(block, stream, "a", kind, |attempt| {
                attempt.start = start;
                attempt.end = Some(end);
                attempt.network_received = received;
            })
        }

        fn attempt_with(
            mut self,
            block: usize,
            stream: u32,
            network: &str,
            kind: AttemptKind,
            change: impl FnOnce(&mut AttemptView),
        ) -> Self {
            let mut attempt = AttemptView {
                kind,
                stream: StreamId(stream),
                network: network.into(),
                started_at: self.now - Duration::from_secs(10),
                quiet_since: self.now,
                start: 0,
                end: None,
                network_received: 0,
                write_waiting: false,
                aborted: false,
            };
            change(&mut attempt);
            match self.attempts.iter_mut().find(|entry| entry.block == block) {
                Some(entry) => entry.attempts.push(attempt),
                None => self.attempts.push(BlockAttempts {
                    block,
                    attempts: vec![attempt],
                }),
            }
            self
        }

        /// Changes the last attempt added.
        fn but(mut self, change: impl FnOnce(&mut AttemptView)) -> Self {
            let entry = self.attempts.last_mut().unwrap();
            change(entry.attempts.last_mut().unwrap());
            self
        }

        fn avoid(mut self, block: usize, network: &str) -> Self {
            self.avoid.insert(block, network.into());
            self
        }

        fn hedges_used(mut self, block: usize, hedges: u32) -> Self {
            self.hedges_used.insert(block, hedges);
            self
        }

        fn segment(mut self, block: usize, start: u64, end: u64) -> Self {
            let segments = self.segments.entry(block).or_default();
            segments.push(Segment { start, end });
            self
        }

        fn blocks(mut self, blocks: Vec<FileBlock>) -> Self {
            self.blocks = blocks;
            self
        }

        fn streams(mut self, streams: Vec<Stream>) -> Self {
            self.streams = streams;
            self
        }

        fn held_up(mut self) -> Self {
            self.is_held_up = true;
            self
        }

        fn disk_behind(mut self) -> Self {
            self.disk_behind = true;
            self
        }

        fn ask(
            &self,
            id: u32,
            network: &str,
            speed: Option<f64>,
            policy: &SchedulerPolicy,
        ) -> Option<Work> {
            let state = SchedulerState {
                blocks: &self.blocks,
                streams: &self.streams,
                attempts: &self.attempts,
                avoid: &self.avoid,
                hedges_used: &self.hedges_used,
                segments: &self.segments,
                disk_behind: self.disk_behind,
            };
            let who = Requester {
                stream: StreamId(id),
                network: &network.into(),
                speed,
                is_held_up: self.is_held_up,
            };
            pick_work(&state, who, self.now, policy)
        }

        fn pick(&self, id: u32, network: &str) -> Option<Work> {
            self.ask(id, network, None, &POLICY)
        }

        fn split(&self) -> Option<Work> {
            self.ask(9, "a", Some(100.0), &SPLIT)
        }
    }

    fn primary(block: usize) -> Option<Work> {
        Some(Work::Primary { block })
    }

    fn hedge(block: usize) -> Option<Work> {
        Some(Work::Hedge { block })
    }

    fn split(block: usize, start: u64, end: u64) -> Option<Work> {
        Some(Work::Split {
            block,
            part: Segment { start, end },
        })
    }

    // --- e2e/scheduler.spec.ts, taking the next block ---

    #[test]
    fn takes_the_first_waiting_block() {
        let blocks = vec![
            block(0, Completed, 0),
            block(1, Downloading, 0),
            block(2, Pending, 0),
            block(3, Pending, 0),
        ];
        assert_eq!(Situation::new(blocks, vec![]).pick(9, "a"), primary(2));
    }

    #[test]
    fn nothing_waiting_and_nothing_to_race_nothing_to_do() {
        let blocks = vec![block(0, Completed, 0), block(1, Completed, 0)];
        assert_eq!(Situation::new(blocks, vec![]).pick(9, "a"), None);
    }

    #[test]
    fn a_block_a_network_got_nothing_from_goes_to_another_network_that_is_free() {
        let s = Situation::new(
            vec![block(0, Pending, 0), block(1, Pending, 0)],
            vec![stream(0, "a", FREE, 0.0), stream(1, "b", FREE, 0.0)],
        )
        .avoid(0, "b");
        // b skips the block it just failed on; a, free at the same moment, takes it.
        assert_eq!(s.pick(1, "b"), primary(1));
        assert_eq!(s.pick(0, "a"), primary(0));
    }

    #[test]
    fn but_takes_it_back_when_no_other_network_is_free_so_it_cannot_be_stranded() {
        let s = Situation::new(
            vec![block(0, Pending, 0)],
            vec![
                stream(0, "a", BUSY, 0.0),
                stream(1, "a", StreamStatus::Retrying, 0.0),
                stream(2, "b", FREE, 0.0),
            ],
        )
        .avoid(0, "b");
        assert_eq!(s.pick(2, "b"), primary(0));
    }

    #[test]
    fn another_network_being_free_only_matters_for_the_network_that_failed() {
        let s = Situation::new(
            vec![block(0, Pending, 0)],
            vec![stream(0, "a", FREE, 0.0), stream(1, "b", FREE, 0.0)],
        )
        .avoid(0, "b");
        assert_eq!(s.pick(0, "a"), primary(0));
    }

    #[test]
    fn never_a_deadlock_with_a_block_waiting_and_a_stream_idle_some_idle_stream_takes_it() {
        let networks = ["a", "b", "c"];
        let statuses = [FREE, BUSY, StreamStatus::Retrying, StreamStatus::Paused];
        let mut checked = 0;
        for seed in 0..2000 {
            let mut random = Random(seed);
            let blocks: Vec<_> = (0..=random.below(8) as usize)
                .map(|i| block(i, random.one_of(&[Pending, Downloading, Completed]), 0))
                .collect();
            let streams: Vec<_> = (0..=random.below(8) as u32)
                .map(|id| stream(id, random.one_of(&networks), random.one_of(&statuses), 0.0))
                .collect();
            let mut s = Situation::new(blocks, streams);
            for _ in 0..random.below(9) {
                s = s.avoid(random.below(8) as usize, random.one_of(&networks));
            }
            let idle: Vec<_> = s.streams.iter().filter(|c| c.status == FREE).collect();
            if idle.is_empty() || !s.blocks.iter().any(is_waiting) {
                continue;
            }
            checked += 1;
            assert!(
                idle.iter().any(|c| matches!(
                    s.pick(c.id.0, c.network.as_str()),
                    Some(Work::Primary { .. })
                )),
                "seed {seed}"
            );
        }
        assert!(checked > 500, "{checked}");
    }

    // --- e2e/scheduler.spec.ts, racing a slow block ---

    /// Block 0 is 1000 bytes with 200 done, held by stream 0 on network a at `speed`.
    fn laggard(speed: f64) -> Situation {
        unheld(speed).attempt(0, 0, "a", Primary)
    }

    /// The same, without the attempt.
    fn unheld(speed: f64) -> Situation {
        Situation::new(
            vec![block(0, Downloading, 200), block(1, Completed, 0)],
            vec![stream(0, "a", BUSY, speed), stream(1, "a", FREE, 0.0)],
        )
    }

    #[test]
    fn a_free_stream_races_the_block_whose_holder_needs_longest() {
        // 800 bytes left at 10 B/s: 80 s to go, against a 5 s threshold.
        assert_eq!(laggard(10.0).pick(1, "a"), hedge(0));
    }

    #[test]
    fn a_holder_that_has_gone_quiet_has_no_finish_time_so_it_is_raced() {
        assert_eq!(laggard(0.0).pick(1, "a"), hedge(0));
    }

    #[test]
    fn but_one_quiet_because_its_writer_is_full_is_as_slow_as_the_disk_so_it_is_left_alone() {
        let s = laggard(0.0).but(|held| held.write_waiting = true);
        assert_eq!(s.pick(1, "a"), None);
    }

    #[test]
    fn a_holder_about_to_finish_is_left_alone() {
        // 800 bytes left at 1000 B/s: 0.8 s.
        assert_eq!(laggard(1000.0).pick(1, "a"), None);
    }

    #[test]
    fn the_threshold_is_the_finish_time_not_the_speed_a_slow_holder_nearly_done_is_left_alone() {
        // 10 bytes left at 10 B/s: 1 s.
        let s = laggard(10.0).blocks(vec![block(0, Downloading, 990), block(1, Completed, 0)]);
        assert_eq!(s.pick(1, "a"), None);
    }

    #[test]
    fn a_holder_that_has_only_just_started_has_no_measured_speed_yet_so_it_is_left_alone() {
        let s = laggard(0.0);
        let just_now = s.now - Duration::from_secs(1);
        let s = s.but(|held| held.started_at = just_now);
        assert_eq!(s.pick(1, "a"), None);
    }

    #[test]
    fn never_while_any_block_is_still_waiting_a_hedge_must_not_take_work_from_the_queue() {
        let s = laggard(0.0).blocks(vec![block(0, Downloading, 200), block(1, Pending, 0)]);
        assert_eq!(s.pick(1, "a"), primary(1));
        // A stream that has to decline the waiting block does not race instead: b sits it out, and
        // a takes the block.
        let avoided = s
            .streams(vec![
                stream(0, "a", BUSY, 0.0),
                stream(1, "b", FREE, 0.0),
                stream(2, "a", FREE, 0.0),
            ])
            .avoid(1, "b");
        assert_eq!(avoided.pick(1, "b"), None);
        assert_eq!(avoided.pick(2, "a"), primary(1));
    }

    #[test]
    fn a_block_whose_hedge_is_stuck_too_is_raced_again_up_to_a_few_over_its_life() {
        let hedged = laggard(0.0)
            .streams(vec![
                stream(0, "a", BUSY, 0.0),
                stream(1, "a", BUSY, 0.0),
                stream(2, "a", FREE, 0.0),
            ])
            .attempt(0, 1, "a", Hedge)
            .hedges_used(0, 1);
        assert_eq!(hedged.pick(2, "a"), hedge(0));
        assert_eq!(laggard(0.0).hedges_used(0, 2).pick(1, "a"), None);
    }

    #[test]
    fn but_not_while_its_hedge_is_doing_fine() {
        // The hedge will be done in 0.8 s: nobody could beat that.
        let hedged = laggard(0.0)
            .streams(vec![
                stream(0, "a", BUSY, 0.0),
                stream(1, "a", BUSY, 1000.0),
                stream(2, "a", FREE, 0.0),
            ])
            .attempt(0, 1, "a", Hedge)
            .hedges_used(0, 1);
        assert_eq!(hedged.pick(2, "a"), None);
    }

    #[test]
    fn a_free_stream_that_has_shown_its_speed_races_as_soon_as_it_would_clearly_finish_first() {
        // 800 bytes left at 200 B/s: 4 s. Under the 5 s a stream of unknown speed waits for, but a
        // stream that fetched its last block at 800 B/s would be done in 1 s + 1 s startup.
        let s = laggard(200.0);
        assert_eq!(s.pick(1, "a"), None);
        assert_eq!(s.ask(1, "a", Some(800.0), &POLICY), hedge(0));
        // Not when it would only finish a little sooner: at 400 B/s it needs 3 s, over half of 4 s.
        assert_eq!(s.ask(1, "a", Some(400.0), &POLICY), None);
    }

    #[test]
    fn a_free_stream_of_unknown_speed_races_a_block_that_needs_at_least_hedge_after_more() {
        // 800 bytes left at 160 B/s: exactly 5 s. At 200 B/s, 4 s: left alone.
        assert_eq!(laggard(160.0).pick(1, "a"), hedge(0));
        assert_eq!(laggard(200.0).pick(1, "a"), None);
    }

    #[test]
    fn a_stream_never_races_its_own_block() {
        assert_eq!(laggard(0.0).pick(0, "a"), None);
    }

    #[test]
    fn a_block_whose_holder_let_go_is_not_raced_it_goes_back_to_the_queue() {
        let s = unheld(0.0)
            .blocks(vec![block(0, Pending, 200), block(1, Completed, 0)])
            .attempt(0, 1, "b", Hedge);
        assert_eq!(s.pick(2, "a"), primary(0));
    }

    #[test]
    fn the_block_with_the_longest_way_to_go_is_raced_first() {
        let s = Situation::new(
            vec![block(0, Downloading, 200), block(1, Downloading, 200)],
            vec![
                stream(0, "a", BUSY, 100.0),
                stream(1, "a", BUSY, 20.0),
                stream(2, "a", FREE, 0.0),
            ],
        )
        .attempt(0, 0, "a", Primary)
        .attempt(1, 1, "a", Primary);
        assert_eq!(s.pick(2, "a"), hedge(1));
    }

    #[test]
    fn a_network_that_got_nothing_from_a_block_is_not_sent_to_race_it() {
        assert_eq!(laggard(0.0).avoid(0, "b").pick(2, "b"), None);
    }

    #[test]
    fn another_network_gets_the_first_go_since_the_holders_network_may_be_what_is_slow() {
        let s = laggard(0.0).streams(vec![
            stream(0, "a", BUSY, 0.0),
            stream(1, "a", FREE, 0.0),
            stream(2, "b", FREE, 0.0),
        ]);
        assert_eq!(s.pick(1, "a"), None); // b is free, and would take it.
        assert_eq!(s.pick(2, "b"), hedge(0));
    }

    #[test]
    fn unless_that_other_network_would_not_take_it_or_none_is_free() {
        let with_b = |status| {
            laggard(0.0).streams(vec![
                stream(0, "a", BUSY, 0.0),
                stream(1, "a", FREE, 0.0),
                stream(2, "b", status, 0.0),
            ])
        };
        // b already got nothing from this block, so it will decline; a must not wait for it.
        assert_eq!(with_b(FREE).avoid(0, "b").pick(1, "a"), hedge(0));
        // b is busy.
        assert_eq!(with_b(BUSY).pick(1, "a"), hedge(0));
    }

    #[test]
    fn a_block_of_unknown_length_is_never_raced() {
        let s = laggard(0.0).blocks(vec![open_block(200)]);
        assert_eq!(s.pick(1, "a"), None);
    }

    #[test]
    fn whatever_is_chosen_is_real_work_a_waiting_block_or_a_block_still_being_fetched() {
        let networks = ["a", "b"];
        let (mut primaries, mut hedges) = (0, 0);
        for seed in 0..4000 {
            let mut random = Random(seed);
            let count = 1 + random.below(6) as usize;
            // Mostly without waiting blocks, or there would hardly be a race.
            let statuses: &[BlockStatus] = random.one_of(&[
                &[Pending, Downloading, Completed][..],
                &[Downloading, Completed][..],
            ]);
            let blocks: Vec<_> = (0..count)
                .map(|i| block(i, random.one_of(statuses), random.below(LENGTH + 1)))
                .collect();
            let mut s = Situation::new(blocks, vec![]);
            for i in 0..count {
                let network = random.one_of(&networks);
                let id = i as u32;
                s.streams
                    .push(stream(id, network, BUSY, random.below(501) as f64));
                if s.blocks[i].status != Downloading {
                    continue;
                }
                let started_at = s.now - Duration::from_millis(random.below(20_001));
                s = s.attempt_with(i, id, network, Primary, |held| held.started_at = started_at);
                if random.below(2) == 0 {
                    s = s.attempt(i, id, "b", Hedge);
                }
            }
            let network = random.one_of(&networks);
            s.streams.push(stream(99, network, FREE, 0.0));

            let Some(work) = s.pick(99, network) else {
                continue;
            };
            let chosen = &s.blocks[work.block()];
            if work.kind() == Primary {
                primaries += 1;
                assert_eq!(chosen.status, Pending);
            } else {
                hedges += 1;
                assert_eq!(work.kind(), Hedge, "seed {seed}");
                assert!(!s.blocks.iter().any(is_waiting));
                assert_eq!(chosen.status, Downloading);
                let entry = s.attempts.iter().find(|e| e.block == chosen.index);
                let held = &entry.unwrap().attempts;
                assert!(held.iter().any(|a| a.kind == Primary));
                assert!(held.iter().all(|a| a.stream != StreamId(99)));
            }
        }
        assert!(primaries > 200 && hedges > 200, "{primaries} {hedges}");
    }

    #[test]
    fn no_racing_while_the_disk_is_behind_and_racing_resumes_once_it_keeps_up() {
        let s = Situation::new(
            vec![block(0, Downloading, 0)],
            vec![stream(0, "a", BUSY, 0.0), stream(1, "b", FREE, 0.0)],
        )
        .attempt(0, 0, "a", Primary);
        assert_eq!(s.clone().disk_behind().pick(1, "b"), None);
        assert_eq!(s.pick(1, "b"), hedge(0));
    }

    #[test]
    fn while_a_limit_holds_its_network_up_a_stream_takes_what_is_free_and_races_and_splits_nothing()
    {
        let s = laggard(0.0);
        assert_eq!(s.pick(1, "a"), hedge(0));
        assert_eq!(s.clone().held_up().pick(1, "a"), None);
        let s = capped().part(0, 0, WHOLE, 0, Primary);
        assert!(s.pick(1, "b").is_some());
        assert_eq!(s.clone().held_up().pick(1, "b"), None);
        let s = laggard(0.0).blocks(vec![block(0, Downloading, 0), block(1, Pending, 0)]);
        assert!(s.held_up().pick(1, "a").is_some());
    }

    #[test]
    fn under_a_limit_only_a_holder_that_has_gone_quiet_is_raced() {
        let quiet_for = |speed, seconds| {
            let s = laggard(speed).held_up();
            let now = s.now;
            s.but(|held| held.quiet_since = now - Duration::from_secs(seconds))
        };
        assert_eq!(quiet_for(0.0, 4).pick(1, "a"), None);
        assert_eq!(quiet_for(0.0, 5).pick(1, "a"), hedge(0));
        // Another is at it already, and gets something.
        let raced = quiet_for(0.0, 5).attempt(0, 2, "a", Hedge);
        assert_eq!(raced.pick(1, "a"), None);
        // Never a split.
        let whole = capped().held_up().part(0, 0, WHOLE, 0, Primary);
        let now = whole.now;
        let whole = whole.but(|held| held.quiet_since = now - Duration::from_secs(9));
        assert_eq!(whole.split(), None);
    }

    // --- e2e/scheduler.spec.ts, splitting what is left ---

    /// Holders as fast as anyone free, as from a server that caps each connection: racing them
    /// wouldn't pay.
    fn capped() -> Situation {
        Situation::new(
            vec![block(0, Downloading, 0), block(1, Downloading, 0)],
            vec![
                stream(0, "a", BUSY, 100.0),
                stream(1, "a", BUSY, 100.0),
                stream(2, "a", BUSY, 100.0),
                stream(9, "a", FREE, 100.0),
            ],
        )
    }

    const WHOLE: (u64, u64) = (0, LENGTH);

    #[test]
    fn a_free_stream_takes_the_back_half_of_the_part_with_the_most_bytes_left() {
        let s = capped()
            .part(0, 0, WHOLE, 600, Primary)
            .part(1, 1, WHOLE, 200, Primary);
        // Block 1 has 800 left, from byte 200: the free stream takes 600-1000.
        assert_eq!(s.split(), split(1, 600, 1000));
    }

    #[test]
    fn a_part_split_off_before_can_be_split_again() {
        let s = capped()
            .part(0, 0, (0, 500), 400, Primary)
            .part(0, 1, (500, 1000), 50, Split);
        assert_eq!(s.split(), split(0, 775, 1000));
    }

    #[test]
    fn no_speeds_come_into_it_a_holder_far_faster_than_the_free_stream_is_still_split() {
        let s = capped()
            .part(0, 0, WHOLE, 0, Primary)
            .streams(vec![stream(0, "a", BUSY, 1e9), stream(9, "a", FREE, 0.0)]);
        assert_eq!(s.split(), split(0, 500, 1000));
    }

    #[test]
    fn nothing_is_split_smaller_than_the_minimum_on_either_side() {
        let at = |received| capped().part(0, 0, WHOLE, received, Primary).split();
        assert_eq!(at(800), split(0, 900, 1000));
        assert_eq!(at(801), None);
    }

    #[test]
    fn never_while_a_block_is_still_waiting_that_comes_first() {
        let s = capped()
            .part(0, 0, WHOLE, 0, Primary)
            .blocks(vec![block(0, Downloading, 0), block(1, Pending, 0)]);
        assert_eq!(s.split(), primary(1));
    }

    #[test]
    fn not_while_the_disk_is_behind() {
        let s = capped().part(0, 0, WHOLE, 0, Primary).disk_behind();
        assert_eq!(s.split(), None);
    }

    #[test]
    fn not_a_block_of_unknown_length() {
        let s = capped()
            .part(0, 0, WHOLE, 0, Primary)
            .blocks(vec![open_block(0)]);
        assert_eq!(s.split(), None);
    }

    #[test]
    fn not_a_part_being_raced_nor_one_on_its_way_out() {
        let s = capped()
            .part(0, 0, WHOLE, 0, Primary)
            .part(0, 1, WHOLE, 0, Hedge)
            .part(1, 2, WHOLE, 0, Primary)
            .but(|attempt| attempt.aborted = true);
        assert_eq!(s.split(), None);
    }

    #[test]
    fn not_a_part_whose_holder_waits_on_its_writer_what_it_has_yet_to_read_may_be_on_its_way() {
        // Held at 500 of 1000: split, the free stream would take 750-1000, which the holder's
        // connection may well have brought in already. The other block, 150 left, can't be halved.
        let s = capped()
            .part(0, 0, WHOLE, 500, Primary)
            .but(|held| held.write_waiting = true)
            .part(1, 1, WHOLE, 850, Primary);
        assert_eq!(s.split(), None);
        // Once its writer takes more, it is split like any other.
        let s = capped().part(0, 0, WHOLE, 500, Primary);
        assert_eq!(s.split(), split(0, 750, 1000));
    }

    #[test]
    fn while_another_block_that_is_just_slow_is_still_split() {
        let s = capped()
            .part(0, 0, WHOLE, 200, Primary)
            .but(|held| held.write_waiting = true)
            .part(1, 1, WHOLE, 500, Primary);
        assert_eq!(s.split(), split(1, 750, 1000));
    }

    #[test]
    fn not_by_a_network_that_got_nothing_from_the_block() {
        let s = capped().part(0, 0, WHOLE, 0, Primary).avoid(0, "a");
        assert_eq!(s.split(), None);
    }

    #[test]
    fn racing_still_comes_first_when_it_would_clearly_pay() {
        let crawling = capped()
            .part(0, 0, WHOLE, 0, Primary)
            .streams(vec![stream(0, "a", BUSY, 1.0), stream(9, "a", FREE, 0.0)]);
        assert_eq!(crawling.split(), hedge(0));
    }

    #[test]
    fn a_race_is_over_what_is_left_of_the_part_from_the_frontier_not_the_whole_block() {
        // 100 bytes left before the split at 500: not worth racing at 30 B/s against a 5 s bar.
        let slow = capped()
            .part(0, 0, (0, 500), 400, Primary)
            .part(0, 1, (500, 1000), 0, Split)
            .blocks(vec![block(0, Downloading, 400)])
            .streams(vec![stream(0, "a", BUSY, 30.0), stream(9, "a", FREE, 0.0)]);
        assert_eq!(slow.pick(9, "a"), None);
    }

    #[test]
    fn what_a_split_left_unfetched_when_it_stopped_is_taken_whole_before_anything_else() {
        // A split of 500-1000 stopped at 700: 700-1000 is nobody's.
        let s = capped()
            .part(0, 0, (0, 500), 100, Primary)
            .blocks(vec![block(0, Downloading, 100)])
            .segment(0, 500, 700)
            .disk_behind();
        assert_eq!(s.split(), split(0, 700, 1000));
    }

    #[test]
    fn a_gap_is_only_looked_for_behind_someone_fetching_from_the_frontier() {
        let s = capped()
            .part(0, 1, (500, 1000), 0, Split)
            .blocks(vec![block(0, Downloading, 100)]);
        // 100-500 is nobody's, but only the split's own part is up for splitting.
        assert_eq!(s.split(), split(0, 750, 1000));
    }

    #[test]
    fn part_end_stops_a_part_where_the_next_one_begins() {
        let b = block(0, Downloading, 100);
        let s = capped().part(0, 1, (600, 1000), 0, Split);
        let attempts = &s.attempts[0].attempts;
        let segment = Segment {
            start: 300,
            end: 400,
        };
        assert_eq!(part_end(&b, attempts, &[segment], 100), Some(300));
        assert_eq!(part_end(&b, attempts, &[], 100), Some(600));
        assert_eq!(part_end(&b, &[], &[], 100), Some(1000));
        assert_eq!(part_end(&open_block(100), &[], &[], 0), None);
    }

    #[test]
    fn whatever_is_handed_out_is_a_stretch_nobody_else_is_fetching_or_has() {
        // Blocks cut into parts at random: each part is held, raced, or already in as a segment.
        let (mut halves, mut gaps) = (0, 0);
        for seed in 0..4000 {
            let mut random = Random(seed);
            let mut s = Situation::new(vec![], vec![stream(99, "a", FREE, 0.0)]);
            let mut raced = Vec::new();
            let mut id = 0;
            for i in 0..=random.below(3) as usize {
                let frontier = random.below(401);
                s.blocks.push(block(i, Downloading, frontier));
                raced.push(random.below(2) == 0);
                let mut bounds = vec![frontier, LENGTH];
                bounds.extend((0..random.below(5)).map(|_| 401 + random.below(599)));
                bounds.sort_unstable();
                bounds.dedup();
                for (k, pair) in bounds.windows(2).enumerate() {
                    let (start, end) = (pair[0], pair[1]);
                    let got = random.below(601).min(end - start);
                    // The part from the frontier is always held.
                    let fate = if k == 0 { 0 } else { random.below(3) };
                    if fate == 0 {
                        let kind = if k == 0 { Primary } else { Split };
                        s = s.part(i, id, (start, end), got, kind);
                        id += 1;
                        if k == 0 && raced[i] {
                            s = s.part(i, id, (start, end), got, Hedge);
                            id += 1;
                        }
                    } else if fate == 1 && got > 0 {
                        s = s.segment(i, start, start + got);
                    }
                }
            }

            // Holders without a speed are always worth racing, so half the time nothing is raced:
            // or no part would ever be halved.
            let policy = SchedulerPolicy {
                max_hedges_per_block: random.below(2) as u32,
                ..SPLIT
            };
            let work = s.ask(99, "a", None, &policy);
            let Some(Work::Split { block, part }) = work else {
                continue;
            };
            assert!(part.start > s.blocks[block].downloaded(), "seed {seed}");
            assert!(part.end > part.start);
            assert!(part.end <= LENGTH);
            // Nothing already in overlaps it.
            for segment in s.segments.get(&block).into_iter().flatten() {
                assert!(segment.end <= part.start || segment.start >= part.end);
            }
            // Whoever is fetching across its start has yet to reach it, by at least the minimum,
            // and isn't being raced; nobody else is fetching any of it.
            let mut crossed = false;
            let entry = s.attempts.iter().find(|entry| entry.block == block);
            for other in &entry.unwrap().attempts {
                let (from, to) = (other.start, other.end.unwrap());
                if from < part.start && to > part.start {
                    crossed = true;
                    assert!(from + other.network_received + 100 <= part.start);
                    assert!(part.end - part.start >= 100);
                    assert_eq!(to, part.end);
                    assert!(other.kind == Split || !raced[block]);
                } else {
                    assert!(to <= part.start || from >= part.end, "seed {seed}");
                }
            }
            if crossed {
                halves += 1;
            } else {
                gaps += 1;
            }
        }
        assert!(halves > 100 && gaps > 100, "{halves} {gaps}");
    }

    // --- new ---

    #[test]
    fn ties_go_to_the_attempts_that_began_first_not_to_the_lowest_block() {
        let two = |policy| {
            capped()
                .part(1, 1, WHOLE, 0, Primary)
                .part(0, 0, WHOLE, 0, Primary)
                .streams(vec![stream(9, "a", FREE, 0.0)])
                .ask(9, "a", None, &policy)
        };
        assert_eq!(two(POLICY), hedge(1));
        let no_hedges = SchedulerPolicy {
            max_hedges_per_block: 0,
            ..SPLIT
        };
        assert_eq!(two(no_hedges), split(1, 500, 1000));
    }

    #[test]
    fn numbers_that_make_no_sense_are_not_a_panic() {
        let values = [0, 1, 500, LENGTH, LENGTH + 1, u64::MAX - 1, u64::MAX];
        let speeds = [0.0, -1.0, 1.0, f64::NAN, f64::INFINITY, f64::MIN_POSITIVE];
        for seed in 0..4000 {
            let mut random = Random(seed);
            let mut s = Situation::new(
                (0..3)
                    // Now and then not at the place its index says.
                    .map(|i| block(i + (random.below(9) / 8) as usize, Downloading, 0))
                    .collect(),
                (0..4)
                    .map(|id| stream(id, "a", BUSY, random.one_of(&speeds)))
                    .collect(),
            );
            for b in &mut s.blocks {
                let bytes = random.one_of(&values);
                b.progress.credit(&"a".into(), bytes);
            }
            for _ in 0..random.below(6) {
                let at = random.below(4) as usize; // There is no block 3.
                let kind = random.one_of(&[Primary, Primary, Hedge, Split]);
                // One that begins after `now`, as when the clocks of two threads are read apart.
                let started_at = s.now + Duration::from_secs(random.below(2)) - POLICY.hedge_after;
                s = s.attempt_with(at, random.below(4) as u32, "a", kind, |attempt| {
                    attempt.started_at = started_at;
                    attempt.start = random.one_of(&values);
                    attempt.end = (random.below(3) > 0).then(|| random.one_of(&values));
                    attempt.network_received = random.one_of(&values);
                });
                s = s.segment(at, random.one_of(&values), random.one_of(&values));
            }
            let policy = SchedulerPolicy {
                min_split_bytes: NonZeroU64::new(random.one_of(&values)),
                ..POLICY
            };
            let work = s.ask(9, "a", Some(random.one_of(&speeds)), &policy);
            if let Some(Work::Split { part, .. }) = work {
                assert!(part.start < part.end && part.end <= LENGTH, "seed {seed}");
            }
        }
    }
}
