//! Starting an upload: what to send, which server, which folder there.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::poll_fn;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, WindowExt as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, ExternalPaths, FocusHandle, PathPromptOptions, Role, SharedString,
    Subscription, WeakEntity, Window, div, px,
};
use multi_streams_types::display_path::to_display_path;
use multi_streams_types::engine::Command;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::format::{file_name_from_path, format_bytes};
use multi_streams_types::ids::{DownloadId, NetworkId, ServerId};
use multi_streams_types::remote::{
    FilesAtOnce, Listing, RemoteName, RemotePath, ResumeSupport, ServerDraft, ServerPlace,
    ServerView,
};
use multi_streams_types::settings::PasswordChange;
use multi_streams_types::state::DownloadStatus;
use multi_streams_types::upload::{IfExists, SourceSummary, UploadRequest};

use super::remote_folder::{Picked, RemoteFolder};
use super::server_fields::{FIRST_FOLDER, ServerFields, server_label};
use super::{Form, found, labelled, open_form};
use crate::desk::Desk;
use crate::item::plain;
use crate::look::Look;
use crate::networks::Face;
use crate::ui::{
    Choice, Picker, column, failure, icon_button, look, mark, note, picker, remember, row,
    scroller, scroller_as, soft_said, warning,
};
use crate::uploads::{
    IF_EXISTS, NO_RESUME, OPEN_SERVER, files_choices, files_text, files_word, near, resume_text,
    software_text, unreached_text,
};
use crate::window::Shell;

/// How long it is waited to hear whether the folder is there, before the upload is started without
/// knowing. It waits for a server that sleeps, and the form needn't.
pub const LOOK_FOR: Duration = Duration::from_secs(4);

/// How many of the things to send are listed. The rest are counted.
const MOST_LISTED: usize = 200;

enum Sight {
    Looking,
    Ready(Box<SourceSummary>),
    Refused(String),
}

/// Something the user picked to be sent. Only ever read.
struct Source {
    /// Rises from one to the next, so that an answer finds its own among thousands at once.
    number: u64,
    path: PathBuf,
    state: Sight,
}

impl Source {
    fn summary(&self) -> Option<&SourceSummary> {
        match &self.state {
            Sight::Ready(summary) => Some(summary),
            _ => None,
        }
    }

