//! Small parts that every screen uses.

use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::accesskit::Toggled;
use gpui_kit::base::{A11yDisabledExt as _, ElementExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::scroll::{Scrollable, ScrollableElement as _};
use gpui_kit::component::{Icon, Sizable as _, ThemeStyled as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Bounds, Div, FocusHandle, FontWeight, Global, Hsla, KeyDownEvent, Pixels,
    Role, SharedString, Stateful, Window, div, px, relative,
};

use crate::look::{Design, Inks, Look};

/// Where named parts ended up, for the tests, which click them where they really are.
#[derive(Default)]
pub struct Places(pub HashMap<SharedString, Bounds<Pixels>>);

impl Global for Places {}

/// Notes the place of a part. Does nothing unless a test has asked for it.
pub fn remember(
    name: impl Into<SharedString>,
) -> impl FnOnce(Bounds<Pixels>, &mut Window, &mut App) + 'static {
    let name = name.into();
    move |bounds, _, cx| {
        if cx.has_global::<Places>() {
            cx.global_mut::<Places>().0.insert(name, bounds);
        }
    }
}

pub fn look(cx: &App) -> Look {
    *cx.global::<Look>()
}

pub fn row() -> Div {
    div().flex().items_center()
}

pub fn column() -> Div {
    div().flex().flex_col()
}

/// Scrolls what doesn't fit, with a bar that shows that there is more, and follows the keyboard to
/// whatever it reaches.
pub fn scroller(id: &'static str) -> Scrollable<Stateful<Div>> {
    scroll(div().id(id), id)
}

/// The same for something that a screen reader is told of.
pub fn scroller_as(id: &'static str, role: Role, label: &'static str) -> Scrollable<Stateful<Div>> {
    scroll(div().id(id).role(role).aria_label(label), id)
}

fn scroll(part: Stateful<Div>, id: &'static str) -> Scrollable<Stateful<Div>> {
    part.overflow_y_scrollbar().id(id)
}

pub fn soft(text: impl Into<SharedString>, look: &Look) -> Div {
    div()
        .text_size(look.small)
        .text_color(look.main.soft)
        .child(text.into())
}

/// Text that a screen reader finds, too. Text by itself is only drawn, which is enough only inside
/// something that already says it.
pub fn said(text: impl Into<SharedString>) -> Stateful<Div> {
    let text = text.into();
    read_as(div().id(text.clone()), text.clone()).child(text)
}

/// Makes something plain text for a screen reader, with these words.
pub fn read_as(part: Stateful<Div>, words: impl Into<SharedString>) -> Stateful<Div> {
    let words = words.into();
    // Windows is told the value of a label as its name, and nothing if there is only a name.
    part.role(Role::Label)
        .aria_label(words.clone())
        .aria_value(words)
}

/// Enter does nothing on a control whose choice is made already. In a dialog it would otherwise
/// go on to the main button.
pub fn keeps_enter(control: Stateful<Div>) -> Stateful<Div> {
    control.on_key_down(|event, window, _| {
        if event.keystroke.key == "enter" && !event.keystroke.modifiers.modified() {
            // How the kit's own buttons tell a dialog that Enter was theirs.
            window.prevent_default();
        }
    })
}

/// The same for smaller print.
pub fn soft_said(text: impl Into<SharedString>, look: &Look) -> Stateful<Div> {
    said(text).text_size(look.small).text_color(look.main.soft)
}

pub fn caption(text: impl Into<SharedString>, look: &Look, inks: &Inks) -> Stateful<Div> {
    let text = text.into();
    div()
        .id(text.clone())
        .role(Role::Heading)
        .aria_label(text.clone())
        .flex_none()
        .text_size(look.small)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(inks.ink)
        .child(text)
}

/// The mark that ties a network to its colour in the chart, the bar and the grid.
pub fn mark(look: &Look, colour: Hsla) -> Div {
    let mark = div().flex_none().bg(colour);
    match look.design {
        Design::Harbour => mark.size(px(10.)).rounded(px(3.)),
        Design::Switchboard => mark.w(px(3.)).h(px(28.)),
        Design::Skyline => mark.size(px(12.)).rounded_full(),
    }
}

