//! What an upload asks when only the user can decide. Nothing that loses data is chosen in advance.

use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Disableable as _, WindowExt as _};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, FocusHandle, Subscription, Window, div, px};
use multi_streams_types::engine::Command;
use multi_streams_types::format::{format_bytes, format_when};
use multi_streams_types::ids::DownloadId;
use multi_streams_types::remote::RemoteName;
use multi_streams_types::state::Secret;
use multi_streams_types::upload::{Answer, Choice, IfExists, Question, QuestionKind};

use super::{Form, found, labelled, open_form};
use crate::desk::Desk;
use crate::item::plain;
use crate::ui::{
    self, Picker, column, failure, look, note, picker, remember, row, said, soft_said, warning,
};
use crate::uploads::{IF_EXISTS, choice_words, question_text, question_title, subject};
use crate::window::Shell;

/// For the files of a folder that is there already. Asking for each isn't among them.
const MERGE: [IfExists; 3] = [IfExists::KeepBoth, IfExists::Skip, IfExists::Replace];

struct Asked {
    desk: Entity<Desk>,
    id: DownloadId,
    question: Question,
    host: String,
    file: String,
    /// What the server has of it.
    sent: u64,
    chosen: Option<Choice>,
    merge: IfExists,
    name: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    remember: bool,
    /// It was answered elsewhere, or the upload has gone.
    is_over: bool,
    busy: bool,
    error: Option<String>,
    choice_focus: FocusHandle,
    go_focus: FocusHandle,
    merge_focus: FocusHandle,
    _watch: Vec<Subscription>,
}

impl Shell {
    pub(crate) fn open_question(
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
        let (Some(upload), Some(question)) = (item.upload(), item.question()) else {
            return;
        };
        let (question, host) = (question.clone(), item.host());
        let (file, sent) = subject(upload, &question);
        let user = upload.address.user.clone();
        let taken = match &question.kind {
            QuestionKind::NameTaken { name, .. } | QuestionKind::FolderTaken { name } => {
                name.numbered(1).text().into_owned()
            }
            _ => String::new(),
        };
        let title = question_title(&question.kind);
        let desk = self.desk.clone();
        let form = cx.new(|cx| {
            Asked::new(
                desk,
                id,
                question,
                (host, file, sent),
                taken,
                user,
                window,
                cx,
            )
        });
        open_form(title, 540., form.clone(), window, cx);
        form.update(cx, |form, cx| match form.chosen {
            Some(Choice::LogIn) => form.user.update(cx, |field, cx| field.focus(window, cx)),
            // Enter does what loses nothing.
            Some(_) => window.focus(&form.go_focus, cx),
            None => window.focus(&form.choice_focus, cx),
        });
    }
}

impl Asked {
    #[expect(clippy::too_many_arguments, reason = "all that the question is about")]
    fn new(
        desk: Entity<Desk>,
        id: DownloadId,
        question: Question,
        (host, file, sent): (String, String, u64),
        taken: String,
        user: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).default_value(taken));
        let user = cx.new(|cx| InputState::new(window, cx).default_value(user));
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let first = question.choices().first().copied();
        let watch = vec![
            cx.observe(&desk, |this, desk, cx| {
                // An answer for a question that has gone would go nowhere.
                let desk = desk.read(cx);
                let now = desk.find(this.id).and_then(|item| item.question());
                this.is_over = now.is_none_or(|now| now.id != this.question.id);
                cx.notify();
            }),
            cx.observe(&name, |_, _, cx| cx.notify()),
            cx.observe(&user, |_, _, cx| cx.notify()),
        ];
        Self {
            desk,
            id,
            chosen: first.filter(|_| question.has_default()),
            question,
            host,
            file,
            sent,
            merge: IfExists::KeepBoth,
            name,
            user,
            password,
            remember: false,
            is_over: false,
            busy: false,
            error: None,
            choice_focus: cx.focus_handle().tab_stop(true),
            go_focus: cx.focus_handle(),
            merge_focus: cx.focus_handle().tab_stop(true),
            _watch: watch,
        }
    }

    /// What is chosen, once it is complete.
    fn answer(&self, cx: &Context<Self>) -> Option<Answer> {
        Some(match self.chosen? {
            Choice::LogIn => {
                let user = self.user.read(cx).value().trim().to_owned();
                if user.is_empty() {
                    return None;
                }
                Answer::LogIn {
                    user,
                    password: Secret::new(self.password.read(cx).value().to_string()),
                    remember: self.remember,
                }
            }
            Choice::KeepBoth => Answer::KeepBoth,
            Choice::Replace => Answer::Replace,
            Choice::Skip => Answer::Skip,
            Choice::NewName => Answer::NewName(RemoteName::new(
                self.name.read(cx).value().trim().to_owned(),
            )?),
            Choice::Merge => Answer::Merge(self.merge),
            Choice::GoOn => Answer::GoOn,
            Choice::StartAgain => Answer::StartAgain,
            Choice::LeaveAsIs => Answer::LeaveAsIs,
        })
    }

    fn loses_something(&self) -> bool {
        match self.chosen {
            Some(Choice::Replace | Choice::StartAgain) => true,
            Some(Choice::Merge) => self.merge == IfExists::Replace,
            _ => false,
        }
    }

    fn facts(&self, cx: &Context<Self>) -> Option<String> {
        let QuestionKind::NameTaken { size, modified, .. } = &self.question.kind else {
            return None;
        };
        let now = self.desk.read(cx).now();
        let mut facts = Vec::new();
        facts.extend(size.map(|size| format_bytes(size as f64)));
        facts.extend(modified.map(|at| format_when(at, now.wall, now.zone, now.style)));
        (!facts.is_empty()).then(|| format!("The one there: {}", facts.join(" · ")))
    }
}

