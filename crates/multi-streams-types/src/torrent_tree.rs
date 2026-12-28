//! The folder tree a torrent's file list shows, from its files' paths.
//!
//! The tree is kept as its rows, top to bottom, rather than as nodes inside nodes: a torrent is a
//! stranger's file, and a path of a hundred thousand folders must not exhaust the stack. For the
//! same reason a row borrows its folder's path from a file under it, as a copy for each folder
//! would grow with the square of the depth.

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

use crate::state::TorrentFile;

/// A torrent's files as a tree. Every file keeps its index into the torrent's list, so a choice
/// made in the tree is still expressed as indexes, as in [`crate::state::FileChoice`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TorrentTree {
    /// Each file's path, with forward slashes.
    paths: Vec<String>,
    /// Every row when all folders are open.
    rows: Vec<Row>,
    /// The files' indexes in the order they're shown, so that those under a folder are together.
    shown_files: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    /// Its path is the first `path_len` bytes of this file's.
    file: u32,
    path_len: usize,
    depth: usize,
    kind: RowKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RowKind {
    File {
        length: u64,
    },
    Folder {
        /// The row after the last one in it.
        end: usize,
        /// Its files, as places in `shown_files`.
        files: Range<usize>,
    },
}

/// A row of the file list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeRow<'a> {
    pub name: &'a str,
    /// Its path within the torrent, e.g. "Show/Season 1". For a folder, its identity when shut.
    pub path: &'a str,
    /// How deep it sits, for the row's indent.
    pub depth: usize,
    pub kind: TreeRowKind<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeRowKind<'a> {
    File {
        /// Its place in the torrent's file list.
        index: u32,
        length: u64,
    },
    Folder {
        /// The indexes of every file under it at any depth, so ticking the folder ticks them all.
        files: &'a [u32],
    },
}

/// A folder as the tree is built: its subfolders and the files directly in it, in the order they
/// came.
struct Draft {
    file: u32,
    path_len: usize,
    folders: Vec<usize>,
    files: Vec<u32>,
}

impl TorrentTree {
    /// The paths are already known to be safe and relative. Even if they weren't, they are only
    /// shown.
    pub fn new(files: &[TorrentFile]) -> Self {
        let paths: Vec<String> = files
            .iter()
            .map(|file| file.path.replace('\\', "/"))
            .collect();
        let drafts = draft_folders(&paths);

        enum Step {
            Folder {
                draft: usize,
                depth: usize,
            },
            File {
                file: u32,
                depth: usize,
            },
            /// Everything in the folder at `row` has been laid out.
            Close {
                row: usize,
            },
        }
        /// The last step is taken first, so a folder's contents go on in reverse. Folders come
        /// before files, as a file manager lists them.
        fn push_contents(steps: &mut Vec<Step>, draft: &Draft, depth: usize) {
            let files = draft.files.iter().rev();
            steps.extend(files.map(|&file| Step::File { file, depth }));
            let folders = draft.folders.iter().rev();
            steps.extend(folders.map(|&draft| Step::Folder { draft, depth }));
        }

        let mut rows: Vec<Row> = Vec::with_capacity(drafts.len() + files.len());
        let mut shown_files = Vec::with_capacity(files.len());
        let mut steps = Vec::new();
        push_contents(&mut steps, &drafts[0], 0);
        while let Some(step) = steps.pop() {
            match step {
                Step::Folder { draft, depth } => {
                    let draft = &drafts[draft];
                    steps.push(Step::Close { row: rows.len() });
                    push_contents(&mut steps, draft, depth + 1);
                    let from = shown_files.len();
                    rows.push(Row {
                        file: draft.file,
                        path_len: draft.path_len,
                        depth,
                        // Both ends are set when it closes.
                        kind: RowKind::Folder {
                            end: rows.len() + 1,
                            files: from..from,
                        },
                    });
                }
                Step::File { file, depth } => {
                    shown_files.push(file);
                    rows.push(Row {
                        file,
                        path_len: paths[file as usize].len(),
                        depth,
                        kind: RowKind::File {
                            length: files[file as usize].length,
                        },
                    });
                }
                Step::Close { row } => {
                    let below = rows.len();
                    if let RowKind::Folder { end, files } = &mut rows[row].kind {
                        *end = below;
                        files.end = shown_files.len();
                    }
                }
            }
        }
        Self {
            paths,
            rows,
            shown_files,
        }
    }

