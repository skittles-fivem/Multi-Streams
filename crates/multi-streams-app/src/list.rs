//! The list of downloads. It holds the keyboard as a whole: the arrows move through the rows, and
//! only the rows in sight are built, however many there are.

use std::ops::Range;

use gpui_kit::accesskit::Toggled;
use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, ThemeStyled as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, FontWeight, Hsla, KeyDownEvent, MouseButton, Pixels, Role,
    ScrollStrategy, SharedString, Window, div, px, uniform_list,
};
use multi_streams_types::format::{file_extension_badge, format_bytes, format_speed};
use multi_streams_types::ids::DownloadId;
use multi_streams_types::state::{DownloadStatus, NetworkStatus, SpeedUnit};

use crate::actions::{Action, next_step, offers};
use crate::item::Item;
use crate::listing::{Filter, Group, Row, Ticked, ticked};
use crate::look::{Design, Look};
use crate::networks::{Faces, status_text};
use crate::ui::{bar, column, icon_button, look, remember, row, soft};
use crate::window::{Shell, fill_menu};

/// How many rows Page Up and Page Down move.
const PAGE: isize = 10;

/// What the list's menu is for, when a click opened it. The keyboard's is for the selection.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MenuFor {
    One(DownloadId),
    Selection,
}

/// Room a name keeps before Switchboard shows another figure of its row.
const NAME: f32 = 200.;
/// What every row has besides: its edges, box and button, and the gaps between them.
const AROUND: f32 = 90.;
const GAP: f32 = 12.;

/// Which figures of a row Switchboard has room for. The name comes first, as without it the
/// downloads can't be told apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Columns {
    speed: bool,
    percent: bool,
    state: bool,
    size: bool,
    bar: bool,
    left: bool,
}

const SPEED: f32 = 76.;
const PERCENT: f32 = 38.;
const STATE: f32 = 88.;
const SIZE: f32 = 64.;
const BAR: f32 = 70.;
const LEFT: f32 = 58.;

impl Columns {
    fn for_width(list: f32) -> Self {
        let mut shown = Self::default();
        let mut spare = list - AROUND - NAME;
        // The most telling first. The groups' headings say the state, too.
        for (column, width) in [
            (&mut shown.speed, SPEED),
            (&mut shown.percent, PERCENT),
            (&mut shown.state, STATE),
            (&mut shown.size, SIZE),
            (&mut shown.bar, BAR),
            (&mut shown.left, LEFT),
        ] {
            spare -= width + GAP;
            *column = spare >= 0.;
        }
        shown
    }

    /// The width for why one failed, in place of its state, bar and percentage.
    fn reason(self) -> f32 {
        let part = |shown: bool, width: f32| if shown { width + GAP } else { 0. };
        let width =
            part(self.state, STATE) + part(self.bar, BAR) + part(self.percent, PERCENT) - GAP;
        width.max(140.)
    }
}

/// The colour of a state. Its word is always next to it.
pub fn state_colour(item: Item<'_>, look: &Look) -> Hsla {
    match item.status() {
        _ if item.question().is_some() || item.is_unsure() => look.warn,
        _ if item.is_missing() && !item.is_upload() => look.main.soft,
        _ if item.is_done() => look.good,
        DownloadStatus::Downloading => look.main.ink,
        DownloadStatus::Paused { .. } => look.warn,
        DownloadStatus::Failed { .. } => look.bad,
        _ => look.main.soft,
    }
}

/// What has arrived, in the colours of the networks that brought it.
pub fn shares(
    item: Item<'_>,
    faces: &Faces,
    look: &Look,
    inks: &crate::look::Inks,
) -> Vec<(Hsla, f32)> {
    let total = item.wanted_bytes().max(1) as f32;
    let part = |bytes: u64| bytes as f32 / total;
    if item.is_failed() {
        return vec![(look.bad, part(item.info().bytes_downloaded))];
    }
    let mut parts = Vec::new();
    let mut known = 0;
    for network in &item.info().networks {
        let face = faces.get(&network.id).filter(|face| !face.hidden);
        if let Some(face) = face.filter(|_| network.bytes_downloaded > 0) {
            known += network.bytes_downloaded;
            parts.push((inks.swatch(face.swatch), part(network.bytes_downloaded)));
        }
    }
    let rest = item.info().bytes_downloaded.saturating_sub(known);
    if rest > 0 {
        parts.push((inks.soft, part(rest)));
    }
    parts
}

