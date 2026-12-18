use std::hash::Hasher;
use std::sync::Mutex;

use ahash::AHasher;
use rago_core::RagoError;

#[derive(Debug, Default)]
struct BreakerState {
    last_call_hash: Option<u64>,
    identical_streak: u32,
    consecutive_errors: u32,
}

/// Prevents infinite tool-call loops and cascading tool error storms.
#[derive(Debug)]
pub struct CircuitBreaker {
    max_identical_calls: u32,
    max_consecutive_errors: u32,
    state: Mutex<BreakerState>,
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
            state: Mutex::new(BreakerState::default()),
        }
    }

    /// Checks whether invoking `(tool_name, args)` trips the repeated-call circuit breaker.
    pub fn check_call(&self, tool_name: &str, args: &serde_json::Value) -> Result<(), RagoError> {
        let h = hash_tool_call(tool_name, args);
        let mut guard = self
            .state
            .lock()
            .map_err(|_| RagoError::Internal("circuit breaker lock poisoned".to_string()))?;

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

    /// Records the execution outcome of a tool call to track consecutive error streaks.
    pub fn record_outcome(&self, is_error: bool) -> Result<(), RagoError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| RagoError::Internal("circuit breaker lock poisoned".to_string()))?;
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
