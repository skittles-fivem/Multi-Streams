//! Keeping the computer awake.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Power::{
    PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
};
use windows_sys::Win32::System::Threading::{
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};

use super::{succeeded, wide};

/// Keeps the computer, not its screen, from going to sleep for as long as it is held. Windows drops
/// it with the process too, however that ends.
pub struct Awake(#[expect(dead_code, reason = "held for its end")] OwnedHandle);

impl Awake {
    /// `reason` is what `powercfg /requests` shows.
    pub fn new(reason: &str) -> io::Result<Self> {
        let mut reason = wide(reason)?;
        let context = REASON_CONTEXT {
            // POWER_REQUEST_CONTEXT_VERSION
            Version: 0,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: reason.as_mut_ptr(),
            },
        };
        // SAFETY: the flag says which part of the union is set: a string of ours, which is copied.
        let handle = unsafe { PowerCreateRequest(&context) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new handle, which nobody else has.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        // SAFETY: the handle is open, and of this kind.
        succeeded(unsafe { PowerSetRequest(handle.as_raw_handle(), PowerRequestSystemRequired) })?;
        Ok(Self(handle))
    }
}

/// Whether anything at all keeps this computer awake.
#[cfg(test)]
pub fn something_keeps_awake() -> bool {
    use windows_sys::Win32::System::Power::{
        CallNtPowerInformation, ES_SYSTEM_REQUIRED, SystemExecutionState,
    };
    let mut state = 0_u32;
    // SAFETY: this question takes nothing, and answers with 4 bytes.
    let status = unsafe {
        CallNtPowerInformation(
            SystemExecutionState,
            std::ptr::null(),
            0,
            (&raw mut state).cast(),
            size_of::<u32>() as u32,
        )
    };
    assert_eq!(status, 0);
    state & ES_SYSTEM_REQUIRED != 0
}
