//! The window: its three layouts, what is above and below them, and the keys that work anywhere.

use std::collections::BTreeSet;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, WindowExt as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, DispatchPhase, Entity, ExternalPaths, FocusHandle, FontWeight,
    KeyDownEvent, MouseMoveEvent, Pixels, PlatformInput, Role, Size, Subscription, Task,
    UniformListScrollHandle, Window, canvas, div, px, size,
};
use multi_streams_types::engine::LinkId;
use multi_streams_types::format::{format_bytes, format_speed, format_speed_limit};
use multi_streams_types::ids::{DownloadId, NetworkId};
use multi_streams_types::settings::SettingsPatch;
use multi_streams_types::state::{DownloadStatus, SpeedUnit, Theme};

use crate::actions::{Offer, offers, split_for_bar};
use crate::desk::{Ask, Desk, web_link};
use crate::dialogs::new_download::NewDownload;
use crate::dialogs::new_upload::NewUpload;
use crate::dialogs::settings::Page;
use crate::list::MenuFor;
use crate::listing::Filter;
use crate::look::{Design, Look};
use crate::networks::{Face, period_name, proxy_name};
use crate::ui::{
    Choice, Picker, caption, column, icon_button, look, mark, picker, remember, row, scroller,
    scroller_as, soft, soft_said,
};

/// The window's title until there is a download to name in it.
pub const TITLE: &str = "Multi Streams";

/// The smallest window everything fits in without scrolling.
const SMALLEST: (f32, f32) = (720., 620.);

/// The window's frame and title bar, which are around what is measured here.
const FRAME: (f32, f32) = (16., 40.);

/// `wanted`, or as much of it as fits on a screen with this much `room` beside the taskbar. With large
/// scaling that can be less than [`SMALLEST`], and what is off the screen can't be reached.
pub(crate) fn fitting(wanted: Size<Pixels>, room: Option<Size<Pixels>>) -> Size<Pixels> {
    let Some(room) = room else { return wanted };
    size(
        wanted.width.min(room.width - px(FRAME.0)).max(px(320.)),
        wanted.height.min(room.height - px(FRAME.1)).max(px(320.)),
    )
}

pub(crate) fn smallest(room: Option<Size<Pixels>>) -> Size<Pixels> {
    fitting(size(px(SMALLEST.0), px(SMALLEST.1)), room)
}

/// Shown when connections can't be tied to a network, which is what the app is for.
const CANNOT_PIN: &str = "Only your default network can be used. Multi Streams couldn’t bind connections to \
                          individual networks, so Windows picks the way for all of them, and the \
                          other networks may not add speed.";

/// The chart's readout follows the mouse this often: a mouse can move hundreds of times a second.
const POINTER_REDRAW: Duration = Duration::from_millis(80);

/// How often texts with a time in them are looked at again.
const CLOCK: Duration = Duration::from_secs(30);

pub struct Shell {
    pub desk: Entity<Desk>,
    pub(crate) search: Entity<InputState>,
    pub list_focus: FocusHandle,
    /// Has the keyboard in a small window when the details are shown there, with no list.
    details_focus: FocusHandle,
    pub(crate) streams_focus: FocusHandle,
    networks_focus: FocusHandle,
    filter_focus: FocusHandle,
    unit_focus: FocusHandle,
    pub(crate) scroll: UniformListScrollHandle,
    networks_open: bool,
    /// In a small window: whether the details are shown rather than the list.
    details_open: bool,
    /// Which comparison the chip shows.
    pub(crate) compared: usize,
    /// The networks whose streams are listed one by one.
    pub(crate) unfolded: BTreeSet<NetworkId>,
    /// What the list's menu is for, once a click has opened it.
    pub(crate) menu_for: Option<MenuFor>,
    pub(crate) new_download: Option<Entity<NewDownload>>,
    pub(crate) new_upload: Option<Entity<NewUpload>>,
    pub(crate) is_welcoming: bool,
    was_welcomed: bool,
    /// The link last started, which the clipboard may still hold.
    pub(crate) last_link: Option<String>,
    /// Links from outside that were dealt with, until the engine has let go of them.
    pub(crate) done_links: BTreeSet<LinkId>,
    title: String,
    redraw_due: bool,
    /// The user has read that connections can't be tied to a network here.
    knows_no_pin: bool,
    _watch: Vec<Subscription>,
    _clock: Task<()>,
}

