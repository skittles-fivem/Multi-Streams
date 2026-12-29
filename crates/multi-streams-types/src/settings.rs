//! Changing the settings, and the settings as the window may see them.

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU8, NonZeroU64};
use std::path::PathBuf;

use crate::ids::NetworkId;
use crate::state::{
    DownloadSchedule, DownloadsAtOnce, NetworkPreferences, Secret, Settings, SpeedUnit, Theme,
};

/// What to change; what is `None` stays as it is. Where a setting can be unset, `Some(None)` does
/// that.
#[derive(Debug, Clone, Default)]
pub struct SettingsPatch {
    pub welcome_done: Option<bool>,
    /// Refused if it makes no sense, and then nothing is changed.
    pub download_schedule: Option<DownloadSchedule>,
    pub theme: Option<Option<Theme>>,
    pub look: Option<Option<NonZeroU8>>,
    pub destination_dir: Option<Option<PathBuf>>,
    pub default_destination_dir: Option<Option<PathBuf>>,
    /// Every network's, replacing them all: one left out is reset. The passwords in it are
    /// ignored, as the window never has them: see `proxy_passwords`.
    pub network_preferences: Option<NetworkPreferences>,
    /// The proxy passwords typed or cleared. A network that isn't here keeps the one it has, but
    /// only for the same proxy and user name: a password never goes to one it wasn't typed for.
    pub proxy_passwords: BTreeMap<NetworkId, PasswordChange>,
    pub downloads_at_once: Option<DownloadsAtOnce>,
    pub speed_limit: Option<Option<NonZeroU64>>,
    pub slow_mode: Option<bool>,
    pub slow_mode_speed: Option<NonZeroU64>,
    pub speed_unit: Option<SpeedUnit>,
    pub browser_extension_used: Option<bool>,
    pub start_from_browser: Option<bool>,
    pub were_lost: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordChange {
    /// An empty one clears it.
    Set(Secret),
    Clear,
}

/// The settings as the window has them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SettingsView {
    /// Without any password: each reads as [`SavedPassword::None`](crate::state::SavedPassword).
    pub settings: Settings,
    /// The networks whose proxy has a password saved, readable or not.
    pub with_password: BTreeSet<NetworkId>,
    /// Those of them whose password can't be read here and has to be typed again. Until then every
    /// connection over that network fails.
    pub unreadable_password: BTreeSet<NetworkId>,
}
