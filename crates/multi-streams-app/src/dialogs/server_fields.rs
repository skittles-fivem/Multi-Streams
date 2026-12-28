//! The fields for a server's address and login, the same in New upload and in Settings.

use gpui_kit::base::ElementExt as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{App, Context, Div, Entity, Subscription, Window, div, px};
use multi_streams_types::ids::ServerId;
use multi_streams_types::remote::{
    FilesAtOnce, RemotePath, ServerAddress, ServerDraft, ServerView,
};
use multi_streams_types::settings::PasswordChange;
use multi_streams_types::state::Secret;

use super::{found, labelled};
use crate::item::plain;
use crate::look::Look;
use crate::ui::{column, remember, row, soft_said, warning};
use crate::uploads::{
    ETAHEN_PORT, FTPSRV_PORT, LOGIN_HINT, NOT_PRIVATE, PORT_HINT, parse_host, parse_port,
};

/// The folder a new server starts in: where a PS5 has its files.
pub const FIRST_FOLDER: &str = "/data";

pub struct ServerFields {
    /// `None` for one that isn't saved yet.
    pub id: Option<ServerId>,
    /// The one that is changed, as it was.
    old: Option<ServerView>,
    pub host: Entity<InputState>,
    port: Entity<InputState>,
    name: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    clear_password: Entity<bool>,
    _watch: Vec<Subscription>,
}

