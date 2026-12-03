//! Deciding how often to fetch each repository.

use std::time::{Duration, SystemTime};

/// How often to fetch repositories, depending on how often they're updated.
#[derive(Clone, Copy)]
pub struct Pace {
    /// How long to wait, at least, between a repository's fetches.
    pub min_interval: Duration,
    /// How long to wait, at most, unless that's less than `min_interval`.
    pub max_interval: Duration,
}

impl Pace {
    /// How long to wait at `now` before next fetching a repository that was updated at `updates`,
    /// latest first.
    ///
    /// That's the geometric mean of `min_interval` and the time between updates. An interval
    /// proportional to the square root of the time between a repository's updates minimizes how long
    /// updates to all repositories wait, on average, for the number of fetches made.
    pub fn interval(&self, updates: &[SystemTime], now: SystemTime) -> Duration {
        let Some(gap) = time_between(updates, now) else {
            return self.max_interval.max(self.min_interval);
        };
        let mean = (self.min_interval.as_secs_f64() * gap.as_secs_f64()).sqrt();
        Duration::from_secs_f64(mean)
            .min(self.max_interval)
            .max(self.min_interval)
    }
}

/// Estimates the time between `updates`, given latest first, as of `now`.
///
/// Updates come in bursts, so it's the shortest average time between the last one, two, three, and so
/// on, and `now`. So a single update is enough to expect more, but if none come, a repository with a
/// history of updates is still expected to have them sooner than one without.
fn time_between(updates: &[SystemTime], now: SystemTime) -> Option<Duration> {
    updates
        .iter()
        .zip(1..)
        // An error means that the clock went backwards, so the update must be recent.
        .map(|(update, count)| now.duration_since(*update).unwrap_or_default() / count)
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACE: Pace = Pace {
        min_interval: minutes(1),
        max_interval: minutes(6 * 60),
    };

    const fn minutes(minutes: u64) -> Duration {
        Duration::from_secs(minutes * 60)
    }

    /// The interval after updates this many minutes ago.
    fn interval(minutes_ago: &[u64]) -> Duration {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let updates: Vec<_> = minutes_ago.iter().map(|ago| now - minutes(*ago)).collect();
        PACE.interval(&updates, now)
    }

    #[test]
    fn grows_with_the_square_root_of_the_time_since_an_update() {
        assert_eq!(interval(&[4]), minutes(2));
        assert_eq!(interval(&[100]), minutes(10));
        assert_eq!(interval(&[10_000]), minutes(100));
    }

    #[test]
    fn stays_within_bounds() {
        assert_eq!(interval(&[0]), PACE.min_interval);
        assert_eq!(interval(&[1_000_000]), PACE.max_interval);
        assert_eq!(interval(&[]), PACE.max_interval);
    }

    #[test]
    fn is_shorter_with_a_history_of_updates() {
        assert_eq!(
            interval(&[100, 110, 120, 400]),
            Duration::from_secs_f64(60.0 * 40f64.sqrt())
        );
    }

    #[test]
    fn is_short_after_an_update_despite_a_history_without_them() {
        assert_eq!(interval(&[4, 500_000, 1_000_000]), minutes(2));
    }

    #[test]
    fn is_shortest_after_the_clock_goes_backwards() {
        let now = SystemTime::UNIX_EPOCH;

        assert_eq!(PACE.interval(&[now + minutes(100)], now), PACE.min_interval);
    }

    #[test]
    fn prefers_the_shortest_interval_to_the_longest_if_they_conflict() {
        let pace = Pace {
            min_interval: minutes(10),
            max_interval: minutes(5),
        };
        let now = SystemTime::UNIX_EPOCH + minutes(1000);

        assert_eq!(pace.interval(&[now], now), minutes(10));
        assert_eq!(pace.interval(&[], now), minutes(10));
    }
}
