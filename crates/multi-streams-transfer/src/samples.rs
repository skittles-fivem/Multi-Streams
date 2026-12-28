//! Which parts of a file on the disk to compare with the server's, to tell whether it still is the
//! same file.

use multi_streams_types::error::Error;
use multi_streams_types::state::FileBlock;

use crate::session::Sample;

const SAMPLE_BYTES: u64 = 16 * 1024;
const MAX_SAMPLES: usize = 12;
/// The golden ratio's share: its multiples, without their whole part, never bunch up.
const STEP: f64 = 0.618_033_988_749_894_9;

/// The parts to read: an offset and a size for each, in order, none over another. Spread evenly
/// over the blocks that have data, and each at another place within its block, since a file with a
/// change in it often is the same wherever a block starts. The last bytes there are always belong
/// to them.
///
/// They make it likely that a change is seen, and prove nothing: one between them isn't.
pub fn pick(blocks: &[FileBlock]) -> Vec<(u64, usize)> {
    let with_data: Vec<_> = blocks.iter().filter(|b| b.downloaded() > 0).collect();
    let mut picked: Vec<(u64, usize)> = Vec::new();
    if with_data.is_empty() {
        return picked;
    }
    // The last first, so that no other takes its place.
    for i in (0..MAX_SAMPLES).rev() {
        let block = with_data[i * with_data.len() / MAX_SAMPLES];
        let size = block.downloaded().min(SAMPLE_BYTES);
        let room = block.downloaded() - size;
        let within = if i == MAX_SAMPLES - 1 {
            room
        } else {
            // Less than `room`, so the cast loses nothing that matters.
            ((i as f64 * STEP).fract() * room as f64) as u64
        };
        let from = block.range.first() + within;
        let is_free = |(other, length): &(u64, usize)| {
            from + size <= *other || *other + *length as u64 <= from
        };
        if picked.iter().all(is_free) {
            picked.push((from, size as usize));
        }
    }
    picked.sort_unstable();
    picked
}

/// Reads them. One that can't be read, or isn't there, is left out. Blocks.
pub fn read(
    parts: &[(u64, usize)],
    read_at: impl Fn(u64, &mut [u8]) -> Result<usize, Error>,
) -> Vec<Sample> {
    let read = |&(offset, size): &(u64, usize)| {
        let mut data = vec![0; size];
        let there = read_at(offset, &mut data).ok()?;
        data.truncate(there);
        (there > 0).then_some(Sample { offset, data })
    };
    parts.iter().filter_map(read).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::layout::plan_blocks;

    #[test]
    fn samples_are_spread_over_the_blocks_that_have_data() {
        let mut blocks = plan_blocks(40 << 20, 1 << 20).unwrap();
        assert_eq!(pick(&blocks), []);
        blocks[3].progress.credit(&"a".into(), 5);
        assert_eq!(pick(&blocks), [(3 << 20, 5)]);
        for block in &mut blocks[8..40] {
            block.progress.credit(&"a".into(), 1 << 20);
        }
        let picked = pick(&blocks);
        let at: Vec<_> = picked.iter().map(|(offset, _)| offset >> 20).collect();
        // 33 blocks: the 0th, 2nd, 5th, 8th, 11th, 13th, 16th, 19th, 22nd, 24th, 27th and 30th.
        assert_eq!(at, [3, 9, 12, 15, 18, 20, 23, 26, 29, 31, 34, 37]);
        assert!(picked[1..].iter().all(|(_, size)| *size == 16 * 1024));
        // And over each block's length, up to its last byte.
        let within = |(offset, _): &(u64, usize)| offset % (1 << 20);
        assert_eq!(picked.last().map(within), Some((1 << 20) - 16 * 1024));
        for quarter in 0..4 {
            let there = |part: &&(u64, usize)| within(part) >> 18 == quarter;
            assert!(picked[1..].iter().any(|part| there(&part)), "{quarter}");
        }
    }

    #[test]
    fn a_single_block_is_sampled_all_over() {
        let mut blocks = plan_blocks(1 << 20, 1 << 20).unwrap();
        blocks[0].progress.credit(&"a".into(), 1 << 20);
        let picked = pick(&blocks);
        assert_eq!(picked[0].0, 0);
        assert_eq!(picked.last(), Some(&((1 << 20) - (16 << 10), 16 << 10)));
        assert!(picked.len() >= 8, "{picked:?}");
        for pair in picked.windows(2) {
            assert!(pair[0].0 + pair[0].1 as u64 <= pair[1].0, "{pair:?}");
        }
        // Too little for two of them.
        let mut blocks = plan_blocks(1 << 20, 1 << 20).unwrap();
        blocks[0].progress.credit(&"a".into(), 20_000);
        assert_eq!(pick(&blocks), [(20_000 - (16 << 10), 16 << 10)]);
    }

    #[test]
    fn a_sample_that_cannot_be_read_is_left_out() {
        let samples = read(&[(0, 4), (10, 4), (20, 4)], |offset, buffer| match offset {
            0 => Err(Error::other("no")),
            10 => {
                buffer.fill(7);
                Ok(2)
            }
            _ => Ok(0),
        });
        assert_eq!(
            samples,
            [Sample {
                offset: 10,
                data: vec![7, 7]
            }]
        );
    }
}
