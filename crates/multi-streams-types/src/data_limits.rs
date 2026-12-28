//! The calendar periods a network's data limit counts in: days, weeks from Monday and months, by
//! local time.

use crate::schedule::{LocalDateTime, TimeZone, start_of_day};
use crate::state::{DataLimitPeriod, UnixMillis};

impl DataLimitPeriod {
    /// How the data used in it is described: "11.7 of 50 GB this month".
    pub const fn usage_label(self) -> &'static str {
        match self {
            Self::Day => "today",
            Self::Week => "this week",
            Self::Month => "this month",
        }
    }
}

/// Names the period a moment is in: "2026-10-05" for a day, the same for the week that starts on
/// that Monday, "2026-10" for a month. The data used is saved under it, and starts again at 0 when
/// it changes.
pub fn data_period_key(period: DataLimitPeriod, at: UnixMillis, zone: &dyn TimeZone) -> String {
    let now = LocalDateTime::at(at, zone);
    let first_day = match period {
        DataLimitPeriod::Day | DataLimitPeriod::Month => now,
        DataLimitPeriod::Week => now.plus_days(-days_since_monday(&now)),
    };
    let (year, month, day) = first_day.year_month_day();
    match period {
        DataLimitPeriod::Month => format!("{year}-{month:02}"),
        DataLimitPeriod::Day | DataLimitPeriod::Week => format!("{year}-{month:02}-{day:02}"),
    }
}

/// When the period a moment is in ends: the next local midnight, the one that starts a Monday, or
/// the one that starts a month.
pub fn next_data_reset(period: DataLimitPeriod, at: UnixMillis, zone: &dyn TimeZone) -> UnixMillis {
    let now = LocalDateTime::at(at, zone);
    let days = match period {
        DataLimitPeriod::Day => 1,
        DataLimitPeriod::Week => 7 - days_since_monday(&now),
        DataLimitPeriod::Month => {
            // 31 days after its first, any month has given way to the next.
            let first = 1 - day_of_month(&now);
            let next_month = now.plus_days(first + 31);
            first + 31 + 1 - day_of_month(&next_month)
        }
    };
    start_of_day(now.day_number() + days, zone)
}

fn days_since_monday(date: &LocalDateTime) -> i64 {
    // Weekdays count from Sunday.
    (date.day_number() + 3).rem_euclid(7)
}

fn day_of_month(date: &LocalDateTime) -> i64 {
    let (_, _, day) = date.year_month_day();
    i64::from(day)
}

#[cfg(test)]
mod tests {
    use super::DataLimitPeriod::{Day, Month, Week};
    use super::*;
    use crate::schedule::tests::{new_york, new_york_time};
    use multi_streams_testkit::Random;

    const MINUTE: i64 = 60_000;

    // --- e2e/limits.spec.ts ---

    #[test]
    fn calendar_periods_use_local_midnight_monday_weeks_and_correct_year_boundaries() {
        let zone = new_york();
        let key = |period, at| data_period_key(period, at, &zone);
        let reset = |period, at| next_data_reset(period, at, &zone);
        let midnight = |year, month, day| new_york_time(year, month, day, 0, 0);
        let sunday = midnight(2026, 10, 5) - 1;
        let monday = midnight(2026, 10, 5);
        assert_eq!(key(Week, sunday), "2026-09-28");
        assert_eq!(key(Week, monday), "2026-10-05");
        assert_eq!(reset(Day, sunday), monday);
        assert_eq!(reset(Week, sunday), monday);
        assert_eq!(reset(Week, monday), midnight(2026, 10, 12));
        let new_year = midnight(2027, 1, 1);
        assert_eq!(reset(Month, new_year - 60 * MINUTE), new_year);
        assert_eq!(key(Month, new_year), "2027-01");
    }

    // --- new ---

    #[test]
    fn a_day_with_a_change_of_clocks_still_ends_at_midnight() {
        let zone = new_york();
        for (month, day, hours) in [(3, 8, 23), (11, 1, 25), (7, 1, 24)] {
            let start = new_york_time(2026, month, day, 0, 0);
            assert_eq!(
                next_data_reset(Day, start, &zone) - start,
                hours * 60 * MINUTE
            );
            assert_eq!(
                data_period_key(Day, start, &zone),
                format!("2026-{month:02}-{day:02}")
            );
        }
    }

    #[test]
    fn usage_reads_with_its_period() {
        assert_eq!(
            [Day, Week, Month].map(DataLimitPeriod::usage_label),
            ["today", "this week", "this month"]
        );
    }

    #[test]
    fn a_key_holds_until_the_reset_and_changes_at_it() {
        let zone = new_york();
        let mut random = Random(5);
        for _ in 0..5_000 {
            // Either side of 1970, by about two centuries.
            let at = random.below(1 << 43) as i64 - (1 << 42);
            for period in [Day, Week, Month] {
                let key = |at| data_period_key(period, at, &zone);
                let reset = next_data_reset(period, at, &zone);
                assert!(reset > at, "{at}");
                assert_eq!(key(reset - 1), key(at), "{period:?} {at}");
                assert_ne!(key(reset), key(at), "{period:?} {at}");
                assert_eq!(LocalDateTime::at(reset, &zone).minute_of_day(), 0);
            }
        }
        for at in [i64::MIN, i64::MAX] {
            for period in [Day, Week, Month] {
                assert!(!data_period_key(period, at, &zone).is_empty());
                next_data_reset(period, at, &zone);
            }
        }
    }
}