impl Shell {
    pub fn new(desk: Entity<Desk>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search")
                .clean_on_escape()
        });
        let watch = vec![
            cx.observe_in(&desk, window, |this, _, window, cx| {
                this.follow(window, cx);
                cx.notify();
            }),
            cx.subscribe_in(&desk, window, |this, _, ask: &Ask, window, cx| {
                this.answer(ask, window, cx);
            }),
            cx.subscribe(&search, |this, search, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let typed = search.read(cx).value().to_string();
                    this.desk.update(cx, |desk, cx| desk.set_search(&typed, cx));
                }
            }),
            cx.observe_window_appearance(window, |this, _, cx| {
                this.desk.update(cx, |desk, cx| desk.show_look(cx));
            }),
            // Whatever had the keyboard has gone: the list or, where that isn't shown, the details
            // take it, so that keys still work.
            cx.on_focus_lost(window, |this, window, cx| {
                if !window.has_active_dialog(cx) {
                    this.focus_home(window, cx);
                }
            }),
        ];
        let clock = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CLOCK).await;
                let going = this.update(cx, |this, cx| {
                    this.desk.update(cx, |desk, cx| desk.look_for_room(cx));
                    cx.notify();
                });
                if going.is_err() {
                    return;
                }
            }
        });
        let list_focus = cx.focus_handle().tab_stop(true);
        window.focus(&list_focus, cx);
        let shell = Self {
            desk,
            search,
            list_focus,
            details_focus: cx.focus_handle(),
            streams_focus: cx.focus_handle().tab_stop(true),
            networks_focus: cx.focus_handle(),
            filter_focus: cx.focus_handle().tab_stop(true),
            unit_focus: cx.focus_handle().tab_stop(true),
            scroll: UniformListScrollHandle::new(),
            networks_open: false,
            details_open: false,
            compared: 0,
            unfolded: BTreeSet::new(),
            menu_for: None,
            new_download: None,
            new_upload: None,
            is_welcoming: false,
            was_welcomed: false,
            last_link: None,
            done_links: BTreeSet::new(),
            title: TITLE.into(),
            redraw_due: false,
            knows_no_pin: false,
            _watch: watch,
            _clock: clock,
        };
        // The engine may have spoken before the window opened.
        cx.defer_in(window, |shell, window, cx| shell.follow(window, cx));
        shell
    }

    /// Opens what the engine's state calls for: the welcome, or a link that waits.
    pub(crate) fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let desk = self.desk.read(cx);
        if !desk.is_ready() || desk.has_stopped() || self.is_welcoming {
            return;
        }
        if !desk.settings().welcome_done && !self.was_welcomed {
            self.open_welcome(window, cx);
            return;
        }
        if self.new_download.is_none()
            && self.new_upload.is_none()
            && !self.waiting_links(cx).is_empty()
        {
            self.open_new_download(None, None, window, cx);
        }
    }

    /// Whether a link waits that [`Self::follow`] would open now. It could not while a dialog was
    /// open, and not every dialog says when it closes.
    fn has_link_to_open(&self, window: &mut Window, cx: &mut App) -> bool {
        let desk = self.desk.read(cx);
        desk.is_ready()
            && !desk.has_stopped()
            && !self.is_welcoming
            && (desk.settings().welcome_done || self.was_welcomed)
            && self.new_download.is_none()
            && self.new_upload.is_none()
            && !self.waiting_links(cx).is_empty()
            && !window.has_active_dialog(cx)
    }

    fn answer(&mut self, ask: &Ask, window: &mut Window, cx: &mut Context<Self>) {
        match ask.clone() {
            Ask::Problem { title, text } => self.open_problem(title, text, window, cx),
            Ask::DownloadAgain { id, link } => {
                self.show_list(window, cx);
                self.open_new_download(Some(link), Some(id), window, cx);
            }
            Ask::FixLink { id, forced } => self.open_fix_link(id, forced, window, cx),
            Ask::Confirm(confirm) => self.open_confirm(confirm, window, cx),
            Ask::Answer(id) => self.open_question(id, window, cx),
            Ask::StopUploads(ids) => self.open_stop(ids, window, cx),
            Ask::CheckUpload(id) => self.open_check(id, window, cx),
            Ask::ShowFiles(id) => self.open_files(id, window, cx),
            Ask::Upload(paths) => self.open_new_upload(paths, window, cx),
        }
    }

    /// Shows a download, in place of the list where there is no room for both.
    pub fn open_details(&mut self, id: DownloadId, window: &mut Window, cx: &mut Context<Self>) {
        self.details_open = true;
        self.desk.update(cx, |desk, cx| desk.show(id, cx));
        self.focus_home(window, cx);
        cx.notify();
    }

    /// Whether the details are in place of the list now.
    fn shows_only_details(&self, window: &Window, cx: &App) -> bool {
        self.details_open && !is_wide(window) && self.desk.read(cx).current_item().is_some()
    }

    /// Gives the keyboard to the main part that is shown.
    fn focus_home(&self, window: &mut Window, cx: &mut App) {
        let home = if self.shows_only_details(window, cx) {
            &self.details_focus
        } else {
            &self.list_focus
        };
        window.focus(home, cx);
    }

    /// Shows a download that was just started, unless it has to wait its turn.
    pub(crate) fn show_started(&mut self, id: DownloadId, cx: &mut Context<Self>) {
        let held = self.desk.read(cx).state().download(id);
        let waits =
            held.is_some_and(|held| matches!(held.info.status, DownloadStatus::Queued { .. }));
        self.desk.update(cx, |desk, cx| {
            desk.clear_ticks(cx);
            desk.show(id, cx);
        });
        self.details_open |= !waits;
        cx.notify();
    }

    pub(crate) fn welcomed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.is_welcoming = false;
        // The saved setting may come after the answer that it is saved.
        self.was_welcomed = true;
        cx.defer_in(window, |shell, window, cx| shell.follow(window, cx));
        cx.notify();
    }

    pub fn show_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.details_open = false;
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    /// Redraws once after a moment, however often it is asked for until then.
    pub(crate) fn redraw_soon(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.redraw_due, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(POINTER_REDRAW).await;
            // The window may have closed meanwhile.
            let _ = this.update(cx, |this, cx| {
                this.redraw_due = false;
                cx.notify();
            });
        })
        .detach();
    }

    // --- keys -----------------------------------------------------------------------------------

    /// The keys that work anywhere but in a dialog.
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keys = &event.keystroke.modifiers;
        if event.keystroke.key == "escape"
            && !keys.modified()
            && self.shows_only_details(window, cx)
        {
            self.show_list(window, cx);
            cx.stop_propagation();
            return;
        }
        if !keys.control || keys.alt || keys.platform || self.is_welcoming {
            return;
        }
        match event.keystroke.key.as_str() {
            "n" => self.open_new_download(None, None, window, cx),
            "u" => self.open_new_upload(Vec::new(), window, cx),
            "," => self.open_settings(Page::All, window, cx),
            "f" => {
                self.details_open = false;
                self.desk.update(cx, |desk, cx| desk.clear_ticks(cx));
                self.search.update(cx, |search, cx| {
                    search.focus(window, cx);
                    cx.notify();
                });
                window.dispatch_action(Box::new(gpui_kit::component::input::SelectAll), cx);
            }
            "v" => {
                let text = (self.desk.read(cx).parts().copied)(cx);
                let link = text.as_deref().and_then(web_link).map(str::to_owned);
                if link.is_none() {
                    return;
                }
                self.open_new_download(link, None, window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    // --- above the list -------------------------------------------------------------------------

    fn filter_control(
        &self,
        look: &Look,
        wide: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let desk = self.desk.read(cx);
        let chosen = desk.filter();
        let counts = Filter::ALL.map(|filter| desk.listing().count(filter));
        let desk = self.desk.clone();
        if !wide {
            let at = Filter::ALL.iter().position(|filter| *filter == chosen);
            let count = counts[at.unwrap_or(0)];
            let button = Button::new("filter")
                .label(format!("{} {count}", chosen.name()))
                .accessibility_label(format!("Show: {}, {count}", chosen.name()))
                .dropdown_caret(true)
                .ghost()
                .dropdown_menu(move |menu, _, _| {
                    Filter::ALL
                        .into_iter()
                        .zip(counts)
                        .fold(menu, |menu, (filter, count)| {
                            let desk = desk.clone();
                            menu.item(
                                PopupMenuItem::new(format!("{} ({count})", filter.name()))
                                    .checked(filter == chosen)
                                    .on_click(move |_, _, cx| {
                                        desk.update(cx, |desk, cx| desk.set_filter(filter, cx));
                                    }),
                            )
                        })
                });
            return div()
                .flex_none()
                .child(button)
                .on_prepaint(remember("filter"))
                .into_any_element();
        }
        let choices = Filter::ALL.into_iter().zip(counts).map(|(filter, count)| {
            Choice::new(format!("{} {count}", filter.name()), filter == chosen)
                .named(format!("{}, {count}", filter.name()))
        });
        let control = Picker {
            id: "filters",
            name: "Show".into(),
            focus: self.filter_focus.clone(),
            choices: choices.collect(),
            enabled: true,
        };
        picker(
            control,
            look,
            &look.main,
            window,
            cx,
            move |index, _, cx| {
                desk.update(cx, |desk, cx| desk.set_filter(Filter::ALL[index], cx));
            },
        )
    }

    fn networks_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let desk = self.desk.read(cx);
        let look = look(cx);
        let faces = desk.faces();
        let visible: Vec<&Face> = faces.visible().collect();
        let speed: f64 = visible.iter().map(|face| face.speed).sum();
        let name = match visible.len() {
            0 => "No network".to_owned(),
            1 => "1 network".to_owned(),
            count => format!("{count} networks"),
        };
        let shown = if speed > 0.0 {
            format!("{name} · {}", format_speed(speed, desk.unit()))
        } else {
            name.clone()
        };
        let dots = visible.iter().take(4).map(|face| {
            let colour = look.main.swatch(face.swatch);
            div().size(px(8.)).rounded_full().bg(colour)
        });
        let trigger = Button::new("networks-button")
            .ghost()
            .accessibility_label(format!("Networks: {shown}"))
            .child(row().gap(px(6.)).children(dots).child(shown));
        let this = cx.entity().downgrade();
        let opened = this.clone();
        let menu = Popover::new("networks-menu")
            .anchor(gpui_kit::Anchor::TopRight)
            .open(self.networks_open)
            .on_open_change(move |open, _, cx| {
                let _ = opened.update(cx, |this, cx| {
                    this.networks_open = *open;
                    cx.notify();
                });
            })
            .trigger(trigger)
            .content(move |_, _, cx| {
                let menu = this.update(cx, |this, cx| this.networks_menu(cx));
                div()
                    .w(px(360.))
                    .children(menu.ok())
                    .on_prepaint(remember("networks-menu"))
            });
        div()
            .flex_none()
            .child(menu)
            .on_prepaint(remember("networks-button"))
            .into_any_element()
    }

    /// Every network with its speed and limits, and the hidden ones with a way back.
    fn networks_menu(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let look = look(cx);
        let desk = self.desk.read(cx);
        let unit = desk.unit();
        let faces = desk.faces();
        let found = &desk.state().networks;
        let (looking, failed) = (found.found.is_none(), found.error.is_some());
        let running = desk.has_running();
        let mut only = faces.visible().map(|face| face.id.clone());
        // The last one can't be hidden.
        let may_hide = only.next().is_some() && only.next().is_some();
        drop(only);
        let rows: Vec<AnyElement> = faces
            .visible()
            .map(|face| self.network_line(face, &look, unit, running, may_hide, cx))
            .collect();
        let hidden: Vec<AnyElement> = faces
            .hidden()
            .map(|face| self.hidden_line(face, &look, cx))
            .collect();
        let empty = rows.is_empty().then(|| {
            let text = match (looking, failed) {
                (_, true) => "Multi Streams couldn’t list this computer’s networks.",
                (true, _) => "Looking for networks…",
                _ => "No networks connected",
            };
            row().justify_between().child(soft_said(text, &look)).child(
                Button::new("scan-again")
                    .label("Scan again")
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.desk.update(cx, |desk, cx| desk.look_for_networks(cx));
                    })),
            )
        });
        let count = hidden.len();
        let hidden = (count > 0).then(|| {
            column()
                .pt(px(10.))
                .child(caption(
                    format!("Hidden networks ({count})"),
                    &look,
                    &look.main,
                ))
                .children(hidden)
        });
        let limits = Button::new("all-limits")
            .label("Speed & data limits")
            .ghost()
            .small()
            .on_click(cx.listener(|this, _, window, cx| {
                this.networks_open = false;
                this.open_settings(Page::All, window, cx);
            }));
        column()
            .text_size(look.text)
            .text_color(look.main.ink)
            .child(
                scroller_as("networks-list", Role::List, "Networks")
                    .track_focus(&self.networks_focus)
                    .max_h(px(380.))
                    .pr(px(14.))
                    .children(rows)
                    .children(empty)
                    .children(hidden),
            )
            .child(
                row()
                    .pt(px(8.))
                    .child(div().child(limits).on_prepaint(remember("all-limits"))),
            )
            .into_any_element()
    }

    fn network_line(
        &self,
        face: &Face,
        look: &Look,
        unit: SpeedUnit,
        running: bool,
        may_hide: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let inks = look.main;
        let speed = match (face.speed > 0.0, running) {
            (true, _) => format_speed(face.speed, unit),
            (false, true) => "Idle".to_owned(),
            (false, false) => "Paused".to_owned(),
        };
        let mut facts = Vec::new();
        if face.name != face.system_name {
            facts.push(face.system_name.clone());
        }
        if let Some(limit) = face.preference.speed_limit {
            facts.push(format!(
                "Limit {}",
                format_speed_limit(limit.get() as f64, unit)
            ));
        }
        if let Some(proxy) = face.preference.proxy.as_ref().filter(|proxy| proxy.enabled) {
            facts.push(format!("Proxy {}", proxy_name(proxy.kind)));
        }
        let usage = face.preference.data_limit.map(|limit| {
            let used = multi_streams_types::format::format_data_usage(face.used, limit.get());
            let period = period_name(face.preference.data_limit_period);
            let part = face.used as f32 / limit.get() as f32;
            (format!("{used} this {period}"), part)
        });
        if face.is_at_limit() {
            facts.push("Data limit reached".into());
        }
        let said = [
            vec![face.name.clone(), speed.clone()],
            facts.clone(),
            usage.iter().map(|(text, _)| text.clone()).collect(),
        ];
        let key = face.id.as_str().to_owned();
        let (id, name) = (face.id.clone(), face.name.clone());
        let id_for_limits = id.clone();
        let hide = (id.clone(), face.system_name.clone());
        let buttons = row()
            .flex_none()
            .child(
                div()
                    .child(
                        icon_button(
                            gpui_kit::SharedString::from(format!("limits-{key}")),
                            IconName::Gauge,
                            format!("{name} limits"),
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.networks_open = false;
                                this.open_settings(
                                    Page::Network(id_for_limits.clone()),
                                    window,
                                    cx,
                                );
                            },
                        )),
                    )
                    .on_prepaint(remember(format!("limits-{name}"))),
            )
            .child(
                div()
                    .child(
                        icon_button(
                            gpui_kit::SharedString::from(format!("edit-{key}")),
                            IconName::Pencil,
                            format!("Edit {name}"),
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.networks_open = false;
                                this.open_edit_network(id.clone(), window, cx);
                            },
                        )),
                    )
                    .on_prepaint(remember(format!("edit-{name}"))),
            )
            .child(
                div()
                    .child(
                        icon_button(
                            gpui_kit::SharedString::from(format!("hide-{key}")),
                            IconName::EyeOff,
                            if may_hide {
                                format!("Hide {name}")
                            } else {
                                format!("Hide {name}: the last network can’t be hidden")
                            },
                        )
                        .disabled(!may_hide)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                // This button goes away; Tab goes on from the list.
                                window.focus(&this.networks_focus, cx);
                                let (network, name) = hide.clone();
                                this.desk.update(cx, |desk, cx| {
                                    desk.set_hidden(network, Some(name), cx)
                                });
                            },
                        )),
                    )
                    .on_prepaint(remember(format!("hide-{name}"))),
            );
        let colour = inks.swatch(face.swatch);
        div()
            .id(gpui_kit::SharedString::from(format!("network-{key}")))
            .role(Role::ListItem)
            .aria_label(said.concat().join(", "))
            .flex()
            .items_center()
            .gap(px(10.))
            .py(px(6.))
            .border_b_1()
            .border_color(inks.line.opacity(0.7))
            .child(mark(look, colour))
            .child(
                column()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(face.name.clone()),
                    )
                    .children((!facts.is_empty()).then(|| soft(facts.join(" · "), look).truncate()))
                    .children(usage.map(|(text, part)| {
                        let full = if part >= 1.0 { look.bad } else { colour };
                        column()
                            .gap(px(3.))
                            .child(soft(text, look))
                            .child(crate::ui::bar(
                                &[(full, part)],
                                px(4.),
                                inks.empty,
                                look.radius,
                            ))
                    })),
            )
            .child(
                div()
                    .flex_none()
                    .font_family(look.figures)
                    .text_color(if face.speed > 0.0 {
                        inks.ink
                    } else {
                        inks.soft
                    })
                    .child(speed),
            )
            .child(buttons)
            .into_any_element()
    }

    fn hidden_line(&self, face: &Face, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let (id, name) = (face.id.clone(), face.name.clone());
        let show = Button::new(gpui_kit::SharedString::from(format!(
            "show-{}",
            id.as_str()
        )))
        .label("Show")
        .ghost()
        .small()
        .accessibility_label(format!("Show {name}"))
        .on_click(cx.listener(move |this, _, window, cx| {
            window.focus(&this.networks_focus, cx);
            this.desk
                .update(cx, |desk, cx| desk.set_hidden(id.clone(), None, cx));
        }));
        row()
            .id(gpui_kit::SharedString::from(format!(
                "hidden-{}",
                face.id.as_str()
            )))
            .role(Role::ListItem)
            .aria_label(format!("{name}, hidden"))
            .justify_between()
            .py(px(3.))
            .child(
                div()
                    .truncate()
                    .text_color(look.main.soft)
                    .child(name.clone()),
            )
            .child(
                div()
                    .child(show)
                    .on_prepaint(remember(format!("show-{name}"))),
            )
            .into_any_element()
    }

    fn header(
        &self,
        look: &Look,
        wide: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.desk.read(cx).chosen().is_empty() {
            return self.selection_bar(look, cx);
        }
        let search = div()
            .w(px(if wide { 260. } else { 190. }))
            .min_w(px(120.))
            .flex_shrink(1.)
            .child(
                Input::new(&self.search)
                    .aria_label("Search (Ctrl+F)")
                    .prefix(Icon::new(IconName::Search).text_color(look.main.soft))
                    .cleanable(true),
            )
            .on_prepaint(remember("search"));
        let schedule = self.desk.read(cx).schedule_message().map(|message| {
            icon_button(
                "schedule",
                IconName::CalendarClock,
                format!("Download schedule: {message}"),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_settings(Page::Schedule, window, cx);
            }))
        });
        let new = Button::new("new-download")
            .label("New download")
            .icon(IconName::Plus)
            .primary()
            .tooltip("New download (Ctrl+N)")
            .on_click(
                cx.listener(|this, _, window, cx| this.open_new_download(None, None, window, cx)),
            );
        let upload = Button::new("new-upload")
            .label("Upload")
            .icon(IconName::Upload)
            .outline()
            .accessibility_label("New upload")
            .tooltip("New upload (Ctrl+U)")
            .on_click(
                cx.listener(|this, _, window, cx| this.open_new_upload(Vec::new(), window, cx)),
            );
        row()
            .flex_none()
            .h(px(48.))
            .px(px(12.))
            .gap(px(8.))
            .child(search)
            .child(self.filter_control(look, wide, window, cx))
            .child(div().flex_1())
            .children(schedule)
            // Switchboard has them at its side already.
            .when(
                !(look.design == Design::Switchboard && is_wide(window)),
                |this| this.child(self.networks_button(cx)),
            )
            .child(
                div()
                    .flex_none()
                    .child(upload)
                    .on_prepaint(remember("new-upload")),
            )
            .child(
                div()
                    .flex_none()
                    .child(new)
                    .on_prepaint(remember("new-download")),
            )
            .into_any_element()
    }

    fn selection_bar(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let desk = self.desk.read(cx);
        let count = desk.chosen().len();
        let all: Vec<DownloadId> = desk.listing().ids().collect();
        let has_all = count == all.len();
        let targets = desk.targets();
        let working = targets.iter().any(|id| desk.working(*id).is_some());
        let (buttons, rest) = split_for_bar(offers(&desk.items(&targets)));
        let buttons = buttons.into_iter().map(
            |Offer {
                 action, targets, ..
             }| {
                let name = action.bar_label(targets.len());
                let button = Button::new(gpui_kit::SharedString::from(action.label()))
                    .label(name)
                    .disabled(working)
                    .when(action.is_destructive(), |this| this.danger())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let targets = targets.clone();
                        this.desk
                            .update(cx, |desk, cx| desk.run(action, targets, cx));
                    }));
                div()
                    .child(button)
                    .on_prepaint(remember(format!("bar-{}", action.label())))
            },
        );
        let buttons: Vec<_> = buttons.collect();
        let desk = self.desk.clone();
        let more = (!rest.is_empty()).then(|| {
            icon_button("more-actions", IconName::Ellipsis, "More actions")
                .dropdown_menu(move |menu, _, _| fill_menu(menu, &rest, &desk))
        });
        div()
            .id("selection")
            .role(Role::Toolbar)
            .aria_label(if working {
                "Selection, working"
            } else {
                "Selection"
            })
            .flex()
            .items_center()
            .flex_none()
            .h(px(48.))
            .px(px(12.))
            .gap(px(8.))
            .bg(look.chosen)
            .child(
                icon_button("deselect", IconName::X, "Deselect all").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.desk.update(cx, |desk, cx| desk.clear_ticks(cx));
                    },
                )),
            )
            .child(
                LiveRegion::new("selected-count", format!("{count} selected"))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(
                Button::new("select-all")
                    .label("Select all")
                    .ghost()
                    .disabled(has_all)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let all = all.clone();
                        this.desk
                            .update(cx, |desk, cx| desk.tick_all(all, true, cx));
                    })),
            )
            .child(div().flex_1())
            .children(buttons)
            .children(more)
            .on_prepaint(remember("selection"))
            .into_any_element()
    }

    /// What the engine wants to say.
    fn notices(&self, look: &Look, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let desk = self.desk.read(cx);
        let mut lines: Vec<AnyElement> = Vec::new();
        if desk.has_stopped() {
            let text = "Multi Streams has stopped working. Start it again to go on.";
            lines.push(crate::ui::failure("stopped", text, look));
        }
        let notices: Vec<_> = desk.state().notices.clone();
        let cannot_pin = !self.knows_no_pin
            && !desk.state().networks.can_pin
            && desk.faces().visible().count() > 1;
        let boxed = |line: AnyElement| {
            row()
                .flex_none()
                .px(px(14.))
                .py(px(6.))
                .gap(px(10.))
                .border_b_1()
                .border_color(look.main.line)
                .bg(look.main.surface)
                .child(line)
        };
        let mut shown: Vec<AnyElement> = lines
            .into_iter()
            .map(|line| boxed(line).into_any_element())
            .collect();
        if cannot_pin {
            let words = LiveRegion::new("cannot-pin", CANNOT_PIN).flex_1().min_w_0();
            let read = Button::new("cannot-pin-read")
                .label("Got it")
                .outline()
                .small()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.knows_no_pin = true;
                    cx.notify();
                }));
            shown.push(
                boxed(words.into_any_element())
                    .child(div().child(read).on_prepaint(remember("cannot-pin-read")))
                    .into_any_element(),
            );
        }
        // One that waits to be told something is easily missed in a long list.
        let asking = self.desk.read(cx).asking();
        let asking = asking.and_then(|item| {
            let title = crate::uploads::question_title(&item.question()?.kind);
            Some((item.id(), format!("{}: {title}.", item.name())))
        });
        shown.extend(asking.map(|(id, text)| {
            let words = LiveRegion::new("asking", text)
                .flex_1()
                .min_w_0()
                .truncate();
            let answer = Button::new("asking-answer")
                .label("Answer")
                .outline()
                .small()
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.desk.update(cx, |desk, cx| desk.show(id, cx));
                    this.open_question(id, window, cx);
                }));
            boxed(words.into_any_element())
                .child(div().child(answer).on_prepaint(remember("asking-answer")))
                .into_any_element()
        }));
        shown.extend(notices.into_iter().map(|notice| {
            let id = notice.id;
            let text = crate::item::plain(&notice.text);
            let words = LiveRegion::new(("notice", id.0), text).flex_1().min_w_0();
            boxed(words.into_any_element())
                .child(
                    icon_button(("dismiss-notice", id.0), IconName::X, "Dismiss").on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.desk.update(cx, |desk, cx| desk.dismiss_notice(id, cx));
                        }),
                    ),
                )
                .into_any_element()
        }));
        shown
    }

    // --- below ----------------------------------------------------------------------------------

    fn status_bar(&self, look: &Look, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let desk = self.desk.read(cx);
        let inks = look.main;
        let settings = desk.settings();
        let (slow, unit) = (settings.slow_mode, settings.speed_unit);
        let slow_speed = format_speed_limit(settings.slow_mode_speed.get() as f64, unit);
        let waiting = desk
            .state()
            .downloads
            .iter()
            .filter(|held| matches!(held.info.status, DownloadStatus::Queued { .. }))
            .count();
        let mut words = Vec::new();
        words.extend(
            desk.free()
                .map(|free| format!("{} free", format_bytes(free as f64))),
        );
        if waiting > 0 {
            words.push(format!("{waiting} waiting"));
        }
        words.extend(desk.schedule_message());
        let units = Picker {
            id: "units",
            name: "Speed units".into(),
            focus: self.unit_focus.clone(),
            choices: vec![
                Choice::new("MB/s", unit == SpeedUnit::Bytes).named("Megabytes per second"),
                Choice::new("Mbps", unit == SpeedUnit::Bits).named("Megabits per second"),
            ],
            enabled: true,
        };
        let for_units = self.desk.clone();
        let units = picker(units, look, &inks, window, cx, move |index, _, cx| {
            let unit = [SpeedUnit::Bytes, SpeedUnit::Bits][index];
            let patch = SettingsPatch {
                speed_unit: Some(unit),
                ..SettingsPatch::default()
            };
            for_units.update(cx, |desk, cx| desk.change(patch, cx));
        });
        let (icon, name, theme) = if look.dark {
            (IconName::Sun, "Switch to light theme", Theme::Light)
        } else {
            (IconName::Moon, "Switch to dark theme", Theme::Dark)
        };
        row()
            .flex_none()
            .h(px(38.))
            .px(px(14.))
            .gap(px(10.))
            .text_size(look.small)
            .text_color(inks.soft)
            .border_t_1()
            .border_color(inks.line)
            .bg(inks.surface)
            .child(div().flex_1().min_w_0().truncate().child(words.join(" · ")))
            .child(
                div()
                    .child(
                        Switch::new("slow-mode")
                            .label("Slow mode")
                            .small()
                            .checked(slow)
                            .tooltip(format!("Limit the speed to {slow_speed}"))
                            .on_change(cx.listener(|this, on: &bool, _, cx| {
                                let patch = SettingsPatch {
                                    slow_mode: Some(*on),
                                    ..SettingsPatch::default()
                                };
                                this.desk.update(cx, |desk, cx| desk.change(patch, cx));
                            })),
                    )
                    .on_prepaint(remember("slow-mode")),
            )
            .child(units)
            .child(
                div()
                    .child(icon_button("theme", icon, name).on_click(cx.listener(
                        move |this, _, _, cx| {
                            let patch = SettingsPatch {
                                theme: Some(Some(theme)),
                                ..SettingsPatch::default()
                            };
                            this.desk.update(cx, |desk, cx| desk.change(patch, cx));
                        },
                    )))
                    .on_prepaint(remember("theme")),
            )
            .child(
                div()
                    .child(
                        icon_button("settings", IconName::Settings, "Settings (Ctrl+,)").on_click(
                            cx.listener(|this, _, window, cx| {
                                this.open_settings(Page::All, window, cx);
                            }),
                        ),
                    )
                    .on_prepaint(remember("settings")),
            )
            .into_any_element()
    }

    /// "Multi Streams — 42%", after the download on show.
    fn window_title(&self, wide: bool, cx: &App) -> String {
        let desk = self.desk.read(cx);
        let item = desk.current_item().filter(|_| wide || self.details_open);
        let Some(item) = item.filter(|item| item.is_unfinished()) else {
            return "Multi Streams".into();
        };
        let percent = item.percent().map(|percent| format!("{percent}%"));
        match (item.status(), percent) {
            (DownloadStatus::Downloading, Some(percent)) => format!("Multi Streams — {percent}"),
            (DownloadStatus::Downloading, None) => {
                format!("Multi Streams — {}", item.state_word().to_lowercase())
            }
            (_, Some(percent)) => format!("Multi Streams — {} ({percent})", item.state_word()),
            (_, None) => format!("Multi Streams — {}", item.state_word()),
        }
    }

    // --- the three layouts ----------------------------------------------------------------------

    /// Above the current download, the way back to the list where only one of them fits.
    fn back_button(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_none()
            .child(
                Button::new("back")
                    .label("Back to the list")
                    .icon(IconName::ArrowLeft)
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, window, cx| this.show_list(window, cx))),
            )
            .on_prepaint(remember("back"))
            .into_any_element()
    }

    fn small(&mut self, look: &Look, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.shows_only_details(window, cx) {
            let name = self.desk.read(cx).current_item().map(|item| item.name());
            return column()
                .id("small-details")
                .role(Role::Group)
                .aria_label(format!("Details of {}", name.unwrap_or_default()))
                .track_focus(&self.details_focus)
                .flex_1()
                .min_h_0()
                .bg(look.main.surface)
                .child(row().flex_none().p(px(8.)).child(self.back_button(cx)))
                .child(
                    scroller("details")
                        .flex_1()
                        .min_h_0()
                        .px(px(18.))
                        .pb(px(18.))
                        .child(self.details_column(look, window, cx)),
                )
                .into_any_element();
        }
        let width = window.viewport_size().width.as_f32();
        column()
            .flex_1()
            .min_h_0()
            .bg(look.main.surface)
            .child(self.header(look, false, window, cx))
            .child(self.list(look, width, window, cx))
            .into_any_element()
    }

    fn harbour(&mut self, look: &Look, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let inks = look.main;
        let card = || {
            column()
                .bg(inks.surface)
                .border_1()
                .border_color(inks.line)
                .rounded(look.radius)
                .overflow_hidden()
        };
        let list = card()
            .flex_1()
            .min_h_0()
            .child(self.header(look, true, window, cx))
            .child(self.list(look, window.viewport_size().width.as_f32(), window, cx));
        let details = self.desk.read(cx).current_item().is_some().then(|| {
            card()
                .flex_none()
                .h(px(404.))
                .p(px(16.))
                .child(self.details_across(look, window, cx))
        });
        column()
            .flex_1()
            .min_h_0()
            .p(px(14.))
            .gap(px(12.))
            .child(list)
            .children(details)
            .into_any_element()
    }

    fn switchboard(
        &mut self,
        look: &Look,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let inks = look.main;
        let desk = self.desk.read(cx);
        let running = desk.state().downloads.iter();
        let total: f64 = running
            .filter(|held| held.info.status == DownloadStatus::Downloading)
            .map(|held| held.info.speed)
            .sum();
        let total = format_speed(total, desk.unit());
        let left = column()
            .w(px(SIDES.0))
            .flex_none()
            .bg(inks.surface)
            .border_r_1()
            .border_color(inks.line)
            .child(
                column()
                    .p(px(14.))
                    .gap(px(4.))
                    .border_b_1()
                    .border_color(inks.line)
                    .child(caption("Total speed", look, &inks))
                    .child(
                        div()
                            .font_family(look.figures)
                            .text_size(px(24.))
                            .child(total),
                    ),
            )
            .child(
                scroller("side-networks")
                    .flex_1()
                    .min_h_0()
                    .p(px(14.))
                    .child(self.networks_menu(cx)),
            );
        let has_item = self.desk.read(cx).current_item().is_some();
        let sides = SIDES.0 + if has_item { SIDES.1 } else { 0. };
        let width = window.viewport_size().width.as_f32() - sides;
        let middle = column()
            .flex_1()
            .min_w_0()
            .bg(inks.surface)
            .child(self.header(look, false, window, cx))
            .child(self.list(look, width, window, cx));
        let right = has_item.then(|| {
            scroller("details")
                .w(px(SIDES.1))
                .flex_none()
                .p(px(14.))
                .bg(inks.surface)
                .border_l_1()
                .border_color(inks.line)
                .child(self.details_column(look, window, cx))
        });
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .child(left)
            .child(middle)
            .children(right)
            .into_any_element()
    }

    fn skyline(&mut self, look: &Look, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let inks = look.main;
        let has_item = self.desk.read(cx).current_item().is_some();
        let hero = has_item.then(|| self.details_band(look, window, cx));
        let list = column()
            .flex_1()
            .min_w_0()
            .p(px(6.))
            .rounded(look.radius)
            .bg(inks.surface)
            .child(self.header(look, false, window, cx))
            .child(self.list(look, window.viewport_size().width.as_f32(), window, cx));
        let side = has_item.then(|| {
            scroller("side")
                .w(px(372.))
                .flex_none()
                .px(px(18.))
                .py(px(14.))
                .rounded(look.radius)
                .bg(inks.surface)
                .child(self.details_side(look, cx))
        });
        column()
            .flex_1()
            .min_h_0()
            .children(hero)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p(px(14.))
                    .flex()
                    .gap(px(14.))
                    .child(list)
                    .children(side),
            )
            .into_any_element()
    }
}

