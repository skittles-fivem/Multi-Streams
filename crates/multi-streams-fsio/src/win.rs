//! The few Windows calls Rust's standard library has no safe form of, and this crate's only unsafe
//! code. Every function takes an open [`File`] or a path and hands back plain values.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, Prefix};
use std::ptr::{null, null_mut};

use windows_sys::Wdk::System::SystemServices::RtlUpcaseUnicodeChar;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_INVALID_FUNCTION, ERROR_INVALID_HANDLE,
    ERROR_INVALID_LEVEL, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_BASIC_INFO, FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    FILE_DISPOSITION_FLAG_ON_CLOSE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
    FILE_DISPOSITION_INFO_EX, FILE_ID_INFO, FILE_INFO_BY_HANDLE_CLASS, FILE_RENAME_INFO,
    FileAttributeTagInfo, FileBasicInfo, FileDispositionInfo, FileDispositionInfoEx, FileIdInfo,
    FileRenameInfo, GetDiskFreeSpaceExW, GetFileInformationByHandle, GetFileInformationByHandleEx,
    SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
use windows_sys::Win32::System::Threading::CreateMutexW;

/// What an open file or folder is.
#[derive(Clone, Copy, Debug)]
pub struct RawInfo {
    pub volume: u64,
    pub file: u128,
    pub attributes: u32,
    /// Zero unless it is a reparse point.
    pub reparse_tag: u32,
    pub links: u32,
    pub size: u64,
}

fn check(succeeded: i32) -> io::Result<()> {
    if succeeded == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Reads one of the fixed-size structures Windows keeps about a file.
///
/// # Safety
/// `T` must be the plain C structure that `class` stands for.
unsafe fn query<T: Default>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    let mut value = T::default();
    // SAFETY: the handle is open for as long as `file` is borrowed, and Windows writes at most
    // `size_of::<T>()` bytes to `value`, which the caller says is the right structure.
    check(unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            (&raw mut value).cast(),
            size_of::<T>() as u32,
        )
    })?;
    Ok(value)
}

/// # Safety
/// `T` must be the plain C structure that `class` stands for, with no pointers in it.
unsafe fn set<T>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS, value: &T) -> io::Result<()> {
    // SAFETY: the handle is open, and Windows only reads `size_of::<T>()` bytes of `value`.
    check(unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            class,
            (&raw const *value).cast(),
            size_of::<T>() as u32,
        )
    })
}

pub fn info(file: &File) -> io::Result<RawInfo> {
    let mut basic = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open and `basic` is the structure this call fills.
    check(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut basic) })?;

    let reparse_tag = if basic.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        // SAFETY: the structure this class stands for.
        unsafe { query::<FILE_ATTRIBUTE_TAG_INFO>(file, FileAttributeTagInfo) }?.ReparseTag
    } else {
        0
    };
    // ReFS needs all 128 bits. FAT, exFAT and some servers only know the older, shorter id.
    // SAFETY: the structure this class stands for.
    let (volume, id) = match unsafe { query::<FILE_ID_INFO>(file, FileIdInfo) } {
        Ok(id) => (
            id.VolumeSerialNumber,
            u128::from_le_bytes(id.FileId.Identifier),
        ),
        Err(_) => (
            u64::from(basic.dwVolumeSerialNumber),
            u128::from(basic.nFileIndexHigh) << 32 | u128::from(basic.nFileIndexLow),
        ),
    };
    if !tells_files_apart(id) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "This drive gives its files no numbers, so Multi Streams can’t tell its own from others. Choose another folder.",
        ));
    }
    Ok(RawInfo {
        volume,
        file: id,
        attributes: basic.dwFileAttributes,
        reparse_tag,
        links: basic.nNumberOfLinks,
        size: u64::from(basic.nFileSizeHigh) << 32 | u64::from(basic.nFileSizeLow),
    })
}

/// When a file was last written to, and when anything about it changed, in 100 ns since 1601. The
/// second is `None` on a drive that doesn't keep it.
pub fn times(file: &File) -> io::Result<(i64, Option<i64>)> {
    // SAFETY: the structure this class stands for.
    let basic = unsafe { query::<FILE_BASIC_INFO>(file, FileBasicInfo) }?;
    Ok((
        basic.LastWriteTime,
        Some(basic.ChangeTime).filter(|time| *time > 0),
    ))
}

/// Some network and virtual drives give every file the same number, or say that they have none.
fn tells_files_apart(id: u128) -> bool {
    id != 0 && id != u128::from(u64::MAX) && id != u128::MAX
}

/// Makes a file sparse; whether it did. Needs write access.
pub fn set_sparse(file: &File) -> bool {
    let mut returned = 0;
    // SAFETY: the handle is open, and this request takes and returns no data.
    let done = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            null(),
            0,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        )
    };
    done != 0
}

/// Renames an open file on its own volume. If anything already has that name, it fails with
/// `AlreadyExists`: Windows checks and renames in one step. Needs delete access.
pub fn rename_no_replace(file: &File, to: &Path) -> io::Result<()> {
    let name = verbatim(to)?;
    let name_at = offset_of!(FILE_RENAME_INFO, FileName);
    let name_bytes = size_of_val(name.as_slice());
    let too_long = || io::Error::from(io::ErrorKind::InvalidFilename);
    // Room for the name and the zero after it, in whole u64s so that the start is aligned.
    let length = size_of::<FILE_RENAME_INFO>().max(name_at + name_bytes + size_of::<u16>());
    let mut buffer = vec![0u64; length.div_ceil(size_of::<u64>())];
    let start = buffer.as_mut_ptr();
    let header = start.cast::<FILE_RENAME_INFO>();
    // SAFETY: the buffer is zeroed, aligned to 8 bytes as the structure needs, and holds the
    // structure and the whole name. Left zero, the header says not to replace anything.
    unsafe {
        (*header).FileNameLength = u32::try_from(name_bytes).map_err(|_| too_long())?;
        start
            .byte_add(name_at)
            .cast::<u16>()
            .copy_from_nonoverlapping(name.as_ptr(), name.len());
    }
    // SAFETY: the handle is open, and Windows reads only `length` bytes, all of them ours.
    check(unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfo,
            start.cast::<c_void>(),
            u32::try_from(length).map_err(|_| too_long())?,
        )
    })
}

