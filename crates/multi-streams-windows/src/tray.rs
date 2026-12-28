//! The icon in the notification area.

use std::sync::{Mutex, PoisonError};

use multi_streams_types::error::Error;
use multi_streams_types::shell::ShellEvent;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::{AppIdentity, OnShellEvent, tell};

const OPEN: &str = "multi-streams-tray-open";
const QUIT: &str = "multi-streams-tray-quit";

/// Who hears of clicks. The library takes one listener for the whole process, and takes that for
/// good, so it gets one that looks here.
static LISTENER: Mutex<Option<OnShellEvent>> = Mutex::new(None);

fn clicked(event: ShellEvent) {
    // Let go of the lock first: a listener may take the tray away.
    let listener = listener().clone();
    if let Some(events) = listener {
        tell(&events, event);
    }
}

fn listener() -> std::sync::MutexGuard<'static, Option<OnShellEvent>> {
    LISTENER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Shown for as long as it is held. It lives on the thread that made it, which has to be the
/// window's: Windows sends its clicks to that thread's message loop.
///
/// One at a time: a second one can't be made while the first is there.
pub struct Tray {
    #[cfg_attr(not(test), expect(dead_code, reason = "held for its end"))]
    icon: TrayIcon,
    /// Keeps it on its thread.
    _here: std::marker::PhantomData<*const ()>,
}

impl Tray {
    /// Clicks come as [`TrayOpen`](multi_streams_types::shell::ShellEvent::TrayOpen) and
    /// [`TrayQuit`](multi_streams_types::shell::ShellEvent::TrayQuit). `icon` is `side` by `side` pixels of
    /// red, green, blue and alpha.
    ///
    /// If Explorer isn't there, the icon shows up as soon as it is.
    pub fn show(
        identity: &AppIdentity,
        icon: Vec<u8>,
        side: u32,
        events: OnShellEvent,
    ) -> Result<Self, Error> {
        identity.check()?;
        let failed = |why: &dyn std::fmt::Display| Error::other(format!("No tray icon: {why}"));
        // Counted here as well, as the library multiplies the sides without a look at the result.
        let pixels = usize::try_from(u64::from(side).pow(2)).ok();
        if side == 0 || pixels.and_then(|n| n.checked_mul(4)) != Some(icon.len()) {
            return Err(failed(&"the picture has another size"));
        }
        let icon = Icon::from_rgba(icon, side, side).map_err(|e| failed(&e))?;

        let name = &identity.name;
        let menu = Menu::new();
        menu.append_items(&[
            &MenuItem::with_id(OPEN, format!("Open {name}"), true, None),
            &PredefinedMenuItem::separator(),
            &MenuItem::with_id(QUIT, format!("Quit {name}"), true, None),
        ])
        .map_err(|e| failed(&e))?;

        {
            let mut listener = listener();
            if listener.is_some() {
                return Err(failed(&"there is one already"));
            }
            *listener = Some(events);
        }
        TrayIconEvent::set_event_handler(Some(on_icon));
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(on_menu)));
        let icon = TrayIconBuilder::new()
            .with_tooltip(name)
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .inspect_err(|_| *self::listener() = None)
            .map_err(|e| failed(&e))?;
        Ok(Self {
            icon,
            _here: std::marker::PhantomData,
        })
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        *listener() = None;
    }
}

/// A double-click has two of these, and opening twice is as good as once.
fn on_icon(event: TrayIconEvent) {
    if let TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: MouseButtonState::Up,
        ..
    } = event
    {
        clicked(ShellEvent::TrayOpen);
    }
}

fn on_menu(event: MenuEvent) {
    let MenuId(id) = &event.id;
    match id.as_str() {
        OPEN => clicked(ShellEvent::TrayOpen),
        QUIT => clicked(ShellEvent::TrayQuit),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WM_COMMAND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONUP, WM_RBUTTONDOWN,
    };

    use super::*;
    use crate::sys::notices::{send, send_with};
    use crate::tests::identity;

    /// What the library has Windows send it for the mouse.
    const FROM_ICON: u32 = 6002;

    /// Shows a real icon for a moment. All in one test, as there is one tray for the process.
    #[test]
    fn clicks_on_the_icon_and_its_menu_arrive() {
        let (sender, events) = mpsc::channel();
        let sender = Mutex::new(sender);
        let on_event: OnShellEvent = Arc::new(move |event| {
            sender.lock().unwrap().send(event).unwrap();
        });
        let picture = |side: usize| [0x20, 0x80, 0xff, 0xff].repeat(side * side);
        let show = |picture, side| Tray::show(&identity(), picture, side, on_event.clone());
        // Pictures of another size than they say, and none at all.
        assert!(show(picture(16), 15).is_err());
        assert!(show(picture(1), 0x8000_0001).is_err());
        assert!(show(Vec::new(), 0).is_err());

        for _ in 0..2 {
            let tray = show(picture(16), 16).unwrap();
            assert!(show(picture(16), 16).is_err(), "one at a time");
            let window = tray.icon.window_handle() as isize;
            if tray.icon.rect().is_none() {
                eprintln!("SKIPPED: clicks on the icon, as there is no taskbar");
            } else {
                for button in [WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONDOWN, WM_MBUTTONUP] {
                    send_with(window, FROM_ICON, 0, button as isize);
                }
                assert_eq!(events.try_recv(), Ok(ShellEvent::TrayOpen));
            }
            assert!(events.try_recv().is_err());

            // The menu numbers its lines itself: try them all.
            let mut heard = Vec::new();
            for id in 1000..1100 {
                send(window, WM_COMMAND, id);
                heard.extend(events.try_iter());
            }
            assert_eq!(heard, [ShellEvent::TrayOpen, ShellEvent::TrayQuit]);
            drop(tray);
        }
        // Gone, and nobody listens any more.
        clicked(ShellEvent::TrayOpen);
        assert!(events.try_recv().is_err());
    }
}
