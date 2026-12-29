use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::RagoError;
use crate::spec::AgentSpec;
use crate::types::{
    AuditRecord, DataClassification, ModelRequest, ModelResponse, RunContext, RunOutput,
    ToolCallRequest, ToolOutput,
};

// ============================================================================
// 1. ModelRouterHook (Hybrid Cloud / On-Prem / Air-Gapped routing)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteRequest {
    pub default_provider: String,
    pub default_model_id: String,
    pub data_classification: DataClassification,
    pub tenant_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteDecision {
    pub provider_id: String,
    pub model_id: String,
    pub on_prem_only: bool,
}

#[async_trait]
pub trait ModelRouterHook: Send + Sync {
    async fn select_route(
        &self,
        ctx: &RunContext,
        req: &RouteRequest,
    ) -> Result<RouteDecision, RagoError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoOpModelRouter;

#[async_trait]
impl ModelRouterHook for NoOpModelRouter {
    async fn select_route(
        &self,
        _ctx: &RunContext,
        req: &RouteRequest,
    ) -> Result<RouteDecision, RagoError> {
        Ok(RouteDecision {
            provider_id: req.default_provider.clone(),
            model_id: req.default_model_id.clone(),
            on_prem_only: false,
        })
    }
}

// ============================================================================
// 2. RagFilterHook (Document-Level ACL & Effective-Date pre-filtering)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeQuery {
    pub text: String,
    pub top_k: usize,
    pub namespace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MetadataFilter {
    #[default]
    None,
    Equals {
        field: String,
        value: String,
    },
    In {
        field: String,
        values: Vec<String>,
    },
    LteInt {
        field: String,
        value: i64,
    },
    And(Vec<MetadataFilter>),
    Or(Vec<MetadataFilter>),
}

#[async_trait]
pub trait RagFilterHook: Send + Sync {
    async fn build_filter(
        &self,
        ctx: &RunContext,
        query: &KnowledgeQuery,
    ) -> Result<MetadataFilter, RagoError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoOpRagFilter;

#[async_trait]
impl RagFilterHook for NoOpRagFilter {
    async fn build_filter(
        &self,
        _ctx: &RunContext,
        _query: &KnowledgeQuery,
    ) -> Result<MetadataFilter, RagoError> {
        Ok(MetadataFilter::None)
    }
}

// ============================================================================
// 3. ComplianceHook (Luật AI 134/2025, High-Water Mark, Watermark, 72h Alert)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ComplianceDirective {
    pub force_hitl: bool,
    pub require_watermark: bool,
    pub elevated_classification: Option<DataClassification>,
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComplianceIncident {
    pub incident_id: String,
    pub severity: String,
    pub category: String,
    pub summary: String,
    pub tenant_id: String,
    pub run_id: String,
}

#[async_trait]
pub trait ComplianceHook: Send + Sync {
    async fn on_run_start(
        &self,
        ctx: &RunContext,
        spec: &AgentSpec,
    ) -> Result<ComplianceDirective, RagoError>;

    async fn on_egress_finalize(
        &self,
        ctx: &RunContext,
        output: RunOutput,
    ) -> Result<RunOutput, RagoError>;

    async fn on_incident(&self, incident: &ComplianceIncident) -> Result<(), RagoError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoOpComplianceHook;

#[async_trait]
impl ComplianceHook for NoOpComplianceHook {
    async fn on_run_start(
        &self,
        _ctx: &RunContext,
        _spec: &AgentSpec,
    ) -> Result<ComplianceDirective, RagoError> {
        Ok(ComplianceDirective::default())
    }

    async fn on_egress_finalize(
        &self,
        _ctx: &RunContext,
        output: RunOutput,
    ) -> Result<RunOutput, RagoError> {
        Ok(output)
    }

