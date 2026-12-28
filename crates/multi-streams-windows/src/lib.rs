//! What Windows does for the app: notifications, the taskbar, the tray, the Recycle Bin, one copy at
//! a time, link handling, sleep and local time.
//!
//! It knows only `multi-streams-types`. The engine sees it as a [`Shell`]; the app makes the parts, and
//! gets a [`ShellEvent`] when something happens.
//!
//! The taskbar, the Recycle Bin and notifications have one COM thread. Opening things and writing
//! shortcuts each get a short one of their own, as Windows can stop there to ask the user something.
//!
//! What names the app to Windows is always handed in, as
//! [`AppIdentity`], so a test can use names of its own and take them away again.

#[cfg(not(windows))]
compile_error!("multi-streams-windows is for Windows");

mod instance;
mod links;
mod recycle;
mod shell;
mod startup;
#[allow(unsafe_code)]
mod sys;
mod toast;
mod tray;
mod zone;

use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::{self, Path, PathBuf, Prefix};
use std::sync::Arc;
use std::thread;

use multi_streams_types::error::{Error, ErrorKind};

#[cfg(doc)]
use multi_streams_types::shell::Shell;
use multi_streams_types::shell::ShellEvent;

pub use instance::{Instance, Launch};
pub use links::LinkHandling;
pub use shell::WindowsShell;
pub use startup::{STARTED_BY_WINDOWS, StartWithWindows};
pub use sys::load_only_from_windows;
pub use tray::Tray;
pub use zone::LocalZone;

/// How Windows knows the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppIdentity {
    /// The AppUserModelID: groups its windows, and owns its notifications.
    pub id: String,
    /// What people read.
    pub name: String,
}

impl Default for AppIdentity {
    fn default() -> Self {
        Self {
            id: "MultiStreams.App".to_owned(),
            name: "Multi Streams".to_owned(),
        }
    }
}

/// Takes what happens on the desktop, on whichever thread it happened. It must return at once.
pub type OnShellEvent = Arc<dyn Fn(ShellEvent) + Send + Sync>;

/// Its names end up in the registry, in file names and in the name of a pipe, so they keep to what
/// is safe in all of them. An empty one would even stand for somebody else's keys.
impl AppIdentity {
    fn check(&self) -> Result<(), Error> {
        let id = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-');
        let name = |c: char| c.is_alphanumeric() || matches!(c, ' ' | '-');
        // Windows allows 128 for an id.
        let fits = |text: &str| (1..=100).contains(&text.len());
        if fits(&self.id)
            && self.id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && self.id.chars().all(id)
            && fits(&self.name)
            && self.name.trim() == self.name
            && self.name.chars().all(name)
        {
            return Ok(());
        }
        Err(Error::other(format!("Unusable app identity: {self:?}")))
    }
}

/// Passes on what happened. A listener that panics must not take Windows' own code with it.
fn tell(events: &OnShellEvent, event: ShellEvent) {
    let _ = panic::catch_unwind(AssertUnwindSafe(|| events(event)));
}

/// What went wrong in a call to COM, which wraps Windows' older codes in its own.
fn com_error(error: &windows::core::Error) -> Error {
    const FROM_WIN32: u32 = 0x8007_0000;
    let code = error.code().0 as u32;
    let code = if code & 0xffff_0000 == FROM_WIN32 {
        code & 0xffff
    } else {
        code
    };
    Error::from_disk(&io::Error::from_raw_os_error(code as i32))
}

/// Runs something on a COM thread made for it, and waits.
fn on_own_thread<T: Send>(work: impl FnOnce() -> Result<T, Error> + Send) -> Result<T, Error> {
    thread::scope(|scope| {
        let thread = thread::Builder::new()
            .name("multi-streams-shell".to_owned())
            .spawn_scoped(scope, || {
                let _apartment = sys::com::Apartment::enter().map_err(|e| com_error(&e))?;
                work()
            })
            .map_err(|e| Error::from_disk(&e))?;
        thread
            .join()
            .unwrap_or_else(|_| Err(Error::other("Windows couldn’t do this")))
    })
}

/// The path as the shell takes it: whole, and without the `\\?\` it can't read.
///
/// Anything Windows would read as another path than it says is refused: a relative one, one with
/// `..`, and names ending in a dot or space, which only that prefix can reach.
fn shell_path(path: &Path) -> Result<PathBuf, Error> {
    let unusable = || {
        Error::new(
            ErrorKind::InvalidRequest,
            format!("Windows can’t open this path: {}", path.display()),
        )
    };
    let mut parts = path.components();
    let Some(path::Component::Prefix(prefix)) = parts.next() else {
        return Err(unusable());
    };
    let start = match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
            format!(r"{}:\", char::from(drive)).into()
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            [r"\\".as_ref(), server, r"\".as_ref(), share, r"\".as_ref()]
                .into_iter()
                .collect::<std::ffi::OsString>()
        }
        _ => return Err(unusable()),
    };
    if parts.next() != Some(path::Component::RootDir) {
        return Err(unusable());
    }
    let mut plain = PathBuf::from(start);
    for part in parts {
        match part {
            path::Component::Normal(name) => plain.push(name),
            _ => return Err(unusable()),
        }
    }
    // Windows' own reading of it.
    let read = path::absolute(&plain).map_err(|_| unusable())?;
    if read.as_os_str() != plain.as_os_str() {
        return Err(unusable());
    }
    Ok(plain)
}

#[cfg(test)]
mod tests;