    fn name(&self) -> String {
        plain(file_name_from_path(&self.path.to_string_lossy()))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Busy {
    Connecting,
    Starting,
}

pub struct NewUpload {
    desk: Entity<Desk>,
    shell: WeakEntity<Shell>,
    sources: Vec<Source>,
    /// The paths of `sources`.
    known: HashSet<PathBuf>,
    /// The number of the next source, and of the next try to connect.
    next: u64,
    /// The saved server it goes to, unless `fields` has one that is new.
    server: Option<ServerId>,
    fields: Option<ServerFields>,
    /// What the last try to reach the server gave.
    connected: Option<Result<String, String>>,
    folder: Entity<InputState>,
    /// The name on the server, for one thing only.
    name: Entity<InputState>,
    /// Set by us, so not typed.
    given_name: String,
    if_exists: IfExists,
    check_whole: bool,
    files_at_once: FilesAtOnce,
    /// What the user changed about the networks here.
    switched: BTreeMap<NetworkId, bool>,
    browser: Option<(Entity<RemoteFolder>, Subscription)>,
    /// This folder isn't on the server, and whether to make it is asked.
    missing: Option<RemotePath>,
    busy: Option<Busy>,
    /// The try to connect whose answer is waited for.
    trying: u64,
    error: Option<String>,
    add_focus: FocusHandle,
    connect_focus: FocusHandle,
    go_focus: FocusHandle,
    exists_focus: FocusHandle,
    files_focus: FocusHandle,
    _watch: Vec<Subscription>,
}

impl Shell {
    /// Opens the form with these to send, or adds them to the one that is open.
    pub(crate) fn open_new_upload(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = self.new_upload.clone() {
            form.update(cx, |form, cx| form.add(paths, window, cx));
            return;
        }
        if self.is_welcoming || !self.desk.read(cx).is_ready() || window.has_active_dialog(cx) {
            return;
        }
        let shell = cx.entity().downgrade();
        let desk = self.desk.clone();
        let form = cx.new(|cx| NewUpload::new(desk, shell, window, cx));
        self.new_upload = Some(form.clone());
        open_form("New upload", 640., form.clone(), window, cx);
        form.update(cx, |form, cx| {
            let has_some = !paths.is_empty();
            form.add(paths, window, cx);
            match &form.fields {
                _ if !has_some => window.focus(&form.add_focus, cx),
                Some(fields) => fields.host.update(cx, |host, cx| host.focus(window, cx)),
                None => window.focus(&form.go_focus, cx),
            }
        });
        cx.notify();
    }
}

impl NewUpload {
    fn new(
        desk: Entity<Desk>,
        shell: WeakEntity<Shell>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let folder = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("/")
                .default_value(FIRST_FOLDER)
        });
        let name = cx.new(|cx| InputState::new(window, cx));
        let watch = vec![
            cx.subscribe(&folder, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.missing = None;
                    this.error = None;
                    cx.notify();
                }
            }),
            cx.observe(&name, |_, _, cx| cx.notify()),
            cx.observe(&desk, |_, _, cx| cx.notify()),
        ];
        let mut form = Self {
            desk,
            shell,
            sources: Vec::new(),
            known: HashSet::new(),
            next: 0,
            server: None,
            fields: None,
            connected: None,
            folder,
            name,
            given_name: String::new(),
            if_exists: IfExists::default(),
            check_whole: false,
            files_at_once: FilesAtOnce::Auto,
            switched: BTreeMap::new(),
            browser: None,
            missing: None,
            busy: None,
            trying: 0,
            error: None,
            add_focus: cx.focus_handle(),
            connect_focus: cx.focus_handle(),
            go_focus: cx.focus_handle(),
            exists_focus: cx.focus_handle().tab_stop(true),
            files_focus: cx.focus_handle().tab_stop(true),
            _watch: watch,
        };
        let last = form.desk.read(cx).last_server();
        form.choose(last, window, cx);
        form
    }

    // --- what to send ---------------------------------------------------------------------------

    fn add(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy == Some(Busy::Starting) {
            return;
        }
        for path in paths {
            if !self.known.insert(path.clone()) {
                continue;
            }
            let number = self.number();
            let engine = &self.desk.read(cx).parts().engine;
            let answer = engine.look_at_source(path.clone());
            self.sources.push(Source {
                number,
                path,
                state: Sight::Looking,
            });
            cx.spawn_in(window, async move |this, cx| {
                let answer = answer.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    // It may have been taken out meanwhile.
                    if let Some(at) = this.place_of(number) {
                        this.sources[at].state = match answer {
                            Ok(summary) => Sight::Ready(Box::new(summary)),
                            Err(error) => Sight::Refused(plain(error.user_text())),
                        };
                    }
                    this.offer_name(window, cx);
                    cx.notify();
                });
            })
            .detach();
        }
        self.offer_name(window, cx);
        cx.notify();
    }

    fn number(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn place_of(&self, number: u64) -> Option<usize> {
        let place = self.sources.binary_search_by_key(&number, |one| one.number);
        place.ok()
    }

    fn take_out(&mut self, number: u64) {
        if let Some(at) = self.place_of(number) {
            let source = self.sources.remove(at);
            self.known.remove(&source.path);
        }
    }

    fn pick(&mut self, folders: bool, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: !folders,
            directories: folders,
            multiple: true,
            prompt: Some("Add".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| this.add(paths, window, cx));
        })
        .detach();
    }

    /// The one thing to send, if it is only one: that can get another name.
    fn single(&self) -> Option<&SourceSummary> {
        match &self.sources[..] {
            [one] => one.summary(),
            _ => None,
        }
    }

    fn offer_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let offered = self.single().map(|summary| {
            let name = summary.name.as_ref();
            name.map(|name| name.text().into_owned())
                .unwrap_or_default()
        });
        let offered = offered.unwrap_or_default();
        let typed = *self.name.read(cx).value() != *self.given_name;
        if offered == self.given_name || typed && !offered.is_empty() {
            return;
        }
        self.given_name.clone_from(&offered);
        self.name
            .update(cx, |field, cx| field.set_value(offered, window, cx));
    }

    // --- the server -----------------------------------------------------------------------------

    /// Takes a saved server, or the fields for a new one.
    fn choose(&mut self, id: Option<ServerId>, window: &mut Window, cx: &mut Context<Self>) {
        let server = id.and_then(|id| self.desk.read(cx).server(id).cloned());
        self.connected = None;
        self.missing = None;
        self.error = None;
        self.server = server.as_ref().map(|server| server.id);
        let folder = match &server {
            Some(server) => {
                self.fields = None;
                self.files_at_once = server.files_at_once;
                server.start_folder.to_string()
            }
            None => {
                self.fields = Some(ServerFields::new(None, window, cx));
                FIRST_FOLDER.to_owned()
            }
        };
        self.folder
            .update(cx, |field, cx| field.set_value(folder, window, cx));
        cx.notify();
    }

    fn view<'a>(&self, cx: &'a Context<Self>) -> Option<&'a ServerView> {
        self.desk.read(cx).server(self.server?)
    }

    fn folder_path(&self, cx: &Context<Self>) -> Result<RemotePath, Error> {
        // Typed on Windows, so a backslash is meant as a slash.
        let typed = self.folder.read(cx).value().trim().replace('\\', "/");
        if typed.split('/').any(|part| part == "..") {
            return Err(Error::new(
                ErrorKind::InvalidRequest,
                "Write the whole folder without “..”, like this: /data/files",
            ));
        }
        RemotePath::parse(typed)
    }

    /// To correct the address or the login of the chosen one.
    fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(server) = self.view(cx).cloned() else {
            return;
        };
        let fields = ServerFields::new(Some(&server), window, cx);
        fields.host.update(cx, |host, cx| host.focus(window, cx));
        self.fields = Some(fields);
        self.connected = None;
        cx.notify();
    }

    /// The saved server that the fields are about: the one being changed, or one there is already for
    /// what is typed, which must not be saved twice.
    fn known_server(&self, cx: &Context<Self>) -> Option<ServerId> {
        let Some(fields) = &self.fields else {
            return self.server;
        };
        fields.id.or_else(|| {
            let typed = fields.typed_address(cx)?;
            let mut servers = self.desk.read(cx).servers().iter();
            let same = servers.find(|server| server.address.is_same_login(&typed));
            same.map(|server| server.id)
        })
    }

    /// What is typed for a server that is new or changed.
    fn save_first(&self, cx: &Context<Self>) -> Result<Option<ServerDraft>, String> {
        let Some(fields) = &self.fields else {
            return Ok(None);
        };
        let folder = self.folder_path(cx);
        let folder = folder.map_err(|error| plain(error.user_text()))?;
        let mut draft = fields.draft(folder, self.files_at_once, cx)?;
        if fields.id.is_none()
            && draft.name == draft.address.host
            && let Some(same) = self.known_server(cx)
            && let Some(same) = self.desk.read(cx).server(same)
        {
            draft.name.clone_from(&same.name);
        }
        Ok(Some(draft))
    }

    /// It is saved now: only what the user types can make it another one again.
    fn is_saved(&mut self, id: ServerId, draft: &ServerDraft) {
        self.server = Some(id);
        if let Some(fields) = &mut self.fields {
            fields.saved(ServerView {
                id,
                name: draft.name.clone(),
                address: draft.address.clone(),
                has_password: matches!(draft.password, Some(PasswordChange::Set(_))),
                start_folder: draft.start_folder.clone(),
                files_at_once: draft.files_at_once,
                greeting: None,
                resume: ResumeSupport::Unknown,
            });
        }
    }

    /// Reaches the server and, if wanted, shows its folders.
    fn connect(&mut self, browse: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.error = None;
        let draft = match self.save_first(cx) {
            Ok(draft) => draft,
            Err(why) => {
                self.connected = Some(Err(why));
                cx.notify();
                return;
            }
        };
        if browse && draft.is_none() {
            self.browse(window, cx);
            return;
        }
        self.connected = None;
        self.busy = Some(Busy::Connecting);
        cx.notify();
        let engine = self.desk.read(cx).parts().engine.clone();
        let known = self.known_server(cx);
        let address = match &draft {
            Some(draft) => Some(draft.address.clone()),
            None => self.view(cx).map(|server| server.address.clone()),
        };
        let number = self.number();
        self.trying = number;
        cx.spawn_in(window, async move |this, cx| {
            // A new one, or a changed one, is saved only once it has answered: a wrong address
            // would otherwise be offered the next time.
            let answer = match (draft, known) {
                (Some(draft), known) => engine.connect_server(known, draft).await,
                (None, Some(id)) => {
                    let test = engine.test_server(id, None).await;
                    test.map(|test| (id, test))
                }
                (None, None) => return,
            };
            let _ = this.update_in(cx, |this, window, cx| {
                // The user has stopped waiting for this one.
                if this.trying != number || this.busy != Some(Busy::Connecting) {
                    return;
                }
                this.busy = None;
                cx.notify();
                match answer {
                    Ok((id, test)) => {
                        let mut text = format!(
                            "Connected to {}. {}",
                            software_text(&test.greeting),
                            resume_text(test.resume)
                        );
                        if test.is_open {
                            text = format!("{text} {OPEN_SERVER}");
                        }
                        this.connected = Some(Ok(text));
                        this.server = Some(id);
                        this.fields = None;
                        if browse {
                            this.browse(window, cx);
                        }
                    }
                    Err(error) => {
                        this.connected = Some(Err(match &address {
                            Some(address) => unreached_text(&error, address),
                            None => plain(error.user_text()),
                        }));
                    }
                }
            });
        })
        .detach();
    }

    /// Waits no longer for a server that says nothing. What was picked and typed stays.
    fn stop_connecting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy == Some(Busy::Connecting) {
            self.busy = None;
            self.trying = 0;
            window.focus(&self.connect_focus, cx);
            cx.notify();
        }
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(server) = self.server else { return };
        let folder = self.folder_path(cx).unwrap_or(RemotePath::ROOT);
        let desk = self.desk.clone();
        let browser = cx.new(|cx| RemoteFolder::new(desk, server, folder, window, cx));
        let watch = cx.subscribe_in(&browser, window, |this, _, picked: &Picked, window, cx| {
            if let Picked::Folder(folder) = picked {
                let folder = folder.to_string();
                this.folder
                    .update(cx, |field, cx| field.set_value(folder, window, cx));
                this.missing = None;
            }
            this.leave_browser(window, cx);
        });
        self.browser = Some((browser, watch));
        cx.notify();
    }

    fn leave_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.browser = None;
        self.folder.update(cx, |field, cx| field.focus(window, cx));
        cx.notify();
    }

    // --- over what ------------------------------------------------------------------------------

    fn host(&self, cx: &Context<Self>) -> Option<String> {
        match &self.fields {
            Some(fields) => fields.typed_host(cx),
            None => Some(self.view(cx)?.address.host.clone()),
        }
    }

    /// The networks it would start on.
    fn chosen(&self, cx: &Context<Self>) -> Vec<NetworkId> {
        let desk = self.desk.read(cx);
        let faces = desk.faces();
        let found = desk.state().networks.found.as_deref().unwrap_or_default();
        let near = self
            .host(cx)
            .map(|host| near(&host, found))
            .unwrap_or_default();
        let usable = || faces.visible().filter(|face| !face.is_at_limit());
        let has_near = usable().any(|face| near.contains(&face.id));
        let is_on = |face: &&Face| {
            let first = if has_near {
                near.contains(&face.id)
            } else {
                !face.preference.off
            };
            self.switched.get(&face.id).copied().unwrap_or(first)
        };
        let on: Vec<NetworkId> = usable().filter(is_on).map(|face| face.id.clone()).collect();
        if on.is_empty() {
            // One always takes part.
            let first = usable().next().map(|face| face.id.clone());
            return first.into_iter().collect();
        }
        on
    }

    fn switch(&mut self, id: NetworkId, on: bool, cx: &mut Context<Self>) {
        if on || self.chosen(cx).iter().any(|other| *other != id) {
            self.switched.insert(id, on);
        }
        cx.notify();
    }

    // --- starting -------------------------------------------------------------------------------

    /// Why it can't start, once there is something to send.
    fn trouble(&self, cx: &Context<Self>) -> Option<String> {
        let ready = |source: &Source| matches!(source.state, Sight::Ready(_));
        if let Some(fields) = &self.fields {
            // An empty form is no mistake yet; the button just doesn't work. What is wrong with the
            // address is said beside it.
            if fields.typed_address(cx).is_some()
                && let Err(why) = fields.draft(RemotePath::ROOT, self.files_at_once, cx)
            {
                return Some(why.into());
            }
        }
        if let Err(error) = self.folder_path(cx) {
            return Some(plain(error.user_text()));
        }
        if self.single().is_some() && self.typed_name(cx).is_none() {
            return Some("Type a name for it on the server, without / or \\ in it.".into());
        }
        if self.sources.len() > 1 {
            let nameless = |source: &&Source| {
                source
                    .summary()
                    .is_some_and(|summary| summary.name.is_none())
            };
            if let Some(source) = self.sources.iter().find(nameless) {
                return Some(format!(
                    "{} has a name the server can’t take. Take it out and upload it by itself, \
                     where you can give it another.",
                    source.name()
                ));
            }
            if let Some(name) = self.name_of_two() {
                return Some(format!(
                    "Two of these are called {name}, and both would go to the same place. Take one \
                     out, or choose “Keep both” if they are files."
                ));
            }
        }
        if self.sources.iter().any(|source| !ready(source))
            && self
                .sources
                .iter()
                .any(|source| matches!(source.state, Sight::Refused(_)))
        {
            return Some("Take out what can’t be read to go on.".into());
        }
        None
    }

    /// A name that two of them have, unless one of them simply gets another.
    fn name_of_two(&self) -> Option<String> {
        let summaries: Vec<_> = self.sources.iter().filter_map(Source::summary).collect();
        let mut seen = HashMap::new();
        for one in summaries {
            let clear = !one.is_folder && self.if_exists == IfExists::KeepBoth;
            let was_clear = seen.insert(one.name.as_ref(), clear);
            if was_clear.is_some_and(|was| !(was && clear)) {
                return one.name.as_ref().map(|name| plain(&name.text()));
            }
        }
        None
    }

    fn typed_name(&self, cx: &Context<Self>) -> Option<RemoteName> {
        let typed = self.name.read(cx).value().trim().to_owned();
        let summary = self.single()?;
        if typed == self.given_name {
            // Its own bytes, which the text may not show.
            return summary.name.clone();
        }
        RemoteName::new(typed)
    }

    fn may_start(&self, cx: &Context<Self>) -> bool {
        let has_server = match &self.fields {
            Some(fields) => fields.typed_host(cx).is_some(),
            None => self.view(cx).is_some(),
        };
        self.busy.is_none()
            && has_server
            && !self.sources.is_empty()
            && self.sources.iter().all(|source| source.summary().is_some())
            && self.trouble(cx).is_none()
            && !self.chosen(cx).is_empty()
    }

    fn requests(&self, folder: &RemotePath, cx: &Context<Self>) -> Vec<Unsent> {
        let networks = self.chosen(cx);
        let sources = self.sources.iter().filter_map(|source| {
            let summary = source.summary()?;
            Some(Unsent {
                number: source.number,
                source: source.path.clone(),
                name: match self.single() {
                    Some(_) => self.typed_name(cx)?,
                    None => summary.name.clone()?,
                },
                folder: folder.clone(),
                if_exists: self.if_exists,
                check_whole: self.check_whole,
                files_at_once: self.files_at_once,
                networks: networks.clone(),
            })
        });
        sources.collect()
    }

    /// Starts all of them, after making the folder if the user said so.
    fn start(&mut self, make: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_start(cx) {
            return;
        }
        let (Ok(folder), Ok(draft)) = (self.folder_path(cx), self.save_first(cx)) else {
            return;
        };
        let requests = self.requests(&folder, cx);
        self.busy = Some(Busy::Starting);
        self.error = None;
        self.missing = None;
        self.connected = None;
        cx.notify();
        let engine = self.desk.read(cx).parts().engine.clone();
        let known = self.known_server(cx);
        // The folder and the count are remembered with the server, for the next time.
        let remembered = self
            .view(cx)
            .filter(|_| draft.is_none())
            .map(|server| ServerDraft {
                name: server.name.clone(),
                address: server.address.clone(),
                password: None,
                start_folder: folder.clone(),
                files_at_once: if self.has_folder() {
                    self.files_at_once
                } else {
                    server.files_at_once
                },
            });
        let remembered = remembered.filter(|new| {
            self.view(cx).is_some_and(|old| {
                old.start_folder != new.start_folder || old.files_at_once != new.files_at_once
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let done = async {
                let mut server = known;
                if let Some(draft) = draft {
                    let id = engine.save_server(known, draft.clone()).await?;
                    server = Some(id);
                    let _ = this.update(cx, |this, _| this.is_saved(id, &draft));
                }
                let Some(server) = server else {
                    return Err(Error::other("That server isn’t there any more."));
                };
                let patience = cx.background_executor().timer(LOOK_FOR);
                let place = ServerPlace {
                    server,
                    folder: folder.clone(),
                    network: None,
                };
                if make {
                    engine.send(Command::MakeRemoteFolder(place)).await?;
                } else if within(engine.list_remote(place), patience)
                    .await
                    .is_some_and(|answer| is_missing(&answer))
                {
                    // A server that can't be reached now is no reason to stop: the upload waits.
                    return Ok(Begun::NoFolder(folder));
                }
                // Each waits for the disk, which takes many together in little more time than one.
                // Asked for in the order of the list, which the engine keeps.
                let mut requests = requests.into_iter();
                let (mut under_way, mut started) = (VecDeque::new(), Vec::new());
                let mut refused = None;
                loop {
                    // Once one is refused no more are asked for, but those under way may still start.
                    while refused.is_none()
                        && under_way.len() < STARTS_AT_ONCE
                        && let Some(unsent) = requests.next()
                    {
                        let number = unsent.number;
                        let answer = engine.start_upload(unsent.for_server(server));
                        under_way.push_back((number, answer));
                    }
                    let Some((number, answer)) = under_way.pop_front() else {
                        break;
                    };
                    match answer.await {
                        Ok(id) => started.push(id),
                        Err(error) => {
                            refused.get_or_insert(error);
                            continue;
                        }
                    }
                    // Whatever comes after, this one isn't started twice.
                    let _ = this.update(cx, |this, cx| {
                        this.take_out(number);
                        cx.notify();
                    });
                }
                if let Some(error) = refused {
                    return Err(error);
                }
                if let Some(draft) = remembered {
                    // Only a convenience: without it the next one starts in the old folder.
                    let _ = engine.save_server(Some(server), draft).await;
                }
                Ok(Begun::All(started))
            };
            let done = done.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = None;
                cx.notify();
                match done {
                    Ok(Begun::All(started)) => this.started(started, window, cx),
                    Ok(Begun::NoFolder(folder)) => this.missing = Some(folder),
                    Err(error) => {
                        this.error = Some(plain(error.user_text()));
                        if make {
                            // The button that had the keyboard is gone.
                            window.focus(&this.go_focus, cx);
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn started(&mut self, ids: Vec<DownloadId>, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.shell.update(cx, |shell, cx| {
            if let Some(first) = ids.first() {
                shell.show_started(*first, cx);
            }
        });
        self.close(window, cx);
    }

    // --- drawing --------------------------------------------------------------------------------

    fn has_folder(&self) -> bool {
        let mut summaries = self.sources.iter().filter_map(Source::summary);
        summaries.any(|summary| summary.is_folder)
    }

    fn go_word(&self, cx: &Context<Self>) -> &'static str {
        let desk = self.desk.read(cx);
        let busy = |status: &DownloadStatus| {
            matches!(
                status,
                DownloadStatus::Downloading | DownloadStatus::Queued { .. }
            )
        };
        let running = desk.state().downloads.iter();
        let running = running.filter(|held| busy(&held.info.status)).count();
        match self.busy {
            Some(Busy::Starting) => "Starting",
            _ if desk.schedule_wait().is_some() => "Add to scheduled queue",
            _ if !desk.settings().downloads_at_once.has_room(running) => "Add to queue",
            _ => "Upload",
        }
    }

    fn sources_part(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let is_free = self.busy.is_none();
        let files = Button::new("add-files")
            .label("Add files")
            .icon(IconName::FilePlus)
            .outline()
            .disabled(!is_free)
            .track_focus(&self.add_focus)
            .on_click(cx.listener(|this, _, window, cx| this.pick(false, window, cx)));
        let folder = Button::new("add-folder")
            .label("Add folder")
            .icon(IconName::FolderPlus)
            .outline()
            .disabled(!is_free)
            .on_click(cx.listener(|this, _, window, cx| this.pick(true, window, cx)));
        let home = self.desk.read(cx).home().to_owned();
        let lines = self.sources.iter().take(MOST_LISTED).enumerate();
        let lines: Vec<AnyElement> = lines
            .map(|(at, source)| {
                let name = source.name();
                let (text, is_bad) = match &source.state {
                    Sight::Looking => ("Looking…".to_owned(), false),
                    Sight::Refused(why) => (why.clone(), true),
                    Sight::Ready(summary) if summary.is_folder => (
                        format!(
                            "{} · {}",
                            files_text(summary.files),
                            format_bytes(summary.bytes as f64)
                        ),
                        false,
                    ),
                    Sight::Ready(summary) => (format_bytes(summary.bytes as f64), false),
                };
                let is_folder = source.summary().is_some_and(|summary| summary.is_folder);
                let icon = if is_folder {
                    IconName::Folder
                } else {
                    IconName::File
                };
                let path = plain(&to_display_path(&source.path.to_string_lossy(), &home));
                let number = source.number;
                let drop =
                    icon_button(("drop-source", at), IconName::X, format!("Take out {name}"))
                        .disabled(!is_free)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.take_out(number);
                            this.offer_name(window, cx);
                            window.focus(&this.add_focus, cx);
                            cx.notify();
                        }));
                row()
                    .id(("source", at))
                    .role(Role::ListItem)
                    .aria_label(format!("{name}, {text}, {path}"))
                    .gap(px(8.))
                    .py(px(3.))
                    .child(Icon::new(icon).text_color(look.main.soft))
                    .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(300.))
                            .truncate()
                            .text_size(look.small)
                            .text_color(if is_bad { look.bad } else { look.main.soft })
                            .child(text),
                    )
                    .child(
                        div()
                            .child(drop)
                            .on_prepaint(remember(format!("drop-{name}"))),
                    )
                    .into_any_element()
            })
            .collect();
        let more = self.sources.len().saturating_sub(MOST_LISTED);
        let summaries = || self.sources.iter().filter_map(Source::summary);
        let (count, bytes) = summaries().fold((0u32, 0u64), |(count, bytes), summary| {
            (
                count.saturating_add(summary.files),
                bytes.saturating_add(summary.bytes),
            )
        });
        let total = (self.sources.len() > 1).then(|| {
            format!(
                "Together {} · {}",
                files_text(count),
                format_bytes(bytes as f64)
            )
        });
        let left_out: Vec<_> = summaries().flat_map(|summary| &summary.left_out).collect();
        let left_out = left_out.first().map(|first| {
            let name = plain(file_name_from_path(&first.path.to_string_lossy()));
            format!(
                "{} won’t be sent. {name}: {}",
                files_text(left_out.len() as u32),
                plain(&first.why)
            )
        });
        column()
            .gap(px(6.))
            .child(
                row()
                    .gap(px(8.))
                    .child(found("add-files", files))
                    .child(found("add-folder", folder))
                    .child(soft_said("or drop them here", look)),
            )
            .when(!lines.is_empty(), |this| {
                this.child(
                    scroller_as("sources", Role::List, "To upload")
                        .max_h(px(132.))
                        .children(lines),
                )
            })
            .children((more > 0).then(|| soft_said(format!("and {more} more"), look)))
            .children(total.map(|text| note("sources-total", text, look)))
            .children(left_out.map(|text| warning("left-out", text, look)))
            .into_any_element()
    }

    fn server_part(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let is_free = self.busy.is_none();
        let desk = self.desk.read(cx);
        let servers: Vec<(ServerId, String)> = desk
            .servers()
            .iter()
            .map(|server| (server.id, server_label(server)))
            .collect();
        let edited = self.fields.as_ref().and_then(|fields| fields.id);
        let chosen = match self.view(cx) {
            Some(server) if self.fields.is_none() || edited.is_some() => server_label(server),
            _ => "New server".to_owned(),
        };
        let this = cx.entity().downgrade();
        let current = self.server.filter(|_| self.fields.is_none());
        let chooser = (!servers.is_empty()).then(|| {
            let button = Button::new("server")
                .label(chosen.clone())
                .icon(IconName::Server)
                .accessibility_label(format!("Server: {chosen}"))
                .dropdown_caret(true)
                .outline()
                .disabled(!is_free)
                .dropdown_menu(move |menu, _, _| {
                    let entry = |id: Option<ServerId>, name: String| {
                        let this = this.clone();
                        PopupMenuItem::new(name).checked(id == current).on_click(
                            move |_, window, cx| {
                                let _ = this.update(cx, |this, cx| {
                                    this.choose(id, window, cx);
                                    // Once the menu is gone, which gives the keyboard back.
                                    cx.defer_in(window, |this, window, cx| {
                                        if let Some(fields) = &this.fields {
                                            let host = fields.host.clone();
                                            host.update(cx, |host, cx| host.focus(window, cx));
                                        }
                                    });
                                });
                            },
                        )
                    };
                    let menu = servers.iter().fold(menu, |menu, (id, name)| {
                        menu.item(entry(Some(*id), name.clone()))
                    });
                    menu.separator().item(entry(None, "New server…".into()))
                });
            let edit = self.fields.is_none().then(|| {
                let button = Button::new("edit-server")
                    .label("Edit")
                    .icon(IconName::Pencil)
                    .outline()
                    .accessibility_label(format!("Edit {chosen}"))
                    .disabled(!is_free)
                    .on_click(cx.listener(|this, _, window, cx| this.edit(window, cx)));
                found("edit-server", button)
            });
            row()
                .gap(px(8.))
                .child(div().child(button).on_prepaint(remember("server")))
                .children(edit.filter(|_| self.view(cx).is_some()))
        });
        let connect = Button::new("connect")
            .label("Connect")
            .outline()
            .small()
            .accessibility_label("Connect to the server, to see whether it is there")
            .loading(self.busy == Some(Busy::Connecting))
            .disabled(!is_free || self.host(cx).is_none())
            .track_focus(&self.connect_focus)
            .on_click(cx.listener(|this, _, window, cx| this.connect(false, window, cx)));
        let stop = (self.busy == Some(Busy::Connecting)).then(|| {
            let button = Button::new("stop-connecting")
                .label("Stop")
                .outline()
                .small()
                .accessibility_label("Stop connecting")
                .on_click(cx.listener(|this, _, window, cx| this.stop_connecting(window, cx)));
            found("stop-connecting", button)
        });
        let state = match &self.connected {
            Some(Ok(text)) => Some(note("server-state", text.clone(), look)),
            Some(Err(why)) => Some(failure("server-state", why, look)),
            None if self.busy == Some(Busy::Connecting) => {
                Some(note("server-state", "Connecting…", look))
            }
            None => None,
        };
        let refuses = self
            .view(cx)
            .is_some_and(|server| server.resume == ResumeSupport::Refused);
        let fields = self
            .fields
            .as_ref()
            .map(|fields| fields.draw(is_free, look, cx));
        labelled(
            "Server",
            column().gap(px(8.)).children(chooser).children(fields),
            look,
        )
        .child(
            row()
                .gap(px(8.))
                .child(found("connect", connect))
                .children(stop)
                .child(div().flex_1().min_w_0().children(state)),
        )
        .when(refuses, |this| {
            this.child(warning("no-resume", NO_RESUME, look))
        })
        .into_any_element()
    }

    fn folder_part(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let is_free = self.busy.is_none();
        let browse = Button::new("browse")
            .label("Browse")
            .icon(IconName::FolderOpen)
            .outline()
            .accessibility_label("Browse the folders on the server")
            .disabled(!is_free || self.host(cx).is_none())
            .on_click(cx.listener(|this, _, window, cx| this.connect(true, window, cx)));
        let name = self.single().map(|_| {
            labelled(
                "Name on the server",
                div()
                    .child(
                        Input::new(&self.name)
                            .aria_label("Name on the server")
                            .disabled(!is_free),
                    )
                    .on_prepaint(remember("remote-name")),
                look,
            )
            .flex_1()
            .min_w_0()
        });
        row()
            .items_end()
            .gap(px(8.))
            .child(
                labelled(
                    "Folder on the server",
                    div()
                        .child(
                            Input::new(&self.folder)
                                .aria_label("Folder on the server")
                                .disabled(!is_free),
                        )
                        .on_prepaint(remember("remote-folder")),
                    look,
                )
                .flex_1()
                .min_w_0(),
            )
            .child(found("browse", browse))
            .children(name)
            .into_any_element()
    }

    /// The answer to a click on Upload, so it is beside that button and never scrolled away.
    fn missing_part(&self, look: &Look, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.missing.as_ref().map(|folder| {
            let text = format!(
                "{} isn’t on the server. If it is on a USB drive, check that the drive is plugged \
                 in.",
                plain(&folder.to_string())
            );
            let make = Button::new("make-folder")
                .label("Create the folder and upload")
                .outline()
                .small()
                .on_click(cx.listener(|this, _, window, cx| this.start(true, window, cx)));
            row()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(warning("no-folder", text, look)),
                )
                .child(found("make-folder", make))
                .into_any_element()
        })
    }

    fn options_part(&self, look: &Look, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let is_free = self.busy.is_none();
        let this = cx.entity();
        let control = Picker {
            id: "if-exists",
            name: "If the name is taken".into(),
            focus: self.exists_focus.clone(),
            choices: IF_EXISTS
                .iter()
                .map(|(way, name, _)| Choice::new(*name, *way == self.if_exists))
                .collect(),
            enabled: is_free,
        };
        let for_exists = this.clone();
        let exists = picker(
            control,
            look,
            &look.main,
            window,
            cx,
            move |index, _, cx| {
                for_exists.update(cx, |this, cx| {
                    this.if_exists = IF_EXISTS[index].0;
                    cx.notify();
                });
            },
        );
        let what = IF_EXISTS.iter().find(|(way, ..)| *way == self.if_exists);
        let what = what.map_or("", |(_, _, text)| text);
        let files = self.has_folder().then(|| {
            let choices = files_choices();
            let control = Picker {
                id: "files-at-once",
                name: "Files at the same time".into(),
                focus: self.files_focus.clone(),
                choices: choices
                    .iter()
                    .map(|files| Choice::new(files_word(*files), *files == self.files_at_once))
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
                        this.files_at_once = choices[index];
                        cx.notify();
                    });
                },
            );
            labelled("Files at the same time", div().flex().child(control), look)
                .child(soft_said("You can change this while it uploads.", look))
        });
        let check = Checkbox::new("check-whole")
            .label("Check the whole file afterwards")
            .checked(self.check_whole)
            .disabled(!is_free)
            .on_change(cx.listener(|this, on: &bool, _, cx| {
                this.check_whole = *on;
                cx.notify();
            }));
        column()
            .gap(px(14.))
            .child(
                labelled("If the name is taken", div().flex().child(exists), look).child(note(
                    "if-exists-text",
                    what,
                    look,
                )),
            )
            .children(files)
            .child(
                column()
                    .gap(px(2.))
                    .child(div().child(check).on_prepaint(remember("check-whole")))
                    .child(soft_said(
                        "Multi Streams reads all of it back and compares it, which takes about as long as \
                         sending it. Without this, the size and the last part are checked.",
                        look,
                    )),
            )
            .child(self.networks_part(look, cx))
            .into_any_element()
    }

    fn networks_part(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let faces = self.desk.read(cx).faces();
        let chosen: BTreeSet<NetworkId> = self.chosen(cx).into_iter().collect();
        let is_free = self.busy.is_none();
        let chips: Vec<AnyElement> = faces
            .visible()
            .map(|face| {
                let on = chosen.contains(&face.id);
                let at_limit = face.is_at_limit();
                let (id, name) = (face.id.clone(), face.name.clone());
                let label = if at_limit {
                    format!("{name}, data limit reached")
                } else {
                    name.clone()
                };
                let tick = Checkbox::new(SharedString::from(format!("over-{}", id.as_str())))
                    .accessibility_label(format!("Use {label}"))
                    .checked(on)
                    .disabled(at_limit || !is_free)
                    .on_change(cx.listener(move |this, on: &bool, _, cx| {
                        this.switch(id.clone(), *on, cx);
                    }));
                row()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(5.))
                    .rounded(look.radius)
                    .border_1()
                    .border_color(if on { look.accent } else { look.main.line })
                    .child(
                        div()
                            .child(tick)
                            .on_prepaint(remember(format!("over-{name}"))),
                    )
                    .child(
                        mark(look, look.main.swatch(face.swatch))
                            .h(px(12.))
                            .when(!on, |this| this.opacity(0.4)),
                    )
                    .child(label)
                    .into_any_element()
            })
            .collect();
        let none = chips
            .is_empty()
            .then(|| LiveRegion::new("no-networks", "No networks connected. Join one to upload."));
        labelled(
            "Networks",
            div()
                .id("over")
                .role(Role::Group)
                .aria_label("Networks")
                .flex()
                .flex_wrap()
                .gap(px(8.))
                .children(chips)
                .children(none),
            look,
        )
        .child(soft_said(
            "A server at home is only reached over the network it is on. One file always uses one \
             connection.",
            look,
        ))
        .into_any_element()
    }
}

