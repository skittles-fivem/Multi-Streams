//! Stopping uploads, looking at a finished one again, and the files of a folder.

use std::sync::Arc;

use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{Disableable as _, ThemeStyled as _, WindowExt as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    Context, Entity, FocusHandle, KeyDownEvent, Role, ScrollStrategy, UniformListScrollHandle,
    Window, div, px, uniform_list,
};
use multi_streams_types::engine::Command;
use multi_streams_types::error::Error;
use multi_streams_types::format::file_name_from_path;
use multi_streams_types::ids::DownloadId;
use multi_streams_types::upload::{CheckAgain, FileState, Leftover, UploadPlan};

use super::{Form, found, open_form, room_for_parts};
use crate::actions::Action;
use crate::desk::{Ask, Desk};
use crate::item::plain;
use crate::ui::{column, failure, look, note, remember, row, said, soft_said};
use crate::uploads::{files_text, result_text};
use crate::window::Shell;

// --- stopping -----------------------------------------------------------------------------------

struct Stop {
    desk: Entity<Desk>,
    ids: Vec<DownloadId>,
    text: String,
    busy: Option<Leftover>,
    error: Option<String>,
    /// Where unfinished files still are, once it is over.
    left: Vec<String>,
    /// All of them have failed: there is nothing to go on uploading.
    has_failed: bool,
    is_closed: bool,
    keep: FocusHandle,
}

impl Shell {
    pub(crate) fn open_stop(
        &mut self,
        ids: Vec<DownloadId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let desk = self.desk.read(cx);
        let items = desk.items(&ids);
        let Some(first) = items.first() else { return };
        let is_folder = items
            .iter()
            .any(|item| item.upload().is_some_and(|upload| upload.is_folder()));
        let has_failed = items.iter().all(|item| item.is_failed());
        let (title, mut text) = if items.len() == 1 {
            let name = first.name();
            let left = first.left_there();
            let which = match &left[..] {
                [one] => format!(": {one}"),
                _ => String::new(),
            };
            (
                match has_failed {
                    true => format!("Give up the upload of {name}?"),
                    false => format!("Stop uploading {name}?"),
                },
                format!(
                    "The unfinished file on {} can be deleted or kept{which}. The file on this PC \
                     stays.",
                    first.host()
                ),
            )
        } else {
            (
                format!("Stop {} uploads?", items.len()),
                "The unfinished files on the server can be deleted or kept. The files on this PC \
                 stay."
                    .to_owned(),
            )
        };
        if is_folder {
            text += " Files that have arrived in full stay on the server either way.";
        }
        let keep = cx.focus_handle();
        let desk = self.desk.clone();
        let form = cx.new(|_| Stop {
            desk,
            ids,
            text,
            busy: None,
            error: None,
            left: Vec::new(),
            has_failed,
            is_closed: false,
            keep: keep.clone(),
        });
        open_form(title, 500., form, window, cx);
        // Enter right away changes nothing.
        window.focus(&keep, cx);
    }
}

