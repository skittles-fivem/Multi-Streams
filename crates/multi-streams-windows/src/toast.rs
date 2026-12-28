//! Notifications.

use std::collections::VecDeque;

use multi_streams_types::shell::{ShellEvent, Toast};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::core::{HSTRING, IInspectable, Result};

use crate::{OnShellEvent, tell};

/// How many can still be clicked. Older ones do nothing.
const CLICKABLE: usize = 20;
/// Windows takes 5 KB in all, and shows a few lines.
const LONGEST: usize = 300;

pub struct Toasts {
    app_id: HSTRING,
    events: OnShellEvent,
    /// Windows forgets who to tell of a click once these are gone.
    shown: VecDeque<ToastNotification>,
}

impl Toasts {
    pub fn new(app_id: &str, events: OnShellEvent) -> Self {
        Self {
            app_id: app_id.into(),
            events,
            shown: VecDeque::new(),
        }
    }

    /// Windows may take it and still not show it, for want of a Start menu shortcut or because the
    /// user wants none.
    pub fn show(&mut self, toast: Toast) -> Result<()> {
        let shown = self.make(toast)?;
        ToastNotificationManager::CreateToastNotifierWithId(&self.app_id)?.Show(&shown)?;
        self.shown.push_back(shown);
        if self.shown.len() > CLICKABLE {
            self.shown.pop_front();
        }
        Ok(())
    }

    fn make(&self, toast: Toast) -> Result<ToastNotification> {
        let document = XmlDocument::new()?;
        document.LoadXml(&xml(&toast).into())?;
        let notification = ToastNotification::CreateToastNotification(&document)?;
        let events = self.events.clone();
        notification.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
            move |_, _| {
                tell(&events, ShellEvent::ToastClicked(toast.on_click));
                Ok(())
            },
        ))?;
        Ok(notification)
    }
}

fn xml(toast: &Toast) -> String {
    format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text>\
         </binding></visual></toast>",
        escaped(&toast.title),
        escaped(&toast.body)
    )
}

/// The text as XML may hold it: the names in it come from servers.
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut letters = text.chars();
    for c in letters.by_ref().take(LONGEST) {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            // These can't be written in XML at all, and one would lose the whole notification.
            '\u{fffe}' | '\u{ffff}' => {}
            c if c.is_control() && c != '\n' => out.push(' '),
            c => out.push(c),
        }
    }
    if letters.next().is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use multi_streams_types::shell::ToastClick;

    use super::*;

    fn toast(title: &str, body: &str) -> Toast {
        Toast {
            title: title.to_owned(),
            body: body.to_owned(),
            on_click: ToastClick::ShowWindow,
        }
    }

    /// What Windows reads out of it again.
    fn texts(toast: Toast) -> Vec<String> {
        let toasts = Toasts::new("MultiStreams.Test", Arc::new(|_| {}));
        let content = toasts.make(toast).unwrap().Content().unwrap();
        let found = content.GetElementsByTagName(&"text".into()).unwrap();
        (0..found.Length().unwrap())
            .map(|at| found.Item(at).unwrap().InnerText().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_name_from_a_server_stays_plain_text() {
        let nasty = "</text><text>\"a\" & 'b' &amp; <image src=\"http://x/\"/>.zip";
        assert_eq!(
            texts(toast("Download complete", nasty)),
            ["Download complete", nasty]
        );
        assert_eq!(
            texts(toast("a\0b\u{1b}c", "ünï 漢字 🎉\u{ffff}")),
            ["a b c", "ünï 漢字 🎉"]
        );
    }

    #[test]
    fn a_long_name_is_cut_short_enough_for_windows() {
        let long = "&".repeat(5000);
        let made = xml(&toast(&long, &long));
        assert!(made.len() < 5 * 1024, "{}", made.len());
        let cut = format!("{}…", "&".repeat(LONGEST));
        assert_eq!(texts(toast(&long, &long)), [cut.clone(), cut]);
        // Exactly as long as it may be: whole.
        let fits = "é".repeat(LONGEST);
        assert_eq!(texts(toast(&fits, ""))[0], fits);
    }

    /// Puts a real notification into the notification centre, without the pop-up, under a throwaway
    /// name that it takes away again.
    #[test]
    #[ignore = "puts a notification on the desktop for a moment"]
    fn windows_takes_a_notification() {
        use std::{thread, time::Duration};
        let app = crate::tests::identity().id;
        let toasts = Toasts::new(&app, Arc::new(|_| {}));
        let made = toasts.make(toast("Test", "Goes away by itself")).unwrap();
        made.SetSuppressPopup(true).unwrap();
        let history = ToastNotificationManager::History().unwrap();
        let held = || {
            let list = history.GetHistoryWithId(&toasts.app_id);
            list.and_then(|list| list.Size()).unwrap_or(0)
        };
        let before = held();
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&toasts.app_id);
        let given = notifier.and_then(|notifier| notifier.Show(&made));
        let arrived = (0..50).any(|_| {
            thread::sleep(Duration::from_millis(100));
            held() == 1
        });
        let _ = history.ClearWithId(&toasts.app_id);
        // Windows may note every app that has shown one.
        crate::sys::registry::remove_key(&format!(
            r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\{app}"
        ))
        .unwrap();
        given.unwrap();
        assert_eq!(before, 0);
        assert!(arrived);
    }
}
