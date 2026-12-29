//! `app-settings.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU8, NonZeroU64};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::NetworkId;
use multi_streams_types::schedule;
pub use multi_streams_types::settings::{PasswordChange, SettingsPatch};
use multi_streams_types::state::{
    DataLimitPeriod, DownloadSchedule, DownloadsAtOnce, NetworkPreference, NetworkPreferences,
    ProxyConfig, ProxyType, SavedPassword, Secret, Settings, SpeedUnit, Theme,
    carry_over_device_preferences,
};
use multi_streams_types::text::is_space;
use serde_json::{Value, json};

use crate::Loaded;
use crate::disk::Disk;
use crate::json::{Fields, Object, count, names, path_text, put};
use crate::json_file::{JsonFile, KeepCopy, Limits, Next, Shape};
use crate::secret::SecretStore;

names!(theme_name, theme_from, Theme, Theme::Light => "light", Theme::Dark => "dark");
names!(unit_name, unit_from, SpeedUnit, SpeedUnit::Bytes => "bytes", SpeedUnit::Bits => "bits");
names!(proxy_name, proxy_from, ProxyType,
    ProxyType::Http => "http",
    ProxyType::Https => "https",
    ProxyType::Socks4 => "socks4",
    ProxyType::Socks5 => "socks5",
);
names!(period_name, period_from, DataLimitPeriod,
    DataLimitPeriod::Day => "day",
    DataLimitPeriod::Week => "week",
    DataLimitPeriod::Month => "month",
);

const DEFAULT_PROXY_PORT: u16 = 8080;

pub struct SettingsStore {
    file: JsonFile,
    secrets: Arc<dyn SecretStore>,
    /// The proxy passwords that couldn't be sealed: kept until the app quits rather than written
    /// in the clear. Always locked before the file.
    in_memory: Mutex<BTreeMap<NetworkId, Secret>>,
}

impl SettingsStore {
    pub(crate) fn new(folder: &Path, secrets: Arc<dyn SecretStore>, disk: Arc<dyn Disk>) -> Self {
        Self {
            file: JsonFile::new(
                folder.join("app-settings.json"),
                Shape::Object,
                Limits::SETTINGS,
                disk,
            ),
            secrets,
            in_memory: Mutex::default(),
        }
    }

    fn memory(&self) -> MutexGuard<'_, BTreeMap<NetworkId, Secret>> {
        self.in_memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The settings, with each proxy's password opened: for connecting, not for the window (see
    /// [`for_window`]).
    ///
    /// With a notice, these are the defaults and what was saved since. They may lack proxies, limits
    /// and the schedule, so don't start downloads by themselves on them.
    pub fn load(&self) -> Loaded<Settings> {
        let memory = self.memory();
        let (value, notice) = self.file.load();
        let saved = Saved::read(value.as_ref());
        Loaded {
            value: open(saved, &memory, Some(&*self.secrets)),
            notice,
        }
    }

    /// Merges `patch` over what is saved, and returns the settings that makes. Take them up from
    /// there rather than from the patch, as everything is cleaned on the way.
    pub fn save(&self, patch: SettingsPatch) -> Result<Settings, Error> {
        if let Some(schedule) = &patch.download_schedule
            && !schedule::is_valid(schedule)
        {
            return Err(Error::new(
                ErrorKind::InvalidRequest,
                "Choose different start and stop times and at least one day.",
            ));
        }
        let changed = self.change(|saved, memory| {
            self.apply(patch, saved, memory)?;
            Ok(true)
        })?;
        // It always says that it changed something.
        Ok(changed.unwrap_or_default())
    }

