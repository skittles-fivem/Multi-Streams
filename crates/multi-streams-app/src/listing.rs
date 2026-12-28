//! What the list shows, in which order: groups, filters, search and the selection.

use std::collections::BTreeSet;

use multi_streams_types::engine::Snapshot;
use multi_streams_types::ids::DownloadId;
use multi_streams_types::search::SearchQuery;
use multi_streams_types::state::{Download, DownloadStatus};

use crate::item::Item;

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord, Hash)]
pub enum Group {
    Running,
    Queued,
    Paused,
    Failed,
    Finished,
}

impl Group {
    pub const ALL: [Self; 5] = [
        Self::Running,
        Self::Queued,
        Self::Paused,
        Self::Failed,
        Self::Finished,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Running => "Downloading",
            Self::Queued => "Queued",
            Self::Paused => "Paused",
            Self::Failed => "Needs attention",
            Self::Finished => "Finished",
        }
    }

    /// The name as a heading, for what is under it.
    pub fn heading(self, has_downloads: bool, has_uploads: bool) -> &'static str {
        match (self, has_downloads, has_uploads) {
            (Self::Running, true, true) => "Downloading and uploading",
            (Self::Running, false, true) => "Uploading",
            _ => self.name(),
        }
    }

    /// The name of the box that selects all of it.
    pub fn select_all(self) -> &'static str {
        match self {
            Self::Running => "Select all that are running",
            Self::Queued => "Select all that are queued",
            Self::Paused => "Select all that are paused",
            Self::Failed => "Select all that need attention",
            Self::Finished => "Select all that are finished",
        }
    }

    /// `None` for a cancelled one, which isn't listed.
    fn of(download: &Download) -> Option<Self> {
        if Item::Live(download).question().is_some() {
            return Some(Self::Failed);
        }
        Some(match download.info.status {
            DownloadStatus::Downloading => Self::Running,
            DownloadStatus::Queued { .. } => Self::Queued,
            DownloadStatus::Paused { .. } => Self::Paused,
            DownloadStatus::Failed { .. } => Self::Failed,
            DownloadStatus::Completed { .. } => Self::Finished,
            DownloadStatus::Cancelled => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Filter {
    #[default]
    All,
    InProgress,
    Finished,
    Attention,
}

impl Filter {
    pub const ALL: [Self; 4] = [Self::All, Self::InProgress, Self::Finished, Self::Attention];

    pub fn name(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::InProgress => "In progress",
            Self::Finished => "Finished",
            Self::Attention => "Needs attention",
        }
    }

    pub fn empty_text(self) -> &'static str {
        match self {
            Self::All => "Nothing here yet",
            Self::InProgress => "Nothing in progress",
            Self::Finished => "Nothing finished",
            Self::Attention => "Nothing needs attention",
        }
    }

    fn includes(self, group: Group) -> bool {
        match self {
            Self::All => true,
            Self::InProgress => matches!(group, Group::Running | Group::Queued | Group::Paused),
            Self::Finished => group == Group::Finished,
            Self::Attention => group == Group::Failed,
        }
    }
}

/// One line of the list. The places are those in the snapshot it was made from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Row {
    Heading(Group),
    Live(DownloadId, usize),
    Past(DownloadId, usize),
}

impl Row {
    pub fn id(self) -> Option<DownloadId> {
        match self {
            Self::Heading(_) => None,
            Self::Live(id, _) | Self::Past(id, _) => Some(id),
        }
    }

