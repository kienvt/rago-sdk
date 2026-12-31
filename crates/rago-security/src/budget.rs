use std::sync::{Arc, Mutex};

use rago_core::{BudgetSpec, RagoError, TokenUsage};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetSnapshot {
    pub turns_used: u32,
    pub max_turns: u32,
    pub tokens_used: u64,
    pub max_tokens: u64,
    pub cost_usd_used: f64,
    pub max_cost_usd: f64,
    #[serde(default)]
    pub tool_calls_used: u32,
    #[serde(default)]
    pub max_tool_calls: Option<u32>,
}

impl BudgetSnapshot {
    /// `None` means there is no limit.
    pub fn remaining_tool_calls(&self) -> Option<u32> {
        self.max_tool_calls
            .map(|max| max.saturating_sub(self.tool_calls_used))
    }

    pub fn remaining_turns(&self) -> u32 {
        self.max_turns.saturating_sub(self.turns_used)
    }

    pub fn remaining_tokens(&self) -> u64 {
        self.max_tokens.saturating_sub(self.tokens_used)
    }

    pub fn remaining_cost_usd(&self) -> f64 {
        (self.max_cost_usd - self.cost_usd_used).max(0.0)
    }
}

/// Thread-safe hierarchical budget tracker enforcing hard ceilings on turns, tokens, and cost USD.
/// Supports **Budget Inheritance** for Multi-Agent sub-agents and Nested Teams:
/// child budgets are bounded by `min(child, parent.remaining)` and every child charge atomically
/// propagates up the parent chain.
#[derive(Debug, Clone)]
pub struct BudgetTracker {
    state: Arc<Mutex<BudgetSnapshot>>,
    parent: Option<Box<BudgetTracker>>,
}

impl BudgetTracker {
    pub fn from_spec(spec: &BudgetSpec) -> Self {
        Self {
            state: Arc::new(Mutex::new(BudgetSnapshot {
                turns_used: 0,
                max_turns: spec.max_turns,
                tokens_used: 0,
                max_tokens: spec.max_tokens,
                cost_usd_used: 0.0,
                max_cost_usd: spec.max_cost_usd,
                tool_calls_used: 0,
                max_tool_calls: spec.max_tool_calls,
            })),
            parent: None,
        }
    }

    pub fn from_snapshot(snapshot: BudgetSnapshot) -> Self {
        Self {
            state: Arc::new(Mutex::new(snapshot)),
            parent: None,
        }
    }

    /// Derives a bounded child `BudgetTracker` whose ceiling NEVER exceeds `parent.remaining`.
    /// Any turns/tokens/cost spent by the child are charged to BOTH child and parent chain.
    pub fn derive_child(&self, child_spec: &BudgetSpec) -> Self {
        let parent_snap = self.snapshot();
        let bounded_turns = child_spec.max_turns.min(parent_snap.remaining_turns());
        let bounded_tokens = if parent_snap.max_tokens == 0 {
            child_spec.max_tokens
        } else if child_spec.max_tokens == 0 {
            parent_snap.remaining_tokens()
        } else {
            child_spec.max_tokens.min(parent_snap.remaining_tokens())
        };
        let bounded_cost = if parent_snap.max_cost_usd <= 0.0 {
            child_spec.max_cost_usd
        } else if child_spec.max_cost_usd <= 0.0 {
            parent_snap.remaining_cost_usd()
        } else {
            child_spec
                .max_cost_usd
                .min(parent_snap.remaining_cost_usd())
        };
        let bounded_tool_calls = match (
            child_spec.max_tool_calls,
            parent_snap.remaining_tool_calls(),
        ) {
            (Some(child), Some(parent)) => Some(child.min(parent)),
            (child, parent) => child.or(parent),
        };

        Self {
            state: Arc::new(Mutex::new(BudgetSnapshot {
                turns_used: 0,
                max_turns: bounded_turns,
                tokens_used: 0,
                max_tokens: bounded_tokens,
                cost_usd_used: 0.0,
                max_cost_usd: bounded_cost,
                tool_calls_used: 0,
                max_tool_calls: bounded_tool_calls,
            })),
            parent: Some(Box::new(self.clone())),
        }
    }

