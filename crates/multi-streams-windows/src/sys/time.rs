//! Local time.

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::Time::{
    DYNAMIC_TIME_ZONE_INFORMATION, FileTimeToSystemTime, SystemTimeToFileTime,
    SystemTimeToTzSpecificLocalTimeEx,
};

/// 100 ns steps from 1601, where Windows begins, to 1970.
const EPOCH: i64 = 116_444_736_000_000_000;
const TICKS_A_MILLI: i64 = 10_000;
const TICKS_A_SECOND: i64 = 10_000_000;
/// The start of the year 30000, near the last Windows can write down.
const LAST: i64 = 8_961_798_528_000_000_000;

/// Seconds a time zone is ahead of UTC at a moment, by the rules of that year. Without one it is
/// the user's.
pub fn offset(unix_millis: i64, zone: Option<&DYNAMIC_TIME_ZONE_INFORMATION>) -> Option<i32> {
    // Away from both ends, so that local time can be written down too.
    let ticks = unix_millis
        .saturating_mul(TICKS_A_MILLI)
        .saturating_add(EPOCH)
        .clamp(TICKS_A_SECOND * 86_400 * 400, LAST);
    // The rest of a second is no part of an offset.
    let ticks = ticks - ticks % TICKS_A_SECOND;
    let moment = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let zone = zone.map_or(std::ptr::null(), |zone| zone as *const _);
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    let mut shown = FILETIME::default();
    // SAFETY: each reads and writes variables of ours. A null zone stands for the user's.
    let worked = unsafe {
        FileTimeToSystemTime(&moment, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTimeEx(zone, &utc, &mut local) != 0
            && SystemTimeToFileTime(&local, &mut shown) != 0
    };
    let shown = (i64::from(shown.dwHighDateTime) << 32) | i64::from(shown.dwLowDateTime);
    worked.then(|| ((shown - ticks) / TICKS_A_SECOND) as i32)
}

/// The rules Windows has for a time zone, by its English name.
#[cfg(test)]
pub fn zone_named(name: &str) -> Option<DYNAMIC_TIME_ZONE_INFORMATION> {
    use windows_sys::Win32::System::Time::EnumDynamicTimeZoneInformation;
    for index in 0.. {
        let mut zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
        // SAFETY: it writes to a variable of ours.
        if unsafe { EnumDynamicTimeZoneInformation(index, &mut zone) } != 0 {
            break;
        }
        let key = String::from_utf16_lossy(&zone.TimeZoneKeyName);
        if key.trim_end_matches('\0') == name {
            return Some(zone);
        }
    }
    None
}
