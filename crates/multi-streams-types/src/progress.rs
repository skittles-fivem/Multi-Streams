//! How a block's progress moves, and how the blocks of an unfinished download are saved and
//! rebuilt. HTTP and Telegram blocks, torrent pieces and Usenet articles all use it.
//!
//! A block's progress is its frontier: how much of it, from its first byte, is secured. Near the
//! end of a download two attempts can race for one block, so the frontier is the furthest either
//! has reached, not the sum of what they received.

use crate::ids::NetworkId;
use crate::layout::{plan_blocks, plan_pieces};
use crate::state::{
    Article, ArticleStatus, Block, BlockStatus, FileBlock, TorrentPiece, UnitStatus,
};

// --- moving the frontier ------------------------------------------------------------------------

/// Moves the frontier forward to `position` (a byte offset into the block, stopped at its end),
/// crediting the bytes it gains to `network`. Does nothing if something already got further.
/// Returns the gain.
pub fn advance_block<S: UnitStatus>(
    block: &mut Block<S>,
    network: &NetworkId,
    position: u64,
) -> u64 {
    let next = block.size().map_or(position, |size| position.min(size));
    let gained = next.saturating_sub(block.downloaded());
    block.progress.credit(network, gained)
}

/// Pulls the frontier back to `position`, for bytes that turned out not to be there or a racing
/// attempt that lost. They come off `blamed` first, the network that wrote last, as what is lost
/// is always at the tail. Returns how many bytes it removed.
pub fn retract_block<S: UnitStatus>(
    block: &mut Block<S>,
    position: u64,
    blamed: Option<&NetworkId>,
) -> u64 {
    let excess = block.downloaded().saturating_sub(position);
    block.progress.take_back(excess, blamed)
}

/// Resets every block in progress, and the last `completed` of the completed ones, so that a
/// forced link refresh downloads the region around the boundary again. Returns how many it reset.
pub fn rewind_blocks(blocks: &mut [FileBlock], completed: usize) -> usize {
    let mut left = completed;
    let mut reset = 0;
    for block in blocks.iter_mut().rev() {
        let rewind = if block.is_completed() {
            let within = left > 0;
            left = left.saturating_sub(1);
            within
        } else {
            block.downloaded() > 0 || block.status == BlockStatus::Downloading
        };
        if rewind {
            block.reset();
            reset += 1;
        }
    }
    reset
}

// --- saving -------------------------------------------------------------------------------------

/// How a download's blocks, pieces or articles are saved. Their ranges follow from the plan, so
/// only secured progress is: a torrent piece's unverified bytes are not.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SavedBlocks {
    /// One for each network that delivered anything.
    pub columns: Vec<SavedColumn>,
    /// Every block is complete. Needed where a block's length is unknown (a file of unknown size
    /// is one open-ended block) and so its bytes can't tell.
    pub complete: bool,
}

/// What one network delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedColumn {
    pub network: NetworkId,
    /// The bytes it delivered of each block, by block index. `None` if what was read back isn't a
    /// list of whole numbers. The reader must keep such a column rather than leave it out: without
    /// it, the bytes of the other networks would be put down as all there is.
    pub bytes: Option<Vec<u64>>,
}

/// The progress of `blocks`, each at the place its index says.
pub fn save_blocks<S: UnitStatus>(blocks: &[Block<S>]) -> SavedBlocks {
    let mut columns: Vec<(NetworkId, Vec<u64>)> = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        for (network, bytes) in block.progress.shares() {
            let column = match columns.iter().position(|(id, _)| id == network) {
                Some(column) => column,
                None => {
                    columns.push((network.clone(), vec![0; blocks.len()]));
                    columns.len() - 1
                }
            };
            columns[column].1[index] = bytes;
        }
    }
    SavedBlocks {
        columns: columns
            .into_iter()
            .map(|(network, bytes)| SavedColumn {
                network,
                bytes: Some(bytes),
            })
            .collect(),
        complete: blocks.iter().all(Block::is_completed),
    }
}

// --- restoring ----------------------------------------------------------------------------------

