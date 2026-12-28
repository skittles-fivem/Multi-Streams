//! A named pipe between two copies of the app, for the same user only.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::ptr;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile,
    SECURITY_IDENTIFICATION, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, INFINITE, OpenProcessToken, WaitForMultipleObjects,
};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use super::{Signal, succeeded, wide};

const BUFFER: u32 = 4096;

/// The user this process runs as, as Windows writes it: S-1-5-...
pub fn user() -> io::Result<String> {
    let mut token = ptr::null_mut();
    // SAFETY: the process' own handle needs no closing, and `token` is ours to write to.
    succeeded(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
    // SAFETY: a new handle, which nobody else has.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // Of u64s, so that the structure at its start is aligned. The largest there is takes 84 bytes.
    let mut found = [0_u64; 32];
    let mut size = 0;
    // SAFETY: the buffer is as large as we say. On success it starts with a TOKEN_USER, whose
    // pointer leads into the same buffer.
    unsafe {
        succeeded(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            found.as_mut_ptr().cast(),
            size_of_val(&found) as u32,
            &mut size,
        ))?;
        written((*found.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

/// # Safety
///
/// `sid` leads to a valid one.
unsafe fn written(sid: PSID) -> io::Result<String> {
    let mut text = ptr::null_mut();
    // SAFETY: as promised above. The text is made for us, ends in a zero and is freed once.
    unsafe {
        succeeded(ConvertSidToStringSidW(sid, &mut text))?;
        let length = (0..).take_while(|&at| *text.add(at) != 0).count();
        let copy = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        Ok(copy)
    }
}

/// One end of the pipe.
pub struct Pipe(OwnedHandle);

/// Makes the pipe, which only this user can open, and only from this computer. It is an
/// error if there is one of that name already, whoever made it.
pub fn create(name: &str, user: &str) -> io::Result<Pipe> {
    let name = wide(name)?;
    // Owned by the user, and open to nobody else. The label lets a copy started normally reach one
    // that runs as administrator.
    let rights = wide(format!("O:{user}D:P(A;;GA;;;{user})S:(ML;;NW;;;ME)"))?;
    let mut descriptor = ptr::null_mut();
    // SAFETY: strings of ours. The descriptor is made for us, used by one call, which copies it,
    // and freed once.
    let handle = unsafe {
        succeeded(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            rights.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        ))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.cast(),
            bInheritHandle: 0,
        };
        let handle = CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            BUFFER,
            BUFFER,
            0,
            &attributes,
        );
        let error = io::Error::last_os_error();
        LocalFree(descriptor.cast());
        if handle == INVALID_HANDLE_VALUE {
            return Err(error);
        }
        handle
    };
    // SAFETY: a new handle, which nobody else has.
    Ok(Pipe(unsafe { OwnedHandle::from_raw_handle(handle) }))
}

/// Opens a pipe another copy made. What answers can learn who we are, but not act for us.
pub fn open(name: &str) -> io::Result<Pipe> {
    let file: File = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OVERLAPPED)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(name)?;
    Ok(Pipe(file.into()))
}

/// Waits until a pipe that is busy with someone else is free. It may be taken again by then.
pub fn wait_until_free(name: &str, longest: Duration) -> io::Result<()> {
    let name = wide(name)?;
    // 0 would mean the pipe's own choice.
    let millis = u32::try_from(longest.as_millis()).unwrap_or(u32::MAX - 1);
    // SAFETY: a string of ours.
    succeeded(unsafe { WaitNamedPipeW(name.as_ptr(), millis.max(1)) })
}

impl Pipe {
    fn raw(&self) -> RawHandle {
        self.0.as_raw_handle()
    }

