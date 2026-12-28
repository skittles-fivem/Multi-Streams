//! What the manager asks of an upload, and what the upload loop works with.
//!
//! The loop itself is [`Uploader`](crate::uploader::Uploader), written against [`Remotes`] alone.

use std::sync::Arc;
use std::time::Duration;

use multi_streams_net::Limits;
use multi_streams_types::error::Error;
use multi_streams_types::remote::{FilesAtOnce, Greeting, ServerLogin};
use multi_streams_types::transfer::{SaveTicket, Transfer, TransferCx};
use multi_streams_types::upload::{Answer, BlockHash, CheckAgain, HashStore, Question, UploadPlan};
use sha2::{Digest, Sha256};
use tokio::runtime::Handle;

use crate::remote::Remotes;

/// A [`Transfer`] that sends, with what only that kind has. As there, all of it is for the engine's
/// thread and returns at once.
///
/// It reads what to do from the download's
/// [`UploadDetails`](multi_streams_types::upload::UploadDetails) and the plan, and which networks to use from
/// the download. In between runs it does nothing.
pub trait UploadTransfer: Transfer {
    /// The record asked for with
    /// [`HostAction::Save`](multi_streams_types::transfer::HostAction::Save) is on the disk, or couldn't be
    /// saved: then nothing past the old mark is sent, and the upload fails with this error.
    fn saved(&mut self, ticket: SaveTicket, result: Result<(), Error>, cx: &mut TransferCx);

    /// The user's answer to `question`, which the manager has taken out of the state and checked
    /// with [`Question::takes`]. Between runs only. The transfer changes its files' records by it;
    /// the manager saves them, and then starts a run. A login comes by [`Self::use_login`] first.
    fn answered(&mut self, question: &Question, answer: &Answer, cx: &mut TransferCx);

    /// For the sessions opened from now on.
    fn use_login(&mut self, login: ServerLogin);

    /// The manager has stored it, and tells the transfer in a run or outside one. More starts files
    /// at once; fewer lets the running ones finish.
    fn files_at_once_changed(&mut self, files: FilesAtOnce, cx: &mut TransferCx);

    /// The next run looks at finished files again instead of sending: those of the plan that are
    /// done and unsettled, or all with [`CheckAgain::whole`]. Between runs only.
    fn check_again(&mut self, how: CheckAgain);

    /// The next run tries the failed files again. Between runs only.
    fn retry_failed(&mut self, cx: &mut TransferCx);
}

/// Everything an upload is sent with.
#[derive(Clone)]
pub struct UploadJob {
    pub login: ServerLogin,
    /// As the manager has it on the disk. The transfer keeps its own copy, and reports each file's
    /// end with [`HostAction::FileEnded`](multi_streams_types::transfer::HostAction::FileEnded).
    pub plan: Arc<UploadPlan>,
    pub hashes: Arc<dyn HashStore>,
    /// The server's greeting when it was last used, by this upload or another.
    pub greeting: Option<Greeting>,
}

/// What the loop is made of. The protocol brings `remotes`.
#[derive(Clone)]
pub struct UploaderParts {
    pub job: UploadJob,
    pub remotes: Arc<dyn Remotes>,
    pub limits: Arc<dyn Limits>,
    /// Where the workers run: sockets as tasks, the disk as blocking tasks.
    pub handle: Handle,
    pub timings: UploadTimings,
}

/// What a [`HashStore`] keeps of a block. For a disk worker: it takes a while.
pub fn hash(block: &[u8]) -> BlockHash {
    Sha256::digest(block).into()
}

/// How long an upload waits for things (08, 11 to 14). Tests bring shorter ones; the app has only
/// the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadTimings {
    /// Looking up, connecting and logging in.
    pub connect: Duration,
    /// Nothing goes out, or no answer comes.
    pub stall: Duration,
    /// For the last word on a file that is all sent.
    pub reply: Duration,
    /// For proof that the old writer is gone, once the network is back.
    pub old_writer: Duration,
    /// For the same when it was paused.
    pub pause: Duration,
    /// Between two looks at a size, until both agree.
    pub settle: Duration,
    /// Between looks for an unfinished file that seems gone.
    pub missing: [Duration; 3],
    /// Before each new try. The last one repeats.
    pub retry: [Duration; 5],
    /// Between looks at how far a file being sent has come, over a second session.
    pub progress: Duration,
    /// Getting nowhere for this long, for its server or its file, it gives its place back.
    pub give_back: Duration,
    /// Before one file more at once is tried, after the server took no more.
    pub recover: Duration,
}

impl Default for UploadTimings {
    fn default() -> Self {
        let seconds = Duration::from_secs;
        Self {
            connect: seconds(10),
            stall: seconds(45),
            reply: seconds(10),
            old_writer: seconds(30),
            pause: seconds(10),
            settle: seconds(3),
            missing: [5, 15, 30].map(seconds),
            retry: [2, 5, 15, 30, 60].map(seconds),
            progress: seconds(5),
            give_back: seconds(120),
            recover: seconds(60),
        }
    }
}

impl UploadTimings {
    /// The wait before try number `tries`, from 0 on.
    pub fn retry_after(&self, tries: u32) -> Duration {
        let last = self.retry.len() - 1;
        self.retry[last.min(tries as usize)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_is_hashed_with_sha_256() {
        // The published value for "abc".
        let hash = hash(b"abc").map(|byte| format!("{byte:02x}")).concat();
        assert!(hash.starts_with("ba7816bf8f01cfea414140de5dae2223"));
        assert!(hash.ends_with("b410ff61f20015ad"));
    }

    #[test]
    fn waits_grow_and_then_repeat_for_ever() {
        let timings = UploadTimings::default();
        let waits = [0, 1, 4, 5, u32::MAX].map(|tries| timings.retry_after(tries).as_secs());
        assert_eq!(waits, [2, 5, 60, 60, 60]);
    }
}
