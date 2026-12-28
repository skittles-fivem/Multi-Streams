//! The calls to Windows: the one module of this crate that may hold unsafe code. Each use says why
//! it is sound.
//!
//! What its parts offer is safe to call. A string for Windows is always a [`wide`] one held in a
//! variable until the call has returned, which is what "a string of ours" means below.

pub mod com;
pub mod notices;
pub mod pipe;
pub mod power;
pub mod registry;
pub mod time;

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;

use windows_sys::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

/// The first thing a program does. A library that is asked for by its bare name while it runs then
/// comes from Windows only, and never from the program's folder, where a download may have the name.
/// One asked for by its full path, such as a graphics driver's, is still found.
pub fn load_only_from_windows() {
    // SAFETY: only a number goes in. If it fails, all stays as it was.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
}

/// Text as Windows takes it, with the zero at its end. A zero inside would cut it short, and so
/// make it name something else: that is an error.
pub fn wide(text: impl AsRef<OsStr>) -> io::Result<Vec<u16>> {
    let mut units: Vec<u16> = text.as_ref().encode_wide().collect();
    if units.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    units.push(0);
    Ok(units)
}

/// What a call left behind that answers with 0 when it fails.
fn succeeded(answer: i32) -> io::Result<()> {
    if answer == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Something one thread waits for and another sets.
pub struct Signal(OwnedHandle);

impl Signal {
    /// One that goes out as soon as a wait has seen it.
    pub fn once() -> io::Result<Self> {
        Self::new(false)
    }

    /// One that stays set.
    pub fn lasting() -> io::Result<Self> {
        Self::new(true)
    }

    fn new(lasting: bool) -> io::Result<Self> {
        // SAFETY: no pointer but nulls, which stand for the defaults.
        let handle = unsafe { CreateEventW(ptr::null(), i32::from(lasting), 0, ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new handle, which nobody else has.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }

    pub fn set(&self) {
        // SAFETY: the handle is open for as long as `self` is. It can't fail on an event.
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }
}
