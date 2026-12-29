//! The few Windows calls the trial needs, declared by hand so that no crate is added.
//!
//! Everything here touches only windows and memory of this process, but for [`end_session`].

use std::ffi::c_void;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::time::Duration;

type Handle = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Default)]
struct BitmapInfo {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bits: u16,
    compression: u32,
    image_size: u32,
    x_per_metre: i32,
    y_per_metre: i32,
    used: u32,
    important: u32,
    colours: [u32; 4],
}

#[repr(C)]
#[derive(Default)]
struct MemoryCounters {
    size: u32,
    faults: u32,
    peak_working_set: usize,
    working_set: usize,
    others: [usize; 4],
    pagefile: usize,
    peak_pagefile: usize,
}

#[repr(C)]
struct GdiplusStart {
    version: u32,
    callback: *const c_void,
    no_thread: i32,
    no_codecs: i32,
}

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

const PNG_ENCODER: Guid = Guid(
    0x557C_F406,
    0x1A04,
    0x11D3,
    [0x9A, 0x73, 0x00, 0x00, 0xF8, 0x1E, 0xF3, 0x2E],
);

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(callback: extern "system" fn(Handle, isize) -> i32, data: isize) -> i32;
    fn GetWindowThreadProcessId(window: Handle, process: *mut u32) -> u32;
    fn GetWindowTextW(window: Handle, text: *mut u16, length: i32) -> i32;
    fn IsWindowVisible(window: Handle) -> i32;
    fn PostMessageW(window: Handle, message: u32, w: usize, l: isize) -> i32;
    fn SendMessageW(window: Handle, message: u32, w: usize, l: isize) -> isize;
    fn GetWindowRect(window: Handle, rect: *mut Rect) -> i32;
    fn GetClientRect(window: Handle, rect: *mut Rect) -> i32;
    fn SetWindowPos(window: Handle, after: Handle, x: i32, y: i32, w: i32, h: i32, f: u32) -> i32;
    fn PrintWindow(window: Handle, dc: Handle, flags: u32) -> i32;
    fn GetDC(window: Handle) -> Handle;
    fn ReleaseDC(window: Handle, dc: Handle) -> i32;
    fn ShowWindow(window: Handle, how: i32) -> i32;
    fn GetDpiForWindow(window: Handle) -> u32;
    fn FindWindowExW(parent: Handle, after: Handle, class: *const u16, title: *const u16)
    -> Handle;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(dc: Handle) -> Handle;
    fn CreateDIBSection(
        dc: Handle,
        info: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: Handle,
        offset: u32,
    ) -> Handle;
    fn SelectObject(dc: Handle, object: Handle) -> Handle;
    fn DeleteObject(object: Handle) -> i32;
    fn DeleteDC(dc: Handle) -> i32;
    fn GdiFlush() -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetErrorMode(mode: u32) -> u32;
    fn GetCurrentProcess() -> Handle;
    fn GetCurrentProcessId() -> u32;
    fn GetProcessTimes(
        process: Handle,
        created: *mut u64,
        exited: *mut u64,
        kernel: *mut u64,
        user: *mut u64,
    ) -> i32;
    fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    fn K32GetProcessMemoryInfo(process: Handle, out: *mut MemoryCounters, size: u32) -> i32;
}

#[link(name = "gdiplus")]
unsafe extern "system" {
    fn GdiplusStartup(token: *mut usize, input: *const GdiplusStart, out: *mut c_void) -> i32;
    fn GdiplusShutdown(token: usize);
    fn GdipCreateBitmapFromScan0(
        width: i32,
        height: i32,
        stride: i32,
        format: i32,
        pixels: *const u8,
        bitmap: *mut Handle,
    ) -> i32;
    fn GdipSaveImageToFile(
        image: Handle,
        name: *const u16,
        encoder: *const Guid,
        options: *const c_void,
    ) -> i32;
    fn GdipDisposeImage(image: Handle) -> i32;
}

