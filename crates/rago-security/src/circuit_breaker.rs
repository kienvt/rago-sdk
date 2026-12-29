use std::collections::HashMap;
use std::hash::Hasher;
use std::sync::Mutex;

use ahash::AHasher;
use rago_core::RagoError;

const DEFAULT_RUN_KEY: &str = "_default";
const MAX_TRACKED_RUNS: usize = 4096;

#[derive(Debug, Default)]
struct BreakerState {
    last_call_hash: Option<u64>,
    identical_streak: u32,
    consecutive_errors: u32,
}

/// Prevents infinite tool-call loops and cascading tool error storms.
/// State is strictly isolated per `run_id` so concurrent users/sessions never trip each other.
#[derive(Debug)]
pub struct CircuitBreaker {
    max_identical_calls: u32,
    max_consecutive_errors: u32,
    states: Mutex<HashMap<String, BreakerState>>,
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        Self::new(3, 5)
    }
}

impl CircuitBreaker {
    pub fn new(max_identical_calls: u32, max_consecutive_errors: u32) -> Self {
        Self {
            max_identical_calls: max_identical_calls.max(1),
            max_consecutive_errors: max_consecutive_errors.max(1),
            states: Mutex::new(HashMap::new()),
        }
    }

    /// Checks whether invoking `(tool_name, args)` trips the repeated-call circuit breaker
    /// within the default (unscoped) bucket. Prefer `check_call_for_run` in multi-run runtimes.
    pub fn check_call(&self, tool_name: &str, args: &serde_json::Value) -> Result<(), RagoError> {
        self.check_call_for_run(DEFAULT_RUN_KEY, tool_name, args)
    }

    /// Checks whether invoking `(tool_name, args)` trips the repeated-call circuit breaker
    /// strictly inside `run_id`.
    pub fn check_call_for_run(
        &self,
        run_id: &str,
        tool_name: &str,
        args: &serde_json::Value,
    ) -> Result<(), RagoError> {
        let h = hash_tool_call(tool_name, args);
        let mut map = self
            .states
            .lock()
            .map_err(|_| RagoError::Internal("circuit breaker lock poisoned".to_string()))?;

        if map.len() >= MAX_TRACKED_RUNS && !map.contains_key(run_id) {
            map.clear();
        }
        let guard = map.entry(run_id.to_string()).or_default();

        if guard.last_call_hash == Some(h) {
            guard.identical_streak += 1;
        } else {
            guard.last_call_hash = Some(h);
            guard.identical_streak = 1;
        }

        if guard.identical_streak > self.max_identical_calls {
            return Err(RagoError::BudgetExceeded(format!(
                "circuit breaker tripped: identical tool call '{tool_name}' repeated {} times",
                guard.identical_streak
            )));
        }
        Ok(())
    }

    /// Records the execution outcome of a tool call in the default bucket.
    pub fn record_outcome(&self, is_error: bool) -> Result<(), RagoError> {
        self.record_outcome_for_run(DEFAULT_RUN_KEY, is_error)
    }

    /// Records the execution outcome of a tool call strictly inside `run_id`.
    pub fn record_outcome_for_run(&self, run_id: &str, is_error: bool) -> Result<(), RagoError> {
        let mut map = self
            .states
            .lock()
            .map_err(|_| RagoError::Internal("circuit breaker lock poisoned".to_string()))?;
        if map.len() >= MAX_TRACKED_RUNS && !map.contains_key(run_id) {
            map.clear();
        }
        let guard = map.entry(run_id.to_string()).or_default();
        if is_error {
            guard.consecutive_errors += 1;
            if guard.consecutive_errors >= self.max_consecutive_errors {
                return Err(RagoError::BudgetExceeded(format!(
                    "circuit breaker tripped: {} consecutive tool failures",
                    guard.consecutive_errors
                )));
            }
        } else {
            guard.consecutive_errors = 0;
        }
        Ok(())
    }

    /// Releases per-run state once a run completes, pauses, or fails.
    pub fn clear_run(&self, run_id: &str) {
        if let Ok(mut map) = self.states.lock() {
            map.remove(run_id);
        }
    }
}

fn hash_tool_call(tool_name: &str, args: &serde_json::Value) -> u64 {
    let mut hasher = AHasher::default();
    hasher.write(tool_name.as_bytes());
    hasher.write_u8(0xff);
    let canonical = serde_json::to_string(args).unwrap_or_default();
    hasher.write(canonical.as_bytes());
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn trips_on_repeated_identical_tool_calls_and_resets_on_change() {
        let cb = CircuitBreaker::new(2, 5);
        cb.check_call("read_file", &json!({"path": "a.rs"}))
            .unwrap();
        cb.check_call("read_file", &json!({"path": "a.rs"}))
            .unwrap();
        assert!(
            cb.check_call("read_file", &json!({"path": "a.rs"}))
                .is_err()
        );

        // Different call resets identical streak.
        cb.check_call("read_file", &json!({"path": "b.rs"}))
            .unwrap();
    }

    #[test]
    fn trips_on_consecutive_tool_errors_and_resets_on_success() {
        let cb = CircuitBreaker::new(5, 3);
        cb.record_outcome(true).unwrap();
        cb.record_outcome(true).unwrap();
        cb.record_outcome(false).unwrap(); // resets streak
        cb.record_outcome(true).unwrap();
        cb.record_outcome(true).unwrap();
        assert!(cb.record_outcome(true).is_err());
    }
}
