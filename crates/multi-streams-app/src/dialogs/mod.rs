//! The dialogs. Each has its own state, kept out of the window's, and sends its own commands.

mod confirm;
mod edit_network;
mod fix_link;
pub mod new_download;
pub mod new_upload;
mod question;
mod remote_folder;
mod server_fields;
mod servers;
pub mod settings;
mod upload_dialogs;
mod welcome;

use gpui_kit::base::ElementExt as _;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Div, Pixels, Render, SharedString, Window, div, px};

use crate::ui::{column, look, remember, row};
use crate::window::Shell;

/// What every dialog of ours can do.
trait Form: Render + Sized {
    /// Enter in a field, or the main button.
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>);

    /// Whether Esc and the close button work now.
    fn may_close(&self) -> bool {
        true
    }

    /// Esc or the close button. Whether the dialog closes by it.
    fn escaped(&mut self, _: &mut Window, _: &mut Context<Self>) -> bool {
        self.may_close()
    }

    /// After Esc and the close button. [`Form::close`] is for everything else.
    fn closed(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    /// Closes the dialog from within; the dialog itself tells nobody then.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.closed(window, cx);
        window.close_dialog(cx);
    }
}

fn open_form<F: Form>(
    title: impl Into<SharedString>,
    width: f32,
    form: gpui_kit::Entity<F>,
    window: &mut Window,
    cx: &mut App,
) {
    let title = title.into();
    window.open_dialog(cx, move |dialog, _, cx| {
        let (ok, cancel, close) = (form.clone(), form.clone(), form.clone());
        let may_close = form.read(cx).may_close();
        dialog
            .title(title.clone())
            .w(px(width))
            .overlay_closable(false)
            .keyboard(may_close)
            .close_button(may_close)
            .on_ok(move |_, window, cx| {
                ok.update(cx, |form, cx| form.submit(window, cx));
                // The form closes itself, once the engine has answered.
                false
            })
            .on_cancel(move |_, window, cx| cancel.update(cx, |form, cx| form.escaped(window, cx)))
            .on_close(move |_, window, cx| close.update(cx, |form, cx| form.closed(window, cx)))
            .child(form.clone())
    });
}

/// How high the scrolling part of a form may be: `most`, or less where the window has no room for the
/// form's title and buttons around it, and for `extras` messages below it.
fn room_for_parts(most: f32, extras: usize, window: &Window) -> Pixels {
    let around = 190. + 56. * extras as f32;
    let left = window.viewport_size().height.as_f32() - around;
    px(left.min(most).max(120.))
}

/// A button whose place the tests can find.
fn found(name: &'static str, button: Button) -> AnyElement {
    div()
        .flex_none()
        .child(button)
        .on_prepaint(remember(name))
        .into_any_element()
}

fn labelled(label: &'static str, field: impl IntoElement, look: &crate::look::Look) -> Div {
    column()
        .gap(px(4.))
        .child(
            div()
                .text_size(look.small)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child(label),
        )
        .child(field)
}

impl Shell {
    pub(crate) fn open_problem(
        &mut self,
        title: String,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.open_dialog(cx, move |dialog, _, cx| {
            let look = look(cx);
            let ok = Button::new("ok")
                .label("OK")
                .primary()
                .on_click(|_, window, cx| window.close_dialog(cx));
            dialog.title(title.clone()).w(px(420.)).child(
                column()
                    .gap(px(8.))
                    .child(crate::ui::failure("problem", &text, &look))
                    .child(row().justify_end().pt(px(8.)).child(found("ok", ok))),
            )
        });
    }
}
