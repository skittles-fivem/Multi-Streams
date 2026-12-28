//! Where a download's bytes go.

use multi_streams_fsio::PartialFile;
use multi_streams_types::error::Error;

/// The file, as the loop needs it. A trait only so that tests can have a slow or broken disk.
///
/// All calls block, and any number of reads and writes may run at once.
pub trait Storage: Send + Sync {
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), Error>;

    /// Leaves nothing in the file. Never while anything is being written.
    fn empty(&self) -> Result<(), Error>;

    /// How many bytes there were before the file's end.
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, Error>;
}

impl Storage for PartialFile {
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        Self::write_at(self, offset, data)
    }

    fn empty(&self) -> Result<(), Error> {
        Self::empty(self)
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        Self::read_at(self, offset, buffer)
    }
}
