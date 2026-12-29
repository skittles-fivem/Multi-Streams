//! Settings. Changes are a draft until Save, and then go to the engine in one piece.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::base::{HourCycle, TimeFieldState};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::calendar::Date;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::date_picker::{DatePicker, DatePickerState};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::time_field::TimeField;
use gpui_kit::component::{Disableable as _, Sizable as _, WindowExt as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, ClipboardItem, Context, Entity, FocusHandle, PathPromptOptions, Role, SharedString,
    Window, div, px,
};
use multi_streams_types::data_limits::next_data_reset;
use multi_streams_types::display_path::to_display_path;
use multi_streams_types::engine::{BrowserAccess, Command};
use multi_streams_types::error::Error;
use multi_streams_types::format::format_data_usage;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::protocol::Direction;
use multi_streams_types::schedule::{LocalDateTime, TimeStyle, is_valid};
use multi_streams_types::settings::SettingsPatch;
use multi_streams_types::state::{
    CalendarDate, DataLimitPeriod, DownloadSchedule, DownloadsAtOnce, Settings, SpeedUnit, Theme,
};

use super::servers::ServersPage;
use super::{Form, found, labelled, open_form, room_for_parts};
use crate::desk::{Desk, Entry, Registration, is_empty};
use crate::extension;
use crate::item::plain;
use crate::look::{Design, Look};
use crate::networks::Face;
use crate::ui::{
    Choice, Picker, bar, caption, column, failure, icon_button, keeps_enter, look, note, picker,
    remember, row, scroller_as, soft_said, warning,
};
use crate::window::Shell;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Page {
    All,
    Look,
    Schedule,
    Servers,
    Browser,
    Network(NetworkId),
}

const FIRST_TOTAL_LIMIT: u64 = 20 << 20;
const FIRST_NETWORK_LIMIT: u64 = 10 << 20;
const FIRST_DATA_LIMIT: u64 = 5 << 30;
const GIGABYTE: f64 = (1u64 << 30) as f64;

const PERIODS: [(DataLimitPeriod, &str); 3] = [
    (DataLimitPeriod::Day, "Day"),
    (DataLimitPeriod::Week, "Week"),
    (DataLimitPeriod::Month, "Month"),
];

/// Monday first on screen, Sunday first in the settings.
const DAYS: [(&str, &str, usize); 7] = [
    ("Mon", "Monday", 1),
    ("Tue", "Tuesday", 2),
    ("Wed", "Wednesday", 3),
    ("Thu", "Thursday", 4),
    ("Fri", "Friday", 5),
    ("Sat", "Saturday", 6),
    ("Sun", "Sunday", 0),
];

/// A limit that can be switched on, and the amount it has then.
struct Limit {
    on: bool,
    field: Entity<InputState>,
    /// What the field held at first, and what that stood for: reading it back would round it.
    was: (String, u64),
    unit: Unit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Speed(SpeedUnit),
    Data,
}

impl Unit {
    /// Bytes in one of it.
    fn size(self) -> f64 {
        match self {
            Self::Speed(SpeedUnit::Bytes) => (1 << 20) as f64,
            Self::Speed(SpeedUnit::Bits) => 125_000.0,
            Self::Data => GIGABYTE,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Speed(SpeedUnit::Bytes) => "MB/s",
            Self::Speed(SpeedUnit::Bits) => "Mbps",
            Self::Data => "GB",
        }
    }
}