/// A button with only a picture. Its name is read aloud and shown when pointed at.
pub fn icon_button(
    id: impl Into<gpui_kit::ElementId>,
    icon: impl Into<Icon>,
    name: impl Into<SharedString>,
) -> Button {
    let name = name.into();
    Button::new(id)
        .icon(icon.into())
        .ghost()
        .small()
        .accessibility_label(name.clone())
        .tooltip(name)
}

/// A bar of several colours, each a part of the whole.
pub fn bar(parts: &[(Hsla, f32)], height: Pixels, empty: Hsla, radius: Pixels) -> Div {
    div()
        .w_full()
        .h(height)
        .flex()
        .overflow_hidden()
        .rounded(height.min(radius))
        .bg(empty)
        .children(
            parts
                .iter()
                .map(|(colour, part)| div().h_full().w(relative(part.clamp(0., 1.))).bg(*colour)),
        )
}

/// An error in a dialog: said at once, and shown in its colour with a word in front.
pub fn failure(id: &'static str, text: &str, look: &Look) -> AnyElement {
    LiveRegion::new(id, text.to_owned())
        .assertive()
        .text_size(look.text)
        .text_color(look.bad)
        .into_any_element()
}

pub fn note(id: &'static str, text: impl Into<SharedString>, look: &Look) -> AnyElement {
    LiveRegion::new(id, text)
        .text_size(look.small)
        .text_color(look.main.soft)
        .into_any_element()
}

pub fn warning(id: &'static str, text: impl Into<SharedString>, look: &Look) -> AnyElement {
    LiveRegion::new(id, text)
        .text_size(look.small)
        .text_color(look.warn)
        .into_any_element()
}

/// One option of a [`picker`].
pub struct Choice {
    pub text: SharedString,
    /// What is read aloud.
    pub name: SharedString,
    pub on: bool,
}

impl Choice {
    pub fn new(text: impl Into<SharedString>, on: bool) -> Self {
        let text = text.into();
        Self {
            name: text.clone(),
            text,
            on,
        }
    }

    pub fn named(mut self, name: impl Into<SharedString>) -> Self {
        self.name = name.into();
        self
    }
}

pub struct Picker {
    pub id: &'static str,
    pub name: SharedString,
    pub focus: FocusHandle,
    pub choices: Vec<Choice>,
    pub enabled: bool,
}

