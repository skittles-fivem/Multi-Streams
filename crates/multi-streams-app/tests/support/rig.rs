//! A window over a fake engine, and hands to work it with.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Bounds, Entity, KeyUpEvent, Keystroke,
    Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput,
    Point, Window,
};
use multi_streams_app::app::open_window;
use multi_streams_app::desk::{Desk, Parts, Registration};
use multi_streams_app::look::{Contrast, Design, Look};
use multi_streams_app::ui::Places;
use multi_streams_app::window::{Shell, TITLE};
use multi_streams_types::engine::{Command, EngineHandle, Snapshot};
use multi_streams_types::fakes::{FakeShell, ManualClock};
use multi_streams_types::schedule::TimeStyle;

use super::access::{Node, nodes};
use super::engine::Engine;
use super::scene;
use super::win::{Hwnd, Picture, own_window};

pub type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Beyond any desktop: Windows still draws the window there, and nobody sees it.
const OFF_SCREEN: i32 = -20_000;

/// How long after the last key a link is looked at, here.
pub const PROBE_AFTER: Duration = Duration::from_millis(120);

pub struct Rig {
    pub window: AnyWindowHandle,
    pub shell: Entity<Shell>,
    pub desk: Entity<Desk>,
    pub engine: Engine,
    pub desktop: Arc<FakeShell>,
    pub hwnd: Hwnd,
    pub cx: AsyncApp,
}

impl Rig {
    pub async fn open(state: Snapshot, size: (i32, i32), cx: &mut AsyncApp) -> Outcome<Self> {
        Self::open_with(state, size, None, cx).await
    }

    pub async fn open_with(
        state: Snapshot,
        size: (i32, i32),
        registration: Option<Arc<dyn Registration>>,
        cx: &mut AsyncApp,
    ) -> Outcome<Self> {
        Self::open_in(state, size, registration, || None, cx).await
    }

    pub async fn open_in(
        state: Snapshot,
        size: (i32, i32),
        registration: Option<Arc<dyn Registration>>,
        contrast: fn() -> Option<Contrast>,
        cx: &mut AsyncApp,
    ) -> Outcome<Self> {
        let engine = Engine::new(state);
        let handle = EngineHandle::new(engine.clone());
        Self::put_up(engine, handle, size, registration, contrast, cx).await
    }

    /// Over the real engine. The fake one is there too, but nobody talks to it.
    pub async fn open_over(engine: EngineHandle, cx: &mut AsyncApp) -> Outcome<Self> {
        let unused = Engine::new(scene::snapshot());
        Self::put_up(unused, engine, (1280, 840), None, || None, cx).await
    }

    async fn put_up(
        engine: Engine,
        handle: EngineHandle,
        size: (i32, i32),
        registration: Option<Arc<dyn Registration>>,
        contrast: fn() -> Option<Contrast>,
        cx: &mut AsyncApp,
    ) -> Outcome<Self> {
        let desktop = Arc::new(FakeShell::default());
        let parts = Parts {
            engine: handle,
            shell: desktop.clone(),
            clock: Arc::new(ManualClock::at(scene::NOW)),
            zone: Arc::new(|_| 0),
            style: TimeStyle::International,
            downloads_folder: r"C:\Users\Someone\Downloads".into(),
            home: r"C:\Users\Someone".into(),
            registration,
            extension_folder: r"C:\no such folder".into(),
            contrast,
            version: "0.0.0-test".into(),
            probe_after: PROBE_AFTER,
            copied: |_| None,
        };
        let opening = cx.update(|cx| {
            cx.set_global(Places::default());
            Look::new(Design::Harbour, false).install(cx);
            let desk = cx.new(|cx| Desk::new(parts, cx));
            (
                desk.clone(),
                open_window(&desk, false, cx, |_| {}, |_| true),
            )
        });
        let (window, shell) = opening.1.await?;
        let hwnd = own_window(TITLE).ok_or("the window has no handle")?;
        let rig = Self {
            window,
            shell,
            desk: opening.0,
            engine,
            desktop,
            hwnd,
            cx: cx.clone(),
        };
        rig.resize(size);
        rig.hwnd.ask_for_accessibility();
        rig.settle().await;
        rig.engine.fake.take_commands();
        Ok(rig)
    }

    /// The room inside the frame, in the window's own pixels.
    pub fn resize(&self, size: (i32, i32)) {
        // Moving can change the scaling, so the size is set after it.
        self.hwnd.place(OFF_SCREEN, 0, None);
        let scale = self.hwnd.dpi() as f32 / 96.;
        let wanted = (
            (size.0 as f32 * scale) as i32,
            (size.1 as f32 * scale) as i32,
        );
        self.hwnd
            .place(OFF_SCREEN, 0, Some(self.hwnd.around(wanted)));
    }

