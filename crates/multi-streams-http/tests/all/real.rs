//! Over the app's own connector, to 127.0.0.1. Connections to this computer itself are never tied to
//! a network, so this shows that the two crates fit together and nothing about networks.

use std::sync::Arc;

use multi_streams_http::Http;
use multi_streams_net::{
    Connector, NetTimings, NetworkSource, PinnedConnector, ProxyTable, SystemNetworks,
};
use multi_streams_types::engine::LinkRequest;
use multi_streams_types::state::DownloadNetwork;

use crate::origin::Origin;
use crate::rig::{MIB, Rig, Setup, engine, quick, runtime};

fn connector() -> Arc<dyn Connector> {
    let proxies = Arc::new(ProxyTable::default());
    Arc::new(PinnedConnector::new(proxies, NetTimings::default()).unwrap())
}

#[test]
fn the_apps_own_connector_checks_a_link() {
    let origin = Origin::new(5_000);
    let http = engine(connector(), quick());
    let link = LinkRequest {
        url: origin.url("/x.bin"),
        browser: None,
    };
    let found = runtime().block_on(http.probe(link)).unwrap();
    assert!(found.supports_ranges);
    assert_eq!(found.total_bytes, Some(5_000));
}

#[test]
fn the_apps_own_connector_carries_a_download() {
    let networks = SystemNetworks::new().unwrap().list().unwrap();
    let Some(network) = networks.first() else {
        eprintln!("this computer has no network: nothing was tested");
        return;
    };
    let origin = Origin::new(3 * MIB as usize);
    let mut rig = Rig::with(&origin, Setup::default(), connector());
    rig.download.info.networks = vec![DownloadNetwork::new(network, true)];
    rig.complete(&origin);
    assert_eq!(rig.retries(), 0);
}
