//! Room on the drive.

use std::io;
use std::path::Path;

use multi_streams_types::error::Error;

use crate::win;

/// The bytes this user can still write to the drive that holds `folder`. The folder need not exist
/// yet: the nearest one above it that does is asked.
pub fn free_space(folder: &Path) -> Result<u64, Error> {
    let mut missing = None;
    for existing in folder.ancestors() {
        match win::free_space(existing) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing = missing.or(Some(error));
            }
            result => return result.map_err(|error| Error::from_disk(&error)),
        }
    }
    let error = missing.unwrap_or_else(|| io::ErrorKind::NotFound.into());
    Err(Error::from_disk(&error))
}

/// Refuses a download that won't fit. Ask before reserving a name, so that nothing is left behind.
pub fn ensure_space(folder: &Path, needed: u64) -> Result<(), Error> {
    if needed == 0 {
        // Its size isn't known, so there is nothing to check.
        return Ok(());
    }
    let free = free_space(folder)?;
    if free >= needed {
        return Ok(());
    }
    // Not `ErrorKind::DiskFull`, whose sentence would hide the figures.
    Err(Error::other(format!(
        "Not enough disk space: this download needs {} but only {} is free",
        gigabytes(needed),
        gigabytes(free)
    )))
}

fn gigabytes(bytes: u64) -> String {
    format!("{:.2} GB", bytes as f64 / f64::from(1 << 30))
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::folder::TestFolder;
    use std::fs;

    // e2e/disk.spec.ts

    #[test]
    fn a_file_bigger_than_the_free_space_is_refused_before_anything_is_written() {
        let folder = TestFolder::new();
        let needed = 1 << 60;
        let error = ensure_space(folder.path(), needed).unwrap_err();
        let text = error.user_text();
        assert!(
            text.starts_with(
                "Not enough disk space: this download needs 1073741824.00 GB but only "
            ),
            "{text}"
        );
        assert!(text.ends_with(" GB is free"), "{text}");
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);
    }

    #[test]
    fn free_space_is_known_before_the_folder_exists() {
        let folder = TestFolder::new();
        assert!(free_space(folder.path()).unwrap() > 0);
        let new = folder.join("not").join("there yet");
        assert!(free_space(&new).unwrap() > 0);
        assert!(ensure_space(&new, 1).is_ok());
        assert!(!folder.join("not").exists());
        // A size that isn't known has nothing to be checked against.
        assert!(ensure_space(&new, 0).is_ok());
    }
}
