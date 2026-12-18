use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use rago_core::{
    AgentSpec, AiRiskTier, ComplianceDirective, ComplianceHook, ComplianceIncident, RagoError,
    RunContext, RunOutput,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Default Vietnamese AI disclosure footer compliant with Luật AI 134/2025/QH15.
pub const DEFAULT_AI_WATERMARK_FOOTER_VI: &str =
    "[Nội dung được tạo/hỗ trợ bởi Hệ thống Trí tuệ nhân tạo — Tuân thủ Luật AI 134/2025/QH15]";

/// Dual-toggle configuration for Luật AI 134/2025/QH15 & NĐ 142/2026/NĐ-CP compliance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiLawConfig {
    /// Runtime toggle: when `false`, behaves as `NoOpComplianceHook`.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Append human-readable Vietnamese disclosure footer when watermark is required.
    #[serde(default = "default_true")]
    pub attach_text_footer: bool,
    /// Custom watermark footer text.
    #[serde(default = "default_watermark_footer")]
    pub watermark_footer_vi: String,
    /// Statutory SLA window for reporting severe AI incidents (72 hours per Luật AI 134/2025).
    #[serde(default = "default_sla_hours")]
    pub incident_sla_hours: i64,
}

fn default_true() -> bool {
    true
}

fn default_watermark_footer() -> String {
    DEFAULT_AI_WATERMARK_FOOTER_VI.to_string()
}

fn default_sla_hours() -> i64 {
    72
}

impl Default for AiLawConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            attach_text_footer: true,
            watermark_footer_vi: default_watermark_footer(),
            incident_sla_hours: default_sla_hours(),
        }
    }
}

/// Structured 72h incident report payload emitted on severe AI/security events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentReport72h {
    pub incident_id: String,
    pub legal_basis: String,
    pub severity: String,
    pub category: String,
    pub summary: String,
    pub tenant_id: String,
    pub run_id: String,
    pub detected_at: DateTime<Utc>,
    pub reporting_deadline: DateTime<Utc>,
    pub sla_hours: i64,
}

/// Pluggable sink receiving 72h incident alerts (SIEM, Ministry portal webhook, email gateway).
#[async_trait]
pub trait IncidentAlertSink: Send + Sync {
    async fn notify(&self, report: &IncidentReport72h) -> Result<(), RagoError>;
}

/// In-memory incident recorder for tests & diagnostics.
#[derive(Debug, Clone, Default)]
pub struct MemoryIncidentSink {
    reports: Arc<Mutex<Vec<IncidentReport72h>>>,
}

impl MemoryIncidentSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reports(&self) -> Result<Vec<IncidentReport72h>, RagoError> {
        let guard = self
            .reports
            .lock()
            .map_err(|_| RagoError::Internal("incident sink lock poisoned".to_string()))?;
        Ok(guard.clone())
    }
}

#[async_trait]
impl IncidentAlertSink for MemoryIncidentSink {
    async fn notify(&self, report: &IncidentReport72h) -> Result<(), RagoError> {
        let mut guard = self
            .reports
            .lock()
            .map_err(|_| RagoError::Internal("incident sink lock poisoned".to_string()))?;
        guard.push(report.clone());
        Ok(())
    }
}

/// Webhook HTTP sink delivering 72h incident alerts (`reqwest`).
#[derive(Debug, Clone)]
pub struct WebhookIncidentSink {
    url: String,
    bearer_token: Option<String>,
    client: reqwest::Client,
}

impl WebhookIncidentSink {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            bearer_token: None,
            client: reqwest::Client::new(),
        }
    }

    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }
}

#[async_trait]
impl IncidentAlertSink for WebhookIncidentSink {
    async fn notify(&self, report: &IncidentReport72h) -> Result<(), RagoError> {
        let mut req = self.client.post(&self.url).json(report);
        if let Some(tok) = &self.bearer_token {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|_| RagoError::Internal("72h incident webhook delivery failed".to_string()))?;
        if !resp.status().is_success() {
            return Err(RagoError::Internal(format!(
                "72h incident webhook returned status {}",
                resp.status().as_u16()
            )));
        }
        Ok(())
    }
}

/// `ComplianceHook` enforcing Luật AI 134/2025/QH15 & NĐ 142/2026/NĐ-CP:
/// - `AiRiskTier::High` forces mandatory HITL (`force_hitl = true`) and AI-generated disclosure watermark.
/// - `AiRiskTier::Medium` attaches AI-generated disclosure metadata & watermark.
/// - Severe incidents trigger 72h SLA incident alerts with `reporting_deadline = detected_at + 72h`.
#[derive(Clone)]
pub struct AiLawComplianceHook {
    config: AiLawConfig,
    sinks: Vec<Arc<dyn IncidentAlertSink>>,
}

impl AiLawComplianceHook {
    pub fn new(config: AiLawConfig) -> Self {
        Self {
            config,
            sinks: Vec::new(),
        }
    }

    pub fn with_incident_sink(mut self, sink: Arc<dyn IncidentAlertSink>) -> Self {
        self.sinks.push(sink);
        self
    }
}

#[async_trait]
impl ComplianceHook for AiLawComplianceHook {
    async fn on_run_start(
        &self,
        _ctx: &RunContext,
        spec: &AgentSpec,
    ) -> Result<ComplianceDirective, RagoError> {
        if !self.config.enabled {
            return Ok(ComplianceDirective::default());
        }

        let mut metadata = BTreeMap::new();
        metadata.insert(
            "rago.gov_vn.law_ref".to_string(),
            "134/2025/QH15".to_string(),
        );
        metadata.insert(
            "rago.gov_vn.ai_risk_tier".to_string(),
            format!("{:?}", spec.ai_risk_tier).to_lowercase(),
        );

        let (force_hitl, require_watermark) = match spec.ai_risk_tier {
            AiRiskTier::Low => (false, false),
            AiRiskTier::Medium => (false, true),
            AiRiskTier::High => (true, true),
        };

        Ok(ComplianceDirective {
            force_hitl,
            require_watermark,
            elevated_classification: Some(spec.data_classification),
            metadata,
        })
    }

