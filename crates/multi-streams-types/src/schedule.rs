//! When downloads may run, and the local time that takes.
//!
//! Nothing here reads the clock or the system's time zone. Both are parameters: a moment, and a
//! [`TimeZone`] that says how far local time is ahead of UTC then. The wall clock alone wouldn't
//! do, as 1:30 comes twice on the night clocks go back.

use crate::state::{CalendarDate, DownloadSchedule, UnixMillis};

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;
const MINUTES_A_DAY: u16 = 24 * 60;

/// Where the user is, as far as clocks go.
///
/// Any `Fn(UnixMillis) -> i32` is one, so a fixed offset is `|_| 3600`.
pub trait TimeZone {
    /// Seconds local time is ahead of UTC at a moment: -18000 in New York in winter.
    fn offset_seconds(&self, at: UnixMillis) -> i32;
}

impl<F: Fn(UnixMillis) -> i32> TimeZone for F {
    fn offset_seconds(&self, at: UnixMillis) -> i32 {
        self(at)
    }
}

fn offset_ms(zone: &dyn TimeZone, at: UnixMillis) -> i64 {
    i64::from(zone.offset_seconds(at)) * 1000
}

/// The moment as the wall clock counts: what UTC milliseconds would be if this were UTC.
fn wall_ms(zone: &dyn TimeZone, at: UnixMillis) -> i64 {
    at.saturating_add(offset_ms(zone, at))
}

/// What a calendar and a clock on the wall show at some moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    /// Days since 1 January 1970.
    day_number: i64,
    minute_of_day: u16,
}

impl LocalDateTime {
    pub fn at(moment: UnixMillis, zone: &dyn TimeZone) -> Self {
        let wall = wall_ms(zone, moment);
        Self {
            day_number: wall.div_euclid(DAY_MS),
            // Below 1440, so it fits.
            minute_of_day: (wall.rem_euclid(DAY_MS) / MINUTE_MS) as u16,
        }
    }

    /// Days since 1 January 1970, for counting the days between two dates.
    pub fn day_number(&self) -> i64 {
        self.day_number
    }

    /// Minutes since midnight as the clock reads, 0 to 1439.
    pub fn minute_of_day(&self) -> u16 {
        self.minute_of_day
    }

    /// 0 for Sunday, as in [`DownloadSchedule::days`].
    pub fn weekday(&self) -> usize {
        weekday(self.day_number)
    }

    /// The same time of day on another day.
    pub(crate) fn plus_days(self, days: i64) -> Self {
        Self {
            day_number: self.day_number.saturating_add(days),
            ..self
        }
    }

    /// Unlike [`date`](Self::date), for any year.
    pub(crate) fn year_month_day(&self) -> (i64, u8, u8) {
        civil(self.day_number)
    }

    /// `None` outside the years 0 to 9999.
    pub fn date(&self) -> Option<CalendarDate> {
        let (year, month, day) = civil(self.day_number);
        CalendarDate::new(u16::try_from(year).ok()?, month, day)
    }
}

fn weekday(day_number: i64) -> usize {
    // 1 January 1970 was a Thursday.
    (day_number + 4).rem_euclid(7) as usize
}

/// Year, month and day of a day number, in the Gregorian calendar. Counted in years that start on
/// 1 March, so that a leap day comes last. The day numbers of any `UnixMillis` are far from
/// overflowing.
fn civil(day_number: i64) -> (i64, u8, u8) {
    const DAYS_IN_400_YEARS: i64 = 146_097;
    let from_march_0000 = day_number + 719_468;
    let era = from_march_0000.div_euclid(DAYS_IN_400_YEARS);
    let day_of_era = from_march_0000.rem_euclid(DAYS_IN_400_YEARS);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = (month_from_march + 2) % 12 + 1;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month as u8, day as u8)
}

