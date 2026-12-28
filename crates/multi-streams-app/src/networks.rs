//! The networks as the window shows them: name, colour, limits and whether they are hidden.

use std::collections::BTreeMap;

use multi_streams_types::engine::Snapshot;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::{
    DataLimitPeriod, Download, DownloadNetwork, DownloadStatus, NetworkKind, NetworkPreference,
    NetworkStatus, ProxyType,
};

use crate::item::plain;
use crate::look::{Design, Swatch, network_colours};

#[derive(Clone, Debug, PartialEq)]
pub struct Face {
    pub id: NetworkId,
    /// The user's name for it, or the system's.
    pub name: String,
    pub system_name: String,
    pub kind: NetworkKind,
    pub swatch: Swatch,
    pub hidden: bool,
    pub connected: bool,
    pub preference: NetworkPreference,
    /// Used in the current period of its data limit.
    pub used: u64,
    /// Over all running downloads.
    pub speed: f64,
}

pub fn kind_name(kind: NetworkKind) -> &'static str {
    match kind {
        NetworkKind::Wifi => "Wi-Fi",
        NetworkKind::Usb => "USB",
        NetworkKind::Ethernet => "Ethernet",
        NetworkKind::Bridge => "Bridge",
        NetworkKind::Other => "Network",
    }
}

pub fn proxy_name(kind: ProxyType) -> &'static str {
    match kind {
        ProxyType::Http => "HTTP",
        ProxyType::Https => "HTTPS",
        ProxyType::Socks4 => "SOCKS4",
        ProxyType::Socks5 => "SOCKS5",
    }
}

pub fn period_name(period: DataLimitPeriod) -> &'static str {
    match period {
        DataLimitPeriod::Day => "day",
        DataLimitPeriod::Week => "week",
        DataLimitPeriod::Month => "month",
    }
}

impl Face {
    pub fn is_at_limit(&self) -> bool {
        let limit = self.preference.data_limit;
        limit.is_some_and(|limit| self.used >= limit.get())
    }
}

/// Every network that is there, that has settings, or that an unfinished download uses.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Faces {
    /// Those that are there first, in the system's order.
    all: Vec<Face>,
}

impl Faces {
    pub fn new(state: &Snapshot, design: Design) -> Self {
        let preferences = &state.settings.settings.network_preferences;
        let found = state.networks.found.as_deref().unwrap_or_default();
        let mut kinds: BTreeMap<NetworkId, NetworkKind> = BTreeMap::new();
        let mut names: BTreeMap<NetworkId, String> = BTreeMap::new();
        let mut order: Vec<NetworkId> = Vec::new();
        let mut add = |id: &NetworkId, kind: NetworkKind, name: &str| {
            if !kinds.contains_key(id) {
                kinds.insert(id.clone(), kind);
                names.insert(id.clone(), plain(name));
                order.push(id.clone());
            }
        };
        for network in found {
            add(&network.id, network.kind, &network.display_name);
        }
        for network in state.downloads.iter().flat_map(|held| &held.info.networks) {
            add(&network.id, network.kind, &network.label);
        }
        for (id, preference) in preferences {
            if let Some(name) = &preference.hidden {
                add(id, NetworkKind::Other, name);
            }
        }
        let colours = network_colours(design, &kinds, preferences);
        let running = |held: &&Download| held.info.status == DownloadStatus::Downloading;
        let all = order
            .into_iter()
            .map(|id| {
                let preference = preferences.get(&id).cloned().unwrap_or_default();
                let system_name = names.remove(&id).unwrap_or_default();
                let running = state.downloads.iter().filter(running);
                Face {
                    name: preference
                        .custom_name
                        .as_deref()
                        .map(plain)
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| system_name.clone()),
                    system_name,
                    kind: kinds[&id],
                    swatch: colours[&id],
                    hidden: preference.hidden.is_some(),
                    connected: found.iter().any(|network| network.id == id),
                    used: state.usage.get(&id).copied().unwrap_or_default(),
                    speed: running
                        .filter_map(|held| held.info.network(&id))
                        .map(|network| network.speed)
                        .sum(),
                    preference,
                    id,
                }
            })
            .collect();
        Self { all }
    }

    pub fn get(&self, id: &NetworkId) -> Option<&Face> {
        self.all.iter().find(|face| face.id == *id)
    }

    /// The connected ones that aren't hidden: all the menus and new downloads know of.
    pub fn visible(&self) -> impl Iterator<Item = &Face> {
        self.all
            .iter()
            .filter(|face| face.connected && !face.hidden)
    }

    /// Connected or not.
    pub fn hidden(&self) -> impl Iterator<Item = &Face> {
        self.all.iter().filter(|face| face.hidden)
    }
}

