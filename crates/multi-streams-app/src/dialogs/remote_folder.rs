//! Looking through the folders of a server, to pick the one that files go to. It shows and makes
//! folders; it never deletes or renames anything.

use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, ThemeStyled as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, FontWeight, KeyDownEvent, Role,
    ScrollStrategy, SharedString, UniformListScrollHandle, Window, div, px, uniform_list,
};
use multi_streams_types::engine::Command;
use multi_streams_types::format::{format_bytes, format_when};
use multi_streams_types::ids::ServerId;
use multi_streams_types::remote::{
    EntryKind, Listing, RemoteEntry, RemoteName, RemotePath, ServerPlace,
};

use super::{found, labelled, room_for_parts};
use crate::desk::Desk;
use crate::item::plain;
use crate::ui::{
    column, failure, icon_button, look, note, remember, row, said, soft_said, warning,
};

/// What the form it is in is told.
pub enum Picked {
    Folder(RemotePath),
    /// Back without a choice.
    Nothing,
}

enum Phase {
    Loading,
    Ready(Listing),
    Failed(String),
}

pub struct RemoteFolder {
    desk: Entity<Desk>,
    server: ServerId,
    folder: RemotePath,
    phase: Phase,
    /// Which question is the current one. Answers to older ones are dropped.
    number: u64,
    /// The row the keyboard is on.
    at: usize,
    list_focus: FocusHandle,
    scroll: UniformListScrollHandle,
    new_folder: Option<Entity<InputState>>,
    busy: bool,
    error: Option<String>,
}

impl EventEmitter<Picked> for RemoteFolder {}

/// Folders first, then by name as people read it.
fn sorted(mut listing: Listing) -> Listing {
    listing.entries.sort_by_cached_key(|entry| {
        let name = entry.name.text().to_lowercase();
        (entry.kind != EntryKind::Folder, name)
    });
    listing
}

