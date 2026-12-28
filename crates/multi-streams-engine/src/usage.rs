//! How much came in over each network, and the limits on it (02, 12).

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Duration;

use multi_streams_net::Limits;
use multi_streams_store::Usage;
use multi_streams_types::engine::Change;
use multi_streams_types::error::Error;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::NetworkPreferences;

use crate::core::{Core, State};

/// The least time between two updates of the window. The numbers change with every byte.
const BETWEEN_UPDATES: Duration = Duration::from_secs(2);

/// What each network used in the period its limit counts over.
pub(crate) fn shown(usage: &Usage, preferences: &NetworkPreferences) -> BTreeMap<NetworkId, u64> {
    let networks = usage.networks().chain(preferences.keys());
    let used = networks.map(|id| {
        let period = preferences.get(id).map(|p| p.data_limit_period);
        (id.clone(), usage.used(id, period.unwrap_or_default()))
    });
    used.filter(|(_, bytes)| *bytes > 0).collect()
}

/// How many bytes each network with a limit may still take.
fn allowances(usage: &Usage, preferences: &NetworkPreferences) -> BTreeMap<NetworkId, u64> {
    let limited = preferences.iter().filter_map(|(id, preference)| {
        let limit = preference.data_limit?.get();
        let used = usage.used(id, preference.data_limit_period);
        Some((id.clone(), limit.saturating_sub(used)))
    });
    limited.collect()
}

impl Core {
    pub async fn watch_usage(self: Rc<Self>) {
        let mut reached = self.limits.reached();
        let look = self.parts.timings.look;
        loop {
            tokio::select! {
                () = reached.changed() => {}
                () = tokio::time::sleep(look) => {}
            }
            self.count_usage();
            self.send_usage(false);
            let is_due = {
                let state = self.state();
                let since = self.now().saturating_duration_since(state.usage_saved_at);
                state.usage_is_unsaved && since >= self.parts.timings.save_usage
            };
            if is_due {
                self.save_usage().await;
            }
        }
    }

    /// Takes what came in since the last time into the counts, and the limits from them. A network
    /// that has just used up its data stops, and one with a new period or a higher limit goes on.
    pub fn count_usage(self: &Rc<Self>) {
        let wall = self.wall();
        let has_changed = {
            let mut state = self.state();
            let now = self.now();
            let State {
                usage: Some(usage),
                settings,
                usage_is_unsaved,
                usage_is_unsent,
                usage_saved_at,
                used_up,
                ..
            } = &mut *state
            else {
                // It is being saved, and what comes in waits until that is done.
                state.count_is_due = true;
                return;
            };
            let has_rolled = usage.roll(wall, &*self.parts.zone);
            let counted = self.limits.take_counted();
            for (network, bytes) in &counted {
                usage.add(network, *bytes);
            }
            if has_rolled || counted.iter().any(|(_, bytes)| *bytes > 0) {
                if !*usage_is_unsaved {
                    *usage_saved_at = now;
                }
                *usage_is_unsaved = true;
                *usage_is_unsent = true;
            }
            self.limits
                .set_allowances(allowances(usage, &settings.network_preferences));
            let limited = settings.network_preferences.keys();
            let now_used_up: BTreeSet<_> = limited
                .filter(|id| self.limits.limit_reached(id))
                .cloned()
                .collect();
            let has_changed = now_used_up != *used_up;
            *used_up = now_used_up;
            has_changed
        };
        if has_changed {
            self.reconcile_all();
        }
    }

    pub fn send_usage(&self, at_once: bool) {
        let shown = {
            let mut state = self.state();
            let now = self.now();
            let is_due = (state.usage_sent_at)
                .is_none_or(|sent| now.saturating_duration_since(sent) >= BETWEEN_UPDATES);
            if !at_once && !(is_due && state.usage_is_unsent) {
                return;
            }
            let Some(usage) = &state.usage else {
                return;
            };
            let shown = shown(usage, &state.settings.network_preferences);
            state.usage_is_unsent = false;
            state.usage_sent_at = Some(now);
            shown
        };
        self.hub.change(Change::Usage(shown));
    }

    pub async fn save_usage(self: &Rc<Self>) {
        let store = self.store.clone();
        let saved = self.with_usage(move |usage| store.usage.save(usage)).await;
        self.state().usage_saved_at = self.now();
        match saved {
            Ok(()) => self.state().usage_is_unsaved = false,
            Err(error) => self.log(format!("The data use could not be saved: {error}")),
        }
        let is_due = std::mem::take(&mut self.state().count_is_due);
        if is_due {
            self.count_usage();
        }
    }

    /// Starts one network's count for its period over. If that can't be saved, nothing changes.
    pub async fn reset_usage(self: &Rc<Self>, network: NetworkId) -> Result<(), Error> {
        self.count_usage();
        let period = {
            let state = self.state();
            let preference = state.settings.network_preferences.get(&network);
            preference.map(|p| p.data_limit_period).unwrap_or_default()
        };
        let store = self.store.clone();
        let reset = move |usage: &mut Usage| store.usage.reset(usage, &network, period);
        let done = self.with_usage(reset).await;
        self.count_usage();
        done?;
        self.send_usage(true);
        Ok(())
    }

    /// Lends the counts to a worker thread. Meanwhile what comes in isn't counted yet, but not
    /// lost either: [`multi_streams_net::ByteLimits`] keeps it.
    async fn with_usage(
        &self,
        work: impl FnOnce(&mut Usage) -> Result<(), Error> + Send + 'static,
    ) -> Result<(), Error> {
        let _turn = self.usage_turn.lock().await;
        let Some(usage) = self.state().usage.take() else {
            return Ok(());
        };
        // A copy stays here, in case the work breaks off.
        let mut lent = usage.clone();
        let worked = self.disk(move || {
            let result = work(&mut lent);
            Ok((lent, result))
        });
        let (usage, result) = match worked.await {
            Ok(done) => done,
            Err(error) => (usage, Err(error)),
        };
        self.state().usage = Some(usage);
        result
    }
}
