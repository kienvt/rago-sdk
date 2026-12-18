use std::collections::BTreeSet;

use rago::ToolCapability;
use serde::{Deserialize, Serialize};

/// Axis 1 — High-level Coding Agent Workflow Mode (cycled live via `Shift+Tab`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkflowMode {
    /// Read-only architecture & planning mode: produces plans without modifying files.
    Plan,
    /// Full coding & tool execution mode.
    #[default]
    Build,
    /// Code & security review mode (read-only audit of diffs/codebase).
    Review,
    /// Q&A / explanation mode (read-only, no workspace mutations).
    Ask,
}

impl WorkflowMode {
    pub fn cycle(self) -> Self {
        match self {
            Self::Build => Self::Plan,
            Self::Plan => Self::Review,
            Self::Review => Self::Ask,
            Self::Ask => Self::Build,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "plan" => Some(Self::Plan),
            "build" | "code" | "default" => Some(Self::Build),
            "review" | "audit" => Some(Self::Review),
            "ask" | "qa" => Some(Self::Ask),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Plan => "PLAN",
            Self::Build => "BUILD",
            Self::Review => "REVIEW",
            Self::Ask => "ASK",
        }
    }

    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Plan | Self::Review | Self::Ask)
    }

    pub fn system_hint(self) -> &'static str {
        match self {
            Self::Plan => {
                "Mode=PLAN (read-only): analyze the codebase and produce a concrete step-by-step plan without modifying files."
            }
            Self::Build => {
                "Mode=BUILD: implement changes cleanly, run verification tests, and report concise results."
            }
            Self::Review => {
                "Mode=REVIEW (read-only): audit diffs/code for bugs, security risks, edge cases, and regressions."
            }
            Self::Ask => {
                "Mode=ASK (read-only): answer questions accurately with file references without altering workspace files."
            }
        }
    }
}

/// Axis 2 — Tool Approval Policy (separated cleanly from Sandbox Mode, modeled after Codex CLI & Claude Code).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalPolicy {
    /// Prompt human operator via HITL modal whenever a rule evaluates to `Ask`.
    #[default]
    OnRequest,
    /// Automatically approve workspace `WriteFs` edits while still prompting for shell/network/external actions.
    AutoEdit,
    /// Non-interactive deny: automatically deny any `Ask` action without opening a modal.
    DontAsk,
    /// Never prompt (for isolated containers / automated CI pipelines only).
    Never,
}

impl ApprovalPolicy {
    pub fn cycle(self) -> Self {
        match self {
            Self::OnRequest => Self::AutoEdit,
            Self::AutoEdit => Self::DontAsk,
            Self::DontAsk => Self::Never,
            Self::Never => Self::OnRequest,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "on-request" | "on_request" | "default" | "ask" => Some(Self::OnRequest),
            "auto-edit" | "auto_edit" | "accept-edits" => Some(Self::AutoEdit),
            "dont-ask" | "dont_ask" | "deny-ask" => Some(Self::DontAsk),
            "never" | "yolo" => Some(Self::Never),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OnRequest => "on-request",
            Self::AutoEdit => "auto-edit",
            Self::DontAsk => "dont-ask",
            Self::Never => "never",
        }
    }
}

/// Axis 3 — OS Sandbox & Capability Boundary Mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    /// Strictly read-only workspace inspection.
    ReadOnly,
    /// Permits reading/writing inside workspace jail and bounded shell execution.
    #[default]
    WorkspaceWrite,
    /// Full capability set (intended strictly for isolated Docker/VM containers).
    FullAccess,
}

impl SandboxMode {
    pub fn cycle(self) -> Self {
        match self {
            Self::ReadOnly => Self::WorkspaceWrite,
            Self::WorkspaceWrite => Self::FullAccess,
            Self::FullAccess => Self::ReadOnly,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read-only" | "readonly" | "ro" => Some(Self::ReadOnly),
            "workspace-write" | "workspace_write" | "rw" => Some(Self::WorkspaceWrite),
            "full-access" | "full_access" | "danger-full-access" => Some(Self::FullAccess),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::FullAccess => "full-access",
        }
    }
}

/// Axis 4 — Model Reasoning Effort Level (`/effort`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReasoningEffort {
    Low,
    #[default]
    Medium,
    High,
    Max,
}

