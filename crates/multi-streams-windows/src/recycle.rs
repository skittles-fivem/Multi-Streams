//! Moving files to the Recycle Bin, and never deleting them instead.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use multi_streams_types::error::{Error, ErrorKind};

use crate::sys::com::{self, Recycled};
use crate::{com_error, shell_path};

/// Needs COM on this thread. Says where the files are now.
pub fn recycle(files: &[PathBuf]) -> Result<Vec<PathBuf>, Error> {
    let mut there = Vec::new();
    for file in files {
        // Of all, before the first is moved.
        let plain = shell_path(file)?;
        if exists(file)? && !there.contains(&plain) {
            there.push(plain);
        }
    }
    if there.is_empty() {
        return Ok(Vec::new());
    }
    let Recycled {
        moved_to,
        no_bin,
        failed,
    } = com::recycle(&there).map_err(|e| com_error(&e))?;
    if let Some(file) = no_bin {
        return Err(no_recycle_bin(&file));
    }
    if let Some(code) = failed {
        return Err(copy_error(code.0 as u32));
    }
    // It can also end early without a word.
    for file in &there {
        if exists(file)? {
            return Err(Error::other(format!(
                "“{}” couldn’t be moved to the Recycle Bin. Try again.",
                name_of(file)
            )));
        }
    }
    Ok(moved_to)
}

/// Whether it is there, itself and not what a link leads to. On a drive that is gone nobody can
/// tell, so that is an error.
fn exists(file: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(file) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let drive = file.ancestors().last().unwrap_or(file);
            fs::metadata(drive).map_err(|e| Error::from_disk(&e))?;
            Ok(false)
        }
        Err(error) => Err(Error::from_disk(&error)),
    }
}

fn name_of(file: &Path) -> String {
    let name = file.file_name().unwrap_or(file.as_os_str());
    name.to_string_lossy().into_owned()
}

fn no_recycle_bin(file: &Path) -> Error {
    Error::new(
        ErrorKind::InvalidRequest,
        format!(
            "“{}” can’t go to the Recycle Bin: its drive has none, or the file is too large for \
             it. It hasn’t been deleted.",
            name_of(file)
        ),
    )
}

/// The shell has codes of its own for what goes wrong with files.
fn copy_error(code: u32) -> Error {
    let win32 = match code {
        // COPYENGINE_E_ACCESS_DENIED_SRC, _ACCESSDENIED_READONLY, _REQUIRES_ELEVATION
        0x8027_0021 | 0x8027_003f | 0x8027_0002 => 5,
        // COPYENGINE_E_SHARING_VIOLATION_SRC
        0x8027_0027 => 32,
        // COPYENGINE_E_PATH_NOT_FOUND_SRC
        0x8027_0023 => 3,
        _ => return com_error(&windows::core::HRESULT(code as i32).into()),
    };
    Error::from_disk(&io::Error::from_raw_os_error(win32))
}

#[cfg(test)]
mod tests {
    use multi_streams_testkit::folder::TestFolder;

    use super::*;
    use crate::on_own_thread;

    /// Takes what a test recycled out of the Recycle Bin again: the file, and the note beside it
    /// that says where it came from. Nothing else in there is touched.
    fn empty(moved_to: &[PathBuf]) {
        for file in moved_to {
            let name = file.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with("$R"), "{name}");
            assert!(file.to_str().unwrap().contains("$Recycle.Bin"), "{file:?}");
            if file.is_dir() {
                fs::remove_dir_all(file).unwrap();
            } else {
                fs::remove_file(file).unwrap();
            }
            fs::remove_file(file.with_file_name(name.replacen("$R", "$I", 1))).unwrap();
        }
    }

    fn recycle_now(files: &[PathBuf]) -> Result<Vec<PathBuf>, Error> {
        on_own_thread(|| recycle(files))
    }

    #[test]
    fn files_are_moved_to_the_recycle_bin_whole() {
        let folder = TestFolder::new();
        let odd = folder.join("ünï & 100% [1].bin");
        let gone = folder.join("gone.bin");
        fs::write(&odd, b"the bytes").unwrap();
        // Explorer ties these two together, and would take the folder along.
        let page = folder.join("page.html");
        fs::write(&page, b"page").unwrap();
        fs::create_dir(folder.join("page_files")).unwrap();
        fs::write(folder.join("page_files").join("theirs.txt"), b"theirs").unwrap();

        // Twice the same, and one as the disk code writes it.
        let verbatim = fs::canonicalize(&page).unwrap();
        let moved = recycle_now(&[odd.clone(), gone, odd.clone(), verbatim]).unwrap();
        let bytes = fs::read(&moved[0]).unwrap();
        // First, so that a failure leaves nothing in there.
        empty(&moved);
        assert_eq!(moved.len(), 2, "{moved:?}");
        assert_eq!(bytes, b"the bytes");
        assert_eq!(folder.names(), ["page_files"]);
        assert!(folder.join("page_files").join("theirs.txt").exists());

        // Again: nothing left to do.
        assert_eq!(recycle_now(&[odd]).unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_file_in_use_stays_and_says_so() {
        use std::os::windows::fs::OpenOptionsExt;
        let folder = TestFolder::new();
        let file = folder.join("held.bin");
        fs::write(&file, b"x").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        let error = recycle_now(std::slice::from_ref(&file)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{error}");
        drop(held);
        assert_eq!(fs::read(&file).unwrap(), b"x");
        // It can be tried again.
        empty(&recycle_now(&[file]).unwrap());
    }

    #[test]
    fn a_path_that_windows_would_read_differently_moves_nothing() {
        let folder = TestFolder::new();
        let good = folder.join("good.bin");
        fs::write(&good, b"x").unwrap();
        for bad in [
            PathBuf::from("good.bin"),
            folder.join("sub").join("..").join("good.bin"),
            folder.join("good.bin."),
        ] {
            let error = recycle_now(&[good.clone(), bad.clone()]).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{bad:?}");
            assert!(good.exists(), "{bad:?}");
        }
    }

    #[test]
    fn a_file_on_a_missing_drive_is_not_called_gone() {
        let missing = (b'D'..=b'Y')
            .map(|letter| PathBuf::from(format!("{}:\\", char::from(letter))))
            .find(|drive| !drive.exists());
        let file = missing.expect("a free letter").join("x.bin");
        assert!(recycle_now(&[file]).is_err());
    }

    /// A share has no Recycle Bin. This computer's own is one nobody had to set up, but not
    /// everybody may use it.
    #[test]
    fn without_a_recycle_bin_the_file_stays() {
        let folder = TestFolder::new();
        let file = folder.join("keep.bin");
        fs::write(&file, b"x").unwrap();
        let local = file.to_str().unwrap();
        let shared = PathBuf::from(format!(r"\\localhost\{}${}", &local[..1], &local[2..]));
        if !shared.exists() {
            eprintln!("SKIPPED: {shared:?} can't be reached");
            return;
        }
        let error = recycle_now(&[shared]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{error}");
        assert!(error.user_text().contains("keep.bin"), "{error}");
        assert_eq!(fs::read(&file).unwrap(), b"x");
    }

    #[test]
    fn the_shells_own_codes_get_a_kind() {
        assert_eq!(copy_error(0x8027_0021).kind(), ErrorKind::PermissionDenied);
        assert_eq!(copy_error(0x8027_0023).kind(), ErrorKind::FileNotFound);
        // E_ACCESSDENIED, as COM wraps it.
        assert_eq!(copy_error(0x8007_0005).kind(), ErrorKind::PermissionDenied);
        assert_eq!(copy_error(0x8000_4005).kind(), ErrorKind::Other);
    }
}