/// The largest number taken from a saved file: the largest whole number the original app could
/// count to, as its files are read too. Anything above it is damage, and refusing it also keeps a
/// block's place in the file plus its progress far from overflowing.
pub const LARGEST_SAVED: u64 = (1 << 53) - 1;

/// How a saved download was cut up, as read back from disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedPlan {
    /// 0 when the size isn't known.
    pub total_bytes: u64,
    /// The size of each block or piece but the last, which holds the rest. 0 for an NZB, whose
    /// articles differ.
    pub unit_bytes: u64,
    /// How many blocks, pieces or articles there were.
    pub units: u64,
}

impl SavedPlan {
    /// Whether it is really in as many units as were counted: checked before any are laid out. An
    /// unknown size, or none, is in `without_size`.
    fn adds_up(self, without_size: u64) -> bool {
        if [self.total_bytes, self.unit_bytes, self.units]
            .iter()
            .any(|number| *number > LARGEST_SAVED)
        {
            return false;
        }
        let units = match self.total_bytes {
            0 => Some(without_size),
            total => (total - 1).checked_div(self.unit_bytes).map(|n| n + 1),
        };
        units == Some(self.units)
    }
}

/// The blocks saved as `saved` for an HTTP or Telegram download planned as `plan`.
///
/// Both are read back from disk, so they are checked like any input: `None` for a plan that
/// doesn't add up, and progress that doesn't fit the plan is dropped. The download then starts its
/// blocks over, rather than trusting bytes it can't account for.
pub fn restore_blocks(plan: SavedPlan, saved: &SavedBlocks) -> Option<Vec<FileBlock>> {
    if !plan.adds_up(1) {
        return None;
    }
    let mut blocks = plan_blocks(plan.total_bytes, plan.unit_bytes)?;
    if fill(&mut blocks, saved) {
        for block in &mut blocks {
            // A block whose size is known tells by its bytes, whatever the flag says.
            if is_full(block) || (saved.complete && block.size().is_none()) {
                block.status = UnitStatus::COMPLETED;
            }
        }
    }
    Some(blocks)
}

/// The pieces saved as `saved` for a torrent planned as `plan`; see [`restore_blocks`]. A piece
/// counts whole or not at all, as only a whole one can be verified. Which pieces are skipped isn't
/// saved here: the choice of files says so again.
pub fn restore_pieces(plan: SavedPlan, saved: &SavedBlocks) -> Option<Vec<TorrentPiece>> {
    if !plan.adds_up(0) {
        return None;
    }
    let mut pieces = plan_pieces(plan.total_bytes, plan.unit_bytes)?;
    if fill(&mut pieces, saved) {
        keep_whole(&mut pieces);
    }
    Some(pieces)
}

/// A Usenet download's articles as planned from its NZB (`planned`, none of them started), with
/// the progress saved for them. An article counts whole or not at all: one that was coming in when
/// the download stopped starts over. A column that doesn't fit is left out, which starts over only
/// the articles it had bytes of.
///
/// `missing` holds the indexes of the articles the server didn't have; any that name no waiting
/// article are ignored. `None` when the NZB doesn't match the download saved, which had
/// `total_bytes` in `articles` articles.
pub fn restore_articles(
    mut planned: Vec<Article>,
    total_bytes: u64,
    articles: u64,
    saved: &SavedBlocks,
    missing: &[u64],
) -> Option<Vec<Article>> {
    let total = planned
        .iter()
        .try_fold(0_u64, |sum, article| sum.checked_add(article.size()?))?;
    if u64::try_from(planned.len()).ok()? != articles || total != total_bytes {
        return None;
    }
    for column in &saved.columns {
        // Its bytes may add up to more than fits; the article then isn't whole, and starts over.
        credit_column(&mut planned, column);
    }
    keep_whole(&mut planned);
    for &index in missing {
        let article = usize::try_from(index).ok().and_then(|i| planned.get_mut(i));
        if let Some(article) = article
            && article.status == ArticleStatus::Pending
        {
            article.status = ArticleStatus::Missing;
        }
    }
    Some(planned)
}

