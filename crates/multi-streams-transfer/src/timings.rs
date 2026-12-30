//! How long a download waits for things.

use std::time::Duration;

/// Tests bring shorter ones; the app has only the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferTimings {
    /// Looking up, connecting, the proxy, TLS and logging in.
    pub connect: Duration,
    /// No answer, or no more data.
    pub stall: Duration,
    /// Nothing arrived yet, while others get data: the connection is replaced.
    pub silent: Duration,
    /// The same where the user picked the count. With so many streams a server can be slow to
    /// answer each, and the pick is worth the wait. Shorter than `stall`.
    pub patient: Duration,
    /// A stream this young isn't judged slow.
    pub warm_up: Duration,
    /// Slow for this long: the connection is replaced.
    pub slow: Duration,
    /// Every attempt at a block has gone on for this long before another stream may race it.
    pub hedge: Duration,
    /// The first wait before a retry. It doubles up to 15 times this.
    pub retry: Duration,
    /// How long a server that says it is busy is waited out.
    pub busy: Duration,
}

impl Default for TransferTimings {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            stall: Duration::from_secs(20),
            silent: Duration::from_secs(5),
            patient: Duration::from_secs(18),
            warm_up: Duration::from_secs(5),
            slow: Duration::from_secs(10),
            hedge: Duration::from_secs(2),
            retry: Duration::from_secs(1),
            busy: Duration::from_secs(5 * 60),
        }
    }
}
