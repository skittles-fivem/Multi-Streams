//! The registry, below HKEY_CURRENT_USER and nowhere else.

use std::io;
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW,
    RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
};

use super::wide;

fn result(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        return Ok(());
    }
    Err(io::Error::from_raw_os_error(code as i32))
}

/// The same, with nothing to take away being as good.
fn gone(code: u32) -> io::Result<()> {
    if code == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    result(code)
}

/// Writes a text, and makes the key if need be. The empty name is the key's own value.
pub fn set_text(key: &str, name: &str, text: &str) -> io::Result<()> {
    let (key, name, text) = (wide(key)?, wide(name)?, wide(text)?);
    let bytes = u32::try_from(size_of_val(text.as_slice())).map_err(io::Error::other)?;
    // SAFETY: strings of ours, and the length of the last in bytes, with its zero.
    result(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            REG_SZ,
            text.as_ptr().cast(),
            bytes,
        )
    })
}

/// A text, or `None` when there is none.
pub fn text(key: &str, name: &str) -> io::Result<Option<String>> {
    let Some(bytes) = value(key, name, RRF_RT_REG_SZ)? else {
        return Ok(None);
    };
    let (units, _) = bytes.as_chunks();
    let mut units: Vec<u16> = units.iter().map(|unit| u16::from_ne_bytes(*unit)).collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    Ok(Some(String::from_utf16_lossy(&units)))
}

/// Raw bytes, or `None` when there are none.
pub fn bytes(key: &str, name: &str) -> io::Result<Option<Vec<u8>>> {
    value(key, name, RRF_RT_REG_BINARY)
}

fn value(key: &str, name: &str, kind: u32) -> io::Result<Option<Vec<u8>>> {
    let (key, name) = (wide(key)?, wide(name)?);
    let mut found = vec![0_u8; 1024];
    loop {
        let mut size = u32::try_from(found.len()).map_err(io::Error::other)?;
        // SAFETY: strings of ours, and a buffer with its size.
        let code = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                kind,
                ptr::null_mut(),
                found.as_mut_ptr().cast(),
                &mut size,
            )
        };
        match code {
            ERROR_FILE_NOT_FOUND => return Ok(None),
            // The size it asks for can be out of date by the next try.
            ERROR_MORE_DATA => found.resize((size as usize).max(found.len() * 2), 0),
            code => {
                result(code)?;
                found.truncate(size as usize);
                return Ok(Some(found));
            }
        }
    }
}

/// Takes away one value.
pub fn remove_value(key: &str, name: &str) -> io::Result<()> {
    let (key, name) = (wide(key)?, wide(name)?);
    // SAFETY: strings of ours.
    gone(unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) })
}

/// Takes away a key and all below it.
pub fn remove_key(key: &str) -> io::Result<()> {
    if key.is_empty() || key.starts_with('\\') || key.ends_with('\\') {
        // An empty name would stand for everything the user has.
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let key = wide(key)?;
    // SAFETY: a string of ours, and not an empty one.
    gone(unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) })
}

/// Writes raw bytes, as only Windows does outside of tests.
#[cfg(test)]
pub fn set_bytes(key: &str, name: &str, bytes: &[u8]) -> io::Result<()> {
    use windows_sys::Win32::System::Registry::REG_BINARY;
    let (key, name) = (wide(key)?, wide(name)?);
    // SAFETY: strings of ours, and the length of the bytes.
    result(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            REG_BINARY,
            bytes.as_ptr().cast(),
            bytes.len() as u32,
        )
    })
}