/// Credits all that was saved. If any of it doesn't fit, nothing is credited, and it returns
/// false.
fn fill<S: UnitStatus>(units: &mut [Block<S>], saved: &SavedBlocks) -> bool {
    let fits = saved
        .columns
        .iter()
        .all(|column| credit_column(units, column))
        && units
            .iter()
            .all(|unit| unit.size().is_none_or(|size| unit.downloaded() <= size));
    if !fits {
        units.iter_mut().for_each(Block::reset);
    }
    fits
}

/// Credits what one network delivered. Returns false if the column isn't one for these units, or
/// holds a number no save has, and then credits nothing, or if a unit's bytes add up to more than a `u64` holds.
fn credit_column<S: UnitStatus>(units: &mut [Block<S>], column: &SavedColumn) -> bool {
    let fits = |bytes: &&Vec<u64>| {
        bytes.len() == units.len() && bytes.iter().all(|bytes| *bytes <= LARGEST_SAVED)
    };
    let Some(saved) = column.bytes.as_ref().filter(fits) else {
        return false;
    };
    let mut all = true;
    for (unit, &bytes) in units.iter_mut().zip(saved) {
        all &= unit.progress.credit(&column.network, bytes) == bytes;
    }
    all
}

/// Completes the units that are all there, and starts the others over.
fn keep_whole<S: UnitStatus>(units: &mut [Block<S>]) {
    for unit in units {
        if is_full(unit) {
            unit.status = S::COMPLETED;
        } else {
            unit.reset();
        }
    }
}

