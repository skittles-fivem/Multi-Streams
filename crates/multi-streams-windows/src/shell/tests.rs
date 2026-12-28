use std::fs;
use std::sync::mpsc::Receiver;
use std::time::Instant;

use multi_streams_testkit::folder::TestFolder;
use multi_streams_types::shell::ToastClick;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, WM_CLOSE, WM_ENDSESSION,
    WM_POWERBROADCAST, WM_QUERYENDSESSION,
};

use super::*;
use crate::sys::notices::send;
use crate::sys::power::something_keeps_awake;
use crate::tests::identity;

const LONG: Duration = Duration::from_secs(20);

fn listener() -> (OnShellEvent, Receiver<ShellEvent>) {
    let (sender, events) = mpsc::channel();
    let sender = Mutex::new(sender);
    let on_event = Arc::new(move |event| {
        let _ = sender.lock().unwrap().send(event);
    });
    (on_event, events)
}

fn shell() -> (WindowsShell, Receiver<ShellEvent>) {
    let (on_event, events) = listener();
    (WindowsShell::new(identity(), on_event).unwrap(), events)
}

#[test]
fn waking_up_is_told_and_going_to_sleep_is_not() {
    let (shell, events) = shell();
    send(shell.notices, WM_POWERBROADCAST, PBT_APMSUSPEND as usize);
    assert!(events.try_recv().is_err());
    for wake in [PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND] {
        send(shell.notices, WM_POWERBROADCAST, wake as usize);
        assert_eq!(events.try_recv(), Ok(ShellEvent::Resumed));
    }
}

#[test]
fn the_sessions_end_waits_for_the_app_to_save() {
    let (on_event, events) = listener();
    let shell = WindowsShell::with_time_to_save(identity(), on_event, LONG).unwrap();
    let window = shell.notices;
    // Asked, and then called off by another app: nothing has happened.
    assert_eq!(send(window, WM_QUERYENDSESSION, 0), 1);
    send(window, WM_ENDSESSION, 0);
    // Meant for windows people see.
    send(window, WM_CLOSE, 0);
    assert!(events.try_recv().is_err());

    let began = Instant::now();
    let ending = thread::spawn(move || send(window, WM_ENDSESSION, 1));
    assert_eq!(events.recv_timeout(LONG), Ok(ShellEvent::SessionEnding));
    // Saving takes a moment, and Windows waits.
    thread::sleep(Duration::from_millis(200));
    assert!(!ending.is_finished());
    drop(shell);
    ending.join().unwrap();
    assert!(began.elapsed() < LONG / 2, "{:?}", began.elapsed());
}

#[test]
fn the_sessions_end_does_not_wait_for_ever() {
    let (on_event, _events) = listener();
    let some = Duration::from_millis(200);
    let shell = WindowsShell::with_time_to_save(identity(), on_event, some).unwrap();
    let began = Instant::now();
    send(shell.notices, WM_ENDSESSION, 1);
    assert!((some..LONG).contains(&began.elapsed()));
}

/// Something else may keep this computer awake, and then only half of this can be seen.
#[test]
fn it_keeps_the_computer_awake_only_while_asked() {
    let quiet = || {
        (0..20).any(|_| {
            thread::sleep(Duration::from_millis(50));
            !something_keeps_awake()
        })
    };
    let could_sleep = quiet();
    let (shell, _events) = shell();
    shell.keep_awake(true);
    shell.keep_awake(true);
    assert!(something_keeps_awake());
    assert!(shell.awake.lock().unwrap().is_some());
    shell.keep_awake(false);
    assert!(shell.awake.lock().unwrap().is_none());
    if could_sleep {
        assert!(quiet(), "still awake");
        shell.keep_awake(true);
        assert!(something_keeps_awake());
        drop(shell);
        assert!(quiet(), "still awake after the end");
    } else {
        eprintln!("SKIPPED: another program keeps this computer awake");
    }
}

#[test]
fn it_never_waits_for_the_taskbar_or_a_notification() {
    let (shell, events) = shell();
    let toast = Toast {
        title: "Test".to_owned(),
        body: String::new(),
        on_click: ToastClick::ShowWindow,
    };
    // No window, one that isn't there, and an app Windows doesn't know.
    shell.taskbar(TaskbarProgress::Normal(f64::NAN));
    shell.set_window(Some(0x7fff_fff0));
    let began = Instant::now();
    for step in 0..1000 {
        shell.taskbar(TaskbarProgress::Normal(f64::from(step) / 1000.0));
        shell.toast(toast.clone());
        assert!(shell.work.waiting().toasts.len() <= WAITING_TOASTS);
    }
    shell.taskbar(TaskbarProgress::Indeterminate);
    shell.set_window(None);
    assert!(began.elapsed() < LONG);
    // It is still at work after all that.
    shell.recycle(&[]).unwrap();
    assert!(!shell.work.waiting().show_progress);
    assert!(events.try_recv().is_err());
}

#[test]
fn the_button_gets_the_last_progress_again_when_it_is_made_anew() {
    let work = |window, show_progress| Work {
        waiting: Mutex::new(Waiting {
            ended: false,
            window,
            progress: TaskbarProgress::Paused(0.5),
            show_progress,
            toasts: VecDeque::new(),
            recycle: VecDeque::new(),
        }),
        arrived: Signal::once().unwrap(),
    };
    assert!(work(Some(7), false).next().is_none());
    assert!(work(None, true).next().is_none());
    let work = work(Some(7), true);
    let next = work.next();
    assert!(matches!(
        next,
        Some(Job::Progress(7, TaskbarProgress::Paused(_)))
    ));
    // Once.
    assert!(work.next().is_none());
}