/// A row of options of which one is on. It is one stop for Tab; the arrow keys move the choice.
pub fn picker(
    picker: Picker,
    look: &Look,
    inks: &Inks,
    window: &Window,
    cx: &App,
    pick: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let Picker {
        id,
        name,
        focus,
        choices,
        enabled,
    } = picker;
    let pick = Rc::new(pick);
    let chosen = choices.iter().position(|choice| choice.on);
    let count = choices.len();
    // Only one part of the window may say that it has the keyboard within a group. GPUI drops the
    // claims of others, but not while something around them all has it: the window itself.
    let has_focus = focus.is_focused(window);
    let shows_focus = has_focus && window.last_input_was_keyboard();
    let group = div()
        .id(id)
        .role(Role::RadioGroup)
        .aria_label(name)
        .flex()
        .flex_none()
        .relative();
    let group = match look.design {
        Design::Harbour => group
            .p(px(3.))
            .gap(px(2.))
            .rounded(look.radius)
            .bg(inks.empty),
        Design::Switchboard => group.border_1().border_color(inks.line),
        Design::Skyline => group.gap(px(5.)).rounded_full(),
    };
    let group = if enabled {
        let pick = pick.clone();
        keeps_enter(group)
            .track_focus(&focus)
            .tab_stop(true)
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                let last = count.saturating_sub(1);
                let next = match event.keystroke.key.as_str() {
                    "left" | "up" => chosen.map_or(0, |at| at.saturating_sub(1)),
                    "right" | "down" => chosen.map_or(0, |at| (at + 1).min(last)),
                    "home" => 0,
                    "end" => last,
                    _ => return,
                };
                cx.stop_propagation();
                if chosen != Some(next) {
                    pick(next, window, cx);
                }
            })
    } else {
        group.opacity(0.5)
    };
    group
        .children(choices.into_iter().enumerate().map(|(index, choice)| {
            let on = choice.on;
            let option = div()
                .id((id, index))
                .role(Role::RadioButton)
                .aria_label(choice.name)
                .aria_toggled(if on { Toggled::True } else { Toggled::False })
                .aria_position_in_set(index + 1)
                .aria_size_of_set(count)
                .when(on && has_focus, |this| this.aria_active_descendant())
                .flex()
                .items_center()
                .justify_center()
                .text_size(look.small)
                .child(choice.text.clone());
            let option = match look.design {
                Design::Harbour => option
                    .h(px(26.))
                    .min_w(px(34.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .text_color(if on { inks.ink } else { inks.soft })
                    .when(on, |this| {
                        this.bg(inks.surface).font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(on && look.contrast, |this| {
                        this.bg(look.accent).text_color(look.on_accent)
                    }),
                Design::Switchboard => option
                    .h(px(24.))
                    .min_w(px(34.))
                    .px(px(7.))
                    .when(index > 0, |this| this.border_l_1().border_color(inks.line))
                    .text_color(if on { look.on_accent } else { inks.soft })
                    .when(on, |this| this.bg(look.accent)),
                Design::Skyline => option
                    .h(px(30.))
                    .min_w(px(40.))
                    .px(px(10.))
                    .rounded_full()
                    .border_1()
                    .border_color(if on { inks.ink } else { inks.line })
                    .text_color(if on { inks.surface } else { inks.ink })
                    .when(on, |this| this.bg(inks.ink)),
            };
            let place: SharedString = format!("{id}-{}", choice.text).into();
            let pick = pick.clone();
            option
                .when(enabled, |this| {
                    this.cursor_pointer()
                        .on_click(move |_, window, cx| pick(index, window, cx))
                })
                .on_prepaint(remember(place))
        }))
        .when(shows_focus, |this| this.focus_ring_style(window, cx))
        // Says where it is once the keyboard gets here, so that what it is in scrolls to it.
        .a11y_disabled(!enabled)
        .into_any_element()
}

mod extra {
    gpui_kit::assets::icon_assets!(
        pub Extra,
        [
            CalendarClock,
            Download,
            FilePlus,
            FolderPlus,
            FolderUp,
            Gauge,
            Link,
            Pencil,
            Server,
            Upload,
            X
        ]
    );
}

/// The icons: the few that the kit's own set lacks, and that set. An icon in neither is simply not
/// drawn, which `every_icon_has_a_picture` is there for.
pub struct Icons;

impl gpui_kit::AssetSource for Icons {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        match extra::Extra.load(path)? {
            Some(found) => Ok(Some(found)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut names = gpui_kit::assets::Assets.list(path)?;
        names.extend(extra::Extra.list(path)?);
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::Icons;
    use gpui_kit::AssetSource as _;

    const SOURCES: [&str; 15] = [
        include_str!("ui.rs"),
        include_str!("window.rs"),
        include_str!("list.rs"),
        include_str!("details.rs"),
        include_str!("dialogs/new_download.rs"),
        include_str!("dialogs/settings.rs"),
        include_str!("dialogs/edit_network.rs"),
        include_str!("dialogs/fix_link.rs"),
        include_str!("dialogs/welcome.rs"),
        include_str!("dialogs/new_upload.rs"),
        include_str!("dialogs/question.rs"),
        include_str!("dialogs/remote_folder.rs"),
        include_str!("dialogs/server_fields.rs"),
        include_str!("dialogs/servers.rs"),
        include_str!("dialogs/upload_dialogs.rs"),
    ];

    /// `EyeOff` is in `icons/eye-off.svg`.
    fn path(name: &str) -> String {
        let mut path = String::from("icons");
        for letter in name.chars() {
            if letter.is_uppercase() {
                path.push(if path == "icons" { '/' } else { '-' });
            }
            path.extend(letter.to_lowercase());
        }
        path + ".svg"
    }

    #[test]
    fn every_icon_has_a_picture() {
        let mut seen = 0;
        for text in SOURCES {
            // Cut in two here so as not to find itself.
            for part in text.split(concat!("IconName", "::")).skip(1) {
                let name: String = part.chars().take_while(|c| c.is_alphanumeric()).collect();
                if name.is_empty() {
                    continue;
                }
                let found = Icons.load(&path(&name));
                assert!(matches!(found, Ok(Some(_))), "{name} has no picture");
                seen += 1;
            }
        }
        assert!(seen > 20, "{seen}");
    }
}
