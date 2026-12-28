//! Starting with Windows.

use std::io;
use std::path::PathBuf;

use multi_streams_types::error::Error;

use crate::AppIdentity;
use crate::links::program_text;
use crate::sys::registry;

/// The argument the app is started with when Windows starts it, so that it can stay in the tray.
pub const STARTED_BY_WINDOWS: &str = "--started-by-windows";

const EXPLORER: &str = r"Software\Microsoft\Windows\CurrentVersion";

/// Off until the user switches it on, and never by the app itself. For the current user only.
///
/// Every call blocks on the registry.
pub struct StartWithWindows {
    pub identity: AppIdentity,
    pub program: PathBuf,
}

impl StartWithWindows {
    /// Whether Windows will start this program. Not if the user has switched it off in the Task
    /// Manager or in Windows' settings.
    pub fn is_on(&self) -> Result<bool, Error> {
        self.entry(EXPLORER)?.is_there().map_err(disk)
    }

    /// Also undoes a switching off in the Task Manager: the user has just asked for it here.
    pub fn switch_on(&self) -> Result<(), Error> {
        self.entry(EXPLORER)?.write().map_err(disk)
    }

    pub fn switch_off(&self) -> Result<(), Error> {
        self.entry(EXPLORER)?.remove().map_err(disk)
    }

    fn entry<'a>(&'a self, explorer: &str) -> Result<Entry<'a>, Error> {
        self.identity.check()?;
        let program = program_text(&self.program)?;
        Ok(Entry {
            run: format!(r"{explorer}\Run"),
            approved: format!(r"{explorer}\Explorer\StartupApproved\Run"),
            id: &self.identity.id,
            command: format!("\"{program}\" {STARTED_BY_WINDOWS}"),
        })
    }
}

fn disk(error: io::Error) -> Error {
    Error::from_disk(&error)
}

struct Entry<'a> {
    run: String,
    /// Where Windows keeps what the user switched off.
    approved: String,
    id: &'a str,
    command: String,
}

impl Entry<'_> {
    fn is_there(&self) -> io::Result<bool> {
        if registry::text(&self.run, self.id)?.as_ref() != Some(&self.command) {
            return Ok(false);
        }
        // An odd first byte is off, and no entry at all is on.
        let approved = registry::bytes(&self.approved, self.id)?;
        Ok(approved.is_none_or(|bytes| bytes.first().is_none_or(|first| first % 2 == 0)))
    }

    fn write(&self) -> io::Result<()> {
        registry::set_text(&self.run, self.id, &self.command)?;
        registry::remove_value(&self.approved, self.id)
    }

    fn remove(&self) -> io::Result<()> {
        registry::remove_value(&self.run, self.id)?;
        registry::remove_value(&self.approved, self.id)
    }
}

/// Never below the real key: a test that dies halfway must not leave anything that starts.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{TestKey, identity};

    #[test]
    fn it_is_off_until_switched_on_and_leaves_nothing_behind() {
        let key = TestKey::new();
        let start = StartWithWindows {
            identity: identity(),
            program: r"C:\Some where\multi-streams.exe".into(),
        };
        let entry = start.entry(key.name()).unwrap();
        assert!(!entry.is_there().unwrap());
        registry::set_text(&entry.run, "Theirs", "x").unwrap();
        entry.write().unwrap();
        assert!(entry.is_there().unwrap());
        assert_eq!(
            registry::text(&entry.run, entry.id).unwrap().as_deref(),
            Some(r#""C:\Some where\multi-streams.exe" --started-by-windows"#)
        );

        // As the Task Manager does it, and undoes it.
        let mut state = [0_u8; 12];
        for (first, on) in [(3, false), (2, true), (6, true), (7, false)] {
            state[0] = first;
            registry::set_bytes(&entry.approved, entry.id, &state).unwrap();
            assert_eq!(entry.is_there().unwrap(), on, "{first}");
        }
        entry.write().unwrap();
        assert!(entry.is_there().unwrap());

        // Another copy's entry isn't ours.
        let moved = StartWithWindows {
            identity: start.identity.clone(),
            program: r"D:\multi-streams.exe".into(),
        };
        assert!(!moved.entry(key.name()).unwrap().is_there().unwrap());

        entry.remove().unwrap();
        assert!(!entry.is_there().unwrap());
        assert_eq!(registry::text(&entry.run, entry.id).unwrap(), None);
        assert_eq!(
            registry::text(&entry.run, "Theirs").unwrap().as_deref(),
            Some("x")
        );
        entry.remove().unwrap();
    }
}