impl ReasoningEffort {
    pub fn cycle(self) -> Self {
        match self {
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::Max,
            Self::Max => Self::Low,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" | "med" => Some(Self::Medium),
            "high" => Some(Self::High),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    pub fn recommended_max_output_tokens(self) -> u32 {
        match self {
            Self::Low => 1_024,
            Self::Medium => 4_096,
            Self::High => 8_192,
            Self::Max => 16_384,
        }
    }
}

/// Axis 5 — Assistant Response Output Style (`/output-style`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputStyle {
    /// Minimal tokens, bullet points, direct code edits.
    Concise,
    #[default]
    Standard,
    /// Detailed architectural explanations alongside code changes.
    Explanatory,
    /// Emits unified patches / code blocks only.
    PatchOnly,
}

impl OutputStyle {
    pub fn cycle(self) -> Self {
        match self {
            Self::Concise => Self::Standard,
            Self::Standard => Self::Explanatory,
            Self::Explanatory => Self::PatchOnly,
            Self::PatchOnly => Self::Concise,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "concise" | "short" | "lean" => Some(Self::Concise),
            "standard" | "default" => Some(Self::Standard),
            "explanatory" | "detailed" => Some(Self::Explanatory),
            "patch-only" | "patch_only" | "patch" => Some(Self::PatchOnly),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Concise => "concise",
            Self::Standard => "standard",
            Self::Explanatory => "explanatory",
            Self::PatchOnly => "patch-only",
        }
    }
}

/// Axis 6 — Prompt Composer Keymap Mode (`/vim` / `/keymap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EditorKeymap {
    #[default]
    Emacs,
    Vim,
}

impl EditorKeymap {
    pub fn toggle(self) -> Self {
        match self {
            Self::Emacs => Self::Vim,
            Self::Vim => Self::Emacs,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Emacs => "EMACS",
            Self::Vim => "VIM",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VimMode {
    #[default]
    Insert,
    Normal,
}

impl VimMode {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Insert => "VIM:INS",
            Self::Normal => "VIM:NOR",
        }
    }
}

/// Derived runtime enforcement computed from the independent Workflow, Approval, and Sandbox axes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveRuntimePolicy {
    pub allowed_capabilities: BTreeSet<ToolCapability>,
    pub is_read_only: bool,
    pub auto_deny_prompts: bool,
    pub auto_approve_workspace_writes: bool,
}

impl EffectiveRuntimePolicy {
    /// Fail-closed intersection: if EITHER `workflow.is_read_only()` OR `sandbox == SandboxMode::ReadOnly`,
    /// capabilities are strictly restricted to `{ToolCapability::ReadFs}`!
    pub fn compute(
        workflow: WorkflowMode,
        approval: ApprovalPolicy,
        sandbox: SandboxMode,
        network_access: bool,
    ) -> Self {
        let is_read_only = workflow.is_read_only() || sandbox == SandboxMode::ReadOnly;
        let mut caps = BTreeSet::new();
        caps.insert(ToolCapability::ReadFs);

        if !is_read_only {
            match sandbox {
                SandboxMode::ReadOnly => {}
                SandboxMode::WorkspaceWrite => {
                    caps.insert(ToolCapability::WriteFs);
                    caps.insert(ToolCapability::ExecShell);
                    if network_access {
                        caps.insert(ToolCapability::Network);
                    }
                }
                SandboxMode::FullAccess => {
                    caps.insert(ToolCapability::WriteFs);
                    caps.insert(ToolCapability::ExecShell);
                    caps.insert(ToolCapability::Network);
                    caps.insert(ToolCapability::ExternalWrite);
                }
            }
        }

        Self {
            allowed_capabilities: caps,
            is_read_only,
            auto_deny_prompts: approval == ApprovalPolicy::DontAsk,
            auto_approve_workspace_writes: !is_read_only
                && matches!(approval, ApprovalPolicy::AutoEdit | ApprovalPolicy::Never),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_workflow_or_sandbox_always_enforces_read_fs_only_fail_closed() {
        let plan_policy = EffectiveRuntimePolicy::compute(
            WorkflowMode::Plan,
            ApprovalPolicy::Never,
            SandboxMode::FullAccess,
            true,
        );
        assert!(plan_policy.is_read_only);
        assert_eq!(
            plan_policy.allowed_capabilities,
            BTreeSet::from([ToolCapability::ReadFs])
        );
        assert!(!plan_policy.auto_approve_workspace_writes);

        let ws_no_net = EffectiveRuntimePolicy::compute(
            WorkflowMode::Build,
            ApprovalPolicy::AutoEdit,
            SandboxMode::WorkspaceWrite,
            false,
        );
        assert!(!ws_no_net.is_read_only);
        assert!(ws_no_net.auto_approve_workspace_writes);
        assert!(
            ws_no_net
                .allowed_capabilities
                .contains(&ToolCapability::WriteFs)
        );
        assert!(
            !ws_no_net
                .allowed_capabilities
                .contains(&ToolCapability::Network)
        );
    }
}
