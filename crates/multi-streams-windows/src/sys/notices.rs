//! A window nobody sees, for what Windows tells only windows: waking up, and the session's end.

use std::io;
use std::os::windows::io::RawHandle;
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Power::{
    RegisterSuspendResumeNotification, UnregisterSuspendResumeNotification,
};
use windows_sys::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, MSG, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESUSPEND, PostMessageW, PostQuitMessage, RegisterClassExW, SetWindowLongPtrW,
    WM_APP, WM_CLOSE, WM_ENDSESSION, WM_POWERBROADCAST, WM_QUERYENDSESSION, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::wide;

/// Ends the window. Not WM_CLOSE, which others send too.
const LEAVE: u32 = WM_APP + 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    Resumed,
    /// The process may be ended as soon as the listener returns.
    SessionEnding,
}

struct Listener<'a> {
    notice: &'a dyn Fn(Notice),
    /// Shown if saving takes so long that Windows asks the user about it.
    reason: Vec<u16>,
}

/// Makes the window, tells `ready` its handle, and passes on what it hears until it is told to
/// [`leave`]. `notice` is called from inside Windows, so it must not panic.
pub fn listen(reason: &str, notice: &dyn Fn(Notice), ready: impl FnOnce(isize)) -> io::Result<()> {
    let listener = Listener {
        notice,
        reason: wide(reason)?,
    };
    let class = wide("MultiStreams.Notices")?;
    // SAFETY: null is this program itself.
    let program = unsafe { GetModuleHandleW(ptr::null()) };
    let description = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: program,
        lpszClassName: class.as_ptr(),
        ..Default::default()
    };
    // SAFETY: the size is right, the name is a string of ours, and the function stays for as long
    // as the program does.
    if unsafe { RegisterClassExW(&description) } == 0 {
        let error = io::Error::last_os_error();
        // The class of an earlier window of ours.
        if error.raw_os_error() != Some(ERROR_CLASS_ALREADY_EXISTS as i32) {
            return Err(error);
        }
    }
    // Top level, not message-only: those aren't told of the session's end.
    // SAFETY: strings of ours, and no parent, menu or argument.
    let window = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            ptr::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            program,
            ptr::null(),
        )
    };
    if window.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the window is ours. It is destroyed below, before `listener` is gone, and until this
    // is set it leaves its messages to Windows.
    unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, &raw const listener as isize) };
    // A computer that sleeps with its network on tells only those who ask. Without this the older
    // broadcast is still heard.
    // SAFETY: the window is ours, and the flag says that it is one.
    let asked = unsafe {
        RegisterSuspendResumeNotification(window as RawHandle, DEVICE_NOTIFY_WINDOW_HANDLE)
    };
    ready(window as isize);

    let mut message = MSG::default();
    // SAFETY: `message` is ours to write to. 0 is the end, and -1 an error that can't get better.
    unsafe {
        while GetMessageW(&mut message, ptr::null_mut(), 0, 0) > 0 {
            DispatchMessageW(&message);
        }
        if asked != 0 as _ {
            UnregisterSuspendResumeNotification(asked);
        }
        SetWindowLongPtrW(window, GWLP_USERDATA, 0);
        DestroyWindow(window);
    }
    Ok(())
}

/// Ends [`listen`], from any thread.
pub fn leave(window: isize) {
    // SAFETY: a window handle is only a number to look up, and no pointers go with the message.
    unsafe { PostMessageW(window as HWND, LEAVE, 0, 0) };
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Windows calls this with a window of our class, on the thread that made it. The value
    // is 0, or the listener of `listen`, which is up the stack from here and never changed.
    let listener = unsafe {
        let address = GetWindowLongPtrW(window, GWLP_USERDATA) as *const Listener;
        address.as_ref()
    };
    let Some(listener) = listener else {
        // SAFETY: the arguments are passed on as they came.
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    };
    match message {
        WM_POWERBROADCAST => {
            if matches!(wparam as u32, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND) {
                (listener.notice)(Notice::Resumed);
            }
            1
        }
        // We don't stand in the way. It isn't certain yet: another app may still say no.
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wparam != 0 {
                // SAFETY: our window, on its own thread, and a string that outlives it.
                unsafe { ShutdownBlockReasonCreate(window, listener.reason.as_ptr()) };
                (listener.notice)(Notice::SessionEnding);
                // SAFETY: as above.
                unsafe { ShutdownBlockReasonDestroy(window) };
            }
            0
        }
        WM_CLOSE => 0,
        LEAVE => {
            // SAFETY: only numbers. It ends the loop of `listen`.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: the arguments are passed on as they came.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

/// Sends a window what Windows would send it, and waits until it has been dealt with.
#[cfg(test)]
pub fn send(window: isize, message: u32, wparam: usize) -> isize {
    send_with(window, message, wparam, 0)
}

/// For messages that carry no pointers, as all that the tests here use.
#[cfg(test)]
pub fn send_with(window: isize, message: u32, wparam: usize, lparam: isize) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;
    // SAFETY: a window handle is only a number to look up, and the rest are numbers too.
    unsafe { SendMessageW(window as HWND, message, wparam, lparam) }
}

/// The first window of a class whose title begins with a text.
#[cfg(test)]
pub fn window_titled(class: &str, title: &str) -> Option<isize> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowTextW};
    let class = wide(class).unwrap();
    let mut window = ptr::null_mut();
    loop {
        // SAFETY: a string of ours, and a buffer with its size.
        let found = unsafe {
            window = FindWindowExW(ptr::null_mut(), window, class.as_ptr(), ptr::null());
            let mut text = [0_u16; 512];
            let length = GetWindowTextW(window, text.as_mut_ptr(), text.len() as i32);
            String::from_utf16_lossy(&text[..length as usize])
        };
        if window.is_null() {
            return None;
        }
        if found.starts_with(title) {
            return Some(window as isize);
        }
    }
}
