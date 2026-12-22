use std::time::Duration;

use crate::log::finish_inline;
use crate::log_warn;

/// Failures in a row before the wait grows; a brief outage shouldn't delay
/// finding a stream.
const PATIENCE: u32 = 2;
const MAX_BACKOFF: Duration = Duration::from_secs(10 * 60);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

/// Spaces out the checks of a channel that keep failing, as each one can
/// prolong a bot check or a rate limit.
#[derive(Default)]
pub struct Backoff {
    failures: u32,
    asked: Duration,
    /// The longest wait already logged.
    logged: Duration,
}

impl Backoff {
    /// `retry_after`: how long the server asked to wait.
    pub fn failed(&mut self, retry_after: Option<Duration>) {
        self.failures += 1;
        self.asked = retry_after.unwrap_or_default().min(MAX_RETRY_AFTER);
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// How long to wait before the next check, normally `interval`.
    pub fn wait(&mut self, interval: Duration) -> Duration {
        let doublings = self.failures.saturating_sub(PATIENCE).min(16);
        let wait = interval.saturating_mul(1 << doublings).min(MAX_BACKOFF).max(interval).max(self.asked);
        if wait > interval.max(self.logged) {
            self.logged = wait;
            finish_inline();
            let (failures, secs) = (self.failures, wait.as_secs());
            log_warn!("Checks of the channel that failed in a row: {failures}. The next one is in {secs} seconds.");
        }
        wait
    }
}
