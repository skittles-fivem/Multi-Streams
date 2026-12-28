//! How a download is cut into blocks, and how many streams a network starts on them. Pure, so
//! every rule here can be checked against exact situations. How many streams a network ends up
//! with is decided while the download runs (see [`crate::concurrency`]); the plan only has to
//! leave them enough blocks.

use std::collections::BTreeMap;

use multi_streams_types::state::{MAX_PICKED_STREAMS, StreamCount, Streams};

const MIB: u64 = 1024 * 1024;

/// The largest block. However big the file, a block stays small enough for one stream to finish
/// soon: a racing second attempt re-fetches what is left of a block rather than splitting it (see
/// [`crate::scheduler`]), so the last block's size is how long the slowest connection can hold the
/// download up. Splits share out only what free streams can take over at the very end.
pub const DEFAULT_MAX_BLOCK_BYTES: u64 = 8 * MIB;

/// No block is planned smaller than this: each block is its own request, and below about a
/// megabyte the round trips cost more than splitting the file saves.
pub const MIN_BLOCK_BYTES: u64 = MIB;

/// Streams each network starts with on Auto, as download managers do (IDM, XDM: 8). From there it
/// doubles once they are all receiving (see [`crate::concurrency`]).
pub const START_STREAMS_PER_NETWORK: u32 = 8;

/// The most streams Auto grows a network to (IDM's limit), in each download on its own. Enough for
/// a far server, where TCP holds each connection to a megabyte or so a second; a server that wants
/// fewer says so by refusing.
pub const MAX_STREAMS_PER_NETWORK: u32 = 32;

/// What Auto starts each network with, and how far it goes. The numbers are the web's, unless a
/// protocol whose servers like fewer connections brings its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoStreams {
    pub start: u32,
    pub most: u32,
}

impl Default for AutoStreams {
    fn default() -> Self {
        Self {
            start: START_STREAMS_PER_NETWORK,
            most: MAX_STREAMS_PER_NETWORK,
        }
    }
}

