//! Authentication and browser-origin checks for the optional LAN listener.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    hash::Hash,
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

/// How failed logins are counted for one kind of client key: `free` failures are
/// allowed, then the delay doubles with each further one, from 1 s up to `max_delay`.
#[derive(Clone, Copy)]
struct Tier {
    free: u32,
    max_delay: Duration,
}
/// Per exact client address: an IPv4 address or a full IPv6 address. While this tier
/// delays a client, its credentials are not checked at all, so it cannot keep guessing.
const ADDRESS_TIER: Tier = Tier {
    free: 5,
    max_delay: Duration::from_secs(60),
};
/// Per IPv6 /64 network, in which one host can use any number of addresses. Every
/// device on the LAN usually shares it, so this tier never refuses correct credentials:
/// it only answers wrong ones late, which slows down guessing from rotating addresses.
const NETWORK_TIER: Tier = Tier {
    free: 50,
    max_delay: Duration::from_secs(30),
};
/// A key's failures are forgotten after this long without another one.
const FORGET_FAILURES: Duration = Duration::from_secs(15 * 60);
/// Keys tracked at once per tier. The stalest is forgotten first when a table is full.
const MAX_TRACKED_CLIENTS: usize = 4096;

struct Failures {
    count: u32,
    last: Instant,
}

/// The outcome of a login attempt.
#[derive(Debug, PartialEq)]
pub enum Login {
    Allowed,
    /// Wrong credentials. Answer only after `slow_down`.
    Denied {
        slow_down: Duration,
    },
    /// Too many failures from this address: its credentials were not checked. Try again
    /// after this long.
    Wait(Duration),
}

/// Slows down password guessing, per client address and per IPv6 /64 network.
#[derive(Default)]
pub struct LoginThrottle(Mutex<Clients>);
#[derive(Default)]
struct Clients {
    addresses: HashMap<IpAddr, Failures>,
    networks: HashMap<Ipv6Addr, Failures>,
}