pub fn action_icon(action: Action) -> IconName {
    match action {
        Action::Answer => IconName::Info,
        Action::Pause => IconName::Pause,
        Action::Resume => IconName::Play,
        Action::Retry => IconName::RotateCw,
        Action::FixLink => IconName::Link,
        Action::RefreshLink => IconName::RefreshCw,
        Action::DownloadAgain => IconName::Download,
        Action::UploadAgain => IconName::Upload,
        Action::CheckAgain => IconName::RotateCw,
        Action::ShowFiles => IconName::File,
        Action::Open => IconName::ExternalLink,
        Action::Reveal => IconName::FolderOpen,
        Action::CopyLink => IconName::Copy,
        _ => IconName::X,
    }
}

impl Shell {
    fn list_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // A button or box in a heading has the keyboard, and the key is meant for that.
        if !self.list_focus.is_focused(window) {
            return;
        }
        let keys = event.keystroke.modifiers;
        let last = self.desk.read(cx).listing().rows.len() as isize;
        let step = match event.keystroke.key.as_str() {
            "down" => Some(1),
            "up" => Some(-1),
            "pagedown" => Some(PAGE),
            "pageup" => Some(-PAGE),
            "home" => Some(-last),
            "end" => Some(last),
            _ => None,
        };
        if let Some(by) = step.filter(|_| !keys.control && !keys.alt) {
            self.desk
                .update(cx, |desk, cx| desk.step(by, keys.shift, cx));
            self.reveal_current(cx);
            cx.stop_propagation();
            return;
        }
        let (current, is_listed) = {
            let desk = self.desk.read(cx);
            let current = desk.current();
            let place = current.and_then(|id| desk.listing().place_of(id));
            (current, place.is_some())
        };
        match event.keystroke.key.as_str() {
            // The search or the filter hides it: nothing happens to what isn't seen. The keyboard
            // first gets a row that is.
            "enter" | "space" if !is_listed => {
                self.desk.update(cx, |desk, cx| desk.step(0, false, cx));
                self.reveal_current(cx);
            }
            "enter" => {
                if let Some(id) = current {
                    self.open_details(id, window, cx);
                }
            }
            "space" => {
                if let Some(id) = current {
                    self.desk.update(cx, |desk, cx| {
                        let on = !desk.chosen().contains(&id);
                        desk.tick(id, on, cx);
                    });
                }
            }
            "a" if keys.control => self.desk.update(cx, |desk, cx| {
                let all = desk.listing().ids().collect();
                desk.tick_all(all, true, cx);
            }),
            "escape" if !self.desk.read(cx).chosen().is_empty() => {
                self.desk.update(cx, |desk, cx| desk.clear_ticks(cx));
            }
            "delete" | "backspace" => self.desk.update(cx, |desk, cx| {
                let targets = desk.targets();
                let items = desk.items(&targets);
                // Those that can simply leave the list do so. Only when none can are the rest
                // cancelled, which loses what they have.
                let action = match () {
                    () if keys.control => Action::Recycle,
                    () if items.iter().any(|item| Action::Remove.applies_to(*item)) => {
                        Action::Remove
                    }
                    () if items.iter().any(|item| Action::Cancel.applies_to(*item)) => {
                        Action::Cancel
                    }
                    () => Action::StopUpload,
                };
                desk.run(action, targets, cx);
            }),
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(crate) fn reveal_current(&self, cx: &App) {
        let desk = self.desk.read(cx);
        let place = desk.current().and_then(|id| desk.listing().place_of(id));
        if let Some(place) = place {
            // The heading comes along with the first row of its group.
            let place = if place == 1 { 0 } else { place };
            self.scroll.scroll_to_item(place, ScrollStrategy::Nearest);
        }
    }

    pub(crate) fn list(
        &mut self,
        look: &Look,
        width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let count = self.desk.read(cx).listing().rows.len();
        if count == 0 {
            return self.empty_list(look, cx);
        }
        let has_uploads = {
            let state = self.desk.read(cx).state();
            let live = state.downloads.iter().map(Item::Live);
            let mut all = live.chain(state.history.iter().map(Item::Past));
            all.any(Item::is_upload)
        };
        let shell = cx.entity().downgrade();
        let rows = uniform_list("rows", count, move |range, window, cx| {
            let made = shell.update(cx, |shell, cx| shell.rows(range, width, window, cx));
            made.unwrap_or_default()
        })
        .track_scroll(&self.scroll)
        .size_full();
        let shell = cx.entity().downgrade();
        let shows_focus = self.list_focus.is_focused(window) && window.last_input_was_keyboard();
        div()
            .id("list")
            .role(Role::ListBox)
            .aria_label(if has_uploads {
                "Downloads and uploads"
            } else {
                "Downloads"
            })
            .track_focus(&self.list_focus)
            .tab_stop(true)
            .key_context("Downloads")
            .on_key_down(cx.listener(Self::list_key))
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(rows)
            // A heading and the room below the rows have no menu: it would be another download's.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    if this.menu_for.is_none() {
                        cx.stop_propagation();
                    }
                }),
            )
            .context_menu(move |menu, _, cx| {
                let Some(shell) = shell.upgrade() else {
                    return menu;
                };
                // Used up: the next menu may be the keyboard's.
                let (clicked, desk) =
                    shell.update(cx, |shell, _| (shell.menu_for.take(), shell.desk.clone()));
                let groups = {
                    let desk = desk.read(cx);
                    let targets = match clicked {
                        Some(MenuFor::One(id)) => vec![id],
                        Some(MenuFor::Selection) | None => desk.targets(),
                    };
                    offers(&desk.items(&targets))
                };
                fill_menu(menu, &groups, &desk)
            })
            .when(shows_focus, |this| this.focus_ring_style(window, cx))
            .on_prepaint(remember("list"))
            .into_any_element()
    }

    fn rows(
        &mut self,
        range: Range<usize>,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let desk = self.desk.read(cx);
        let faces = desk.faces();
        let rows: Vec<Row> = desk
            .listing()
            .rows
            .get(range.clone())
            .unwrap_or_default()
            .to_vec();
        let has_focus = self.list_focus.is_focused(window);
        // The headings aren't counted: it is the first download of nine, not of fourteen lines.
        let count = desk.listing().ids().count();
        let before = desk.listing().rows.iter().take(range.start);
        let mut number = before.filter(|row| row.id().is_some()).count();
        rows.into_iter()
            .zip(range)
            .map(|(row, place)| match row {
                Row::Heading(group) => self.heading(group, cx),
                Row::Live(id, _) | Row::Past(id, _) => {
                    number += 1;
                    self.item_row(
                        id,
                        row,
                        place,
                        (number, count),
                        &faces,
                        width,
                        has_focus,
                        cx,
                    )
                }
            })
            .collect()
    }

    fn heading(&self, group: Group, cx: &mut Context<Self>) -> AnyElement {
        let look = look(cx);
        let desk = self.desk.read(cx);
        let ids: Vec<DownloadId> = desk.listing().ids_in(group).collect();
        let state = ticked(ids.iter().copied(), desk.chosen());
        let can_clear = group == Group::Finished
            && desk.search().is_empty()
            && !desk.state().history.is_empty();
        let count = desk.listing().count_in(group);
        let (downloads, uploads) = {
            let items = desk.items(&ids);
            let uploads = items.iter().filter(|item| item.is_upload()).count();
            (items.len() > uploads, uploads > 0)
        };
        let title = group.heading(downloads, uploads);
        let tick = Checkbox::new(("tick-group", group as usize))
            .accessibility_label(group.select_all())
            .checked(state == Ticked::All)
            .indeterminate(state == Ticked::Some)
            .on_change(cx.listener(move |this, _, _, cx| {
                let ids = ids.clone();
                let on = state != Ticked::All;
                this.desk.update(cx, |desk, cx| desk.tick_all(ids, on, cx));
            }));
        let clear = can_clear.then(|| {
            Button::new("clear-finished")
                .label("Clear finished list")
                .ghost()
                .small()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.desk.update(cx, |desk, cx| {
                        let ids = desk
                            .state()
                            .history
                            .iter()
                            .map(|held| held.info.id)
                            .collect();
                        desk.confirm(crate::desk::Removal::ClearHistory, ids, cx);
                    });
                }))
        });
        div()
            .id(("heading", group as usize))
            .role(Role::Group)
            .aria_label(format!("{title}, {count}"))
            .flex()
            .items_center()
            .h(look.row)
            .w_full()
            .px(px(12.))
            .gap(px(10.))
            .child(
                div()
                    .child(tick)
                    .on_prepaint(remember(format!("tick-{}", group.name()))),
            )
            .child(
                div()
                    .text_size(look.small)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                div()
                    .text_size(look.small)
                    .text_color(look.main.soft)
                    .child(count.to_string()),
            )
            .child(div().flex_1())
            .children(clear.map(|clear| div().child(clear).on_prepaint(remember("clear-finished"))))
            .into_any_element()
    }

    #[expect(clippy::too_many_arguments, reason = "all of a row's own facts")]
    fn item_row(
        &self,
        id: DownloadId,
        held: Row,
        place: usize,
        (number, count): (usize, usize),
        faces: &Faces,
        width: f32,
        has_focus: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let look = look(cx);
        let desk = self.desk.read(cx);
        // Gone since the rows were counted; the next frame has the right count.
        let Some(item) = held.item(desk.state()) else {
            return div().h(look.row).into_any_element();
        };
        let waiting = desk.schedule_wait();
        let detail = item.detail(desk.now(), waiting.as_deref());
        let name = item.name();
        let unit = desk.unit();
        let is_ticked = desk.chosen().contains(&id);
        let is_current = desk.current() == Some(id);
        let working = desk.working(id);
        let label = format!("{name}, {}, {detail}", item.state_word());

        let tick = Checkbox::new(("tick", place))
            .accessibility_label(format!("Select {name}"))
            .checked(is_ticked)
            .tab_stop(false)
            .on_change(cx.listener(move |this, on: &bool, _, cx| {
                this.desk.update(cx, |desk, cx| desk.tick(id, *on, cx));
            }));
        let step = next_step(item).map(|action| {
            let word = working.map_or_else(|| action.label(), Action::working);
            icon_button(
                ("step", place),
                Icon::new(action_icon(action)),
                format!("{word} {name}"),
            )
            .tab_stop(false)
            .loading(working.is_some())
            .disabled(working.is_some())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.desk
                    .update(cx, |desk, cx| desk.run(action, vec![id], cx));
            }))
        });
        let body = row_body(item, detail, faces, width, unit, &look);
        let ink = look.main;
        div()
            .id(("row", place))
            .role(Role::ListBoxOption)
            .aria_label(label)
            .aria_selected(is_ticked)
            .aria_toggled(if is_ticked {
                Toggled::True
            } else {
                Toggled::False
            })
            .aria_position_in_set(number)
            .aria_size_of_set(count)
            .when(is_current && has_focus, |this| {
                this.aria_active_descendant()
            })
            .flex()
            .items_center()
            .relative()
            .h(look.row)
            .w_full()
            .px(px(12.))
            .gap(px(10.))
            .border_b_1()
            .border_color(ink.line.opacity(0.5))
            .when(is_ticked || is_current, |this| this.bg(look.chosen))
            .when(!is_ticked && !is_current, |this| {
                this.hover(|this| this.bg(look.hover))
            })
            // Not by colour alone.
            .when(is_current, |this| {
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(3.))
                        .bg(look.accent),
                )
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, _, cx| {
                    let part = this.desk.read(cx).chosen().contains(&id);
                    this.menu_for = Some(if part {
                        MenuFor::Selection
                    } else {
                        MenuFor::One(id)
                    });
                    if !part {
                        this.desk.update(cx, |desk, cx| desk.show(id, cx));
                    }
                }),
            )
            .on_click(
                cx.listener(move |this, event: &gpui_kit::ClickEvent, window, cx| {
                    window.focus(&this.list_focus, cx);
                    let keys = event.modifiers();
                    if keys.shift {
                        this.desk.update(cx, |desk, cx| desk.tick_up_to(id, cx));
                    } else if keys.control {
                        this.desk.update(cx, |desk, cx| {
                            let on = !desk.chosen().contains(&id);
                            desk.tick(id, on, cx);
                        });
                    } else {
                        this.open_details(id, window, cx);
                    }
                }),
            )
            .child(
                div()
                    .id(("tick-box", place))
                    .flex_none()
                    // A click on the box only ticks.
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(tick)
                    .on_prepaint(remember(format!("tick-{name}"))),
            )
            .child(body)
            .child(
                div()
                    .id(("step-box", place))
                    .flex_none()
                    .w(px(30.))
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .children(step)
                    .on_prepaint(remember(format!("step-{name}"))),
            )
            .on_prepaint(remember(format!("row-{name}")))
            .into_any_element()
    }

    fn empty_list(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let desk = self.desk.read(cx);
        let networks = &desk.state().networks;
        let no_networks =
            networks.found.is_some() && desk.faces().visible().next().is_none() && desk.is_ready();
        let nothing_at_all = desk.listing().count(Filter::All) == 0;
        let button = |id: &'static str, label: &'static str| Button::new(id).label(label);
        let (title, text, buttons): (String, Option<&str>, Vec<Button>) = if !desk.is_ready() {
            ("Loading…".into(), None, Vec::new())
        } else if !desk.search().is_empty() && !nothing_at_all {
            let typed = crate::item::plain(self.search.read(cx).value().as_ref());
            let clear = button("clear-search", "Clear search").on_click(cx.listener(
                |this, _, window, cx| {
                    this.search
                        .update(cx, |search, cx| search.set_value("", window, cx));
                    this.desk.update(cx, |desk, cx| desk.set_search("", cx));
                    window.focus(&this.list_focus, cx);
                },
            ));
            (format!("Nothing matching “{typed}”"), None, vec![clear])
        } else if !nothing_at_all {
            let all = button("show-all", "Show all").on_click(cx.listener(|this, _, _, cx| {
                this.desk
                    .update(cx, |desk, cx| desk.set_filter(Filter::All, cx));
            }));
            (desk.filter().empty_text().into(), None, vec![all])
        } else if no_networks {
            let scan = button("scan", "Scan again").on_click(cx.listener(|this, _, _, cx| {
                this.desk.update(cx, |desk, cx| desk.look_for_networks(cx));
            }));
            let settings = button("network-settings", "Network settings")
                .ghost()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.desk.update(cx, |desk, cx| {
                        let title = "Couldn’t open the network settings";
                        desk.with_shell(title, |shell| shell.open_network_settings(), cx);
                    });
                }));
            (
                "No networks connected".into(),
                Some(
                    "Multi Streams needs at least one active network. Join a Wi-Fi network, plug in \
                     Ethernet, or connect your phone using USB tethering.",
                ),
                vec![scan, settings],
            )
        } else {
            let new =
                button("new-first", "New download")
                    .primary()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_new_download(None, None, window, cx)
                    }));
            let upload = button("upload-first", "Upload files").outline().on_click(
                cx.listener(|this, _, window, cx| this.open_new_upload(Vec::new(), window, cx)),
            );
            (
                "Nothing here yet".into(),
                Some(
                    "Paste a link (Ctrl+V) to download it, or drop files here to upload them to a \
                     server such as a PS5.",
                ),
                vec![new, upload],
            )
        };
        column()
            .id("empty")
            .track_focus(&self.list_focus)
            .role(Role::Group)
            .aria_label(title.clone())
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .p(px(24.))
            .child(
                gpui_kit::component::live_region::LiveRegion::new("empty-title", title)
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .children(text.map(|text| {
                crate::ui::said(text)
                    .max_w(px(460.))
                    .text_center()
                    .text_color(look.main.soft)
            }))
            .child(row().gap(px(8.)).children(buttons))
            .on_prepaint(remember("empty"))
            .into_any_element()
    }
}

