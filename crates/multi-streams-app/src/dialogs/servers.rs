//! The servers in Settings. Each change goes to the engine at once, as uploads use them.

use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, FocusHandle, Role, Window, div, px};
use multi_streams_types::engine::{Command, ServersCommand};
use multi_streams_types::ids::ServerId;
use multi_streams_types::remote::{FilesAtOnce, RemotePath, ServerTest, ServerView};

use super::server_fields::{FIRST_FOLDER, ServerFields};
use super::{found, labelled};
use crate::desk::Desk;
use crate::item::plain;
use crate::look::Look;
use crate::ui::{
    Choice, Picker, column, failure, icon_button, look, note, picker, remember, row, soft,
    soft_said, warning,
};
use crate::uploads::{
    OPEN_SERVER, address_text, files_choices, files_word, resume_text, software_text,
    unreached_text,
};

struct Editing {
    fields: ServerFields,
    folder: Entity<InputState>,
    files_at_once: FilesAtOnce,
    /// All of it as it was at first.
    before: (Vec<String>, FilesAtOnce),
}

impl Editing {
    fn typed(&self, cx: &App) -> (Vec<String>, FilesAtOnce) {
        let mut typed = self.fields.typed(cx);
        typed.push(self.folder.read(cx).value().to_string());
        (typed, self.files_at_once)
    }
}

/// What needs a second click.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sure {
    Remove(ServerId),
    TestUploads(ServerId),
}

pub struct ServersPage {
    desk: Entity<Desk>,
    editing: Option<Editing>,
    sure: Option<Sure>,
    /// The one that is spoken with now.
    busy: Option<Option<ServerId>>,
    /// What was last found out, and about which.
    said: Option<(Option<ServerId>, Result<String, String>)>,
    files_focus: FocusHandle,
    home: FocusHandle,
}

fn found_out(test: &ServerTest, tried_writing: bool) -> String {
    let mut parts = vec![format!("Connected to {}.", software_text(&test.greeting))];
    if tried_writing {
        parts.push("A small file was sent, read back and deleted.".into());
    }
    parts.push(resume_text(test.resume).into());
    if test.is_open {
        parts.push(OPEN_SERVER.into());
    }
    parts.join(" ")
}

