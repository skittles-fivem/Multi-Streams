//! Finding a free name for a download, and taking it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use multi_streams_types::error::{Error, ErrorKind};

use crate::disk;
use crate::names::{CandidateNames, NameUse, PARTIAL_SUFFIX, SafeFileName};

/// Offers the names to try in `folder`, creating it if need be, until `take` takes one: it answers
/// `None`, or fails with `AlreadyExists`, to pass. The path taken, and what `take` made there.
///
/// Names in use, or reserved by another download's partial file, aren't offered.
pub fn claim<T>(
    folder: &Path,
    name: &SafeFileName,
    name_use: NameUse,
    mut take: impl FnMut(&Path) -> io::Result<Option<T>>,
) -> Result<(PathBuf, T), Error> {
    must_be_absolute(folder)?;
    let from_disk = |error: io::Error| Error::from_disk(&error);
    fs::create_dir_all(folder).map_err(from_disk)?;
    let names = CandidateNames::new(name.clone(), name_use);
    for name in names.iter() {
        let path = folder.join(&name);
        if disk::exists(&path).map_err(from_disk)?
            || disk::exists(&folder.join(name + PARTIAL_SUFFIX)).map_err(from_disk)?
        {
            continue;
        }
        match take(&path) {
            Ok(Some(made)) => return Ok((path, made)),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(from_disk(error)),
        }
    }
    Err(names.none_free(folder))
}

/// A path from a damaged record could otherwise mean something below whatever folder the app was
/// started from.
pub fn must_be_absolute(path: &Path) -> Result<(), Error> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::InvalidRequest,
            "The download folder must be a full path.",
        ))
    }
}