    async fn on_incident(&self, _incident: &ComplianceIncident) -> Result<(), RagoError> {
        Ok(())
    }
}

// ============================================================================
// 4. AuditExporter (Tamper-evident blake3 hash-chain & SIEM Syslog/CEF/OTLP)
// ============================================================================

#[async_trait]
pub trait AuditExporter: Send + Sync {
    async fn export(&self, record: &AuditRecord) -> Result<(), RagoError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoOpAuditExporter;

#[async_trait]
impl AuditExporter for NoOpAuditExporter {
    async fn export(&self, record: &AuditRecord) -> Result<(), RagoError> {
        tracing::debug!(
            target: "rago_audit",
            event_id = %record.event_id,
            tenant_id = %record.tenant_id,
            run_id = %record.run_id,
            action = %record.action,
            outcome = %record.outcome,
            "audit record emitted"
        );
        Ok(())
    }
}

// ============================================================================
// 5. PiiDetectorPlugin (Extensible PII Pack for MaskVault, e.g. VN PII Pack)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PiiSpan {
    pub byte_range: Range<usize>,
    pub entity_type: String,
    pub confidence: f32,
}

pub trait PiiDetectorPlugin: Send + Sync {
    fn plugin_id(&self) -> &str;
    /// Detect sensitive spans in `text`. Returned ranges MUST lie on valid UTF-8 char boundaries.
    fn detect(&self, text: &str) -> Vec<PiiSpan>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoOpPiiDetector;

impl PiiDetectorPlugin for NoOpPiiDetector {
    fn plugin_id(&self) -> &str {
        "noop"
    }

    fn detect(&self, _text: &str) -> Vec<PiiSpan> {
        Vec::new()
    }
}

// ============================================================================
// 6. AgentMiddleware (General-purpose developer lifecycle hooks)
// ============================================================================

/// General-purpose lifecycle middleware for observability, semantic caching,
/// billing, rate-limiting, or custom request/response instrumentation.
#[async_trait]
pub trait AgentMiddleware: Send + Sync {
    fn name(&self) -> &str;

    async fn before_model(
        &self,
        _ctx: &RunContext,
        _req: &mut ModelRequest,
    ) -> Result<(), RagoError> {
        Ok(())
    }

    async fn after_model(
        &self,
        _ctx: &RunContext,
        _resp: &ModelResponse,
        _duration_ms: u64,
    ) -> Result<(), RagoError> {
        Ok(())
    }

    async fn before_tool(
        &self,
        _ctx: &RunContext,
        _call: &mut ToolCallRequest,
    ) -> Result<(), RagoError> {
        Ok(())
    }

    async fn after_tool(
        &self,
        _ctx: &RunContext,
        _call: &ToolCallRequest,
        _output: &ToolOutput,
        _duration_ms: u64,
    ) -> Result<(), RagoError> {
        Ok(())
    }

    async fn on_error(&self, _ctx: &RunContext, _err: &RagoError) {}
}

// ============================================================================
// HookRegistry — zero-overhead defaults for all Extension Hooks & Middleware
// ============================================================================

#[derive(Clone)]
pub struct HookRegistry {
    pub model_router: Arc<dyn ModelRouterHook>,
    pub rag_filter: Arc<dyn RagFilterHook>,
    pub compliance: Arc<dyn ComplianceHook>,
    pub audit_exporter: Arc<dyn AuditExporter>,
    pub pii_detectors: Vec<Arc<dyn PiiDetectorPlugin>>,
    pub middlewares: Vec<Arc<dyn AgentMiddleware>>,
}

impl Default for HookRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl HookRegistry {
    pub fn new() -> Self {
        Self {
            model_router: Arc::new(NoOpModelRouter),
            rag_filter: Arc::new(NoOpRagFilter),
            compliance: Arc::new(NoOpComplianceHook),
            audit_exporter: Arc::new(NoOpAuditExporter),
            pii_detectors: Vec::new(),
            middlewares: Vec::new(),
        }
    }

    pub fn with_model_router(mut self, hook: Arc<dyn ModelRouterHook>) -> Self {
        self.model_router = hook;
        self
    }

    pub fn with_rag_filter(mut self, hook: Arc<dyn RagFilterHook>) -> Self {
        self.rag_filter = hook;
        self
    }

    pub fn with_compliance(mut self, hook: Arc<dyn ComplianceHook>) -> Self {
        self.compliance = hook;
        self
    }

    pub fn with_audit_exporter(mut self, hook: Arc<dyn AuditExporter>) -> Self {
        self.audit_exporter = hook;
        self
    }

    pub fn with_pii_detector(mut self, plugin: Arc<dyn PiiDetectorPlugin>) -> Self {
        self.pii_detectors.push(plugin);
        self
    }

    pub fn with_middleware(mut self, middleware: Arc<dyn AgentMiddleware>) -> Self {
        self.middlewares.push(middleware);
        self
    }
}