const WM_CLOSE: u32 = 0x0010;
const WM_GETOBJECT: u32 = 0x003D;
const UIA_ROOT: isize = -25;
/// Only the client area, and the version the compositor drew.
const PRINT_CLIENT_AS_COMPOSED: u32 = 1 | 2;
const PIXEL_FORMAT_32_RGB: i32 = 0x0002_2009;

/// A window of this process.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Hwnd(isize);

/// Finds this process's own window with exactly this title.
pub fn own_window(title: &str) -> Option<Hwnd> {
    struct Search<'a> {
        title: &'a str,
        found: Option<Hwnd>,
    }
    extern "system" fn look(window: Handle, data: isize) -> i32 {
        // SAFETY: `data` is the `Search` below, alive for the whole enumeration.
        let search = unsafe { &mut *(data as *mut Search) };
        let mut process = 0;
        let mut text = [0u16; 128];
        // SAFETY: the pointers and the length describe the locals above.
        let length = unsafe {
            GetWindowThreadProcessId(window, &mut process);
            if process != GetCurrentProcessId() {
                return 1;
            }
            GetWindowTextW(window, text.as_mut_ptr(), text.len() as i32)
        };
        if String::from_utf16_lossy(&text[..length.max(0) as usize]) == search.title {
            search.found = Some(Hwnd(window as isize));
            return 0;
        }
        1
    }
    let mut search = Search { title, found: None };
    // SAFETY: `look` only uses the pointer during this call.
    unsafe { EnumWindows(look, &raw mut search as isize) };
    search.found
}

/// Has this process, and those it starts from now on, fail without a message on the user's desktop.
pub fn fail_quietly() {
    const FAIL_CRITICAL_ERRORS: u32 = 1;
    const NO_FAULT_BOX: u32 = 2;
    // SAFETY: only a number goes in.
    unsafe { SetErrorMode(FAIL_CRITICAL_ERRORS | NO_FAULT_BOX) };
}

/// Tells a copy of the app, which the test started, that the user signs out. False if it has no
/// window that listens for that.
pub fn end_session(process: u32) -> bool {
    const WM_ENDSESSION: u32 = 0x0016;
    let class: Vec<u16> = "MultiStreams.Notices\0".encode_utf16().collect();
    let mut window = null_mut();
    loop {
        let mut owner = 0;
        // SAFETY: a class name that ends in 0, and a local to write to. Posting copies numbers.
        unsafe {
            window = FindWindowExW(null_mut(), window, class.as_ptr(), null());
            if window.is_null() {
                return false;
            }
            GetWindowThreadProcessId(window, &mut owner);
            if owner == process {
                return PostMessageW(window, WM_ENDSESSION, 1, 0) != 0;
            }
        }
    }
}

/// Whether a program has any window on the desktop, which the test started.
pub fn shows_a_window(process: u32) -> bool {
    struct Search {
        process: u32,
        is_found: bool,
    }
    extern "system" fn look(window: Handle, data: isize) -> i32 {
        // SAFETY: `data` is the `Search` below, alive for the whole enumeration.
        let search = unsafe { &mut *(data as *mut Search) };
        let mut owner = 0;
        // SAFETY: the pointer is of the local above.
        unsafe { GetWindowThreadProcessId(window, &mut owner) };
        if owner == search.process && Hwnd(window as isize).is_visible() {
            search.is_found = true;
            return 0;
        }
        1
    }
    let mut search = Search {
        process,
        is_found: false,
    };
    // SAFETY: `look` only uses the pointer during this call.
    unsafe { EnumWindows(look, &raw mut search as isize) };
    search.is_found
}

impl Hwnd {
    fn raw(self) -> Handle {
        self.0 as Handle
    }

    pub fn number(self) -> isize {
        self.0
    }

    pub fn from_number(number: isize) -> Self {
        Self(number)
    }

    pub fn is_visible(self) -> bool {
        // SAFETY: a stale handle is allowed and gives false.
        unsafe { IsWindowVisible(self.raw()) != 0 }
    }

