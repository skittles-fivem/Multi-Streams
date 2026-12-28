//! What the standard library lacks: Windows' data protection (DPAPI) for the current user, and
//! renaming without replacing. The only unsafe code in this crate.
#![allow(unsafe_code)]

use std::hint::black_box;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::{io, slice};

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

/// Only this Windows user, on this computer, can undo it.
pub(crate) fn protect(plain: &[u8]) -> io::Result<Vec<u8>> {
    let input = blob(plain)?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` describes `plain`, which outlives the call and is only read. The optional
    // pointers may be null. `output` is valid to write to, and `take` owns what is put there.
    let done = unsafe {
        CryptProtectData(
            &input,
            null(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(take(output))
}

pub(crate) fn unprotect(sealed: &[u8]) -> io::Result<Vec<u8>> {
    let input = blob(sealed)?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as in `protect`; the description may be null, as it isn't wanted.
    let done = unsafe {
        CryptUnprotectData(
            &input,
            null_mut(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(take(output))
}

fn blob(bytes: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).map_err(|_| io::ErrorKind::FileTooLarge)?,
        pbData: bytes.as_ptr().cast_mut(),
    })
}

/// Renames a file or folder on its own drive. `AlreadyExists` if anything has the new name.
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (wide(from)?, wide(to)?);
    // SAFETY: both end in a zero and outlive the call, which only reads them.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// With a zero at the end, in the form that may be longer than 260 characters.
fn wide(path: &Path) -> io::Result<Vec<u16>> {
    const VERBATIM: &str = r"\\?\";
    let path = std::path::absolute(path)?;
    let path: Vec<u16> = path.as_os_str().encode_wide().collect();
    let units = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
    let mut wide = if path.starts_with(&units(VERBATIM)) {
        path
    } else if let Some(share) = path.strip_prefix(&units(r"\\")[..]) {
        [&units(r"\\?\UNC\")[..], share].concat()
    } else {
        [&units(VERBATIM)[..], &path].concat()
    };
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    wide.push(0);
    Ok(wide)
}

/// Copies what Windows allocated for a call that succeeded, then clears and frees it.
fn take(output: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if output.pbData.is_null() {
        return Vec::new();
    }
    // SAFETY: the call succeeded, so `pbData` points to `cbData` bytes that are ours alone until
    // they are freed, once, below. A u32 always fits in a usize on Windows.
    unsafe {
        let bytes = slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let copy = bytes.to_vec();
        bytes.fill(0);
        black_box(&*bytes);
        LocalFree(output.pbData.cast());
        copy
    }
}
