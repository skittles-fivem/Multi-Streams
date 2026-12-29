//! What the browser extension talks to: a small web server for this computer only.
//!
//! The extension offers a link with `POST /add`, and gets a token if the app would download it. It
//! then cancels the browser's own copy and says so with `POST /confirm`. Only that makes the app
//! take the link, so a download ends up in one of the two places and never in neither. A confirm
//! whose answer got lost can be sent again: the link is taken once, and each gets the same answer.
//!
//! Looking at a link takes a while, and Chrome has only six connections to one place. So with
//! `later` in its offer the extension gets the token at once, and asks with `POST /answers` what
//! became of all the links it has offered.
//!
//! Downloads start by themselves, and any page the user opens can send requests here too. So a
//! request must come from the extension itself, which its origin says and no page can fake. Another
//! program on this computer can: it could start a download anyway.
//!
//! What it does with links is behind [`Host`], so that the rules here can be tested alone.

mod offer;
mod server;
#[cfg(test)]
mod tests;
mod tokens;

use std::sync::Arc;
use std::time::Duration;

use multi_streams_types::future::BoxFuture;

pub use offer::Offer;
pub use server::Bridge;

/// The extension knows them too, and asks in this order.
pub const PORTS: [u16; 3] = [19388, 19389, 19390];

/// Which version of the talk this is. The extension refuses any but the one it knows.
pub const API: u32 = 1;

/// Chrome makes it from the `key` in `extension/manifest.json`, so it is the same on every computer.
pub const EXTENSION_ID: &str = "fceejogabnfhkkfiihbbagobonhfkddb";

/// What the app does with the links.
pub trait Host: Send + Sync + 'static {
    /// A link that was looked at and can be downloaded, with all that starting it takes.
    type Found: Send + 'static;

    /// The extension is there. Called often.
    fn extension_is_here(&self);

    /// Looks at a link. An error is why the browser should keep it, in words for the user.
    ///
    /// Nothing may come of it but the answer: the browser still has its copy, and may keep it.
    /// Dropping the future means that nobody waits any more.
    fn look(&self, offer: Offer) -> BoxFuture<'static, Result<Self::Found, String>>;

    /// The browser's copy is gone. True once the link is safe with the app: from the call on it goes
    /// ahead, whether or not anybody waits for the answer. After false the browser downloads it.
    fn take(&self, found: Self::Found) -> BoxFuture<'static, bool>;
}

/// Tests bring shorter ones; the app has only the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeTimings {
    /// How long a look at a link may take. The extension gives up two seconds later.
    pub look: Duration,
    /// How long a token is good for, once its link was looked at.
    pub token: Duration,
    /// How long it is remembered after that it was confirmed. The extension asks again for 15 s, or
    /// after half a minute if Chrome has stopped it.
    pub confirmed: Duration,
    /// How long a question for answers waits for the first of them. Links offered meanwhile aren't
    /// in it, so it has to be short.
    pub answers: Duration,
    /// How long the app may take to say that it has a link. After that it still goes ahead, and the
    /// extension, which waits a second more, is told so.
    pub take: Duration,
    /// How long a request may take to arrive: its head, and then its body.
    pub request: Duration,
}

impl Default for BridgeTimings {
    fn default() -> Self {
        Self {
            look: Duration::from_secs(8),
            token: Duration::from_secs(15),
            confirmed: Duration::from_secs(90),
            answers: Duration::from_millis(250),
            take: Duration::from_secs(2),
            request: Duration::from_secs(5),
        }
    }
}

/// Starts listening on the first of `ports` that is free, or says why it can't on the last of them.
/// Within a Tokio runtime with I/O and time, which then does all the work.
pub fn open<H: Host>(
    host: Arc<H>,
    ports: &[u16],
    version: &str,
    timings: BridgeTimings,
) -> std::io::Result<Bridge> {
    server::open(host, ports, version, timings)
}
