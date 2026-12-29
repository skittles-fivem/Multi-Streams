//! The app around the window: opening it again from the tray, closing, and quitting.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Poll, Waker};
use std::time::Duration;

use gpui_kit::component::menu::ShowContextMenu;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyWindowHandle, App, AsyncApp, Entity, KeyBinding, QuitMode, TitlebarOptions, WindowBounds,
    WindowOptions, point, px, size,
};
use multi_streams_types::engine::{Command, LinkId};
use multi_streams_types::error::Error;
use multi_streams_types::shell::{ShellEvent, Toast, ToastClick};
use multi_streams_windows::{AppIdentity, OnShellEvent, STARTED_BY_WINDOWS, Tray};

use crate::actions::Action;
use crate::desk::{Desk, Parts};
use crate::look::{Design, Look};
use crate::sys;
use crate::window::{Shell, TITLE, fitting, smallest};

/// How long saving may take when quitting.
const PATIENCE: Duration = Duration::from_secs(3);

/// By when the taskbar has made a new window's button.
const BUTTON_IS_THERE: Duration = Duration::from_millis(1500);

#[derive(Default)]
struct Waiting {
    events: VecDeque<ShellEvent>,
    waker: Option<Waker>,
}

/// Carries what the desktop says, on whatever thread, to the window's, which waits without polling.
#[derive(Clone, Default)]
pub struct Mailbox(Arc<Mutex<Waiting>>);