#[test]
fn files_are_recycled_through_the_shell() {
    let (shell, _events) = shell();
    let folder = TestFolder::new();
    // Nothing there, so nothing ends up in the user's Recycle Bin.
    shell.recycle(&[folder.join("gone.bin")]).unwrap();
    let error = shell.recycle(&[PathBuf::from("relative.bin")]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidRequest);
}

#[test]
fn whoever_waits_as_it_ends_gets_an_answer() {
    let (shell, _events) = shell();
    let (done, answer) = mpsc::channel();
    let files = Vec::new();
    {
        let mut waiting = shell.work.waiting();
        waiting.ended = true;
        waiting.recycle.push_back(Recycling { files, done });
    }
    drop(shell);
    assert!(answer.recv_timeout(LONG).is_err());
}

#[test]
fn it_can_be_dropped_from_its_own_event() {
    let slot: Arc<Mutex<Option<WindowsShell>>> = Arc::default();
    let (gone, went) = mpsc::channel();
    let gone = Mutex::new(gone);
    let on_event: OnShellEvent = {
        let slot = slot.clone();
        Arc::new(move |_| {
            let shell = slot.lock().unwrap().take();
            drop(shell);
            let _ = gone.lock().unwrap().send(());
        })
    };
    let shell = WindowsShell::new(identity(), on_event).unwrap();
    let window = shell.notices;
    *slot.lock().unwrap() = Some(shell);
    thread::spawn(move || send(window, WM_ENDSESSION, 1));
    went.recv_timeout(LONG).unwrap();
}

#[test]
fn what_is_not_there_is_not_opened() {
    let (shell, _events) = shell();
    let folder = TestFolder::new();
    for path in [folder.join("gone.exe"), folder.join("gone").join("x")] {
        assert_eq!(
            shell.open(&path).unwrap_err().kind(),
            ErrorKind::FileNotFound
        );
        assert_eq!(
            shell.reveal(&path).unwrap_err().kind(),
            ErrorKind::FileNotFound
        );
    }
    // Would be looked for along the PATH.
    for path in ["notepad.exe", "calc", "https://localhost/"] {
        let path = Path::new(path);
        assert_eq!(
            shell.open(path).unwrap_err().kind(),
            ErrorKind::InvalidRequest
        );
        assert!(shell.reveal(path).is_err());
    }
}

#[test]
fn only_a_web_link_is_opened() {
    for good in [
        "https://example.com/a?b=c&d=%22#e",
        "HTTP://Example.com",
        "http://[::1]:80/",
        "https://bücher.example/ü",
    ] {
        assert!(is_web_link(good), "{good}");
    }
    let (shell, _events) = shell();
    for bad in [
        "",
        "http",
        "https://",
        "https:///x",
        "http:example.com",
        "file:///C:/Windows/notepad.exe",
        r"C:\Windows\notepad.exe",
        r"\\server\share\x.exe",
        "javascript:alert(1)",
        "ms-settings:network",
        "multistreams://open",
        " https://example.com",
        "https://example.com/ --flag",
        "https://example.com/\" --flag",
        "https://example.com/\"--flag",
        "https://example.com/<x",
        "https://example.com/>x",
        "https://example.com/`x",
        "https://example.com/\n",
        "https://example.com/\0",
        r"https://\\server\share",
        "ünï",
    ] {
        let error = shell.open_link(bad).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidLink, "{bad:?}");
    }
    let secret = shell.open_link("ftp://me:hunter2@host/").unwrap_err();
    assert!(!secret.to_string().contains("hunter2"));
}

/// Runs a batch file, and opens a folder in Explorer, whose window it closes again.
#[test]
#[ignore = "opens windows on the desktop for a moment"]
fn a_file_and_a_folder_open() {
    use windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE;
    let (shell, _events) = shell();
    let folder = TestFolder::new();
    let name = identity().name;
    let place = folder.join(&name);
    fs::create_dir(&place).unwrap();
    let script = place.join("run & me.cmd");
    fs::write(&script, "@echo ran> \"%~dp0ran.txt\"\r\n").unwrap();
    let soon = |mut done: Box<dyn FnMut() -> bool>| {
        (0..100).any(|_| {
            thread::sleep(Duration::from_millis(100));
            done()
        })
    };
    shell.open(&script).unwrap();
    let ran = place.join("ran.txt");
    assert!(soon(Box::new(move || ran.exists())), "didn't run");

    shell.reveal(&script).unwrap();
    let explorer = move || crate::sys::notices::window_titled("CabinetWClass", &name);
    let opened = explorer.clone();
    assert!(soon(Box::new(move || opened().is_some())), "didn't open");
    send(explorer().unwrap(), WM_CLOSE, 0);
    assert!(soon(Box::new(move || explorer().is_none())), "didn't close");
}

/// What it looks like, only people can say.
#[test]
fn the_taskbar_takes_every_kind_of_progress() {
    let (shell, _events) = shell();
    let window = shell.notices;
    on_own_thread(|| {
        let taskbar = Taskbar::new().map_err(|e| com_error(&e))?;
        for progress in [
            TaskbarProgress::Normal(0.0),
            TaskbarProgress::Normal(2.0),
            TaskbarProgress::Paused(0.5),
            TaskbarProgress::Paused(f64::NAN),
            TaskbarProgress::Indeterminate,
            TaskbarProgress::None,
        ] {
            let shown = taskbar.show(window, progress);
            shown.map_err(|e| Error::other(format!("{progress:?}: {e}")))?;
        }
        Ok(())
    })
    .unwrap();
}