    pub fn dpi(self) -> u32 {
        // SAFETY: a stale handle is allowed and gives 0.
        unsafe { GetDpiForWindow(self.raw()) }
    }

    /// Shows the window without giving it the keyboard.
    pub fn show_quietly(self) {
        const SHOW_NO_ACTIVATE: i32 = 4;
        // SAFETY: a stale handle just fails.
        unsafe { ShowWindow(self.raw(), SHOW_NO_ACTIVATE) };
    }

    /// What the title bar's close button sends.
    pub fn ask_to_close(self) {
        self.post(WM_CLOSE, 0, 0);
    }

    pub fn post(self, message: u32, w: usize, l: isize) {
        // SAFETY: posting copies plain numbers; a stale handle just fails.
        unsafe { PostMessageW(self.raw(), message, w, l) };
    }

    /// Asks for the accessibility tree as a screen reader would, which switches it on.
    /// Call on the window's own thread.
    pub fn ask_for_accessibility(self) {
        // SAFETY: a documented query message with plain numbers.
        unsafe { SendMessageW(self.raw(), WM_GETOBJECT, 0, UIA_ROOT) };
    }

    /// Moves the window without giving it the keyboard. Sizes are in real pixels.
    pub fn place(self, x: i32, y: i32, size: Option<(i32, i32)>) {
        const KEEP_SIZE: u32 = 0x0001;
        const KEEP_ORDER: u32 = 0x0004;
        const NO_ACTIVATE: u32 = 0x0010;
        // The app isn't asked for its smallest size then, which would depend on this screen.
        const NO_CHANGING: u32 = 0x0400;
        let (w, h) = size.unwrap_or_default();
        let keep = if size.is_none() { KEEP_SIZE } else { 0 };
        // SAFETY: a stale handle just fails.
        unsafe {
            SetWindowPos(
                self.raw(),
                null_mut(),
                x,
                y,
                w,
                h,
                keep | KEEP_ORDER | NO_ACTIVATE | NO_CHANGING,
            )
        };
    }

    /// The outer size that leaves this much room inside the frame.
    pub fn around(self, inside: (i32, i32)) -> (i32, i32) {
        let (mut outer, mut inner) = (Rect::default(), Rect::default());
        // SAFETY: two valid places; a stale handle leaves them empty.
        unsafe {
            GetWindowRect(self.raw(), &mut outer);
            GetClientRect(self.raw(), &mut inner);
        }
        (
            inside.0 + (outer.right - outer.left) - inner.right,
            inside.1 + (outer.bottom - outer.top) - inner.bottom,
        )
    }

    /// Copies what the compositor holds for this one window. It never reads the screen,
    /// so other windows and the desktop cannot appear in it.
    pub fn picture(self) -> io::Result<Picture> {
        let mut rect = Rect::default();
        // SAFETY: every handle made here is released below, and `bits` stays valid until
        // the bitmap is deleted, after the copy.
        unsafe {
            if GetClientRect(self.raw(), &mut rect) == 0 || rect.right <= 0 || rect.bottom <= 0 {
                return Err(io::Error::last_os_error());
            }
            let info = BitmapInfo {
                size: 40,
                width: rect.right,
                height: -rect.bottom,
                planes: 1,
                bits: 32,
                ..Default::default()
            };
            let screen = GetDC(null_mut());
            let dc = CreateCompatibleDC(screen);
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(dc, &info, 0, &mut bits, null_mut(), 0);
            let result = if bitmap.is_null() || bits.is_null() {
                Err(io::Error::last_os_error())
            } else {
                let before = SelectObject(dc, bitmap);
                let printed = PrintWindow(self.raw(), dc, PRINT_CLIENT_AS_COMPOSED);
                GdiFlush();
                let length = (rect.right * rect.bottom * 4) as usize;
                let pixels = std::slice::from_raw_parts(bits.cast::<u8>(), length).to_vec();
                SelectObject(dc, before);
                if printed == 0 {
                    Err(io::Error::other("the window could not be copied"))
                } else {
                    Ok(Picture {
                        width: rect.right as usize,
                        height: rect.bottom as usize,
                        pixels,
                    })
                }
            };
            DeleteObject(bitmap);
            DeleteDC(dc);
            ReleaseDC(null_mut(), screen);
            result
        }
    }
}