    /// Moves what is saved under a network's device name to its id, for one whose id is no longer
    /// that name. Do this before any connection opens, so that none skips its proxy. Returns the
    /// new settings if anything moved.
    pub fn carry_over_device_names(
        &self,
        networks: &[(NetworkId, String)],
    ) -> Result<Option<Settings>, Error> {
        self.change(|saved, memory| {
            let mut moved = false;
            for (id, device) in networks {
                let device = device.as_str();
                let preferences = &mut saved.settings.network_preferences;
                if carry_over_device_preferences(preferences, [(id, device)]) {
                    moved = true;
                    if let Some(password) = saved.passwords.remove(device) {
                        saved.passwords.insert(id.clone(), password);
                    }
                    if let Some(password) = memory.remove(device) {
                        memory.insert(id.clone(), password);
                    }
                }
            }
            Ok(moved)
        })
    }

    /// Seals the proxy passwords that a file from an old version has in the clear. Writes nothing
    /// if there are none, or they can't be sealed. For the launch.
    pub fn seal_clear_passwords(&self) -> Result<(), Error> {
        self.change(|saved, _| {
            let before = saved.passwords.clone();
            self.seal(saved);
            Ok(saved.passwords != before)
        })
        .map(|_| ())
    }

    /// Saves what `change` does, and returns the settings that makes; `None` if it says that it
    /// did nothing, and then nothing is written. All or nothing of it is taken up.
    fn change(
        &self,
        change: impl FnOnce(&mut Saved, &mut BTreeMap<NetworkId, Secret>) -> Result<bool, Error>,
    ) -> Result<Option<Settings>, Error> {
        let mut memory = self.memory();
        let mut next_memory = memory.clone();
        let mut result = None;
        self.file.update(|current| {
            let mut saved = Saved::read(current.as_ref());
            if !change(&mut saved, &mut next_memory)? {
                return Ok(None);
            }
            self.seal(&mut saved);
            let value = saved.write()?;
            result = Some(saved);
            let copy = match &current {
                Some(current) => copy_for(current)?,
                None => KeepCopy::No,
            };
            Ok(Some(Next { value, copy }))
        })?;
        Ok(result.map(|saved| {
            *memory = next_memory;
            open(saved, &memory, Some(&*self.secrets))
        }))
    }

    fn apply(
        &self,
        patch: SettingsPatch,
        saved: &mut Saved,
        memory: &mut BTreeMap<NetworkId, Secret>,
    ) -> Result<(), Error> {
        fn set<T>(setting: &mut T, change: Option<T>) {
            if let Some(change) = change {
                *setting = change;
            }
        }
        let old_preferences = saved.settings.network_preferences.clone();
        let settings = &mut saved.settings;
        set(&mut settings.welcome_done, patch.welcome_done);
        set(&mut settings.download_schedule, patch.download_schedule);
        set(&mut settings.theme, patch.theme);
        set(&mut settings.look, patch.look);
        set(&mut settings.destination_dir, patch.destination_dir);
        set(
            &mut settings.default_destination_dir,
            patch.default_destination_dir,
        );
        set(&mut settings.network_preferences, patch.network_preferences);
        set(&mut settings.downloads_at_once, patch.downloads_at_once);
        set(&mut settings.speed_limit, patch.speed_limit);
        set(&mut settings.slow_mode, patch.slow_mode);
        set(&mut settings.slow_mode_speed, patch.slow_mode_speed);
        set(&mut settings.speed_unit, patch.speed_unit);
        set(
            &mut settings.browser_extension_used,
            patch.browser_extension_used,
        );
        set(&mut settings.start_from_browser, patch.start_from_browser);
        set(&mut settings.were_lost, patch.were_lost);
        // Cleaned by the same rules as what is read from the file.
        let mut old_passwords = std::mem::take(&mut saved.passwords);
        *saved = Saved::read(Some(&saved.write()?));

        let preferences = &saved.settings.network_preferences;
        // A network left out is reset: its password goes with it.
        let has_proxy = |id: &NetworkId| {
            let preference = preferences.get(id);
            preference.is_some_and(|preference| preference.proxy.is_some())
        };
        memory.retain(|id, _| has_proxy(id));
        for (id, preference) in preferences {
            let Some(proxy) = &preference.proxy else {
                continue;
            };
            match patch.proxy_passwords.get(id) {
                Some(PasswordChange::Set(password)) if !password.reveal().is_empty() => {
                    match self.secrets.seal(password) {
                        Ok(sealed) => {
                            memory.remove(id);
                            saved
                                .passwords
                                .insert(id.clone(), KeptPassword::Sealed(sealed));
                        }
                        Err(_) => {
                            memory.insert(id.clone(), password.clone());
                        }
                    }
                }
                Some(_) => {
                    memory.remove(id);
                }
                None => {
                    let old = old_preferences.get(id).and_then(|old| old.proxy.as_ref());
                    if old.is_some_and(|old| old.same_endpoint(proxy)) {
                        if let Some(password) = old_passwords.remove(id) {
                            saved.passwords.insert(id.clone(), password);
                        }
                    } else {
                        memory.remove(id);
                    }
                }
            }
        }
        Ok(())
    }

