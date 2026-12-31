#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

#[doc(hidden)]
pub use async_trait as async_trait_reexport;

pub mod error;
pub mod event;
pub mod hooks;
pub mod mock;
pub mod spec;
pub mod traits;
pub mod types;

pub use error::{ProviderErrorCode, RagoError};
pub use event::RunEvent;
pub use hooks::{
    AgentMiddleware, AuditExporter, ComplianceDirective, ComplianceHook, ComplianceIncident,
    HookRegistry, KnowledgeQuery, MetadataFilter, ModelRouterHook, NoOpAuditExporter,
    NoOpComplianceHook, NoOpModelRouter, NoOpPiiDetector, NoOpRagFilter, PiiDetectorPlugin,
    PiiSpan, RagFilterHook, RouteDecision, RouteRequest,
};
pub use mock::{MockModel, MockTurn};
pub use spec::{
    AgentSpec, BudgetSpec, EventVisibilitySpec, GuardianSpec, HistorySpec, ModelPricing, ModelSpec,
    TeamModeSpec, TeamSpec, WorkflowSpec,
};
pub use traits::{
    EmbeddingModel, KnowledgeRetriever, Member, Model, SkillCatalog, Storage, Tool,
    load_checkpoint_verified, take_checkpoint_verified, verify_checkpoint_owner,
};
pub use types::{
    AiRiskTier, AuditRecord, ContentPart, DataClassification, ErasureReport,
    MALFORMED_TOOL_ARGS_KEY, MemoryRecord, Message, ModelRequest, ModelResponse, ModelStreamChunk,
    Principal, ResponseFormat, RetrievedContext, Role, RunCheckpoint, RunContext, RunInput,
    RunOutput, RunQuery, RunRecord, SessionOwner, SessionSummary, StructuredOutputSpec, TaintLevel,
    TokenUsage, ToolCallRequest, ToolCapability, ToolChoice, ToolDefinition, ToolOutput,
    strip_unverified_client_parts,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn noop_hooks_succeed_with_zero_overhead_defaults() {
        let registry = HookRegistry::new();
        let ctx = RunContext::new();
        let spec = AgentSpec::from_yaml_str(
            r#"
id: test-agent
name: Test Agent
instructions: Be helpful.
model:
  provider: openai
  model_id: gpt-5-mini
"#,
        )
        .unwrap();

        let route = registry
            .model_router
            .select_route(
                &ctx,
                &RouteRequest {
                    default_provider: spec.model.provider.clone(),
                    default_model_id: spec.model.model_id.clone(),
                    data_classification: spec.data_classification,
                    tenant_id: ctx.tenant_id.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(route.provider_id, "openai");
        assert!(!route.on_prem_only);

        let filter = registry
            .rag_filter
            .build_filter(
                &ctx,
                &KnowledgeQuery {
                    text: "hello".to_string(),
                    top_k: 5,
                    namespace: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(filter, MetadataFilter::None);

        let directive = registry.compliance.on_run_start(&ctx, &spec).await.unwrap();
        assert!(!directive.force_hitl);
        assert!(!directive.require_watermark);

        let audit = AuditRecord::new("default", &ctx.run_id, "agent", "start", "ok");
        registry.audit_exporter.export(&audit).await.unwrap();
        assert!(NoOpPiiDetector.detect("001095012345").is_empty());
    }

    #[test]
    fn data_classification_high_water_mark_and_bounds() {
        let mut ctx = RunContext::new();
        assert_eq!(ctx.data_classification, DataClassification::Level1Public);
        ctx.elevate_data_classification(DataClassification::Level4Secret);
        assert_eq!(ctx.data_classification, DataClassification::Level4Secret);
        ctx.elevate_data_classification(DataClassification::Level2Internal);
        assert_eq!(ctx.data_classification, DataClassification::Level4Secret);
        assert!(DataClassification::try_from(6).is_err());
        assert!(DataClassification::try_from(0).is_err());
    }

    #[test]
    fn agent_spec_validation_rejects_empty_fields() {
        let invalid = r#"
id: ""
name: Empty
instructions: Hi
model:
  provider: openai
  model_id: gpt-5
"#;
        assert!(AgentSpec::from_yaml_str(invalid).is_err());
    }

    #[test]
    fn run_context_taint_is_monotonic_high_water_mark() {
        let mut ctx = RunContext::new();
        assert_eq!(ctx.taint, TaintLevel::Trusted);
        ctx.elevate_taint(TaintLevel::Untrusted);
        assert_eq!(ctx.taint, TaintLevel::Untrusted);
        // Lower taint must never downgrade Untrusted
        ctx.elevate_taint(TaintLevel::External);
        ctx.elevate_taint(TaintLevel::Trusted);
        assert_eq!(ctx.taint, TaintLevel::Untrusted);
    }

    #[tokio::test]
    async fn mock_model_respects_cancellation_token() {
        let mock = MockModel::new("openai", "gpt-5-mini");
        mock.push_text("Hello");
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let req = ModelRequest {
            model_id: "gpt-5-mini".to_string(),
            messages: vec![Message::user("hi")],
            ..Default::default()
        };
        assert!(matches!(
            mock.generate_stream(req, cancel).await,
            Err(RagoError::Cancelled)
        ));
    }
}
