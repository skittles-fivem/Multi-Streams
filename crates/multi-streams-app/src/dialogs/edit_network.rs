//! A network's name, colour and proxy, and hiding it.

use gpui_kit::base::ElementExt as _;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, FocusHandle, Role, Window, div, px};
use multi_streams_types::engine::Command;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::settings::{PasswordChange, SettingsPatch};
use multi_streams_types::state::{
    NetworkPreferences, ProxyConfig, ProxyType, SavedPassword, Secret,
};

use super::{Form, found, labelled, open_form};
use crate::desk::Desk;
use crate::item::plain;
use crate::look::Swatch;
use crate::networks::proxy_name;
use crate::ui::{
    Choice, Picker, column, failure, keeps_enter, look, note, picker, remember, row, soft_said,
    warning,
};
use crate::window::Shell;

/// Said because it isn't so everywhere (03 §6.4).
const NOT_PROXIED: &str = "Downloads use the proxy and never go around it. Looking up and checking \
                           a link doesn’t: that goes over Windows’ usual connection, without a \
                           proxy.";

const TYPES: [ProxyType; 4] = [
    ProxyType::Http,
    ProxyType::Https,
    ProxyType::Socks5,
    ProxyType::Socks4,
];

/// The longest name a network can be given.
const LONGEST_NAME: usize = 40;

struct EditNetwork {
    desk: Entity<Desk>,
    id: NetworkId,
    system_name: String,
    /// The colour it had when this opened, picked or not.
    old_swatch: Swatch,
    swatch: Swatch,
    name: Entity<InputState>,
    uses_proxy: bool,
    kind: ProxyType,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    clear_password: bool,
    /// What was saved, to tell whether the saved password still belongs to it.
    old_proxy: Option<ProxyConfig>,
    has_password: bool,
    is_unreadable: bool,
    may_hide: bool,
    swatch_focus: FocusHandle,
    type_focus: FocusHandle,
    busy: bool,
    error: Option<String>,
}

impl Shell {
    pub(crate) fn open_edit_network(
        &mut self,
        id: NetworkId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let desk = self.desk.read(cx);
        let faces = desk.faces();
        let Some(face) = faces.get(&id).cloned() else {
            return;
        };
        let may_hide = faces.visible().any(|other| other.id != id);
        let settings = &desk.state().settings;
        let has_password = settings.with_password.contains(&id);
        let is_unreadable = settings.unreadable_password.contains(&id);
        let old_proxy = face.preference.proxy.clone();
        let proxy = old_proxy.clone().unwrap_or(ProxyConfig {
            enabled: false,
            kind: ProxyType::Http,
            host: String::new(),
            port: 0,
            username: None,
            password: SavedPassword::None,
        });
        let field = |text: String, cx: &mut Context<Self>, window: &mut Window| {
            cx.new(|cx| InputState::new(window, cx).default_value(text))
        };
        let name = field(face.name.clone(), cx, window);
        let host = field(proxy.host.clone(), cx, window);
        let port = match proxy.port {
            0 => String::new(),
            port => port.to_string(),
        };
        let port = field(port, cx, window);
        let user = field(proxy.username.clone().unwrap_or_default(), cx, window);
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let form = cx.new(|cx| {
            for state in [&host, &port, &user, &password] {
                cx.observe(state, |_, _, cx| cx.notify()).detach();
            }
            EditNetwork {
                desk: self.desk.clone(),
                id,
                system_name: face.system_name.clone(),
                old_swatch: face.swatch,
                swatch: face.swatch,
                name: name.clone(),
                uses_proxy: proxy.enabled,
                kind: proxy.kind,
                host,
                port,
                user,
                password,
                clear_password: false,
                old_proxy,
                has_password,
                is_unreadable,
                may_hide,
                swatch_focus: cx.focus_handle().tab_stop(true),
                type_focus: cx.focus_handle().tab_stop(true),
                busy: false,
                error: None,
            }
        });
        open_form(format!("Edit {}", face.name), 460., form, window, cx);
        name.update(cx, |name, cx| name.focus(window, cx));
    }
}

/// The port to use when what is typed isn't one.
fn port_or_default(typed: &str, kind: ProxyType) -> u16 {
    let usual = match kind {
        ProxyType::Socks4 | ProxyType::Socks5 => 1080,
        ProxyType::Http | ProxyType::Https => 8080,
    };
    typed
        .trim()
        .parse()
        .ok()
        .filter(|port| *port > 0)
        .unwrap_or(usual)
}

