//! Gives a download a new link to the same file.

use gpui_kit::base::ElementExt as _;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, Subscription, Window, div, px};
use multi_streams_types::engine::{Command, LinkRequest};
use multi_streams_types::format::format_bytes;
use multi_streams_types::ids::DownloadId;

use super::{Form, found, labelled, open_form};
use crate::desk::{Desk, web_link};
use crate::item::plain;
use crate::ui::{column, failure, look, remember, row, said};
use crate::window::Shell;

struct FixLink {
    desk: Entity<Desk>,
    id: DownloadId,
    forced: bool,
    text: String,
    link: Entity<InputState>,
    busy: bool,
    error: Option<String>,
    _watch: Subscription,
}

impl Shell {
    pub(crate) fn open_fix_link(
        &mut self,
        id: DownloadId,
        forced: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let desk = self.desk.read(cx);
        let Some(item) = desk.find(id) else { return };
        let size = match item.wanted_bytes() {
            0 => "size unknown".to_owned(),
            bytes => format_bytes(bytes as f64),
        };
        let name = item.name();
        let browser = item
            .http()
            .and_then(|http| http.from_browser.as_deref())
            .map(plain);
        let mut text = if forced {
            format!(
                "Paste a new link for {name} ({size}). This skips comparing the new link’s bytes \
                 with those on the disk, and resumes. Only use it if you are sure the link leads \
                 to the exact same file."
            )
        } else {
            format!(
                "Paste a new link to the same file: {name} ({size}). Multi Streams resumes from where the \
                 download stopped."
            )
        };
        if let Some(browser) = browser.filter(|_| !forced) {
            text.push_str(&format!(
                " Or download it again in {browser} and choose Resume it."
            ));
        }
        let link = cx.new(|cx| InputState::new(window, cx).placeholder("https://…"));
        let form = cx.new(|cx| FixLink {
            desk: self.desk.clone(),
            id,
            forced,
            text,
            busy: false,
            error: None,
            _watch: cx.subscribe(&link, |this: &mut FixLink, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.error = None;
                    cx.notify();
                }
            }),
            link: link.clone(),
        });
        let title = if forced {
            "Refresh link (forced)"
        } else {
            "Paste a new link"
        };
        open_form(title, 480., form, window, cx);
        link.update(cx, |link, cx| link.focus(window, cx));
    }
}

impl Form for FixLink {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let typed = self.link.read(cx).value();
        let Some(link) = web_link(&typed) else {
            if !typed.trim().is_empty() {
                self.error = Some("Paste a link that starts with https:// or http://.".into());
                cx.notify();
            }
            return;
        };
        let command = Command::Relink {
            id: self.id,
            link: LinkRequest {
                url: link.to_owned(),
                browser: None,
            },
            force: self.forced,
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        let answer = self.desk.read(cx).parts().engine.send(command);
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match answer {
                    Ok(_) => this.close(window, cx),
                    Err(error) => this.error = Some(plain(error.user_text())),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn may_close(&self) -> bool {
        !self.busy
    }
}

impl Render for FixLink {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let ready = web_link(&self.link.read(cx).value()).is_some();
        let word = match (self.busy, self.forced) {
            (true, _) => "Checking",
            (_, true) => "Resume download",
            _ => "Continue download",
        };
        let cancel = Button::new("cancel")
            .label("Cancel")
            .outline()
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let go = Button::new("relink")
            .label(word)
            .primary()
            .loading(self.busy)
            .disabled(self.busy || !ready)
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)));
        let field = Input::new(&self.link)
            .aria_label("New link")
            .disabled(self.busy);
        column()
            .gap(px(12.))
            .text_size(look.text)
            .child(said(self.text.clone()))
            .child(labelled(
                "New link",
                div().child(field).on_prepaint(remember("new-link")),
                &look,
            ))
            .children(
                self.error
                    .as_ref()
                    .map(|error| failure("link-error", error, &look)),
            )
            .child(
                row()
                    .justify_end()
                    .gap(px(8.))
                    .child(found("cancel", cancel))
                    .child(found("relink", go)),
            )
    }
}
