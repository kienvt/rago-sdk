use chrono::{DateTime, Utc};
use rago_core::{Principal, RagoError};
use serde::{Deserialize, Serialize};

/// One required approval level in a multi-level enterprise HITL chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalStage {
    pub level: u8,
    pub required_role: String,
    pub label: String,
}

/// Recorded decision for a completed stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageApproval {
    pub level: u8,
    pub approver_subject_id: String,
    pub approver_role: String,
    pub approved: bool,
    pub comment: Option<String>,
    pub decided_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalDecisionStep {
    Approve { comment: Option<String> },
    Reject { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MultiLevelHitlStatus {
    PendingStage {
        current_level: u8,
        required_role: String,
        remaining_stages: usize,
    },
    FullyApproved,
    Rejected {
        level: u8,
        reason: String,
    },
}

/// Serializable multi-level HITL approval state machine (e.g., Level 1 Manager -> Level 2 Security Officer)
/// that embeds cleanly inside `RunCheckpoint::state_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiLevelHitlChain {
    pub checkpoint_id: String,
    pub stages: Vec<ApprovalStage>,
    pub history: Vec<StageApproval>,
    pub enforce_separation_of_duties: bool,
}

impl MultiLevelHitlChain {
    pub fn new(checkpoint_id: impl Into<String>, stages: Vec<ApprovalStage>) -> Self {
        Self {
            checkpoint_id: checkpoint_id.into(),
            stages,
            history: Vec::new(),
            enforce_separation_of_duties: true,
        }
    }

    pub fn status(&self) -> MultiLevelHitlStatus {
        if let Some(rej) = self.history.iter().find(|h| !h.approved) {
            return MultiLevelHitlStatus::Rejected {
                level: rej.level,
                reason: rej
                    .comment
                    .clone()
                    .unwrap_or_else(|| "rejected by approver".to_string()),
            };
        }
        let completed = self.history.len();
        if completed >= self.stages.len() {
            MultiLevelHitlStatus::FullyApproved
        } else {
            let next = &self.stages[completed];
            MultiLevelHitlStatus::PendingStage {
                current_level: next.level,
                required_role: next.required_role.clone(),
                remaining_stages: self.stages.len() - completed,
            }
        }
    }

    /// Submits a stage decision for the currently pending level, enforcing role authorization
    /// and optional separation of duties (same approver cannot rubber-stamp two levels).
    pub fn submit_decision(
        &mut self,
        approver: &Principal,
        step: ApprovalDecisionStep,
    ) -> Result<MultiLevelHitlStatus, RagoError> {
        let current_idx = match self.status() {
            MultiLevelHitlStatus::PendingStage { .. } => self.history.len(),
            MultiLevelHitlStatus::FullyApproved => {
                return Err(RagoError::PolicyDenied(
                    "HITL chain is already fully approved".to_string(),
                ));
            }
            MultiLevelHitlStatus::Rejected { .. } => {
                return Err(RagoError::PolicyDenied(
                    "HITL chain has already been rejected".to_string(),
                ));
            }
        };

        let stage = &self.stages[current_idx];
        if !approver.roles.iter().any(|r| r == &stage.required_role) {
            return Err(RagoError::PolicyDenied(format!(
                "approver '{}' lacks required role '{}' for approval level {}",
                approver.subject_id, stage.required_role, stage.level
            )));
        }

        if self.enforce_separation_of_duties
            && self
                .history
                .iter()
                .any(|h| h.approver_subject_id == approver.subject_id)
        {
            return Err(RagoError::PolicyDenied(format!(
                "separation of duties: '{}' already approved an earlier stage",
                approver.subject_id
            )));
        }

        let (approved, comment) = match step {
            ApprovalDecisionStep::Approve { comment } => (true, comment),
            ApprovalDecisionStep::Reject { reason } => (false, Some(reason)),
        };

        self.history.push(StageApproval {
            level: stage.level,
            approver_subject_id: approver.subject_id.clone(),
            approver_role: stage.required_role.clone(),
            approved,
            comment,
            decided_at: Utc::now(),
        });

        Ok(self.status())
    }
}

#[cfg(test)]
mod tests {
    use rago_core::DataClassification;

    use super::*;

    fn principal(sub: &str, roles: &[&str]) -> Principal {
        Principal {
            subject_id: sub.to_string(),
            tenant_id: "corp".to_string(),
            roles: roles.iter().map(|s| (*s).to_string()).collect(),
            department_ids: vec![],
            clearance_level: DataClassification::Level3Confidential,
        }
    }

    #[test]
    fn multi_level_hitl_enforces_order_roles_and_separation_of_duties() {
        let mut chain = MultiLevelHitlChain::new(
            "cp-99",
            vec![
                ApprovalStage {
                    level: 1,
                    required_role: "manager".to_string(),
                    label: "Department Manager".to_string(),
                },
                ApprovalStage {
                    level: 2,
                    required_role: "security_officer".to_string(),
                    label: "CISO / Security Officer".to_string(),
                },
            ],
        );

        let dual_role_user = principal("alice", &["manager", "security_officer"]);
        let sec_officer = principal("bob", &["security_officer"]);

        // Bob cannot skip Level 1!
        assert!(
            chain
                .submit_decision(
                    &sec_officer,
                    ApprovalDecisionStep::Approve { comment: None }
                )
                .is_err()
        );

        // Alice approves Level 1.
        let s1 = chain
            .submit_decision(
                &dual_role_user,
                ApprovalDecisionStep::Approve {
                    comment: Some("L1 ok".to_string()),
                },
            )
            .unwrap();
        assert_eq!(
            s1,
            MultiLevelHitlStatus::PendingStage {
                current_level: 2,
                required_role: "security_officer".to_string(),
                remaining_stages: 1,
            }
        );

        // Alice cannot also approve Level 2 (separation of duties)!
        assert!(
            chain
                .submit_decision(
                    &dual_role_user,
                    ApprovalDecisionStep::Approve { comment: None }
                )
                .is_err()
        );

        // Bob approves Level 2 -> FullyApproved!
        let s2 = chain
            .submit_decision(
                &sec_officer,
                ApprovalDecisionStep::Approve {
                    comment: Some("L2 verified".to_string()),
                },
            )
            .unwrap();
        assert_eq!(s2, MultiLevelHitlStatus::FullyApproved);

        // Roundtrip JSON persistence for RunCheckpoint::state_json.
        let json = serde_json::to_value(&chain).unwrap();
        let restored: MultiLevelHitlChain = serde_json::from_value(json).unwrap();
        assert_eq!(restored.status(), MultiLevelHitlStatus::FullyApproved);
    }
}
