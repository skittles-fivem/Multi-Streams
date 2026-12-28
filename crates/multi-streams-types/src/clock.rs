//! What time it is, asked through a trait so that tests can say.
//!
//! The rules in this crate take the time as an argument; a [`Clock`] is for the code that calls
//! them.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::state::UnixMillis;

/// Two clocks, for two questions. Any thread may ask, at any moment, and neither call blocks.
///
/// Local time isn't here: that is [`TimeZone`](crate::schedule::TimeZone).
pub trait Clock: Send + Sync {
    /// Only goes forward: for how long something took, and for every timeout. Whether it counts
    /// the time asleep is up to the system, so nothing may be judged by it across a sleep: see
    /// [`Transfer::system_resumed`](crate::transfer::Transfer::system_resumed).
    fn now(&self) -> Instant;

    /// What the user's clock says: for dates, the schedule and data limits. It can jump either way.
    fn wall(&self) -> UnixMillis;
}

/// The computer's own.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wall(&self) -> UnixMillis {
        let now = SystemTime::now();
        let millis = |time: std::time::Duration| UnixMillis::try_from(time.as_millis());
        match now.duration_since(UNIX_EPOCH) {
            Ok(since) => millis(since).unwrap_or(UnixMillis::MAX),
            Err(before) => millis(before.duration()).map_or(UnixMillis::MIN, |ms| -ms),
        }
    }
}