/// 2 decimals from 1 up, else 3 figures; no zeros at the end.
fn amount_text(bytes: u64, unit: Unit) -> String {
    let value = bytes as f64 / unit.size();
    let places = if value >= 1.0 {
        2
    } else {
        // 0.0123 needs one more place than 0.123.
        (2 - value.max(1e-9).log10().floor() as i32).clamp(3, 9) as usize
    };
    let text = format!("{value:.places$}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// `None` for anything that isn't an amount above zero.
fn read_amount(text: &str, unit: Unit) -> Option<NonZeroU64> {
    let value: f64 = text.trim().replace(',', ".").parse().ok()?;
    let bytes = value * unit.size();
    if !bytes.is_finite() || bytes < 1.0 || bytes > (1u64 << 60) as f64 {
        return None;
    }
    NonZeroU64::new(bytes.round() as u64)
}

impl Limit {
    fn new(
        limit: Option<NonZeroU64>,
        first: u64,
        unit: Unit,
        window: &mut Window,
        cx: &mut Context<SettingsForm>,
    ) -> Self {
        let bytes = limit.map_or(first, NonZeroU64::get);
        let text = amount_text(bytes, unit);
        let field = cx.new(|cx| InputState::new(window, cx).default_value(text.clone()));
        cx.observe(&field, |_, _, cx| cx.notify()).detach();
        Self {
            on: limit.is_some(),
            field,
            was: (text, bytes),
            unit,
        }
    }

    /// The amount in the field, switched on or not.
    fn amount(&self, cx: &gpui_kit::App) -> Option<NonZeroU64> {
        let text = self.field.read(cx).value();
        if *text == *self.was.0 {
            return NonZeroU64::new(self.was.1);
        }
        read_amount(&text, self.unit)
    }

    fn value(&self, cx: &gpui_kit::App) -> Option<NonZeroU64> {
        self.amount(cx).filter(|_| self.on)
    }

    fn is_wrong(&self, cx: &gpui_kit::App) -> bool {
        self.on && self.amount(cx).is_none()
    }
}

struct NetworkDraft {
    speed: Limit,
    data: Limit,
    period: DataLimitPeriod,
    period_focus: FocusHandle,
}

struct ScheduleDraft {
    enabled: bool,
    start: Entity<TimeFieldState>,
    end: Entity<TimeFieldState>,
    days: [bool; 7],
    last_day: Entity<DatePickerState>,
}

/// What is asked before it is done.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sure {
    ResetUsage,
    RemoveLimits,
    ResetAll,
}

pub struct SettingsForm {
    desk: Entity<Desk>,
    page: Page,
    page_focus: FocusHandle,
    total: Limit,
    slow: Limit,
    at_once: usize,
    folder: Option<PathBuf>,
    theme: Option<Theme>,
    start_from_browser: bool,
    /// Its files are being written, for the user to load them in the browser.
    is_writing: bool,
    schedule: ScheduleDraft,
    networks: BTreeMap<NetworkId, NetworkDraft>,
    servers: Entity<ServersPage>,
    theme_focus: FocusHandle,
    look_focus: FocusHandle,
    /// Empty until they are known: they are read away from the window's thread.
    entries: Vec<(Entry, bool)>,
    sure: Option<Sure>,
    busy: bool,
    error: Option<String>,
    said: Option<&'static str>,
}

impl Shell {
    pub(crate) fn open_settings(
        &mut self,
        page: Page,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_welcoming || !self.desk.read(cx).is_ready() || window.has_active_dialog(cx) {
            return;
        }
        let desk = self.desk.clone();
        let form = cx.new(|cx| SettingsForm::new(desk, page, window, cx));
        let focus = form.read(cx).page_focus.clone();
        open_form("Settings", 700., form, window, cx);
        window.focus(&focus, cx);
        cx.notify();
    }
}

fn read_entries(windows: &dyn Registration) -> Result<Vec<(Entry, bool)>, Error> {
    let entries = [Entry::Startup, Entry::Links].into_iter();
    entries
        .map(|entry| Ok((entry, windows.is_on(entry)?)))
        .collect()
}

fn time_state(
    minute: u16,
    style: TimeStyle,
    window: &mut Window,
    cx: &mut Context<SettingsForm>,
) -> Entity<TimeFieldState> {
    let state = cx.new(|cx| {
        let cycle = match style {
            TimeStyle::Us => HourCycle::H12,
            TimeStyle::International => HourCycle::H23,
        };
        let mut state = TimeFieldState::new(window, cx).hour_cycle(cycle);
        if let Ok(time) = format!("{:02}:{:02}", minute / 60, minute % 60).parse() {
            state.set_time(time, window, cx);
        }
        state
    });
    cx.observe(&state, |_, _, cx| cx.notify()).detach();
    state
}

fn minute_of(state: &Entity<TimeFieldState>, cx: &gpui_kit::App) -> u16 {
    let time = state.read(cx).time();
    // Both are never negative.
    time.hour() as u16 * 60 + time.minute() as u16
}

impl ScheduleDraft {
    fn new(
        saved: &DownloadSchedule,
        style: TimeStyle,
        window: &mut Window,
        cx: &mut Context<SettingsForm>,
    ) -> Self {
        let last_day = cx.new(|cx| {
            let mut state = DatePickerState::new(window, cx);
            if let Some(date) = saved.end_date {
                let text = format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day());
                state.set_date(Date::Single(text.parse().ok()), window, cx);
            }
            state
        });
        cx.observe(&last_day, |_, _, cx| cx.notify()).detach();
        Self {
            enabled: saved.enabled,
            start: time_state(saved.start_minute, style, window, cx),
            end: time_state(saved.end_minute, style, window, cx),
            days: saved.days,
            last_day,
        }
    }

    fn value(&self, cx: &gpui_kit::App) -> DownloadSchedule {
        let last = match self.last_day.read(cx).date() {
            Date::Single(Some(date)) => CalendarDate::new(
                date.year().unsigned_abs(),
                date.month().unsigned_abs(),
                date.day().unsigned_abs(),
            ),
            _ => None,
        };
        DownloadSchedule {
            enabled: self.enabled,
            start_minute: minute_of(&self.start, cx),
            end_minute: minute_of(&self.end, cx),
            days: self.days,
            end_date: last,
        }
    }
}

impl SettingsForm {
    fn new(desk: Entity<Desk>, page: Page, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = desk.read(cx).settings().clone();
        let style = desk.read(cx).parts().style;
        let faces = desk.read(cx).faces();
        let unit = Unit::Speed(settings.speed_unit);
        let networks = faces.visible().map(|face| {
            let had = &face.preference;
            let draft = NetworkDraft {
                speed: Limit::new(had.speed_limit, FIRST_NETWORK_LIMIT, unit, window, cx),
                data: Limit::new(had.data_limit, FIRST_DATA_LIMIT, Unit::Data, window, cx),
                period: had.data_limit_period,
                period_focus: cx.focus_handle().tab_stop(true),
            };
            (face.id.clone(), draft)
        });
        let networks = networks.collect();
        // One that makes no sense can only be replaced.
        let schedule = if is_valid(&settings.download_schedule) {
            settings.download_schedule.clone()
        } else {
            DownloadSchedule {
                enabled: settings.download_schedule.enabled,
                ..DownloadSchedule::default()
            }
        };
        cx.observe(&desk, |_, _, cx| cx.notify()).detach();
        let servers = cx.new(|cx| ServersPage::new(desk.clone(), cx));
        cx.observe(&servers, |_, _, cx| cx.notify()).detach();
        let mut form = Self {
            servers,
            page,
            page_focus: cx.focus_handle().tab_stop(true),
            total: Limit::new(settings.speed_limit, FIRST_TOTAL_LIMIT, unit, window, cx),
            slow: Limit::new(Some(settings.slow_mode_speed), 0, unit, window, cx),
            at_once: settings.downloads_at_once.get(),
            folder: settings.default_destination_dir.clone(),
            theme: settings.theme,
            start_from_browser: settings.start_from_browser,
            is_writing: false,
            schedule: ScheduleDraft::new(&schedule, style, window, cx),
            networks,
            theme_focus: cx.focus_handle().tab_stop(true),
            look_focus: cx.focus_handle().tab_stop(true),
            entries: Vec::new(),
            sure: None,
            busy: false,
            error: None,
            said: None,
            desk,
        };
        form.ask_windows(cx);
        form
    }

