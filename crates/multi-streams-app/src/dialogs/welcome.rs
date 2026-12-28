//! What a new user should know, once.

use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, FontWeight, WeakEntity, Window, px};
use multi_streams_types::engine::Command;
use multi_streams_types::settings::SettingsPatch;

use super::{Form, found, open_form};
use crate::desk::Desk;
use crate::ui::{column, failure, look, row, said, soft_said};
use crate::window::Shell;

const POINTS: [(&str, &str); 4] = [
    (
        "All your networks at once",
        "Wi-Fi, Ethernet and your phone each fetch their share of the same file.",
    ),
    (
        "It carries on",
        "Pause, unplug a cable or restart the PC: a download goes on from where it was.",
    ),
    (
        "You choose the streams",
        "Leave them on Auto, or pick from 4 to 128 for each network while it runs.",
    ),
    (
        "It keeps to itself",
        "No accounts, and no reports about what you do are sent anywhere.",
    ),
];

struct Welcome {
    desk: Entity<Desk>,
    shell: WeakEntity<Shell>,
    busy: bool,
    error: Option<String>,
}

impl Shell {
    pub(crate) fn open_welcome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.is_welcoming = true;
        let shell = cx.entity().downgrade();
        let form = cx.new(|_| Welcome {
            desk: self.desk.clone(),
            shell,
            busy: false,
            error: None,
        });
        open_form("Welcome to Multi Streams", 500., form, window, cx);
    }
}

impl Form for Welcome {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
        self.error = None;
        cx.notify();
        let patch = SettingsPatch {
            welcome_done: Some(true),
            ..SettingsPatch::default()
        };
        let command = Command::UpdateSettings(Box::new(patch));
        let answer = self.desk.read(cx).parts().engine.send(command);
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                if answer.is_err() {
                    this.error = Some("Couldn’t save your choice. Try again.".into());
                    cx.notify();
                    return;
                }
                this.close(window, cx);
                let _ = this
                    .shell
                    .update(cx, |shell, cx| shell.welcomed(window, cx));
            });
        })
        .detach();
    }

    fn may_close(&self) -> bool {
        false
    }
}

impl Render for Welcome {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let start = Button::new("start")
            .label("Start downloading")
            .primary()
            .loading(self.busy)
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)));
        column()
            .gap(px(12.))
            .text_size(look.text)
            .children(POINTS.map(|(title, text)| {
                column()
                    .child(said(title).font_weight(FontWeight::SEMIBOLD))
                    .child(said(text).text_color(look.main.soft))
            }))
            .child(soft_said(
                "Multi Streams is free under the MIT licence. Parts of it are based on work by Anmol \
                 Kapil. It does not update itself.",
                &look,
            ))
            .children(
                self.error
                    .as_ref()
                    .map(|error| failure("welcome-error", error, &look)),
            )
            .child(row().justify_end().child(found("start", start)))
    }
}