/// Deletes the open file or empty folder. Needs delete access. The name is free again once this
/// handle is closed; where the drive can't do that, once every handle is.
pub fn delete(file: &File) -> io::Result<()> {
    let at_once = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    // SAFETY: the structure this class stands for.
    match unsafe { set(file, FileDispositionInfoEx, &at_once) } {
        Err(error) if is_unsupported(&error) => {
            // SAFETY: the structure this class stands for.
            unsafe {
                set(
                    file,
                    FileDispositionInfo,
                    &FILE_DISPOSITION_INFO { DeleteFile: 1 },
                )
            }
        }
        result => result,
    }
}

/// Has a file that was opened to be deleted once closed stay after all.
pub fn keep_when_closed(file: &File) -> io::Result<()> {
    let keep = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_ON_CLOSE,
    };
    // SAFETY: the structure this class stands for.
    unsafe { set(file, FileDispositionInfoEx, &keep) }
}

/// Takes `name` for as long as the result is kept, in any program of any user on this computer.
/// `None` if it is taken. Windows gives it back when a program ends, however it ends.
pub fn take_name(name: &str) -> io::Result<Option<OwnedHandle>> {
    let name: Vec<u16> = format!(r"Global\{name}")
        .encode_utf16()
        .chain([0])
        .collect();
    // SAFETY: the name ends in a zero and outlives the call; the attributes may be null.
    let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
    // Set whether or not it worked.
    let error = io::Error::last_os_error();
    let code = error.raw_os_error().map(|code| code as u32);
    if handle.is_null() {
        return match code {
            // Taken by another user, or by something of another kind.
            Some(ERROR_ACCESS_DENIED | ERROR_INVALID_HANDLE) => Ok(None),
            _ => Err(error),
        };
    }
    // SAFETY: the call succeeded, so the handle is open and only ours to close.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    Ok((code != Some(ERROR_ALREADY_EXISTS)).then_some(handle))
}

/// The capital Windows' file systems compare a UTF-16 unit by.
pub fn capital(unit: u16) -> u16 {
    // SAFETY: takes and returns a plain number.
    unsafe { RtlUpcaseUnicodeChar(unit) }
}

pub fn is_unsupported(error: &io::Error) -> bool {
    let code = error.raw_os_error().map(|code| code as u32);
    matches!(
        code,
        Some(
            ERROR_INVALID_FUNCTION
                | ERROR_NOT_SUPPORTED
                | ERROR_INVALID_PARAMETER
                | ERROR_INVALID_LEVEL
        )
    )
}

/// The bytes this user can still write to the drive that holds `folder`, quotas included.
pub fn free_space(folder: &Path) -> io::Result<u64> {
    let mut path = verbatim(folder)?;
    // A drive's root, or a share's, must end in a separator.
    if path.last() != Some(&u16::from(b'\\')) {
        path.push(u16::from(b'\\'));
    }
    path.push(0);
    let mut available = 0;
    // SAFETY: the path ends in a zero, `available` is ours, and the other results may be null.
    check(unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut available, null_mut(), null_mut()) })?;
    Ok(available)
}

/// The path in the form Windows takes exactly as written, however long, with no zero at the end.
pub fn verbatim(path: &Path) -> io::Result<Vec<u16>> {
    let path = std::path::absolute(path)?;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidFilename.into());
    }
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        match prefix.kind() {
            Prefix::Disk(_) => {
                wide.splice(..0, r"\\?\".encode_utf16());
            }
            Prefix::UNC(..) => {
                wide.splice(..2, r"\\?\UNC\".encode_utf16());
            }
            _ => {}
        }
    }
    Ok(wide)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_written_so_that_windows_takes_them_as_they_are() {
        for (path, expected) in [
            (r"C:\a\b.txt", r"\\?\C:\a\b.txt"),
            ("C:/a/b", r"\\?\C:\a\b"),
            (r"\\server\share\a", r"\\?\UNC\server\share\a"),
            (r"\\?\C:\a", r"\\?\C:\a"),
        ] {
            let wide = verbatim(Path::new(path)).unwrap();
            assert_eq!(String::from_utf16(&wide).unwrap(), expected);
        }
        assert!(verbatim(Path::new("C:\\a\0b")).is_err());
    }

    #[test]
    fn a_number_that_every_file_has_is_no_identity() {
        for none in [0, u128::from(u64::MAX), u128::MAX] {
            assert!(!tells_files_apart(none));
        }
        for some in [1, u128::from(u64::MAX) + 1, u128::MAX - 1] {
            assert!(tells_files_apart(some));
        }
    }

    #[test]
    fn a_name_is_taken_once_until_it_is_given_back() {
        let name = format!("Multi-Streams-test-{}", std::process::id());
        let first = take_name(&name).unwrap();
        assert!(first.is_some());
        assert!(take_name(&name).unwrap().is_none());
        drop(first);
        assert!(take_name(&name).unwrap().is_some());
    }
}
