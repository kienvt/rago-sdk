use std::time::{Duration, Instant};

use crate::plugin::OutboundDelta;

/// Per-channel delta coalescing & throttling policy (prevents Telegram/Zalo HTTP 429 rate limits).
#[derive(Debug, Clone, Copy)]
pub struct DeltaCoalescerConfig {
    pub min_interval: Duration,
    pub max_buffered_bytes: usize,
}

impl Default for DeltaCoalescerConfig {
    fn default() -> Self {
        Self {
            min_interval: Duration::from_millis(350),
            max_buffered_bytes: 256,
        }
    }
}

impl DeltaCoalescerConfig {
    pub fn telegram_default() -> Self {
        Self {
            min_interval: Duration::from_millis(400),
            max_buffered_bytes: 320,
        }
    }

    pub fn zalo_default() -> Self {
        Self {
            min_interval: Duration::from_millis(600),
            max_buffered_bytes: 512,
        }
    }

    pub fn immediate_for_tests() -> Self {
        Self {
            min_interval: Duration::from_millis(0),
            max_buffered_bytes: 1,
        }
    }
}

/// Coalesces rapid LLM streaming `TextDelta` tokens into rate-friendly outbound bursts.
pub struct DeltaCoalescer {
    run_id: String,
    cfg: DeltaCoalescerConfig,
    pending: String,
    accumulated: String,
    sequence: u64,
    last_flush: Option<Instant>,
}

impl DeltaCoalescer {
    pub fn new(run_id: impl Into<String>, cfg: DeltaCoalescerConfig) -> Self {
        Self {
            run_id: run_id.into(),
            cfg,
            pending: String::new(),
            accumulated: String::new(),
            sequence: 0,
            last_flush: None,
        }
    }

    /// Pushes a streaming text fragment and returns an `OutboundDelta` when interval or buffer thresholds fire.
    pub fn push(&mut self, fragment: &str) -> Option<OutboundDelta> {
        if fragment.is_empty() {
            return None;
        }
        self.pending.push_str(fragment);
        self.accumulated.push_str(fragment);

        let interval_ready = match self.last_flush {
            None => self.cfg.min_interval.is_zero(),
            Some(prev) => prev.elapsed() >= self.cfg.min_interval,
        };
        let size_ready = self.pending.len() >= self.cfg.max_buffered_bytes;

        if interval_ready || size_ready {
            self.flush()
        } else {
            None
        }
    }

    /// Forces emission of any remaining buffered text (e.g., before HITL pause or `RunCompleted`).
    pub fn flush(&mut self) -> Option<OutboundDelta> {
        if self.pending.is_empty() {
            return None;
        }
        self.sequence = self.sequence.saturating_add(1);
        self.last_flush = Some(Instant::now());
        Some(OutboundDelta {
            run_id: self.run_id.clone(),
            text: std::mem::take(&mut self.pending),
            accumulated_text: self.accumulated.clone(),
            sequence: self.sequence,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_small_vietnamese_tokens_and_flushes_cleanly() {
        let mut c = DeltaCoalescer::new(
            "run_1",
            DeltaCoalescerConfig {
                min_interval: Duration::from_secs(10),
                max_buffered_bytes: 30,
            },
        );
        assert!(c.push("Xin ").is_none());
        assert!(c.push("chào ").is_none());
        let burst = c.push("Việt Nam thân yêu 🚀!").unwrap();
        assert_eq!(burst.sequence, 1);
        assert_eq!(burst.text, "Xin chào Việt Nam thân yêu 🚀!");
        assert!(c.push(" Tiếp").is_none());
        let tail = c.flush().unwrap();
        assert_eq!(tail.sequence, 2);
        assert_eq!(tail.text, " Tiếp");
        assert!(tail.accumulated_text.ends_with("Tiếp"));
    }
}
