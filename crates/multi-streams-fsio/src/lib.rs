//! Files to upload, which are only ever read: [`source`]. Files being downloaded: reserving a name, writing in any order from any thread, putting the
//! finished file in place without ever replacing another, and deleting only what is ours.
//!
//! Every call blocks until the disk has answered, for worker threads to use, and every type can be
//! shared between them. Windows only, as Multi Streams is.

mod claim;
#[cfg(test)]
mod crash_tests;
mod disk;
pub mod folder_partial;
mod gate;
mod identity;
pub mod names;
pub mod partial;
pub mod relative;
pub mod source;
pub mod space;
mod win;

pub use folder_partial::FolderPartial;
pub use identity::identity_of;
pub use partial::PartialFile;
pub use source::UploadSource;