/// Blocks planned per stream a network could grow to. Streams pull blocks as they free up, so a
/// fast network takes more of them, but only if there are more blocks than streams. With one block
/// each, a stream on a slow network would hold its block while the rest sat idle.
const BLOCKS_PER_STREAM: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadPlan {
    /// Bytes per block; the last block holds the remainder. 0 only when the size is unknown.
    pub block_size: u64,
    pub block_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanRequest {
    /// 0 when unknown.
    pub total_bytes: u64,
    /// `false` when the server can't serve byte ranges.
    pub splittable: bool,
    /// The networks it starts on. More can join later; this only sizes the blocks.
    pub network_count: usize,
    /// Tests cut smaller blocks than [`DEFAULT_MAX_BLOCK_BYTES`].
    pub max_block_bytes: Option<u64>,
}

/// Lays `items` out one from each group in turn (a, b, a, b, …), keeping each group's own order.
/// Groups are visited in order of first appearance.
pub fn interleave<T, K: Ord>(
    items: impl IntoIterator<Item = T>,
    group_of: impl Fn(&T) -> K,
) -> Vec<T> {
    // Each group's place among the groups, and how many of its items came by so far.
    let mut groups: BTreeMap<K, (usize, usize)> = BTreeMap::new();
    let mut placed: Vec<((usize, usize), T)> = Vec::new();
    for item in items {
        let next_place = groups.len();
        let (place, seen) = groups.entry(group_of(&item)).or_insert((next_place, 0));
        // An item goes in the round of its place within its group.
        placed.push(((*seen, *place), item));
        *seen += 1;
    }
    placed.sort_by_key(|(at, _)| *at);
    placed.into_iter().map(|(_, item)| item).collect()
}

/// Cuts a download into blocks. They are planned for [`MAX_PICKED_STREAMS`] whatever the download
/// starts with, as the count can be raised at any time and the plan never changes afterwards.
pub fn plan_download(request: &PlanRequest) -> DownloadPlan {
    let total_bytes = request.total_bytes;

    // One request has to carry the whole file.
    if !request.splittable || total_bytes == 0 {
        return DownloadPlan {
            block_size: total_bytes,
            block_count: 1,
        };
    }

    let largest = request
        .max_block_bytes
        .unwrap_or(DEFAULT_MAX_BLOCK_BYTES)
        .max(1);
    let target_blocks = (request.network_count.max(1) as u64)
        .saturating_mul(u64::from(MAX_PICKED_STREAMS) * BLOCKS_PER_STREAM);
    let block_size = total_bytes
        .div_ceil(target_blocks)
        .clamp(MIN_BLOCK_BYTES.min(largest), largest);
    DownloadPlan {
        block_size,
        block_count: total_bytes.div_ceil(block_size),
    }
}

/// Streams to start on each of `network_count` networks joining a download with `waiting` blocks
/// nobody has taken: the count the user picked, or [`AutoStreams::start`]. A stream with no
/// block to claim would only sit idle, so near the end, or on a small file, fewer; but never none,
/// so a network that joins can still race a slow block (see [`crate::scheduler`]).
pub fn starting_streams(
    waiting: usize,
    network_count: usize,
    streams: Streams,
    auto: AutoStreams,
) -> u32 {
    let wanted = streams.picked().unwrap_or(auto.start);
    let per_network = waiting.div_ceil(network_count.max(1));
    wanted
        .min(u32::try_from(per_network).unwrap_or(u32::MAX))
        .max(1)
}

// Every count a download can start with or be planned for can also be picked.
const _: () = assert!(StreamCount::new(START_STREAMS_PER_NETWORK).is_some());
const _: () = assert!(StreamCount::new(MAX_STREAMS_PER_NETWORK).is_some());

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;
    use multi_streams_types::layout::plan_blocks;
    use multi_streams_types::state::ByteRange;

    /// From 1 to `2^bits`, small sizes as likely as big ones.
    fn random_size(random: &mut Random, bits: u64) -> u64 {
        let bits = random.within(0, bits);
        random.within(1, 1 << bits)
    }

    fn splittable(total_bytes: u64, network_count: usize) -> PlanRequest {
        PlanRequest {
            total_bytes,
            splittable: true,
            network_count,
            max_block_bytes: None,
        }
    }

    // --- ported from plan.spec.ts ---

    #[test]
    fn blocks_tile_the_file_exactly_within_the_size_limits() {
        let mut random = Random(1);
        for _ in 0..20_000 {
            let total = random_size(&mut random, 42);
            let plan = plan_download(&splittable(total, random.within(1, 6) as usize));
            assert!(plan.block_size * plan.block_count >= total);
            assert!(plan.block_size * (plan.block_count - 1) < total);
            assert!(plan.block_size >= MIN_BLOCK_BYTES.min(total));
            // However big the file: a bigger file gets more blocks, never bigger ones.
            assert!(plan.block_size <= DEFAULT_MAX_BLOCK_BYTES);
        }
    }

    #[test]
    fn a_joining_network_gets_a_stream_and_never_one_with_no_block_to_claim() {
        let mut random = Random(2);
        for _ in 0..20_000 {
            let waiting = random.within(0, 10_000) as usize;
            let networks = random.within(1, 6) as usize;
            let streams = match random.within(0, 128) as u32 {
                0 => Streams::Auto,
                count => Streams::fixed(count).unwrap(),
            };
            let count = starting_streams(waiting, networks, streams, AutoStreams::default());
            assert!(count >= 1);
            assert!(count <= streams.picked().unwrap_or(START_STREAMS_PER_NETWORK));
            assert!(count <= u32::from(MAX_PICKED_STREAMS));
            // Streams beyond the waiting blocks would idle, except the one each network keeps.
            assert!(count as usize <= waiting.div_ceil(networks).max(1));
        }
    }

    #[test]
    fn a_file_too_small_to_split_is_one_block_and_each_network_still_gets_a_stream() {
        let plan = plan_download(&splittable(300 * 1024, 2));
        assert_eq!(plan.block_count, 1);
        assert_eq!(
            starting_streams(1, 2, Streams::fixed(8).unwrap(), AutoStreams::default()),
            1
        );
    }

    #[test]
    fn a_big_file_has_blocks_enough_for_every_network_to_grow_to_its_limit() {
        let plan = plan_download(&splittable(512 * MIB, 2));
        // Streams added later need waiting blocks to take: two each, at the most every network can
        // have.
        assert!(plan.block_count >= 2 * u64::from(MAX_PICKED_STREAMS) * 2);
    }

    #[test]
    fn a_mid_size_file_is_cut_so_a_fast_network_can_out_pull_a_slow_one() {
        let plan = plan_download(&splittable(12 * MIB, 2));
        // Two 8 MB-ish blocks would pin a third of the file to whichever network is slower.
        assert!(plan.block_count >= 8);
    }

    #[test]
    fn no_range_support_or_unknown_size_one_block() {
        for (total_bytes, splittable) in [(10 * MIB, false), (0, true)] {
            let plan = plan_download(&PlanRequest {
                total_bytes,
                splittable,
                network_count: 3,
                max_block_bytes: None,
            });
            assert_eq!(plan.block_count, 1);
        }
    }

    #[test]
    fn interleave_serves_every_group_before_any_twice_keeping_each_group_in_order() {
        assert_eq!(
            interleave(["a", "a", "a", "b", "b"], |id| *id),
            ["a", "b", "a", "b", "a"]
        );
        // Groups go by first appearance, not by name.
        assert_eq!(interleave(["b", "b", "a"], |id| *id), ["b", "a", "b"]);

        let mut random = Random(3);
        for _ in 0..2_000 {
            let items: Vec<(u64, u64)> = (0..random.within(0, 30))
                .map(|_| (random.within(0, 3), random.next_u64()))
                .collect();
            let out = interleave(items.clone(), |(group, _)| *group);
            assert_eq!(out.len(), items.len());
            let mut lengths = Vec::new();
            for group in 0..=3 {
                let of = |list: &[(u64, u64)]| -> Vec<(u64, u64)> {
                    list.iter().copied().filter(|(g, _)| *g == group).collect()
                };
                assert_eq!(of(&out), of(&items));
                lengths.push(of(&items).len());
            }
            // At any point no group is two ahead of one that still has items to come.
            let mut served = [0; 4];
            for (group, _) in out {
                served[group as usize] += 1;
                for other in 0..4 {
                    assert!(
                        served[other] == lengths[other]
                            || served[group as usize] <= served[other] + 1
                    );
                }
            }
        }
    }

    // --- new ---

    #[test]
    fn planned_blocks_cover_the_file_end_to_end() {
        let mut random = Random(4);
        for _ in 0..300 {
            let total = random_size(&mut random, 34);
            let plan = plan_download(&splittable(total, random.within(1, 6) as usize));
            let blocks = plan_blocks(total, plan.block_size).unwrap();
            assert_eq!(blocks.len() as u64, plan.block_count);
            let mut next = 0;
            for (index, block) in blocks.iter().enumerate() {
                assert_eq!(block.index, index);
                assert_eq!(block.range.first(), next);
                assert_eq!(block.downloaded(), 0);
                assert!(!block.is_done());
                next = block.range.last().unwrap() + 1;
                if index + 1 < blocks.len() {
                    assert_eq!(block.size(), Some(plan.block_size));
                }
            }
            assert_eq!(next, total);
        }
    }

    #[test]
    fn an_unsplittable_file_is_one_bounded_block_and_an_unknown_size_one_open_ended() {
        let plan = plan_download(&PlanRequest {
            splittable: false,
            ..splittable(10 * MIB, 3)
        });
        let blocks = plan_blocks(10 * MIB, plan.block_size).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].size(), Some(10 * MIB));

        let plan = plan_download(&splittable(0, 3));
        let blocks = plan_blocks(0, plan.block_size).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].range, ByteRange::open(0));
    }

    #[test]
    fn a_plan_for_sizes_that_make_no_sense_does_not_panic() {
        let plan = plan_download(&splittable(u64::MAX, usize::MAX));
        assert_eq!(plan.block_size, MIN_BLOCK_BYTES);
        assert_eq!(plan_blocks(u64::MAX, plan.block_size), None);
        let tiny = PlanRequest {
            max_block_bytes: Some(0),
            ..splittable(5, 0)
        };
        assert_eq!(plan_download(&tiny).block_count, 5);
        assert_eq!(
            starting_streams(usize::MAX, 0, Streams::Auto, AutoStreams::default()),
            8
        );
    }

    #[test]
    fn a_pick_starts_with_all_its_streams() {
        for count in [1, 8, 64, 128] {
            let streams = Streams::fixed(count).unwrap();
            assert_eq!(
                starting_streams(1_000, 2, streams, AutoStreams::default()),
                count
            );
        }
        assert_eq!(
            starting_streams(1_000, 2, Streams::Auto, AutoStreams::default()),
            START_STREAMS_PER_NETWORK
        );
    }

    #[test]
    fn a_protocol_can_bring_its_own_numbers() {
        let few = AutoStreams { start: 2, most: 8 };
        assert_eq!(starting_streams(1_000, 1, Streams::Auto, few), 2);
        let picked = Streams::fixed(16).unwrap();
        assert_eq!(starting_streams(1_000, 1, picked, few), 16);
    }
}
