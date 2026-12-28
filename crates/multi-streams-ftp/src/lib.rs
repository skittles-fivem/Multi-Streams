//! Plain FTP: sending files, and looking at what is on a server.
//!
//! The manager uses it through [`Ftp`], which the feature `fakes`, for its tests, has a stand-in
//! for. The upload loop is multi-streams-transfer's; this crate brings it the sessions ([`FtpRemotes`]) that
//! know the commands, and the ways of ftpsrv and etaHEN.
//!
//! No answer's code leaves this crate, and no login is ever part of an error.
mod command;
mod control;
mod engine;
#[cfg(any(test, feature = "fakes"))]
pub mod fakes;
mod files;
mod folders;
mod line;
mod listing;
mod memory;
mod refusal;
mod reply;
mod session;
mod software;
mod trial;

pub use engine::{Ftp, FtpEngine, FtpServices, Reached, ServerCall};
pub use session::FtpRemotes;

#[cfg(test)]
mod tests;
