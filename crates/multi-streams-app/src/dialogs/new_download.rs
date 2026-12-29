//! Starting a download: the link is looked at first, then the user has the last word.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::{Disableable as _, Sizable as _, WindowExt as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, FocusHandle, PathPromptOptions, Role, SharedString, Subscription,
    Task, WeakEntity, Window, div, px,
};
use multi_streams_types::display_path::to_display_path;
use multi_streams_types::engine::{Command, LinkId, LinkRequest, PendingLink, Probed, Reply};
use multi_streams_types::error::Error;
use multi_streams_types::format::{format_bytes, format_speed_limit, link_without_login};
use multi_streams_types::ids::{DownloadId, NetworkId};
use multi_streams_types::settings::SettingsPatch;
use multi_streams_types::state::{DownloadStatus, HttpSource, StartRequest, StartSource, Streams};

use super::{Form, found, labelled, open_form, room_for_parts};
use crate::desk::{Desk, is_empty, web_link};
use crate::details::{stream_choice, stream_choices};
use crate::item::plain;
use crate::networks::{Face, shared_subnet};
use crate::ui::{
    Picker, column, failure, icon_button, look, mark, note, picker, read_as, remember, row,
    scroller, soft_said, warning,
};
use crate::window::Shell;

/// Where a proxy could be thought to hide more than it does.
const CHECKED_WITHOUT: &str = "The link itself is checked over Windows’ usual connection, without \
                               a network’s proxy.";

enum Phase {
    /// No link the app can look at.
    Empty,
    Checking,
    Ready(Box<Probed>),
    Refused(String),
}

/// A link that came from outside, with whatever the engine keeps for it.
struct Handed {
    id: LinkId,
    from: Option<String>,
    failed_match: Option<DownloadId>,
}

pub struct NewDownload {
    desk: Entity<Desk>,
    shell: WeakEntity<Shell>,
    link: Entity<InputState>,
    name: Entity<InputState>,
    /// The link as it is used. The field never shows a password that is in a handed-over one.
    url: String,
    /// What the field held when it was last looked at.
    seen: String,
    handed: Option<Handed>,
    phase: Phase,
    /// Which look at a link is the current one. Answers to older ones are dropped.
    look_number: u64,
    /// The failed download that goes when this one starts, as long as the link is still its own.
    instead_of: Option<DownloadId>,
    /// The user has typed a name of their own.
    own_name: bool,
    /// Set by us, so not typed.
    given_name: String,
    folder: PathBuf,
    /// It was picked here, so it is remembered.
    own_folder: bool,
    free: Option<u64>,
    /// The folder the engine is being asked about.
    asked_room: Option<PathBuf>,
    /// What the user changed about the networks here.
    switched: BTreeMap<NetworkId, bool>,
    /// The one a download of a single stream takes.
    only: Option<NetworkId>,
    streams: Streams,
    streams_focus: FocusHandle,
    starting: bool,
    error: Option<String>,
    _look: Task<()>,
    _clock: Task<()>,
    _watch: Vec<Subscription>,
}

/// While there is too little room, it is looked at again this often.
const ROOM_CLOCK: Duration = Duration::from_secs(5);

impl Shell {
    pub(crate) fn open_new_download(
        &mut self,
        link: Option<String>,
        instead_of: Option<DownloadId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = self.new_download.clone() {
            // It is open: a link that comes now is put in, if nothing would be lost.
            if let Some(link) = link {
                form.update(cx, |form, cx| {
                    if form.url.is_empty() {
                        form.set_link(link, window, cx);
                    }
                });
            }
            return;
        }
        if self.is_welcoming || !self.desk.read(cx).is_ready() || window.has_active_dialog(cx) {
            return;
        }
        let shell = cx.entity().downgrade();
        let desk = self.desk.clone();
        let last = self.last_link.clone();
        let form = cx.new(|cx| NewDownload::new(desk, shell, window, cx));
        self.new_download = Some(form.clone());
        open_form("New download", 600., form.clone(), window, cx);
        let waiting = self.waiting_links(cx).pop();
        form.update(cx, |form, cx| {
            form.link.update(cx, |link, cx| link.focus(window, cx));
            match (link, waiting) {
                (Some(link), _) => {
                    form.set_link(link, window, cx);
                    form.instead_of = instead_of;
                }
                (None, Some(waiting)) => form.take(waiting, window, cx),
                (None, None) => {
                    let copied = (form.desk.read(cx).parts().copied)(cx);
                    let copied = copied.as_deref().and_then(web_link).map(str::to_owned);
                    // Not the one that was just started from it.
                    if let Some(link) = copied.filter(|link| Some(link) != last.as_ref()) {
                        form.set_link(link, window, cx);
                    }
                }
            }
        });
        cx.notify();
    }