impl ServersPage {
    pub fn new(desk: Entity<Desk>, cx: &mut Context<Self>) -> Self {
        cx.observe(&desk, |_, _, cx| cx.notify()).detach();
        Self {
            desk,
            editing: None,
            sure: None,
            busy: None,
            said: None,
            files_focus: cx.focus_handle().tab_stop(true),
            home: cx.focus_handle(),
        }
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    /// Whether something was typed or changed for a server, and not saved.
    pub fn has_unsaved(&self, cx: &App) -> bool {
        let editing = self.editing.as_ref();
        editing.is_some_and(|editing| editing.typed(cx) != editing.before)
    }

    /// Says so, where it can be seen.
    pub fn remind(&mut self, cx: &mut Context<Self>) {
        if let Some(editing) = &self.editing {
            let text = "This server isn’t saved yet. Save it, or go back to all servers.";
            self.said = Some((editing.fields.id, Err(text.into())));
            cx.notify();
        }
    }

    /// Whether what is typed for a server can be saved now.
    pub fn may_save(&self, cx: &App) -> bool {
        let host = self.editing.as_ref();
        self.busy.is_none() && host.is_some_and(|one| one.fields.typed_host(cx).is_some())
    }

    fn edit(&mut self, id: Option<ServerId>, window: &mut Window, cx: &mut Context<Self>) {
        let old = id.and_then(|id| self.desk.read(cx).server(id).cloned());
        let folder = old
            .as_ref()
            .map_or(FIRST_FOLDER.to_owned(), |old| old.start_folder.to_string());
        let folder = cx.new(|cx| InputState::new(window, cx).default_value(folder));
        cx.observe(&folder, |_, _, cx| cx.notify()).detach();
        let fields = ServerFields::new(old.as_ref(), window, cx);
        fields.host.update(cx, |host, cx| host.focus(window, cx));
        let mut editing = Editing {
            fields,
            folder,
            files_at_once: old.map_or(FilesAtOnce::Auto, |old| old.files_at_once),
            before: Default::default(),
        };
        editing.before = editing.typed(cx);
        self.editing = Some(editing);
        self.sure = None;
        self.said = None;
        cx.notify();
    }

    fn leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = None;
        window.focus(&self.home, cx);
        cx.notify();
    }

    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.as_ref().filter(|_| self.busy.is_none()) else {
            return;
        };
        let id = editing.fields.id;
        let typed = editing.folder.read(cx).value().replace('\\', "/");
        let draft = RemotePath::parse(typed.trim())
            .map_err(|error| plain(error.user_text()))
            .and_then(|folder| {
                let draft = editing.fields.draft(folder, editing.files_at_once, cx);
                draft.map_err(str::to_owned)
            });
        let draft = match draft {
            Ok(draft) => draft,
            Err(why) => {
                self.said = Some((id, Err(why)));
                cx.notify();
                return;
            }
        };
        self.busy = Some(id);
        self.said = None;
        cx.notify();
        let answer = self.desk.read(cx).parts().engine.save_server(id, draft);
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = None;
                match answer {
                    Ok(id) => {
                        this.said = Some((Some(id), Ok("Saved.".into())));
                        this.leave(window, cx);
                    }
                    Err(error) => this.said = Some((id, Err(plain(error.user_text())))),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn remove(&mut self, id: ServerId, window: &mut Window, cx: &mut Context<Self>) {
        self.sure = None;
        self.busy = Some(Some(id));
        window.focus(&self.home, cx);
        cx.notify();
        let command = Command::Servers(ServersCommand::Remove(id));
        let answer = self.desk.read(cx).parts().engine.send(command);
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                this.said = answer
                    .err()
                    .map(|error| (Some(id), Err(plain(error.user_text()))));
                cx.notify();
            });
        })
        .detach();
    }

    fn test(&mut self, id: ServerId, write: bool, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.sure = None;
        self.said = None;
        let server = self.desk.read(cx).server(id);
        let address = server.map(|server| server.address.clone());
        let folder = server.map(|server| server.start_folder.clone());
        self.busy = Some(Some(id));
        cx.notify();
        let engine = &self.desk.read(cx).parts().engine;
        let answer = engine.test_server(id, folder.filter(|_| write));
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                let text = match &answer {
                    Ok(test) => Ok(found_out(test, write)),
                    Err(error) => Err(match &address {
                        Some(address) => unreached_text(error, address),
                        None => plain(error.user_text()),
                    }),
                };
                this.said = Some((Some(id), text));
                cx.notify();
            });
        })
        .detach();
    }

    // --- drawing --------------------------------------------------------------------------------

    fn answer(&self, id: Option<ServerId>, look: &Look) -> Option<AnyElement> {
        let (about, text) = self.said.as_ref()?;
        if *about != id {
            return None;
        }
        Some(match text {
            Ok(text) => note("server-said", text.clone(), look),
            Err(why) => failure("server-said", why, look),
        })
    }

    fn server_row(&self, server: &ServerView, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let id = server.id;
        let name = plain(&server.name);
        let address = address_text(server);
        let folder = plain(&server.start_folder.to_string());
        let mut facts = vec![address, folder];
        if !server.address.user.is_empty() {
            facts.push(format!("User {}", plain(&server.address.user)));
        }
        if server.has_password {
            facts.push("Password saved".into());
        }
        let facts = facts.join(" · ");
        let is_busy = self.busy == Some(Some(id));
        let key = |part: &str| gpui_kit::SharedString::from(format!("{part}-{id}"));
        let test = Button::new(key("test"))
            .label("Test")
            .outline()
            .small()
            .accessibility_label(format!("Test the connection to {name}"))
            .loading(is_busy)
            .disabled(self.busy.is_some())
            .on_click(cx.listener(move |this, _, _, cx| this.test(id, false, cx)));
        let edit = icon_button(key("edit"), IconName::Pencil, format!("Edit {name}"))
            .disabled(self.busy.is_some())
            .on_click(cx.listener(move |this, _, window, cx| this.edit(Some(id), window, cx)));
        let remove = icon_button(key("remove"), IconName::X, format!("Remove {name}"))
            .disabled(self.busy.is_some())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.sure = Some(Sure::Remove(id));
                cx.notify();
            }));
        let test_uploads = Button::new(key("test-uploads"))
            .label("Test uploads")
            .ghost()
            .small()
            .accessibility_label(format!("Test uploads to {name}"))
            .disabled(self.busy.is_some())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.sure = Some(Sure::TestUploads(id));
                cx.notify();
            }));
        let sure = match self.sure {
            Some(Sure::Remove(at)) if at == id => Some((
                format!(
                    "Remove {name} from Multi Streams? Its saved password goes too. Nothing on the server \
                     changes, and uploads to it stay in the list."
                ),
                "Remove server",
            )),
            Some(Sure::TestUploads(at)) if at == id => Some((
                format!(
                    "This sends a small file to {} on {name}, reads it back and deletes it. Go on?",
                    plain(&server.start_folder.to_string())
                ),
                "Send a test file",
            )),
            _ => None,
        };
        let sure = sure.map(|(text, word)| {
            let no = Button::new("no")
                .label("Cancel")
                .outline()
                .small()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.sure = None;
                    cx.notify();
                }));
            let is_removal = self.sure == Some(Sure::Remove(id));
            let yes = Button::new("yes")
                .label(word)
                .small()
                .map(|this| {
                    if is_removal {
                        this.danger()
                    } else {
                        this.primary()
                    }
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    if is_removal {
                        this.remove(id, window, cx);
                    } else {
                        this.test(id, true, cx);
                    }
                }));
            column()
                .gap(px(8.))
                .p(px(10.))
                .rounded(look.radius)
                .border_1()
                .border_color(look.main.line)
                .child(warning("server-sure", text, look))
                .child(
                    row()
                        .gap(px(8.))
                        .child(found("no-server", no))
                        .child(found("yes-server", yes)),
                )
        });
        column()
            .id(key("server"))
            .role(Role::ListItem)
            .aria_label(format!("{name}, {facts}"))
            .gap(px(6.))
            .py(px(8.))
            .border_b_1()
            .border_color(look.main.line.opacity(0.7))
            .child(
                row()
                    .gap(px(8.))
                    .child(
                        column()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(name.clone()),
                            )
                            .child(soft(facts, look).truncate()),
                    )
                    .child(
                        div()
                            .child(test_uploads)
                            .on_prepaint(remember(format!("test-uploads-{name}"))),
                    )
                    .child(
                        div()
                            .child(test)
                            .on_prepaint(remember(format!("test-{name}"))),
                    )
                    .child(
                        div()
                            .child(edit)
                            .on_prepaint(remember(format!("edit-server-{name}"))),
                    )
                    .child(
                        div()
                            .child(remove)
                            .on_prepaint(remember(format!("remove-server-{name}"))),
                    ),
            )
            .children(sure)
            .children(self.answer(Some(id), look))
            .into_any_element()
    }

    fn editor(
        &self,
        editing: &Editing,
        look: &Look,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_free = self.busy.is_none();
        let choices = files_choices();
        let this = cx.entity();
        let control = Picker {
            id: "server-files",
            name: "Files at the same time".into(),
            focus: self.files_focus.clone(),
            choices: choices
                .iter()
                .map(|files| Choice::new(files_word(*files), *files == editing.files_at_once))
                .collect(),
            enabled: is_free,
        };
        let control = picker(
            control,
            look,
            &look.main,
            window,
            cx,
            move |index, _, cx| {
                this.update(cx, |this, cx| {
                    if let Some(editing) = &mut this.editing {
                        editing.files_at_once = choices[index];
                    }
                    cx.notify();
                });
            },
        );
        let back = Button::new("no-edit")
            .label("All servers")
            .icon(IconName::ArrowLeft)
            .outline()
            .small()
            .disabled(!is_free)
            .on_click(cx.listener(|this, _, window, cx| {
                this.said = None;
                this.leave(window, cx);
            }));
        column()
            .gap(px(12.))
            .child(row().child(found("no-edit", back)))
            .child(editing.fields.draw(is_free, look, cx))
            .child(
                labelled(
                    "Folder",
                    div()
                        .child(
                            Input::new(&editing.folder)
                                .aria_label("Folder new uploads go to")
                                .disabled(!is_free),
                        )
                        .on_prepaint(remember("server-folder")),
                    look,
                )
                .child(soft_said(
                    "New uploads start in this folder. It follows the last one you used.",
                    look,
                )),
            )
            .child(labelled(
                "Files at the same time",
                div().flex().child(control),
                look,
            ))
            .children(self.answer(editing.fields.id, look))
            .into_any_element()
    }
}

impl Render for ServersPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        if let Some(editing) = &self.editing {
            return div().child(self.editor(editing, &look, window, cx));
        }
        let servers = self.desk.read(cx).servers().to_vec();
        let rows: Vec<AnyElement> = servers
            .iter()
            .map(|server| self.server_row(server, &look, cx))
            .collect();
        let add = Button::new("add-server")
            .label("Add server")
            .icon(IconName::Plus)
            .outline()
            .small()
            .disabled(self.busy.is_some())
            .track_focus(&self.home)
            .on_click(cx.listener(|this, _, window, cx| this.edit(None, window, cx)));
        div().child(
            column()
                .gap(px(10.))
                .child(soft_said(
                    "Servers your files can be uploaded to, such as a PS5. Changes here are saved \
                     at once.",
                    &look,
                ))
                .when(rows.is_empty(), |this| {
                    this.child(note("no-servers", "No servers yet", &look))
                })
                .when(!rows.is_empty(), |this| {
                    this.child(
                        column()
                            .id("servers")
                            .role(Role::List)
                            .aria_label("Servers")
                            .children(rows),
                    )
                })
                .child(row().child(found("add-server", add))),
        )
    }
}