/// Fills a menu with what can be done, a line between the groups.
pub(crate) fn fill_menu(
    menu: gpui_kit::component::menu::PopupMenu,
    groups: &[Vec<Offer>],
    desk: &Entity<Desk>,
) -> gpui_kit::component::menu::PopupMenu {
    let mut menu = menu;
    for (index, group) in groups.iter().enumerate() {
        if index > 0 {
            menu = menu.separator();
        }
        for Offer {
            action,
            targets,
            noun,
        } in group
        {
            let (action, targets, desk) = (*action, targets.clone(), desk.clone());
            let item = PopupMenuItem::new(action.menu_label(targets.len(), noun));
            let item = if action.is_destructive() {
                item.danger()
            } else {
                item
            };
            menu = menu.item(item.on_click(move |_, _, cx| {
                let targets = targets.clone();
                desk.update(cx, |desk, cx| desk.run(action, targets, cx));
            }));
        }
    }
    menu
}

/// What Switchboard has left and right of the list.
const SIDES: (f32, f32) = (300., 364.);

/// Whether the list and the details fit next to each other.
fn is_wide(window: &Window) -> bool {
    let size = window.viewport_size();
    size.width >= px(1120.) && size.height >= px(700.)
}

/// Files dragged in from Explorer find no part of the window while the last thing used was a key:
/// GPUI then takes the pointer for hidden, and a drag doesn't tell it otherwise. A move does.
fn wakes_for_files() -> impl IntoElement {
    let listen = |_, (), window: &mut Window, _: &mut App| {
        window.on_mouse_event(|moved: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture
                && cx.has_active_drag()
                && window.last_input_was_keyboard()
            {
                let moved = moved.clone();
                window.defer(cx, move |window, cx| {
                    window.dispatch_event(PlatformInput::MouseMove(moved), cx);
                });
            }
        });
    };
    canvas(|_, _, _| (), listen).absolute().size_0()
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        if self.has_link_to_open(window, cx) {
            cx.defer_in(window, |shell, window, cx| shell.follow(window, cx));
        }
        let wide = is_wide(window);
        let title = self.window_title(wide, cx);
        if self.title != title {
            window.set_window_title(&title);
            self.title = title;
        }
        let body = match look.design {
            _ if !wide => self.small(&look, window, cx),
            Design::Harbour => self.harbour(&look, window, cx),
            Design::Switchboard => self.switchboard(&look, window, cx),
            Design::Skyline => self.skyline(&look, window, cx),
        };
        let news = self.desk.read(cx).news().unwrap_or_default().to_owned();
        let is_behind = window.has_active_dialog(cx);
        div()
            .id("window")
            .role(Role::Application)
            .aria_label("Multi Streams")
            // Behind a dialog nothing can be clicked, so a screen reader mustn't find it either.
            .a11y_synthetic_children(move |tree| {
                if is_behind {
                    tree.parent_node().set_hidden();
                }
            })
            .size_full()
            .flex()
            .flex_col()
            .bg(look.page)
            .text_color(look.main.ink)
            .text_size(look.text)
            .font_family(look.font)
            .on_key_down(cx.listener(Self::key))
            .child(wakes_for_files())
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(look.chosen))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.open_new_upload(paths.paths().to_vec(), window, cx);
            }))
            .children(self.notices(&look, cx))
            .child(body)
            .child(self.status_bar(&look, window, cx))
            // Read aloud here; shown next to the speed it is about.
            .child(
                LiveRegion::new("news", news)
                    .absolute()
                    .size_0()
                    .overflow_hidden(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_never_has_to_be_larger_than_its_screen() {
        let screen = |width: f32, height: f32| Some(size(px(width), px(height)));
        let usual = size(px(SMALLEST.0), px(SMALLEST.1));
        assert_eq!(smallest(screen(1920., 1032.)), usual);
        assert_eq!(smallest(None), usual);
        // 1920x1080 at 200%, less the taskbar.
        let small = smallest(screen(960., 492.));
        assert_eq!(small, size(px(720.), px(452.)));
        // What it opens with fits as well, and isn't below the smallest.
        let first = fitting(size(px(1280.), px(840.)), screen(960., 492.));
        assert_eq!(first, size(px(944.), px(452.)));
        // Nonsense from a screen leaves something to use.
        assert_eq!(smallest(screen(0., 0.)), size(px(320.), px(320.)));
    }
}