/// Pixels as blue, green, red, unused.
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pixels: Vec<u8>,
}

impl Picture {
    /// The colour at a place, as 0xRRGGBB.
    pub fn at(&self, x: usize, y: usize) -> u32 {
        let start = (y * self.width + x) * 4;
        let [b, g, r] = [0, 1, 2].map(|part| u32::from(self.pixels[start + part]));
        r << 16 | g << 8 | b
    }

    /// How many pixels have a colour within `slack` of this one, per channel.
    pub fn count(&self, colour: u32, slack: u32) -> usize {
        self.count_in((0..self.width, 0..self.height), colour, slack)
    }

    /// The same, but only inside these columns and rows.
    pub fn count_in(
        &self,
        (across, down): (Range<usize>, Range<usize>),
        colour: u32,
        slack: u32,
    ) -> usize {
        let near = |a: u32, b: u32| (a & 255).abs_diff(b & 255) <= slack;
        let across = across.start..across.end.min(self.width);
        (down.start..down.end.min(self.height))
            .flat_map(|y| across.clone().map(move |x| (x, y)))
            .map(|(x, y)| self.at(x, y))
            .filter(|&seen| {
                [0, 8, 16]
                    .iter()
                    .all(|bit| near(seen >> bit, colour >> bit))
            })
            .count()
    }

    pub fn is_blank(&self) -> bool {
        let first = self.at(0, 0);
        (0..self.width * self.height)
            .step_by(7)
            .all(|index| self.at(index % self.width, index / self.width) == first)
    }

    /// Writes a PNG with the encoder that ships in Windows.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let name: Vec<u16> = path
            .to_string_lossy()
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let start = GdiplusStart {
            version: 1,
            callback: null(),
            no_thread: 0,
            no_codecs: 0,
        };
        let mut token = 0;
        let mut bitmap = null_mut();
        // SAFETY: the pixels outlive the bitmap, which is disposed of before returning.
        let status = unsafe {
            let mut status = GdiplusStartup(&mut token, &start, null_mut());
            if status == 0 {
                status = GdipCreateBitmapFromScan0(
                    self.width as i32,
                    self.height as i32,
                    self.width as i32 * 4,
                    PIXEL_FORMAT_32_RGB,
                    self.pixels.as_ptr(),
                    &mut bitmap,
                );
                if status == 0 {
                    status = GdipSaveImageToFile(bitmap, name.as_ptr(), &PNG_ENCODER, null());
                    GdipDisposeImage(bitmap);
                }
                GdiplusShutdown(token);
            }
            status
        };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::other(format!("GDI+ status {status}")))
        }
    }
}

/// Processor time this process has used so far, over all cores.
pub fn cpu_time() -> Duration {
    let (mut created, mut exited, mut kernel, mut user) = (0, 0, 0, 0);
    // SAFETY: four valid places for four file times.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    Duration::from_nanos((kernel + user) * 100)
}

/// Idle and total processor time of the whole PC since it started, in 100 ns, all cores.
pub fn pc_time() -> (u64, u64) {
    let (mut idle, mut kernel, mut user) = (0, 0, 0);
    // SAFETY: three valid places for three file times.
    unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    // Windows counts idle time as kernel time.
    (idle, kernel + user)
}

/// Memory in use and committed, in bytes.
pub fn memory() -> (usize, usize) {
    let mut counters = MemoryCounters::default();
    let size = size_of::<MemoryCounters>() as u32;
    counters.size = size;
    // SAFETY: the size given is the size of the struct passed.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    (counters.working_set, counters.pagefile)
}
