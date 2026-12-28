//! The files of a multi-file download: where each goes inside the download's folder.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use multi_streams_types::error::{Error, ErrorKind};

use crate::names::{is_device_name, is_plain_name, is_plain_or_device};
use crate::win;

/// Deeper than any real download. A stranger's file could otherwise ask for thousands of folders,
/// one inside the other, which Explorer can't delete.
const MAX_DEPTH: usize = 100;

/// Where a file goes below a download's folder: names that Windows saves exactly as written, so it
/// can't lead out of the folder, to a device or into an NTFS stream.
///
/// The names must already be the ones to save under. What a torrent or an NZB calls its files has
/// to be cleaned first (see [`crate::names::SafeFileName`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RelativePath(Vec<String>);

impl RelativePath {
    /// Reads a path with `/` or `\` between its names, and refuses any that isn't plain.
    pub fn parse(path: &str) -> Result<Self, Error> {
        Self::parse_if(path, is_plain_name)
    }

    /// As [`Self::parse`], for a download the original app began. It kept a few names that new
    /// downloads don't get, such as "CONIN$" and "CON .txt". The files are there under those
    /// names, and are only ever opened in a way that can't mean a device.
    pub fn parse_imported(path: &str) -> Result<Self, Error> {
        Self::parse_if(path, is_plain_or_device)
    }

    fn parse_if(path: &str, is_allowed: impl Fn(&str) -> bool) -> Result<Self, Error> {
        let names: Vec<String> = path.split(['/', '\\']).map(str::to_owned).collect();
        if names.len() > MAX_DEPTH || !names.iter().all(|name| is_allowed(name)) {
            return Err(Error::other(format!(
                "Multi Streams can’t safely use this file’s path: {}",
                path.escape_debug()
            )));
        }
        Ok(Self(names))
    }

    /// Each folder the file is in, outermost first, below the download's own.
    pub(crate) fn folders(&self) -> impl DoubleEndedIterator<Item = PathBuf> + '_ {
        (1..self.0.len()).map(|end| self.0.iter().take(end).collect())
    }

    /// The names of the folders it is in.
    pub(crate) fn folder_names(&self) -> &[String] {
        self.0.split_last().map_or(&[], |(_, folders)| folders)
    }

    pub fn to_path(&self) -> PathBuf {
        self.0.iter().collect()
    }

    pub(crate) fn under(&self, root: &Path) -> PathBuf {
        below(root, &self.to_path())
    }
}

/// `path` in `root`, written so that none of its names means a device.
pub(crate) fn below(root: &Path, path: &Path) -> PathBuf {
    let whole = root.join(path);
    if path
        .iter()
        .any(|name| is_device_name(&name.to_string_lossy()))
        && let Ok(verbatim) = win::verbatim(root)
    {
        // The root alone: made verbatim with it, the name would have been read as a device first.
        return PathBuf::from(OsString::from_wide(&verbatim)).join(path);
    }
    whole
}