impl RemoteFolder {
    pub fn new(
        desk: Entity<Desk>,
        server: ServerId,
        folder: RemotePath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            desk,
            server,
            folder: folder.clone(),
            phase: Phase::Loading,
            number: 0,
            at: 0,
            list_focus: cx.focus_handle().tab_stop(true),
            scroll: UniformListScrollHandle::new(),
            new_folder: None,
            busy: false,
            error: None,
        };
        window.focus(&this.list_focus, cx);
        this.go_to(folder, cx);
        this
    }

    fn go_to(&mut self, folder: RemotePath, cx: &mut Context<Self>) {
        self.number += 1;
        let number = self.number;
        self.folder = folder.clone();
        self.phase = Phase::Loading;
        self.at = 0;
        self.error = None;
        cx.notify();
        let place = ServerPlace {
            server: self.server,
            folder,
            network: None,
        };
        let answer = self.desk.read(cx).parts().engine.list_remote(place);
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                if this.number != number {
                    return;
                }
                this.phase = match answer {
                    Ok(listing) => Phase::Ready(sorted(listing)),
                    Err(error) => Phase::Failed(plain(error.user_text())),
                };
                this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            });
        })
        .detach();
    }

    fn entries(&self) -> &[RemoteEntry] {
        match &self.phase {
            Phase::Ready(listing) => &listing.entries,
            _ => &[],
        }
    }

    fn open_entry(&mut self, at: usize, cx: &mut Context<Self>) {
        let entry = self.entries().get(at);
        let Some(entry) = entry.filter(|entry| entry.kind == EntryKind::Folder) else {
            return;
        };
        let folder = self.folder.join(entry.name.clone());
        self.go_to(folder, cx);
    }

    fn up(&mut self, cx: &mut Context<Self>) {
        if let Some(parent) = self.folder.parent() {
            self.go_to(parent, cx);
        }
    }

    pub fn use_it(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.new_folder.is_some() {
            self.make(window, cx);
        } else if matches!(self.phase, Phase::Ready(_)) {
            cx.emit(Picked::Folder(self.folder.clone()));
        }
    }

    fn ask_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let field = cx.new(|cx| InputState::new(window, cx).placeholder("Name of the folder"));
        field.update(cx, |field, cx| field.focus(window, cx));
        self.new_folder = Some(field);
        self.error = None;
        cx.notify();
    }

    fn make(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = &self.new_folder else {
            return;
        };
        let typed = field.read(cx).value().trim().to_owned();
        let Some(name) = RemoteName::new(typed) else {
            self.error = Some("A folder’s name can’t be empty or have / or \\ in it.".into());
            cx.notify();
            return;
        };
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
        self.error = None;
        cx.notify();
        let folder = self.folder.join(name);
        let command = Command::MakeRemoteFolder(ServerPlace {
            server: self.server,
            folder: folder.clone(),
            network: None,
        });
        let answer = self.desk.read(cx).parts().engine.send(command);
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match answer {
                    Ok(_) => {
                        this.new_folder = None;
                        // The field that had the keyboard is gone.
                        window.focus(&this.list_focus, cx);
                        this.go_to(folder, cx);
                    }
                    Err(error) => this.error = Some(plain(error.user_text())),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.list_focus.is_focused(window) || event.keystroke.modifiers.modified() {
            return;
        }
        let last = self.entries().len().saturating_sub(1);
        match event.keystroke.key.as_str() {
            "down" => self.at = (self.at + 1).min(last),
            "up" => self.at = self.at.saturating_sub(1),
            "pagedown" => self.at = (self.at + 8).min(last),
            "pageup" => self.at = self.at.saturating_sub(8),
            "home" => self.at = 0,
            "end" => self.at = last,
            "enter" | "right" => {
                // Not also the button that uses the folder.
                window.prevent_default();
                self.open_entry(self.at, cx);
            }
            "backspace" | "left" => self.up(cx),
            _ => return,
        }
        self.scroll.scroll_to_item(self.at, ScrollStrategy::Nearest);
        cx.stop_propagation();
        cx.notify();
    }

    fn entry_row(&self, at: usize, has_focus: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let look = look(cx);
        let count = self.entries().len();
        let entry = self.entries().get(at)?;
        let desk = self.desk.read(cx);
        let now = desk.now();
        let is_folder = entry.kind == EntryKind::Folder;
        let name = plain(&entry.name.text());
        let mut facts = Vec::new();
        match entry.kind {
            EntryKind::File => {
                facts.extend(entry.size.map(|size| format_bytes(size as f64)));
            }
            EntryKind::Folder => facts.push("Folder".into()),
            EntryKind::Other => facts.push("Not a file".into()),
        }
        facts.extend(
            entry
                .modified
                .map(|at| format_when(at, now.wall, now.zone, now.style)),
        );
        let facts = facts.join(" · ");
        let is_current = at == self.at;
        let icon = if is_folder {
            IconName::Folder
        } else {
            IconName::File
        };
        Some(
            row()
                .id(("entry", at))
                .role(Role::ListBoxOption)
                .aria_label(format!("{name}, {facts}"))
                .aria_position_in_set(at + 1)
                .aria_size_of_set(count)
                .when(is_current && has_focus, |this| {
                    this.aria_active_descendant()
                })
                .h(px(30.))
                .w_full()
                .px(px(10.))
                .gap(px(8.))
                .when(is_current, |this| this.bg(look.chosen))
                .when(is_folder, |this| {
                    this.cursor_pointer().hover(|this| this.bg(look.hover))
                })
                .when(!is_folder, |this| this.text_color(look.main.soft))
                .child(Icon::new(icon).text_color(look.main.soft))
                .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                .child(
                    div()
                        .flex_none()
                        .text_size(look.small)
                        .text_color(look.main.soft)
                        .child(facts),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.list_focus, cx);
                    this.at = at;
                    this.open_entry(at, cx);
                    cx.notify();
                }))
                .on_prepaint(remember(format!("entry-{name}")))
                .into_any_element(),
        )
    }

    fn list(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let look = look(cx);
        let shows_focus = self.list_focus.is_focused(window) && window.last_input_was_keyboard();
        let this = cx.entity().downgrade();
        let count = self.entries().len();
        let inside = match &self.phase {
            Phase::Loading => note("remote-state", "Looking…", &look),
            Phase::Failed(why) => {
                let again = Button::new("list-again")
                    .label("Try again")
                    .outline()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        let folder = this.folder.clone();
                        this.go_to(folder, cx);
                    }));
                column()
                    .gap(px(8.))
                    .child(failure("remote-state", why, &look))
                    .child(row().child(found("list-again", again)))
                    .into_any_element()
            }
            Phase::Ready(listing) if listing.entries.is_empty() => {
                note("remote-state", "This folder is empty.", &look)
            }
            Phase::Ready(_) => uniform_list("remote-rows", count, move |range, window, cx| {
                let made = this.update(cx, |this, cx| {
                    let has_focus = this.list_focus.is_focused(window);
                    range
                        .filter_map(|at| this.entry_row(at, has_focus, cx))
                        .collect()
                });
                made.unwrap_or_default()
            })
            .track_scroll(&self.scroll)
            .size_full()
            .into_any_element(),
        };
        // What it is for and the folder's name are always there.
        let extras = [true, self.new_folder.is_some(), self.error.is_some()];
        let extras = extras.into_iter().filter(|there| *there).count();
        div()
            .id("remote-list")
            .role(Role::ListBox)
            .aria_label(format!("Files in {}", plain(&self.folder.to_string())))
            .track_focus(&self.list_focus)
            .tab_stop(true)
            .on_key_down(cx.listener(Self::key))
            .relative()
            .h(room_for_parts(250., extras, window))
            .w_full()
            .rounded(look.radius)
            .border_1()
            .border_color(look.main.line)
            .when(count == 0, |this| this.p(px(12.)))
            .child(inside)
            .when(shows_focus, |this| this.focus_ring_style(window, cx))
            .on_prepaint(remember("remote-list"))
            .into_any_element()
    }
}