/// What one upload is started with, before its server is saved.
struct Unsent {
    number: u64,
    source: PathBuf,
    name: RemoteName,
    folder: RemotePath,
    if_exists: IfExists,
    check_whole: bool,
    files_at_once: FilesAtOnce,
    networks: Vec<NetworkId>,
}

impl Unsent {
    fn for_server(self, server: ServerId) -> UploadRequest {
        UploadRequest {
            source: self.source,
            server,
            folder: self.folder,
            name: self.name,
            if_exists: self.if_exists,
            check_whole: self.check_whole,
            files_at_once: self.files_at_once,
            networks: self.networks,
        }
    }
}

/// How many starts the engine is asked for before the first of them is answered.
const STARTS_AT_ONCE: usize = 32;

enum Begun {
    All(Vec<DownloadId>),
    NoFolder(RemotePath),
}

/// The answer, or `None` if the patience runs out first.
async fn within<T>(
    mut answer: impl Future<Output = T> + Unpin,
    mut patience: impl Future<Output = ()> + Unpin,
) -> Option<T> {
    poll_fn(|cx| {
        if let Poll::Ready(answer) = Pin::new(&mut answer).poll(cx) {
            return Poll::Ready(Some(answer));
        }
        Pin::new(&mut patience).poll(cx).map(|()| None)
    })
    .await
}