/// Refuses files that would be saved as one, or one that is also a folder another sits in.
pub(crate) fn refuse_collisions(files: &[RelativePath]) -> Result<(), Error> {
    #[derive(PartialEq, Clone, Copy)]
    enum Use {
        File,
        Folder,
    }
    if files.is_empty() {
        return Err(Error::new(
            ErrorKind::InvalidRequest,
            "This download has no files.",
        ));
    }
    let mut uses = HashMap::new();
    for file in files {
        let mut path = Vec::new();
        for (index, name) in file.0.iter().enumerate() {
            path.push(u16::from(b'\\'));
            // As the drive compares them: unit by unit, by its capital.
            path.extend(name.encode_utf16().map(win::capital));
            let here = if index + 1 == file.0.len() {
                Use::File
            } else {
                Use::Folder
            };
            let problem = match (uses.insert(path.clone(), here), here) {
                (None, _) | (Some(Use::Folder), Use::Folder) => continue,
                (Some(Use::File), Use::File) => {
                    "Two files in this download would be saved as the same file."
                }
                _ => "A file in this download has the same name as a folder in it.",
            };
            return Err(Error::other(problem));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;
    use multi_streams_testkit::folder::TestFolder;
    use std::fs::File;
    use std::path::Component;

    fn refused(paths: &[&str]) -> String {
        let files: Vec<_> = paths
            .iter()
            .map(|path| RelativePath::parse(path).unwrap())
            .collect();
        refuse_collisions(&files)
            .unwrap_err()
            .user_text()
            .to_owned()
    }

    #[test]
    fn a_path_that_could_lead_elsewhere_is_refused() {
        for path in [
            "",
            "/",
            "/a",
            "a/",
            "a//b",
            ".",
            "..",
            "../evil",
            "a/../../evil",
            "a/./b",
            r"C:\evil",
            "C:evil",
            r"\\server\share\x",
            r"\\?\C:\x",
            "a:stream",
            "a::$DATA",
            "con",
            "a/NUL.txt",
            "COM¹",
            "CONIN$",
            "a./b",
            "a /b",
            "a/b.",
            "a\0b",
            "a\nb",
            "a*",
            "a?b",
            "a|b",
            "<a>",
        ] {
            assert!(RelativePath::parse(path).is_err(), "{path:?}");
        }
        assert!(RelativePath::parse(&"a".repeat(256)).is_err());
        assert!(RelativePath::parse(&"a/".repeat(100_000)).is_err());
        assert!(RelativePath::parse(&["a"; 101].join("/")).is_err());
    }

    #[test]
    fn an_ordinary_path_keeps_its_layout() {
        let path = RelativePath::parse(r"Album/Art\..cover (1).jpg").unwrap();
        assert_eq!(path.to_path(), Path::new(r"Album\Art\..cover (1).jpg"));
        let folders: Vec<_> = path.folders().collect();
        assert_eq!(folders, [Path::new("Album"), Path::new(r"Album\Art")]);
    }

    #[test]
    fn files_that_would_be_one_are_refused() {
        let same = "Two files in this download would be saved as the same file.";
        assert_eq!(refused(&["a/A.txt", "a/a.TXT"]), same);
        assert_eq!(refused(&["É", "é"]), same);
        assert_eq!(refused(&["x", "x"]), same);
        let folder = "A file in this download has the same name as a folder in it.";
        assert_eq!(refused(&["a/x", "a/X/y"]), folder);
        assert_eq!(refused(&["a/x/y", "a/x"]), folder);
        assert_eq!(refused(&[]), "This download has no files.");

        // Capitals of more than one character, which the drive has a single one for.
        assert_eq!(refused(&["\u{1f80}", "\u{1f88}"]), same);

        // The last ones only look like one: the drive keeps them apart.
        let fine = [
            "a/x", "a/y", "b/x", "A/z", "straße", "STRASSE", "ı", "i", "ſ", "s", "ς", "Σ",
        ];
        let fine = fine.map(|path| RelativePath::parse(path).unwrap());
        assert!(refuse_collisions(&fine).is_ok());
    }

    #[test]
    fn names_are_one_exactly_when_the_drive_says_so() {
        // Every character of the first plane, after a digit so that none is alone.
        let folder = TestFolder::new();
        let mut by_capital = HashMap::new();
        let (mut created, mut wrong) = (0, Vec::new());
        for unit in 0x21..=0xffff_u16 {
            let Some(c) = char::from_u32(unit.into()) else {
                continue;
            };
            let name = format!("1{c}");
            if RelativePath::parse(&name).is_err() {
                continue;
            }
            let is_new = match File::create_new(folder.join(&name)) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(error) => panic!("{unit:x}: {error}"),
            };
            created += u32::from(is_new);
            if by_capital.insert(win::capital(unit), c).is_none() != is_new {
                wrong.push(c);
            }
        }
        assert!(created > 50_000, "{created}");
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn what_the_original_saved_can_be_opened_and_is_never_a_device() {
        // From its safeTorrentPaths.
        for path in [
            "CONIN$",
            "a/conout$.txt",
            "CON .txt",
            "com1 .d/x",
            "_CON.txt",
            "Show\\é (2).mkv",
        ] {
            let parsed = RelativePath::parse_imported(path).unwrap();
            let folder = TestFolder::new();
            for inner in parsed.folders() {
                std::fs::create_dir(below(folder.path(), &inner)).unwrap();
            }
            std::fs::write(parsed.under(folder.path()), "x").unwrap();
            let names: Vec<_> = path.split(['/', '\\']).collect();
            assert_eq!(folder.names(), [names[0]]);
        }
        for path in ["", "..", "a/../b", "a:b", "C:\\x", "a.", "a ", "a\0"] {
            assert!(RelativePath::parse_imported(path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn whatever_is_let_through_stays_below_the_folder() {
        const PIECES: &[&str] = &[
            "/", "\\", "..", ".", " ", ":", "a", "con", "\0", "é", "~1", "C:", "?", "x.txt",
        ];
        let mut random = Random(11);
        let mut accepted = 0;
        for _ in 0..50_000 {
            let count = random.below(7);
            let path: String = (0..count).map(|_| random.one_of(PIECES)).collect();
            let Ok(parsed) = RelativePath::parse(&path) else {
                continue;
            };
            accepted += 1;
            let whole = parsed.under(Path::new(r"C:\root"));
            let below = whole.strip_prefix(r"C:\root").unwrap();
            assert!(below.components().count() > 0);
            assert!(
                below
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
            );
            // Windows would open exactly this path, not a tidied one.
            assert_eq!(std::path::absolute(&whole).unwrap(), whole);
        }
        assert!(accepted > 1_000);
    }
}