/// The IPv6 /64 network `ip` belongs to, if it is an IPv6 address.
fn network(ip: IpAddr) -> Option<Ipv6Addr> {
    match ip {
        IpAddr::V6(ip) => {
            let [a, b, c, d, ..] = ip.segments();
            Some(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
        IpAddr::V4(_) => None,
    }
}

fn delay(tier: Tier, failures: u32) -> Duration {
    match failures.checked_sub(tier.free) {
        None => Duration::ZERO,
        Some(extra) => (Duration::from_secs(1) * (1 << extra.min(10))).min(tier.max_delay),
    }
}

/// How long `key` must still wait.
fn remaining<K: Eq + Hash>(
    table: &HashMap<K, Failures>,
    key: &K,
    tier: Tier,
    now: Instant,
) -> Option<Duration> {
    let failures = table.get(key)?;
    let ready = failures.last + delay(tier, failures.count);
    (now < ready).then(|| ready - now)
}

fn record<K: Eq + Hash + Copy>(table: &mut HashMap<K, Failures>, key: K, now: Instant) {
    if !table.contains_key(&key) && table.len() >= MAX_TRACKED_CLIENTS {
        table.retain(|_, f| now.saturating_duration_since(f.last) < FORGET_FAILURES);
        if table.len() >= MAX_TRACKED_CLIENTS
            && let Some(stalest) = table.iter().min_by_key(|(_, f)| f.last).map(|(k, _)| *k)
        {
            table.remove(&stalest);
        }
    }
    let failures = table.entry(key).or_insert(Failures {
        count: 0,
        last: now,
    });
    if now.saturating_duration_since(failures.last) >= FORGET_FAILURES {
        failures.count = 0;
    }
    failures.count = failures.count.saturating_add(1);
    failures.last = now;
}

impl LoginThrottle {
    /// Decides a login attempt from `ip`. `valid` is the (constant-time) credential
    /// check. It runs under the throttle's lock, together with the delay check and the
    /// failure count, so concurrent attempts cannot slip past a delay.
    pub fn attempt(&self, ip: IpAddr, now: Instant, valid: impl FnOnce() -> bool) -> Login {
        let ip = ip.to_canonical();
        let mut clients = self.0.lock().unwrap();
        if let Some(wait) = remaining(&clients.addresses, &ip, ADDRESS_TIER, now) {
            return Login::Wait(wait);
        }
        if valid() {
            // The network's count is kept: one device signing in says nothing about the
            // others guessing.
            clients.addresses.remove(&ip);
            return Login::Allowed;
        }
        record(&mut clients.addresses, ip, now);
        let slow_down = network(ip)
            .and_then(|network| {
                record(&mut clients.networks, network, now);
                remaining(&clients.networks, &network, NETWORK_TIER, now)
            })
            .unwrap_or_default();
        Login::Denied { slow_down }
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

    fn fail(throttle: &LoginThrottle, ip: &str, now: Instant) -> Login {
        throttle.attempt(ip.parse().unwrap(), now, || false)
    }
    fn succeed(throttle: &LoginThrottle, ip: &str, now: Instant) -> Login {
        throttle.attempt(ip.parse().unwrap(), now, || true)
    }
    const NO_DELAY: Login = Login::Denied {
        slow_down: Duration::ZERO,
    };

    #[test]
    fn repeated_failed_logins_from_one_address_must_wait() {
        let throttle = LoginThrottle::default();
        let now = Instant::now();
        for _ in 0..ADDRESS_TIER.free {
            assert_eq!(fail(&throttle, "192.168.1.20", now), NO_DELAY);
        }
        // Even the right password is not checked during the delay.
        assert_eq!(
            succeed(&throttle, "192.168.1.20", now),
            Login::Wait(Duration::from_secs(1))
        );
        assert_eq!(succeed(&throttle, "192.168.1.21", now), Login::Allowed);
        // The delay doubles with each further failure, up to a limit.
        let mut now = now + Duration::from_secs(1);
        assert_eq!(fail(&throttle, "192.168.1.20", now), NO_DELAY);
        assert_eq!(
            fail(&throttle, "192.168.1.20", now),
            Login::Wait(Duration::from_secs(2))
        );
        for _ in 0..20 {
            now += ADDRESS_TIER.max_delay;
            fail(&throttle, "192.168.1.20", now);
        }
        assert_eq!(
            fail(&throttle, "192.168.1.20", now),
            Login::Wait(ADDRESS_TIER.max_delay)
        );
        // A successful login clears the failures.
        now += ADDRESS_TIER.max_delay;
        assert_eq!(succeed(&throttle, "192.168.1.20", now), Login::Allowed);
        assert_eq!(fail(&throttle, "192.168.1.20", now), NO_DELAY);
        // So does a quiet period.
        for _ in 0..ADDRESS_TIER.free {
            fail(&throttle, "192.168.1.20", now);
        }
        assert_eq!(
            fail(&throttle, "192.168.1.20", now + FORGET_FAILURES),
            NO_DELAY
        );
    }

    #[test]
    fn a_guessing_client_on_the_same_network_does_not_block_a_correct_login() {
        let throttle = LoginThrottle::default();
        let now = Instant::now();
        // A host guesses from many addresses in its /64.
        for host in 1..NETWORK_TIER.free {
            assert_eq!(
                fail(&throttle, &format!("2001:db8:1:2::{host:x}"), now),
                NO_DELAY
            );
        }
        assert_eq!(
            fail(&throttle, "2001:db8:1:2::ffff", now),
            Login::Denied {
                slow_down: Duration::from_secs(1)
            }
        );
        // Another device on that network still signs in at once...
        assert_eq!(
            succeed(&throttle, "2001:db8:1:2:aaaa::1", now),
            Login::Allowed
        );
        // ...but its wrong password is answered late, as for any address there.
        assert!(matches!(
            fail(&throttle, "2001:db8:1:2:aaaa::1", now),
            Login::Denied { slow_down } if slow_down > Duration::ZERO
        ));
        // Other networks are unaffected.
        assert_eq!(fail(&throttle, "2001:db8:1:3::1", now), NO_DELAY);
        // One guessing address is still refused outright.
        for _ in 1..ADDRESS_TIER.free {
            fail(&throttle, "2001:db8:1:2::1", now);
        }
        assert!(matches!(
            succeed(&throttle, "2001:db8:1:2::1", now),
            Login::Wait(_)
        ));
        // The network's delay is capped.
        for host in 0..100 {
            fail(&throttle, &format!("2001:db8:1:2:bbbb::{host:x}"), now);
        }
        assert_eq!(
            fail(&throttle, "2001:db8:1:2:cccc::1", now),
            Login::Denied {
                slow_down: NETWORK_TIER.max_delay
            }
        );
    }

    #[test]
    fn ipv4_mapped_addresses_count_as_ipv4() {
        let throttle = LoginThrottle::default();
        let now = Instant::now();
        for _ in 0..ADDRESS_TIER.free {
            fail(&throttle, "::ffff:10.0.0.5", now);
        }
        assert!(matches!(
            succeed(&throttle, "10.0.0.5", now),
            Login::Wait(_)
        ));
    }

    #[test]
    fn login_throttle_tracks_a_bounded_number_of_clients() {
        let throttle = LoginThrottle::default();
        let now = Instant::now();
        for _ in 0..ADDRESS_TIER.free {
            fail(&throttle, "10.0.0.1", now);
        }
        for i in 0..MAX_TRACKED_CLIENTS as u32 {
            let ip = IpAddr::V4((0x0b00_0000 + i).into());
            throttle.attempt(ip, now + Duration::from_millis(1), || false);
        }
        assert_eq!(
            throttle.0.lock().unwrap().addresses.len(),
            MAX_TRACKED_CLIENTS
        );
        // The stalest client was forgotten to make room.
        assert_eq!(succeed(&throttle, "10.0.0.1", now), Login::Allowed);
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