    /// Seals what is in the clear. One that can't be is left as it was, as it would be lost.
    fn seal(&self, saved: &mut Saved) {
        for password in saved.passwords.values_mut() {
            if let KeptPassword::Clear(clear) = password
                && let Ok(sealed) = self.secrets.seal(clear)
            {
                *password = KeptPassword::Sealed(sealed);
            }
        }
    }
}

fn open(
    saved: Saved,
    memory: &BTreeMap<NetworkId, Secret>,
    secrets: Option<&dyn SecretStore>,
) -> Settings {
    let mut settings = saved.settings;
    for (id, preference) in &mut settings.network_preferences {
        let Some(proxy) = &mut preference.proxy else {
            continue;
        };
        proxy.password = match (memory.get(id), saved.passwords.get(id)) {
            (Some(password), _) | (None, Some(KeptPassword::Clear(password))) => {
                SavedPassword::Known(password.clone())
            }
            (None, Some(KeptPassword::Sealed(sealed))) => {
                let opened = secrets.and_then(|secrets| secrets.unseal(sealed).ok());
                // One that can't be opened stays saved, for a session that can.
                opened.map_or(SavedPassword::Unreadable, SavedPassword::Known)
            }
            (None, None) => SavedPassword::None,
        };
    }
    settings
}

/// The original app's settings, whose sealed passwords only it can open. `preferences` is what its
/// first releases kept in a file of their own, for when these have none.
pub(crate) fn read_old(settings: Option<&Value>, preferences: Option<&Value>) -> Settings {
    let mut saved = Saved::read(settings);
    if saved.settings.network_preferences.is_empty()
        && let Some(preferences) = preferences
    {
        let older = Saved::read(Some(&json!({ "networkPreferences": preferences })));
        saved.settings.network_preferences = older.settings.network_preferences;
        saved.passwords = older.passwords;
    }
    open(saved, &BTreeMap::new(), None)
}

/// Whether to keep a copy of a file about to be written over: if it says something these settings
/// don't, such as a setting only a newer version knows.
fn copy_for(current: &Value) -> Result<KeepCopy, Error> {
    let known = Saved::read(Some(current)).write_all(true)?;
    if !says_more(current, &known) {
        return Ok(KeepCopy::No);
    }
    // A password in the clear must not stay behind in a copy, once it is sealed.
    let mut copy = current.clone();
    let mut had_password = false;
    if let Some(Value::Object(preferences)) = copy.get_mut("networkPreferences") {
        for preference in preferences.values_mut() {
            if let Some(Value::Object(proxy)) = preference.get_mut("proxy") {
                had_password |= proxy.remove("password").is_some();
            }
        }
    }
    Ok(if had_password {
        KeepCopy::Of(copy)
    } else {
        KeepCopy::AsItIs
    })
}