    pub fn item(self, state: &Snapshot) -> Option<Item<'_>> {
        match self {
            Self::Heading(_) => None,
            Self::Live(id, at) => {
                let held = state.downloads.get(at).filter(|held| held.id() == id);
                held.or_else(|| state.download(id)).map(Item::Live)
            }
            Self::Past(id, at) => {
                let held = state.history.get(at).filter(|held| held.info.id == id);
                held.map(Item::Past)
            }
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Listing {
    pub rows: Vec<Row>,
    /// How many each group has, whatever the filter and the search leave out.
    counts: [usize; 5],
    /// Of those shown, whether there are downloads and whether there are uploads.
    kinds: [(bool, bool); 5],
}

impl Listing {
    pub fn new(state: &Snapshot, filter: Filter, search: &SearchQuery) -> Self {
        let mut groups: [Vec<(i64, Row)>; 5] = Default::default();
        let mut counts = [0; 5];
        let mut kinds = [(false, false); 5];
        let mut add = |group: Group, order: i64, row: Row, item: Item<'_>| {
            counts[group as usize] += 1;
            let info = item.info();
            if filter.includes(group)
                && (search.is_empty() || search.matches(&info.file_name, &info.url))
            {
                let (downloads, uploads) = &mut kinds[group as usize];
                *(if item.is_upload() { uploads } else { downloads }) = true;
                groups[group as usize].push((order, row));
            }
        };
        for (at, held) in state.downloads.iter().enumerate() {
            let order = match held.info.status {
                DownloadStatus::Queued { place, .. } => place,
                _ => held.info.started_at,
            };
            if let Some(group) = Group::of(held) {
                add(group, order, Row::Live(held.id(), at), Item::Live(held));
            }
        }
        for (at, past) in state.history.iter().enumerate() {
            // The engine keeps them newest first; behind one that has only just finished.
            let row = Row::Past(past.info.id, at);
            add(Group::Finished, i64::MAX, row, Item::Past(past));
        }
        let mut rows = Vec::new();
        for (group, mut held) in Group::ALL.into_iter().zip(groups) {
            if !held.is_empty() {
                held.sort_by_key(|(order, _)| *order);
                rows.push(Row::Heading(group));
                rows.extend(held.into_iter().map(|(_, row)| row));
            }
        }
        Self {
            rows,
            counts,
            kinds,
        }
    }

    /// Whether the rows of a group have downloads among them, and whether uploads.
    pub fn kinds_in(&self, group: Group) -> (bool, bool) {
        self.kinds[group as usize]
    }

    pub fn count(&self, filter: Filter) -> usize {
        let counted = Group::ALL
            .into_iter()
            .filter(|group| filter.includes(*group));
        counted.map(|group| self.counts[group as usize]).sum()
    }

    pub fn count_in(&self, group: Group) -> usize {
        self.counts[group as usize]
    }

    pub fn ids(&self) -> impl Iterator<Item = DownloadId> {
        self.rows.iter().filter_map(|row| row.id())
    }

    /// The shown downloads of one group.
    pub fn ids_in(&self, group: Group) -> impl Iterator<Item = DownloadId> {
        let start = self.rows.iter().position(|row| *row == Row::Heading(group));
        let after = start.map_or(self.rows.len(), |start| start + 1);
        self.rows[after..].iter().map_while(|row| row.id())
    }

    pub fn place_of(&self, id: DownloadId) -> Option<usize> {
        self.rows.iter().position(|row| row.id() == Some(id))
    }

    /// The nearest download from a place on, going down or up. The place itself counts.
    pub fn nearest(&self, from: usize, down: bool) -> Option<DownloadId> {
        let last = self.rows.len().checked_sub(1)?;
        let from = from.min(last);
        let (below, above) = (&self.rows[from..], &self.rows[..=from]);
        let below = || below.iter().find_map(|row| row.id());
        let above = || above.iter().rev().find_map(|row| row.id());
        if down {
            below().or_else(above)
        } else {
            above().or_else(below)
        }
    }

    /// "2 downloading · 1 queued", or "all done". Nothing with only one group.
    pub fn summary(&self) -> Option<String> {
        let used = self.counts.iter().filter(|count| **count > 0).count();
        if used < 2 {
            return None;
        }
        let [running, queued, paused, failed, _] = self.counts;
        let need = if failed == 1 { "needs" } else { "need" };
        let parts = [
            (running, format!("{running} downloading")),
            (queued, format!("{queued} queued")),
            (paused, format!("{paused} paused")),
            (failed, format!("{failed} {need} attention")),
        ];
        let shown: Vec<String> = parts
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(_, text)| text)
            .collect();
        Some(shown.join(" · "))
    }
}

/// How many of these are selected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ticked {
    None,
    Some,
    All,
}

