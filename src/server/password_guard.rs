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
    /// The password was not checked. Holds the time left.
    CoolingDown(Duration),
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
        failures.retain(|_, f| f.last.elapsed() < self.cooldown);

        if let Some(f) = failures.get(&client).filter(|f| f.count >= self.max_attempts) {
            return Attempt::CoolingDown(self.cooldown.saturating_sub(f.last.elapsed()));
        }
        if is_correct() {
            failures.remove(&client);
            return Attempt::Accepted;
        }

        let now = Instant::now();
        let f = failures.entry(client).or_insert(Failures { count: 0, last: now });
        f.count += 1;
        f.last = now;
        tracing::warn!("Wrong password from {client} ({} in a row)", f.count);
        Attempt::Wrong
    }
}

pub fn cooldown_message(left: Duration) -> String {
    let minutes = left.as_secs().div_ceil(60).max(1);
    let unit = if minutes == 1 { "minute" } else { "minutes" };
    format!("Too many wrong passwords. Try again in {minutes} {unit}.")
}

/// The address to count attempts for.
///
/// A reverse proxy on this machine connects from loopback and appends the real client
/// to X-Forwarded-For. Clients can write the entries before the last one, and anyone
/// connecting directly can write all of them, so nothing else is trusted.
pub fn client_address(peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
    let peer = peer.ip().to_canonical();
    let forwarded = headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .filter(|_| peer.is_loopback())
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
        let guard = PasswordGuard::new(2, Duration::from_millis(100));
        assert_eq!(guard.attempt(CLIENT, || false), Attempt::Wrong);
        assert_eq!(guard.attempt(CLIENT, || false), Attempt::Wrong);
        assert!(matches!(
            guard.attempt(CLIENT, || panic!("checked during cooldown")),
            Attempt::CoolingDown(_)
        ));

        std::thread::sleep(Duration::from_millis(120));
        // The count starts over too, so one more mistake does not lock again
        assert_eq!(guard.attempt(CLIENT, || false), Attempt::Wrong);
        assert_eq!(guard.attempt(CLIENT, || true), Attempt::Accepted);
    }

    #[test]
    fn message_rounds_up() {
        let message = |secs| cooldown_message(Duration::from_secs(secs));
        assert!(message(1799).contains("30 minutes"));
        assert!(message(60).contains("1 minute."));
        assert!(message(0).contains("1 minute."));
    }

    #[test]
    fn client_addresses() {
        let address = |peer: &str, forwarded: &[&str]| {
            let mut headers = HeaderMap::new();
            for value in forwarded {
                headers.append("x-forwarded-for", value.parse().unwrap());
            }
            client_address(peer.parse().unwrap(), &headers).to_string()
        };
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
