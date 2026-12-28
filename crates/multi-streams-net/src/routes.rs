//! Which ways lead from a network to a server, and trying several at once.

use std::future::{Future, poll_fn};
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use tokio::time::sleep;

use crate::NetError;
use crate::adapters::Local;

/// One way to one address of a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    /// The interface to tie the socket to. `None` only for what stays inside this computer, for the
    /// system's way, and if this PC can't tie sockets down.
    pub pin: Option<u32>,
    /// The address to connect from.
    pub source: Option<IpAddr>,
    pub remote: SocketAddr,
}

impl Route {
    /// The way the system picks.
    pub fn system(remote: SocketAddr) -> Self {
        Self {
            pin: None,
            source: None,
            remote,
        }
    }

    pub fn same_ends(&self, other: &Self) -> bool {
        (self.source, self.remote) == (other.source, other.remote)
    }
}

/// From every address of the network to every one of the server's that is of the same family.
///
/// One on this computer itself is reached from any network, whatever addresses that has: Windows
/// has no way there from another adapter's address (error 10049), and nothing leaves by any.
pub fn from(network: &Local, remotes: &[SocketAddr], can_pin: bool) -> Vec<Route> {
    let mut routes = Vec::new();
    for &remote in remotes {
        let index = if remote.is_ipv6() {
            network.index_v6
        } else {
            network.index_v4
        };
        if remote.ip().is_loopback() && !network.loopback {
            routes.push(Route::system(remote));
            continue;
        }
        for &source in &network.addresses {
            if source.is_ipv4() == remote.is_ipv4() {
                routes.push(Route {
                    // Also if it is 0: tying a socket to that fails, as it has to.
                    pin: can_pin.then_some(index),
                    source: Some(source),
                    remote,
                });
            }
        }
    }
    routes
}

/// The order to try them in: the one that worked last, if it is still there, then the families by
/// turns.
pub fn in_order(mut routes: Vec<Route>, last_good: Option<Route>) -> Vec<Route> {
    let first = last_good
        .and_then(|good| routes.iter().position(|route| route.same_ends(&good)))
        .map(|at| routes.remove(at));
    let starts_with_ipv6 = routes.first().is_some_and(|route| route.remote.is_ipv6());
    let (one, other): (Vec<_>, Vec<_>) = routes
        .into_iter()
        .partition(|route| route.remote.is_ipv6() == starts_with_ipv6);
    let (mut one, mut other) = (one.into_iter(), other.into_iter());
    let mut ordered = Vec::from_iter(first);
    loop {
        let before = ordered.len();
        ordered.extend(one.next());
        ordered.extend(other.next());
        if ordered.len() == before {
            return ordered;
        }
    }
}