pub fn ticked(ids: impl Iterator<Item = DownloadId>, chosen: &BTreeSet<DownloadId>) -> Ticked {
    let (mut on, mut off) = (false, false);
    for id in ids {
        if chosen.contains(&id) {
            on = true;
        } else {
            off = true;
        }
    }
    match (on, off) {
        (true, true) => Ticked::Some,
        (true, false) => Ticked::All,
        (false, _) => Ticked::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::error::Error;
    use multi_streams_types::fakes::{download, finished};

    fn id(number: u8) -> DownloadId {
        DownloadId::from_random_bytes([number; 16])
    }

    fn state() -> Snapshot {
        let with = |number: u8, status: DownloadStatus| {
            let mut held = download(number, i64::from(number));
            held.info.status = status;
            held
        };
        Snapshot {
            downloads: vec![
                with(1, DownloadStatus::Queued { place: 9, since: 0 }),
                with(2, DownloadStatus::Downloading),
                with(3, DownloadStatus::Queued { place: 2, since: 0 }),
                with(4, DownloadStatus::Cancelled),
                with(
                    5,
                    DownloadStatus::Failed {
                        error: Error::other("x"),
                        resumable: true,
                    },
                ),
                with(6, DownloadStatus::Paused { since: 0 }),
                with(7, DownloadStatus::Downloading),
            ],
            history: vec![finished(&download(9, 5)), finished(&download(8, 90))],
            ..Snapshot::default()
        }
    }

    fn shown(listing: &Listing) -> Vec<DownloadId> {
        listing.ids().collect()
    }

    #[test]
    fn a_group_knows_what_is_shown_of_it() {
        use multi_streams_types::protocol::Direction;
        let mut state = state();
        // The second that runs is an upload.
        state.downloads[6].info.direction = Direction::Upload;
        let kinds = |search: &str, filter| {
            let listing = Listing::new(&state, filter, &SearchQuery::new(search));
            Group::ALL.map(|group| {
                let of = listing.ids_in(group).map(|id| {
                    let past = state.history.iter().find(|past| past.info.id == id);
                    match state.download(id) {
                        Some(held) => Item::Live(held).is_upload(),
                        None => Item::Past(past.unwrap()).is_upload(),
                    }
                });
                let of: Vec<bool> = of.collect();
                let expected = (of.contains(&false), of.contains(&true));
                assert_eq!(listing.kinds_in(group), expected, "{group:?}");
                expected
            })
        };
        assert_eq!(kinds("", Filter::All)[0], (true, true));
        assert_eq!(kinds("", Filter::Finished)[0], (false, false));
        assert_eq!(
            kinds("nothing has this name", Filter::All),
            [(false, false); 5]
        );
    }

    #[test]
    fn groups_come_in_order_and_a_cancelled_one_not_at_all() {
        let listing = Listing::new(&state(), Filter::All, &SearchQuery::new(""));
        let headings: Vec<Group> = listing
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Heading(group) => Some(*group),
                _ => None,
            })
            .collect();
        assert_eq!(headings, Group::ALL);
        // Queued by their places, the rest by their start, the history as the engine has it.
        assert_eq!(shown(&listing), [2, 7, 3, 1, 6, 5, 9, 8].map(id));
        assert_eq!(
            listing.ids_in(Group::Queued).collect::<Vec<_>>(),
            [3, 1].map(id)
        );
        assert_eq!(
            listing.summary().unwrap(),
            "2 downloading · 2 queued · 1 paused · 1 needs attention"
        );
    }

    #[test]
    fn a_filter_hides_rows_but_not_its_own_counts() {
        for (filter, ids, count) in [
            (Filter::InProgress, vec![2, 7, 3, 1, 6], 5),
            (Filter::Finished, vec![9, 8], 2),
            (Filter::Attention, vec![5], 1),
        ] {
            let listing = Listing::new(&state(), filter, &SearchQuery::new(""));
            let ids: Vec<DownloadId> = ids.into_iter().map(id).collect();
            assert_eq!(shown(&listing), ids, "{filter:?}");
            assert_eq!(listing.count(filter), count);
            assert_eq!(listing.count(Filter::All), 8);
        }
    }

    #[test]
    fn a_search_wants_every_word_in_any_order() {
        let find = |typed: &str| {
            let listing = Listing::new(&state(), Filter::All, &SearchQuery::new(typed));
            shown(&listing)
        };
        assert_eq!(find("BIN file-2"), [id(2)]);
        assert_eq!(find("127.0.0.1 file-9"), [id(9)]);
        assert!(find("file-2 file-3").is_empty());
    }

    #[test]
    fn a_row_finds_its_download_after_the_list_moved() {
        let mut state = state();
        let listing = Listing::new(&state, Filter::All, &SearchQuery::new(""));
        let row = listing.rows[1];
        state.downloads.remove(0);
        assert_eq!(row.item(&state).unwrap().id(), id(2));
        state.downloads.clear();
        assert!(row.item(&state).is_none());
    }

    #[test]
    fn moving_through_the_list_steps_over_headings() {
        let listing = Listing::new(&state(), Filter::All, &SearchQuery::new(""));
        assert_eq!(listing.nearest(0, true), Some(id(2)));
        // Above the first there is only its heading.
        assert_eq!(listing.nearest(0, false), Some(id(2)));
        assert_eq!(listing.nearest(3, true), Some(id(3)));
        assert_eq!(listing.nearest(3, false), Some(id(7)));
        assert_eq!(listing.nearest(999, true), Some(id(8)));
        assert_eq!(Listing::default().nearest(0, true), None);
    }

    #[test]
    fn a_box_for_several_has_three_states() {
        let chosen = BTreeSet::from([id(1), id(2)]);
        assert_eq!(ticked([id(1), id(2)].into_iter(), &chosen), Ticked::All);
        assert_eq!(ticked([id(1), id(3)].into_iter(), &chosen), Ticked::Some);
        assert_eq!(ticked([id(3)].into_iter(), &chosen), Ticked::None);
        assert_eq!(ticked([].into_iter(), &chosen), Ticked::None);
    }
}
