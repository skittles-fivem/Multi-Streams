//! What Windows' adapters are to a download.

use std::io;
use std::net::IpAddr;

use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::{NetworkAddress, NetworkInterface, NetworkKind};

use crate::sys::{self, RawAdapter};

/// The networks there are now, in Windows' order.
pub fn networks() -> io::Result<Vec<NetworkInterface>> {
    let networks = usable(sys::adapters()?).map(|adapter| {
        // A network of unknown medium is still a network.
        let index = adapter.index_v4.max(adapter.index_v6);
        let medium = sys::physical_medium(index).unwrap_or_default();
        network(adapter, medium)
    });
    Ok(networks.collect())
}

/// What a connection needs of its network, as it is now: a phone plugged in again can have another
/// number and address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Local {
    pub index_v4: u32,
    pub index_v6: u32,
    pub addresses: Vec<IpAddr>,
    /// The adapter that leads nowhere but back. Never one of the networks; tests connect over it.
    pub loopback: bool,
}

impl From<RawAdapter> for Local {
    fn from(adapter: RawAdapter) -> Self {
        Self {
            index_v4: adapter.index_v4,
            index_v6: adapter.index_v6,
            addresses: adapter.addresses.into_iter().map(|(ip, _)| ip).collect(),
            loopback: adapter.loopback,
        }
    }
}

/// `None` if there is no such network now.
pub fn local(id: &NetworkId) -> io::Result<Option<Local>> {
    let adapter = usable(sys::adapters()?).find(|adapter| adapter.alias == id.as_str());
    Ok(adapter.map(Local::from))
}

/// Virtual adapters too: only the user can say which are useful.
fn usable(adapters: Vec<RawAdapter>) -> impl Iterator<Item = RawAdapter> {
    adapters.into_iter().filter_map(|mut adapter| {
        adapter.addresses.retain(|(ip, _)| is_usable(*ip));
        (adapter.up && !adapter.loopback && !adapter.addresses.is_empty()).then_some(adapter)
    })
}

fn is_usable(ip: IpAddr) -> bool {
    let only_nearby = match ip {
        IpAddr::V4(ip) => ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unicast_link_local(),
    };
    !only_nearby && !ip.is_loopback() && !ip.is_unspecified()
}

fn network(adapter: RawAdapter, medium: i32) -> NetworkInterface {
    let addresses = adapter.addresses.iter().map(|&(ip, bits)| NetworkAddress {
        ip,
        prefix_len: Some(bits),
    });
    let name = if adapter.description.is_empty() {
        &adapter.alias
    } else {
        &adapter.description
    };
    let mac: Vec<String> = adapter.mac.iter().map(|b| format!("{b:02x}")).collect();
    NetworkInterface {
        id: adapter.alias.as_str().into(),
        addresses: addresses.collect(),
        kind: kind_of(name, medium),
        mac: adapter.mac.iter().any(|b| *b != 0).then(|| mac.join(":")),
        display_name: adapter.alias.clone(),
        device: adapter.alias,
    }
}