impl Stop {
    fn go(&mut self, leftover: Leftover, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(leftover);
        self.error = None;
        // Its button is off now.
        window.focus(&self.keep, cx);
        cx.notify();
        let engine = self.desk.read(cx).parts().engine.clone();
        let ids = self.ids.clone();
        let hosts: Vec<(String, String)> = {
            let desk = self.desk.read(cx);
            ids.iter()
                .map(|id| match desk.find(*id) {
                    Some(item) => (item.name(), item.host()),
                    None => Default::default(),
                })
                .collect()
        };
        let desk = self.desk.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (mut failed, mut left, mut error) = (Vec::new(), Vec::new(), None);
            // All at once: a server that doesn't answer holds up its own only, and none of the others
            // goes on sending in the meantime.
            let stopping = ids.iter().map(|id| {
                let (engine, id) = (engine.clone(), *id);
                cx.spawn(async move |_| engine.stop_upload(id, leftover).await)
            });
            let stopping: Vec<_> = stopping.collect();
            for ((id, stopped), (_, host)) in ids.iter().zip(stopping).zip(&hosts) {
                match stopped.await {
                    Ok(Some(path)) => left.push(format!("{} on {host}", plain(&path.to_string()))),
                    Ok(None) => {}
                    Err(new) => {
                        failed.push(*id);
                        error = error.or(Some(new));
                    }
                }
            }
            let error = error.map(|error| plain(error.user_text()));
            let is_closed = this.read_with(cx, |this, _| this.is_closed);
            if is_closed.unwrap_or(true) {
                // What the dialog would have said is said all the same.
                let left = left
                    .iter()
                    .take(20)
                    .map(|path| format!("The unfinished file is still on the server: {path}"));
                let told: Vec<_> = error.into_iter().chain(left).collect();
                if !told.is_empty() {
                    desk.update(cx, |_, cx| {
                        cx.emit(Ask::Problem {
                            title: "Upload stopped, but not cleared".into(),
                            text: told.join(" "),
                        });
                    });
                }
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = None;
                this.left.extend(left);
                this.error = error;
                this.ids = failed;
                this.desk.update(cx, |desk, cx| desk.clear_ticks(cx));
                if this.ids.is_empty() && this.left.is_empty() {
                    this.close(window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Form for Stop {
    fn submit(&mut self, _: &mut Window, _: &mut Context<Self>) {
        // Enter belongs to the button that has the keyboard, and that one handles it itself.
    }

    fn closed(&mut self, _: &mut Window, _: &mut Context<Self>) {
        // What was asked for goes on: a server that doesn't answer holds nobody up here.
        self.is_closed = true;
    }
}

impl Render for Stop {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let is_over = self.ids.is_empty();
        let text = if is_over {
            "Stopped.".to_owned()
        } else {
            self.text.clone()
        };
        let left = (!self.left.is_empty()).then(|| {
            let many = self.left.len() > 1;
            column()
                .gap(px(4.))
                .child(note(
                    "left",
                    if many {
                        "These unfinished files are still on the server:"
                    } else {
                        "The unfinished file is still on the server:"
                    },
                    &look,
                ))
                .children(self.left.iter().take(20).map(|path| said(path.clone())))
        });
        let keep = Button::new("keep")
            .label(match () {
                () if is_over || self.busy.is_some() => "Close",
                () if self.has_failed => "Cancel",
                () => "Keep uploading",
            })
            .outline()
            .track_focus(&self.keep)
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let stop = |leftover: Leftover| {
            let button = Button::new(gpui_kit::SharedString::from(leftover.to_string()))
                .label(leftover.to_string())
                .loading(self.busy == Some(leftover))
                .disabled(self.busy.is_some())
                .on_click(cx.listener(move |this, _, window, cx| this.go(leftover, window, cx)));
            match leftover {
                Leftover::Keep => button.outline(),
                Leftover::Delete => button.danger(),
            }
        };
        let buttons = (!is_over).then(|| {
            [
                found("stop-keep", stop(Leftover::Keep)),
                found("stop-delete", stop(Leftover::Delete)),
            ]
        });
        column()
            .gap(px(10.))
            .text_size(look.text)
            .child(said(text))
            .children(self.busy.map(|_| {
                let text = "Stopping. This goes on if you close this window.";
                note("stopping", text, &look)
            }))
            .children(left)
            .children(
                self.error
                    .as_ref()
                    .map(|error| failure("stop-error", error, &look)),
            )
            .child(
                row()
                    .justify_end()
                    .gap(px(8.))
                    .pt(px(6.))
                    .child(found("keep", keep))
                    .children(buttons.into_iter().flatten()),
            )
    }
}

// --- looking again ------------------------------------------------------------------------------

struct Recheck {
    desk: Entity<Desk>,
    id: DownloadId,
    host: String,
    text: String,
    how: CheckAgain,
    busy: bool,
    error: Option<String>,
}

impl Shell {
    pub(crate) fn open_check(
        &mut self,
        id: DownloadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let desk = self.desk.read(cx);
        let Some(item) = desk.find(id) else { return };
        let Some(upload) = item.upload() else {
            return;
        };
        let (host, text, is_unsure) = (item.host(), result_text(upload), item.is_unsure());
        let title = format!("Check {} again?", item.name());
        let desk = self.desk.clone();
        let form = cx.new(|_| Recheck {
            desk,
            id,
            host,
            text,
            how: CheckAgain {
                // What leaves no doubt, unless there is none.
                whole: is_unsure,
                server_restarted: false,
            },
            busy: false,
            error: None,
        });
        open_form(title, 500., form, window, cx);
    }
}

impl Form for Recheck {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
        self.error = None;
        cx.notify();
        let command = Command::CheckUpload {
            id: self.id,
            how: self.how,
        };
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

impl Render for Recheck {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let whole = Checkbox::new("whole")
            .label("Check the whole file")
            .checked(self.how.whole)
            .disabled(self.busy)
            .on_change(cx.listener(|this, on: &bool, _, cx| {
                this.how.whole = *on;
                cx.notify();
            }));
        let restarted = Checkbox::new("restarted")
            .label(format!("I have restarted the FTP server on {}", self.host))
            .checked(self.how.server_restarted)
            .disabled(self.busy)
            .on_change(cx.listener(|this, on: &bool, _, cx| {
                this.how.server_restarted = *on;
                cx.notify();
            }));
        let cancel = Button::new("cancel")
            .label("Cancel")
            .outline()
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let go = Button::new("check")
            .label("Check again")
            .primary()
            .loading(self.busy)
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)));
        column()
            .gap(px(10.))
            .text_size(look.text)
            .child(said(self.text.clone()))
            .child(
                column()
                    .gap(px(2.))
                    .child(div().child(whole).on_prepaint(remember("whole")))
                    .child(soft_said(
                        "Reads all of it back, which takes about as long as sending it.",
                        &look,
                    )),
            )
            .child(
                column()
                    .gap(px(2.))
                    .child(div().child(restarted).on_prepaint(remember("restarted")))
                    .child(soft_said(
                        "Tick this only if it is so. A restart ends old connections, which could \
                         otherwise still change the file.",
                        &look,
                    )),
            )
            .children(
                self.error
                    .as_ref()
                    .map(|error| failure("check-error", error, &look)),
            )
            .child(
                row()
                    .justify_end()
                    .gap(px(8.))
                    .child(found("cancel", cancel))
                    .child(found("check", go)),
            )
    }
}

// --- the files of a folder ----------------------------------------------------------------------

struct Files {
    desk: Entity<Desk>,
    id: DownloadId,
    /// What isn't there, first; `None` while it is asked for.
    plan: Option<Result<Arc<Vec<Line>>, String>>,
    counts: String,
    /// The row the keyboard is on.
    at: usize,
    list_focus: FocusHandle,
    scroll: UniformListScrollHandle,
}

/// A file's name, what became of it, and whether it is a trouble.
type Line = (String, String, bool);

/// One for each file, troubles first.
fn lines(plan: &UploadPlan) -> Vec<Line> {
    let files = plan.files.iter().map(|file| {
        let name = plain(&file.folder.join(file.name.clone()).to_string());
        match &file.state {
            FileState::Failed(error) => (name, plain(error.user_text()), true),
            FileState::Skipped => (name, "Skipped: the name was taken".into(), false),
            FileState::Unfinished => (name, "Not there yet".into(), false),
            FileState::Done { result, .. } if !result.is_settled() => {
                (name, "Uploaded, but something may be missing".into(), true)
            }
            FileState::Done { .. } => (name, "Uploaded".into(), false),
        }
    });
    let left_out = plan.left_out.iter().map(|left| {
        let name = plain(file_name_from_path(&left.path.to_string_lossy()));
        (name, format!("Not sent: {}", plain(&left.why)), true)
    });
    let mut lines: Vec<_> = left_out.chain(files).collect();
    lines.sort_by_key(|(_, _, is_trouble)| !is_trouble);
    lines
}

impl Shell {
    pub(crate) fn open_files(
        &mut self,
        id: DownloadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let desk = self.desk.read(cx);
        let Some(item) = desk.find(id) else {
            return;
        };
        let title = format!("Files of {}", item.name());
        let answer = desk.parts().engine.upload_plan(id);
        let desk = self.desk.clone();
        let list_focus = cx.focus_handle().tab_stop(true);
        let form = cx.new(|cx| {
            cx.observe(&desk, |_, _, cx| cx.notify()).detach();
            Files {
                desk,
                id,
                plan: None,
                counts: String::new(),
                at: 0,
                list_focus: list_focus.clone(),
                scroll: UniformListScrollHandle::new(),
            }
        });
        let for_answer = form.clone();
        cx.spawn(async move |_, cx| {
            // There can be a hundred thousand, which the window mustn't stand still for.
            let sorted = cx.background_executor().spawn(async move {
                let plan = answer.await?;
                Ok::<_, Error>((files_text(plan.files.len() as u32), Arc::new(lines(&plan))))
            });
            let answer = sorted.await;
            for_answer.update(cx, |form, cx| {
                form.plan = Some(match answer {
                    Ok((counts, lines)) => {
                        form.counts = counts;
                        Ok(lines)
                    }
                    Err(error) => Err(plain(error.user_text())),
                });
                cx.notify();
            });
        })
        .detach();
        open_form(title, 620., form, window, cx);
        window.focus(&list_focus, cx);
    }
}

impl Files {
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Ok(lines)) = &self.plan else { return };
        if !self.list_focus.is_focused(window) || event.keystroke.modifiers.modified() {
            return;
        }
        let last = lines.len().saturating_sub(1);
        self.at = match event.keystroke.key.as_str() {
            "down" => (self.at + 1).min(last),
            "up" => self.at.saturating_sub(1),
            "pagedown" => (self.at + 10).min(last),
            "pageup" => self.at.saturating_sub(10),
            "home" => 0,
            "end" => last,
            _ => return,
        };
        self.scroll.scroll_to_item(self.at, ScrollStrategy::Nearest);
        cx.stop_propagation();
        cx.notify();
    }
}