/// The day number of a date: [`civil`] the other way.
fn day_number(date: CalendarDate) -> i64 {
    let month = i64::from(date.month());
    let year = i64::from(date.year()) - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + i64::from(date.day()) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The first moment the wall clock reads `minute` past midnight on a day.
///
/// On the day clocks spring forward, a time in the skipped hour doesn't exist: the clock passes
/// 2:30 the moment it jumps to 3:00, so that's the moment given. A time that comes twice when
/// clocks go back means its first.
fn at_local_minute(day_number: i64, minute: u16, zone: &dyn TimeZone) -> UnixMillis {
    let wall = day_number
        .saturating_mul(DAY_MS)
        .saturating_add(i64::from(minute) * MINUTE_MS);
    // No offset is a whole day, so these are the ones in force before and after any change of
    // clocks near that time.
    let before = offset_ms(zone, wall.saturating_sub(DAY_MS));
    let after = offset_ms(zone, wall.saturating_add(DAY_MS));
    let (early, late) = (
        wall.saturating_sub(before.max(after)),
        wall.saturating_sub(before.min(after)),
    );
    if let Some(at) = [early, late]
        .into_iter()
        .find(|at| wall_ms(zone, *at) == wall)
    {
        return at;
    }
    // Skipped. The clock reads too little at `early` and too much at `late`, so the jump is in
    // between. Halving finds it to the millisecond.
    let (mut too_early, mut passed) = (early, late);
    while passed.saturating_sub(too_early) > 1 {
        let middle = too_early + (passed - too_early) / 2;
        if wall_ms(zone, middle) < wall {
            too_early = middle;
        } else {
            passed = middle;
        }
    }
    passed
}

/// The moment a day starts: midnight, or when clocks jump past it, the moment they do.
pub(crate) fn start_of_day(day_number: i64, zone: &dyn TimeZone) -> UnixMillis {
    at_local_minute(day_number, 0, zone)
}

/// Whether a schedule makes sense: real minutes, a start that isn't also the end, and a day to
/// run on.
pub fn is_valid(schedule: &DownloadSchedule) -> bool {
    schedule.start_minute < MINUTES_A_DAY
        && schedule.end_minute < MINUTES_A_DAY
        && schedule.start_minute != schedule.end_minute
        && schedule.days.contains(&true)
}

/// What a schedule says about a moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleWindow {
    /// The schedule is off: downloads may run whenever.
    Unrestricted,
    /// Downloads may run, up to but not at `ends_at`.
    Open { ends_at: UnixMillis },
    /// Downloads wait until `next_start`.
    Closed { next_start: UnixMillis },
    /// The end date has passed, so there is no next start. Downloads wait until it's changed.
    Expired,
    /// The schedule makes no sense. Downloads wait: running them at a time the user meant to keep
    /// free would be worse.
    Invalid,
}

impl ScheduleWindow {
    pub fn is_allowed(self) -> bool {
        matches!(self, Self::Unrestricted | Self::Open { .. })
    }

    /// When the answer changes next, if it will by itself.
    pub fn next_change(self) -> Option<UnixMillis> {
        match self {
            Self::Open { ends_at: at } | Self::Closed { next_start: at } => Some(at),
            Self::Unrestricted | Self::Expired | Self::Invalid => None,
        }
    }
}

/// Whether downloads may run now, and until or from when.
///
/// Calendar arithmetic, rather than 24-hour offsets, keeps local times across clock changes.
/// Overnight windows belong to the day they start; the end date includes that whole window.
pub fn schedule_window(
    schedule: &DownloadSchedule,
    now: UnixMillis,
    zone: &dyn TimeZone,
) -> ScheduleWindow {
    if !schedule.enabled {
        return ScheduleWindow::Unrestricted;
    }
    if !is_valid(schedule) {
        return ScheduleWindow::Invalid;
    }
    let today = LocalDateTime::at(now, zone).day_number;
    let last_day = schedule.end_date.map(day_number);
    let overnight = schedule.end_minute < schedule.start_minute;
    let mut next_start = None;
    // From yesterday, whose window may still be open, to a week from today, as today's may have
    // passed and be the only one of the week.
    for day in today - 1..=today + 7 {
        if !schedule.days[weekday(day)] || last_day.is_some_and(|last| day > last) {
            continue;
        }
        let start = at_local_minute(day, schedule.start_minute, zone);
        let ends_at = at_local_minute(day + i64::from(overnight), schedule.end_minute, zone);
        if start <= now && now < ends_at {
            return ScheduleWindow::Open { ends_at };
        }
        if start > now && next_start.is_none() {
            next_start = Some(start);
        }
    }
    match next_start {
        Some(next_start) => ScheduleWindow::Closed { next_start },
        None => ScheduleWindow::Expired,
    }
}