/// Whether `value` holds anything that isn't in `known`, other than what means nothing.
fn says_more(value: &Value, known: &Value) -> bool {
    /// Both are taken up, as another setting.
    const CONVERTED: [&str; 2] = ["v1ErrorReporting", "password"];
    match (value, known) {
        (Value::Object(object), _) => object.iter().any(|(key, value)| {
            !CONVERTED.contains(&key.as_str())
                && says_more(value, known.get(key).unwrap_or(&Value::Null))
        }),
        (Value::Null | Value::Bool(false), _) => false,
        (Value::String(text), Value::Null) => !text.is_empty(),
        (Value::Array(list), Value::Null) => !list.is_empty(),
        (Value::Number(number), Value::Number(known)) => number.as_f64() != known.as_f64(),
        _ => value != known,
    }
}

/// The preferences as the window may have them, without passwords, and the networks whose proxy
/// has one saved, readable or not.
pub fn for_window(preferences: &NetworkPreferences) -> (NetworkPreferences, BTreeSet<NetworkId>) {
    let mut shown = preferences.clone();
    let mut with_password = BTreeSet::new();
    for (id, preference) in &mut shown {
        if let Some(proxy) = &mut preference.proxy
            && std::mem::take(&mut proxy.password) != SavedPassword::None
        {
            with_password.insert(id.clone());
        }
    }
    (shown, with_password)
}

/// A proxy password as the file has it.
#[derive(Clone, PartialEq, Eq)]
enum KeptPassword {
    Sealed(String),
    /// From before passwords were sealed.
    Clear(Secret),
}

/// The file's contents, cleaned. The proxies in `settings` have no password.
#[derive(Default)]
struct Saved {
    settings: Settings,
    passwords: BTreeMap<NetworkId, KeptPassword>,
}

impl Saved {
    /// Checks every field on its own, so that a bad value loses only itself.
    fn read(value: Option<&Value>) -> Self {
        let mut saved = Self::default();
        let Some(object) = value.and_then(Value::as_object) else {
            return saved;
        };
        let settings = &mut saved.settings;
        settings.welcome_done = object.flag("welcomeDone") == Some(true)
            // The original's consent to error reports, which also marked its welcome as done.
            || object.flag("v1ErrorReporting").is_some();
        if let Some(value) = object.get("downloadSchedule") {
            settings.download_schedule = read_schedule(value);
        }
        settings.theme = object.text("themeSource").and_then(theme_from);
        settings.look = (object.count("look"))
            .and_then(|look| u8::try_from(look).ok())
            .and_then(NonZeroU8::new);
        settings.destination_dir = object.full_path("destinationDir");
        settings.default_destination_dir = object.full_path("defaultDestinationDir");
        if let Some(at_once) = object.get("downloadsAtOnce").and_then(read_at_once) {
            settings.downloads_at_once = at_once;
        }
        settings.speed_limit = amount(object, "speedLimit");
        settings.slow_mode = object.flag("slowMode") == Some(true);
        if let Some(speed) = amount(object, "slowModeSpeed") {
            settings.slow_mode_speed = speed;
        }
        if let Some(unit) = object.text("speedUnit").and_then(unit_from) {
            settings.speed_unit = unit;
        }
        settings.browser_extension_used = object.flag("browserExtensionUsed") == Some(true);
        settings.start_from_browser = object.flag("startFromBrowser") != Some(false);
        settings.were_lost = object.flag("settingsWereLost") == Some(true);

        for (id, value) in object.object("networkPreferences").into_iter().flatten() {
            let Some(value) = value.as_object() else {
                continue;
            };
            let id = NetworkId::from(id.as_str());
            let preference = read_preference(value);
            // One with nothing set isn't kept, which is how resetting a network removes it.
            if preference == NetworkPreference::default() {
                continue;
            }
            if let Some(password) = value.object("proxy").and_then(read_password) {
                saved.passwords.insert(id.clone(), password);
            }
            saved.settings.network_preferences.insert(id, preference);
        }
        saved
    }