/// What a download's network is doing, in words.
pub fn status_text(network: &DownloadNetwork) -> Option<&'static str> {
    match network.status {
        NetworkStatus::On => None,
        NetworkStatus::Off => Some("Off"),
        NetworkStatus::Offline => Some("Not connected"),
        NetworkStatus::Unreachable => Some("Can’t reach server"),
        NetworkStatus::Failed(_) => Some("Failed"),
        NetworkStatus::LimitReached => Some("Data limit reached"),
    }
}

const NO_SERVER: &str = "Can’t reach the server. Retrying…";

/// Whether [`waiting_text`] speaks of the server, and not of the networks here.
pub fn is_about_server(text: &str) -> bool {
    text == NO_SERVER
}

/// Why nothing arrives although the download is running, if that is so.
pub fn waiting_text(download: &Download) -> Option<&'static str> {
    if download.info.status != DownloadStatus::Downloading {
        return None;
    }
    use NetworkStatus::{LimitReached, On, Unreachable};
    let used = || {
        download
            .info
            .networks
            .iter()
            .filter(|network| network.is_enabled())
    };
    let is = |status: NetworkStatus| move |network: &DownloadNetwork| network.status == status;
    if used().any(is(On)) {
        return None;
    }
    if used().any(is(Unreachable)) {
        return Some(NO_SERVER);
    }
    if used().next().is_some() && used().all(is(LimitReached)) {
        return Some(
            "Every network in use has reached its data limit. Raise one in Speed & data limits.",
        );
    }
    Some("Waiting for a network. Reconnect one or switch one on.")
}

/// Its part of what has arrived. Never more than 100, and small amounts still show.
pub fn share_text(bytes: u64, total: u64) -> String {
    if bytes == 0 || total == 0 {
        return "0%".into();
    }
    let part = bytes as f64 / total as f64 * 100.0;
    if part < 1.0 {
        "<1%".into()
    } else {
        format!("{:.0}%", part.min(100.0))
    }
}

/// How much faster all of them are together than one alone: "2.4× Wi-Fi alone", by the speeds
/// now or, with none, by what they brought. From the smallest gain on.
pub fn comparisons(networks: &[(String, f64, u64)]) -> Vec<(String, f64)> {
    let speeds: f64 = networks.iter().map(|(_, speed, _)| *speed).sum();
    let value = |network: &(String, f64, u64)| {
        if speeds > 0.0 {
            network.1
        } else {
            network.2 as f64
        }
    };
    let used: Vec<_> = networks
        .iter()
        .filter(|network| value(network) > 0.0)
        .collect();
    if used.len() < 2 {
        return Vec::new();
    }
    let total: f64 = used.iter().map(|network| value(network)).sum();
    let mut ratios: Vec<(String, f64)> = used
        .iter()
        .map(|network| (network.0.clone(), total / value(network)))
        .filter(|(_, ratio)| *ratio >= 1.05)
        .collect();
    ratios.sort_by(|a, b| a.1.total_cmp(&b.1));
    ratios
}

