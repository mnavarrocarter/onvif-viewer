//! When to reconnect a camera stream that ended or failed.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::time::{Duration, Instant};

const FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(60);
/// A stream that played at least this long before it failed was healthy, so
/// the delays start again from the first one.
const STABLE_AFTER: Duration = Duration::from_secs(30);
/// Each delay varies by up to this fraction either way, so cameras that
/// failed together, such as after a network outage, do not all reconnect at
/// the same moment.
const JITTER: f64 = 0.2;

/// Exponential backoff between reconnection attempts.
#[derive(Debug, Default)]
pub(crate) struct Backoff {
    failures: u32,
    playing_since: Option<Instant>,
}

impl Backoff {
    /// Records that the stream started playing.
    pub(crate) fn playing(&mut self, now: Instant) {
        self.playing_since.get_or_insert(now);
    }

    /// Forgets earlier failures, as when the user asks to retry.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// How long to wait before reconnecting after a failure at `now`.
    pub(crate) fn next_delay(&mut self, now: Instant) -> Duration {
        self.delay(now, random_fraction())
    }

    /// [`Self::next_delay`] with `fraction`, in `0.0..1.0`, choosing the
    /// jitter.
    fn delay(&mut self, now: Instant, fraction: f64) -> Duration {
        if self
            .playing_since
            .take()
            .is_some_and(|since| now.duration_since(since) >= STABLE_AFTER)
        {
            self.failures = 0;
        }
        let base = FIRST_DELAY
            .saturating_mul(1 << self.failures.min(6))
            .min(MAX_DELAY);
        self.failures = self.failures.saturating_add(1);
        base.mul_f64(1.0 - JITTER + 2.0 * JITTER * fraction.clamp(0.0, 1.0))
    }
}

/// A fraction in `0.0..1.0` that differs on every call. Jitter needs no
/// strong randomness: the standard library's randomly keyed hasher is enough.
fn random_fraction() -> f64 {
    let bits = RandomState::new().build_hasher().finish() >> 11;
    bits as f64 / (1_u64 << 53) as f64
}

/// Why a stream could not start.
#[derive(Debug)]
pub(crate) struct StartError {
    pub(crate) message: &'static str,
    /// Whether trying again could help. It cannot for a missing GStreamer
    /// plugin.
    pub(crate) retry: bool,
}

impl StartError {
    /// A failure that may pass, such as the camera refusing the stream.
    pub(crate) fn temporary(message: &'static str) -> Self {
        Self {
            message,
            retry: true,
        }
    }

    /// A failure that needs the user to fix the setup first.
    pub(crate) fn setup(message: &'static str) -> Self {
        Self {
            message,
            retry: false,
        }
    }
}

/// The status shown while waiting to reconnect.
pub(crate) fn waiting_message(reason: &str, delay: Duration) -> String {
    let seconds = delay.as_secs_f64().round().max(1.0);
    format!("{reason}\nReconnecting in {seconds} s…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_double_up_to_a_limit() {
        let now = Instant::now();
        let mut backoff = Backoff::default();
        let delays: Vec<_> = (0..9).map(|_| backoff.delay(now, 0.5).as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    }

    #[test]
    fn delays_vary_within_the_jitter() {
        let now = Instant::now();
        let shortest = Backoff::default().delay(now, 0.0);
        let longest = Backoff::default().delay(now, 1.0);
        assert_eq!(shortest, Duration::from_millis(800));
        assert_eq!(longest, Duration::from_millis(1200));
        for _ in 0..100 {
            let fraction = random_fraction();
            assert!((0.0..1.0).contains(&fraction), "{fraction}");
        }
        assert_ne!(random_fraction(), random_fraction());
    }

    #[test]
    fn a_stream_that_played_for_a_while_starts_over() {
        let start = Instant::now();
        let mut backoff = Backoff::default();
        for _ in 0..4 {
            backoff.delay(start, 0.5);
        }
        // Playing briefly does not count as recovering.
        backoff.playing(start);
        assert_eq!(
            backoff.delay(start + Duration::from_secs(5), 0.5).as_secs(),
            16
        );
        backoff.playing(start);
        assert_eq!(backoff.delay(start + STABLE_AFTER, 0.5).as_secs(), 1);
        assert_eq!(backoff.delay(start + STABLE_AFTER, 0.5).as_secs(), 2);
        backoff.reset();
        assert_eq!(backoff.delay(start, 0.5).as_secs(), 1);
    }

    #[test]
    fn waiting_message_names_the_reason_and_delay() {
        assert_eq!(
            waiting_message("The stream ended.", Duration::from_millis(1600)),
            "The stream ended.\nReconnecting in 2 s…"
        );
        assert_eq!(
            waiting_message("Lost.", Duration::from_millis(300)),
            "Lost.\nReconnecting in 1 s…"
        );
    }
}
