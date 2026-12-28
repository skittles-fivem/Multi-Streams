//! The blocks of a file and the pieces of a torrent, laid out end to end. How big they are is for
//! whoever plans the download.

use crate::state::{Block, ByteRange, FileBlock, TorrentPiece, UnitStatus};

/// The most blocks [`plan_blocks`] and [`plan_pieces`] lay out: 32 TiB of the largest blocks. The
/// size comes from a server or a file, and an absurd one must fail that download rather than use
/// up the memory every other one needs.
pub const MAX_BLOCKS: u64 = 1 << 22;

/// The blocks a file of `total_bytes` is cut into, none of them started. An unknown size (0) is
/// one block, open-ended to the end of the file.
///
/// `None` when the sizes make no sense: blocks of 0 bytes, or more than [`MAX_BLOCKS`] of them.
pub fn plan_blocks(total_bytes: u64, block_size: u64) -> Option<Vec<FileBlock>> {
    if total_bytes == 0 {
        return Some(vec![Block::new(0, ByteRange::open(0))]);
    }
    tile(total_bytes, block_size)
}

/// A torrent's pieces, none of them started; a torrent of no bytes has none.
///
/// `None` when the sizes make no sense, as for [`plan_blocks`].
pub fn plan_pieces(total_bytes: u64, piece_length: u64) -> Option<Vec<TorrentPiece>> {
    tile(total_bytes, piece_length)
}

/// Fresh blocks of `size` bytes laid end to end over `total` bytes; the last holds the remainder.
fn tile<S: UnitStatus>(total: u64, size: u64) -> Option<Vec<Block<S>>> {
    if size == 0 || total.div_ceil(size) > MAX_BLOCKS {
        return None;
    }
    let mut blocks = Vec::with_capacity(usize::try_from(total.div_ceil(size)).ok()?);
    let mut first = 0;
    while first < total {
        let length = size.min(total - first);
        blocks.push(Block::new(
            blocks.len(),
            ByteRange::with_size(first, length)?,
        ));
        first += length;
    }
    Some(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_torrents_last_piece_holds_the_remainder_and_an_empty_one_has_none() {
        let sizes: Vec<_> = plan_pieces(10, 4)
            .unwrap()
            .iter()
            .map(|piece| piece.size().unwrap())
            .collect();
        assert_eq!(sizes, [4, 4, 2]);
        assert_eq!(plan_pieces(0, 4), Some(vec![]));
    }

    #[test]
    fn sizes_that_make_no_sense_are_refused_without_a_panic() {
        assert_eq!(plan_blocks(1, 0), None);
        assert_eq!(plan_pieces(1, 0), None);
        assert_eq!(plan_blocks(u64::MAX, 1), None);
        assert_eq!(plan_blocks(MAX_BLOCKS + 1, 1), None);
        // Absurd, but one block can still name every byte.
        assert_eq!(plan_blocks(u64::MAX, u64::MAX).map(|b| b.len()), Some(1));
        assert_eq!(plan_blocks(u64::MAX, 1 << 63).map(|b| b.len()), Some(2));
    }
}