/// Starts the first route, and the next whenever one fails or `next_after` has passed. The first
/// to succeed wins, and the others are dropped with this future. If all fail, the last error.
///
/// `failed` hears of each route that fails.
pub async fn race<T, F: Future<Output = Result<T, NetError>>>(
    routes: Vec<Route>,
    next_after: Duration,
    start: impl Fn(Route) -> F,
    failed: impl Fn(Route),
) -> Result<(Route, T), NetError> {
    let mut waiting = routes.into_iter();
    let mut running = Vec::new();
    let mut last_error = NetError::NotConnected;
    loop {
        if let Some(route) = waiting.next() {
            running.push((route, Box::pin(start(route))));
        } else if running.is_empty() {
            return Err(last_error);
        }
        let more = waiting.len() > 0;
        let mut pause = pin!(sleep(next_after));
        let ended = poll_fn(|cx| {
            for (at, (_, attempt)) in running.iter_mut().enumerate() {
                if let Poll::Ready(result) = attempt.as_mut().poll(cx) {
                    return Poll::Ready(Some((at, result)));
                }
            }
            if more && pause.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            Poll::Pending
        })
        .await;
        if let Some((at, result)) = ended {
            let (route, _) = running.swap_remove(at);
            match result {
                Ok(done) => return Ok((route, done)),
                Err(error) => {
                    failed(route);
                    last_error = error;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::Instant;

    fn network(addresses: &[&str]) -> Local {
        Local {
            index_v4: 4,
            index_v6: 6,
            addresses: addresses.iter().map(|ip| ip.parse().unwrap()).collect(),
            loopback: false,
        }
    }

    fn remotes(list: &[&str]) -> Vec<SocketAddr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    }

    fn ends(routes: &[Route]) -> Vec<(Option<u32>, String, String)> {
        let text = |ip: IpAddr| ip.to_string();
        routes
            .iter()
            .map(|r| {
                let source = r.source.map(text).unwrap_or_default();
                (r.pin, source, r.remote.to_string())
            })
            .collect()
    }

    fn end(pin: Option<u32>, source: &str, remote: &str) -> (Option<u32>, String, String) {
        (pin, source.into(), remote.into())
    }

    #[test]
    fn addresses_of_one_family_go_together() {
        let both = network(&["192.0.2.5", "2001:db8::5", "192.0.2.6"]);
        let servers = remotes(&["[2001:db8::9]:80", "192.0.2.9:80"]);
        assert_eq!(
            ends(&from(&both, &servers, true)),
            [
                end(Some(6), "2001:db8::5", "[2001:db8::9]:80"),
                end(Some(4), "192.0.2.5", "192.0.2.9:80"),
                end(Some(4), "192.0.2.6", "192.0.2.9:80"),
            ]
        );
        let v4 = network(&["192.0.2.5"]);
        assert_eq!(from(&v4, &servers[..1], true), []);
        // A PC that can't tie sockets down still uses the network's own address.
        assert_eq!(
            ends(&from(&v4, &servers, false)),
            [end(None, "192.0.2.5", "192.0.2.9:80")]
        );
    }

    #[test]
    fn only_what_is_on_this_computer_goes_without_an_adapter() {
        let ethernet = network(&["192.0.2.5"]);
        let servers = remotes(&["127.0.0.1:80", "[::1]:80", "192.0.2.5:80", "128.0.0.1:80"]);
        assert_eq!(
            ends(&from(&ethernet, &servers, true)),
            [
                end(None, "", "127.0.0.1:80"),
                end(None, "", "[::1]:80"),
                end(Some(4), "192.0.2.5", "192.0.2.5:80"),
                end(Some(4), "192.0.2.5", "128.0.0.1:80"),
            ]
        );
    }

    #[test]
    fn families_take_turns_after_the_one_that_worked() {
        let both = network(&["192.0.2.5", "2001:db8::5"]);
        let servers = remotes(&[
            "[2001:db8::1]:1",
            "[2001:db8::2]:1",
            "[2001:db8::3]:1",
            "192.0.2.1:1",
        ]);
        let routes = from(&both, &servers, true);
        let order = |good| {
            let ordered = in_order(routes.clone(), good);
            let last = |r: &Route| r.remote.to_string().replace("2001:db8::", "v6-");
            ordered.iter().map(last).collect::<Vec<_>>().join(" ")
        };
        let plain = "[v6-1]:1 192.0.2.1:1 [v6-2]:1 [v6-3]:1";
        assert_eq!(order(None), plain);
        assert_eq!(
            order(Some(routes[2])),
            "[v6-3]:1 [v6-1]:1 192.0.2.1:1 [v6-2]:1"
        );
        // It has another number since it was plugged in again.
        let replugged = Route {
            pin: Some(99),
            ..routes[3]
        };
        assert_eq!(
            order(Some(replugged)),
            "192.0.2.1:1 [v6-1]:1 [v6-2]:1 [v6-3]:1"
        );
        let gone = Route {
            source: None,
            ..routes[2]
        };
        assert_eq!(order(Some(gone)), plain);
        assert_eq!(in_order(Vec::new(), None), []);
    }

    /// Port 1 fails after 100 ms, port 2 works after 400 ms, port 3 never ends, port 4 works at
    /// once. Says who won, after how long, and how many were started and dropped unfinished.
    async fn run(ports: &[u16]) -> (Result<u16, NetError>, u64, Vec<u16>, usize) {
        struct Open<'a>(&'a AtomicUsize);
        impl Drop for Open<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let open = AtomicUsize::new(0);
        let (started, failed) = (Mutex::new(Vec::new()), AtomicUsize::new(0));
        let routes = ports
            .iter()
            .map(|port| Route::system(([192, 0, 2, 1], *port).into()))
            .collect();
        let begin = Instant::now();
        let result = race(
            routes,
            Duration::from_millis(250),
            |route| {
                let port = route.remote.port();
                started.lock().unwrap().push(port);
                open.fetch_add(1, Ordering::SeqCst);
                let open = Open(&open);
                async move {
                    let _open = open;
                    let (wait, result) = match port {
                        1 => (100, Err(NetError::Tls("one".into()))),
                        2 => (400, Ok(())),
                        3 => (u64::MAX / 1_000_000, Ok(())),
                        _ => (0, Ok(())),
                    };
                    sleep(Duration::from_millis(wait)).await;
                    result
                }
            },
            |route| {
                assert_eq!(route.remote.port(), 1);
                failed.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await
        .map(|(route, ())| route.remote.port());
        assert_eq!(open.load(Ordering::SeqCst), 0);
        let took = begin.elapsed().as_millis() as u64;
        (
            result,
            took,
            started.into_inner().unwrap(),
            failed.into_inner(),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_starts_when_one_fails_or_is_slow() {
        assert_eq!(run(&[4, 4]).await, (Ok(4), 0, vec![4], 0));
        assert_eq!(run(&[1, 4]).await, (Ok(4), 100, vec![1, 4], 1));
        assert_eq!(run(&[3, 4]).await, (Ok(4), 250, vec![3, 4], 0));
        // The slow one still wins if it is first, though others were started.
        assert_eq!(run(&[2, 3, 4]).await, (Ok(2), 400, vec![2, 3], 0));
        assert_eq!(run(&[3, 1, 2]).await, (Ok(2), 750, vec![3, 1, 2], 1));
        // After a failure the wait starts afresh.
        assert_eq!(run(&[1, 3, 4]).await, (Ok(4), 350, vec![1, 3, 4], 1));
        let error = NetError::Tls("one".into());
        assert_eq!(run(&[1, 1]).await, (Err(error), 200, vec![1, 1], 2));
    }
}
