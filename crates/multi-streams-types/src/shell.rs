//! What the app asks of the desktop, and what the desktop tells the app. The engine only knows the
//! [`Shell`] trait, so it runs without a desktop.

use std::path::{Path, PathBuf};

use crate::error::Error;
use crate::ids::DownloadId;
use crate::taskbar::TaskbarProgress;

/// The desktop.
///
/// Any thread may call it. The methods that return nothing are best effort: they hand the work
/// over and return at once, never block, and never fail out loud, as no download may suffer from
/// a notification. The others block until it is done, the Recycle Bin for seconds, and so are for
/// worker threads: never for the engine's thread or the window's.
pub trait Shell: Send + Sync {
    /// Shows a notification. A click on it comes back as [`ShellEvent::ToastClicked`].
    fn toast(&self, toast: Toast);

    /// Shows this on the taskbar button, now and whenever the button is made anew. The engine
    /// sends it only when it changes.
    fn taskbar(&self, progress: TaskbarProgress);

    /// Keeps the computer, not its screen, from going to sleep. Asking for what already is does
    /// nothing. It ends with the app, however that ends.
    fn keep_awake(&self, on: bool);

    /// Moves files to the Recycle Bin, and never deletes them instead: a drive without one is an
    /// error. The caller has checked that they are ours. One that is gone already is a success.
    ///
    /// On an error some may have been moved. It can be tried again.
    fn recycle(&self, files: &[PathBuf]) -> Result<(), Error>;

    /// Opens the folder a file or folder is in, with it selected.
    fn reveal(&self, path: &Path) -> Result<(), Error>;

    /// Opens a file or folder with its default app.
    fn open(&self, path: &Path) -> Result<(), Error>;

    /// Opens a web link in the default browser. Refuses anything that isn't http or https.
    fn open_link(&self, link: &str) -> Result<(), Error>;

    /// Opens the system's own page of network settings.
    fn open_network_settings(&self) -> Result<(), Error>;
}

/// A notification. Its texts are plain: whoever shows it does the escaping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub title: String,
    pub body: String,
    pub on_click: ToastClick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToastClick {
    ShowWindow,
    /// Shows the download's file in its folder or, if that is gone, the window.
    Reveal(DownloadId),
}

/// What the desktop tells the app. It comes on any thread, and whoever takes it must only pass it
/// on: some come from inside a call of Windows' that waits for the answer.
#[derive(Clone, PartialEq, Eq)]
pub enum ShellEvent {
    ToastClicked(ToastClick),
    /// The tray icon was clicked, or its "Open" was.
    TrayOpen,
    TrayQuit,
    /// The app was started a second time, with these arguments, its own name left out. They come
    /// from outside: check them as any link.
    SecondLaunch(Vec<String>),
    /// The computer woke up. May come more than once for one sleep.
    Resumed,
    /// The user is signing out, or the computer is shutting down. There are a few seconds to save.
    SessionEnding,
}

/// Without the arguments, which can be links.
impl std::fmt::Debug for ShellEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ToastClicked(click) => f.debug_tuple("ToastClicked").field(click).finish(),
            Self::TrayOpen => f.write_str("TrayOpen"),
            Self::TrayQuit => f.write_str("TrayQuit"),
            Self::SecondLaunch(arguments) => {
                write!(f, "SecondLaunch({} arguments)", arguments.len())
            }
            Self::Resumed => f.write_str("Resumed"),
            Self::SessionEnding => f.write_str("SessionEnding"),
        }
    }
}
