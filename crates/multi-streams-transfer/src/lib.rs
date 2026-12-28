//! What the protocols share. First, what every download of one file over many streams and networks
//! has in common, whatever it speaks: how the file is cut up, who fetches what, how many streams there are, and the loop that runs them.
//!
//! The loop ([`download`]) is written against [`Session`](session::Session) (99, 6.4). It alone
//! knows blocks, credit, races, waits before retries, limits and the partial file. What only HTTP
//! has, such as headers, statuses, redirects, ETags and fresh links, stays in `multi-streams-http`: no word
//! of it belongs in this crate, or FTP would need a loop of its own.
//!
//! Then uploads: the loop in [`upload`], written against [`Remotes`](remote::Remotes) alone. With the
//! feature `fakes`, which is for tests, there is a pretend server for it.
pub mod concurrency;
pub mod download;
#[cfg(any(test, feature = "fakes"))]
pub mod fakes;
pub mod plan;
pub mod remote;
pub mod samples;
pub mod scheduler;
pub mod session;
pub mod storage;
pub mod timings;
pub mod upload;
pub mod uploader;
mod worker;
