//! Retrying fetches that failed for reasons that may pass.

use std::time::{Duration, SystemTime};

/// Which repositories to fetch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scope {
    /// All of them.
    All,
    /// Only those whose last fetch failed for a reason that may pass.
    Retryable,
}

/// What came of fetching every repository, including any retries so far.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// All succeeded.
    Succeeded,
    /// Some failed, for reasons that retrying won't help.
    Failed,
    /// Some failed, for reasons that may pass.
    Retryable,
}

/// Spaces out retries exponentially, until it's time to give up.
pub struct Backoff;

impl Backoff {
    /// Gives up `_give_up_after` the first failure.
    pub fn new(_give_up_after: Duration) -> Self {
        Backoff
    }

    /// How long to wait before retrying after a failure at `_now`, or `None` to give up.
    pub fn next_delay(&mut self, _now: SystemTime) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + secs)
    }

    fn secs(secs: u64) -> Option<Duration> {
        Some(Duration::from_secs(secs))
    }

    #[test]
    fn doubles_the_delay_after_each_failure() {
        let mut backoff = Backoff::new(Duration::from_secs(300));

        assert_eq!(backoff.next_delay(at(0)), secs(5));
        assert_eq!(backoff.next_delay(at(5)), secs(10));
        assert_eq!(backoff.next_delay(at(15)), secs(20));
    }

    #[test]
    fn gives_up_after_a_last_retry_when_time_runs_out() {
        let mut backoff = Backoff::new(Duration::from_secs(30));

        assert_eq!(backoff.next_delay(at(100)), secs(5));
        assert_eq!(backoff.next_delay(at(105)), secs(10));
        // Doubling again would be too late.
        assert_eq!(backoff.next_delay(at(115)), secs(15));
        assert_eq!(backoff.next_delay(at(130)), None);
        assert_eq!(backoff.next_delay(at(1000)), None);
    }

    #[test]
    fn counts_the_time_that_retries_take() {
        let mut backoff = Backoff::new(Duration::from_secs(300));

        assert_eq!(backoff.next_delay(at(0)), secs(5));
        assert_eq!(backoff.next_delay(at(305)), None);
    }

    #[test]
    fn never_retries_when_given_no_time() {
        assert_eq!(Backoff::new(Duration::ZERO).next_delay(at(0)), None);
    }
}