fn is_full<S: UnitStatus>(unit: &Block<S>) -> bool {
    unit.size() == Some(unit.downloaded())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ByteRange, PieceStatus};
    use multi_streams_testkit::Random;

    const LENGTH: u64 = 1000;
    const MIB: u64 = 1024 * 1024;

    fn net(id: &str) -> NetworkId {
        NetworkId::from(id)
    }

    fn block_at(index: usize, status: BlockStatus, shares: &[(&str, u64)]) -> FileBlock {
        let range = ByteRange::with_size(index as u64 * LENGTH, LENGTH).unwrap();
        let mut block = FileBlock::new(index, range);
        block.status = status;
        credit(&mut block, shares);
        block
    }

    fn fresh() -> FileBlock {
        block_at(0, BlockStatus::Downloading, &[])
    }

    fn credit<S: UnitStatus>(block: &mut Block<S>, shares: &[(&str, u64)]) {
        for &(network, bytes) in shares {
            block.progress.credit(&net(network), bytes);
        }
    }

    fn shares<S: UnitStatus>(block: &Block<S>) -> Vec<(&str, u64)> {
        let shares = block.progress.shares();
        shares.map(|(id, bytes)| (id.as_str(), bytes)).collect()
    }

    // --- e2e/blockProgress.spec.ts ---

    #[test]
    fn two_attempts_racing_count_only_the_ground_the_furthest_one_covers() {
        let mut block = fresh();
        assert_eq!(advance_block(&mut block, &net("a"), 300), 300);
        assert_eq!(advance_block(&mut block, &net("b"), 200), 0); // Behind: nothing new.
        assert_eq!(advance_block(&mut block, &net("b"), 500), 200); // Only what goes past a.
        assert_eq!(block.downloaded(), 500);
        assert_eq!(shares(&block), [("a", 300), ("b", 200)]);
    }

    #[test]
    fn the_frontier_never_passes_the_blocks_end() {
        let mut block = fresh();
        advance_block(&mut block, &net("a"), LENGTH + 500);
        assert_eq!(block.downloaded(), LENGTH);
    }

    #[test]
    fn retracting_takes_the_bytes_off_the_network_they_came_from_first() {
        let mut block = fresh();
        advance_block(&mut block, &net("a"), 300);
        advance_block(&mut block, &net("b"), 500);
        assert_eq!(retract_block(&mut block, 300, Some(&net("b"))), 200);
        assert_eq!(shares(&block), [("a", 300)]);
    }

    #[test]
    fn however_attempts_advance_and_retract_attribution_adds_up_to_the_frontier() {
        for seed in 0..500 {
            let mut random = Random(seed);
            let mut block = fresh();
            for _ in 0..random.below(41) {
                let network = net(["a", "b", "c"][random.below(3) as usize]);
                let before = block.downloaded();
                if random.below(2) == 0 {
                    let position = random.below(LENGTH + 201);
                    let gained = advance_block(&mut block, &network, position);
                    assert_eq!(block.downloaded(), before.max(position.min(LENGTH)));
                    assert_eq!(block.downloaded() - before, gained);
                } else {
                    let position = random.below(LENGTH + 1);
                    let removed = retract_block(&mut block, position, Some(&network));
                    assert_eq!(block.downloaded(), before.min(position));
                    assert_eq!(before - block.downloaded(), removed);
                }
                let attributed: u64 = shares(&block).iter().map(|(_, bytes)| bytes).sum();
                assert_eq!(attributed, block.downloaded(), "seed {seed}");
                assert!(block.downloaded() <= LENGTH);
            }
        }
    }

    #[test]
    fn rewind_blocks_resets_partial_blocks_and_the_last_n_completed_blocks() {
        let mut blocks: Vec<FileBlock> = (0..6)
            .map(|index| {
                let mut block = match index {
                    0..3 => block_at(index, BlockStatus::Completed, &[("a", LENGTH)]),
                    3 => block_at(index, BlockStatus::Downloading, &[("a", 400)]),
                    _ => block_at(index, BlockStatus::Pending, &[]),
                };
                block.network = (index < 4).then(|| net("a"));
                block
            })
            .collect();
        let before = blocks.clone();

        assert_eq!(rewind_blocks(&mut blocks, 2), 3);
        assert_eq!(blocks[0], before[0]);
        let reset = [1, 2, 3].map(|index| block_at(index, BlockStatus::Pending, &[]));
        assert_eq!(blocks[1..4], reset);
        assert_eq!(blocks[4].status, BlockStatus::Pending);

        // 0 only clears partial blocks; more than there are clears every completed one left.
        assert_eq!(rewind_blocks(&mut blocks, 0), 0);
        assert_eq!(rewind_blocks(&mut blocks, 10), 1);
        assert_eq!(blocks[0].status, BlockStatus::Pending);
    }

    // --- e2e/savedProgress.spec.ts ---

    const PLAN: SavedPlan = SavedPlan {
        total_bytes: 10 * MIB,
        unit_bytes: 4 * MIB,
        units: 3,
    };

    /// A download of `PLAN` with some progress: block 0 done by two networks, block 1 partway.
    fn in_progress() -> Vec<FileBlock> {
        let mut blocks: Vec<FileBlock> = plan_blocks(PLAN.total_bytes, PLAN.unit_bytes).unwrap();
        blocks[0].status = BlockStatus::Completed;
        credit(&mut blocks[0], &[("wifi", 3 * MIB), ("ethernet", MIB)]);
        blocks[1].status = BlockStatus::Downloading;
        credit(&mut blocks[1], &[("wifi", 1000)]);
        blocks
    }

    fn column(network: &str, bytes: &[u64]) -> SavedColumn {
        SavedColumn {
            network: net(network),
            bytes: Some(bytes.to_vec()),
        }
    }

    /// A column that held something other than whole numbers from 0 up.
    fn unreadable(network: &str) -> SavedColumn {
        SavedColumn {
            network: net(network),
            bytes: None,
        }
    }

    fn progress_of<S: UnitStatus>(blocks: &[Block<S>]) -> Vec<(S, u64)> {
        let rows = blocks.iter();
        rows.map(|block| (block.status, block.downloaded()))
            .collect()
    }

    #[test]
    fn what_is_saved_comes_back_progress_attribution_and_which_blocks_are_done() {
        let restored = restore_blocks(PLAN, &save_blocks(&in_progress())).unwrap();
        assert_eq!(
            progress_of(&restored),
            [
                (BlockStatus::Completed, 4 * MIB),
                (BlockStatus::Pending, 1000),
                (BlockStatus::Pending, 0)
            ]
        );
        assert_eq!(shares(&restored[0]), [("wifi", 3 * MIB), ("ethernet", MIB)]);
        let ranges: Vec<_> = restored
            .iter()
            .map(|block| (block.index, block.range.first(), block.range.last()))
            .collect();
        assert_eq!(
            ranges,
            [
                (0, 0, Some(4 * MIB - 1)),
                (1, 4 * MIB, Some(8 * MIB - 1)),
                (2, 8 * MIB, Some(10 * MIB - 1))
            ]
        );
    }

    #[test]
    fn a_finished_file_of_unknown_size_comes_back_finished() {
        // One open-ended block: its bytes can't say it's done, so the save has to.
        let mut blocks = vec![FileBlock::new(0, ByteRange::open(0))];
        blocks[0].status = BlockStatus::Completed;
        credit(&mut blocks[0], &[("wifi", 5000)]);
        let unknown_size = SavedPlan {
            total_bytes: 0,
            unit_bytes: 0,
            units: 1,
        };
        let restored = restore_blocks(unknown_size, &save_blocks(&blocks)).unwrap();
        assert_eq!(progress_of(&restored), [(BlockStatus::Completed, 5000)]);
        // And one still going doesn't.
        blocks[0].status = BlockStatus::Downloading;
        let restored = restore_blocks(unknown_size, &save_blocks(&blocks)).unwrap();
        assert_eq!(progress_of(&restored), [(BlockStatus::Pending, 5000)]);
    }

    #[test]
    fn a_plan_that_doesnt_add_up_is_refused_before_anything_is_allocated_for_it() {
        let saved = save_blocks(&in_progress());
        // The original's -1, NaN, 1.5 and undefined can't get this far: these are whole numbers.
        for unit_bytes in [0, 1, u64::MAX] {
            // A block size of 1 byte would be ten million blocks; the saved count says 3.
            let plan = SavedPlan { unit_bytes, ..PLAN };
            assert_eq!(restore_blocks(plan, &saved), None, "{unit_bytes}");
            assert_eq!(restore_pieces(plan, &saved), None, "{unit_bytes}");
        }
        let plan = SavedPlan { units: 4, ..PLAN };
        assert_eq!(restore_blocks(plan, &saved), None);
    }

    #[test]
    fn progress_that_doesnt_fit_the_plan_is_dropped_and_the_blocks_start_over() {
        let broken = [
            vec![column("wifi", &[1, 2])],          // Too few blocks.
            vec![unreadable("wifi")],               // Part of a byte, less than none, or text.
            vec![column("wifi", &[5 * MIB, 0, 0])], // More than the block holds.
            vec![
                // Together, more than it holds.
                column("wifi", &[3 * MIB, 0, 0]),
                column("ethernet", &[2 * MIB, 0, 0]),
            ],
            vec![
                // Together, more than can be counted.
                column("wifi", &[u64::MAX, 0, 0]),
                column("ethernet", &[u64::MAX, 0, 0]),
            ],
            // One good column doesn't save the rest.
            vec![column("wifi", &[MIB, 0, 0]), unreadable("ethernet")],
        ];
        for columns in broken {
            for complete in [false, true] {
                let saved = SavedBlocks {
                    columns: columns.clone(),
                    complete,
                };
                let restored = restore_blocks(PLAN, &saved).unwrap();
                assert_eq!(
                    restored,
                    plan_blocks(PLAN.total_bytes, PLAN.unit_bytes).unwrap(),
                    "{columns:?}"
                );
            }
        }
    }

    #[test]
    fn torrent_checkpoints_restore_verified_bytes_never_provisional_bytes() {
        let plan = SavedPlan {
            total_bytes: 250,
            unit_bytes: 100,
            units: 3,
        };
        let mut pieces: Vec<TorrentPiece> = plan_pieces(250, 100).unwrap();
        pieces[0].status = PieceStatus::Completed;
        credit(&mut pieces[0], &[("wifi", 100)]);
        pieces[1].status = PieceStatus::Downloading {
            unverified_bytes: 75,
        };
        let restored = restore_pieces(plan, &save_blocks(&pieces)).unwrap();
        assert_eq!(
            progress_of(&restored),
            [
                (PieceStatus::Completed, 100),
                (PieceStatus::Pending, 0),
                (PieceStatus::Pending, 0)
            ]
        );
    }

    // --- new ---

    #[test]
    fn complete_is_not_believed_of_blocks_without_their_bytes() {
        let saved = |bytes: &[u64]| SavedBlocks {
            columns: vec![column("wifi", bytes)],
            complete: true,
        };
        let nothing = SavedBlocks {
            columns: Vec::new(),
            complete: true,
        };
        for (saved, completed) in [(nothing.clone(), 0), (saved(&[4 * MIB, MIB, 0]), 1)] {
            let blocks = restore_blocks(PLAN, &saved).unwrap();
            let done = blocks.iter().filter(|block| block.is_completed()).count();
            assert_eq!(done, completed);
        }
        // Only the flag can tell of a file of unknown size, which may be empty too.
        let unknown = SavedPlan {
            total_bytes: 0,
            unit_bytes: 0,
            units: 1,
        };
        for saved in [nothing, saved(&[7])] {
            assert!(restore_blocks(unknown, &saved).unwrap()[0].is_completed());
        }
    }

    #[test]
    fn hostile_plans_are_refused_without_a_panic() {
        let nothing = SavedBlocks::default();
        let huge = [
            (u64::MAX, 1, u64::MAX),
            (1 << 50, 1, 1 << 50),
            (u64::MAX, 0, 0),
            (0, 0, 0),
            (0, 0, u64::MAX),
        ];
        for (total_bytes, unit_bytes, units) in huge {
            let plan = SavedPlan {
                total_bytes,
                unit_bytes,
                units,
            };
            assert_eq!(restore_blocks(plan, &nothing), None, "{plan:?}");
            assert_eq!(restore_pieces(plan, &nothing), None, "{plan:?}");
        }
        // The largest there is, in two halves.
        let plan = SavedPlan {
            total_bytes: LARGEST_SAVED,
            unit_bytes: 1 << 52,
            units: 2,
        };
        let blocks = restore_blocks(plan, &nothing).unwrap();
        assert_eq!(blocks[1].range.last(), Some(LARGEST_SAVED - 1));
        let too_large = SavedPlan {
            total_bytes: LARGEST_SAVED + 1,
            ..plan
        };
        assert_eq!(restore_blocks(too_large, &nothing), None);
        assert_eq!(restore_pieces(too_large, &nothing), None);
    }

    #[test]
    fn progress_no_save_could_hold_is_dropped() {
        // Nothing else bounds the one block of a file of unknown size.
        let plan = SavedPlan {
            total_bytes: 0,
            unit_bytes: 0,
            units: 1,
        };
        for (bytes, restored) in [
            (LARGEST_SAVED, LARGEST_SAVED),
            (LARGEST_SAVED + 1, 0),
            (u64::MAX, 0),
        ] {
            let saved = SavedBlocks {
                columns: vec![column("wifi", &[bytes])],
                complete: false,
            };
            let blocks = restore_blocks(plan, &saved).unwrap();
            assert_eq!(progress_of(&blocks), [(BlockStatus::Pending, restored)]);
        }
    }

    #[test]
    fn a_piece_counts_whole_or_not_at_all() {
        let plan = SavedPlan {
            total_bytes: 250,
            unit_bytes: 100,
            units: 3,
        };
        let saved = SavedBlocks {
            columns: vec![column("wifi", &[99, 60, 50]), column("eth", &[0, 40, 0])],
            complete: false,
        };
        let restored = restore_pieces(plan, &saved).unwrap();
        assert_eq!(
            progress_of(&restored),
            [
                (PieceStatus::Pending, 0),
                (PieceStatus::Completed, 100),
                (PieceStatus::Completed, 50)
            ]
        );
    }

    fn articles(sizes: &[u64]) -> Vec<Article> {
        let mut first = 0;
        let planned = sizes.iter().enumerate().map(|(index, &size)| {
            let article = Article::new(index, ByteRange::with_size(first, size).unwrap());
            first += size;
            article
        });
        planned.collect()
    }

    #[test]
    fn articles_come_back_whole_missing_or_waiting() {
        let saved = SavedBlocks {
            columns: vec![
                column("wifi", &[100, 60, 0, 30, 0]),
                column("eth", &[0, 40, 0, 0, 0]),
                // Columns that don't fit are left out, and the others kept.
                column("usb", &[1, 2]),
                unreadable("bridge"),
            ],
            complete: false,
        };
        let planned = articles(&[100, 100, 100, 100, 50]);
        // Article 0 is in, so it isn't missing, and there is no article 9.
        let missing = [2, 0, 9, u64::MAX];
        let restored = restore_articles(planned.clone(), 450, 5, &saved, &missing).unwrap();
        assert_eq!(
            progress_of(&restored),
            [
                (ArticleStatus::Completed, 100),
                (ArticleStatus::Completed, 100),
                (ArticleStatus::Missing, 0),
                (ArticleStatus::Pending, 0), // It was still coming in.
                (ArticleStatus::Pending, 0)
            ]
        );
        assert_eq!(shares(&restored[1]), [("wifi", 60), ("eth", 40)]);

        // Another NZB than the one saved.
        assert_eq!(restore_articles(planned.clone(), 451, 5, &saved, &[]), None);
        assert_eq!(restore_articles(planned, 450, 4, &saved, &[]), None);
    }

    #[test]
    fn whatever_is_saved_comes_back_the_same() {
        for seed in 0..300 {
            let mut random = Random(seed);
            let total_bytes = 1 + random.below(5000);
            let unit_bytes = 1 + random.below(1000);
            let plan = SavedPlan {
                total_bytes,
                unit_bytes,
                units: total_bytes.div_ceil(unit_bytes),
            };
            let mut blocks: Vec<FileBlock> = plan_blocks(total_bytes, unit_bytes).unwrap();
            for block in &mut blocks {
                for network in ["a", "b", "c"] {
                    let position = random.below(2 * unit_bytes);
                    advance_block(block, &net(network), position);
                }
                if is_full(block) {
                    block.status = BlockStatus::Completed;
                }
            }
            let restored = restore_blocks(plan, &save_blocks(&blocks)).unwrap();
            assert_eq!(progress_of(&restored), progress_of(&blocks), "seed {seed}");
            for (block, before) in restored.iter().zip(&blocks) {
                assert_eq!(block.range, before.range);
                for (network, bytes) in before.progress.shares() {
                    assert_eq!(block.progress.share_of(network), bytes);
                }
            }
            let covered: u64 = restored.iter().filter_map(Block::size).sum();
            assert_eq!(covered, total_bytes);
        }
    }

    #[test]
    fn whatever_is_read_back_no_unit_holds_more_than_its_size() {
        for seed in 0..500 {
            let mut random = Random(seed);
            let value = |random: &mut Random| match random.below(8) {
                0 => u64::MAX - random.below(3),
                1 | 2 => 100,
                _ => random.below(101),
            };
            let columns = (0..random.below(4))
                .map(|at| SavedColumn {
                    network: net(&format!("n{}", at % 3)),
                    bytes: (random.below(6) > 0).then(|| {
                        let length = if random.below(6) > 0 {
                            3
                        } else {
                            random.below(5)
                        };
                        (0..length).map(|_| value(&mut random)).collect()
                    }),
                })
                .collect();
            let saved = SavedBlocks {
                columns,
                complete: random.below(4) == 0,
            };
            let plan = SavedPlan {
                total_bytes: 250,
                unit_bytes: 100,
                units: 3,
            };
            let missing: Vec<u64> = (0..random.below(3)).map(|_| value(&mut random)).collect();
            let blocks = restore_blocks(plan, &saved).unwrap();
            assert!(blocks.iter().all(|b| b.downloaded() <= b.size().unwrap()));
            let pieces = restore_pieces(plan, &saved).unwrap();
            for piece in &pieces {
                assert_eq!(piece.is_completed(), is_full(piece), "seed {seed}");
                assert!(piece.is_completed() || piece.downloaded() == 0);
            }
            let articles =
                restore_articles(articles(&[100, 100, 50]), 250, 3, &saved, &missing).unwrap();
            for article in &articles {
                assert_eq!(article.is_completed(), is_full(article), "seed {seed}");
                assert!(article.is_completed() || article.downloaded() == 0);
            }
        }
    }
}