impl Form for Files {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close(window, cx);
    }
}

impl Render for Files {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let (may_retry, result) = {
            let item = self.desk.read(cx).find(self.id);
            (
                item.is_some_and(|item| Action::Retry.applies_to(item)),
                item.and_then(|item| {
                    let progress = item.upload()?.progress.as_ref()?;
                    Some(crate::uploads::folder_result(progress))
                }),
            )
        };
        let list = match &self.plan {
            None => note("files-state", "Looking…", &look),
            Some(Err(why)) => failure("files-state", why, &look),
            Some(Ok(lines)) => {
                let rows = lines.clone();
                let count = rows.len();
                let (current, list_focus) = (self.at, self.list_focus.clone());
                uniform_list("file-rows", count, move |range, window, _| {
                    let has_focus = list_focus.is_focused(window);
                    range
                        .filter_map(|at| {
                            let (name, text, is_trouble) = rows.get(at)?.clone();
                            Some(
                                row()
                                    .id(("file", at))
                                    .role(Role::ListBoxOption)
                                    .aria_label(format!("{name}, {text}"))
                                    .aria_position_in_set(at + 1)
                                    .aria_size_of_set(count)
                                    .when(at == current && has_focus, |this| {
                                        this.aria_active_descendant().bg(look.chosen)
                                    })
                                    .on_prepaint(remember(format!("file-{at}")))
                                    .h(px(28.))
                                    .w_full()
                                    .px(px(10.))
                                    .gap(px(12.))
                                    .child(div().flex_1().min_w_0().truncate().child(name))
                                    .child(
                                        div()
                                            .flex_none()
                                            .max_w(px(300.))
                                            .truncate()
                                            .text_size(look.small)
                                            .text_color(if is_trouble {
                                                look.bad
                                            } else {
                                                look.main.soft
                                            })
                                            .child(text),
                                    ),
                            )
                        })
                        .collect()
                })
                .track_scroll(&self.scroll)
                .size_full()
                .into_any_element()
            }
        };
        let shows_focus = self.list_focus.is_focused(window) && window.last_input_was_keyboard();
        let close = Button::new("cancel")
            .label("Close")
            .outline()
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let retry = may_retry.then(|| {
            Button::new("retry-files")
                .label("Retry those that failed")
                .primary()
                .on_click(cx.listener(|this, _, window, cx| {
                    let id = this.id;
                    this.desk
                        .update(cx, |desk, cx| desk.run(Action::Retry, vec![id], cx));
                    this.close(window, cx);
                }))
        });
        let extras = usize::from(result.is_some());
        column()
            .gap(px(10.))
            .text_size(look.text)
            .children(result.map(said))
            .when(!self.counts.is_empty(), |this| {
                this.child(soft_said(format!("{} in all", self.counts), &look))
            })
            .child(
                div()
                    .id("files")
                    .role(Role::ListBox)
                    .aria_label("Files")
                    .track_focus(&self.list_focus)
                    .tab_stop(true)
                    .on_key_down(cx.listener(Self::key))
                    .relative()
                    .h(room_for_parts(320., extras, window))
                    .rounded(look.radius)
                    .border_1()
                    .border_color(look.main.line)
                    .child(list)
                    .when(shows_focus, |this| this.focus_ring_style(window, cx))
                    .on_prepaint(remember("files")),
            )
            .child(
                row()
                    .justify_end()
                    .gap(px(8.))
                    .child(found("cancel", close))
                    .children(retry.map(|retry| found("retry-files", retry))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::remote::{RemoteName, RemotePath};
    use multi_streams_types::upload::{Checked, LeftOut, PlannedFile, UploadResult};

    #[test]
    fn what_is_not_there_comes_first() {
        let file = |name: &str, state| PlannedFile {
            source: multi_streams_types::fakes::source(1, 5),
            folder: RemotePath::parse("/data").unwrap(),
            name: RemoteName::new(name).unwrap(),
            state,
        };
        let done = |suspect| FileState::Done {
            name: RemoteName::new("x").unwrap(),
            result: UploadResult {
                checked: Checked::ResumePoints,
                interrupted: false,
                restart_seen: false,
                suspect,
                old_writer: false,
            },
        };
        let lines = lines(&UploadPlan {
            folders: Vec::new(),
            files: vec![
                file("good", done(false)),
                file(
                    "lost",
                    FileState::Failed(Error::other("The server said no")),
                ),
                file("unsure", done(true)),
                file("skipped", FileState::Skipped),
            ],
            left_out: vec![LeftOut {
                path: r"C:\Mine\link".into(),
                why: "It is a link".into(),
            }],
        });
        let names: Vec<_> = lines.iter().map(|(name, ..)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "link",
                "/data/lost",
                "/data/unsure",
                "/data/good",
                "/data/skipped"
            ]
        );
        assert_eq!(lines[3].1, "Uploaded");
        assert!(lines[2].1.contains("may be missing"));
    }
}
