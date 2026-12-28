//! Which networks this computer has.

use std::io;

use multi_streams_types::state::NetworkInterface;

use crate::sys::ChangeNotices;
use crate::{ChangeSender, ChangeStream, adapters};

/// The networks of this computer, or of a pretend one.
///
/// Any thread may call it.
pub trait NetworkSource: Send + Sync {
    /// Every network that is up and has an address a download could use, in the system's order,
    /// which counts: the first is the one picked where any will do. Virtual adapters too: only the
    /// user can say which are useful.
    ///
    /// It may block for a moment, so call it on a worker thread. It keeps no state between calls.
    fn list(&self) -> io::Result<Vec<NetworkInterface>>;

    /// Hints that the list may differ now. They can be missing or needless: whoever needs the list
    /// up to date looks every second as well.
    fn changes(&self) -> ChangeStream;
}

/// Windows' adapters. A network's id is its alias, "Wi-Fi".
pub struct SystemNetworks {
    changes: ChangeSender,
    _notices: ChangeNotices,
}

impl SystemNetworks {
    /// Also starts to listen for changes, until it is dropped.
    pub fn new() -> io::Result<Self> {
        let changes = ChangeSender::default();
        Ok(Self {
            _notices: ChangeNotices::start(changes.clone(), false)?,
            changes,
        })
    }
}

impl NetworkSource for SystemNetworks {
    fn list(&self) -> io::Result<Vec<NetworkInterface>> {
        adapters::networks()
    }

    fn changes(&self) -> ChangeStream {
        self.changes.subscribe()
    }
}