impl Mailbox {
    pub fn put(&self, event: ShellEvent) {
        let waker = {
            let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            waiting.events.push_back(event);
            waiting.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub fn listener(&self) -> OnShellEvent {
        let mailbox = self.clone();
        Arc::new(move |event| mailbox.put(event))
    }

    async fn take(&self) -> ShellEvent {
        poll_fn(|cx| {
            let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            match waiting.events.pop_front() {
                Some(event) => Poll::Ready(event),
                None => {
                    waiting.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }
}

/// Tells who shows progress on the taskbar button which window has it.
type SetWindow = Rc<dyn Fn(Option<isize>)>;

pub struct Plan {
    pub parts: Parts,
    pub mailbox: Mailbox,
    pub set_window: Box<dyn Fn(Option<isize>)>,
    /// Without one, closing the window always quits.
    pub tray: Option<AppIdentity>,
    /// What the app was started with, its own name left out.
    pub arguments: Vec<String>,
    /// Whether the window is seen. The tests keep it hidden, off the user's desktop.
    pub show: bool,
    /// Called once, when quitting begins. What is handed over after that would be lost.
    pub quitting: Box<dyn Fn()>,
}

/// The window, while there is one, and what outlives it.
struct Open {
    window: Option<AnyWindowHandle>,
    number: Option<isize>,
    tray: Option<Tray>,
    has_told: bool,
    is_quitting: bool,
}

struct Running {
    desk: Entity<Desk>,
    set_window: SetWindow,
    is_seen: bool,
    quitting: Box<dyn Fn()>,
    open: RefCell<Open>,
}

/// Runs until the app quits. On the main thread.
pub fn run(plan: Plan) {
    gpui_kit::application()
        .with_assets(crate::ui::Icons)
        // GPUI would otherwise quit with its last window, and there would be no tray.
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| start(plan, cx));
}

fn start(plan: Plan, cx: &mut App) {
    let Plan {
        parts,
        mailbox,
        set_window,
        tray,
        arguments,
        show,
        quitting,
    } = plan;
    gpui_kit::init(cx);
    Look::new(Design::default(), false).install(cx);
    let desk = cx.new(|cx| Desk::new(parts, cx));
    desk.update(cx, |desk, cx| desk.show_look(cx));
    watch_links(&desk, mailbox.clone(), cx);
    let running = Rc::new(Running {
        desk,
        set_window: set_window.into(),
        is_seen: show,
        quitting,
        open: RefCell::new(Open {
            window: None,
            number: None,
            tray: None,
            has_told: false,
            is_quitting: false,
        }),
    });
    let stays_down = arguments
        .iter()
        .any(|argument| argument == STARTED_BY_WINDOWS);
    cx.spawn(async move |cx| {
        // Made here, once Windows' message loop runs on this thread.
        let tray = tray.and_then(|identity| {
            let icon = tray_icon();
            // Without one the app still works; closing the window then quits it.
            Tray::show(&identity, icon, ICON_SIDE as u32, mailbox.listener()).ok()
        });
        let has_tray = tray.is_some();
        running.open.borrow_mut().tray = tray;
        if !(stays_down && has_tray) {
            running.show(cx).await;
        }
        running.offer(&arguments, cx);
        loop {
            let event = mailbox.take().await;
            running.on(event, cx).await;
        }
    })
    .detach();
}

/// Brings the window for each new link of the browser's. They show in the state only if they need the
/// user: those that start by themselves never do.
fn watch_links(desk: &Entity<Desk>, mailbox: Mailbox, cx: &mut App) {
    let mut newest: Option<LinkId> = None;
    let mut is_first = true;
    cx.observe(desk, move |desk, cx| {
        let desk = desk.read(cx);
        if !desk.is_ready() {
            return;
        }
        let links = desk.state().links.iter();
        let of_browser = links.filter(|link| link.probe.is_some());
        let last = of_browser.map(|link| link.id).max();
        // One from before the last quit waits until the window is opened.
        if last > newest && !is_first {
            // As from the tray, so that it takes its turn with whatever else opens the window.
            mailbox.put(ShellEvent::TrayOpen);
        }
        newest = newest.max(last);
        is_first = false;
    })
    .detach();
}

impl Running {
    async fn on(self: &Rc<Self>, event: ShellEvent, cx: &mut AsyncApp) {
        match event {
            ShellEvent::TrayOpen | ShellEvent::ToastClicked(ToastClick::ShowWindow) => {
                self.show(cx).await;
            }
            ShellEvent::ToastClicked(ToastClick::Reveal(id)) => {
                let there = self.desk.read_with(cx, |desk, _| {
                    let item = desk.find(id);
                    item.is_some_and(|item| Action::Reveal.applies_to(item))
                });
                if there {
                    self.desk
                        .update(cx, |desk, cx| desk.run(Action::Reveal, vec![id], cx));
                } else {
                    self.show(cx).await;
                }
            }
            ShellEvent::SecondLaunch(arguments) => {
                self.show(cx).await;
                self.offer(&arguments, cx);
            }
            ShellEvent::Resumed => self.desk.update(cx, |desk, cx| {
                desk.send(Command::SystemResumed, "Something went wrong", cx);
            }),
            ShellEvent::TrayQuit | ShellEvent::SessionEnding => {
                cx.update(|cx| self.quit(cx));
            }
        }
    }

    /// What came with a start. The engine decides what it takes, and only ever offers it.
    fn offer(&self, arguments: &[String], cx: &mut AsyncApp) {
        // One is all Windows ever passes for a link.
        let link = arguments
            .iter()
            .find(|argument| !argument.starts_with("--"));
        if let Some(link) = link.cloned() {
            self.desk.update(cx, |desk, cx| desk.offer(link, cx));
        }
    }

    async fn show(self: &Rc<Self>, cx: &mut AsyncApp) {
        let (window, number) = {
            let open = self.open.borrow();
            (open.window, open.number)
        };
        if let Some(window) = window {
            let there = window.update(cx, |_, window, _| {
                if self.is_seen {
                    window.activate_window();
                }
            });
            if there.is_ok() {
                if let Some(number) = number.filter(|_| self.is_seen) {
                    sys::bring_forward(number);
                }
                return;
            }
        }
        // The engine first says what it has, so that the window comes up in the chosen look and with
        // its downloads. If that takes long, the window says that it is waiting.
        for _ in 0..50 {
            let waits = |desk: &Desk, _: &App| !desk.is_ready() && !desk.has_stopped();
            if !self.desk.read_with(cx, waits) {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(20))
                .await;
        }
        // A finished file may have been moved while nobody looked.
        self.desk.update(cx, |desk, cx| {
            desk.send(Command::RefreshHistory, "Something went wrong", cx);
        });
        let (here, running) = (self.clone(), self.clone());
        let opened = cx.update(|cx| {
            let opened = move |number| {
                here.open.borrow_mut().number = number;
                (here.set_window)(number);
            };
            open_window(&self.desk, self.is_seen, cx, opened, move |cx| {
                running.may_close(cx)
            })
        });
        match opened.await {
            Ok((window, _)) => {
                self.open.borrow_mut().window = Some(window);
                // Progress shown before the taskbar has made the button is lost, and only the
                // window itself, which is GPUI's, is told when it has.
                let running = self.clone();
                cx.spawn(async move |cx| {
                    cx.background_executor().timer(BUTTON_IS_THERE).await;
                    let number = running.open.borrow().number;
                    if number.is_some() {
                        (running.set_window)(number);
                    }
                })
                .detach();
            }
            Err(error) => {
                // On a thread of its own, as it waits for the user.
                let text = format!("Multi Streams couldn’t open its window. {error}");
                std::thread::spawn(move || sys::say("Multi Streams", &text));
                let has_tray = self.open.borrow().tray.is_some();
                if !has_tray {
                    cx.update(|cx| self.quit(cx));
                }
            }
        }
    }

    /// Whether the window goes, and what that means: with downloads running, or a browser that wants
    /// to reach it, the app stays behind in the tray, else it ends.
    fn may_close(self: &Rc<Self>, cx: &mut App) -> bool {
        let desk = self.desk.read(cx);
        let (downloads, uploads) = desk.at_work();
        let is_working = downloads || uploads;
        let stays = is_working || desk.state().stays_for_browser();
        let mut open = self.open.borrow_mut();
        if !stays || open.tray.is_none() {
            drop(open);
            self.quit(cx);
            // It stays until everything is saved, so that nothing seems lost.
            return false;
        }
        open.window = None;
        open.number = None;
        if is_working && !std::mem::replace(&mut open.has_told, true) {
            let (title, what) = match (downloads, uploads) {
                (true, true) => ("Multi Streams is still working", "Downloads and uploads"),
                (false, true) => ("Multi Streams is still uploading", "Uploads"),
                _ => ("Multi Streams is still downloading", "Downloads"),
            };
            desk.parts().shell.toast(Toast {
                title: title.into(),
                body: format!(
                    "{what} will continue in the background. Open Multi Streams again, or use its tray \
                     icon, to quit."
                ),
                on_click: ToastClick::ShowWindow,
            });
        }
        drop(open);
        (self.set_window)(None);
        true
    }

    fn quit(self: &Rc<Self>, cx: &mut App) {
        if std::mem::replace(&mut self.open.borrow_mut().is_quitting, true) {
            return;
        }
        (self.quitting)();
        let saved = self.desk.read(cx).parts().engine.shutdown();
        let running = self.clone();
        cx.spawn(async move |cx| {
            saved.await;
            running.end(cx);
        })
        .detach();
        // Whatever holds the saving up, the app ends.
        let running = self.clone();
        cx.spawn(async move |cx| {
            cx.background_executor().timer(PATIENCE).await;
            running.end(cx);
        })
        .detach();
    }

    fn end(&self, cx: &mut AsyncApp) {
        // GPUI may end the process without letting go of anything, and an icon would stay behind.
        let tray = self.open.borrow_mut().tray.take();
        drop(tray);
        cx.update(|cx| cx.quit());
    }
}

/// Opens the window over what is already running. `opened` gets its number; `may_close` is asked when the user closes it.
pub fn open_window(
    desk: &Entity<Desk>,
    show: bool,
    cx: &mut App,
    opened: impl FnOnce(Option<isize>) + 'static,
    may_close: impl Fn(&mut App) -> bool + 'static,
) -> gpui_kit::Task<gpui_kit::Result<(AnyWindowHandle, Entity<Shell>)>> {
    let screen = cx.primary_display();
    let room = screen.map(|screen| screen.visible_bounds().size);
    let area = gpui_kit::Bounds::centered(None, fitting(size(px(1280.), px(840.)), room), cx);
    // On a small screen its corner must still be on it.
    let origin = point(area.origin.x.max(px(0.)), area.origin.y.max(px(0.)));
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(gpui_kit::Bounds::new(
            origin, area.size,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some(TITLE.into()),
            ..Default::default()
        }),
        focus: show,
        show,
        window_min_size: Some(smallest(room)),
        ..Default::default()
    };
    let desk = desk.clone();
    // The kit only knows Shift+F10. A second window binds it again, to the same.
    cx.bind_keys([KeyBinding::new("menu", ShowContextMenu, None)]);
    gpui_kit::open_window(options, cx, move |window, cx| {
        // It has its first title only now.
        opened(sys::own_window(TITLE));
        window.on_window_should_close(cx, move |_, cx| may_close(cx));
        cx.new(|cx| Shell::new(desk, window, cx))
    })
}

const ICON_SIDE: usize = 32;

/// An arrow down onto a line, white on the app's green, drawn here so that no file is needed.
fn tray_icon() -> Vec<u8> {
    let side = ICON_SIDE as i32;
    let mut pixels = Vec::with_capacity(ICON_SIDE * ICON_SIDE * 4);
    for y in 0..side {
        for x in 0..side {
            let (across, down) = ((2 * x + 1 - side).abs(), (2 * y + 1 - side).abs());
            // The corners are cut a little.
            let inside = across + down < 2 * side - 8;
            let shaft = across <= 5 && (6..16).contains(&y);
            let head = (14..22).contains(&y) && across <= 2 * (22 - y);
            let line = (24..27).contains(&y) && across <= 19;
            pixels.extend(match (inside, shaft || head || line) {
                (false, _) => [0, 0, 0, 0],
                (true, true) => [255, 255, 255, 255],
                (true, false) => [0x0b, 0x7a, 0x64, 255],
            });
        }
    }
    pixels
}

/// So that a failed start says why, rather than seem to do nothing.
pub fn say_why(error: &Error) {
    let text = format!("Multi Streams can’t start. {}", error.user_text());
    sys::say("Multi Streams", &text);
}

/// How to start a second copy that shares nothing with the first: `--data-folder=<full path>`.
const DATA_FOLDER: &str = "--data-folder=";

/// The data folder the app was told to use in place of its own, for trying it out.
pub fn trial_folder(arguments: &[String]) -> Result<Option<PathBuf>, Error> {
    let mut folders = arguments
        .iter()
        .filter_map(|argument| argument.strip_prefix(DATA_FOLDER));
    let Some(folder) = folders.next() else {
        return Ok(None);
    };
    let folder = PathBuf::from(folder);
    // Relative to where the app happens to be started, it would be another one each time.
    if !folder.is_absolute() || folders.next().is_some() {
        return Err(Error::other(format!(
            "{DATA_FOLDER} needs the full path of one folder."
        )));
    }
    Ok(Some(folder))
}

/// Where the browser reaches a trial, such as a test's: `--browser-port=<number>`.
const BROWSER_PORT: &str = "--browser-port=";

/// The port a trial was told to use. Without one no browser reaches it, as it would take the
/// downloads that are meant for the app itself.
pub fn trial_port(arguments: &[String]) -> Result<Option<u16>, Error> {
    let mut ports = arguments
        .iter()
        .filter_map(|argument| argument.strip_prefix(BROWSER_PORT));
    let Some(port) = ports.next() else {
        return Ok(None);
    };
    let is_trial = arguments
        .iter()
        .any(|argument| argument.starts_with(DATA_FOLDER));
    match port.parse() {
        Ok(port) if port > 0 && is_trial && ports.next().is_none() => Ok(Some(port)),
        _ => Err(Error::other(format!(
            "{BROWSER_PORT} needs one number from 1 to 65535, and {DATA_FOLDER} beside it."
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trial_needs_the_full_path_of_one_folder() {
        let of = |arguments: &[&str]| {
            let arguments: Vec<_> = arguments.iter().map(|&a| a.to_owned()).collect();
            trial_folder(&arguments)
        };
        assert_eq!(of(&["multistreams://x", "--started-by-windows"]), Ok(None));
        let folder = PathBuf::from(r"C:\Tri al");
        assert_eq!(of(&["--data-folder=C:\\Tri al"]), Ok(Some(folder)));
        // The user's own data must not be opened because of a slip.
        for wrong in ["--data-folder=", "--data-folder=trial", r"--data-folder=\x"] {
            assert!(of(&[wrong]).is_err(), "{wrong}");
        }
        assert!(of(&["--data-folder=C:\\a", "--data-folder=C:\\b"]).is_err());
    }

    #[test]
    fn only_a_trial_is_told_where_the_browser_reaches_it() {
        let of = |arguments: &[&str]| {
            let arguments: Vec<_> = arguments.iter().map(|&a| a.to_owned()).collect();
            trial_port(&arguments)
        };
        let folder = r"--data-folder=C:\trial";
        assert_eq!(of(&[folder]), Ok(None));
        assert_eq!(of(&[folder, "--browser-port=5000"]), Ok(Some(5000)));
        assert!(of(&["--browser-port=5000"]).is_err());
        for wrong in ["", "0", "65536", "-1", "x"] {
            assert!(
                of(&[folder, &format!("--browser-port={wrong}")]).is_err(),
                "{wrong}"
            );
        }
        assert!(of(&[folder, "--browser-port=1", "--browser-port=2"]).is_err());
    }

    #[test]
    fn the_tray_icon_has_a_picture_of_its_size() {
        let icon = tray_icon();
        assert_eq!(icon.len(), ICON_SIDE * ICON_SIDE * 4);
        let white = icon.chunks(4).filter(|pixel| **pixel == [255; 4]).count();
        assert!((100..400).contains(&white), "{white}");
        assert_eq!(icon[3], 0, "its corner is clear");
    }

    #[test]
    fn events_come_out_in_order_and_wake_who_waits() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::task::{Context, Wake};
        struct Count(AtomicU32);
        impl Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let mailbox = Mailbox::default();
        let woken = Arc::new(Count(AtomicU32::new(0)));
        let waker = Waker::from(woken.clone());
        let mut cx = Context::from_waker(&waker);
        let mut next = Box::pin(mailbox.take());
        assert!(next.as_mut().poll(&mut cx).is_pending());
        let from_elsewhere = mailbox.listener();
        std::thread::spawn(move || {
            from_elsewhere(ShellEvent::TrayOpen);
            from_elsewhere(ShellEvent::TrayQuit);
        })
        .join()
        .unwrap();
        assert_eq!(woken.0.load(Ordering::SeqCst), 1);
        let took = |poll| match poll {
            Poll::Ready(event) => event,
            Poll::Pending => panic!("nothing came"),
        };
        assert_eq!(took(next.as_mut().poll(&mut cx)), ShellEvent::TrayOpen);
        let mut next = Box::pin(mailbox.take());
        assert_eq!(took(next.as_mut().poll(&mut cx)), ShellEvent::TrayQuit);
    }
}
