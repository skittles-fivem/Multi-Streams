//! The [`Shell`] of Windows.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::shell::{Shell, ShellEvent, Toast};
use multi_streams_types::taskbar::TaskbarProgress;

use crate::recycle::recycle;
use crate::sys::com::{self, Apartment, Taskbar};
use crate::sys::notices::{self, Notice};
use crate::sys::power::Awake;
use crate::sys::{Signal, wide};
use crate::toast::Toasts;
use crate::{AppIdentity, OnShellEvent, com_error, on_own_thread, shell_path, tell};

/// How many notifications may wait. The oldest go first: they say the least by then.
const WAITING_TOASTS: usize = 16;
/// How long the end of the session is held up for the app to save. Windows allows about 5 seconds.
const TIME_TO_SAVE: Duration = Duration::from_millis(4500);

/// Drop it to end its threads, and with them whatever kept the computer awake.
///
/// When the session ends, the app gets [`ShellEvent::SessionEnding`] and a few seconds, which are
/// over early once this is dropped or the process has ended. So drop it only after saving.
pub struct WindowsShell {
    name: String,
    work: Arc<Work>,
    awake: Mutex<Option<Awake>>,
    /// Set as this is dropped, for the end of the session to wait for.
    saved: Arc<Saved>,
    notices: isize,
    threads: Vec<JoinHandle<()>>,
}

/// What waits for the COM thread.
struct Work {
    waiting: Mutex<Waiting>,
    arrived: Signal,
}

struct Waiting {
    ended: bool,
    window: Option<isize>,
    progress: TaskbarProgress,
    /// The button doesn't show `progress` yet.
    show_progress: bool,
    toasts: VecDeque<Toast>,
    recycle: VecDeque<Recycling>,
}

struct Recycling {
    files: Vec<PathBuf>,
    done: Sender<Result<(), Error>>,
}

enum Job {
    Progress(isize, TaskbarProgress),
    Toast(Toast),
    Recycle(Recycling),
    End,
}

#[derive(Default)]
struct Saved {
    is: Mutex<bool>,
    now: Condvar,
}

impl Saved {
    fn set(&self) {
        *self.is.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.now.notify_all();
    }

    fn wait(&self, longest: Duration) {
        let is = self.is.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = self.now.wait_timeout_while(is, longest, |is| !*is);
    }
}

impl Work {
    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, change: impl FnOnce(&mut Waiting)) {
        change(&mut self.waiting());
        self.arrived.set();
    }

    /// The next thing to do. What takes long comes last.
    fn next(&self) -> Option<Job> {
        let waiting = &mut *self.waiting();
        if waiting.ended {
            return Some(Job::End);
        }
        if std::mem::take(&mut waiting.show_progress)
            && let Some(window) = waiting.window
        {
            return Some(Job::Progress(window, waiting.progress));
        }
        if let Some(toast) = waiting.toasts.pop_front() {
            return Some(Job::Toast(toast));
        }
        waiting.recycle.pop_front().map(Job::Recycle)
    }

    /// The COM thread. Only the Recycle Bin has anybody waiting for how it went.
    fn run(&self, mut toasts: Toasts) {
        let mut taskbar = None;
        loop {
            let Some(job) = self.next() else {
                com::wait(&self.arrived);
                continue;
            };
            match job {
                Job::Progress(window, progress) => {
                    if taskbar.is_none() {
                        taskbar = Taskbar::new().ok();
                    }
                    let shown = taskbar
                        .as_ref()
                        .map(|taskbar| taskbar.show(window, progress));
                    if matches!(shown, Some(Err(_))) {
                        // Explorer may have started anew: begin again the next time.
                        taskbar = None;
                    }
                }
                Job::Toast(toast) => drop(toasts.show(toast)),
                Job::Recycle(Recycling { files, done }) => {
                    let _ = done.send(recycle(&files).map(drop));
                }
                Job::End => break,
            }
        }
        // Whoever still waits gets an answer.
        self.waiting().recycle.clear();
    }
}

impl WindowsShell {
    /// Names the app to Windows, so call it before the first window is made. Starts the COM thread,
    /// and listens for sleep and the end of the session. Writes nothing to the registry, so
    /// notifications may stay silent until the app has a Start menu shortcut (see
    /// [`LinkHandling`](crate::LinkHandling)).
    pub fn new(identity: AppIdentity, events: OnShellEvent) -> Result<Self, Error> {
        Self::with_time_to_save(identity, events, TIME_TO_SAVE)
    }