/// How the user's region writes times and dates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum TimeStyle {
    /// "3:05 PM" and "Mar 8, 2026".
    Us,
    /// "15:05" and "8 Mar 2026".
    #[default]
    International,
}

impl TimeStyle {
    /// A time of day. Minutes past a day's end wrap round to the next.
    pub fn time(self, minute_of_day: u16) -> String {
        let (hour, minute) = (minute_of_day / 60 % 24, minute_of_day % 60);
        match self {
            Self::International => format!("{hour:02}:{minute:02}"),
            Self::Us => {
                let (hour, half) = twelve_hours(hour);
                format!("{hour}:{minute:02} {half}")
            }
        }
    }

    /// A time of day with two digits for the hour, so that times in a list line up.
    pub fn padded_time(self, minute_of_day: u16) -> String {
        let (hour, minute) = (minute_of_day / 60 % 24, minute_of_day % 60);
        match self {
            Self::International => format!("{hour:02}:{minute:02}"),
            Self::Us => {
                let (hour, half) = twelve_hours(hour);
                format!("{hour:02}:{minute:02} {half}")
            }
        }
    }

    pub fn date(self, date: &LocalDateTime) -> String {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let (year, month, day) = civil(date.day_number);
        let month = MONTHS[usize::from(month - 1)];
        match self {
            Self::Us => format!("{month} {day}, {year}"),
            Self::International => format!("{day} {month} {year}"),
        }
    }
}

fn twelve_hours(hour: u16) -> (u16, &'static str) {
    let half = if hour < 12 { "AM" } else { "PM" };
    // Midnight and noon are 12.
    ((hour + 11) % 12 + 1, half)
}

