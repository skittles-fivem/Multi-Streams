//! The app around the window: starting in the tray, closing, opening again and quitting. Each case
//! is a process of its own, as GPUI runs once in one. The window stays hidden, the tray icon has a
//! throwaway name and is there for a few seconds.

mod support;

use std::process::{Command as Process, ExitCode};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use multi_streams_app::app::{Mailbox, Plan, run};
use multi_streams_app::desk::Parts;
use multi_streams_types::engine::{Command, EngineApi, EngineHandle, EventStream, Reply, Snapshot};
use multi_streams_types::error::Error;
use multi_streams_types::fakes::{FakeShell, ManualClock, ShellCall};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::schedule::TimeStyle;
use multi_streams_types::shell::ShellEvent;
use multi_streams_windows::{AppIdentity, STARTED_BY_WINDOWS, load_only_from_windows};
use support::engine::Engine;
use support::scene;
use support::win::{Hwnd, own_window};

/// Each with the least time it takes: a copy that ends sooner skipped something.
const CASES: [(&str, fn(), Duration); 3] = [
    (
        "closing_leaves_downloads_running_in_the_tray",
        in_the_tray,
        Duration::from_millis(1800),
    ),
    (
        "closing_with_nothing_running_quits",
        quits,
        Duration::from_millis(500),
    ),
    (
        "an_engine_that_never_ends_does_not_hold_up_quitting",
        never_ends,
        Duration::from_millis(3500),
    ),
];

fn main() -> ExitCode {
    // As the program does, so that a window is known to open all the same.
    load_only_from_windows();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, name] = &arguments[..]
        && flag == "--case"
    {
        for (_, case, _) in CASES.iter().filter(|(other, ..)| other == name) {
            case();
        }
        return ExitCode::SUCCESS;
    }
    let mut failed = 0;
    let program = std::env::current_exe().expect("this program");
    // All at once.
    let running = CASES.map(|(name, _, least)| {
        let child = Process::new(&program)
            .args(["--case", name])
            .spawn()
            .expect("a second copy");
        std::thread::spawn(move || {
            let (began, mut child) = (Instant::now(), child);
            let ended = child.wait().is_ok_and(|status| status.success());
            (name, ended && began.elapsed() >= least)
        })
    });
    for one in running {
        let (name, ended) = one.join().expect("a thread that only waits");
        failed += usize::from(!ended);
        println!("test {name} ... {}", if ended { "ok" } else { "FAILED" });
    }
    println!(
        "test result: {} passed; {failed} failed",
        CASES.len() - failed
    );
    if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// An engine that takes for ever to end.
struct Endless(Engine);

impl EngineApi for Endless {
    fn send(&self, command: Command) -> BoxFuture<'static, Result<Reply, Error>> {
        self.0.send(command)
    }

    fn events(&self) -> EventStream {
        self.0.events()
    }

    fn shutdown(&self) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct Seen {
    engine: Engine,
    shell: Arc<FakeShell>,
    mailbox: Mailbox,
    numbers: Arc<Mutex<Vec<Option<isize>>>>,
    quitting: Arc<AtomicUsize>,
}

fn window() -> Option<Hwnd> {
    ["Multi Streams", "Multi Streams — 45%"]
        .into_iter()
        .find_map(own_window)
}

fn until(what: &str, holds: impl FnMut() -> bool) {
    within(Duration::from_secs(8), what, holds);
}

