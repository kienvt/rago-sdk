use std::collections::BTreeSet;

use rago_core::{RagoError, RunContext, RunInput, ToolCapability};
use rago_security::BudgetTracker;
use serde_json::json;
use uuid::Uuid;

pub const NESTING_DEPTH_KEY: &str = "rago.team.nesting_depth";
pub const DEFAULT_MAX_NESTING_DEPTH: u32 = 4;

/// Controls whether a sub-agent/member receives an isolated task brief or the shared conversation history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContextMode {
    /// Sub-agent sees only its assigned task brief (prevents context bloat and cross-agent leakage).
    #[default]
    Isolated,
    /// Sub-agent inherits parent conversation history along with the task brief.
    Shared,
}

/// Derives a child `RunContext` strictly enforcing Rago's Multi-Agent security invariants:
/// - **Least-Privilege:** `child.allowed_capabilities = parent ∩ team_caps ∩ member_caps`
/// - **Budget Inheritance:** injects parent's live remaining `max_turns` / `max_tokens` / `max_cost_usd`
/// - **Monotonic Taint & High-Water Mark:** preserves `parent.taint` and `parent.data_classification`
/// - **Nesting Depth Guard:** prevents infinite recursive Nested Team delegation
pub fn derive_child_context(
    parent_ctx: &RunContext,
    team_allowed_caps: Option<&BTreeSet<ToolCapability>>,
    member_caps: &[ToolCapability],
    parent_budget: &BudgetTracker,
    max_nesting_depth: u32,
) -> Result<RunContext, RagoError> {
    derive_child_context_with_options(
        parent_ctx,
        team_allowed_caps,
        member_caps,
        parent_budget,
        max_nesting_depth,
        ContextMode::Shared,
        1,
    )
}

/// Extended child context derivation supporting:
/// - True `ContextMode::Isolated` session isolation (distinct child `session_id` so Storage never
///   loads or pollutes parent conversation history — #35)
/// - Parallel budget partitioning across `parallel_fanout` concurrent children so parallel runs
///   cannot collectively exceed parent's remaining budget (#34).
pub fn derive_child_context_with_options(
    parent_ctx: &RunContext,
    team_allowed_caps: Option<&BTreeSet<ToolCapability>>,
    member_caps: &[ToolCapability],
    parent_budget: &BudgetTracker,
    max_nesting_depth: u32,
    context_mode: ContextMode,
    parallel_fanout: usize,
) -> Result<RunContext, RagoError> {
    let current_depth = parent_ctx
        .metadata
        .get(NESTING_DEPTH_KEY)
        .and_then(|v| v.as_u64())
        .and_then(|d| u32::try_from(d).ok())
        .unwrap_or(0);

    let next_depth = current_depth.saturating_add(1);
    if next_depth > max_nesting_depth {
        return Err(RagoError::BudgetExceeded(format!(
            "nested team depth {next_depth} exceeds max_nesting_depth ({max_nesting_depth})"
        )));
    }

    let member_set: BTreeSet<ToolCapability> = member_caps.iter().copied().collect();
    let effective_caps = match (&parent_ctx.allowed_capabilities, team_allowed_caps) {
        (Some(p), Some(t)) => p
            .intersection(t)
            .copied()
            .collect::<BTreeSet<_>>()
            .intersection(&member_set)
            .copied()
            .collect(),
        (Some(p), None) => p.intersection(&member_set).copied().collect(),
        (None, Some(t)) => t.intersection(&member_set).copied().collect(),
        (None, None) => member_set,
    };

    let snap = parent_budget.snapshot();
    if snap.remaining_turns() == 0 {
        return Err(RagoError::BudgetExceeded(
            "parent team has 0 remaining turns for child delegation".to_string(),
        ));
    }

    let fanout = parallel_fanout.max(1);
    let share_turns = if fanout > 1 {
        (snap.remaining_turns() / u32::try_from(fanout).unwrap_or(u32::MAX)).max(1)
    } else {
        snap.remaining_turns()
    };

    let mut child = parent_ctx.clone();
    child.run_id = Uuid::new_v4().to_string();
    if context_mode == ContextMode::Isolated {
        // #35: Distinct child session_id ensures Storage never loads/writes parent session history.
        child.session_id = format!("{}::iso::{}", parent_ctx.session_id, child.run_id);
    }
    child.allowed_capabilities = Some(effective_caps);
    child.cancel = parent_ctx.cancel.child_token();
    child
        .metadata
        .insert(NESTING_DEPTH_KEY.to_string(), json!(next_depth));
    child
        .metadata
        .insert("rago.budget.max_turns".to_string(), json!(share_turns));
    if snap.max_tokens > 0 {
        if snap.remaining_tokens() == 0 {
            return Err(RagoError::BudgetExceeded(
                "parent team has 0 remaining tokens for child delegation".to_string(),
            ));
        }
        let share_tokens = if fanout > 1 {
            (snap.remaining_tokens() / u64::try_from(fanout).unwrap_or(u64::MAX)).max(1)
        } else {
            snap.remaining_tokens()
        };
        child
            .metadata
            .insert("rago.budget.max_tokens".to_string(), json!(share_tokens));
    }
    if snap.max_cost_usd > 0.0 {
        let share_cost = if fanout > 1 {
            snap.remaining_cost_usd() / (fanout as f64)
        } else {
            snap.remaining_cost_usd()
        };
        child
            .metadata
            .insert("rago.budget.max_cost_usd".to_string(), json!(share_cost));
    }

    Ok(child)
}

