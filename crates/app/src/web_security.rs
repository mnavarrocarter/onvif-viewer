//! Authentication and browser-origin checks for the optional LAN listener.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr},
    sync::Mutex,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use url::{Host, Url};

/// Authentication is mandatory even for static assets and signaling.
pub fn authenticate(header: Option<&str>, username: &str, password: &str) -> bool {
    let Some(encoded) = header.and_then(|h| h.strip_prefix("Basic ")) else {
        return false;
    };
    let Ok(decoded) = STANDARD.decode(encoded) else {
        return false;
    };
    let Some(split) = decoded.iter().position(|b| *b == b':') else {
        return false;
    };
    let (user, pass) = decoded.split_at(split);
    // Compare fixed-size digests: `ct_eq` on slices returns early when the lengths
    // differ, which would reveal the length of the configured credentials.
    let digest = |bytes: &[u8]| -> [u8; 32] { Sha256::digest(bytes).into() };
    let user_matches = digest(user).ct_eq(&digest(username.as_bytes()));
    let pass_matches = digest(&pass[1..]).ct_eq(&digest(password.as_bytes()));
    bool::from(user_matches & pass_matches)
}

/// Failed logins a client may make before it has to wait between attempts.
const FREE_FAILURES: u32 = 5;
/// The longest wait: the delay doubles with each further failure up to this.
const MAX_LOGIN_DELAY: Duration = Duration::from_secs(60);
/// A client's failures are forgotten after this long without another one.
const FORGET_FAILURES: Duration = Duration::from_secs(15 * 60);
/// Clients tracked at once. The stalest is forgotten first when the table is full.
const MAX_TRACKED_CLIENTS: usize = 4096;

struct Failures {
    count: u32,
    last: Instant,
}

/// Slows down password guessing: after repeated failed logins from one client, its
/// credentials are not checked again until a delay has passed.
#[derive(Default)]
pub struct LoginThrottle(Mutex<HashMap<IpAddr, Failures>>);

/// IPv6 clients are tracked by their /64 network, since one host can easily use many
/// addresses within it.
fn client_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) => {
            let [a, b, c, d, ..] = ip.segments();
            IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
        ip => ip,
    }
}

fn login_delay(failures: u32) -> Duration {
    match failures.checked_sub(FREE_FAILURES) {
        None => Duration::ZERO,
        Some(extra) => (Duration::from_secs(1) * (1 << extra.min(6))).min(MAX_LOGIN_DELAY),
    }
}

impl LoginThrottle {
    /// How long `ip` must still wait before its credentials are checked again.
    pub fn retry_after(&self, ip: IpAddr, now: Instant) -> Option<Duration> {
        let clients = self.0.lock().unwrap();
        let failures = clients.get(&client_key(ip))?;
        let ready = failures.last + login_delay(failures.count);
        (now < ready).then(|| ready - now)
    }

    pub fn failed(&self, ip: IpAddr, now: Instant) {
        let key = client_key(ip);
        let mut clients = self.0.lock().unwrap();
        if !clients.contains_key(&key) && clients.len() >= MAX_TRACKED_CLIENTS {
            clients.retain(|_, f| now.saturating_duration_since(f.last) < FORGET_FAILURES);
            if clients.len() >= MAX_TRACKED_CLIENTS
                && let Some(stalest) = clients.iter().min_by_key(|(_, f)| f.last).map(|(k, _)| *k)
            {
                clients.remove(&stalest);
            }
        }
        let failures = clients.entry(key).or_insert(Failures {
            count: 0,
            last: now,
        });
        if now.saturating_duration_since(failures.last) >= FORGET_FAILURES {
            failures.count = 0;
        }
        failures.count = failures.count.saturating_add(1);
        failures.last = now;
    }

    pub fn succeeded(&self, ip: IpAddr) {
        self.0.lock().unwrap().remove(&client_key(ip));
    }
}

/// Accept IP literals and localhost, plus explicitly configured proxy hostnames.
/// Names supplied by a request are never resolved: that would enable DNS rebinding.
pub fn allowed_host(authority: &str, port: u16, extra_hosts: &[String]) -> bool {
    if authority.contains(['/', '@', '?', '#', '\\']) {
        return false;
    }
    let Ok(url) = Url::parse(&format!("http://{authority}/")) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    if extra_hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(authority))
    {
        return true;
    }
    if url.port_or_known_default() != Some(port) {
        return false;
    }
    match url.host() {
        Some(Host::Ipv4(_)) | Some(Host::Ipv6(_)) => true,
        Some(Host::Domain(host)) => host == "localhost",
        None => false,
    }
}