    /// The rows on screen, top to bottom: what is in a folder is left out while it's shut.
    /// `collapsed` holds the paths of the shut folders.
    pub fn visible_rows(&self, collapsed: &BTreeSet<String>) -> Vec<TreeRow<'_>> {
        let mut visible = Vec::new();
        let mut at = 0;
        while let Some(row) = self.rows.get(at) {
            let shown = self.show(row);
            at = match row.kind {
                RowKind::Folder { end, .. } if collapsed.contains(shown.path) => end,
                _ => at + 1,
            };
            visible.push(shown);
        }
        visible
    }

    fn show(&self, row: &Row) -> TreeRow<'_> {
        let path = &self.paths[row.file as usize][..row.path_len];
        TreeRow {
            name: path.rsplit_once('/').map_or(path, |(_, name)| name),
            path,
            depth: row.depth,
            kind: match &row.kind {
                RowKind::File { length } => TreeRowKind::File {
                    index: row.file,
                    length: *length,
                },
                RowKind::Folder { files, .. } => TreeRowKind::Folder {
                    files: &self.shown_files[files.clone()],
                },
            },
        }
    }
}

/// The folders the paths name. The first is the root, which holds everything and isn't shown.
fn draft_folders(paths: &[String]) -> Vec<Draft> {
    let new = |file, path_len| Draft {
        file,
        path_len,
        folders: Vec::new(),
        files: Vec::new(),
    };
    let mut drafts = vec![new(0, 0)];
    // Only looked things up in: its order would differ on every run.
    let mut known: HashMap<(usize, &str), usize> = HashMap::new();
    for (file, path) in (0u32..).zip(paths) {
        let mut folder = 0;
        let mut from = 0;
        for (slash, _) in path.match_indices('/') {
            let next = drafts.len();
            let child = *known.entry((folder, &path[from..slash])).or_insert(next);
            if child == next {
                drafts.push(new(file, slash));
                drafts[folder].folders.push(child);
            }
            folder = child;
            from = slash + 1;
        }
        drafts[folder].files.push(file);
    }
    drafts
}

/// The checkbox a folder gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FolderTick {
    On,
    Off,
    /// Some of its files are chosen.
    Mixed,
}

/// The tick of a folder with these files: on when every one is chosen, off when none is. Files
/// already downloaded count as chosen and can't be turned off.
pub fn folder_tick(
    files: &[u32],
    is_finished: impl Fn(u32) -> bool,
    is_chosen: impl Fn(u32) -> bool,
) -> FolderTick {
    let (mut chosen, mut left_out) = (false, false);
    for &file in files.iter().filter(|&&file| !is_finished(file)) {
        if is_chosen(file) {
            chosen = true;
        } else {
            left_out = true;
        }
    }
    match (chosen, left_out) {
        (_, false) => FolderTick::On,
        (false, true) => FolderTick::Off,
        (true, true) => FolderTick::Mixed,
    }
}

