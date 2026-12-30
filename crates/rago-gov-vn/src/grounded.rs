use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{
    AgentSpec, ComplianceDirective, ComplianceHook, ComplianceIncident, RagoError, RunContext,
    RunOutput,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Standardized Vietnamese refusal emitted when Strict Grounded Citation Mode finds no valid
/// internal evidence supporting the answer.
pub const DEFAULT_STRICT_GROUNDED_REFUSAL_VI: &str = "Xin lỗi, hệ thống không tìm thấy căn cứ hợp lệ trong các văn bản/tài liệu nội bộ còn hiệu lực để trả lời câu hỏi này. Vui lòng bổ sung nguồn tài liệu chính thức hoặc kiểm tra lại phạm vi tra cứu.";

/// Dual-toggle configuration for Strict Grounded Citation Mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrictGroundedConfig {
    /// Runtime toggle: when `false`, behaves as `NoOp` unless `AgentSpec::strict_grounded == true`.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Minimum number of matching internal document citations required in the answer.
    #[serde(default = "default_min_citations")]
    pub min_citations: usize,
    /// Standardized refusal message returned when grounding verification fails (fail-closed).
    #[serde(default = "default_refusal")]
    pub refusal_message_vi: String,
}

fn default_true() -> bool {
    true
}

fn default_min_citations() -> usize {
    1
}

fn default_refusal() -> String {
    DEFAULT_STRICT_GROUNDED_REFUSAL_VI.to_string()
}

impl Default for StrictGroundedConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_citations: default_min_citations(),
            refusal_message_vi: default_refusal(),
        }
    }
}

/// `ComplianceHook` enforcing **Strict Grounded Citation Mode** (fail-closed):
/// verifies that the run retrieved internal citations (`ctx.metadata["rago.retrieved_citations"]`)
/// AND that `output.text` explicitly cites valid `doc_number`, `doc_id`, `chunk_id`, or `Điều ...`
/// anchors matching the retrieved evidence.
#[derive(Debug, Clone)]
pub struct StrictGroundedGuard {
    config: StrictGroundedConfig,
}

impl StrictGroundedGuard {
    pub fn new(config: StrictGroundedConfig) -> Self {
        Self { config }
    }

    fn count_matching_citations(&self, ctx: &RunContext, response_text: &str) -> Vec<String> {
        let Some(Value::Array(items)) = ctx.metadata.get("rago.retrieved_citations") else {
            return Vec::new();
        };

        let mut matched = Vec::new();
        for item in items {
            let doc_number = item.get("doc_number").and_then(Value::as_str);
            let doc_id = item.get("doc_id").and_then(Value::as_str);
            // #80: Accept `source_id` emitted by `KnowledgeRetriever` / `Agent` alongside `doc_id`.
            let source_id = item.get("source_id").and_then(Value::as_str);
            let chunk_id = item.get("chunk_id").and_then(Value::as_str);
            let article = item.get("article").and_then(Value::as_str);

            let doc_match = doc_number
                .is_some_and(|dn| !dn.is_empty() && response_text.contains(dn))
                || doc_id.is_some_and(|id| !id.is_empty() && response_text.contains(id))
                || source_id.is_some_and(|sid| !sid.is_empty() && response_text.contains(sid))
                || chunk_id.is_some_and(|cid| !cid.is_empty() && response_text.contains(cid));

            if doc_match {
                let label = match (doc_number.or(doc_id).or(source_id).or(chunk_id), article) {
                    (Some(d), Some(a)) if response_text.contains(a) => format!("{d} ({a})"),
                    (Some(d), _) => d.to_string(),
                    _ => continue,
                };
                if !matched.contains(&label) {
                    matched.push(label);
                }
            }
        }
        matched
    }
}

#[async_trait]
impl ComplianceHook for StrictGroundedGuard {
    async fn on_run_start(
        &self,
        _ctx: &RunContext,
        spec: &AgentSpec,
    ) -> Result<ComplianceDirective, RagoError> {
        let mut directive = ComplianceDirective::default();
        if self.config.enabled || spec.strict_grounded {
            directive.metadata.insert(
                "rago.gov_vn.strict_grounded_active".to_string(),
                "true".to_string(),
            );
        }
        Ok(directive)
    }

    async fn on_egress_finalize(
        &self,
        ctx: &RunContext,
        mut output: RunOutput,
    ) -> Result<RunOutput, RagoError> {
        let active = self.config.enabled
            || ctx
                .metadata
                .get("rago.gov_vn.strict_grounded_active")
                .and_then(Value::as_str)
                == Some("true");
        if !active {
            return Ok(output);
        }

        let matched = self.count_matching_citations(ctx, &output.text);
        if matched.len() < self.config.min_citations.max(1) {
            output.text = self.config.refusal_message_vi.clone();
            output
                .metadata
                .insert("rago.gov_vn.grounded_refusal".to_string(), json!(true));
            output
                .metadata
                .insert("rago.gov_vn.verified_citations".to_string(), json!([]));
        } else {
            output
                .metadata
                .insert("rago.gov_vn.grounded_refusal".to_string(), json!(false));
            output
                .metadata
                .insert("rago.gov_vn.verified_citations".to_string(), json!(matched));
        }

        Ok(output)
    }

