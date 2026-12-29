//! HTTP downloads: checking a link, fetching a file over many streams and networks, and telling
//! whether two links lead to the same file.
//!
//! The manager uses it through [`Http`] and [`HttpTransfer`], which the feature `fakes`, for its
//! tests, has stand-ins for.
mod charset;
mod client;
mod engine;
#[cfg(any(test, feature = "fakes"))]
pub mod fakes;
pub mod filename;
mod headers;
mod probe;
mod range;
mod session;
mod transfer;
mod version;

pub use engine::{
    Http, HttpEngine, HttpJob, HttpServices, HttpTimings, HttpTransfer, NewLink, SameFile,
    SameFileRequest,
};
pub use headers::is_signed_in;
