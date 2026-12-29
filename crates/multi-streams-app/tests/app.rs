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
use multi_streams_engine::EngineParts;
use multi_streams_testkit::folder::TestFolder;
use multi_streams_testkit::server::{Server, first_difference};
use multi_streams_types::engine::{
    BrowserAccess, Change, Command, EngineApi, EngineHandle, EventStream, LinkId, PendingLink,
    Reply, Snapshot,
};
use multi_streams_types::error::Error;
use multi_streams_types::fakes::{FakeShell, ManualClock, ShellCall};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::schedule::TimeStyle;
use multi_streams_types::shell::ShellEvent;
use multi_streams_types::state::{DownloadUpdate, FileValidators, Probe, ProbeSource};
use multi_streams_windows::{AppIdentity, LocalZone, STARTED_BY_WINDOWS, load_only_from_windows};
use support::browser::Browser;
use support::engine::Engine;
use support::scene;
use support::win::{Hwnd, own_window};

/// Each with the least time it takes: a copy that ends sooner skipped something.
const CASES: [(&str, fn(), Duration); 5] = [
    (
        "closing_leaves_downloads_running_in_the_tray",
        in_the_tray,
        Duration::from_millis(1800),
    ),
    (
        "a_browser_that_was_there_keeps_it_in_the_tray",
        for_the_browser,
        Duration::from_millis(1800),
    ),
    (
        "the_browser_still_reaches_it_after_the_window_closed",
        after_the_window,
        Duration::from_millis(2000),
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

/// Does this beside the app, which has to end soon after it.
fn meanwhile(act: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        // A failure here must end the process, or it would run on.
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(act));
        if done.is_err() {
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_secs(6));
        eprintln!("    it hasn't quit, 6 s after it should have");
        std::process::exit(1);
    });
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
    meanwhile(move || act(seen));
    let handle = if endless {
        EngineHandle::new(Endless(engine))
    } else {
        EngineHandle::new(engine)
    };
    run_over(handle, shell, mailbox, numbers, quitting, arguments);
}

fn run_over(
    handle: EngineHandle,
    shell: Arc<FakeShell>,
    mailbox: Mailbox,
    numbers: Arc<Mutex<Vec<Option<isize>>>>,
    quitting: Arc<AtomicUsize>,
    arguments: &[&str],
) {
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
            extension_folder: r"C:\no such folder".into(),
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

fn for_the_browser() {
    let link = |id| PendingLink {
        id: LinkId(id),
        url: "https://files.test/a.zip".into(),
        probe: Some(Probe {
            requested_url: "https://files.test/a.zip".into(),
            final_url: "https://files.test/a.zip".into(),
            supports_ranges: true,
            total_bytes: Some(5),
            suggested_file_name: "a.zip".into(),
            content_type: None,
            validators: FileValidators::default(),
            source: ProbeSource::Http,
        }),
        problem: None,
        from_browser: Some("Chrome".into()),
        signed_in_to: None,
        failed_match: None,
    };
    let mut state = scene::snapshot();
    state.downloads.clear();
    state.browser = BrowserAccess::Open { port: 19388 };
    state.settings.settings.browser_extension_used = true;
    // From before the last quit.
    state.links = vec![link(1)];
    start(state, false, &[STARTED_BY_WINDOWS], move |seen| {
        std::thread::sleep(Duration::from_millis(1500));
        assert!(window().is_none(), "an old link opened a window");
        // What starts by itself is a change of the list only.
        let begun = scene::snapshot().downloads[0].clone();
        let id = begun.id();
        seen.engine
            .fake
            .change(Change::Download(Box::new(DownloadUpdate {
                seq: 1,
                total_blocks: begun.transfer.block_count(),
                info: begun.info,
                transfer: begun.transfer,
            })));
        std::thread::sleep(Duration::from_millis(400));
        assert!(window().is_none(), "a download that began opened a window");
        seen.engine.fake.change(Change::Removed(id));

        seen.engine.links(vec![link(1), link(2)]);
        until("a window for a link that needs the user", || {
            window().is_some()
        });
        std::thread::sleep(Duration::from_millis(500));
        window().unwrap().ask_to_close();
        until("the window closes", || window().is_none());
        assert_eq!(toasts(&seen.shell), 0, "it says that something goes on");
        // The same ones again are nothing new.
        seen.engine.links(vec![link(2)]);
        std::thread::sleep(Duration::from_millis(400));
        assert!(window().is_none(), "a link opened a second window");
        assert_eq!(seen.quitting.load(Ordering::SeqCst), 0);
        seen.mailbox.put(ShellEvent::TrayQuit);
    });
}

/// Over the real engine, with the window hidden.
fn after_the_window() {
    let size = 2 << 20;
    let server = Server::start(0, size).unwrap();
    let folder = TestFolder::new();
    let out = folder.join("out");
    let shell = Arc::new(FakeShell::default());
    let browser = Browser::at_a_free_port();
    let zone = Arc::new(LocalZone);
    let parts = EngineParts::system(folder.join("data"), out.clone(), shell.clone(), zone);
    let mut parts = parts.unwrap();
    parts.browser_ports = vec![browser.port];
    let engine = multi_streams_engine::Engine::start(parts).unwrap();
    let mailbox = Mailbox::default();
    let seen = mailbox.clone();
    meanwhile(move || {
        until("a window", || window().is_some());
        until("the bridge", || browser.finds_the_app());
        // That it was there is being saved.
        std::thread::sleep(Duration::from_millis(500));
        window().unwrap().ask_to_close();
        until("the window closes", || window().is_none());
        let hand_over = |seed, name| {
            let token = browser.add(&server.url(seed, name)).unwrap();
            assert!(browser.confirm(&token), "it isn't taken");
        };
        hand_over(4, "four.bin");
        let file = out.join("four.bin");
        until("the file", || file.exists());
        assert_eq!(first_difference(&file, 4, size).unwrap(), None);
        assert!(window().is_none(), "a window came for it");
        // Now nothing can be saved where downloads go.
        std::fs::remove_dir_all(&out).unwrap();
        std::fs::write(&out, "in the way").unwrap();
        hand_over(5, "five.bin");
        until("a window with the reason", || window().is_some());
        std::thread::sleep(Duration::from_millis(1500));
        seen.put(ShellEvent::TrayQuit);
    });
    run_over(engine, shell, mailbox, Arc::default(), Arc::default(), &[]);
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