/// Builds a child `RunInput` according to `ContextMode::Isolated` vs `ContextMode::Shared`.
pub fn build_child_input(mode: ContextMode, parent_input: &RunInput, brief: String) -> RunInput {
    match mode {
        ContextMode::Isolated => RunInput::new(brief),
        ContextMode::Shared => RunInput::new(brief)
            .with_history(parent_input.history.clone())
            .with_client_history(parent_input.client_history),
    }
}

#[cfg(test)]
mod tests {
    use rago_core::{BudgetSpec, DataClassification, TaintLevel, TokenUsage};

    use super::*;

    #[test]
    fn child_context_computes_capability_intersection_and_bounds_budget() {
        let mut parent = RunContext::new();
        parent.allowed_capabilities = Some(BTreeSet::from([
            ToolCapability::ReadFs,
            ToolCapability::Network,
        ]));
        parent.elevate_taint(TaintLevel::Untrusted);
        parent.elevate_data_classification(DataClassification::Level4Secret);

        let budget = BudgetTracker::from_spec(&BudgetSpec {
            max_turns: 5,
            max_tokens: 1000,
            max_cost_usd: 1.0,
            max_parallel_tools: 4,
            ..Default::default()
        });
        budget.record_turn().unwrap();
        budget
            .record_usage(
                TokenUsage {
                    prompt_tokens: 100,
                    completion_tokens: 100,
                    total_tokens: 200,
                },
                0.25,
            )
            .unwrap();

        let child = derive_child_context(
            &parent,
            None,
            &[ToolCapability::ReadFs, ToolCapability::WriteFs],
            &budget,
            4,
        )
        .unwrap();

        // Intersection: {ReadFs, Network} ∩ {ReadFs, WriteFs} == {ReadFs} ONLY!
        assert_eq!(
            child.allowed_capabilities,
            Some(BTreeSet::from([ToolCapability::ReadFs]))
        );
        assert_eq!(child.taint, TaintLevel::Untrusted);
        assert_eq!(child.data_classification, DataClassification::Level4Secret);
        assert_eq!(child.metadata["rago.budget.max_turns"], json!(4));
        assert_eq!(child.metadata["rago.budget.max_tokens"], json!(800));
    }

    #[test]
    fn rejects_nesting_beyond_max_depth() {
        let mut ctx = RunContext::new();
        ctx.metadata.insert(NESTING_DEPTH_KEY.to_string(), json!(4));
        let budget = BudgetTracker::from_spec(&BudgetSpec::default());
        let err = derive_child_context(&ctx, None, &[], &budget, 4).unwrap_err();
        assert!(matches!(err, RagoError::BudgetExceeded(_)));
    }
}
