//! The browser's extension. It is inside the program, so that there is only one file to get, and is
//! written to a folder from which the browser loads it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Each by its path in the folder.
macro_rules! files {
    ($($name:literal),+ $(,)?) => {
        &[$(($name, include_bytes!(concat!("../../../extension/", $name)))),+]
    };
}

/// The manifest is written last, as it names the others.
const FILES: &[(&str, &[u8])] = files![
    "app.js",
    "background.js",
    "icons/icon-128.png",
    "icons/icon-16.png",
    "icons/icon-32.png",
    "icons/icon-48.png",
    "icons/icon-off-16.png",
    "icons/icon-off-32.png",
    "options.html",
    "options.js",
    "popup.html",
    "popup.js",
    "settings.js",
    "ui.css",
    "manifest.json",
];

/// Where it goes in the app's data folder. The browser remembers the place.
pub fn folder_in(data: &Path) -> PathBuf {
    data.join("Chrome extension")
}

/// Writes what isn't there as this version has it. Blocks.
pub fn write(folder: &Path) -> io::Result<()> {
    for (name, contents) in FILES {
        let path = folder.join(name);
        if fs::read(&path).is_ok_and(|there| there == *contents) {
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // The browser may be reading it, and must not find half of it.
        let new = path.with_extension("new");
        fs::write(&new, contents)?;
        fs::rename(&new, &path)?;
    }
    Ok(())
}

/// After an update of the app, for those who have it. The browser takes it up at its next start.
/// Blocks.
pub fn update(folder: &Path) -> io::Result<()> {
    if folder.is_dir() {
        write(folder)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::folder::TestFolder;

    fn files_in(root: &Path, folder: &Path, found: &mut Vec<String>) {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files_in(root, &path, found);
            } else {
                let name = path.strip_prefix(root).unwrap().to_str().unwrap();
                found.push(name.replace('\\', "/"));
            }
        }
        found.sort();
    }

    #[test]
    fn the_program_has_every_file_of_the_extension_and_none_of_its_tests() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extension");
        let mut there = Vec::new();
        files_in(&source, &source, &mut there);
        there.retain(|name| !name.starts_with("tests/"));
        let mut here: Vec<_> = FILES.iter().map(|(name, _)| (*name).to_owned()).collect();
        here.sort();
        assert_eq!(here, there);
    }

    #[test]
    fn it_is_written_whole_and_an_old_one_is_brought_up_to_date() {
        let data = TestFolder::new();
        let folder = folder_in(data.path());
        // Nobody has asked for it yet.
        update(&folder).unwrap();
        assert!(!folder.exists());
        write(&folder).unwrap();
        let mut names = Vec::new();
        files_in(&folder, &folder, &mut names);
        assert_eq!(names.len(), FILES.len(), "{names:?}");

        let manifest = folder.join("manifest.json");
        let is_from = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
        let before = is_from(&folder.join("app.js"));
        fs::write(&manifest, r#"{ "version": "0.0.1" }"#).unwrap();
        fs::remove_file(folder.join("icons/icon-16.png")).unwrap();
        update(&folder).unwrap();
        for (name, contents) in FILES {
            assert_eq!(fs::read(folder.join(name)).unwrap(), *contents, "{name}");
        }
        // The browser watches for nothing: what is right already isn't touched.
        assert_eq!(is_from(&folder.join("app.js")), before);
    }

    #[test]
    fn a_folder_that_cannot_be_written_to_is_told() {
        let data = TestFolder::new();
        let folder = folder_in(data.path());
        fs::write(&folder, "in the way").unwrap();
        assert!(write(&folder).is_err());
    }
}