    /// The window as it is drawn. "Show desktop" and the like can put it away meanwhile, so it is
    /// brought back once or twice, still off the screen.
    pub async fn picture(&self) -> Outcome<Picture> {
        for _ in 0..3 {
            if let Ok(picture) = self.hwnd.picture()
                && !picture.is_blank()
            {
                return Ok(picture);
            }
            self.hwnd.show_quietly();
            self.sleep(400).await;
        }
        Ok(self.hwnd.picture()?)
    }

    /// Lets everything that is due happen.
    pub async fn settle(&self) {
        self.sleep(30).await;
    }

    /// Lets time pass, with a frame now and then: a hidden window gets none by itself, and what
    /// is closing goes frame by frame.
    pub async fn wait(&self, ms: u64) {
        let mut cx = self.cx.clone();
        for _ in 0..ms.div_ceil(50) {
            self.sleep(ms.min(50)).await;
            let _ = self.window.update(&mut cx, |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            });
        }
    }

    /// Lets time pass and does nothing.
    pub async fn sleep(&self, ms: u64) {
        let timer = self
            .cx
            .background_executor()
            .timer(Duration::from_millis(ms));
        timer.await;
    }

    pub fn with<T>(&mut self, act: impl FnOnce(&mut Window, &mut App) -> T) -> Outcome<T> {
        Ok(self
            .window
            .update(&mut self.cx, |_, window, cx| act(window, cx))?)
    }

    pub fn desk<T>(&self, read: impl FnOnce(&Desk) -> T) -> T {
        self.desk.read_with(&self.cx, |desk, _| read(desk))
    }

    pub fn wear(&mut self, design: Design, dark: bool) {
        use multi_streams_types::engine::Change;
        use multi_streams_types::state::Theme;
        let mut settings = self.desk(|desk| desk.state().settings.clone());
        settings.settings.theme = Some(if dark { Theme::Dark } else { Theme::Light });
        settings.settings.look = std::num::NonZeroU8::new(design.number());
        self.engine
            .fake
            .change(Change::Settings(Box::new(settings)));
    }

    pub fn tree(&mut self) -> Outcome<Vec<Node>> {
        self.with(nodes)
    }

    pub fn has(&mut self, role: &str, name: &str) -> Outcome<bool> {
        Ok(self.node(role, name)?.is_some())
    }

    pub fn node(&mut self, role: &str, name: &str) -> Outcome<Option<Node>> {
        let mut nodes = self.tree()?.into_iter();
        Ok(nodes.find(|node| node.role == role && node.label.as_deref() == Some(name)))
    }

    /// Whether some part's name has these words in it.
    pub fn says(&mut self, words: &str) -> Outcome<bool> {
        let nodes = self.tree()?;
        Ok(nodes
            .iter()
            .any(|node| node.label.as_deref().unwrap_or_default().contains(words)))
    }

    /// What has the keyboard, by its name.
    pub fn focused(&mut self) -> Outcome<Option<String>> {
        let nodes = self.tree()?;
        let node = nodes.into_iter().find(|node| node.focused);
        Ok(node.and_then(|node| node.label))
    }

    /// Moves, presses and releases at the middle of a named part. GPUI finds what is there.
    pub async fn click(&mut self, name: &str) -> Outcome {
        self.click_with(name, Modifiers::default()).await
    }

    pub async fn click_with(&mut self, name: &str, modifiers: Modifiers) -> Outcome {
        // A dialog slides in, for as long as this PC needs. Nobody clicks at a part that moves.
        let mut before = None;
        for _ in 0..60 {
            let now = self.with(|window, cx| place(name, window, cx))?;
            if now.is_some() && now == before {
                break;
            }
            before = now;
            self.sleep(50).await;
        }
        self.with(|window, cx| click(name, modifiers, window, cx))??;
        self.settle().await;
        Ok(())
    }

    /// "ctrl-n", "shift-tab", "escape".
    pub async fn key(&mut self, name: &'static str) -> Outcome {
        let stroke = Keystroke::parse(name).map_err(|error| error.to_string())?;
        self.with(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            window.dispatch_keystroke(stroke.clone(), cx);
            // A button goes off as the key comes up.
            window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke: stroke }), cx);
        })?;
        self.settle().await;
        Ok(())
    }

    pub async fn type_text(&mut self, text: &str) -> Outcome {
        for letter in text.chars() {
            let stroke = Keystroke {
                key: letter.to_lowercase().collect(),
                key_char: Some(letter.to_string()),
                ..Keystroke::default()
            };
            self.with(|window, cx| {
                window.draw(cx).clear(cx);
                window.dispatch_keystroke(stroke, cx);
            })?;
            // Whatever is due between two letters happens.
            self.sleep(1).await;
        }
        self.settle().await;
        Ok(())
    }

    /// Walks with Tab until this has the keyboard, as somebody without a mouse would.
    pub async fn tab_to(&mut self, name: &str) -> Outcome {
        let mut seen = Vec::new();
        for _ in 0..60 {
            let at = self.focused()?;
            if at.as_deref() == Some(name) {
                return Ok(());
            }
            seen.push(at.unwrap_or_else(|| "nothing".into()));
            self.key("tab").await?;
        }
        Err(format!("Tab never reaches {name:?}, only {seen:?}").into())
    }

    /// Everything on show, for a failure's words.
    pub fn told(&mut self) -> String {
        let mut nodes = self.tree().unwrap_or_default();
        // What a dialog has comes last.
        nodes.reverse();
        let words = nodes.iter().filter_map(|node| {
            let mark = if node.focused { "*" } else { "" };
            Some(format!("{mark}{} {:?}", node.role, node.label.as_ref()?))
        });
        words.collect::<Vec<_>>().join("; ")
    }

    /// Where a named part is drawn now, if it is.
    pub fn place(&mut self, name: &str) -> Outcome<Option<Bounds<Pixels>>> {
        self.with(|window, cx| place(name, window, cx))
    }

    /// Presses and releases the right button at a place.
    pub async fn right_click(&mut self, position: Point<Pixels>) -> Outcome {
        self.with(|window, cx| {
            let (button, modifiers) = (MouseButton::Right, Modifiers::default());
            let down = PlatformInput::MouseDown(MouseDownEvent {
                button,
                position,
                modifiers,
                click_count: 1,
                first_mouse: false,
            });
            window.dispatch_event(down, cx);
            window.draw(cx).clear(cx);
            let up = PlatformInput::MouseUp(MouseUpEvent {
                button,
                position,
                modifiers,
                click_count: 1,
            });
            window.dispatch_event(up, cx);
        })?;
        self.wait(200).await;
        Ok(())
    }

    /// What another program finds in the window through Windows, as kind and name.
    pub async fn seen_from_outside(&self) -> Outcome<Vec<(String, String)>> {
        let mut child = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(include_str!("outside.ps1"))
            .env("MULTI_STREAMS_TEST_WINDOW", self.hwnd.number().to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let mut output = child.stdout.take().ok_or("no output")?;
        let reader = std::thread::spawn(move || {
            let mut text = Vec::new();
            std::io::Read::read_to_end(&mut output, &mut text).map(|_| text)
        });
        // The window answers it meanwhile, on this thread.
        for _ in 0..1_200 {
            if child.try_wait()?.is_some() {
                break;
            }
            self.wait(50).await;
        }
        let _ = child.kill();
        let status = child.wait()?;
        let text = reader.join().map_err(|_| "reading failed")??;
        if !status.success() {
            return Err(format!("the look from outside failed: {status}").into());
        }
        let text = String::from_utf8_lossy(&text).into_owned();
        let parts = text.lines().filter_map(|line| line.split_once('\t'));
        Ok(parts
            .map(|(kind, name)| {
                let kind = kind.trim_start_matches('\u{feff}');
                (kind.replace("ControlType.", ""), name.to_owned())
            })
            .collect())
    }

    /// The items of the menu that is open.
    pub fn menu(&mut self) -> Outcome<Vec<String>> {
        let nodes = self.tree()?.into_iter();
        let items = nodes.filter(|node| node.role.contains("MenuItem"));
        Ok(items.filter_map(|node| node.label).collect())
    }

    /// What was asked of the engine since the last time, without its own small questions.
    pub fn commands(&self) -> Vec<Command> {
        let mut commands = self.engine.fake.take_commands();
        commands
            .retain(|command| !matches!(command, Command::FreeSpace(_) | Command::RefreshHistory));
        commands
    }

    pub fn close(mut self) -> Outcome {
        self.with(|window, _| window.remove_window())
    }
}

