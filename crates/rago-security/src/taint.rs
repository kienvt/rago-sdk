use rago_core::{TaintLevel, ToolCapability};

use crate::policy::PolicyDecision;

/// Returns true if a capability carries exfiltration or mutation risk when context is tainted.
pub fn is_taint_sensitive(cap: ToolCapability) -> bool {
    matches!(
        cap,
        ToolCapability::WriteFs
            | ToolCapability::ExecShell
            | ToolCapability::Network
            | ToolCapability::ExternalWrite
    )
}

/// Applies Rago's immutable Taint Escalation invariant:
/// When `taint >= TaintLevel::Untrusted`, any `Allow` decision for `WriteFs`, `ExecShell`,
/// `Network`, or `ExternalWrite` automatically escalates to `Ask`.
/// `Deny` is NEVER downgraded.
pub fn apply_taint_escalation(
    decision: PolicyDecision,
    taint: TaintLevel,
    capabilities: &[ToolCapability],
) -> (PolicyDecision, bool) {
    if decision == PolicyDecision::Allow
        && taint >= TaintLevel::Untrusted
        && capabilities.iter().copied().any(is_taint_sensitive)
    {
        return (PolicyDecision::Ask, true);
    }
    (decision, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_taint_escalates_allow_to_ask_for_sensitive_capabilities() {
        for cap in [
            ToolCapability::WriteFs,
            ToolCapability::ExecShell,
            ToolCapability::Network,
            ToolCapability::ExternalWrite,
        ] {
            let (dec, escalated) =
                apply_taint_escalation(PolicyDecision::Allow, TaintLevel::Untrusted, &[cap]);
            assert_eq!(dec, PolicyDecision::Ask);
            assert!(escalated);
        }
    }

    #[test]
    fn untrusted_taint_does_not_escalate_read_fs_or_downgrade_deny() {
        let (dec, escalated) = apply_taint_escalation(
            PolicyDecision::Allow,
            TaintLevel::Untrusted,
            &[ToolCapability::ReadFs],
        );
        assert_eq!(dec, PolicyDecision::Allow);
        assert!(!escalated);

        let (dec_deny, esc_deny) = apply_taint_escalation(
            PolicyDecision::Deny,
            TaintLevel::Untrusted,
            &[ToolCapability::WriteFs],
        );
        assert_eq!(dec_deny, PolicyDecision::Deny);
        assert!(!esc_deny);
    }

    #[test]
    fn trusted_and_external_taint_keep_allow_unchanged() {
        for taint in [TaintLevel::Trusted, TaintLevel::External] {
            let (dec, escalated) =
                apply_taint_escalation(PolicyDecision::Allow, taint, &[ToolCapability::WriteFs]);
            assert_eq!(dec, PolicyDecision::Allow);
            assert!(!escalated);
        }
    }
}
