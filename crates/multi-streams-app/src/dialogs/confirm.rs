//! Asks before anything is taken away, and asks again about what couldn't be.

use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, FocusHandle, Window, px};
use multi_streams_types::engine::Command;
use multi_streams_types::ids::DownloadId;

use super::{Form, found, open_form};
use crate::desk::{Confirm, Desk, Removal};
use crate::item::plain;
use crate::ui::{column, failure, look, row, said};
use crate::window::Shell;

struct Sure {
    desk: Entity<Desk>,
    ask: Confirm,
    busy: bool,
    error: Option<String>,
    keep: FocusHandle,
}

impl Shell {
    pub(crate) fn open_confirm(
        &mut self,
        ask: Confirm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = title(ask.removal, ask.ids.len());
        let keep = cx.focus_handle();
        let form = cx.new(|_| Sure {
            desk: self.desk.clone(),
            ask,
            busy: false,
            error: None,
            keep: keep.clone(),
        });
        open_form(title, 440., form, window, cx);
        // Enter right away changes nothing.
        window.focus(&keep, cx);
    }
}

fn title(removal: Removal, count: usize) -> String {
    match (removal, count) {
        (Removal::Cancel, 1) => "Cancel download?".into(),
        (Removal::Cancel, count) => format!("Cancel {count} downloads?"),
        (Removal::Recycle, 1) => "Delete file?".into(),
        (Removal::Recycle, count) => format!("Delete {count} files?"),
        (Removal::Remove, 1) => "Remove from list?".into(),
        (Removal::Remove, count) => format!("Remove {count} from list?"),
        (Removal::ClearHistory, _) => "Clear finished list?".into(),
    }
}

fn text(ask: &Confirm) -> &'static str {
    let count = ask.ids.len();
    match ask.removal {
        Removal::Remove | Removal::ClearHistory if ask.uploads == count && count > 0 => {
            "Only the entry goes. No file is deleted, neither on this PC nor on the server."
        }
        Removal::Remove | Removal::ClearHistory if ask.uploads > 0 && ask.failed == 0 => {
            "Only the entries go. No file is deleted, neither on this PC nor on the server."
        }
        Removal::Cancel => "The part already downloaded will be deleted.",
        Removal::Recycle if count == 1 => "The file will be moved to the Recycle Bin.",
        Removal::Recycle => "The files will be moved to the Recycle Bin.",
        _ if ask.failed == count && count > 0 => "The part already downloaded will be deleted.",
        _ if ask.failed > 0 => {
            "Finished files stay on your computer. Failed downloads lose the part they already \
             downloaded."
        }
        _ if count == 1 => "The downloaded file stays on your computer.",
        _ => "The downloaded files stay on your computer.",
    }
}

/// What stays on a server, hidden there and maybe large.
fn left_text(ask: &Confirm) -> Option<String> {
    if ask.removal == Removal::ClearHistory {
        return None;
    }
    let first = ask.left_there.first()?;
    let more = ask.left_there.len() - 1;
    let more = match more {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    Some(format!(
        "Unfinished on the server, where it stays: {first}{more}. To delete it there, cancel here \
         and choose “Stop upload”."
    ))
}

fn button_words(ask: &Confirm) -> (&'static str, &'static str) {
    match (ask.removal, ask.ids.len()) {
        (Removal::Cancel, 1) => ("Keep", "Cancel download"),
        (Removal::Cancel, _) => ("Keep", "Cancel downloads"),
        (Removal::Recycle, 1) => ("Cancel", "Delete file"),
        (Removal::Recycle, _) => ("Cancel", "Delete files"),
        (Removal::Remove, _) => ("Cancel", "Remove"),
        (Removal::ClearHistory, _) => ("Cancel", "Clear list"),
    }
}

impl Form for Sure {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Enter belongs to the button that has the keyboard, and that one handles it itself.
        let _ = (window, cx);
    }

    fn may_close(&self) -> bool {
        !self.busy
    }
}