    /// Who made the pipe.
    pub fn owner(&self) -> io::Result<String> {
        let mut owner = ptr::null_mut();
        let mut descriptor = ptr::null_mut();
        // SAFETY: `owner` leads into the descriptor, which is made for us and freed once, after
        // the last use of either.
        unsafe {
            let code = GetSecurityInfo(
                self.raw(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            );
            if code != 0 {
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            let text = written(owner);
            LocalFree(descriptor.cast());
            text
        }
    }

    /// Lets the copy at the other end come to the front, which Windows allows only to the one the
    /// user has just started: us.
    pub fn let_server_come_forward(&self) {
        let mut process = 0;
        // SAFETY: the handle is open, and `process` ours to write to. Best effort.
        unsafe {
            if GetNamedPipeServerProcessId(self.raw(), &mut process) != 0 {
                AllowSetForegroundWindow(process);
            }
        }
    }

    /// Waits for someone to open it.
    pub fn accept(&self, stop: &Signal) -> io::Result<()> {
        let waited = self.overlapped(None, Some(stop), |overlapped| {
            // SAFETY: `overlapped` lasts until the operation has ended: see there.
            unsafe { ConnectNamedPipe(self.raw(), overlapped) }
        });
        match waited {
            // They were quicker.
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) => Ok(()),
            other => other.map(drop),
        }
    }

    /// Ends one visit, so that [`Self::accept`] can wait for the next.
    pub fn end_visit(&self) {
        // SAFETY: the handle is open.
        unsafe { DisconnectNamedPipe(self.raw()) };
    }

    /// Reads some bytes: none only at the end.
    pub fn read(
        &self,
        into: &mut [u8],
        until: Instant,
        stop: Option<&Signal>,
    ) -> io::Result<usize> {
        let length = u32::try_from(into.len()).unwrap_or(u32::MAX);
        let read = self.overlapped(Some(until), stop, |overlapped| {
            // SAFETY: the buffer is as long as we say, and it and `overlapped` last until the
            // operation has ended.
            unsafe {
                ReadFile(
                    self.raw(),
                    into.as_mut_ptr(),
                    length,
                    ptr::null_mut(),
                    overlapped,
                )
            }
        });
        match read {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(0),
            other => other,
        }
    }

    pub fn write_all(
        &self,
        mut bytes: &[u8],
        until: Instant,
        stop: Option<&Signal>,
    ) -> io::Result<()> {
        while !bytes.is_empty() {
            let length = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
            let written = self.overlapped(Some(until), stop, |overlapped| {
                // SAFETY: as in `read`.
                unsafe {
                    WriteFile(
                        self.raw(),
                        bytes.as_ptr(),
                        length,
                        ptr::null_mut(),
                        overlapped,
                    )
                }
            })?;
            bytes = &bytes[written..];
        }
        Ok(())
    }

    /// Starts an operation and waits for its end, for the signal, or until it is too late, and says
    /// how many bytes it moved. Whichever way it returns, Windows is done with what `start` handed
    /// it.
    fn overlapped(
        &self,
        until: Option<Instant>,
        stop: Option<&Signal>,
        start: impl FnOnce(*mut OVERLAPPED) -> i32,
    ) -> io::Result<usize> {
        let done = Signal::lasting()?;
        let mut overlapped = OVERLAPPED {
            hEvent: done.0.as_raw_handle(),
            ..Default::default()
        };
        let overlapped = &raw mut overlapped;
        if start(overlapped) == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
        }
        let mut handles = vec![done.0.as_raw_handle()];
        handles.extend(stop.map(|stop| stop.0.as_raw_handle()));
        let millis = until.map_or(INFINITE, |until| {
            let left = until.saturating_duration_since(Instant::now());
            u32::try_from(left.as_millis()).unwrap_or(INFINITE - 1)
        });
        // SAFETY: handles that are open, as many as we say.
        let waited =
            unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, millis) };
        let mut moved = 0;
        // SAFETY: `overlapped` belongs to this very operation. The last call waits until Windows
        // is done with it, also after a cancel, so it may go when this returns.
        let ended = unsafe {
            if waited != WAIT_OBJECT_0 {
                CancelIoEx(self.raw(), overlapped);
            }
            succeeded(GetOverlappedResult(self.raw(), overlapped, &mut moved, 1))
        };
        // It may have ended well just before the cancel.
        if waited != WAIT_OBJECT_0 && ended.is_err() {
            return Err(if waited == WAIT_OBJECT_0 + 1 {
                io::ErrorKind::Interrupted.into()
            } else {
                io::ErrorKind::TimedOut.into()
            });
        }
        ended.map(|()| moved as usize)
    }
}