impl EditNetwork {
    /// The proxy as it is typed now. `None` when there is nothing worth keeping.
    fn proxy(&self, cx: &Context<Self>) -> Option<ProxyConfig> {
        let host = self.host.read(cx).value().trim().to_owned();
        if host.is_empty() {
            return None;
        }
        let user = self.user.read(cx).value().trim().to_owned();
        Some(ProxyConfig {
            enabled: self.uses_proxy,
            kind: self.kind,
            host,
            port: port_or_default(&self.port.read(cx).value(), self.kind),
            username: (!user.is_empty()).then_some(user),
            // The engine has it; this side never does.
            password: SavedPassword::None,
        })
    }

    /// Whether the saved password is for the proxy that is typed now.
    fn still_fits(&self, cx: &Context<Self>) -> bool {
        let (Some(old), Some(new)) = (&self.old_proxy, self.proxy(cx)) else {
            return false;
        };
        old.same_endpoint(&new) && old.username == new.username
    }

    fn patch(&self, cx: &Context<Self>) -> SettingsPatch {
        // The latest ones: another change may have been saved while this was open.
        let mut all: NetworkPreferences = self.desk.read(cx).settings().network_preferences.clone();
        let mine = all.entry(self.id.clone()).or_default();
        let typed: String = self
            .name
            .read(cx)
            .value()
            .trim()
            .chars()
            .take(LONGEST_NAME)
            .collect();
        let own = !typed.is_empty() && typed != self.system_name;
        mine.custom_name = own.then_some(typed);
        if self.swatch != self.old_swatch {
            mine.color_id = Some(self.swatch.id().to_owned());
        }
        mine.proxy = self.proxy(cx);
        let mut patch = SettingsPatch {
            network_preferences: Some(all),
            ..SettingsPatch::default()
        };
        let password = self.password.read(cx).value().to_string();
        let has_proxy = self.proxy(cx).is_some() && self.kind != ProxyType::Socks4;
        let change = if has_proxy && !password.is_empty() {
            Some(PasswordChange::Set(Secret::new(password)))
        } else {
            self.clear_password.then_some(PasswordChange::Clear)
        };
        patch
            .proxy_passwords
            .extend(change.map(|change| (self.id.clone(), change)));
        patch
    }

    fn send(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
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

    fn proxy_fields(&self, window: &Window, cx: &mut Context<Self>) -> gpui_kit::Div {
        let look = look(cx);
        let this = cx.entity();
        let types = Picker {
            id: "proxy-type",
            name: "Proxy type".into(),
            focus: self.type_focus.clone(),
            choices: TYPES
                .iter()
                .map(|kind| Choice::new(proxy_name(*kind), *kind == self.kind))
                .collect(),
            enabled: true,
        };
        let types = picker(types, &look, &look.main, window, cx, move |index, _, cx| {
            this.update(cx, |this, cx| {
                this.kind = TYPES[index];
                cx.notify();
            });
        });
        let fits = self.still_fits(cx) && self.has_password && !self.clear_password;
        let typed = !self.password.read(cx).value().is_empty();
        let takes_password = self.kind != ProxyType::Socks4;
        let word = if fits {
            "Password (one is saved)"
        } else {
            "Password"
        };
        let field = |name: &'static str, state: &Entity<InputState>| {
            div()
                .flex_1()
                .child(Input::new(state).aria_label(name))
                .on_prepaint(remember(name))
        };
        let trouble = if !takes_password || typed || self.clear_password {
            None
        } else if self.is_unreadable {
            Some("The saved password can’t be read here. Type it again.")
        } else if self.has_password && !fits {
            Some(
                "Enter the password again: the saved one only goes to the proxy and username it \
                 was saved for.",
            )
        } else {
            None
        };
        let clear = Button::new("clear-password")
            .label("Clear saved password")
            .ghost()
            .on_click(cx.listener(|this, _, _, cx| {
                this.clear_password = true;
                cx.notify();
            }));
        column()
            .gap(px(10.))
            .child(soft_said(NOT_PROXIED, &look))
            .child(div().flex().child(types))
            .child(
                row()
                    .items_end()
                    .gap(px(8.))
                    .child(labelled("Host", field("Proxy host", &self.host), &look).flex_1())
                    .child(labelled("Port", field("Proxy port", &self.port), &look).w(px(90.))),
            )
            .child(
                row()
                    .items_end()
                    .gap(px(8.))
                    .child(
                        labelled("Username", field("Proxy username", &self.user), &look).flex_1(),
                    )
                    .when(takes_password, |this| {
                        let password = field("Proxy password", &self.password);
                        this.child(labelled(word, password, &look).flex_1())
                    }),
            )
            .children(trouble.map(|text| warning("password-note", text, &look)))
            .when(fits && takes_password, |this| {
                this.child(row().child(clear))
            })
            .when(
                self.uses_proxy && self.host.read(cx).value().trim().is_empty(),
                |this| this.child(note("host-note", "Without a host no proxy is used.", &look)),
            )
    }
}