/// What to tell the user about the schedule: `None` while it's off.
pub fn schedule_message(
    schedule: &DownloadSchedule,
    now: UnixMillis,
    zone: &dyn TimeZone,
    style: TimeStyle,
) -> Option<String> {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let message = match schedule_window(schedule, now, zone) {
        ScheduleWindow::Unrestricted => return None,
        ScheduleWindow::Open { ends_at } => {
            let end = LocalDateTime::at(ends_at, zone);
            format!("Downloads stop at {}", style.time(end.minute_of_day))
        }
        ScheduleWindow::Closed { next_start } => {
            let next = LocalDateTime::at(next_start, zone);
            let day = if next.day_number == LocalDateTime::at(now, zone).day_number {
                "today"
            } else {
                WEEKDAYS[next.weekday()]
            };
            format!("Waiting until {} {day}", style.time(next.minute_of_day))
        }
        ScheduleWindow::Expired => "Schedule ended · downloads waiting".to_owned(),
        ScheduleWindow::Invalid => "Schedule needs attention".to_owned(),
    };
    Some(message)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    fn utc_ms(year: u16, month: u8, day: u8, hour: i64, minute: i64) -> i64 {
        let date = CalendarDate::new(year, month, day).unwrap();
        day_number(date) * DAY_MS + (hour * 60 + minute) * MINUTE_MS
    }

    /// New York in 2026: clocks go forward on 8 March at 2:00 and back on 1 November at 2:00.
    pub(crate) fn new_york() -> impl TimeZone {
        let (spring, autumn) = (utc_ms(2026, 3, 8, 7, 0), utc_ms(2026, 11, 1, 6, 0));
        move |at: UnixMillis| {
            if (spring..autumn).contains(&at) {
                -4 * 3600
            } else {
                -5 * 3600
            }
        }
    }

    /// A moment by New York's clocks, for times that exist and come once.
    pub(crate) fn new_york_time(
        year: u16,
        month: u8,
        day: u8,
        hour: i64,
        minute: i64,
    ) -> UnixMillis {
        let wall = utc_ms(year, month, day, hour, minute);
        [4, 5]
            .map(|hours| wall + hours * 3_600_000)
            .into_iter()
            .find(|at| wall_ms(&new_york(), *at) == wall)
            .expect("a time that exists")
    }

    fn schedule() -> DownloadSchedule {
        DownloadSchedule {
            enabled: true,
            ..DownloadSchedule::default()
        }
    }

    /// A time in October 2026.
    fn at(day: u8, hour: i64, minute: i64) -> UnixMillis {
        new_york_time(2026, 10, day, hour, minute)
    }

    fn window(schedule: &DownloadSchedule, now: UnixMillis) -> ScheduleWindow {
        schedule_window(schedule, now, &new_york())
    }

    // --- e2e/downloadSchedule.spec.ts ---

    #[test]
    fn the_start_is_inclusive_and_the_stop_is_exclusive() {
        assert!(window(&schedule(), at(10, 0, 0)).is_allowed());
        assert!(window(&schedule(), at(10, 6, 59)).is_allowed());
        assert_eq!(
            window(&schedule(), at(10, 7, 0)),
            ScheduleWindow::Closed {
                next_start: at(11, 0, 0)
            }
        );
        // The original's missing schedule is the default one here: off.
        assert!(window(&DownloadSchedule::default(), at(10, 12, 0)).is_allowed());
        let off = DownloadSchedule {
            enabled: false,
            ..schedule()
        };
        assert_eq!(window(&off, at(10, 12, 0)), ScheduleWindow::Unrestricted);
    }

    #[test]
    fn overnight_windows_belong_to_their_starting_weekday() {
        let mut days = [false; 7];
        days[5] = true;
        let friday = DownloadSchedule {
            start_minute: 22 * 60,
            days,
            ..schedule()
        };
        assert!(window(&friday, at(9, 22, 0)).is_allowed());
        assert!(window(&friday, at(10, 6, 0)).is_allowed());
        assert!(!window(&friday, at(10, 7, 0)).is_allowed());
        assert_eq!(
            window(&friday, at(10, 22, 0)).next_change(),
            Some(at(16, 22, 0))
        );
    }

    #[test]
    fn the_final_overnight_window_finishes_then_expiration_keeps_downloads_blocked() {
        let last = DownloadSchedule {
            start_minute: 22 * 60,
            end_date: Some("2026-10-09".parse().unwrap()),
            ..schedule()
        };
        assert!(window(&last, at(10, 6, 0)).is_allowed());
        assert_eq!(window(&last, at(10, 7, 0)), ScheduleWindow::Expired);
        assert!(!window(&last, at(11, 22, 0)).is_allowed());
    }

    #[test]
    fn invalid_schedules_fail_closed() {
        // The original's other bad values (a day 7, a day as text, a negative or half minute)
        // can't be written in these types.
        for invalid in [
            DownloadSchedule {
                days: [false; 7],
                ..schedule()
            },
            DownloadSchedule {
                start_minute: u16::MAX,
                ..schedule()
            },
            DownloadSchedule {
                end_minute: 1440,
                ..schedule()
            },
            DownloadSchedule {
                end_minute: 0,
                ..schedule()
            },
        ] {
            assert!(!is_valid(&invalid));
            assert_eq!(window(&invalid, at(10, 0, 0)), ScheduleWindow::Invalid);
        }
        assert!("2026-02-30".parse::<CalendarDate>().is_err());
        assert!("bad".parse::<CalendarDate>().is_err());
    }

    #[test]
    fn local_wall_clock_windows_survive_daylight_saving_changes() {
        for (month, day) in [(3, 8), (11, 1)] {
            let now = new_york_time(2026, month, day, 6, 59);
            let seven = new_york_time(2026, month, day, 7, 0);
            assert_eq!(
                window(&schedule(), now),
                ScheduleWindow::Open { ends_at: seven }
            );
            assert!(!window(&schedule(), seven).is_allowed());
        }
    }

    #[test]
    fn a_window_starting_or_ending_in_the_hour_clocks_skip_uses_the_moment_they_jump() {
        // 2026-03-08: 2:00 EST becomes 3:00 EDT, so 2:30 never happens that day.
        let march8 = |hour, minute| new_york_time(2026, 3, 8, hour, minute);
        let early = DownloadSchedule {
            start_minute: 2 * 60 + 30,
            end_minute: 7 * 60,
            ..schedule()
        };
        assert_eq!(
            window(&early, march8(1, 59)),
            ScheduleWindow::Closed {
                next_start: march8(3, 0)
            }
        );
        for (style, message) in [
            (TimeStyle::Us, "Waiting until 3:00 AM today"),
            (TimeStyle::International, "Waiting until 03:00 today"),
        ] {
            assert_eq!(
                schedule_message(&early, march8(1, 59), &new_york(), style).as_deref(),
                Some(message)
            );
        }
        assert!(window(&early, march8(3, 0)).is_allowed());
        assert!(window(&early, march8(3, 15)).is_allowed());

        let overnight = DownloadSchedule {
            start_minute: 22 * 60,
            end_minute: 2 * 60 + 30,
            ..schedule()
        };
        let late_saturday = new_york_time(2026, 3, 7, 23, 0);
        assert_eq!(
            window(&overnight, late_saturday),
            ScheduleWindow::Open {
                ends_at: march8(3, 0)
            }
        );
        assert!(!window(&overnight, march8(3, 15)).is_allowed());
    }

    // --- new ---

    #[test]
    fn a_time_that_comes_twice_means_its_first() {
        // 2026-11-01: 1:30 comes at 5:30 UTC and again at 6:30.
        let early = DownloadSchedule {
            end_minute: 90,
            ..schedule()
        };
        let first = utc_ms(2026, 11, 1, 5, 30);
        assert_eq!(
            window(&early, first - 1),
            ScheduleWindow::Open { ends_at: first }
        );
        // The clock reads 1:15 again, but the window is over.
        assert!(!window(&early, utc_ms(2026, 11, 1, 6, 15)).is_allowed());
    }

    #[test]
    fn messages_say_what_the_schedule_does() {
        let say = |schedule: &DownloadSchedule, now: UnixMillis| {
            schedule_message(schedule, now, &new_york(), TimeStyle::International)
        };
        assert_eq!(say(&DownloadSchedule::default(), at(10, 0, 0)), None);
        let text = |schedule: &DownloadSchedule, now: UnixMillis| say(schedule, now).unwrap();
        assert_eq!(text(&schedule(), at(10, 1, 0)), "Downloads stop at 07:00");
        assert_eq!(text(&schedule(), at(10, 9, 0)), "Waiting until 00:00 Sun");
        let ended = DownloadSchedule {
            end_date: CalendarDate::new(2026, 1, 1),
            ..schedule()
        };
        assert_eq!(
            text(&ended, at(10, 1, 0)),
            "Schedule ended · downloads waiting"
        );
        let broken = DownloadSchedule {
            days: [false; 7],
            ..schedule()
        };
        assert_eq!(text(&broken, at(10, 1, 0)), "Schedule needs attention");
    }

    #[test]
    fn times_and_dates_follow_the_style() {
        for (minute, us, international) in [
            (0, "12:00 AM", "00:00"),
            (425, "7:05 AM", "07:05"),
            (720, "12:00 PM", "12:00"),
            (1439, "11:59 PM", "23:59"),
            (1440, "12:00 AM", "00:00"),
        ] {
            assert_eq!(TimeStyle::Us.time(minute), us);
            assert_eq!(TimeStyle::International.time(minute), international);
        }
        assert_eq!(TimeStyle::Us.padded_time(425), "07:05 AM");
    }

    #[test]
    fn dates_and_day_numbers_convert_both_ways() {
        let mut previous = None;
        for number in -719_528..=2_932_896 {
            let (year, month, day) = civil(number);
            let date = CalendarDate::new(u16::try_from(year).unwrap(), month, day).unwrap();
            assert_eq!(day_number(date), number);
            // Every day follows the one before, so none is skipped or given twice.
            assert!(previous < Some(date));
            previous = Some(date);
        }
        assert_eq!(previous.unwrap().to_string(), "9999-12-31");
        let moment = LocalDateTime::at(at(10, 13, 5), &new_york());
        assert_eq!(moment.date().unwrap().to_string(), "2026-10-10");
        assert_eq!((moment.weekday(), moment.minute_of_day()), (6, 785));
    }

    #[test]
    fn moments_at_the_ends_of_time_do_not_panic() {
        let zones: [&dyn TimeZone; 3] = [&|_| 0, &|_| i32::MAX, &|at| {
            if at % 2 == 0 { i32::MIN } else { i32::MAX }
        }];
        for zone in zones {
            for now in [i64::MIN, i64::MIN + 1, -1, 0, i64::MAX - 1, i64::MAX] {
                assert!(schedule_message(&schedule(), now, zone, TimeStyle::Us).is_some());
                let _ = LocalDateTime::at(now, zone).date();
                let _ = TimeStyle::Us.date(&LocalDateTime::at(now, zone));
            }
        }
    }

    /// Any schedule in any kind of zone, against a slow reading of the rules: watch the wall clock
    /// minute by minute and note the first time it reads, or has passed, each start and end.
    #[test]
    fn windows_agree_with_watching_the_clock() {
        // The offsets before and after a change, in minutes: forward, back, by half an hour, over
        // midnight either way, and Samoa's missing Friday.
        const CHANGES: [(i32, i32, i64); 7] = [
            (-300, -240, 7 * 60),
            (-240, -300, 6 * 60),
            (630, 660, 15 * 60 + 30),
            (0, 60, 0),
            (60, 0, 23 * 60),
            (-600, 840, 10 * 60),
            (120, 120, 0),
        ];
        for seed in 0..400 {
            let mut random = Random(seed);
            let (before, after, change) = CHANGES[random.below(CHANGES.len() as u64) as usize];
            let change = utc_ms(2026, 3, 8, 0, 0) + change * MINUTE_MS;
            let zone = move |at: UnixMillis| 60 * if at < change { before } else { after };
            // Whole hours often, to land on the changes.
            let mut minute = || match random.below(2) {
                0 => random.below(24) as u16 * 60,
                _ => random.below(1440) as u16,
            };
            let (start_minute, end_minute) = (minute(), minute());
            let day_bits = random.next_u64();
            let schedule = DownloadSchedule {
                enabled: true,
                start_minute,
                end_minute,
                days: std::array::from_fn(|day| day_bits >> day & 1 == 1),
                end_date: (random.below(3) == 0)
                    .then(|| CalendarDate::new(2026, 3, 1 + random.below(12) as u8).unwrap()),
            };
            if !is_valid(&schedule) {
                continue;
            }

            // Watch from ten days before the change to ten days after.
            let first = change - 10 * DAY_MS;
            let watched: Vec<i64> = (0..20 * 1440)
                .map(|step| wall_ms(&zone, first + step * MINUTE_MS))
                .collect();
            let reads = |day: i64, minute: u16| {
                let wall = day * DAY_MS + i64::from(minute) * MINUTE_MS;
                let at = watched.iter().position(|seen| *seen >= wall);
                first + at.unwrap() as i64 * MINUTE_MS
            };
            let now = change + (random.below(4 * 1440) as i64 - 2 * 1440) * MINUTE_MS;
            let today = wall_ms(&zone, now).div_euclid(DAY_MS);
            let windows: Vec<_> = (today - 1..=today + 7)
                .filter(|day| schedule.days[weekday(*day)])
                .filter(|day| schedule.end_date.is_none_or(|end| *day <= day_number(end)))
                .map(|day| {
                    let end_day = if end_minute < start_minute {
                        day + 1
                    } else {
                        day
                    };
                    (reads(day, start_minute), reads(end_day, end_minute))
                })
                .collect();
            let open = windows
                .iter()
                .find(|(from, to)| (*from..*to).contains(&now));
            let next = windows
                .iter()
                .map(|(from, _)| *from)
                .find(|from| *from > now);
            let expected = match (open, next) {
                (Some((_, to)), _) => ScheduleWindow::Open { ends_at: *to },
                (None, Some(next_start)) => ScheduleWindow::Closed { next_start },
                (None, None) => ScheduleWindow::Expired,
            };
            let found = schedule_window(&schedule, now, &zone);
            assert_eq!(found, expected, "seed {seed}: {schedule:?}");
        }
    }
}