    pub fn snapshot(&self) -> BudgetSnapshot {
        self.state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(BudgetSnapshot {
                turns_used: 0,
                max_turns: 0,
                tokens_used: 0,
                max_tokens: 0,
                cost_usd_used: 0.0,
                max_cost_usd: 0.0,
                tool_calls_used: 0,
                max_tool_calls: Some(0),
            })
    }

    pub fn record_turn(&self) -> Result<u32, RagoError> {
        // Charge parent first so a child can NEVER outspend parent's live remaining turns.
        if let Some(parent) = &self.parent {
            parent.record_turn()?;
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| RagoError::Internal("budget tracker lock poisoned".to_string()))?;
        if guard.turns_used >= guard.max_turns {
            return Err(RagoError::BudgetExceeded(format!(
                "max_turns ({}) reached",
                guard.max_turns
            )));
        }
        guard.turns_used += 1;
        Ok(guard.turns_used)
    }

    /// Charges one tool call to this tracker and its parents. Returns `false`, charging nobody, when
    /// any of them has no call left.
    pub fn try_record_tool_call(&self) -> Result<bool, RagoError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| RagoError::Internal("budget tracker lock poisoned".to_string()))?;
        if guard.remaining_tool_calls() == Some(0) {
            return Ok(false);
        }
        if let Some(parent) = &self.parent
            && !parent.try_record_tool_call()?
        {
            return Ok(false);
        }
        guard.tool_calls_used = guard.tool_calls_used.saturating_add(1);
        Ok(true)
    }

    /// Whether this tracker and its parents still allow a tool call.
    pub fn has_tool_calls_left(&self) -> bool {
        self.snapshot().remaining_tool_calls() != Some(0)
            && self.parent.as_ref().is_none_or(|p| p.has_tool_calls_left())
    }

    pub fn record_usage(&self, usage: TokenUsage, cost_usd: f64) -> Result<(), RagoError> {
        if let Some(parent) = &self.parent {
            parent.record_usage(usage, cost_usd)?;
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| RagoError::Internal("budget tracker lock poisoned".to_string()))?;
        guard.tokens_used = guard.tokens_used.saturating_add(usage.total_tokens);
        guard.cost_usd_used += cost_usd.max(0.0);

        if guard.max_tokens > 0 && guard.tokens_used > guard.max_tokens {
            return Err(RagoError::BudgetExceeded(format!(
                "token limit {} exceeded (used {})",
                guard.max_tokens, guard.tokens_used
            )));
        }
        if guard.max_cost_usd > 0.0 && guard.cost_usd_used > guard.max_cost_usd {
            return Err(RagoError::BudgetExceeded(format!(
                "cost limit ${:.4} exceeded (used ${:.4})",
                guard.max_cost_usd, guard.cost_usd_used
            )));
        }
        Ok(())
    }

    /// Records token/cost usage without returning `BudgetExceeded` (returns `Ok(true)` if any
    /// ceiling was crossed so callers can return an already-streamed final answer while halting
    /// any further turns, #83).
    pub fn record_usage_returning_exceeded(
        &self,
        usage: TokenUsage,
        cost_usd: f64,
    ) -> Result<bool, RagoError> {
        match self.record_usage(usage, cost_usd) {
            Ok(()) => Ok(false),
            Err(RagoError::BudgetExceeded(_)) => Ok(true),
            Err(other) => Err(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_turn_token_and_cost_ceilings() {
        let tracker = BudgetTracker::from_spec(&BudgetSpec {
            max_turns: 2,
            max_tokens: 100,
            max_cost_usd: 0.50,
            max_parallel_tools: 4,
            max_tool_calls: None,
        });

        assert_eq!(tracker.record_turn().unwrap(), 1);
        assert_eq!(tracker.record_turn().unwrap(), 2);
        assert!(matches!(
            tracker.record_turn(),
            Err(RagoError::BudgetExceeded(_))
        ));

        tracker
            .record_usage(
                TokenUsage {
                    prompt_tokens: 40,
                    completion_tokens: 20,
                    total_tokens: 60,
                },
                0.20,
            )
            .unwrap();
        assert_eq!(tracker.snapshot().remaining_tokens(), 40);

        assert!(matches!(
            tracker.record_usage(
                TokenUsage {
                    prompt_tokens: 50,
                    completion_tokens: 0,
                    total_tokens: 50,
                },
                0.05,
            ),
            Err(RagoError::BudgetExceeded(_))
        ));
    }

    #[test]
    fn tool_calls_are_capped_and_a_refused_child_call_costs_the_parent_nothing() {
        let spec = |max| BudgetSpec {
            max_tool_calls: max,
            ..BudgetSpec::default()
        };
        let parent = BudgetTracker::from_spec(&spec(Some(2)));
        let child = parent.derive_child(&spec(Some(1)));
        assert!(child.try_record_tool_call().unwrap());
        assert!(!child.try_record_tool_call().unwrap());
        assert_eq!(parent.snapshot().tool_calls_used, 1);

        let unlimited_child = parent.derive_child(&spec(None));
        assert!(unlimited_child.try_record_tool_call().unwrap());
        assert!(!unlimited_child.has_tool_calls_left());
        assert!(!child.has_tool_calls_left());

        let unlimited = BudgetTracker::from_spec(&spec(None));
        assert!((0..100).all(|_| unlimited.try_record_tool_call().unwrap()));
    }

    #[test]
    fn enforces_cost_ceiling_independently() {
        let tracker = BudgetTracker::from_spec(&BudgetSpec {
            max_turns: 10,
            max_tokens: 100_000,
            max_cost_usd: 0.10,
            max_parallel_tools: 4,
            max_tool_calls: None,
        });
        assert!(matches!(
            tracker.record_usage(
                TokenUsage {
                    prompt_tokens: 10,
                    completion_tokens: 10,
                    total_tokens: 20,
                },
                0.25,
            ),
            Err(RagoError::BudgetExceeded(_))
        ));
    }

    #[test]
    fn child_budget_is_bounded_by_parent_remaining_and_charges_parent() {
        let parent = BudgetTracker::from_spec(&BudgetSpec {
            max_turns: 3,
            max_tokens: 100,
            max_cost_usd: 1.0,
            max_parallel_tools: 4,
            max_tool_calls: None,
        });
        parent.record_turn().unwrap();
        parent
            .record_usage(
                TokenUsage {
                    prompt_tokens: 20,
                    completion_tokens: 10,
                    total_tokens: 30,
                },
                0.2,
            )
            .unwrap();

        // Child asks for 10 turns & 500 tokens, MUST be capped to parent's remaining (2 turns, 70 tokens)!
        let child = parent.derive_child(&BudgetSpec {
            max_turns: 10,
            max_tokens: 500,
            max_cost_usd: 5.0,
            max_parallel_tools: 4,
            max_tool_calls: None,
        });
        let child_snap = child.snapshot();
        assert_eq!(child_snap.max_turns, 2);
        assert_eq!(child_snap.max_tokens, 70);

        // Spending in child atomically decrements parent!
        child.record_turn().unwrap();
        child
            .record_usage(
                TokenUsage {
                    prompt_tokens: 25,
                    completion_tokens: 25,
                    total_tokens: 50,
                },
                0.3,
            )
            .unwrap();
        assert_eq!(parent.snapshot().turns_used, 2);
        assert_eq!(parent.snapshot().tokens_used, 80);

        // Attempting 30 more tokens in child exceeds parent remaining (20) -> BudgetExceeded!
        assert!(matches!(
            child.record_usage(
                TokenUsage {
                    prompt_tokens: 30,
                    completion_tokens: 0,
                    total_tokens: 30,
                },
                0.1,
            ),
            Err(RagoError::BudgetExceeded(_))
        ));
    }
}