/// Where a named part is drawn now.
fn place(name: &str, window: &mut Window, cx: &mut App) -> Option<Bounds<Pixels>> {
    cx.global_mut::<Places>().0.clear();
    window.refresh();
    window.draw(cx).clear(cx);
    cx.global::<Places>().0.get(name).copied()
}

fn click(
    name: &str,
    modifiers: Modifiers,
    window: &mut Window,
    cx: &mut App,
) -> Result<(), String> {
    let place = place(name, window, cx).ok_or_else(|| {
        let mut names: Vec<_> = cx.global::<Places>().0.keys().cloned().collect();
        names.sort();
        format!("{name:?} is not on screen, only {names:?}")
    })?;
    let size = window.viewport_size();
    let position = place.center();
    if position.x >= size.width || position.y >= size.height {
        return Err(format!("{name:?} is beyond the edge: {position:?}"));
    }
    let hover = PlatformInput::MouseMove(MouseMoveEvent {
        position,
        pressed_button: None,
        modifiers,
    });
    window.dispatch_event(hover, cx);
    window.draw(cx).clear(cx);
    let down = PlatformInput::MouseDown(MouseDownEvent {
        button: MouseButton::Left,
        position,
        modifiers,
        click_count: 1,
        first_mouse: false,
    });
    window.dispatch_event(down, cx);
    window.draw(cx).clear(cx);
    let up = PlatformInput::MouseUp(MouseUpEvent {
        button: MouseButton::Left,
        position,
        modifiers,
        click_count: 1,
    });
    window.dispatch_event(up, cx);
    Ok(())
}
