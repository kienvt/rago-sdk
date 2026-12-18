use std::time::Duration;

use rand::Rng;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay_ms: 200,
            max_delay_ms: 4_000,
        }
    }
}

impl RetryPolicy {
    /// Computes exponential backoff with full jitter (`0..=min(max_delay, base * 2^attempt)`).
    pub fn backoff_delay(&self, attempt: u32) -> Duration {
        let factor = 1u64.checked_shl(attempt.min(16)).unwrap_or(u64::MAX);
        let cap = self
            .base_delay_ms
            .saturating_mul(factor)
            .min(self.max_delay_ms);
        if cap == 0 {
            return Duration::ZERO;
        }
        let jitter_ms = rand::rng().random_range(0..=cap);
        Duration::from_millis(jitter_ms)
    }

    pub async fn sleep_before_retry(&self, attempt: u32, cancel: &CancellationToken) -> bool {
        let delay = self.backoff_delay(attempt);
        tokio::select! {
            _ = cancel.cancelled() => false,
            _ = tokio::time::sleep(delay) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_delay_respects_max_cap() {
        let policy = RetryPolicy {
            max_retries: 5,
            base_delay_ms: 100,
            max_delay_ms: 250,
        };
        for attempt in 0..10 {
            assert!(policy.backoff_delay(attempt) <= Duration::from_millis(250));
        }
    }

    #[tokio::test]
    async fn sleep_before_retry_returns_false_immediately_when_cancelled() {
        let policy = RetryPolicy {
            max_retries: 3,
            base_delay_ms: 5_000,
            max_delay_ms: 5_000,
        };
        let cancel = CancellationToken::new();
        cancel.cancel();
        let proceeded = policy.sleep_before_retry(1, &cancel).await;
        assert!(!proceeded);
    }
}