    fn pages(&self, cx: &gpui_kit::App) -> Vec<(Page, String)> {
        let mut pages = vec![
            (Page::All, "General".to_owned()),
            (Page::Schedule, "Schedule".to_owned()),
            (Page::Servers, "Servers".to_owned()),
            (Page::Browser, "Browser".to_owned()),
            (Page::Look, "Appearance & Windows".to_owned()),
        ];
        let faces = self.desk.read(cx).faces();
        let shown = faces
            .visible()
            .filter(|face| self.networks.contains_key(&face.id));
        pages.extend(shown.map(|face| (Page::Network(face.id.clone()), face.name.clone())));
        pages
    }

    // --- saving ---------------------------------------------------------------------------------

    /// Why it can't be saved as it is.
    fn trouble(&self, cx: &gpui_kit::App) -> Option<&'static str> {
        let limits = self
            .networks
            .values()
            .flat_map(|draft| [&draft.speed, &draft.data]);
        if [&self.total, &self.slow]
            .into_iter()
            .chain(limits)
            .any(|limit| limit.is_wrong(cx))
        {
            return Some("Enter an amount above 0 for each limit that is on.");
        }
        let schedule = self.schedule.value(cx);
        (schedule.enabled && !is_valid(&schedule))
            .then_some("Check schedule times, repeat days and end date.")
    }

    /// Only what differs from what is saved now, so that nothing changed elsewhere is undone.
    fn patch(&self, cx: &gpui_kit::App) -> SettingsPatch {
        let saved = self.desk.read(cx).settings();
        let mut patch = SettingsPatch::default();
        let schedule = self.schedule.value(cx);
        // One that is off may hold times that make no sense. They aren't worth refusing the rest.
        if schedule != saved.download_schedule && is_valid(&schedule) {
            patch.download_schedule = Some(schedule);
        } else if !schedule.enabled && saved.download_schedule.enabled {
            patch.download_schedule = Some(DownloadSchedule::default());
        }
        let limit = self.total.value(cx);
        patch.speed_limit = (limit != saved.speed_limit).then_some(limit);
        let slow = self.slow.amount(cx);
        patch.slow_mode_speed = slow.filter(|slow| *slow != saved.slow_mode_speed);
        let at_once = DownloadsAtOnce::clamped(self.at_once as u32);
        patch.downloads_at_once = (at_once != saved.downloads_at_once).then_some(at_once);
        patch.default_destination_dir =
            (self.folder != saved.default_destination_dir).then(|| self.folder.clone());
        patch.theme = (self.theme != saved.theme).then_some(self.theme);
        patch.start_from_browser = (self.start_from_browser != saved.start_from_browser)
            .then_some(self.start_from_browser);
        // The user has seen them here, and pressed Save.
        patch.were_lost = saved.were_lost.then_some(false);
        let mut all = saved.network_preferences.clone();
        for (id, draft) in &self.networks {
            let mut mine = all.get(id).cloned().unwrap_or_default();
            mine.speed_limit = draft.speed.value(cx);
            mine.data_limit = draft.data.value(cx);
            mine.data_limit_period = draft.period;
            if all.get(id) != Some(&mine) {
                all.insert(id.clone(), mine);
            }
        }
        // A network nothing was ever set for stays out of it.
        all.retain(|id, mine| {
            saved.network_preferences.contains_key(id) || *mine != Default::default()
        });
        patch.network_preferences = (all != saved.network_preferences).then_some(all);
        patch
    }

    // --- at once --------------------------------------------------------------------------------

    fn ask_windows(&mut self, cx: &mut Context<Self>) {
        let Some(windows) = self.desk.read(cx).parts().registration.clone() else {
            return;
        };
        let look = cx.background_spawn(async move { read_entries(&*windows) });
        cx.spawn(async move |this, cx| {
            let entries = look.await;
            let _ = this.update(cx, |this, cx| {
                this.entries_are(entries);
                cx.notify();
            });
        })
        .detach();
    }

    fn switch_entry(&mut self, entry: Entry, on: bool, cx: &mut Context<Self>) {
        let Some(windows) = self.desk.read(cx).parts().registration.clone() else {
            return;
        };
        self.entries.clear();
        self.error = None;
        let work = cx.background_spawn(async move {
            let done = windows.set(entry, on);
            (read_entries(&*windows), done)
        });
        cx.spawn(async move |this, cx| {
            let (entries, done) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.entries_are(entries);
                if let Err(error) = done {
                    this.error = Some(plain(error.user_text()));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// When Windows can't say, the switches stay disabled and the reason shows.
    fn entries_are(&mut self, entries: Result<Vec<(Entry, bool)>, Error>) {
        match entries {
            Ok(entries) => self.entries = entries,
            Err(error) => self.error = Some(plain(error.user_text())),
        }
    }

    fn add_shortcut(&mut self, cx: &mut Context<Self>) {
        let Some(windows) = self.desk.read(cx).parts().registration.clone() else {
            return;
        };
        self.error = None;
        self.said = None;
        let work = cx.background_spawn(async move { windows.add_shortcut() });
        cx.spawn(async move |this, cx| {
            let done = work.await;
            let _ = this.update(cx, |this, cx| {
                match done {
                    Ok(()) => this.said = Some("Multi Streams is in the Start menu now."),
                    Err(error) => this.error = Some(plain(error.user_text())),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Writes the extension's files and shows them in Explorer.
    fn get_extension(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.is_writing, true) {
            return;
        }
        self.error = None;
        self.said = None;
        cx.notify();
        let parts = self.desk.read(cx).parts();
        let (folder, shell) = (parts.extension_folder.clone(), parts.shell.clone());
        let work = cx.background_spawn(async move {
            extension::write(&folder).map_err(|error| Error::from_disk(&error))?;
            // Not being shown is no reason to do without them: the path can be copied.
            Ok::<_, Error>(shell.reveal(&folder))
        });
        cx.spawn(async move |this, cx| {
            let done = work.await;
            let _ = this.update(cx, |this, cx| {
                this.is_writing = false;
                match done {
                    Ok(Ok(())) => this.said = Some("The extension’s folder is open in Explorer."),
                    Ok(Err(error)) | Err(error) => {
                        this.error = Some(plain(error.user_text()));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reset_usage(&mut self, id: NetworkId, cx: &mut Context<Self>) {
        self.error = None;
        let answer = self
            .desk
            .read(cx)
            .parts()
            .engine
            .send(Command::ResetUsage(id));
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                match answer {
                    Ok(_) => this.said = Some("Data usage was reset."),
                    Err(error) => this.error = Some(plain(error.user_text())),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Use this folder".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(folders))) = picked.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.folder = folders.into_iter().next().or(this.folder.take());
                cx.notify();
            });
        })
        .detach();
    }

    fn do_it(&mut self, sure: Sure, window: &mut Window, cx: &mut Context<Self>) {
        self.sure = None;
        match (sure, self.page.clone()) {
            (Sure::ResetUsage, Page::Network(id)) => self.reset_usage(id, cx),
            (Sure::RemoveLimits, Page::Network(id)) => {
                if let Some(draft) = self.networks.get_mut(&id) {
                    draft.speed.on = false;
                    draft.data.on = false;
                }
            }
            (Sure::ResetAll, _) => {
                let new = Settings::default();
                let unit = self.slow.unit;
                let style = self.desk.read(cx).parts().style;
                self.total = Limit::new(None, FIRST_TOTAL_LIMIT, unit, window, cx);
                self.slow = Limit::new(Some(new.slow_mode_speed), 0, unit, window, cx);
                self.at_once = new.downloads_at_once.get();
                self.folder = None;
                self.schedule = ScheduleDraft::new(&new.download_schedule, style, window, cx);
            }
            _ => {}
        }
        window.focus(&self.page_focus, cx);
        cx.notify();
    }

    // --- drawing --------------------------------------------------------------------------------

    /// A switch with an amount next to it.
    fn limit_row(
        &self,
        id: &'static str,
        name: &'static str,
        limit: &Limit,
        look: &Look,
        flip: impl Fn(&mut Self, bool) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let switch = Switch::new(id)
            .label(name)
            .checked(limit.on)
            .on_change(cx.listener(move |this, on: &bool, _, cx| {
                flip(this, *on);
                cx.notify();
            }));
        row()
            .gap(px(10.))
            .h(px(36.))
            .child(div().flex_1().child(switch).on_prepaint(remember(id)))
            .when(limit.on, |this| this.child(amount(name, limit, look)))
            .into_any_element()
    }

    /// Something that needs a second click, as it can't be taken back.
    fn sure_part(
        &self,
        sure: Sure,
        ask: &'static str,
        text: String,
        go: &'static str,
        look: &Look,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.sure != Some(sure) {
            let button = Button::new(ask)
                .label(ask)
                .outline()
                .small()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.sure = Some(sure);
                    this.said = None;
                    cx.notify();
                }));
            return row().child(found(ask, button)).into_any_element();
        }
        let no = Button::new("no")
            .label("Cancel")
            .outline()
            .small()
            .on_click(cx.listener(|this, _, _, cx| {
                this.sure = None;
                cx.notify();
            }));
        let yes = Button::new("yes")
            .label(go)
            .danger()
            .small()
            .on_click(cx.listener(move |this, _, window, cx| this.do_it(sure, window, cx)));
        column()
            .gap(px(8.))
            .p(px(10.))
            .rounded(look.radius)
            .border_1()
            .border_color(look.main.line)
            .child(warning("sure", text, look))
            .child(row().gap(px(8.)).child(no).child(found("yes", yes)))
            .into_any_element()
    }

    fn all_page(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let desk = self.desk.read(cx);
        let running = |direction| {
            use multi_streams_types::state::DownloadStatus::Downloading;
            let held = desk.state().downloads.iter();
            held.filter(|held| held.info.status == Downloading && held.info.direction == direction)
                .count()
        };
        let running = match (running(Direction::Download), running(Direction::Upload)) {
            (0, 0) => "Nothing is running".to_owned(),
            (down, 0) => format!("{down} downloading right now"),
            (0, up) => format!("{up} uploading right now"),
            (down, up) => format!("{down} downloading and {up} uploading right now"),
        };
        let folder = match &self.folder {
            Some(folder) => plain(&to_display_path(&folder.to_string_lossy(), desk.home())),
            None => {
                let usual = &desk.parts().downloads_folder;
                let usual = to_display_path(&usual.to_string_lossy(), desk.home()).into_owned();
                format!("{} (system default)", plain(&usual))
            }
        };
        let change = Button::new("default-folder")
            .label("Change")
            .outline()
            .small()
            .accessibility_label("Change the default download folder")
            .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx)));
        let back = self.folder.is_some().then(|| {
            Button::new("folder-default")
                .label("Reset to default")
                .ghost()
                .small()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.folder = None;
                    cx.notify();
                }))
        });
        // The most there is stands for no limit.
        let most = DownloadsAtOnce::MAX.get();
        let is_unlimited = self.at_once >= most;
        let fewer = icon_button(
            "fewer",
            IconName::Minus,
            "Decrease how many run at the same time",
        )
        .disabled(is_unlimited || self.at_once <= 1)
        .on_click(cx.listener(|this, _, _, cx| {
            this.at_once = this.at_once.saturating_sub(1).max(1);
            cx.notify();
        }));
        let more = icon_button(
            "more-at-once",
            IconName::Plus,
            "Increase how many run at the same time",
        )
        .disabled(self.at_once >= most - 1)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.at_once = (this.at_once + 1).min(most - 1);
            cx.notify();
        }));
        let no_limit = Switch::new("any-at-once")
            .label("Any number at the same time")
            .checked(is_unlimited)
            .on_change(cx.listener(move |this, on: &bool, _, cx| {
                this.at_once = if *on {
                    most
                } else {
                    DownloadsAtOnce::default().get()
                };
                cx.notify();
            }));
        let count = gpui_kit::component::live_region::LiveRegion::new(
            "at-once",
            if is_unlimited {
                "No limit".to_owned()
            } else {
                format!("{} at once", self.at_once)
            },
        );
        column()
            .gap(px(14.))
            .child(soft_said(running, look))
            .child(self.limit_row(
                "total-limit",
                "Limit total speed",
                &self.total,
                look,
                |this, on| this.total.on = on,
                cx,
            ))
            .child(
                row()
                    .gap(px(10.))
                    .child(div().flex_1().child("Speed in slow mode"))
                    .child(amount("Speed in slow mode", &self.slow, look)),
            )
            .child(
                row()
                    .gap(px(8.))
                    .child(div().flex_1().child("Downloads and uploads at the same time"))
                    .child(fewer)
                    .child(count)
                    .child(div().child(more).on_prepaint(remember("more-at-once"))),
            )
            .child(
                div()
                    .child(no_limit)
                    .on_prepaint(remember("any-at-once")),
            )
            .child(
                labelled(
                    "Default download folder",
                    row()
                        .gap(px(8.))
                        .child(crate::ui::said(folder).flex_1().min_w_0().truncate())
                        .children(back)
                        .child(change),
                    look,
                )
                .child(soft_said(
                    "New downloads start here rather than remembering one-off folder changes.",
                    look,
                )),
            )
            .child(self.sure_part(
                Sure::ResetAll,
                "Reset to defaults",
                "This sets the speeds, the folder, the number of downloads and the schedule back. \
                 Nothing is saved until you choose Save."
                    .into(),
                "Reset",
                look,
                cx,
            ))
            .into_any_element()
    }

    fn schedule_page(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let value = self.schedule.value(cx);
        let switch = Switch::new("schedule-on")
            .label("Enable download schedule")
            .checked(self.schedule.enabled)
            .on_change(cx.listener(|this, on: &bool, _, cx| {
                this.schedule.enabled = *on;
                cx.notify();
            }));
        let next_day = value.end_minute < value.start_minute;
        let days = DAYS.map(|(short, name, day)| {
            let on = self.schedule.days[day];
            let tick = Checkbox::new(short)
                .label(short)
                .accessibility_label(name)
                .checked(on)
                .on_change(cx.listener(move |this, on: &bool, _, cx| {
                    this.schedule.days[day] = *on;
                    cx.notify();
                }));
            div()
                .child(tick)
                .on_prepaint(remember(format!("day-{short}")))
        });
        let wrong = value.enabled && !is_valid(&value);
        let time = |name: &'static str, state| {
            labelled(
                name,
                div()
                    .id(name)
                    .role(Role::Group)
                    .aria_label(name)
                    .child(TimeField::new(state).invalid(wrong)),
                look,
            )
        };
        let parts = column()
            .gap(px(14.))
            .child(
                row()
                    .items_end()
                    .gap(px(16.))
                    .child(time("Start at", &self.schedule.start))
                    .child(time("Stop at", &self.schedule.end))
                    .when(next_day, |this| this.child(soft_said("Next day", look))),
            )
            .child(labelled(
                "Schedule days",
                div()
                    .id("days")
                    .role(Role::Group)
                    .aria_label("Schedule days")
                    .flex()
                    .flex_wrap()
                    .gap(px(12.))
                    .children(days),
                look,
            ))
            .child(labelled(
                "End date",
                div().w(px(220.)).child(
                    DatePicker::new(&self.schedule.last_day)
                        .placeholder("No end date")
                        .accessibility_label("End date")
                        .cleanable(true)
                        .number_of_months(1),
                ),
                look,
            ));
        column()
            .gap(px(14.))
            .child(div().child(switch).on_prepaint(remember("schedule-on")))
            .child(soft_said(
                "Downloads only run between these times. Outside them they wait, and go on by \
                 themselves.",
                look,
            ))
            .when(self.schedule.enabled, |this| this.child(parts))
            .into_any_element()
    }

    fn look_page(&self, look: &Look, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let desk = self.desk.clone();
        let this = cx.entity();
        let design = desk.read(cx).design();
        let looks = Picker {
            id: "look",
            name: "Look".into(),
            focus: self.look_focus.clone(),
            choices: Design::ALL
                .iter()
                .map(|look| {
                    Choice::new(
                        format!("{} {}", look.number(), look.name()),
                        *look == design,
                    )
                })
                .collect(),
            enabled: true,
        };
        let for_look = desk.clone();
        let looks = picker(looks, look, &look.main, window, cx, move |index, _, cx| {
            for_look.update(cx, |desk, cx| desk.set_look(Design::ALL[index], cx));
        });
        let themes = [
            (None, "As in Windows"),
            (Some(Theme::Light), "Light"),
            (Some(Theme::Dark), "Dark"),
        ];
        let theme = Picker {
            id: "theme-picker",
            name: "Theme".into(),
            focus: self.theme_focus.clone(),
            choices: themes
                .iter()
                .map(|(theme, name)| Choice::new(*name, *theme == self.theme))
                .collect(),
            enabled: true,
        };
        let theme = picker(theme, look, &look.main, window, cx, move |index, _, cx| {
            this.update(cx, |this, cx| {
                this.theme = themes[index].0;
                cx.notify();
            });
        });
        let has_windows = self.desk.read(cx).parts().registration.is_some();
        let links = has_windows.then(|| {
            let switches = [
                (
                    Entry::Startup,
                    "startup",
                    "Start Multi Streams when I sign in to Windows",
                ),
                (
                    Entry::Links,
                    "open-links",
                    "Open multistreams:// links with this app",
                ),
            ];
            let switches = switches.map(|(entry, id, name)| {
                let known = self.entries.iter().find(|(other, _)| *other == entry);
                let switch = Switch::new(id)
                    .label(name)
                    .checked(known.is_some_and(|(_, on)| *on))
                    .disabled(known.is_none())
                    .on_change(cx.listener(move |this, on: &bool, _, cx| {
                        this.switch_entry(entry, *on, cx);
                    }));
                div().child(switch).on_prepaint(remember(id))
            });
            let shortcut = Button::new("shortcut")
                .label("Add to Start menu")
                .outline()
                .small()
                .on_click(cx.listener(|this, _, _, cx| this.add_shortcut(cx)));
            column()
                .gap(px(8.))
                .child(caption("Windows", look, &look.main))
                .children(switches)
                .child(soft_said(
                    "These change at once, for your Windows account only. Links that begin \
                     with multistreams:// start Multi Streams.",
                    look,
                ))
                .child(row().child(shortcut))
        });
        let version = plain(&self.desk.read(cx).parts().version);
        column()
            .gap(px(16.))
            .child(
                labelled("Look", div().flex().child(looks), look)
                    .child(soft_said("Changes at once, so that you can see it.", look)),
            )
            .child(labelled("Theme", div().flex().child(theme), look))
            .children(links)
            .child(
                column()
                    .gap(px(4.))
                    .child(caption("Updates", look, &look.main))
                    .child(soft_said(format!("Multi Streams {version}"), look))
                    .child(soft_said("It does not update itself.", look)),
            )
            .into_any_element()
    }

    fn browser_page(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let desk = self.desk.read(cx);
        let folder = desk.parts().extension_folder.to_string_lossy().into_owned();
        let shown = plain(&to_display_path(&folder, desk.home()));
        let state = match (desk.state().browser, desk.settings().browser_extension_used) {
            (BrowserAccess::PortsTaken, _) => warning(
                "extension-state",
                "The browser can’t reach Multi Streams: other programs use ports 19388 to 19390. \
                 Close them, and this mends itself.",
                look,
            ),
            (_, true) => note(
                "extension-state",
                "The extension has connected. Closing the window now leaves Multi Streams in the \
                 tray, where the browser can still reach it.",
                look,
            ),
            (_, false) => note(
                "extension-state",
                "The extension hasn’t connected yet.",
                look,
            ),
        };
        let start = Switch::new("start-from-browser")
            .label("Start downloads from the browser right away")
            .checked(self.start_from_browser)
            .on_change(cx.listener(|this, on: &bool, _, cx| {
                this.start_from_browser = *on;
                cx.notify();
            }));
        let get = Button::new("get-extension")
            .label("Get the extension")
            .outline()
            .small()
            .loading(self.is_writing)
            .on_click(cx.listener(|this, _, _, cx| this.get_extension(cx)));
        let copy = |id: &'static str, label: &'static str, name: &'static str, text: String| {
            let said = "Copied.";
            let button = Button::new(id)
                .label(label)
                .ghost()
                .small()
                .accessibility_label(name)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    this.said = Some(said);
                    cx.notify();
                }));
            found(id, button)
        };
        let step = |text: String, copy: Option<AnyElement>| {
            row()
                .gap(px(8.))
                .child(crate::ui::said(text).flex_1().min_w_0())
                .children(copy)
        };
        column()
            .gap(px(14.))
            .child(
                column()
                    .gap(px(4.))
                    .child(
                        div()
                            .child(start)
                            .on_prepaint(remember("start-from-browser")),
                    )
                    .child(soft_said(
                        "They go to the usual folder. When this is off, or one can’t start, the \
                         New download form opens for it.",
                        look,
                    )),
            )
            .child(
                column()
                    .gap(px(8.))
                    .child(caption("Chrome extension", look, &look.main))
                    .child(state)
                    .child(row().child(found("get-extension", get)))
                    .child(step(
                        format!("Its folder is {shown}. Then, in Chrome:"),
                        Some(copy(
                            "copy-extension-folder",
                            "Copy path",
                            "Copy the path of the extension’s folder",
                            folder,
                        )),
                    ))
                    .child(step(
                        "1. Open chrome://extensions.".into(),
                        Some(copy(
                            "copy-extensions-page",
                            "Copy address",
                            "Copy the address chrome://extensions",
                            "chrome://extensions".into(),
                        )),
                    ))
                    .child(step(
                        "2. Switch on Developer mode, at the top right.".into(),
                        None,
                    ))
                    .child(step(
                        "3. Click Load unpacked and choose the folder.".into(),
                        None,
                    )),
            )
            .into_any_element()
    }

    fn network_page(
        &self,
        face: &Face,
        draft: &NetworkDraft,
        look: &Look,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let this = cx.entity();
        let desk = self.desk.read(cx);
        let name = face.name.clone();
        let limit = draft.data.value(cx);
        let usage = limit.map(|limit| {
            let used = format_data_usage(face.used, limit.get());
            let part = face.used as f32 / limit.get() as f32;
            let reached = face.used >= limit.get();
            let colour = if reached {
                look.bad
            } else {
                look.main.swatch(face.swatch)
            };
            let mut text = format!("Used {used} {}.", draft.period.usage_label());
            text.push(' ');
            text.push_str(&reset_text(draft.period, desk));
            if reached {
                text.push_str(
                    " Raise the limit or reset data usage to keep using this network sooner.",
                );
            }
            column()
                .gap(px(4.))
                .child(bar(&[(colour, part)], px(8.), look.main.empty, look.radius))
                .child(soft_said(text, look))
        });
        let id = face.id.clone();
        let periods = Picker {
            id: "period",
            name: "Data limit for each".into(),
            focus: draft.period_focus.clone(),
            choices: PERIODS
                .iter()
                .map(|(period, name)| Choice::new(*name, *period == draft.period))
                .collect(),
            enabled: true,
        };
        let for_period = id.clone();
        let periods = picker(
            periods,
            look,
            &look.main,
            window,
            cx,
            move |index, _, cx| {
                this.update(cx, |this, cx| {
                    if let Some(draft) = this.networks.get_mut(&for_period) {
                        draft.period = PERIODS[index].0;
                    }
                    cx.notify();
                });
            },
        );
        let (for_speed, for_data) = (id.clone(), id);
        let has_limits = draft.speed.on || draft.data.on;
        let when = face.preference.data_limit_period.usage_label();
        let reset = self.sure_part(
            Sure::ResetUsage,
            "Reset data usage",
            format!(
                "This resets {name}’s usage {when} to zero, right away. Its limits stay. \
                 Downloads can use this network again if its data limit was reached."
            ),
            "Reset usage",
            look,
            cx,
        );
        let remove = has_limits.then(|| {
            self.sure_part(
                Sure::RemoveLimits,
                "Remove limits",
                format!(
                    "This removes {name}’s speed and data limits once you choose Save. Its \
                     recorded data usage stays unchanged. The total speed limit and slow mode \
                     still apply."
                ),
                "Remove limits",
                look,
                cx,
            )
        });
        column()
            .gap(px(14.))
            .child(caption(format!("{name} limits"), look, &look.main))
            .child(self.limit_row(
                "network-limit",
                "Limit speed",
                &draft.speed,
                look,
                move |this, on| {
                    if let Some(draft) = this.networks.get_mut(&for_speed) {
                        draft.speed.on = on;
                    }
                },
                cx,
            ))
            .child(self.limit_row(
                "data-limit",
                "Limit data",
                &draft.data,
                look,
                move |this, on| {
                    if let Some(draft) = this.networks.get_mut(&for_data) {
                        draft.data.on = on;
                    }
                },
                cx,
            ))
            .when(draft.data.on, |this| {
                this.child(
                    row()
                        .gap(px(10.))
                        .child(div().flex_1().child("For each"))
                        .child(periods),
                )
            })
            .children(usage)
            .child(reset)
            .children(remove)
            .into_any_element()
    }

    fn navigation(&self, look: &Look, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let pages = self.pages(cx);
        let at = pages.iter().position(|(page, _)| *page == self.page);
        let count = pages.len();
        let names: Vec<Page> = pages.iter().map(|(page, _)| page.clone()).collect();
        let has_focus = self.page_focus.is_focused(window);
        let shows_focus = has_focus && window.last_input_was_keyboard();
        keeps_enter(column().id("pages"))
            .role(Role::TabList)
            .aria_label("Settings pages")
            .track_focus(&self.page_focus)
            .tab_stop(true)
            .w(px(180.))
            .flex_none()
            .gap(px(2.))
            .on_key_down(
                cx.listener(move |this, event: &gpui_kit::KeyDownEvent, _, cx| {
                    let at = at.unwrap_or(0);
                    let next = match event.keystroke.key.as_str() {
                        "up" | "left" => at.saturating_sub(1),
                        "down" | "right" => (at + 1).min(count.saturating_sub(1)),
                        "home" => 0,
                        "end" => count.saturating_sub(1),
                        _ => return,
                    };
                    cx.stop_propagation();
                    this.turn_to(names[next].clone(), cx);
                }),
            )
            .children(pages.into_iter().enumerate().map(|(index, (page, name))| {
                let on = page == self.page;
                div()
                    .id(("page", index))
                    .role(Role::Tab)
                    .aria_label(name.clone())
                    .aria_selected(on)
                    .when(on && has_focus, |this| this.aria_active_descendant())
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(look.radius)
                    .truncate()
                    .cursor_pointer()
                    .when(on, |this| {
                        this.bg(look.chosen)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    })
                    .child(name.clone())
                    .on_click(cx.listener(move |this, _, _, cx| this.turn_to(page.clone(), cx)))
                    .on_prepaint(remember(format!("page-{name}")))
            }))
            .when(shows_focus, |this| {
                use gpui_kit::component::ThemeStyled as _;
                this.focus_ring_style(window, cx)
            })
            .into_any_element()
    }

    fn turn_to(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        self.sure = None;
        self.said = None;
        cx.notify();
    }
}

