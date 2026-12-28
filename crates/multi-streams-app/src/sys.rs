//! The few Windows calls the app itself needs. All the unsafe code of this crate is here: each is a
//! plain call into Windows, with pointers that only have to last as long as the call.

use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStringExt as _;
use std::path::PathBuf;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::Globalization::{GetLocaleInfoEx, LOCALE_ITIME, LOCALE_RETURN_NUMBER};
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, GetSysColor,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_Downloads, FOLDERID_Profile, FOLDERID_RoamingAppData, SHGetKnownFolderPath,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsIconic, MB_ICONERROR, MB_OK,
    MessageBoxW, SPI_GETHIGHCONTRAST, SW_RESTORE, SetForegroundWindow, ShowWindow,
    SystemParametersInfoW,
};
use windows_sys::core::{BOOL, GUID};

use crate::look::Contrast;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// This process's own window with exactly this title, as its `HWND`. GPUI gives it out only through
/// a crate that this one may not use.
pub fn own_window(title: &str) -> Option<isize> {
    struct Search<'a> {
        title: &'a str,
        found: Option<isize>,
    }
    unsafe extern "system" fn look(window: HWND, data: LPARAM) -> BOOL {
        let mut process = 0;
        let mut text = [0u16; 128];
        // SAFETY: `data` is the `Search` below, alive for the whole enumeration and used by nobody
        // else in it. The other pointers and the length describe the locals above.
        let (search, length) = unsafe {
            GetWindowThreadProcessId(window, &mut process);
            if process != GetCurrentProcessId() {
                return 1;
            }
            let length = GetWindowTextW(window, text.as_mut_ptr(), text.len() as i32);
            (&mut *(data as *mut Search), length)
        };
        if String::from_utf16_lossy(&text[..length.max(0) as usize]) == search.title {
            search.found = Some(window as isize);
            return 0;
        }
        1
    }
    let mut search = Search { title, found: None };
    // SAFETY: `look` uses the pointer only during this call.
    unsafe { EnumWindows(Some(look), &raw mut search as LPARAM) };
    search.found
}

/// Brings a window to the front, out of the taskbar if it is down there. Windows may only let its
/// button flash.
pub fn bring_forward(window: isize) {
    let window = window as HWND;
    // SAFETY: a handle that is no longer a window makes these do nothing.
    unsafe {
        if IsIconic(window) != 0 {
            ShowWindow(window, SW_RESTORE);
        }
        SetForegroundWindow(window);
    }
}

/// Whether the user's clock has 24 hours.
pub fn has_24_hours() -> bool {
    let mut answer = 0u32;
    // SAFETY: with LOCALE_RETURN_NUMBER the answer is one u32, whose room is given in characters:
    // two. No name means the user's own settings.
    let written = unsafe {
        GetLocaleInfoEx(
            null(),
            LOCALE_ITIME | LOCALE_RETURN_NUMBER,
            (&raw mut answer).cast(),
            2,
        )
    };
    written == 0 || answer == 1
}

/// The user's colours while Windows' high contrast mode is on, else nothing.
pub fn contrast() -> Option<Contrast> {
    // SAFETY: all zero is a valid value of this struct of numbers and a pointer.
    let mut answer: HIGHCONTRASTW = unsafe { std::mem::zeroed() };
    answer.cbSize = size_of::<HIGHCONTRASTW>() as u32;
    // SAFETY: Windows fills in the struct, whose size is given twice, as it wants it.
    let known = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            answer.cbSize,
            (&raw mut answer).cast(),
            0,
        )
    };
    if known == 0 || answer.dwFlags & HCF_HIGHCONTRASTON == 0 {
        return None;
    }
    let colour = |which| {
        // SAFETY: only takes and gives a number. It is 0x00bbggrr.
        let [red, green, blue, _] = unsafe { GetSysColor(which) }.to_le_bytes();
        u32::from_be_bytes([0, red, green, blue])
    };
    Some(Contrast {
        window: colour(COLOR_WINDOW),
        text: colour(COLOR_WINDOWTEXT),
        highlight: colour(COLOR_HIGHLIGHT),
        on_highlight: colour(COLOR_HIGHLIGHTTEXT),
    })
}

fn known_folder(which: &GUID) -> Option<PathBuf> {
    let mut path: *mut u16 = null_mut();
    // SAFETY: on success `path` points to text that ends in 0, which is copied before it is freed.
    // Freeing it is due on failure too, when it is null, which is allowed.
    unsafe {
        let result = SHGetKnownFolderPath(which, 0, null_mut(), &mut path);
        let folder = (result == 0 && !path.is_null()).then(|| {
            let length = (0..).take_while(|at| *path.add(*at) != 0).count();
            let text = std::slice::from_raw_parts(path, length);
            PathBuf::from(OsString::from_wide(text))
        });
        CoTaskMemFree(path.cast::<c_void>());
        folder
    }
}

/// The user's own folders. Only where they are is asked; nothing in them is read.
pub struct Folders {
    pub downloads: PathBuf,
    pub home: PathBuf,
    pub roaming: PathBuf,
}

impl Folders {
    pub fn find() -> Option<Self> {
        let home = known_folder(&FOLDERID_Profile)?;
        Some(Self {
            downloads: known_folder(&FOLDERID_Downloads).unwrap_or_else(|| home.join("Downloads")),
            roaming: known_folder(&FOLDERID_RoamingAppData)?,
            home,
        })
    }
}

/// Says why the app can't start. For when there is no window to say it in. Waits for OK.
pub fn say(title: &str, text: &str) {
    let (title, text) = (wide(title), wide(text));
    // SAFETY: both texts end in 0 and outlive the call.
    unsafe {
        MessageBoxW(
            null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_says_where_the_folders_are() {
        let folders = Folders::find().unwrap();
        assert!(folders.home.is_absolute());
        assert!(folders.downloads.is_absolute());
        assert!(folders.roaming.is_absolute());
        assert_ne!(folders.home, folders.roaming);
    }

    #[test]
    fn a_window_that_is_not_there_is_not_found() {
        assert_eq!(own_window("no window has this title 5f1c"), None);
    }
}