    fn with_time_to_save(
        identity: AppIdentity,
        events: OnShellEvent,
        time_to_save: Duration,
    ) -> Result<Self, Error> {
        identity.check()?;
        com::name_process(&identity.id).map_err(|e| com_error(&e))?;
        let work = Arc::new(Work {
            waiting: Mutex::new(Waiting {
                ended: false,
                window: None,
                progress: TaskbarProgress::None,
                show_progress: false,
                toasts: VecDeque::new(),
                recycle: VecDeque::new(),
            }),
            arrived: Signal::once().map_err(|e| Error::from_disk(&e))?,
        });
        // From here on, dropping it ends what has been started.
        let mut shell = Self {
            name: identity.name.clone(),
            work: work.clone(),
            awake: Mutex::new(None),
            saved: Arc::default(),
            notices: 0,
            threads: Vec::new(),
        };

        let (ready, started) = mpsc::channel();
        let toasts = Toasts::new(&identity.id, events.clone());
        shell.threads.push(start("multi-streams-com", move || {
            let apartment = Apartment::enter();
            let _ = ready.send(apartment.as_ref().map(drop).map_err(com_error));
            if apartment.is_ok() {
                work.run(toasts);
            }
        })?);
        started.recv().unwrap_or_else(|_| Err(didnt_start()))?;

        let (ready, started) = mpsc::channel();
        let saved = shell.saved.clone();
        shell.threads.push(start("multi-streams-notices", move || {
            let failed = ready.clone();
            let ended = notices::listen(
                &format!("{} is saving your downloads", identity.name),
                &|notice| match notice {
                    Notice::Resumed => tell(&events, ShellEvent::Resumed),
                    Notice::SessionEnding => {
                        tell(&events, ShellEvent::SessionEnding);
                        saved.wait(time_to_save);
                    }
                },
                |window| drop(ready.send(Ok(window))),
            );
            if let Err(error) = ended {
                let _ = failed.send(Err(Error::from_disk(&error)));
            }
        })?);
        shell.notices = started.recv().unwrap_or_else(|_| Err(didnt_start()))?;
        Ok(shell)
    }

    /// The window whose taskbar button shows the progress, as its `HWND`, or `None` once it is
    /// closed. Call it again when the taskbar has made the button anew.
    pub fn set_window(&self, window: Option<isize>) {
        self.work.add(|waiting| {
            waiting.window = window;
            waiting.show_progress = true;
        });
    }
}

fn start(name: &str, work: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>, Error> {
    let thread = thread::Builder::new().name(name.to_owned()).spawn(work);
    thread.map_err(|e| Error::from_disk(&e))
}

fn didnt_start() -> Error {
    Error::other("A part of the app that talks to Windows didn’t start")
}

impl Drop for WindowsShell {
    fn drop(&mut self) {
        self.saved.set();
        self.work.add(|waiting| waiting.ended = true);
        if self.notices != 0 {
            notices::leave(self.notices);
        }
        for thread in self.threads.drain(..) {
            // An event may be what led here, on that very thread. It ends by itself then.
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

impl Shell for WindowsShell {
    fn toast(&self, toast: Toast) {
        self.work.add(|waiting| {
            if waiting.toasts.len() == WAITING_TOASTS {
                waiting.toasts.pop_front();
            }
            waiting.toasts.push_back(toast);
        });
    }

    fn taskbar(&self, progress: TaskbarProgress) {
        self.work.add(|waiting| {
            waiting.progress = progress;
            waiting.show_progress = true;
        });
    }

    fn keep_awake(&self, on: bool) {
        let mut awake = self.awake.lock().unwrap_or_else(PoisonError::into_inner);
        if !on {
            *awake = None;
        } else if awake.is_none() {
            *awake = Awake::new(&format!("{} is downloading", self.name)).ok();
        }
    }

    fn recycle(&self, files: &[PathBuf]) -> Result<(), Error> {
        let (done, answer) = mpsc::channel();
        let files = files.to_vec();
        self.work
            .add(|waiting| waiting.recycle.push_back(Recycling { files, done }));
        answer
            .recv()
            .unwrap_or_else(|_| Err(Error::other("The Recycle Bin couldn’t be used. Try again.")))
    }

    fn reveal(&self, path: &Path) -> Result<(), Error> {
        let path = there(path)?;
        on_own_thread(|| com::reveal(&path).map_err(|e| com_error(&e)))
    }

    fn open(&self, path: &Path) -> Result<(), Error> {
        let path = there(path)?;
        on_own_thread(|| com::open(&path, path.parent()).map_err(|e| Error::from_disk(&e)))
    }

    fn open_link(&self, link: &str) -> Result<(), Error> {
        if !is_web_link(link) {
            // Without the link, which can hold a password.
            return Err(Error::new(
                ErrorKind::InvalidLink,
                "Not a web link that can be opened",
            ));
        }
        on_own_thread(|| com::open(Path::new(link), None).map_err(|e| Error::from_disk(&e)))
    }

    fn open_network_settings(&self) -> Result<(), Error> {
        on_own_thread(|| {
            com::open(Path::new("ms-settings:network"), None).map_err(|e| Error::from_disk(&e))
        })
    }
}

/// The path for the shell, of something that exists.
fn there(path: &Path) -> Result<PathBuf, Error> {
    let plain = shell_path(path)?;
    std::fs::symlink_metadata(path).map_err(|e: io::Error| Error::from_disk(&e))?;
    Ok(plain)
}

/// Whether Windows can be given this to open. It would start a program just as gladly, so it has
/// to be a web link beyond doubt; and it goes into the browser's command line, so it may not hold
/// what could end an argument there. A link in its written form never does.
fn is_web_link(link: &str) -> bool {
    let rest = ["https://", "http://"].iter().find_map(|scheme| {
        let start = link.get(..scheme.len())?;
        start
            .eq_ignore_ascii_case(scheme)
            .then(|| &link[scheme.len()..])
    });
    rest.is_some_and(|rest| {
        rest.starts_with(|c: char| c.is_alphanumeric() || c == '[')
            && !rest.contains(|c: char| {
                c.is_whitespace() || c.is_control() || matches!(c, '"' | '<' | '>' | '\\' | '`')
            })
            && wide(link).is_ok()
    })
}

#[cfg(test)]
mod tests;