impl Form for Asked {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_over || self.busy {
            return;
        }
        let Some(answer) = self.answer(cx) else {
            return;
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        let command = Command::Answer {
            id: self.id,
            question: self.question.id,
            answer,
        };
        let sent = self.desk.read(cx).parts().engine.send(command);
        cx.spawn_in(window, async move |this, cx| {
            let sent = sent.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match sent {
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

impl Render for Asked {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let is_free = !self.busy && !self.is_over;
        let choices = self.question.choices();
        let kind = &self.question.kind;
        let is_login = choices == [Choice::LogIn];
        let this = cx.entity();
        let for_choice = this.clone();
        let control = (!is_login).then(|| {
            let control = Picker {
                id: "answers",
                name: "What to do".into(),
                focus: self.choice_focus.clone(),
                choices: choices
                    .iter()
                    .map(|choice| {
                        let (word, _) = choice_words(*choice, kind, self.sent);
                        ui::Choice::new(word, self.chosen == Some(*choice))
                    })
                    .collect(),
                enabled: is_free,
            };
            let control = picker(
                control,
                &look,
                &look.main,
                window,
                cx,
                move |index, _, cx| {
                    for_choice.update(cx, |this, cx| {
                        this.chosen = Some(choices[index]);
                        cx.notify();
                    });
                },
            );
            div().flex().child(control)
        });
        let words = self
            .chosen
            .map(|choice| choice_words(choice, kind, self.sent))
            .filter(|(_, text)| !text.is_empty());
        let words = words.map(|(_, text)| {
            if self.loses_something() {
                warning("answer-text", text, &look)
            } else {
                note("answer-text", text, &look)
            }
        });
        let name = (self.chosen == Some(Choice::NewName)).then(|| {
            labelled(
                "New name",
                div()
                    .child(
                        Input::new(&self.name)
                            .aria_label("New name on the server")
                            .disabled(!is_free),
                    )
                    .on_prepaint(remember("new-name")),
                &look,
            )
        });
        let merge = (self.chosen == Some(Choice::Merge)).then(|| {
            let way = |way: IfExists| IF_EXISTS.iter().find(|(other, ..)| *other == way);
            let control = Picker {
                id: "merge",
                name: "For files whose name is taken there".into(),
                focus: self.merge_focus.clone(),
                choices: MERGE
                    .iter()
                    .map(|one| {
                        let word = way(*one).map_or("", |(_, word, _)| word);
                        ui::Choice::new(word, *one == self.merge)
                    })
                    .collect(),
                enabled: is_free,
            };
            let text = way(self.merge).map_or("", |(.., text)| text);
            let control = picker(
                control,
                &look,
                &look.main,
                window,
                cx,
                move |index, _, cx| {
                    this.update(cx, |this, cx| {
                        this.merge = MERGE[index];
                        cx.notify();
                    });
                },
            );
            labelled(
                "For files whose name is taken there",
                div().flex().child(control),
                &look,
            )
            .child(note("merge-text", text, &look))
        });
        let login = is_login.then(|| {
            let field = |name: &'static str, state: &Entity<InputState>| {
                div()
                    .child(Input::new(state).aria_label(name).disabled(!is_free))
                    .on_prepaint(remember(name))
            };
            let keep = Checkbox::new("remember-login")
                .label("Remember it with the server")
                .checked(self.remember)
                .disabled(!is_free)
                .on_change(cx.listener(|this, on: &bool, _, cx| {
                    this.remember = *on;
                    cx.notify();
                }));
            column()
                .gap(px(10.))
                .child(
                    row()
                        .gap(px(8.))
                        .child(labelled("User", field("User", &self.user), &look).flex_1())
                        .child(
                            labelled("Password", field("Password", &self.password), &look).flex_1(),
                        ),
                )
                .child(div().child(keep).on_prepaint(remember("remember-login")))
        });
        let later = Button::new("later")
            .label("Not now")
            .outline()
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let word = self
            .chosen
            .map_or("Continue", |choice| choice_words(choice, kind, self.sent).0);
        let go = Button::new("answer")
            .label(word)
            .track_focus(&self.go_focus)
            .loading(self.busy)
            .disabled(!is_free || self.answer(cx).is_none())
            .map(|this| {
                if self.loses_something() {
                    this.danger()
                } else {
                    this.primary()
                }
            })
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)));
        column()
            .gap(px(12.))
            .text_size(look.text)
            .child(said(question_text(kind, &self.host, &self.file, self.sent)))
            .children(self.facts(cx).map(|facts| soft_said(facts, &look)))
            .children(control)
            .children(words)
            .children(name)
            .children(merge)
            .children(login)
            .when(self.is_over && !self.busy, |this| {
                this.child(note(
                    "over",
                    "This has been settled meanwhile. There is nothing left to answer.",
                    &look,
                ))
            })
            .children(
                self.error
                    .as_ref()
                    .map(|error| failure("answer-error", error, &look)),
            )
            .child(
                row()
                    .justify_end()
                    .gap(px(8.))
                    .child(found("later", later))
                    .child(found("answer", go)),
            )
    }
}