impl Sure {
    fn go(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
        self.error = None;
        cx.notify();
        let engine = self.desk.read(cx).parts().engine.clone();
        let (removal, ids) = (self.ask.removal, self.ask.ids.clone());
        cx.spawn_in(window, async move |this, cx| {
            // One after the other: one that fails doesn't stop the rest.
            let mut left: Vec<DownloadId> = Vec::new();
            let mut error = None;
            if removal == Removal::ClearHistory {
                error = engine.send(Command::ClearHistory).await.err();
            } else {
                for id in &ids {
                    let command = match removal {
                        Removal::Cancel => Command::Cancel(*id),
                        _ => Command::Remove {
                            id: *id,
                            recycle: removal == Removal::Recycle,
                        },
                    };
                    if let Err(new) = engine.send(command).await {
                        left.push(*id);
                        error = error.or(Some(new));
                    }
                }
            }
            // The window may have closed meanwhile; what was asked for is done all the same.
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                let Some(error) = error else {
                    this.desk.update(cx, |desk, cx| desk.clear_ticks(cx));
                    this.close(window, cx);
                    return;
                };
                let error = plain(error.user_text());
                this.error = Some(if removal == Removal::ClearHistory {
                    error
                } else {
                    format!(
                        "{} of {} couldn’t be removed: {error}",
                        left.len(),
                        ids.len()
                    )
                });
                if !left.is_empty() {
                    this.ask = this.desk.read(cx).what_goes(removal, left);
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for Sure {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let (keep, go) = button_words(&self.ask);
        let danger = self.ask.removal != Removal::Remove || self.ask.failed > 0;
        let danger = danger && self.ask.removal != Removal::ClearHistory;
        let keep = Button::new("keep")
            .label(keep)
            .outline()
            .disabled(self.busy)
            .track_focus(&self.keep)
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let go = Button::new("go")
            .label(go)
            .loading(self.busy)
            .disabled(self.busy)
            .map(|this| {
                if danger {
                    this.danger()
                } else {
                    this.primary()
                }
            })
            .on_click(cx.listener(|this, _, window, cx| this.go(window, cx)));
        column()
            .gap(px(10.))
            .text_size(look.text)
            .child(said(text(&self.ask)))
            .children(left_text(&self.ask).map(said))
            .children(
                self.error
                    .as_ref()
                    .map(|error| failure("removal-error", error, &look)),
            )
            .child(
                row()
                    .justify_end()
                    .gap(px(8.))
                    .pt(px(6.))
                    .child(found("keep", keep))
                    .child(found("go", go)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_lost_is_said() {
        let ask = |removal, count: u8, failed| Confirm {
            left_there: Vec::new(),
            removal,
            ids: (1..=count)
                .map(|n| DownloadId::from_random_bytes([n; 16]))
                .collect(),
            failed,
            uploads: 0,
        };
        let lost = "The part already downloaded will be deleted.";
        assert_eq!(text(&ask(Removal::Cancel, 1, 0)), lost);
        assert_eq!(text(&ask(Removal::Remove, 2, 2)), lost);
        assert!(text(&ask(Removal::Remove, 2, 1)).contains("Failed downloads lose"));
        assert!(text(&ask(Removal::Remove, 2, 0)).contains("files stay"));
        assert!(text(&ask(Removal::Recycle, 1, 0)).contains("Recycle Bin"));
        let mut uploads = ask(Removal::Remove, 2, 0);
        uploads.uploads = 2;
        assert!(text(&uploads).contains("neither on this PC nor on the server"));
        uploads.uploads = 1;
        uploads.failed = 1;
        assert!(text(&uploads).contains("Failed downloads lose"));
        assert_eq!(title(Removal::Recycle, 3), "Delete 3 files?");
        assert_eq!(button_words(&ask(Removal::Cancel, 1, 0)).0, "Keep");
    }
}