/// The networks of a download that aren't taking part, in words, if any is off.
fn network_words(item: Item<'_>, faces: &Faces, unit: SpeedUnit) -> Option<String> {
    let networks = &item.live()?.info.networks;
    let shown = || {
        let faces = |id| faces.get(id).filter(|face| !face.hidden);
        networks
            .iter()
            .filter_map(move |network| Some((network, faces(&network.id)?)))
    };
    if !item.is_unfinished() || !shown().any(|(network, _)| network.status == NetworkStatus::Off) {
        return None;
    }
    let words = shown().map(|(network, face)| {
        let state = match status_text(network) {
            Some(text) => text.to_owned(),
            None if network.speed > 0.0 => format_speed(network.speed, unit),
            None => "On".to_owned(),
        };
        format!("{}: {state}", face.name)
    });
    Some(words.collect::<Vec<_>>().join(", "))
}

/// Everything of a row between its box and its button.
fn row_body(
    item: Item<'_>,
    detail: String,
    faces: &Faces,
    width: f32,
    unit: SpeedUnit,
    look: &Look,
) -> AnyElement {
    let inks = look.main;
    let failed = item.is_failed();
    let running = *item.status() == DownloadStatus::Downloading && !item.is_done();
    let still = item.is_unfinished() && !running;
    let speed = if running {
        format_speed(item.info().speed, unit)
    } else {
        String::new()
    };
    let progress = |height: Pixels| {
        let parts = shares(item, faces, look, &inks);
        bar(&parts, height, inks.empty, look.radius).when(still, |this| this.opacity(0.4))
    };
    let detail_colour = if failed { look.bad } else { inks.soft };
    let name = div().truncate().child(item.name());
    let figure = |width: f32| {
        div()
            .flex_none()
            .w(px(width))
            .text_right()
            .font_family(look.figures)
            .text_color(inks.soft)
    };
    let dots = network_words(item, faces, unit).map(|words| {
        let networks = item.info().networks.iter().filter_map(|network| {
            let face = faces.get(&network.id).filter(|face| !face.hidden)?;
            let colour = inks.swatch(face.swatch);
            let dot = div()
                .size(px(8.))
                .rounded_full()
                .border_1()
                .border_color(colour);
            Some(dot.when(network.is_enabled(), |this| this.bg(colour)))
        });
        row()
            .id(SharedString::from(format!("dots-{}", item.id())))
            .role(Role::Image)
            .aria_label(words.clone())
            .flex_none()
            .gap(px(3.))
            .children(networks)
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(words.clone()).build(window, cx)
            })
    });
    let line = row().flex_1().min_w_0().gap(px(12.));
    match look.design {
        Design::Harbour => line
            .child(
                div()
                    .flex_none()
                    .w(px(38.))
                    .py(px(3.))
                    .rounded(px(5.))
                    .bg(inks.empty)
                    .text_center()
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(inks.soft)
                    .map(|this| {
                        if item.upload().is_some_and(|upload| upload.is_folder()) {
                            this.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .h(px(16.))
                                    .child(Icon::new(IconName::Folder).size(px(13.))),
                            )
                        } else {
                            this.child(file_extension_badge(&item.name()))
                        }
                    }),
            )
            .child(
                column()
                    .flex_1()
                    .min_w_0()
                    .child(name.font_weight(FontWeight::SEMIBOLD))
                    .child(soft(detail, look).truncate().text_color(detail_colour)),
            )
            .children(dots)
            .when(!item.is_done(), |this| {
                let width = if width > 1000. { 220. } else { 110. };
                this.child(div().flex_none().w(px(width)).child(progress(px(6.))))
            })
            .child(figure(92.).text_color(inks.ink).child(speed))
            .into_any_element(),
        Design::Switchboard => {
            let percent = item
                .percent()
                .map_or_else(|| "—".into(), |part| format!("{part}%"));
            let size = match item.wanted_bytes() {
                0 => "—".to_owned(),
                bytes => format_bytes(bytes as f64),
            };
            let left = item.time_left().unwrap_or_default();
            let shown = Columns::for_width(width);
            // A failure says why, for which it takes the room of its state, bar and percentage.
            let state = if failed {
                detail
            } else {
                item.state_word().to_owned()
            };
            let place = SharedString::from(format!("name-{}", item.name()));
            // Without the size, a failed one's speed would only be an empty column.
            let has_speed = shown.speed && (!failed || shown.size);
            line.child(name.flex_1().min_w_0().on_prepaint(remember(place)))
                .children(dots)
                .when(failed || shown.state, |this| {
                    this.child(
                        div()
                            .flex_none()
                            .w(px(if failed { shown.reason() } else { STATE }))
                            .truncate()
                            .text_color(state_colour(item, look))
                            .child(state),
                    )
                })
                .when(!failed && shown.bar, |this| {
                    this.child(div().flex_none().w(px(BAR)).child(progress(px(8.))))
                })
                .when(!failed && shown.percent, |this| {
                    this.child(figure(PERCENT).child(percent))
                })
                .when(shown.size, |this| this.child(figure(SIZE).child(size)))
                .when(has_speed, |this| {
                    this.child(figure(SPEED).text_color(inks.ink).child(speed))
                })
                .when(shown.left, |this| this.child(figure(LEFT).child(left)))
                .into_any_element()
        }
        Design::Skyline => line
            .child(
                column()
                    .flex_1()
                    .min_w_0()
                    .gap(px(5.))
                    .child(
                        row()
                            .items_baseline()
                            .gap(px(12.))
                            .child(name.flex_1().min_w_0().font_weight(FontWeight::SEMIBOLD))
                            .child(
                                soft(detail, look)
                                    .max_w(px(420.))
                                    .truncate()
                                    .text_color(detail_colour),
                            ),
                    )
                    .when(!item.is_done(), |this| this.child(progress(px(5.)))),
            )
            .children(dots)
            .child(
                figure(104.)
                    .font_family(look.display)
                    .text_size(px(17.))
                    .text_color(inks.ink)
                    .child(speed),
            )
            .into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_has_room_at_every_width() {
        // The middle of a window 1120 wide, of the usual one, a whole small one, and a big one.
        for (list, most) in [(454., 2), (614., 4), (720., 5), (1250., 6)] {
            let shown = Columns::for_width(list);
            let widths = [
                (shown.speed, SPEED),
                (shown.percent, PERCENT),
                (shown.state, STATE),
                (shown.size, SIZE),
                (shown.bar, BAR),
                (shown.left, LEFT),
            ];
            let used = widths.iter().filter(|(shown, _)| *shown);
            assert_eq!(used.clone().count(), most, "{list}: {shown:?}");
            let used: f32 = used.map(|(_, width)| width + GAP).sum();
            assert!(list - AROUND - used >= NAME, "{list}: {shown:?}");
            // Nor does the reason of a failure push the name out.
            let mut used = shown.reason() + GAP;
            if shown.size {
                used += SIZE + SPEED + 2. * GAP;
            }
            assert!(list - AROUND - used >= NAME, "{list}: {used}");
        }
    }
}