    async fn on_incident(&self, _incident: &ComplianceIncident) -> Result<(), RagoError> {
        Ok(())
    }
}

/// Composes multiple `ComplianceHook`s (e.g., `AiLawComplianceHook` + `StrictGroundedGuard`)
/// in order, merging `ComplianceDirective` with strictest flags (`||` / `max`).
#[derive(Clone, Default)]
pub struct CompositeComplianceHook {
    hooks: Vec<Arc<dyn ComplianceHook>>,
}

impl CompositeComplianceHook {
    pub fn new(hooks: Vec<Arc<dyn ComplianceHook>>) -> Self {
        Self { hooks }
    }
}

#[async_trait]
impl ComplianceHook for CompositeComplianceHook {
    async fn on_run_start(
        &self,
        ctx: &RunContext,
        spec: &AgentSpec,
    ) -> Result<ComplianceDirective, RagoError> {
        let mut combined = ComplianceDirective::default();
        for hook in &self.hooks {
            let d = hook.on_run_start(ctx, spec).await?;
            combined.force_hitl |= d.force_hitl;
            combined.require_watermark |= d.require_watermark;
            if let Some(level) = d.elevated_classification {
                combined.elevated_classification = Some(match combined.elevated_classification {
                    Some(prev) => prev.max(level),
                    None => level,
                });
            }
            combined.metadata.extend(d.metadata);
        }
        Ok(combined)
    }

    async fn on_egress_finalize(
        &self,
        ctx: &RunContext,
        mut output: RunOutput,
    ) -> Result<RunOutput, RagoError> {
        for hook in &self.hooks {
            output = hook.on_egress_finalize(ctx, output).await?;
        }
        Ok(output)
    }

    async fn on_incident(&self, incident: &ComplianceIncident) -> Result<(), RagoError> {
        for hook in &self.hooks {
            hook.on_incident(incident).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rago_core::TokenUsage;

    use super::*;

    #[tokio::test]
    async fn strict_grounded_guard_refuses_ungrounded_answers_and_accepts_valid_citations() {
        let guard = StrictGroundedGuard::new(StrictGroundedConfig::default());

        // 1. No retrieved citations -> fail-closed Vietnamese refusal!
        let empty_ctx = RunContext::new();
        let refused = guard
            .on_egress_finalize(
                &empty_ctx,
                RunOutput {
                    run_id: empty_ctx.run_id.clone(),
                    text: "Tôi đoán mức phạt là 50 triệu đồng.".to_string(),
                    usage: TokenUsage::default(),
                    turns: 1,
                    messages: vec![],
                    metadata: BTreeMap::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(refused.text, DEFAULT_STRICT_GROUNDED_REFUSAL_VI);
        assert_eq!(
            refused.metadata.get("rago.gov_vn.grounded_refusal"),
            Some(&json!(true))
        );

        // 2. Retrieved citation present AND properly cited -> passes with verified citation list!
        let mut grounded_ctx = RunContext::new();
        grounded_ctx.metadata.insert(
            "rago.retrieved_citations".to_string(),
            json!([{
                "chunk_id": "c-1",
                "doc_id": "luat-ai",
                "doc_number": "134/2025/QH15",
                "article": "Điều 18"
            }]),
        );
        let ok = guard
            .on_egress_finalize(
                &grounded_ctx,
                RunOutput {
                    run_id: grounded_ctx.run_id.clone(),
                    text: "Căn cứ Điều 18 Luật 134/2025/QH15, hệ thống AI rủi ro cao phải có giám sát con người.".to_string(),
                    usage: TokenUsage::default(),
                    turns: 1,
                    messages: vec![],
                    metadata: BTreeMap::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            ok.metadata.get("rago.gov_vn.grounded_refusal"),
            Some(&json!(false))
        );
        assert_eq!(
            ok.metadata.get("rago.gov_vn.verified_citations"),
            Some(&json!(["134/2025/QH15 (Điều 18)"]))
        );

        // 3. #80: Citation emitted by KnowledgeRetriever using `source_id` ONLY must also match!
        let mut src_ctx = RunContext::new();
        src_ctx.metadata.insert(
            "rago.retrieved_citations".to_string(),
            json!([{ "source_id": "ND-80/2025", "title": "Nghị định 80" }]),
        );
        let ok_src = guard
            .on_egress_finalize(
                &src_ctx,
                RunOutput {
                    run_id: src_ctx.run_id.clone(),
                    text: "Theo văn bản ND-80/2025, yêu cầu đã hợp lệ.".to_string(),
                    usage: TokenUsage::default(),
                    turns: 1,
                    messages: vec![],
                    metadata: BTreeMap::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            ok_src.metadata.get("rago.gov_vn.grounded_refusal"),
            Some(&json!(false))
        );
        assert_eq!(
            ok_src.metadata.get("rago.gov_vn.verified_citations"),
            Some(&json!(["ND-80/2025"]))
        );
    }
}
