//! Shared types and pure rules: no I/O and no GUI, and the rules take the time as an argument.
//!
//! Also the traits the other crates meet at, so that each can be built and tested without the
//! others: [`transfer`] (the manager and what downloads), [`engine`] (the window and the engine),
//! [`shell`] (the engine and the desktop), [`clock`] and [`secret`]. With the feature `fakes`,
//! which is for tests, there is a stand-in for each.
pub mod clock;
pub mod combine;
pub mod data_limits;
pub mod display_path;
pub mod engine;
pub mod error;
#[cfg(any(test, feature = "fakes"))]
pub mod fakes;
pub mod format;
pub mod future;
pub mod host;
pub mod identity;
pub mod ids;
pub mod layout;
pub mod progress;
pub mod protocol;
pub mod remote;
pub mod schedule;
pub mod search;
pub mod secret;
pub mod settings;
pub mod shell;
pub mod state;
pub mod taskbar;
pub mod text;
pub mod torrent_tree;
pub mod transfer;
pub mod upload;