    /// The links that came from outside and haven't been dealt with here, oldest first.
    pub(crate) fn waiting_links(&self, cx: &gpui_kit::App) -> Vec<PendingLink> {
        let links = &self.desk.read(cx).state().links;
        let waiting = links
            .iter()
            .filter(|link| !self.done_links.contains(&link.id));
        waiting.cloned().collect()
    }

    fn new_download_closed(
        &mut self,
        left: Option<LinkId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_download = None;
        if let Some(link) = left {
            self.done_links.insert(link);
            self.desk.update(cx, |desk, cx| desk.dismiss_link(link, cx));
        }
        cx.notify();
        // Another link may be waiting. After this dialog is gone, so that both don't show at once.
        cx.defer_in(window, |shell, window, cx| shell.follow(window, cx));
    }
}

impl NewDownload {
    fn new(
        desk: Entity<Desk>,
        shell: WeakEntity<Shell>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let link = cx.new(|cx| InputState::new(window, cx).placeholder("Paste a link: https://…"));
        let name = cx.new(|cx| InputState::new(window, cx));
        let folder = desk.read(cx).destination();
        let watch = vec![
            cx.subscribe_in(
                &link,
                window,
                |this, link, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        let typed = link.read(cx).value().to_string();
                        this.typed(typed, window, cx);
                    }
                },
            ),
            cx.subscribe(&name, |this, name, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.own_name = *name.read(cx).value() != *this.given_name;
                }
            }),
            // The networks and their limits show as they are now.
            cx.observe(&desk, |_, _, cx| cx.notify()),
            // The user may come from making room.
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.ask_for_room(cx);
                }
            }),
        ];
        let clock = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(ROOM_CLOCK).await;
                let going = this.update(cx, |this, cx| {
                    if this.lacks_room().is_some() {
                        this.ask_for_room(cx);
                    }
                });
                if going.is_err() {
                    return;
                }
            }
        });
        let mut form = Self {
            desk,
            shell,
            link,
            name,
            url: String::new(),
            seen: String::new(),
            handed: None,
            phase: Phase::Empty,
            look_number: 0,
            instead_of: None,
            own_name: false,
            given_name: String::new(),
            folder,
            own_folder: false,
            free: None,
            asked_room: None,
            switched: BTreeMap::new(),
            only: None,
            streams: Streams::Auto,
            streams_focus: cx.focus_handle().tab_stop(true),
            starting: false,
            error: None,
            _look: Task::ready(()),
            _clock: clock,
            _watch: watch,
        };
        form.look_for_room(cx);
        form
    }

    // --- the link -------------------------------------------------------------------------------

    fn set_link(&mut self, link: String, window: &mut Window, cx: &mut Context<Self>) {
        self.show_link(&link, window, cx);
        self.use_link(link, std::time::Duration::ZERO, window, cx);
    }

    /// In the field, as one that nobody typed.
    fn show_link(&mut self, link: &str, window: &mut Window, cx: &mut Context<Self>) {
        let shown = plain_link(link);
        self.seen.clone_from(&shown);
        self.link
            .update(cx, |field, cx| field.set_value(shown, window, cx));
        self.handed = None;
        self.instead_of = None;
    }

    fn take(&mut self, link: PendingLink, window: &mut Window, cx: &mut Context<Self>) {
        let from = match (&link.from_browser, &link.signed_in_to) {
            (Some(browser), Some(host)) => Some(format!(
                "From {} · with your {} sign-in",
                plain(browser),
                plain(host)
            )),
            (Some(browser), None) => Some(format!("From {}", plain(browser))),
            _ => None,
        };
        match link.probe {
            Some(probe) => {
                self.show_link(&link.url, window, cx);
                let probed = Probed {
                    probe,
                    failed_match: link.failed_match,
                };
                self.use_found(link.url, probed, window, cx);
                self.error = link.problem.map(|problem| {
                    format!(
                        "It couldn’t start by itself. {}",
                        plain(problem.user_text())
                    )
                });
            }
            None => self.set_link(link.url, window, cx),
        }
        self.handed = Some(Handed {
            id: link.id,
            from,
            failed_match: link.failed_match,
        });
    }

    fn typed(&mut self, typed: String, window: &mut Window, cx: &mut Context<Self>) {
        if typed == self.seen {
            return;
        }
        self.seen.clone_from(&typed);
        self.instead_of = None;
        // An edited link isn't the one that was handed over, nor has it that one's sign-in.
        if let Some(handed) = self.handed.take() {
            let id = handed.id;
            self.desk.update(cx, |desk, cx| desk.dismiss_link(id, cx));
            let _ = self
                .shell
                .update(cx, |shell, _| shell.done_links.insert(id));
        }
        let after = self.desk.read(cx).parts().probe_after;
        self.use_link(typed.trim().to_owned(), after, window, cx);
    }

    /// Lets go of what was known of the link before.
    fn begin_link(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        self.url = url;
        self.error = None;
        self.look_number += 1;
        self._look = Task::ready(());
        self.own_name = false;
        self.give_name(String::new(), window, cx);
        cx.notify();
    }

    /// Uses a link that was looked at when the browser handed it over. A second look could use it up,
    /// and would be without the sign-in.
    fn use_found(
        &mut self,
        url: String,
        probed: Probed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_link(url, window, cx);
        self.looked(self.look_number, Ok(probed), window, cx);
    }

    /// Looks at a link a moment from now, unless another comes first.
    fn use_link(
        &mut self,
        url: String,
        after: std::time::Duration,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_link(url, window, cx);
        let Some(link) = web_link(&self.url).map(str::to_owned) else {
            self.phase = Phase::Empty;
            return;
        };
        self.phase = Phase::Checking;
        let number = self.look_number;
        let engine = self.desk.read(cx).parts().engine.clone();
        self._look = cx.spawn_in(window, async move |this, cx| {
            if !after.is_zero() {
                cx.background_executor().timer(after).await;
            }
            let answer = engine
                .probe(LinkRequest {
                    url: link,
                    browser: None,
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.looked(number, answer, window, cx);
            });
        });
    }

    fn looked(
        &mut self,
        number: u64,
        answer: Result<Probed, Error>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if number != self.look_number {
            return;
        }
        match answer {
            Ok(probed) => {
                // A name typed while it was looked at stays.
                if !self.own_name {
                    self.give_name(plain(&probed.probe.suggested_file_name), window, cx);
                }
                self.phase = Phase::Ready(Box::new(probed));
            }
            Err(error) => self.phase = Phase::Refused(plain(error.user_text())),
        }
        cx.notify();
    }

    fn give_name(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.given_name.clone_from(&name);
        self.name
            .update(cx, |field, cx| field.set_value(name, window, cx));
    }

    fn probed(&self) -> Option<&Probed> {
        match &self.phase {
            Phase::Ready(probed) => Some(probed),
            _ => None,
        }
    }

    /// It can only be fetched in one go, over one network.
    fn is_single(&self) -> bool {
        self.probed().is_some_and(|probed| {
            !can_split(probed.probe.supports_ranges, probed.probe.total_bytes)
        })
    }

    // --- where to and over what -----------------------------------------------------------------

    /// For another folder: what is known is of the one before.
    fn look_for_room(&mut self, cx: &mut Context<Self>) {
        self.free = None;
        self.ask_for_room(cx);
    }

    /// Once more. Until the answer, what was known stands.
    fn ask_for_room(&mut self, cx: &mut Context<Self>) {
        let folder = self.folder.clone();
        if self.asked_room.as_ref() == Some(&folder) {
            return;
        }
        self.asked_room = Some(folder.clone());
        let answer = self.desk.read(cx).parts().engine.free_space(folder.clone());
        cx.spawn(async move |this, cx| {
            // A drive that can't say is not a reason to refuse the download.
            let free = answer.await.ok().flatten();
            let _ = this.update(cx, |this, cx| {
                if this.asked_room.as_ref() == Some(&folder) {
                    this.asked_room = None;
                }
                if this.folder == folder && this.free != free {
                    this.free = free;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Save here".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(folders))) = picked.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(folder) = folders.into_iter().next() {
                    this.folder = folder;
                    this.own_folder = true;
                    // It was about the folder before, most likely.
                    this.error = None;
                    this.look_for_room(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn is_on(&self, face: &Face) -> bool {
        let as_before = !face.preference.off;
        !face.is_at_limit() && self.switched.get(&face.id).copied().unwrap_or(as_before)
    }

    /// The networks it would start on.
    fn chosen(&self, cx: &Context<Self>) -> Vec<NetworkId> {
        let faces = self.desk.read(cx).faces();
        let usable = || faces.visible().filter(|face| !face.is_at_limit());
        let on: Vec<NetworkId> = usable()
            .filter(|face| self.is_on(face))
            .map(|face| face.id.clone())
            .collect();
        if self.is_single() {
            let picked = self
                .only
                .clone()
                .filter(|id| usable().any(|face| face.id == *id));
            let first = || {
                on.first()
                    .cloned()
                    .or_else(|| usable().next().map(|face| face.id.clone()))
            };
            return picked.or_else(first).into_iter().collect();
        }
        if on.is_empty() {
            // One always takes part.
            return usable()
                .next()
                .map(|face| face.id.clone())
                .into_iter()
                .collect();
        }
        on
    }

    fn switch(&mut self, id: NetworkId, on: bool, cx: &mut Context<Self>) {
        if self.is_single() {
            self.only = Some(id);
        } else if on || self.chosen(cx).iter().any(|other| *other != id) {
            self.switched.insert(id, on);
        }
        cx.notify();
    }

    fn lacks_room(&self) -> Option<(u64, u64)> {
        let needed = self.probed()?.probe.total_bytes?;
        let free = self.free?;
        (needed > free).then_some((needed, free))
    }

    fn may_start(&self, cx: &Context<Self>) -> bool {
        self.probed().is_some()
            && !self.starting
            && self.lacks_room().is_none()
            && !self.chosen(cx).is_empty()
    }

    // --- starting -------------------------------------------------------------------------------

    fn request(&self, cx: &Context<Self>) -> Option<StartRequest> {
        let probe = &self.probed()?.probe;
        let typed = self.name.read(cx).value().trim().to_owned();
        let single = self.is_single();
        let redirected = probe.final_url != probe.requested_url;
        Some(StartRequest {
            url: probe.final_url.clone(),
            destination_dir: self.folder.clone(),
            suggested_file_name: if self.own_name && !typed.is_empty() {
                typed
            } else {
                probe.suggested_file_name.clone()
            },
            total_bytes: probe.total_bytes.unwrap_or(0),
            networks: self.chosen(cx),
            source: StartSource::Http(HttpSource {
                requested_url: redirected.then(|| probe.requested_url.clone()),
                supports_ranges: probe.supports_ranges,
                validators: probe.validators.clone(),
                streams: if single { Streams::Auto } else { self.streams },
                browser: None,
            }),
        })
    }

    /// What to keep for the next one: the networks left out, and the folder.
    fn to_remember(&self, chosen: &[NetworkId], cx: &Context<Self>) -> Option<SettingsPatch> {
        let desk = self.desk.read(cx);
        let settings = desk.settings();
        let mut patch = SettingsPatch::default();
        if !self.is_single() {
            let mut all = settings.network_preferences.clone();
            for face in desk.faces().visible().filter(|face| !face.is_at_limit()) {
                let off = !chosen.contains(&face.id);
                if off != face.preference.off {
                    all.entry(face.id.clone()).or_default().off = off;
                }
            }
            if all != settings.network_preferences {
                patch.network_preferences = Some(all);
            }
        }
        if self.own_folder && settings.default_destination_dir.is_none() {
            patch.destination_dir = Some(Some(self.folder.clone()));
        }
        (!is_empty(&patch)).then_some(patch)
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_start(cx) {
            return;
        }
        let Some(request) = self.request(cx) else {
            return;
        };
        let remember = self.to_remember(&request.networks, cx);
        let link = self.handed.as_ref().map(|handed| handed.id);
        let command = Command::Start {
            request: Box::new(request),
            link,
        };
        let url = self.url.clone();
        self.finish(command, remember, link, Some(url), window, cx);
    }

    /// Goes on with the failed download this link is for.
    fn resume_failed(&mut self, id: DownloadId, window: &mut Window, cx: &mut Context<Self>) {
        let link = self.handed.as_ref().map(|handed| handed.id);
        let command = match link {
            Some(link) => Command::ResumeFromLink { link, id },
            None => Command::Relink {
                id,
                link: LinkRequest {
                    url: self.url.clone(),
                    browser: None,
                },
                force: false,
            },
        };
        self.finish_with(command, None, link, None, Some(id), window, cx);
    }

    fn finish(
        &mut self,
        command: Command,
        remember: Option<SettingsPatch>,
        link: Option<LinkId>,
        url: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_with(command, remember, link, url, None, window, cx);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "what is known now and needed after the answer"
    )]
    fn finish_with(
        &mut self,
        command: Command,
        remember: Option<SettingsPatch>,
        link: Option<LinkId>,
        url: Option<String>,
        id: Option<DownloadId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if std::mem::replace(&mut self.starting, true) {
            return;
        }
        self.error = None;
        cx.notify();
        let engine = self.desk.read(cx).parts().engine.clone();
        // It goes first, as its file still has the name that the new one is to get.
        let there = |id: &DownloadId| self.desk.read(cx).find(*id).is_some();
        let replaced = self.instead_of.filter(there);
        cx.spawn_in(window, async move |this, cx| {
            let answer = async {
                if let Some(id) = replaced {
                    let recycle = false;
                    engine.send(Command::Remove { id, recycle }).await?;
                }
                engine.send(command).await
            };
            let answer = answer.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.starting = false;
                cx.notify();
                let started = match answer {
                    Ok(Reply::Started(id)) => Some(id),
                    Ok(_) => id,
                    Err(error) => {
                        this.error = Some(plain(error.user_text()));
                        return;
                    }
                };
                if let Some(patch) = remember {
                    this.desk.update(cx, |desk, cx| desk.change(patch, cx));
                }
                // The engine lets go of it by itself.
                this.handed = None;
                let _ = this.shell.update(cx, |shell, cx| {
                    shell.done_links.extend(link);
                    if url.is_some() {
                        shell.last_link = url;
                    }
                    if let Some(id) = started {
                        shell.show_started(id, cx);
                    }
                });
                this.close(window, cx);
            });
        })
        .detach();
    }

    // --- drawing --------------------------------------------------------------------------------

    fn go_word(&self, cx: &Context<Self>) -> &'static str {
        let desk = self.desk.read(cx);
        let busy = |status: &DownloadStatus| {
            matches!(
                status,
                DownloadStatus::Downloading | DownloadStatus::Queued { .. }
            )
        };
        let running = desk
            .state()
            .downloads
            .iter()
            .filter(|held| busy(&held.info.status));
        match self.phase {
            _ if self.starting => "Starting",
            Phase::Checking => "Checking",
            _ if desk.schedule_wait().is_some() => "Add to scheduled queue",
            _ if !(desk.settings().downloads_at_once).has_room(running.count()) => "Add to queue",
            _ => "Download",
        }
    }

    fn link_part(&self, cx: &mut Context<Self>) -> AnyElement {
        let look = look(cx);
        let field = Input::new(&self.link)
            .aria_label("Link")
            .cleanable(true)
            .disabled(self.starting);
        let state = match &self.phase {
            Phase::Checking => Some(note("link-state", "Checking the link…", &look)),
            Phase::Refused(why) => Some(failure("link-state", why, &look)),
            Phase::Empty if !self.url.is_empty() => Some(warning(
                "link-state",
                "Paste a link that starts with https:// or http://.",
                &look,
            )),
            _ => None,
        };
        let from = self.handed.as_ref().and_then(|handed| handed.from.clone());
        column()
            .gap(px(4.))
            .child(labelled(
                "Link",
                div().child(field).on_prepaint(remember("link-field")),
                &look,
            ))
            .children(from.map(|from| soft_said(from, &look)))
            .children(state)
            .children(self.other_links(cx))
            .children(self.failed_part(cx))
            .into_any_element()
    }

    /// The way to the other links that wait.
    fn other_links(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let at = self.handed.as_ref()?.id;
        let shell = self.shell.upgrade()?;
        let mut links = shell.read(cx).waiting_links(cx);
        links.reverse();
        let place = links.iter().position(|link| link.id == at)?;
        if links.len() < 2 {
            return None;
        }
        let look = look(cx);
        let count = links.len();
        let step = |id: &'static str, icon, name: &'static str, to: Option<PendingLink>| {
            icon_button(id, icon, name)
                .disabled(to.is_none() || self.starting)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(link) = to.clone() {
                        this.take(link, window, cx);
                    }
                }))
        };
        let before = place.checked_sub(1).and_then(|at| links.get(at).cloned());
        let after = links.get(place + 1).cloned();
        Some(
            row()
                .gap(px(6.))
                .child(step(
                    "previous-link",
                    IconName::ChevronLeft,
                    "Previous download",
                    before,
                ))
                .child(soft_said(format!("{} of {count}", place + 1), &look))
                .child(
                    div()
                        .child(step(
                            "next-link",
                            IconName::ChevronRight,
                            "Next download",
                            after,
                        ))
                        .on_prepaint(remember("next-link")),
                )
                .into_any_element(),
        )
    }

    fn failed_part(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let handed = self.handed.as_ref().and_then(|handed| handed.failed_match);
        let id = handed.or_else(|| self.probed()?.failed_match)?;
        let item = self
            .desk
            .read(cx)
            .find(id)
            // Not the one that this is instead of.
            .filter(|item| item.is_failed() && self.instead_of != Some(id))?;
        let text = format!(
            "Same file as {}, which failed. Resume that instead?",
            item.name()
        );
        let resume = Button::new("resume-it")
            .label("Resume it")
            .outline()
            .small()
            .disabled(self.starting)
            .on_click(cx.listener(move |this, _, window, cx| this.resume_failed(id, window, cx)));
        Some(
            row()
                .gap(px(8.))
                .child(LiveRegion::new("failed-match", text).flex_1().min_w_0())
                .child(found("resume-it", resume))
                .into_any_element(),
        )
    }

    fn file_part(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let probe = &self.probed()?.probe;
        let look = look(cx);
        let mut facts = vec![match probe.total_bytes {
            Some(bytes) => format_bytes(bytes as f64),
            None => "size unknown".to_owned(),
        }];
        if probe.supports_ranges {
            facts.push("resumable".into());
        }
        let single = self.is_single().then_some(match probe.total_bytes {
            None => "Uses one connection. The file size is unknown.",
            Some(_) => "Uses one connection. This server doesn’t support parallel downloads.",
        });
        let field = Input::new(&self.name)
            .aria_label("File name")
            .disabled(self.starting);
        Some(
            labelled(
                "File name",
                div().child(field).on_prepaint(remember("file-name")),
                &look,
            )
            .child(note("file-facts", facts.join(" · "), &look))
            .children(single.map(|text| soft_said(text, &look)))
            .into_any_element(),
        )
    }

    fn folder_part(&self, cx: &mut Context<Self>) -> AnyElement {
        let look = look(cx);
        let desk = self.desk.read(cx);
        let path = plain(&to_display_path(
            &self.folder.to_string_lossy(),
            desk.home(),
        ));
        let free = self
            .free
            .map(|free| format!(" ({} free)", format_bytes(free as f64)));
        let change = Button::new("change-folder")
            .label("Change")
            .outline()
            .small()
            .accessibility_label("Change the folder")
            .disabled(self.starting)
            .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx)));
        let text = format!("{path}{}", free.unwrap_or_default());
        labelled(
            "Save to",
            row()
                .gap(px(8.))
                .child(
                    read_as(div().id("folder"), format!("Save to: {text}"))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(text.clone()),
                )
                .child(change),
            &look,
        )
        .into_any_element()
    }

    fn networks_part(&self, cx: &mut Context<Self>) -> AnyElement {
        let look = look(cx);
        let desk = self.desk.read(cx);
        let unit = desk.unit();
        let faces = desk.faces();
        let networks = &desk.state().networks;
        let chosen: BTreeSet<NetworkId> = self.chosen(cx).into_iter().collect();
        let chips: Vec<AnyElement> = faces
            .visible()
            .map(|face| {
                let on = chosen.contains(&face.id);
                let at_limit = face.is_at_limit();
                let limit = face.preference.speed_limit.map(|limit| {
                    format!(
                        "Limited to {}",
                        format_speed_limit(limit.get() as f64, unit)
                    )
                });
                let extra = if at_limit {
                    Some("Data limit reached".into())
                } else {
                    limit
                };
                let id = face.id.clone();
                let name = face.name.clone();
                let label = match &extra {
                    Some(extra) => format!("{name}, {extra}"),
                    None => name.clone(),
                };
                let tick = Checkbox::new(SharedString::from(format!("chip-{}", id.as_str())))
                    .accessibility_label(format!("Use {label}"))
                    .checked(on)
                    .disabled(at_limit || self.starting)
                    .on_change(cx.listener(move |this, on: &bool, _, cx| {
                        this.switch(id.clone(), *on, cx);
                    }));
                row()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(look.radius)
                    .border_1()
                    .border_color(if on { look.accent } else { look.main.line })
                    .child(
                        div()
                            .child(tick)
                            .on_prepaint(remember(format!("chip-{name}"))),
                    )
                    .child(
                        mark(&look, look.main.swatch(face.swatch))
                            .h(px(12.))
                            .when(!on, |this| this.opacity(0.4)),
                    )
                    .child(name)
                    .children(extra.map(|extra| soft_said(extra, &look)))
                    .into_any_element()
            })
            .collect();
        let none = chips.is_empty().then(|| {
            let text = match (&networks.found, &networks.error) {
                (_, Some(_)) => "Multi Streams couldn’t list this computer’s networks.",
                (None, _) => "Looking for networks…",
                _ => {
                    "No networks connected. Join a Wi-Fi network, plug in Ethernet, or connect \
                     your phone using USB tethering."
                }
            };
            let again = Button::new("scan-for-networks")
                .label("Scan again")
                .outline()
                .small()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.desk.update(cx, |desk, cx| desk.look_for_networks(cx));
                }));
            row()
                .gap(px(8.))
                .child(LiveRegion::new("no-networks", text).flex_1().min_w_0())
                .child(again)
        });
        let has_proxy = faces.visible().any(|face| {
            let proxy = face.preference.proxy.as_ref();
            proxy.is_some_and(|proxy| proxy.enabled)
        });
        labelled(
            "Networks",
            div()
                .id("chips")
                .role(Role::Group)
                .aria_label("Networks")
                .flex()
                .flex_wrap()
                .gap(px(8.))
                .children(chips)
                .children(none),
            &look,
        )
        .children(has_proxy.then(|| soft_said(CHECKED_WITHOUT, &look)))
        .into_any_element()
    }

    fn streams_part(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.probed()?;
        if self.is_single() {
            return None;
        }
        let look = look(cx);
        let choices = stream_choices(self.streams);
        let this = cx.entity();
        let control = Picker {
            id: "new-streams",
            name: "Streams per network".into(),
            focus: self.streams_focus.clone(),
            choices: choices
                .iter()
                .map(|streams| stream_choice(*streams, *streams == self.streams))
                .collect(),
            enabled: !self.starting,
        };
        let control = picker(
            control,
            &look,
            &look.main,
            window,
            cx,
            move |index, _, cx| {
                this.update(cx, |this, cx| {
                    this.streams = choices[index];
                    cx.notify();
                });
            },
        );
        Some(
            labelled("Streams per network", div().flex().child(control), &look)
                .child(soft_said(
                    "You can change this while it downloads, without starting over.",
                    &look,
                ))
                .into_any_element(),
        )
    }

    fn warnings(&self, cx: &Context<Self>) -> Vec<String> {
        let desk = self.desk.read(cx);
        let faces = desk.faces();
        let chosen = self.chosen(cx);
        let name = |id: &NetworkId| {
            faces
                .get(id)
                .map(|face| face.name.clone())
                .unwrap_or_default()
        };
        let mut texts = Vec::new();
        if let Some((needed, free)) = self.lacks_room() {
            texts.push(format!(
                "Not enough disk space: this download needs {}, but only {} is free on this drive.",
                format_bytes(needed as f64),
                format_bytes(free as f64)
            ));
        }
        if chosen.is_empty() && faces.visible().next().is_some() {
            texts.push(
                "Every network has reached its data limit. Raise one in Speed & data limits."
                    .into(),
            );
        }
        if let Some((a, b, subnet)) = shared_subnet(desk.state(), &chosen) {
            texts.push(format!(
                "{} and {} share a subnet ({subnet}), so the computer sends both down one route \
                 and they can’t be combined.",
                name(&a),
                name(&b)
            ));
        }
        if self.is_single() && faces.visible().count() > 1 {
            texts.push("This download uses one connection on one network.".into());
        }
        texts
    }
}