    /// What differs from a fresh install.
    fn write(&self) -> Result<Value, Error> {
        self.write_all(false)
    }

    /// With `defaults`, also the settings that are as in a fresh install.
    fn write_all(&self, with_defaults: bool) -> Result<Value, Error> {
        let settings = &self.settings;
        let defaults = Settings::default();
        let mut object = Object::new();
        let out = &mut object;
        put_true(out, "welcomeDone", settings.welcome_done);
        if with_defaults || settings.download_schedule != defaults.download_schedule {
            let schedule = write_schedule(&settings.download_schedule);
            put(out, "downloadSchedule", Some(schedule));
        }
        put(out, "themeSource", settings.theme.map(theme_name));
        put(out, "look", settings.look.map(NonZeroU8::get));
        for (key, folder) in [
            ("destinationDir", &settings.destination_dir),
            ("defaultDestinationDir", &settings.default_destination_dir),
        ] {
            put(out, key, folder.as_deref().map(path_text).transpose()?);
        }
        if with_defaults || settings.downloads_at_once != defaults.downloads_at_once {
            let at_once = settings.downloads_at_once.get();
            put(out, "downloadsAtOnce", Some(at_once));
        }
        put(out, "speedLimit", settings.speed_limit.map(NonZeroU64::get));
        put_true(out, "slowMode", settings.slow_mode);
        if with_defaults || settings.slow_mode_speed != defaults.slow_mode_speed {
            let speed = settings.slow_mode_speed.get();
            put(out, "slowModeSpeed", Some(speed));
        }
        if with_defaults || settings.speed_unit != defaults.speed_unit {
            put(out, "speedUnit", Some(unit_name(settings.speed_unit)));
        }
        put_true(out, "browserExtensionUsed", settings.browser_extension_used);
        if with_defaults || settings.start_from_browser != defaults.start_from_browser {
            let starts = settings.start_from_browser;
            put(out, "startFromBrowser", Some(starts));
        }
        put_true(out, "settingsWereLost", settings.were_lost);
        let preferences: Object = settings
            .network_preferences
            .iter()
            .map(|(id, preference)| {
                let preference = write_preference(preference, self.passwords.get(id));
                (id.to_string(), preference.into())
            })
            .collect();
        if !preferences.is_empty() {
            put(out, "networkPreferences", Some(preferences));
        }
        Ok(object.into())
    }
}

fn put_true(object: &mut Object, key: &str, value: bool) {
    put(object, key, value.then_some(true));
}

/// A rate or an amount of bytes.
fn amount(object: &Object, key: &str) -> Option<NonZeroU64> {
    NonZeroU64::new(object.count(key)?)
}

/// One above the most allowed is the most: no limit.
fn read_at_once(value: &Value) -> Option<DownloadsAtOnce> {
    let number = value.as_f64()?;
    // The cast stops at the ends of a u32.
    (number.fract() == 0.0 && number >= 1.0).then(|| DownloadsAtOnce::clamped(number as u32))
}

/// A schedule that makes no sense becomes one that is on but has no days, so that downloads wait
/// until the user looks at it: running them at a time meant to be kept free would be worse.
fn read_schedule(value: &Value) -> DownloadSchedule {
    value
        .as_object()
        .and_then(valid_schedule)
        .unwrap_or(DownloadSchedule {
            enabled: true,
            days: [false; 7],
            ..DownloadSchedule::default()
        })
}

fn valid_schedule(object: &Object) -> Option<DownloadSchedule> {
    let minute = |key| u16::try_from(object.count(key)?).ok();
    let mut days = [false; 7];
    for day in object.list("days")? {
        *days.get_mut(usize::try_from(count(day)?).ok()?)? = true;
    }
    let schedule = DownloadSchedule {
        enabled: object.flag("enabled")?,
        start_minute: minute("startMinute")?,
        end_minute: minute("endMinute")?,
        days,
        end_date: match object.get("endDate") {
            Some(date) => Some(date.as_str()?.parse().ok()?),
            None => None,
        },
    };
    schedule::is_valid(&schedule).then_some(schedule)
}

