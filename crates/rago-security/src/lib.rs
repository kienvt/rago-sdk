#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod audit;
pub mod budget;
pub mod circuit_breaker;
pub mod policy;
pub mod taint;

pub use audit::AuditSink;
pub use budget::{BudgetSnapshot, BudgetTracker};
pub use circuit_breaker::CircuitBreaker;
pub use policy::{
    ApprovalDecision, ApprovalScope, ParsedShellSegments, PolicyAction, PolicyDecision,
    PolicyEvaluation, PolicyGate, SessionApprovalCache, normalize_policy_path,
    split_shell_segments,
};
pub use taint::{apply_taint_escalation, is_taint_sensitive};

use std::sync::Arc;

use rago_core::TaintLevel;

/// Unified security governance bundle evaluated before every tool execution.
#[derive(Clone)]
pub struct SecurityGuard {
    pub policy: PolicyGate,
    pub session_cache: Arc<SessionApprovalCache>,
    pub circuit_breaker: Arc<CircuitBreaker>,
    pub audit_sink: AuditSink,
}

impl Default for SecurityGuard {
    fn default() -> Self {
        Self::new(PolicyGate::allow_all(), AuditSink::default())
    }
}

impl SecurityGuard {
    pub fn new(policy: PolicyGate, audit_sink: AuditSink) -> Self {
        Self {
            policy,
            session_cache: Arc::new(SessionApprovalCache::new()),
            circuit_breaker: Arc::new(CircuitBreaker::default()),
            audit_sink,
        }
    }

    pub fn with_circuit_breaker(mut self, breaker: CircuitBreaker) -> Self {
        self.circuit_breaker = Arc::new(breaker);
        self
    }

    /// Evaluates policy (`Deny > Ask > Allow`), session approval cache, AND taint escalation.
    pub fn evaluate_action(&self, action: &PolicyAction, taint: TaintLevel) -> PolicyEvaluation {
        let mut eval = self.policy.evaluate(action, Some(&self.session_cache));
        let (final_decision, escalated) =
            apply_taint_escalation(eval.decision, taint, &action.capabilities);
        if escalated {
            eval.decision = final_decision;
            eval.approved_by_session_cache = false;
            eval.reason = format!(
                "{} (escalated to Ask due to {:?} taint)",
                eval.reason, taint
            );
        }
        eval
    }
}

#[cfg(test)]
mod tests {
    use rago_core::ToolCapability;
    use serde_json::json;

    use super::*;

    #[test]
    fn security_guard_combines_policy_cache_and_taint_escalation() {
        let guard = SecurityGuard::new(PolicyGate::allow_all(), AuditSink::default());
        let write_action = PolicyAction::from_tool_call(
            "write_file",
            vec![ToolCapability::WriteFs],
            &json!({"path": "out.txt"}),
        );

        // Trusted context -> Allow
        assert_eq!(
            guard
                .evaluate_action(&write_action, TaintLevel::Trusted)
                .decision,
            PolicyDecision::Allow
        );

        // Untrusted context -> escalates Allow -> Ask!
        let eval = guard.evaluate_action(&write_action, TaintLevel::Untrusted);
        assert_eq!(eval.decision, PolicyDecision::Ask);
        assert!(eval.reason.contains("Untrusted"));
    }
}