impl Form for EditNetwork {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let command = Command::UpdateSettings(Box::new(self.patch(cx)));
        self.send(command, window, cx);
    }

    fn may_close(&self) -> bool {
        !self.busy
    }
}

impl Render for EditNetwork {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let this = cx.entity();
        let at = Swatch::ALL.iter().position(|swatch| *swatch == self.swatch);
        let has_focus = self.swatch_focus.is_focused(window);
        let shows_focus = has_focus && window.last_input_was_keyboard();
        let colours = keeps_enter(row().id("colours"))
            .role(Role::RadioGroup)
            .aria_label("Colour")
            .track_focus(&self.swatch_focus)
            .tab_stop(true)
            .gap(px(6.))
            .p(px(2.))
            .on_key_down(
                cx.listener(move |this, event: &gpui_kit::KeyDownEvent, _, cx| {
                    let at = at.unwrap_or(0);
                    let next = match event.keystroke.key.as_str() {
                        "left" | "up" => at.saturating_sub(1),
                        "right" | "down" => (at + 1).min(Swatch::ALL.len() - 1),
                        _ => return,
                    };
                    cx.stop_propagation();
                    this.swatch = Swatch::ALL[next];
                    cx.notify();
                }),
            )
            .children(Swatch::ALL.into_iter().enumerate().map(|(index, swatch)| {
                let on = swatch == self.swatch;
                let this = this.clone();
                div()
                    .id(("colour", index))
                    .role(Role::RadioButton)
                    .aria_label(swatch.name())
                    .aria_toggled(if on {
                        gpui_kit::accesskit::Toggled::True
                    } else {
                        gpui_kit::accesskit::Toggled::False
                    })
                    .when(on && has_focus, |this| this.aria_active_descendant())
                    .size(px(26.))
                    .rounded_full()
                    .border_2()
                    .p(px(2.))
                    .border_color(if on { look.main.ink } else { look.main.surface })
                    .cursor_pointer()
                    .child(
                        div()
                            .size_full()
                            .rounded_full()
                            .bg(look.main.swatch(swatch)),
                    )
                    .on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| {
                            this.swatch = swatch;
                            cx.notify();
                        });
                    })
                    .on_prepaint(remember(format!("colour-{}", swatch.name())))
            }))
            .when(shows_focus, |this| {
                use gpui_kit::component::ThemeStyled as _;
                this.focus_ring_style(window, cx)
            });
        let hide = Button::new("hide")
            .label("Hide network")
            .ghost()
            .disabled(!self.may_hide || self.busy)
            .tooltip(if self.may_hide {
                "No download uses it. Only links are still checked over Windows’ usual \
                 connection, which may be this one. Bring it back from the networks menu."
            } else {
                "The last network can’t be hidden."
            })
            .on_click(cx.listener(|this, _, window, cx| {
                let command = Command::SetNetworkHidden {
                    network: this.id.clone(),
                    name: Some(this.system_name.clone()),
                };
                this.send(command, window, cx);
            }));
        let cancel = Button::new("cancel")
            .label("Cancel")
            .outline()
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let done = Button::new("done")
            .label("Done")
            .primary()
            .loading(self.busy)
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)));
        let proxy = Switch::new("use-proxy")
            .label("Use a proxy")
            .checked(self.uses_proxy)
            .on_change(cx.listener(|this, on: &bool, _, cx| {
                this.uses_proxy = *on;
                cx.notify();
            }));
        column()
            .gap(px(12.))
            .text_size(look.text)
            .child(labelled(
                "Name",
                div()
                    .child(Input::new(&self.name).aria_label("Name"))
                    .on_prepaint(remember("network-name")),
                &look,
            ))
            .child(labelled("Colour", colours, &look))
            .child(div().child(proxy).on_prepaint(remember("use-proxy")))
            .when(self.uses_proxy, |this| {
                this.child(self.proxy_fields(window, cx))
            })
            .children(
                self.error
                    .as_ref()
                    .map(|error| failure("network-error", error, &look)),
            )
            .child(
                row()
                    .gap(px(8.))
                    .pt(px(6.))
                    .child(found("hide", hide))
                    .child(div().flex_1())
                    .child(found("cancel", cancel))
                    .child(found("done", done)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_that_is_none_becomes_the_usual_one() {
        assert_eq!(port_or_default(" 3128 ", ProxyType::Http), 3128);
        assert_eq!(port_or_default("", ProxyType::Https), 8080);
        assert_eq!(port_or_default("70000", ProxyType::Socks5), 1080);
        assert_eq!(port_or_default("0", ProxyType::Socks4), 1080);
    }
}