/// Ticks or unticks every file of `files` still to be downloaded. `skipped` holds the indexes of
/// the files left out. Downloaded files are never added to it: skipping one that's already in
/// means nothing.
pub fn apply_choice(
    skipped: &mut BTreeSet<u32>,
    files: &[u32],
    chosen: bool,
    is_finished: impl Fn(u32) -> bool,
) {
    for &file in files.iter().filter(|&&file| !is_finished(file)) {
        if chosen {
            skipped.remove(&file);
        } else {
            skipped.insert(file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    /// Files from their paths, each a size of its own, in the order a torrent lists them.
    fn files<S: AsRef<str>>(paths: &[S]) -> Vec<TorrentFile> {
        (1..)
            .zip(paths)
            .map(|(number, path)| TorrentFile {
                path: path.as_ref().to_owned(),
                length: number * 1000,
            })
            .collect()
    }

    fn tree(paths: &[&str]) -> TorrentTree {
        TorrentTree::new(&files(paths))
    }

    fn shut(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    fn names<'a>(tree: &'a TorrentTree, collapsed: &[&str]) -> Vec<&'a str> {
        let rows = tree.visible_rows(&shut(collapsed));
        rows.iter().map(|row| row.name).collect()
    }

    // --- e2e/torrentTree.spec.ts ---

    #[test]
    fn nested_paths_become_nested_folders_files_keeping_their_indexes() {
        let tree = tree(&[
            "Show/Season 1/a.mkv",
            "Show/Season 1/b.mkv",
            "Show/Season 2/c.mkv",
            "Show/note.txt",
        ]);
        let folder = |name, path, depth, files| TreeRow {
            name,
            path,
            depth,
            kind: TreeRowKind::Folder { files },
        };
        let file = |name, path, depth, index| TreeRow {
            name,
            path,
            depth,
            kind: TreeRowKind::File {
                index,
                length: u64::from(index + 1) * 1000,
            },
        };
        // Folders first, then the folder's own files, as a file manager lists them. A folder has
        // every file under it, at any depth, for ticking it at once.
        assert_eq!(
            tree.visible_rows(&BTreeSet::new()),
            [
                folder("Show", "Show", 0, &[0, 1, 2, 3]),
                folder("Season 1", "Show/Season 1", 1, &[0, 1]),
                file("a.mkv", "Show/Season 1/a.mkv", 2, 0),
                file("b.mkv", "Show/Season 1/b.mkv", 2, 1),
                folder("Season 2", "Show/Season 2", 1, &[2]),
                file("c.mkv", "Show/Season 2/c.mkv", 2, 2),
                file("note.txt", "Show/note.txt", 1, 3),
            ]
        );
    }

    #[test]
    fn a_folder_is_left_out_while_it_is_shut_its_files_back_when_it_is_open() {
        let tree = tree(&["Show/A/x.bin", "Show/B/y.bin", "Show/top.bin"]);
        assert_eq!(
            names(&tree, &[]),
            ["Show", "A", "x.bin", "B", "y.bin", "top.bin"]
        );
        assert_eq!(names(&tree, &["Show"]), ["Show"]);
        assert_eq!(
            names(&tree, &["Show/A"]),
            ["Show", "A", "B", "y.bin", "top.bin"]
        );
    }

    #[test]
    fn a_folder_ticks_in_out_or_halfway_on_the_files_still_to_fetch() {
        let set = &[0, 1];
        let none_finished = |_| false;
        assert_eq!(folder_tick(set, none_finished, |_| true), FolderTick::On);
        assert_eq!(folder_tick(set, none_finished, |_| false), FolderTick::Off);
        assert_eq!(
            folder_tick(set, none_finished, |file| file == 0),
            FolderTick::Mixed
        );
        // The first is already in: it counts as chosen, so only the second's tick matters.
        let first_done = |file| file == 0;
        assert_eq!(folder_tick(set, first_done, |_| true), FolderTick::On);
        assert_eq!(
            folder_tick(set, first_done, |file| file == 0),
            FolderTick::Off
        );
        assert_eq!(folder_tick(set, |_| true, |_| false), FolderTick::On);
    }

    #[test]
    fn a_folder_tick_leaves_already_downloaded_files_chosen_whatever_is_asked() {
        // File 0 is in already; only file 1 is still to fetch.
        let finished = |file| file == 0;
        let mut skipped = BTreeSet::new();
        apply_choice(&mut skipped, &[0, 1], false, finished);
        assert_eq!(skipped, BTreeSet::from([1]));
        apply_choice(&mut skipped, &[0, 1], true, finished);
        assert!(skipped.is_empty());
    }

    #[test]
    fn any_set_of_paths_round_trips_to_its_files_in_order() {
        // Few letters, so that folders are shared and names repeat.
        const LETTERS: &[u8] = b"abA0._-";
        for seed in 0..2000 {
            let mut random = Random(seed);
            let segment = |random: &mut Random| -> String {
                (0..=random.below(2))
                    .map(|_| char::from(LETTERS[random.below(7) as usize]))
                    .collect()
            };
            let paths: Vec<String> = (0..=random.below(20))
                .map(|_| {
                    let segments: Vec<_> = (0..=random.below(4))
                        .map(|_| segment(&mut random))
                        .collect();
                    segments.join("/")
                })
                .collect();
            let tree = TorrentTree::new(&files(&paths));
            let rows = tree.visible_rows(&BTreeSet::new());

            // Every file is there exactly once, with its own index and path.
            let mut seen = BTreeSet::new();
            let mut folders = BTreeSet::new();
            for (at, row) in rows.iter().enumerate() {
                assert_eq!(row.depth, row.path.matches('/').count(), "seed {seed}");
                assert!(row.path.ends_with(row.name));
                match row.kind {
                    TreeRowKind::File { index, length } => {
                        assert!(seen.insert(index), "seed {seed}");
                        assert_eq!(row.path, paths[index as usize]);
                        assert_eq!(length, u64::from(index + 1) * 1000);
                    }
                    TreeRowKind::Folder { files } => {
                        assert!(folders.insert(row.path), "seed {seed}");
                        // Its files are the ones whose paths it begins, as they're shown.
                        let inside = format!("{}/", row.path);
                        let below: Vec<u32> = rows[at + 1..]
                            .iter()
                            .take_while(|next| next.depth > row.depth)
                            .filter_map(|next| match next.kind {
                                TreeRowKind::File { index, .. } => Some(index),
                                TreeRowKind::Folder { .. } => None,
                            })
                            .collect();
                        assert_eq!(files, below, "seed {seed}");
                        let count = paths.iter().filter(|p| p.starts_with(&inside)).count();
                        assert_eq!(files.len(), count, "seed {seed}");
                    }
                }
            }
            assert_eq!(seen.len(), paths.len(), "seed {seed}");

            // With some folders shut, exactly what is under one of them goes.
            let closed: BTreeSet<String> = folders
                .iter()
                .filter(|_| random.below(3) == 0)
                .map(|path| (*path).to_owned())
                .collect();
            let hidden = |row: &TreeRow| {
                row.path
                    .match_indices('/')
                    .any(|(slash, _)| closed.contains(&row.path[..slash]))
            };
            let mut expected = rows.clone();
            expected.retain(|row| !hidden(row));
            assert_eq!(tree.visible_rows(&closed), expected, "seed {seed}");
        }
    }

    // --- new ---

    #[test]
    fn hostile_paths_make_a_tree_too() {
        let deep = "a/".repeat(100_000) + "end";
        let odd = tree(&["", "/", "//x", "b\\c", "b/d", &deep]);
        let rows = odd.visible_rows(&BTreeSet::new());
        let files = |row: &TreeRow| matches!(row.kind, TreeRowKind::File { .. });
        assert_eq!(rows.iter().filter(|row| files(row)).count(), 6);
        assert_eq!(rows.iter().map(|row| row.depth).max(), Some(100_000));
        // Either slash leads into the same folder.
        assert_eq!(names(&tree(&["b\\c", "b/d"]), &[]), ["b", "c", "d"]);
        assert!(tree(&[]).visible_rows(&BTreeSet::new()).is_empty());
    }

    #[test]
    fn a_choice_changes_only_its_unfinished_files() {
        for seed in 0..1000 {
            let mut random = Random(seed);
            let mut some =
                || -> BTreeSet<u32> { (0..12).filter(|_| random.below(2) == 0).collect() };
            let (before, asked, finished) = (some(), some(), some());
            let asked: Vec<u32> = asked.into_iter().collect();
            for chosen in [true, false] {
                let mut skipped = before.clone();
                apply_choice(&mut skipped, &asked, chosen, |file| {
                    finished.contains(&file)
                });
                for file in 0..12 {
                    let changes = asked.contains(&file) && !finished.contains(&file);
                    let expected = if changes {
                        !chosen
                    } else {
                        before.contains(&file)
                    };
                    assert_eq!(skipped.contains(&file), expected, "seed {seed}");
                }
                let tick = folder_tick(
                    &asked,
                    |file| finished.contains(&file),
                    |file| !skipped.contains(&file),
                );
                let any_left = asked.iter().any(|file| !finished.contains(file));
                let expected = if chosen || !any_left {
                    FolderTick::On
                } else {
                    FolderTick::Off
                };
                assert_eq!(tick, expected, "seed {seed}");
            }
        }
    }
}
