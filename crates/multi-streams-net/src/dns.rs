//! Looking names up.
//!
//! The system does it, on whichever network it likes: it knows the hosts file, a VPN's own names
//! and encrypted DNS (03, 5.1). So what a name leads to does not depend on the network the
//! connection then uses.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex, PoisonError};

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::NetworkId;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;

use crate::NetError;

/// How many lookups may hang at once for one network. Windows can't be told to give one up, so
/// each holds a thread to its end. Past this, only that network waits.
const AT_ONCE: usize = 16;

/// Asks the system for every address of a name, in its order. It blocks.
pub type Lookup = Arc<dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

pub struct Resolver {
    lookup: Lookup,
    under_way: Mutex<HashMap<Option<NetworkId>, Arc<Semaphore>>>,
}

impl Resolver {
    pub fn new(lookup: Lookup) -> Self {
        Self {
            lookup,
            under_way: Mutex::default(),
        }
    }

    pub fn system() -> Self {
        Self::new(Arc::new(|host, port| {
            Ok((host, port).to_socket_addrs()?.collect())
        }))
    }

    /// Never an empty list. Dropping the future gives the lookup up, though it goes on behind.
    pub async fn resolve(
        &self,
        for_network: Option<&NetworkId>,
        host: &str,
        port: u16,
    ) -> Result<Vec<SocketAddr>, NetError> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![plain(SocketAddr::new(ip, port))]);
        }
        check_name(host)?;
        let places = {
            let mut under_way = self
                .under_way
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            under_way
                .entry(for_network.cloned())
                .or_insert_with(|| Arc::new(Semaphore::new(AT_ONCE)))
                .clone()
        };
        let failed =
            |error: &dyn std::fmt::Display| NetError::lookup(&io::Error::other(error.to_string()));
        let place = places.acquire_owned().await.map_err(|e| failed(&e))?;
        let (lookup, name) = (self.lookup.clone(), host.to_owned());
        let found = spawn_blocking(move || {
            let _place = place;
            lookup(&name, port)
        });
        let found = found
            .await
            .map_err(|e| failed(&e))?
            .map_err(|e| NetError::lookup(&e))?;
        if found.is_empty() {
            return Err(not_found(host, "it has no address"));
        }
        Ok(found.into_iter().map(plain).collect())
    }
}

/// Refuses what can't be a host, and would mean something else to Windows or a proxy.
pub fn check_name(host: &str) -> Result<(), NetError> {
    // To Windows, no name means this computer.
    if host.is_empty() || host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(not_found(host, "not a host name"));
    }
    Ok(())
}

fn not_found(host: &str, why: &str) -> NetError {
    let text = format!("{}: {why}", host.escape_debug());
    NetError::Lookup(Error::new(ErrorKind::HostNotFound, text))
}

/// An IPv4 address written as an IPv6 one (`::ffff:1.2.3.4`) is reached over IPv4.
fn plain(address: SocketAddr) -> SocketAddr {
    match address.ip().to_canonical() {
        IpAddr::V4(ip) => SocketAddr::new(ip.into(), address.port()),
        IpAddr::V6(_) => address,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::time::timeout;

    fn never() -> Resolver {
        Resolver::new(Arc::new(|_, _| panic!("asked the system")))
    }

    #[tokio::test]
    async fn an_address_and_a_name_that_is_none_are_not_looked_up() {
        for (host, address) in [
            ("192.0.2.1", "192.0.2.1:80"),
            ("2001:db8::1", "[2001:db8::1]:80"),
            ("::ffff:192.0.2.1", "192.0.2.1:80"),
        ] {
            let found = never().resolve(None, host, 80).await.unwrap();
            assert_eq!(found, [address.parse().unwrap()]);
        }
        for host in ["", "a b", "a\0", "a\r\nb"] {
            let error = Error::from(never().resolve(None, host, 80).await.unwrap_err());
            assert_eq!(error.kind(), ErrorKind::HostNotFound, "{host:?}");
        }
    }

    #[tokio::test]
    async fn the_system_looks_names_up() {
        let resolver = Resolver::system();
        let found = resolver.resolve(None, "localhost", 80).await.unwrap();
        assert!(found.iter().all(|a| a.ip().is_loopback() && a.port() == 80));

        let nothing = Resolver::new(Arc::new(|_, _| Ok(Vec::new())));
        let error = Error::from(nothing.resolve(None, "a.test", 80).await.unwrap_err());
        assert_eq!(error.kind(), ErrorKind::HostNotFound);
        // What Windows answers for a name nobody has, without asking anybody here.
        let unknown = Resolver::new(Arc::new(|_, _| Err(io::Error::from_raw_os_error(11001))));
        let error = Error::from(unknown.resolve(None, "a.test", 80).await.unwrap_err());
        assert_eq!(error.kind(), ErrorKind::HostNotFound);
    }

    struct Opens(Arc<(Mutex<bool>, Condvar)>);

    impl Drop for Opens {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap() = true;
            self.0.1.notify_all();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stuck_lookups_hold_up_only_their_own_network() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        // Also if the test fails: the runtime waits for its threads.
        let _opens = Opens(gate.clone());
        let started = Arc::new(AtomicUsize::new(0));
        let (gate2, started2) = (gate.clone(), started.clone());
        let resolver = Arc::new(Resolver::new(Arc::new(move |host, port| {
            if host == "stuck.test" {
                started2.fetch_add(1, Ordering::SeqCst);
                let open = gate2.0.lock().unwrap();
                drop(gate2.1.wait_while(open, |open| !*open).unwrap());
            }
            Ok(vec![SocketAddr::from(([192, 0, 2, 1], port))])
        })));
        let (wifi, phone) = (NetworkId::from("Wi-Fi"), NetworkId::from("Phone"));
        let moment = Duration::from_millis(300);
        // Given up by their callers, but still stuck in the system.
        let mut given_up = Vec::new();
        for _ in 0..AT_ONCE + 5 {
            let (resolver, wifi) = (resolver.clone(), wifi.clone());
            given_up.push(tokio::spawn(async move {
                let stuck = resolver.resolve(Some(&wifi), "stuck.test", 80);
                timeout(moment, stuck).await.is_err()
            }));
        }
        for stuck in given_up {
            assert!(stuck.await.unwrap());
        }
        assert_eq!(started.load(Ordering::SeqCst), AT_ONCE);
        let same = resolver.resolve(Some(&wifi), "a.test", 80);
        assert!(timeout(moment, same).await.is_err());
        let other = resolver.resolve(Some(&phone), "a.test", 80);
        assert_eq!(timeout(moment, other).await.unwrap().unwrap().len(), 1);

        drop(Opens(gate));
        let same = resolver.resolve(Some(&wifi), "a.test", 80);
        assert!(timeout(Duration::from_secs(5), same).await.unwrap().is_ok());
    }
}