fn write_schedule(schedule: &DownloadSchedule) -> Object {
    let mut object = Object::new();
    let out = &mut object;
    put(out, "enabled", Some(schedule.enabled));
    put(out, "startMinute", Some(schedule.start_minute));
    put(out, "endMinute", Some(schedule.end_minute));
    let days = (0..7_u8).filter(|day| schedule.days[usize::from(*day)]);
    put(out, "days", Some(days.collect::<Value>()));
    put(
        out,
        "endDate",
        schedule.end_date.map(|date| date.to_string()),
    );
    object
}

fn read_preference(object: &Object) -> NetworkPreference {
    NetworkPreference {
        custom_name: object.owned("customName"),
        color_id: object.owned("colorId"),
        proxy: object.object("proxy").map(read_proxy),
        off: object.flag("off") == Some(true),
        hidden: object.owned("hidden").filter(|name| !name.is_empty()),
        speed_limit: amount(object, "speedLimit"),
        data_limit: amount(object, "dataLimit"),
        data_limit_period: object
            .text("dataLimitPeriod")
            .and_then(period_from)
            .unwrap_or_default(),
    }
}

fn read_proxy(object: &Object) -> ProxyConfig {
    ProxyConfig {
        enabled: object.flag("enabled") == Some(true),
        kind: object.text("type").and_then(proxy_from).unwrap_or_default(),
        host: object
            .text("host")
            .unwrap_or_default()
            .trim_matches(is_space)
            .to_owned(),
        port: object
            .count("port")
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0)
            .unwrap_or(DEFAULT_PROXY_PORT),
        username: object.owned("username").filter(|name| !name.is_empty()),
        password: SavedPassword::None,
    }
}

fn read_password(proxy: &Object) -> Option<KeptPassword> {
    let text = |key| proxy.owned(key).filter(|text| !text.is_empty());
    text("sealedPassword")
        .map(KeptPassword::Sealed)
        .or_else(|| text("password").map(|clear| KeptPassword::Clear(Secret::new(clear))))
}

fn write_preference(preference: &NetworkPreference, password: Option<&KeptPassword>) -> Object {
    let mut object = Object::new();
    let out = &mut object;
    put(out, "customName", preference.custom_name.as_deref());
    put(out, "colorId", preference.color_id.as_deref());
    if let Some(proxy) = &preference.proxy {
        put(out, "proxy", Some(write_proxy(proxy, password)));
    }
    put_true(out, "off", preference.off);
    put(out, "hidden", preference.hidden.as_deref());
    put(
        out,
        "speedLimit",
        preference.speed_limit.map(NonZeroU64::get),
    );
    put(out, "dataLimit", preference.data_limit.map(NonZeroU64::get));
    if preference.data_limit_period != DataLimitPeriod::default() {
        let period = period_name(preference.data_limit_period);
        put(out, "dataLimitPeriod", Some(period));
    }
    object
}

fn write_proxy(proxy: &ProxyConfig, password: Option<&KeptPassword>) -> Object {
    let mut object = Object::new();
    let out = &mut object;
    put(out, "enabled", Some(proxy.enabled));
    put(out, "type", Some(proxy_name(proxy.kind)));
    put(out, "host", Some(proxy.host.as_str()));
    put(out, "port", Some(proxy.port));
    put(out, "username", proxy.username.as_deref());
    match password {
        Some(KeptPassword::Sealed(sealed)) => put(out, "sealedPassword", Some(sealed.as_str())),
        Some(KeptPassword::Clear(clear)) => put(out, "password", Some(clear.reveal())),
        None => {}
    }
    object
}
