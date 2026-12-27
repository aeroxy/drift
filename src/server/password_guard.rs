//! Limits password guessing. The web sign-in and the drift-to-drift handshake share
//! one guard, so a client cannot get extra attempts by switching between them.

use axum::http::HeaderMap;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct PasswordGuard {
    max_attempts: u32,
    cooldown: Duration,
    failures: Mutex<HashMap<IpAddr, Failures>>,
}

struct Failures {
    count: u32,
    last: Instant,
}

#[derive(Debug, PartialEq)]
pub enum Attempt {
    Accepted,
    Wrong,
    /// The password was not checked. Holds the seconds left, rounded up.
    CoolingDown(u64),
}

impl PasswordGuard {
    pub fn new(max_attempts: u32, cooldown: Duration) -> Self {
        Self {
            max_attempts,
            cooldown,
            failures: Mutex::new(HashMap::new()),
        }
    }

    /// Runs `is_correct` unless the client is cooling down. The lock is held throughout,
    /// so parallel attempts cannot get past the limit.
    pub fn attempt(&self, client: IpAddr, is_correct: impl FnOnce() -> bool) -> Attempt {
        let mut failures = self.failures.lock().unwrap();
        let now = Instant::now();
        failures.retain(|_, f| now.duration_since(f.last) < self.cooldown);

        if let Some(f) = failures.get(&client).filter(|f| f.count >= self.max_attempts) {
            let left = self.cooldown - now.duration_since(f.last);
            return Attempt::CoolingDown(left.as_secs_f64().ceil() as u64);
        }
        if is_correct() {
            failures.remove(&client);
            return Attempt::Accepted;
        }

        let f = failures.entry(client).or_insert(Failures { count: 0, last: now });
        f.count += 1;
        f.last = now;
        tracing::warn!(
            "Wrong password from {client} ({} of {})",
            f.count,
            self.max_attempts
        );
        Attempt::Wrong
    }
}

pub fn cooldown_message(seconds: u64) -> String {
    let minutes = seconds.div_ceil(60);
    let unit = if minutes == 1 { "minute" } else { "minutes" };
    format!("Too many wrong passwords. Try again in {minutes} {unit}.")
}

/// The address to count attempts for.
///
/// A reverse proxy on this machine connects from loopback and appends the real client
/// to X-Forwarded-For. Clients can write the entries before the last one. Tunnels also
/// connect from loopback but append nothing, so the header only counts with
/// `trust_proxy`.
pub fn client_address(peer: SocketAddr, headers: &HeaderMap, trust_proxy: bool) -> IpAddr {
    let peer = peer.ip().to_canonical();
    let forwarded = headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .filter(|_| trust_proxy && peer.is_loopback())
        .and_then(|value| value.to_str().ok()?.rsplit(',').next()?.trim().parse().ok());

    match forwarded.unwrap_or(peer).to_canonical() {
        // One IPv6 client usually owns a whole /64
        IpAddr::V6(ip) => Ipv6Addr::from(u128::from(ip) & !u128::from(u64::MAX)).into(),
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 0, 9));

    #[test]
    fn cooldown_ends() {
        let guard = PasswordGuard::new(2, Duration::from_secs(1));
        let refused = || guard.attempt(CLIENT, || panic!("checked during cooldown"));
        assert_eq!(guard.attempt(CLIENT, || false), Attempt::Wrong);
        assert_eq!(guard.attempt(CLIENT, || false), Attempt::Wrong);
        assert_eq!(refused(), Attempt::CoolingDown(1));

        // Trying again in the meantime does not extend it
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(refused(), Attempt::CoolingDown(1));
        std::thread::sleep(Duration::from_millis(600));

        // The count starts over too, so one more mistake does not lock again
        assert_eq!(guard.attempt(CLIENT, || false), Attempt::Wrong);
        assert_eq!(guard.attempt(CLIENT, || true), Attempt::Accepted);
    }

    #[test]
    fn message_rounds_up() {
        assert!(cooldown_message(1741).contains("30 minutes."));
        assert!(cooldown_message(61).contains("2 minutes."));
        assert!(cooldown_message(1).contains("1 minute."));
    }

    #[test]
    fn client_addresses() {
        let address_with = |trust_proxy: bool, peer: &str, forwarded: &[&str]| {
            let mut headers = HeaderMap::new();
            for value in forwarded {
                headers.append("x-forwarded-for", value.parse().unwrap());
            }
            client_address(peer.parse().unwrap(), &headers, trust_proxy).to_string()
        };
        assert_eq!(address_with(false, "127.0.0.1:5000", &["1.1.1.1"]), "127.0.0.1");

        let address = |peer: &str, forwarded: &[&str]| address_with(true, peer, forwarded);
        assert_eq!(address("192.168.0.9:5000", &[]), "192.168.0.9");
        assert_eq!(address("192.168.0.9:5000", &["1.1.1.1"]), "192.168.0.9");
        assert_eq!(address("127.0.0.1:5000", &[]), "127.0.0.1");
        assert_eq!(address("127.0.0.1:5000", &["garbage"]), "127.0.0.1");
        assert_eq!(address("127.0.0.1:5000", &["1.1.1.1, 2.2.2.2"]), "2.2.2.2");
        assert_eq!(address("127.0.0.1:5000", &["1.1.1.1", "2.2.2.2"]), "2.2.2.2");
        assert_eq!(address("[::ffff:192.168.0.9]:5000", &[]), "192.168.0.9");
        assert_eq!(address("[2001:db8:1:2:3:4:5:6]:5000", &[]), "2001:db8:1:2::");
    }
}
