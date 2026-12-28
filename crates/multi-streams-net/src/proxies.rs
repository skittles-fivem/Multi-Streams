//! Which network goes through which proxy.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::ProxyConfig;

/// The proxies in force, with their passwords. One is shared: the engine fills it from the
/// settings before anything connects, and a connector asks it for every connection.
#[derive(Default)]
pub struct ProxyTable(RwLock<BTreeMap<NetworkId, Arc<ProxyConfig>>>);

impl ProxyTable {
    /// Replaces them all. Those switched off may be left in or out. Open connections stay as they
    /// are: wake the network's transfers to drop them.
    pub fn set(&self, proxies: impl IntoIterator<Item = (NetworkId, ProxyConfig)>) {
        let enabled = proxies.into_iter().filter(|(_, proxy)| proxy.enabled);
        let table = enabled.map(|(id, proxy)| (id, Arc::new(proxy))).collect();
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = table;
    }

    /// The proxy a connection over `network` must go through. One that can't work, such as one
    /// without a host, is given as well: the connection has to fail, not go around it.
    pub fn get(&self, network: &NetworkId) -> Option<Arc<ProxyConfig>> {
        let table = self.0.read().unwrap_or_else(PoisonError::into_inner);
        table.get(network).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::state::{ProxyType, SavedPassword};

    #[test]
    fn one_that_is_on_is_given_even_if_it_cannot_work() {
        let proxy = |enabled| ProxyConfig {
            enabled,
            kind: ProxyType::Http,
            host: String::new(),
            port: 0,
            username: None,
            password: SavedPassword::Unreadable,
        };
        let table = ProxyTable::default();
        let (wifi, phone) = (NetworkId::from("Wi-Fi"), NetworkId::from("Phone"));
        table.set([(wifi.clone(), proxy(true)), (phone.clone(), proxy(false))]);
        assert_eq!(table.get(&wifi).as_deref(), Some(&proxy(true)));
        assert_eq!(table.get(&phone), None);
        table.set([]);
        assert_eq!(table.get(&wifi), None);
    }
}