fn amount(name: &'static str, limit: &Limit, look: &Look) -> AnyElement {
    row()
        .flex_none()
        .gap(px(6.))
        .child(
            div()
                .w(px(96.))
                .child(
                    Input::new(&limit.field)
                        .aria_label(format!("{name}, in {}", limit.unit.name())),
                )
                .on_prepaint(remember(SharedString::from(format!("amount-{name}")))),
        )
        .child(crate::ui::soft(limit.unit.name(), look).w(px(38.)))
        .into_any_element()
}

/// When the count starts again.
fn reset_text(period: DataLimitPeriod, desk: &Desk) -> String {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    if period == DataLimitPeriod::Day {
        return "Resets tomorrow at midnight.".into();
    }
    let now = desk.now();
    let at = LocalDateTime::at(next_data_reset(period, now.wall, now.zone), now.zone);
    let Some(date) = at.date() else {
        return String::new();
    };
    let month = MONTHS[usize::from(date.month()).clamp(1, 12) - 1];
    let weeks = if period == DataLimitPeriod::Week {
        " Weeks start Monday."
    } else {
        ""
    };
    format!("Resets on {} {month}.{weeks}", date.day())
}

impl Form for SettingsForm {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Enter in one of a server's fields is for that server, and the rest stays open.
        if self.page == Page::Servers && self.servers.read(cx).is_editing() {
            self.servers
                .update(cx, |servers, cx| servers.save(window, cx));
            return;
        }
        if self.busy || self.trouble(cx).is_some() {
            return;
        }
        // It would be lost with the rest of the form, and can't be seen from another page.
        if self.servers.read(cx).has_unsaved(cx) {
            self.turn_to(Page::Servers, cx);
            self.servers.update(cx, |servers, cx| servers.remind(cx));
            return;
        }
        let patch = self.patch(cx);
        if is_empty(&patch) {
            self.close(window, cx);
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let command = Command::UpdateSettings(Box::new(patch));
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

impl Render for SettingsForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx);
        let faces = self.desk.read(cx).faces();
        let page = match &self.page {
            Page::All => self.all_page(&look, cx),
            Page::Schedule => self.schedule_page(&look, cx),
            Page::Servers => self.servers.clone().into_any_element(),
            Page::Browser => self.browser_page(&look, cx),
            Page::Look => self.look_page(&look, window, cx),
            Page::Network(id) => match (faces.get(id), self.networks.get(id)) {
                (Some(face), Some(draft)) => self.network_page(face, draft, &look, window, cx),
                _ => self.all_page(&look, cx),
            },
        };
        let trouble = self.trouble(cx);
        let extras = [self.said.is_some(), trouble.is_some(), self.error.is_some()];
        let extras = extras.into_iter().filter(|there| *there).count();
        let edits_server = self.page == Page::Servers && self.servers.read(cx).is_editing();
        let cancel = Button::new("cancel")
            .label("Cancel")
            .outline()
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let save = Button::new("save")
            .label(match (self.busy, edits_server) {
                (true, _) => "Saving…",
                (false, true) => "Save server",
                (false, false) => "Save",
            })
            .primary()
            .loading(self.busy)
            .disabled(if edits_server {
                !self.servers.read(cx).may_save(cx)
            } else {
                self.busy || trouble.is_some()
            })
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)));
        column()
            .gap(px(12.))
            .text_size(look.text)
            .child(
                div()
                    .flex()
                    .gap(px(18.))
                    .h(room_for_parts(380., extras, window))
                    .child(self.navigation(&look, window, cx))
                    .child(
                        scroller_as("settings-page", Role::TabPanel, "Settings")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .p(px(3.))
                            .pr(px(16.))
                            .child(page),
                    ),
            )
            .children(self.said.map(|text| note("said", text, &look)))
            .children(trouble.map(|text| warning("trouble", text, &look)))
            .children(
                self.error
                    .as_ref()
                    .map(|error| failure("settings-error", error, &look)),
            )
            .child(
                row()
                    .justify_end()
                    .gap(px(8.))
                    .child(found("cancel", cancel))
                    .child(found("save", save)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_read_back_as_they_were_written() {
        let mb = Unit::Speed(SpeedUnit::Bytes);
        let bits = Unit::Speed(SpeedUnit::Bits);
        assert_eq!(amount_text(20 << 20, mb), "20");
        assert_eq!(amount_text(1_572_864, mb), "1.5");
        assert_eq!(amount_text(12_500_000, bits), "100");
        assert_eq!(amount_text(50 << 30, Unit::Data), "50");
        assert_eq!(read_amount("2.5", mb).unwrap().get(), 2_621_440);
        assert_eq!(read_amount(" 2,5 ", mb).unwrap().get(), 2_621_440);
        assert_eq!(read_amount("100", bits).unwrap().get(), 12_500_000);
        for wrong in ["", "0", "-1", "fast", "NaN", "inf", "1e40"] {
            assert_eq!(read_amount(wrong, mb), None, "{wrong}");
        }
        for bytes in [1u64, 999, 12_345, 700_000, 5 << 20] {
            let text = amount_text(bytes, mb);
            let back = read_amount(&text, mb).map_or(0, NonZeroU64::get);
            assert!(
                back.abs_diff(bytes) as f64 <= bytes as f64 * 0.01 + 1.0,
                "{bytes}: {text}"
            );
        }
    }
}