/// The networks among these that the computer sends down one route: two in the same IPv4 subnet.
pub fn shared_subnet(
    state: &Snapshot,
    chosen: &[NetworkId],
) -> Option<(NetworkId, NetworkId, String)> {
    let mut seen: BTreeMap<String, NetworkId> = BTreeMap::new();
    let found = state.networks.found.as_deref().unwrap_or_default();
    for network in found.iter().filter(|network| chosen.contains(&network.id)) {
        for subnet in network.addresses.iter().filter_map(|at| at.ipv4_subnet()) {
            match seen.get(&subnet) {
                Some(other) if *other != network.id => {
                    return Some((other.clone(), network.id.clone(), subnet));
                }
                _ => {
                    seen.insert(subnet, network.id.clone());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::engine::NetworkList;
    use multi_streams_types::fakes::download;
    use multi_streams_types::state::{NetworkAddress, NetworkInterface};
    use std::num::NonZeroU64;

    fn network(id: &str, name: &str, ip: &str) -> NetworkInterface {
        NetworkInterface {
            id: id.into(),
            device: id.into(),
            display_name: name.into(),
            addresses: vec![NetworkAddress {
                ip: ip.parse().unwrap(),
                prefix_len: Some(24),
            }],
            kind: NetworkKind::Wifi,
            mac: None,
        }
    }

    fn state() -> Snapshot {
        Snapshot {
            networks: NetworkList {
                found: Some(vec![
                    network("w", "Wi-Fi", "192.168.1.5"),
                    network("e", "Ethernet", "192.168.1.9"),
                ]),
                ..NetworkList::default()
            },
            ..Snapshot::default()
        }
    }

    fn names<'a>(faces: impl Iterator<Item = &'a Face>) -> Vec<&'a str> {
        faces.map(|face| face.name.as_str()).collect()
    }

    #[test]
    fn a_hidden_network_shows_nowhere_but_among_the_hidden() {
        let mut state = state();
        let preferences = &mut state.settings.settings.network_preferences;
        preferences.entry("e".into()).or_default().hidden = Some("Ethernet".into());
        // This one's adapter isn't there.
        preferences.entry("gone".into()).or_default().hidden = Some("Old phone".into());
        let faces = Faces::new(&state, Design::Harbour);
        assert_eq!(names(faces.visible()), ["Wi-Fi"]);
        assert_eq!(names(faces.hidden()), ["Ethernet", "Old phone"]);
    }

    #[test]
    fn a_network_has_its_own_name_its_speed_and_its_limit() {
        let mut state = state();
        let preferences = &mut state.settings.settings.network_preferences;
        let preference = preferences.entry("w".into()).or_default();
        preference.custom_name = Some("Home".into());
        preference.data_limit = NonZeroU64::new(100);
        state.usage.insert("w".into(), 100);
        for (number, status) in [
            (1, DownloadStatus::Downloading),
            (2, DownloadStatus::Downloading),
            (3, DownloadStatus::Paused { since: 0 }),
        ] {
            let mut held = download(number, 0);
            let found = &state.networks.found.as_ref().unwrap()[0];
            let mut used = DownloadNetwork::new(found, true);
            used.speed = 10.0;
            held.info.networks = vec![used];
            held.info.status = status;
            state.downloads.push(held);
        }
        let faces = Faces::new(&state, Design::Harbour);
        let home = faces.get(&"w".into()).unwrap();
        assert_eq!((home.name.as_str(), home.speed), ("Home", 20.0));
        assert_eq!(home.system_name, "Wi-Fi");
        assert!(home.is_at_limit());
        assert!(!faces.get(&"e".into()).unwrap().is_at_limit());
    }

    #[test]
    fn a_share_never_claims_too_much() {
        assert_eq!(share_text(0, 100), "0%");
        assert_eq!(share_text(1, 1000), "<1%");
        assert_eq!(share_text(50, 100), "50%");
        // What a hidden network brought can make the parts add up late.
        assert_eq!(share_text(120, 100), "100%");
        assert_eq!(share_text(5, 0), "0%");
    }

    #[test]
    fn together_is_compared_with_each_alone() {
        let use_of = |name: &str, speed: f64, bytes: u64| (name.to_owned(), speed, bytes);
        let two = [use_of("A", 30.0, 1), use_of("B", 10.0, 99)];
        let ratios = comparisons(&two);
        assert_eq!(ratios[1], ("B".to_owned(), 4.0));
        assert!((ratios[0].1 - 4.0 / 3.0).abs() < 1e-9);
        // With no speed, by the bytes.
        let still = [use_of("A", 0.0, 75), use_of("B", 0.0, 25)];
        assert_eq!(comparisons(&still)[1], ("B".to_owned(), 4.0));
        assert!(comparisons(&two[..1]).is_empty());
        // Hardly any gain isn't worth a word.
        let slight = [use_of("A", 99.0, 0), use_of("B", 1.0, 0)];
        assert_eq!(comparisons(&slight).len(), 1);
    }

    #[test]
    fn two_networks_in_one_subnet_are_told() {
        let mut state = state();
        let both = ["w".into(), "e".into()];
        let (_, _, subnet) = shared_subnet(&state, &both).unwrap();
        assert_eq!(subnet, "192.168.1.0/24");
        assert_eq!(shared_subnet(&state, &both[..1]), None);
        state.networks.found.as_mut().unwrap()[1] = network("e", "Ethernet", "10.0.0.2");
        assert_eq!(shared_subnet(&state, &both), None);
    }

    #[test]
    fn a_standstill_is_explained() {
        use NetworkStatus::{Failed, LimitReached, Off, Offline, On, Unreachable};
        let text = |statuses: &[NetworkStatus]| {
            let mut held = download(1, 0);
            let found = state().networks.found.unwrap();
            held.info.networks = statuses
                .iter()
                .map(|status| {
                    let mut network = DownloadNetwork::new(&found[0], true);
                    network.status = status.clone();
                    network
                })
                .collect();
            waiting_text(&held).map(|text| text.split(['.', ' ']).next().unwrap())
        };
        let failed = || Failed(multi_streams_types::error::Error::other("x"));
        assert_eq!(text(&[On, Unreachable, LimitReached]), None);
        assert_eq!(text(&[Unreachable, Offline, LimitReached]), Some("Can’t"));
        assert_eq!(text(&[LimitReached, LimitReached, Off]), Some("Every"));
        assert_eq!(text(&[LimitReached, Offline]), Some("Waiting"));
        assert_eq!(text(&[Off]), Some("Waiting"));
        assert_eq!(text(&[failed()]), Some("Waiting"));
        assert_eq!(text(&[]), Some("Waiting"));
        let mut held = download(1, 0);
        held.info.status = DownloadStatus::Paused { since: 0 };
        assert_eq!(waiting_text(&held), None);
    }
}