/// Whether the server says that the folder isn't there. Any other trouble is the upload's own.
fn is_missing(answer: &Result<Listing, Error>) -> bool {
    matches!(answer, Err(error) if error.kind() == ErrorKind::RemoteNotFound)
}

impl Form for NewUpload {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.browser {
            Some((browser, _)) => browser
                .clone()
                .update(cx, |browser, cx| browser.use_it(window, cx)),
            None => self.start(false, window, cx),
        }
    }

    fn may_close(&self) -> bool {
        self.busy != Some(Busy::Starting)
    }

    fn escaped(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // Out of the server's folders first, and only then out of the form.
        if self.browser.is_some() {
            self.leave_browser(window, cx);
            return false;
        }
        self.may_close()
    }

    fn closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.shell.update(cx, |shell, cx| {
            shell.new_upload = None;
            cx.notify();
            cx.defer_in(window, |shell, window, cx| shell.follow(window, cx));
        });
    }
}

impl Render for NewUpload {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let form = column()
            .id("new-upload")
            .gap(px(12.))
            .text_size(look.text)
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.add(paths.paths().to_vec(), window, cx);
            }));
        if let Some((browser, _)) = &self.browser {
            return form.child(browser.clone());
        }
        let cancel = Button::new("cancel")
            .label("Cancel")
            .outline()
            .disabled(!self.may_close())
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let go = Button::new("upload")
            .label(self.go_word(cx))
            .icon(IconName::Upload)
            .primary()
            .loading(self.busy == Some(Busy::Starting))
            .disabled(!self.may_start(cx))
            .track_focus(&self.go_focus)
            .on_click(cx.listener(|this, _, window, cx| this.start(false, window, cx)));
        let trouble = self.trouble(cx).filter(|_| !self.sources.is_empty());
        let missing = self.missing_part(&look, cx);
        // What the window has left beside the title, the buttons and what is said above them.
        let extras = [
            trouble.is_some(),
            self.error.is_some(),
            self.missing.is_some(),
        ];
        let extras = extras.into_iter().filter(|there| *there).count() as f32 * 56.;
        let height = window.viewport_size().height.as_f32() - 210. - extras;
        form.child(
            scroller("new-upload-parts")
                .max_h(px(height.clamp(160., 900.)))
                // Room for the focus rings at the edges, and for the scroll bar.
                .p(px(3.))
                .pr(px(16.))
                .child(
                    column()
                        .gap(px(14.))
                        .child(self.sources_part(&look, cx))
                        .child(self.server_part(&look, cx))
                        .child(self.folder_part(&look, cx))
                        .child(self.options_part(&look, window, cx)),
                ),
        )
        .children(trouble.map(|text| warning("upload-trouble", text, &look)))
        .children(missing)
        .children(
            self.error
                .as_ref()
                .map(|error| failure("upload-error", error, &look)),
        )
        .child(
            row()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(soft_said("The files on this PC are only read.", &look)),
                )
                .child(found("cancel", cancel))
                .child(found("upload", go)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_folder_stops_the_start() {
        let error = |kind| Err(Error::new(kind, "x"));
        assert!(is_missing(&error(ErrorKind::RemoteNotFound)));
        // A console that is still asleep is no reason not to start: the upload waits for it.
        assert!(!is_missing(&error(ErrorKind::Other)));
        assert!(!is_missing(&Ok(Listing::default())));
    }
}