/// A link is shown without the login in it.
fn plain_link(link: &str) -> String {
    link_without_login(link)
}

/// Whether it can be fetched in parts: the server sends any part, of a size that is known.
fn can_split(supports_ranges: bool, total_bytes: Option<u64>) -> bool {
    supports_ranges && total_bytes.is_some_and(|bytes| bytes > 0)
}

impl Form for NewDownload {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start(window, cx);
    }

    fn may_close(&self) -> bool {
        !self.starting
    }

    fn closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // An answer that is still on its way has nobody to go to.
        self.look_number += 1;
        self._look = Task::ready(());
        let left = self.handed.take().map(|handed| handed.id);
        let _ = self.shell.update(cx, |shell, cx| {
            shell.new_download_closed(left, window, cx);
        });
    }
}

impl Render for NewDownload {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let busy = self.starting || matches!(self.phase, Phase::Checking);
        let cancel = Button::new("cancel")
            .label("Cancel")
            .outline()
            .disabled(self.starting)
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let go = Button::new("download")
            .label(self.go_word(cx))
            .primary()
            .loading(busy)
            .disabled(!self.may_start(cx))
            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx)));
        let warnings = self.warnings(cx).join(" ");
        let extras = usize::from(!warnings.is_empty()) + usize::from(self.error.is_some());
        column()
            .gap(px(12.))
            .text_size(look.text)
            .child(
                scroller("new-download-parts")
                    .max_h(room_for_parts(430., extras, window))
                    // Room for the focus rings at the edges.
                    .p(px(3.))
                    .pr(px(16.))
                    .child(
                        column()
                            .gap(px(14.))
                            .child(self.link_part(cx))
                            .children(self.file_part(cx))
                            .child(self.folder_part(cx))
                            .child(self.networks_part(cx))
                            .children(self.streams_part(window, cx)),
                    ),
            )
            .when(!warnings.is_empty(), |this| {
                this.child(warning("warnings", warnings, &look))
            })
            .children(
                self.error
                    .as_ref()
                    .map(|error| failure("start-error", error, &look)),
            )
            .child(
                row()
                    .justify_end()
                    .gap(px(8.))
                    .child(found("cancel", cancel))
                    .child(found("download", go)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_file_of_known_size_can_be_split() {
        assert!(can_split(true, Some(5)));
        assert!(!can_split(false, Some(5)));
        assert!(!can_split(true, None));
        assert!(!can_split(true, Some(0)));
    }

    #[test]
    fn a_login_in_a_link_is_never_shown() {
        let shown = plain_link("https://me:secret@a.test/file.bin");
        assert!(
            !shown.contains("secret") && shown.contains("a.test/file.bin"),
            "{shown}"
        );
        assert_eq!(plain_link("https://a.test/x?y=1"), "https://a.test/x?y=1");
    }
}