    async fn on_egress_finalize(
        &self,
        ctx: &RunContext,
        mut output: RunOutput,
    ) -> Result<RunOutput, RagoError> {
        if !self.config.enabled {
            return Ok(output);
        }

        let require_watermark = ctx
            .metadata
            .get("rago.compliance.require_watermark")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);

        let digest =
            blake3::hash(format!("{}|{}|{}", ctx.tenant_id, ctx.run_id, output.text).as_bytes())
                .to_hex()
                .to_string();

        output
            .metadata
            .insert("rago.gov_vn.ai_generated".to_string(), json!(true));
        output
            .metadata
            .insert("rago.gov_vn.law_ref".to_string(), json!("134/2025/QH15"));
        output
            .metadata
            .insert("rago.gov_vn.watermark_hash".to_string(), json!(digest));
        if let Some(tier) = ctx.metadata.get("rago.gov_vn.ai_risk_tier") {
            output
                .metadata
                .insert("rago.gov_vn.ai_risk_tier".to_string(), tier.clone());
        }

        if require_watermark
            && self.config.attach_text_footer
            && !output.text.contains(&self.config.watermark_footer_vi)
        {
            if !output.text.is_empty() && !output.text.ends_with('\n') {
                output.text.push_str("\n\n");
            }
            output.text.push_str(&self.config.watermark_footer_vi);
        }

        Ok(output)
    }

    async fn on_incident(&self, incident: &ComplianceIncident) -> Result<(), RagoError> {
        if !self.config.enabled {
            return Ok(());
        }

        let detected_at = Utc::now();
        let sla_hours = self.config.incident_sla_hours.max(1);
        let report = IncidentReport72h {
            incident_id: incident.incident_id.clone(),
            legal_basis: "Luat AI 134/2025/QH15 & ND 142/2026/ND-CP".to_string(),
            severity: incident.severity.clone(),
            category: incident.category.clone(),
            summary: incident.summary.clone(),
            tenant_id: incident.tenant_id.clone(),
            run_id: incident.run_id.clone(),
            detected_at,
            reporting_deadline: detected_at + Duration::hours(sla_hours),
            sla_hours,
        };

        for sink in &self.sinks {
            sink.notify(&report).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rago_core::{ModelSpec, TokenUsage};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn high_risk_spec() -> AgentSpec {
        AgentSpec {
            id: "gov-decision-agent".to_string(),
            name: "Gov Decision Agent".to_string(),
            brand_name: "Rago Gov".to_string(),
            instructions: "Hỗ trợ cán bộ giải quyết hồ sơ.".to_string(),
            model: ModelSpec {
                provider: "openai-compat".to_string(),
                model_id: "qwen-72b".to_string(),
                base_url: None,
                api_key_env: None,
                temperature: None,
                max_output_tokens: None,
            },
            tools: vec![],
            mcp_servers: vec![],
            skills: vec![],
            policy_profile: None,
            budget: Default::default(),
            guardian: Default::default(),
            ai_risk_tier: AiRiskTier::High,
            data_classification: rago_core::DataClassification::Level3Confidential,
            strict_grounded: false,
        }
    }

    #[tokio::test]
    async fn high_risk_tier_enforces_hitl_watermark_and_72h_incident_webhook() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/incidents/72h"))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;

        let mem_sink = Arc::new(MemoryIncidentSink::new());
        let hook = AiLawComplianceHook::new(AiLawConfig::default())
            .with_incident_sink(mem_sink.clone())
            .with_incident_sink(Arc::new(WebhookIncidentSink::new(format!(
                "{}/incidents/72h",
                server.uri()
            ))));

        let mut ctx = RunContext::new().with_tenant_id("ubnd-hn");
        let directive = hook.on_run_start(&ctx, &high_risk_spec()).await.unwrap();
        assert!(directive.force_hitl);
        assert!(directive.require_watermark);
        ctx.metadata
            .insert("rago.compliance.require_watermark".to_string(), json!(true));

        let out = hook
            .on_egress_finalize(
                &ctx,
                RunOutput {
                    run_id: ctx.run_id.clone(),
                    text: "Đề xuất phê duyệt hồ sơ mã 2026-001.".to_string(),
                    usage: TokenUsage::default(),
                    turns: 1,
                    messages: vec![],
                    metadata: BTreeMap::new(),
                },
            )
            .await
            .unwrap();
        assert!(out.text.contains("Luật AI 134/2025/QH15"));
        assert_eq!(
            out.metadata.get("rago.gov_vn.ai_generated"),
            Some(&json!(true))
        );
        assert!(out.metadata.contains_key("rago.gov_vn.watermark_hash"));

        hook.on_incident(&ComplianceIncident {
            incident_id: "inc-72h-1".to_string(),
            severity: "critical".to_string(),
            category: "level3_data_leak_attempt".to_string(),
            summary: "Blocked exfiltration attempt".to_string(),
            tenant_id: "ubnd-hn".to_string(),
            run_id: ctx.run_id.clone(),
        })
        .await
        .unwrap();

        let reports = mem_sink.reports().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(
            (reports[0].reporting_deadline - reports[0].detected_at).num_hours(),
            72
        );
    }
}