/// Mutations require an Origin matching the validated request authority exactly.
/// A trusted reverse proxy must preserve Host and Origin (and explicitly allow its host).
pub fn same_origin(origin: Option<&str>, authority: &str) -> bool {
    let Some(origin) = origin else { return false };
    let Ok(url) = Url::parse(origin) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    let Ok(target) = Url::parse(&format!("{}://{authority}/", url.scheme())) else {
        return false;
    };
    url.origin() == target.origin()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_auth_requires_exact_credentials() {
        assert!(authenticate(Some("Basic dXNlcjpwYXNz"), "user", "pass"));
        assert!(!authenticate(Some("Basic dXNlcjpwYXNz"), "user", "wrong"));
        assert!(!authenticate(None, "user", "pass"));
        // user:pas, user:passw and use:pass differ only in length.
        assert!(!authenticate(Some("Basic dXNlcjpwYXM="), "user", "pass"));
        assert!(!authenticate(
            Some("Basic dXNlcjpwYXNzdw=="),
            "user",
            "pass"
        ));
        assert!(!authenticate(Some("Basic dXNlOnBhc3M="), "user", "pass"));
        // A password may itself contain a colon.
        assert!(authenticate(
            Some("Basic dXNlcjpwYTpzcw=="),
            "user",
            "pa:ss"
        ));
    }

    #[test]
    fn repeated_failed_logins_must_wait() {
        let throttle = LoginThrottle::default();
        let client: IpAddr = "192.168.1.20".parse().unwrap();
        let other: IpAddr = "192.168.1.21".parse().unwrap();
        let now = Instant::now();
        for _ in 0..FREE_FAILURES - 1 {
            throttle.failed(client, now);
            assert_eq!(throttle.retry_after(client, now), None);
        }
        throttle.failed(client, now);
        assert_eq!(
            throttle.retry_after(client, now),
            Some(Duration::from_secs(1))
        );
        assert_eq!(throttle.retry_after(other, now), None);
        // The delay doubles with each further failure, up to a limit.
        throttle.failed(client, now);
        assert_eq!(
            throttle.retry_after(client, now),
            Some(Duration::from_secs(2))
        );
        for _ in 0..20 {
            throttle.failed(client, now);
        }
        assert_eq!(throttle.retry_after(client, now), Some(MAX_LOGIN_DELAY));
        assert_eq!(throttle.retry_after(client, now + MAX_LOGIN_DELAY), None);
        // Failures are forgotten after a while, and on success.
        throttle.failed(client, now + FORGET_FAILURES);
        assert_eq!(throttle.retry_after(client, now + FORGET_FAILURES), None);
        for _ in 0..FREE_FAILURES {
            throttle.failed(client, now);
        }
        throttle.succeeded(client);
        assert_eq!(throttle.retry_after(client, now), None);
    }

    #[test]
    fn login_throttle_groups_ipv6_networks_and_mapped_addresses() {
        let throttle = LoginThrottle::default();
        let now = Instant::now();
        for _ in 0..FREE_FAILURES {
            throttle.failed("2001:db8:1:2::1".parse().unwrap(), now);
            throttle.failed("::ffff:10.0.0.5".parse().unwrap(), now);
        }
        assert!(
            throttle
                .retry_after("2001:db8:1:2:ffff::9".parse().unwrap(), now)
                .is_some()
        );
        assert!(
            throttle
                .retry_after("2001:db8:1:3::1".parse().unwrap(), now)
                .is_none()
        );
        assert!(
            throttle
                .retry_after("10.0.0.5".parse().unwrap(), now)
                .is_some()
        );
    }

    #[test]
    fn login_throttle_tracks_a_bounded_number_of_clients() {
        let throttle = LoginThrottle::default();
        let now = Instant::now();
        let first: IpAddr = "10.0.0.1".parse().unwrap();
        for _ in 0..FREE_FAILURES {
            throttle.failed(first, now);
        }
        for i in 0..MAX_TRACKED_CLIENTS as u32 {
            throttle.failed(
                IpAddr::V4((0x0b00_0000 + i).into()),
                now + Duration::from_millis(1),
            );
        }
        assert_eq!(throttle.0.lock().unwrap().len(), MAX_TRACKED_CLIENTS);
        // The stalest client was forgotten to make room.
        assert_eq!(throttle.retry_after(first, now), None);
    }

    #[test]
    fn rejects_rebinding_and_cross_origin() {
        assert!(allowed_host("192.168.1.2:8080", 8080, &[]));
        assert!(!allowed_host("attacker.example:8080", 8080, &[]));
        assert!(!allowed_host("user@192.168.1.2:8080", 8080, &[]));
        assert!(same_origin(
            Some("http://192.168.1.2:8080"),
            "192.168.1.2:8080"
        ));
        assert!(same_origin(Some("http://[::1]:8080"), "[::1]:8080"));
        assert!(same_origin(Some("https://example.org"), "example.org:443"));
        assert!(!same_origin(
            Some("http://attacker.example:8080"),
            "192.168.1.2:8080"
        ));
        assert!(!same_origin(None, "192.168.1.2:8080"));
    }
}
