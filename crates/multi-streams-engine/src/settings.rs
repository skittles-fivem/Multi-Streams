//! Changing the settings, and what follows from it (02, 4.3 and 10).

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use multi_streams_store::for_window;
use multi_streams_types::engine::Change;
use multi_streams_types::error::Error;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::settings::{SettingsPatch, SettingsView};
use multi_streams_types::state::{NetworkPreferences, ProxyConfig, SavedPassword, Settings};
use multi_streams_types::transfer::NetworkFilter;

use crate::core::{Core, refused};

fn hidden(preferences: &NetworkPreferences) -> BTreeSet<NetworkId> {
    let hidden = preferences.iter().filter(|(_, p)| p.hidden.is_some());
    hidden.map(|(id, _)| id.clone()).collect()
}

fn proxies(preferences: &NetworkPreferences) -> BTreeMap<NetworkId, ProxyConfig> {
    let proxies = preferences.iter().filter_map(|(id, preference)| {
        let proxy = preference.proxy.as_ref().filter(|proxy| proxy.enabled)?;
        Some((id.clone(), proxy.clone()))
    });
    proxies.collect()
}

/// The settings without any password.
pub(crate) fn view(settings: &Settings) -> SettingsView {
    let (shown, with_password) = for_window(&settings.network_preferences);
    let preferences = settings.network_preferences.iter();
    let unreadable = preferences.filter(|(_, preference)| {
        let proxy = preference.proxy.as_ref();
        proxy.is_some_and(|proxy| proxy.password == SavedPassword::Unreadable)
    });
    SettingsView {
        with_password,
        unreadable_password: unreadable.map(|(id, _)| id.clone()).collect(),
        settings: Settings {
            network_preferences: shown,
            ..settings.clone()
        },
    }
}

impl Core {
    pub async fn update_settings(self: &Rc<Self>, patch: SettingsPatch) -> Result<(), Error> {
        let _turn = self.settings_turn.lock().await;
        self.save_settings(patch).await
    }

    /// Hides a network, or shows it again.
    pub async fn set_network_hidden(
        self: &Rc<Self>,
        network: NetworkId,
        name: Option<String>,
    ) -> Result<(), Error> {
        let _turn = self.settings_turn.lock().await;
        let mut preferences = self.state().settings.network_preferences.clone();
        // An empty name would not be kept, and so not hide it.
        let name = name.map(|name| match name.trim() {
            "" => network.to_string(),
            name => name.to_owned(),
        });
        preferences.entry(network).or_default().hidden = name;
        let patch = SettingsPatch {
            network_preferences: Some(preferences),
            ..SettingsPatch::default()
        };
        self.save_settings(patch).await
    }

    /// With the turn held.
    async fn save_settings(self: &Rc<Self>, patch: SettingsPatch) -> Result<(), Error> {
        if let Some(next) = &patch.network_preferences {
            self.leaves_a_network(next)?;
        }
        let store = self.store.clone();
        let settings = self.disk(move || store.settings.save(patch)).await?;
        self.configure(settings);
        Ok(())
    }

    /// Refuses to hide the last network there is: nothing could be downloaded, and nothing in the
    /// window would say why.
    fn leaves_a_network(&self, next: &NetworkPreferences) -> Result<(), Error> {
        let Some(present) = self.monitor.current() else {
            return Ok(());
        };
        let next = hidden(next);
        let hides = present.iter().any(|network| next.contains(&network.id));
        if hides && present.iter().all(|network| next.contains(&network.id)) {
            return Err(refused("The only network can’t be hidden."));
        }
        Ok(())
    }

    /// Puts settings in force. All of it happens at once, but for runs winding down.
    pub fn configure(self: &Rc<Self>, settings: Settings) {
        let before = {
            let mut state = self.state();
            let before = std::mem::replace(&mut state.settings, settings.clone());
            // At a launch all of them are news.
            if state.is_configured {
                before
            } else {
                Settings::default()
            }
        };
        let preferences = &settings.network_preferences;

        let now_hidden = hidden(preferences);
        self.monitor.set_hidden(now_hidden.clone());
        for network in now_hidden.difference(&hidden(&before.network_preferences)) {
            self.switch_off_everywhere(network);
        }

        let is_scheduled = settings.download_schedule.enabled;
        let enrolled: Vec<_> = {
            let mut state = self.state();
            state.is_configured = true;
            let runtimes = state.downloads.values_mut();
            let changed = runtimes.filter(|rt| {
                let is_live = rt.is_downloading() || rt.is_queued();
                is_live && rt.download.info.scheduled != is_scheduled
            });
            changed
                .map(|rt| {
                    rt.download.info.scheduled = is_scheduled;
                    rt.download.id()
                })
                .collect()
        };

        let speeds = preferences.iter();
        let speeds = speeds.filter_map(|(id, p)| Some((id.clone(), p.speed_limit?)));
        self.limits
            .set_speeds(settings.speed_limit_now(), speeds.collect());
        let (old_proxies, new_proxies) =
            (proxies(&before.network_preferences), proxies(preferences));
        self.parts.proxies.set(new_proxies.clone());
        self.count_usage();
        self.hub.change(Change::Settings(Box::new(view(&settings))));
        self.send_usage(true);

        for id in enrolled {
            self.push(id);
            self.save_soon(id);
        }
        self.refresh_schedule();
        self.reconcile_all();
        self.schedule_changed.notify_one();

        let networks = old_proxies.keys().chain(new_proxies.keys());
        let changed: BTreeSet<_> = networks
            .filter(|id| old_proxies.get(*id) != new_proxies.get(*id))
            .cloned()
            .collect();
        if !changed.is_empty() {
            self.wake(&NetworkFilter::Only(changed), true);
        }
    }

    /// A hidden network is as good as not there, for failed downloads too.
    pub fn switch_off_everywhere(self: &Rc<Self>, network: &NetworkId) {
        let ids: Vec<_> = self.state().downloads.keys().copied().collect();
        for id in ids {
            // Those it doesn't apply to stay as they are.
            let _ = self.set_network(id, network, false);
            if self.with(id, |rt| rt.is_retryable()) == Some(true) {
                self.save_soon(id);
            }
        }
    }

    /// Moves what was set for a network by its device's name to its id, before anything connects
    /// over it: or a connection would go around its proxy.
    pub async fn carry_over_names(self: &Rc<Self>) {
        let Some(present) = self.monitor.current() else {
            return;
        };
        let moves: Vec<_> = {
            let state = self.state();
            let preferences = &state.settings.network_preferences;
            let moves = present.iter().filter(|network| {
                network.id.as_str() != network.device
                    && preferences.contains_key(network.device.as_str())
                    && !preferences.contains_key(&network.id)
            });
            moves.map(|n| (n.id.clone(), n.device.clone())).collect()
        };
        if moves.is_empty() {
            return;
        }
        let _turn = self.settings_turn.lock().await;
        let store = self.store.clone();
        let carried = self.disk(move || store.settings.carry_over_device_names(&moves));
        match carried.await {
            Ok(Some(settings)) => self.configure(settings),
            Ok(None) => {}
            Err(error) => {
                self.log(format!(
                    "A network's settings could not be carried over: {error}"
                ));
            }
        }
    }
}
