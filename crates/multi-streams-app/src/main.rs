//! Multi Streams: puts Windows, the engine and the window together.

// No console window next to the app. Errors at the start are said in a message box.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use multi_streams_app::app::{Mailbox, Plan, run, say_why, trial_folder, trial_port};
use multi_streams_app::desk::{Entry, Parts, Registration};
use multi_streams_app::extension;
use multi_streams_app::sys::{Folders, has_24_hours};
use multi_streams_engine::{Engine, EngineParts, data_folder};
use multi_streams_types::clock::SystemClock;
use multi_streams_types::error::Error;
use multi_streams_types::schedule::{TimeStyle, TimeZone};
use multi_streams_types::shell::Shell;
use multi_streams_windows::{
    AppIdentity, Instance, Launch, LinkHandling, LocalZone, StartWithWindows, WindowsShell,
    load_only_from_windows,
};

/// How long after the last key a pasted link is looked at.
const PROBE_AFTER: Duration = Duration::from_millis(600);

fn main() -> ExitCode {
    load_only_from_windows();
    match start() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            say_why(&error);
            ExitCode::FAILURE
        }
    }
}

fn start() -> Result<(), Error> {
    let arguments: Vec<String> = std::env::args_os()
        .skip(1)
        // One that isn't text is no link either.
        .filter_map(|argument| argument.into_string().ok())
        .collect();
    let folders = Folders::find()
        .ok_or_else(|| Error::other("Windows didn’t say where your folders are."))?;
    let trial = trial_folder(&arguments)?;
    let is_trial = trial.is_some();
    let trial_port = trial_port(&arguments)?;
    let identity = if is_trial {
        // Its notifications and tray icon can't be taken for the app's own.
        AppIdentity {
            id: "MultiStreams.Trial".to_owned(),
            name: "Multi Streams trial".to_owned(),
        }
    } else {
        AppIdentity::default()
    };
    let data = trial.unwrap_or_else(|| data_folder(&folders.roaming));
    let mailbox = Mailbox::default();

    // First of all, and let go of last: only one copy may touch the data folder.
    let only = match Instance::claim(&identity, &data, &arguments, mailbox.listener())? {
        Launch::First(instance) => instance,
        Launch::Second => return Ok(()),
    };
    let windows = Arc::new(WindowsShell::new(identity.clone(), mailbox.listener())?);
    let shell: Arc<dyn Shell> = windows.clone();
    let zone: Arc<dyn TimeZone + Send + Sync> = Arc::new(LocalZone);
    let mut parts = EngineParts::system(
        data.clone(),
        folders.downloads.clone(),
        shell.clone(),
        zone.clone(),
    )?;
    if is_trial {
        parts.browser_ports = trial_port.into_iter().collect();
    }
    let engine = Engine::start(parts)?;
    let extension_folder = extension::folder_in(&data);
    let old_extension = extension_folder.clone();
    // Beside the start, which doesn't need it. If it fails the one that is there still works.
    std::thread::spawn(move || extension::update(&old_extension));
    let program = std::env::current_exe().map_err(|error| Error::from_disk(&error))?;
    let parts = Parts {
        engine,
        shell,
        clock: Arc::new(SystemClock),
        zone,
        style: if has_24_hours() {
            TimeStyle::International
        } else {
            TimeStyle::Us
        },
        downloads_folder: folders.downloads,
        home: folders.home.to_string_lossy().into_owned(),
        // A trial leaves Windows as it is: no links, no start with Windows, no shortcut.
        registration: (!is_trial).then(|| {
            Arc::new(Windows {
                identity: identity.clone(),
                program,
            }) as Arc<dyn Registration>
        }),
        extension_folder,
        contrast: multi_streams_app::sys::contrast,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        probe_after: PROBE_AFTER,
        copied: |cx| cx.read_from_clipboard().and_then(|held| held.text()),
    };
    run(Plan {
        parts,
        mailbox,
        set_window: Box::new(move |window| windows.set_window(window)),
        tray: Some(identity),
        arguments,
        show: true,
        quitting: Box::new(only.stop_answering()),
    });
    Ok(())
}

/// The entries in Windows for this copy of the app.
struct Windows {
    identity: AppIdentity,
    program: PathBuf,
}

impl Windows {
    fn links(&self) -> LinkHandling {
        LinkHandling {
            identity: self.identity.clone(),
            program: self.program.clone(),
        }
    }

    fn startup(&self) -> StartWithWindows {
        StartWithWindows {
            identity: self.identity.clone(),
            program: self.program.clone(),
        }
    }
}

impl Registration for Windows {
    fn is_on(&self, entry: Entry) -> Result<bool, Error> {
        match entry {
            Entry::Links => self.links().is_on(),
            Entry::Startup => self.startup().is_on(),
        }
    }

    fn set(&self, entry: Entry, on: bool) -> Result<(), Error> {
        match (entry, on) {
            (Entry::Links, true) => self.links().switch_on(),
            (Entry::Links, false) => self.links().switch_off(),
            (Entry::Startup, true) => self.startup().switch_on(),
            (Entry::Startup, false) => self.startup().switch_off(),
        }
    }

    fn add_shortcut(&self) -> Result<(), Error> {
        self.links().add_shortcut()
    }
}
