use std::time::Duration;

use chrono::Utc;
use rand::Rng;
use reqwest::header::HeaderMap;
use tokio_util::sync::CancellationToken;

/// Parses an HTTP `Retry-After` header (delta-seconds or RFC 2822 HTTP-date) into a bounded `Duration`.
pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs.min(60)));
    }
    if let Ok(secs_f) = raw.parse::<f64>()
        && secs_f.is_finite()
        && secs_f >= 0.0
    {
        return Some(Duration::from_secs_f64(secs_f.min(60.0)));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        let delta = dt.with_timezone(&Utc) - Utc::now();
        let ms = u64::try_from(delta.num_milliseconds().max(0)).unwrap_or(0);
        return Some(Duration::from_millis(ms.min(60_000)));
    }
    None
}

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
        self.sleep_before_retry_with_hint(attempt, None, cancel)
            .await
    }

    /// Whether the upstream asked for a longer pause than `max_delay_ms` allows (#125). Waiting
    /// less would only be rejected again, so callers should return the error at once and let
    /// `FallbackModel` move on. Raise `max_delay_ms` to wait out long `Retry-After` hints instead.
    pub fn retry_after_exceeds_limit(&self, retry_after: Option<Duration>) -> bool {
        retry_after.is_some_and(|hint| hint > Duration::from_millis(self.max_delay_ms))
    }

    /// Sleeps before retry, honoring an upstream HTTP `Retry-After` duration hint (capped at
    /// `max_delay_ms`) when provided.
    pub async fn sleep_before_retry_with_hint(
        &self,
        attempt: u32,
        retry_after: Option<Duration>,
        cancel: &CancellationToken,
    ) -> bool {
        let cap = Duration::from_millis(self.max_delay_ms);
        let delay = retry_after
            .map(|hint| hint.min(cap))
            .unwrap_or_else(|| self.backoff_delay(attempt));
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