fn within(time: Duration, what: &str, mut holds: impl FnMut() -> bool) {
    let began = Instant::now();
    while !holds() {
        if began.elapsed() > time {
            eprintln!("    never: {what}");
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn start(
    state: Snapshot,
    endless: bool,
    arguments: &[&str],
    act: impl FnOnce(Seen) + Send + 'static,
) {
    let engine = Engine::new(state);
    let shell = Arc::new(FakeShell::default());
    let mailbox = Mailbox::default();
    let numbers = Arc::new(Mutex::new(Vec::new()));
    let quitting = Arc::new(AtomicUsize::new(0));
    let seen = Seen {
        engine: engine.clone(),
        shell: shell.clone(),
        mailbox: mailbox.clone(),
        numbers: numbers.clone(),
        quitting: quitting.clone(),
    };
    std::thread::spawn(move || {
        // A failure here must end the process, or it would run on.
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| act(seen)));
        if done.is_err() {
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_secs(6));
        eprintln!("    it hasn't quit, 6 s after it should have");
        std::process::exit(1);
    });
    let handle = if endless {
        EngineHandle::new(Endless(engine))
    } else {
        EngineHandle::new(engine)
    };
    let name = format!("MultiStreams-AppTest-{}", std::process::id());
    run(Plan {
        parts: Parts {
            engine: handle,
            shell,
            clock: Arc::new(ManualClock::at(scene::NOW)),
            zone: Arc::new(|_| 0),
            style: TimeStyle::International,
            downloads_folder: r"C:\Users\Someone\Downloads".into(),
            home: r"C:\Users\Someone".into(),
            registration: None,
            contrast: || None,
            version: "0.0.0-test".into(),
            probe_after: Duration::from_millis(100),
            copied: |_| None,
        },
        mailbox,
        set_window: Box::new(move |number| numbers.lock().unwrap().push(number)),
        tray: Some(AppIdentity {
            id: name.clone(),
            name,
        }),
        arguments: arguments.iter().map(|&word| word.to_owned()).collect(),
        show: false,
        quitting: Box::new(move || {
            quitting.fetch_add(1, Ordering::SeqCst);
        }),
    });
}

fn toasts(shell: &FakeShell) -> usize {
    let calls = shell.take_calls();
    calls
        .iter()
        .filter(|call| matches!(call, ShellCall::Toast(_)))
        .count()
}

fn in_the_tray() {
    start(scene::snapshot(), false, &[STARTED_BY_WINDOWS], |seen| {
        std::thread::sleep(Duration::from_millis(1500));
        assert!(
            window().is_none(),
            "Windows started it, and it opened a window"
        );
        // A link given to a second copy opens it, and is only offered.
        let link = "multistreams://download?url=x".to_owned();
        seen.mailbox
            .put(ShellEvent::SecondLaunch(vec![link.clone()]));
        until("a window for a second start", || window().is_some());
        let mut offered = false;
        until("the link reaches the engine", || {
            let sent = seen.engine.fake.take_commands();
            offered |= sent
                .iter()
                .any(|one| matches!(one, Command::OfferLink(it) if it.0 == link));
            offered
        });
        let number = window().map(Hwnd::number);
        let mut told = seen.numbers.lock().unwrap().clone();
        // It is told again once the taskbar has made its button.
        told.dedup();
        assert_eq!(
            told,
            [number],
            "the taskbar's progress isn't told which window"
        );

        window().unwrap().ask_to_close();
        until("the window closes", || window().is_none());
        until("nobody has progress on a window that is gone", || {
            seen.numbers.lock().unwrap().last() == Some(&None)
        });
        assert_eq!(toasts(&seen.shell), 1, "nothing says that it goes on");

        seen.mailbox.put(ShellEvent::Resumed);
        until("waking up reaches the engine without a window", || {
            let sent = seen.engine.fake.take_commands();
            sent.iter().any(|one| matches!(one, Command::SystemResumed))
        });
        seen.mailbox.put(ShellEvent::TrayOpen);
        until("a window from the tray", || window().is_some());
        std::thread::sleep(Duration::from_millis(300));
        window().unwrap().ask_to_close();
        until("the window closes again", || window().is_none());
        assert_eq!(toasts(&seen.shell), 0, "it says so every time");
        seen.mailbox.put(ShellEvent::TrayQuit);
    });
}

fn quits() {
    let mut state = scene::snapshot();
    state.downloads.clear();
    start(state, false, &[], |_| {
        until("a window", || window().is_some());
        std::thread::sleep(Duration::from_millis(500));
        window().unwrap().ask_to_close();
    });
}

fn never_ends() {
    start(scene::snapshot(), true, &[], |seen| {
        until("a window", || window().is_some());
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(seen.quitting.load(Ordering::SeqCst), 0);
        seen.mailbox.put(ShellEvent::TrayQuit);
        seen.mailbox.put(ShellEvent::TrayQuit);
        // Well before the app gives up on its engine and ends, which would look like success.
        within(Duration::from_secs(1), "later copies are told", || {
            seen.quitting.load(Ordering::SeqCst) == 1
        });
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(seen.quitting.load(Ordering::SeqCst), 1);
        assert!(
            window().is_some(),
            "it quits without waiting for what is being saved"
        );
    });
}