impl ServerFields {
    pub fn new<T: 'static>(
        old: Option<&ServerView>,
        window: &mut Window,
        cx: &mut Context<T>,
    ) -> Self {
        let text = |text: String, hint: &'static str, window: &mut Window, cx: &mut Context<T>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(hint)
                    .default_value(text)
            })
        };
        let address = old.map(|server| &server.address);
        let host = address.map(|address| address.host.clone());
        let port = address.map_or(FTPSRV_PORT, |address| address.port);
        let user = address.map(|address| address.user.clone());
        let name = old.map(|server| server.name.clone());
        let host = text(host.unwrap_or_default(), "192.168.0.20", window, cx);
        let port = text(port.to_string(), "21", window, cx);
        let user = text(user.unwrap_or_default(), "None", window, cx);
        let name = text(name.unwrap_or_default(), "PS5", window, cx);
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let clear_password = cx.new(|_| false);
        let mut watch: Vec<Subscription> = [&host, &port, &name, &user, &password]
            .into_iter()
            .map(|field| cx.observe(field, |_, _, cx| cx.notify()))
            .collect();
        watch.push(cx.observe(&clear_password, |_, _, cx| cx.notify()));
        // A port that was pasted with the address goes where it belongs.
        let for_port = port.clone();
        watch.push(cx.subscribe_in(
            &host,
            window,
            move |_, host, event: &InputEvent, window, cx| {
                if !matches!(event, InputEvent::Change) {
                    return;
                }
                if let Ok((_, Some(port))) = parse_host(&host.read(cx).value()) {
                    let port = port.to_string();
                    for_port.update(cx, |field, cx| field.set_value(port, window, cx));
                }
            },
        ));
        Self {
            id: old.map(|server| server.id),
            old: old.cloned(),
            host,
            port,
            name,
            user,
            password,
            clear_password,
            _watch: watch,
        }
    }

    /// All that is typed, to tell whether anything has changed.
    pub fn typed(&self, cx: &App) -> Vec<String> {
        let fields = [
            &self.host,
            &self.port,
            &self.name,
            &self.user,
            &self.password,
        ];
        let mut typed: Vec<String> = (fields.into_iter())
            .map(|field| field.read(cx).value().to_string())
            .collect();
        typed.push(self.clear_password.read(cx).to_string());
        typed
    }

    /// From now on it is a saved one, with this password or none.
    pub fn saved(&mut self, server: ServerView) {
        self.id = Some(server.id);
        self.old = Some(server);
    }

    fn address(&self, cx: &App) -> Result<ServerAddress, &'static str> {
        let (host, _) = parse_host(&self.host.read(cx).value())?;
        let port = parse_port(&self.port.read(cx).value())?;
        let mut address = ServerAddress::ftp(host, port);
        self.user
            .read(cx)
            .value()
            .trim()
            .clone_into(&mut address.user);
        if address.user.contains(['\r', '\n', '\0']) {
            return Err("The user has a character in it that can’t be sent.");
        }
        Ok(address)
    }

    pub fn typed_address(&self, cx: &App) -> Option<ServerAddress> {
        self.address(cx).ok()
    }

    /// The address as it is typed now, once it makes sense.
    pub fn typed_host(&self, cx: &App) -> Option<String> {
        self.address(cx).ok().map(|address| address.host)
    }

    /// What to save, or why it can't be.
    pub fn draft(
        &self,
        start_folder: RemotePath,
        files_at_once: FilesAtOnce,
        cx: &App,
    ) -> Result<ServerDraft, &'static str> {
        let address = self.address(cx)?;
        let typed = self.name.read(cx).value().trim().to_owned();
        let password = self.password.read(cx).value().to_string();
        if password.contains(['\r', '\n', '\0']) {
            return Err("The password has a character in it that can’t be sent.");
        }
        let password = if !password.is_empty() {
            Some(PasswordChange::Set(Secret::new(password)))
        } else {
            self.clear_password
                .read(cx)
                .then_some(PasswordChange::Clear)
        };
        Ok(ServerDraft {
            name: if typed.is_empty() {
                address.host.clone()
            } else {
                typed
            },
            address,
            password,
            start_folder,
            files_at_once,
        })
    }

    pub fn draw(&self, enabled: bool, look: &Look, cx: &App) -> Div {
        use gpui_kit::component::Disableable as _;
        let field = |name: &'static str, state: &Entity<InputState>| {
            div()
                .child(Input::new(state).aria_label(name).disabled(!enabled))
                .on_prepaint(remember(name))
        };
        let quick = |id: &'static str, name: &'static str, port: u16| {
            let state = self.port.clone();
            let button = Button::new(id)
                .label(format!("{name} {port}"))
                .accessibility_label(format!("Use port {port}, for {name}"))
                .outline()
                .small()
                .disabled(!enabled)
                .on_click(move |_, window, cx| {
                    state.update(cx, |field, cx| {
                        field.set_value(port.to_string(), window, cx)
                    });
                });
            found(id, button)
        };
        let trouble = self.address(cx).err();
        let is_blank = self.host.read(cx).value().trim().is_empty();
        let user = self.user.read(cx).value();
        let password = !self.password.read(cx).value().is_empty();
        let cleared = *self.clear_password.read(cx);
        let had = self.old.as_ref().filter(|old| old.has_password);
        // A saved password only ever goes to the login it was saved for.
        let fits = had.is_some_and(|old| {
            let now = self.address(cx);
            now.is_ok_and(|now| now.is_same_login(&old.address)) && !cleared
        });
        let note = if password || cleared || fits {
            None
        } else if had.is_some() {
            Some(
                "Type the password again: the saved one only goes to the server and user it was saved for.",
            )
        } else {
            None
        };
        let clear = Button::new("forget-password")
            .label("Forget the saved password")
            .ghost()
            .small()
            .on_click({
                let clear = self.clear_password.clone();
                move |_, _, cx| {
                    clear.update(cx, |clear, cx| {
                        *clear = true;
                        cx.notify();
                    });
                }
            });
        let sends_login = password || fits || !user.trim().is_empty();
        column()
            .gap(px(10.))
            .child(
                row()
                    .items_end()
                    .gap(px(8.))
                    .child(labelled("Address", field("Server address", &self.host), look).flex_1())
                    .child(labelled("Port", field("Server port", &self.port), look).w(px(84.)))
                    .child(quick("port-ftpsrv", "ftpsrv", FTPSRV_PORT))
                    .child(quick("port-etahen", "etaHEN", ETAHEN_PORT)),
            )
            .child(soft_said(PORT_HINT, look))
            .children(
                trouble
                    .filter(|_| !is_blank)
                    .map(|text| warning("address-trouble", text, look)),
            )
            .child(
                row()
                    .items_end()
                    .gap(px(8.))
                    .child(
                        labelled("Name (optional)", field("Server name", &self.name), look)
                            .flex_1(),
                    )
                    .child(
                        labelled("User (optional)", field("Server user", &self.user), look)
                            .flex_1(),
                    )
                    .child(
                        labelled(
                            if fits {
                                "Password (one is saved)"
                            } else {
                                "Password (optional)"
                            },
                            field("Server password", &self.password),
                            look,
                        )
                        .flex_1(),
                    ),
            )
            .children(note.map(|text| warning("server-password-note", text, look)))
            .when(fits, |this| this.child(row().child(clear)))
            .child(soft_said(
                if sends_login { NOT_PRIVATE } else { LOGIN_HINT },
                look,
            ))
    }
}

/// How a saved server is called in a list.
pub fn server_label(server: &ServerView) -> String {
    let address = crate::uploads::address_text(server);
    let name = plain(&server.name);
    if name == plain(&server.address.host) {
        address
    } else {
        format!("{name} · {address}")
    }
}