/// From the name of the hardware, and from its medium where that says more.
fn kind_of(name: &str, medium: i32) -> NetworkKind {
    use windows_sys::Win32::NetworkManagement::Ndis::{
        NdisPhysicalMedium802_3 as ETHERNET, NdisPhysicalMediumNative802_11 as NATIVE_WIFI,
        NdisPhysicalMediumWirelessLan as WIFI,
    };
    let name = name.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| name.contains(word));
    let kind = if has(&["wifi", "wi-fi", "wireless", "wlan", "802.11", "airport"]) {
        NetworkKind::Wifi
    } else if has(&[
        "rndis",
        "remote ndis",
        "tether",
        "apple mobile device",
        "iphone",
        "ipad",
        "usb",
    ]) {
        NetworkKind::Usb
    } else if has(&["bridge"]) {
        NetworkKind::Bridge
    } else if has(&["ethernet", "lan"]) {
        NetworkKind::Ethernet
    } else {
        NetworkKind::Other
    };
    match medium {
        WIFI | NATIVE_WIFI => NetworkKind::Wifi,
        ETHERNET if kind == NetworkKind::Other => NetworkKind::Ethernet,
        _ => kind,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(alias: &str, addresses: &[&str]) -> RawAdapter {
        RawAdapter {
            alias: alias.into(),
            description: String::new(),
            up: true,
            loopback: false,
            index_v4: 7,
            index_v6: 7,
            mac: vec![0; 6],
            addresses: addresses
                .iter()
                .map(|ip| (ip.parse().unwrap(), 24))
                .collect(),
        }
    }

    #[test]
    fn a_network_is_up_and_has_an_address_that_leads_somewhere() {
        let down = RawAdapter {
            up: false,
            ..raw("Down", &["192.168.1.2"])
        };
        let loopback = RawAdapter {
            loopback: true,
            ..raw("Loopback", &["192.168.1.2"])
        };
        let list = vec![
            raw("Only nearby", &["169.254.7.7", "fe80::1", "febf::1"]),
            raw("Phone", &["fe80::1", "172.20.10.2", "2001:db8::1"]),
            down,
            loopback,
            raw("Nothing", &["127.0.0.1", "::1", "0.0.0.0", "::"]),
            raw("vEthernet (WSL)", &["fd00::1"]),
        ];
        let found: Vec<_> = usable(list).map(|raw| network(raw, 0)).collect();
        let names: Vec<_> = found.iter().map(|network| network.id.as_str()).collect();
        assert_eq!(names, ["Phone", "vEthernet (WSL)"]);
        let phone: Vec<_> = found[0]
            .addresses
            .iter()
            .map(|a| a.ip.to_string())
            .collect();
        assert_eq!(phone, ["172.20.10.2", "2001:db8::1"]);
        let subnet = found[0].addresses[0].ipv4_subnet();
        assert_eq!(subnet.as_deref(), Some("172.20.10.0/24"));
    }

    #[test]
    fn it_is_called_what_windows_calls_it() {
        let adapter = RawAdapter {
            description: "Intel(R) Wi-Fi 6 AX201 160MHz".into(),
            mac: vec![0, 0x1a, 0x2b, 0, 0, 0xff],
            ..raw("Drahtlos-Überall", &["10.0.0.2"])
        };
        let network = network(adapter, 0);
        assert_eq!(network.id.as_str(), "Drahtlos-Überall");
        assert_eq!(network.device, "Drahtlos-Überall");
        assert_eq!(network.display_name, "Drahtlos-Überall");
        assert_eq!(network.kind, NetworkKind::Wifi);
        assert_eq!(network.mac.as_deref(), Some("00:1a:2b:00:00:ff"));
        // Without a description, its name has to do. An address of zeros is none.
        let network = super::network(raw("Ethernet 2", &["10.0.0.2"]), 0);
        assert_eq!(network.kind, NetworkKind::Ethernet);
        assert_eq!(network.mac, None);
    }

    #[test]
    fn the_hardware_says_what_kind_it_is() {
        use NetworkKind::*;
        for (name, medium, kind) in [
            ("Intel(R) Wi-Fi 6E AX211", 0, Wifi),
            ("Some WiFi Card", 0, Wifi),
            ("Xbox Wireless Adapter for Windows", 19, Wifi),
            ("WLAN 2", 0, Wifi),
            ("Broadcom 802.11ac", 0, Wifi),
            ("AirPort Extreme", 0, Wifi),
            ("Remote NDIS based Internet Sharing Device", 0, Usb),
            ("Android RNDIS", 14, Usb),
            ("Tethered phone", 0, Usb),
            ("Apple Mobile Device Ethernet", 14, Usb),
            ("iPhone", 0, Usb),
            ("ASIX USB to Gigabit Ethernet", 14, Usb),
            ("Wireless USB Adapter", 0, Wifi),
            ("Microsoft Network Adapter Bridge", 0, Bridge),
            ("Ethernet Bridge", 0, Bridge),
            ("Hyper-V Virtual Ethernet Adapter", 0, Ethernet),
            ("LAN-Verbindung", 0, Ethernet),
            ("Realtek Gaming 2.5GbE Family Controller", 14, Ethernet),
            ("Realtek Gaming 2.5GbE Family Controller", 0, Other),
            ("Realtek 8852BE", 9, Wifi),
            ("USB Ethernet", 1, Wifi),
            ("WireGuard Tunnel", 0, Other),
        ] {
            assert_eq!(kind_of(name, medium), kind, "{name}, {medium}");
        }
    }

    /// Whatever this PC has, a connection finds the network as it was listed.
    #[test]
    fn a_connection_finds_what_is_listed() {
        for network in networks().unwrap() {
            let local = local(&network.id).unwrap().unwrap();
            let listed: Vec<_> = network.addresses.iter().map(|a| a.ip).collect();
            assert_eq!(local.addresses, listed);
            assert!(!local.loopback);
        }
        assert_eq!(local(&"No such adapter".into()).unwrap(), None);
        assert_eq!(local(&"Loopback Pseudo-Interface 1".into()).unwrap(), None);
    }
}
