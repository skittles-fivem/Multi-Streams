//! Local time.

use multi_streams_types::schedule::TimeZone;
use multi_streams_types::state::UnixMillis;

use crate::sys::time::offset;

/// The user's time zone, asked of Windows each time, as it can be changed while the app runs.
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalZone;

impl TimeZone for LocalZone {
    fn offset_seconds(&self, at: UnixMillis) -> i32 {
        // Windows always has an answer for a moment it can write down, and it gets no other.
        offset(at, None).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::time::zone_named;

    fn in_zone(name: &str, at: UnixMillis) -> i32 {
        offset(at, Some(&zone_named(name).unwrap())).unwrap()
    }

    #[test]
    fn the_offset_is_that_of_the_moment_asked_for() {
        const NEW_YORK: &str = "Eastern Standard Time";
        // 2026-01-15 and 2026-07-15, 12:00 UTC.
        assert_eq!(in_zone(NEW_YORK, 1_768_478_400_000), -18_000);
        assert_eq!(in_zone(NEW_YORK, 1_784_116_800_000), -14_400);
        assert_eq!(in_zone("India Standard Time", 1_784_116_800_000), 19_800);
        assert_eq!(in_zone("UTC", 1_784_116_800_000), 0);
        // The very second summer time began in 2026: 8 March, 7:00 UTC.
        assert_eq!(in_zone(NEW_YORK, 1_772_953_200_000 - 1), -18_000);
        assert_eq!(in_zone(NEW_YORK, 1_772_953_200_000), -14_400);
        // By the rules of that year: 20 March was winter in 2006, and summer in 2007.
        assert_eq!(in_zone(NEW_YORK, 1_142_856_000_000), -18_000);
        assert_eq!(in_zone(NEW_YORK, 1_174_392_000_000), -14_400);
    }

    #[test]
    fn any_moment_has_an_offset() {
        for at in [UnixMillis::MIN, -1, 0, 1, UnixMillis::MAX] {
            let offset = offset(at, None).expect("an offset");
            assert!(offset.abs() <= 16 * 3600, "{at}: {offset}");
            assert_eq!(LocalZone.offset_seconds(at), offset);
        }
    }
}