impl Render for RemoteFolder {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let is_ready = matches!(self.phase, Phase::Ready(_));
        let desk = self.desk.read(cx);
        let server = desk.server(self.server);
        let server = server.map_or_else(String::new, |server| plain(&server.name));
        let up = icon_button("folder-up", IconName::FolderUp, "Up to the folder above")
            .disabled(self.folder.parent().is_none())
            .on_click(cx.listener(|this, _, _, cx| this.up(cx)));
        let make = Button::new("new-folder")
            .label("New folder")
            .icon(IconName::FolderPlus)
            .outline()
            .small()
            .disabled(!is_ready || self.new_folder.is_some())
            .on_click(cx.listener(|this, _, window, cx| this.ask_name(window, cx)));
        let naming = self.new_folder.as_ref().map(|field| {
            let create = Button::new("create-folder")
                .label("Create")
                .primary()
                .loading(self.busy)
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| this.make(window, cx)));
            let drop = Button::new("no-folder")
                .label("Cancel")
                .outline()
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.new_folder = None;
                    this.error = None;
                    window.focus(&this.list_focus, cx);
                    cx.notify();
                }));
            labelled(
                "New folder",
                row()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(field).aria_label("Name of the new folder"))
                            .on_prepaint(remember("folder-name")),
                    )
                    .child(found("no-folder", drop))
                    .child(found("create-folder", create)),
                &look,
            )
        });
        let hints = match &self.phase {
            Phase::Ready(listing) => {
                let mut hints = Vec::new();
                if listing.is_cut {
                    hints.push("There is more in this folder than can be shown.".to_owned());
                }
                if listing.skipped > 0 {
                    hints.push(format!(
                        "{} aren’t shown, as their names can’t be used.",
                        crate::uploads::files_text(listing.skipped)
                    ));
                }
                hints
            }
            _ => Vec::new(),
        };
        let back = Button::new("no-remote-folder")
            .label("Back")
            .outline()
            .on_click(cx.listener(|_, _, _, cx| cx.emit(Picked::Nothing)));
        let go = Button::new("use-folder")
            .label("Use this folder")
            .primary()
            .disabled(!is_ready || self.new_folder.is_some())
            .on_click(cx.listener(|this, _, window, cx| this.use_it(window, cx)));
        column()
            .gap(px(10.))
            .child(soft_said(
                format!("Pick the folder on {server} that the files go to."),
                &look,
            ))
            .child(
                row()
                    .gap(px(8.))
                    .child(found("folder-up", up))
                    .child(
                        said(SharedString::from(plain(&self.folder.to_string())))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(found("new-folder", make)),
            )
            .children(naming)
            .child(self.list(window, cx))
            .children((!hints.is_empty()).then(|| warning("remote-hints", hints.join(" "), &look)))
            .children(
                self.error
                    .as_ref()
                    .map(|error| failure("remote-error", error, &look)),
            )
            .child(
                row()
                    .justify_end()
                    .gap(px(8.))
                    .child(found("no-remote-folder", back))
                    .child(found("use-folder", go)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_come_first_and_names_as_people_read_them() {
        let entry = |name: &str, kind| RemoteEntry {
            name: RemoteName::new(name).unwrap(),
            kind,
            size: None,
            modified: None,
        };
        let listing = sorted(Listing {
            entries: vec![
                entry("b.pkg", EntryKind::File),
                entry("Zelda", EntryKind::Folder),
                entry("A.pkg", EntryKind::File),
                entry("app", EntryKind::Folder),
            ],
            ..Listing::default()
        });
        let names: Vec<_> = listing
            .entries
            .iter()
            .map(|entry| entry.name.text().into_owned())
            .collect();
        assert_eq!(names, ["app", "Zelda", "A.pkg", "b.pkg"]);
    }
}
