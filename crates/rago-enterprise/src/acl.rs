use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{KnowledgeQuery, MetadataFilter, RagFilterHook, RagoError, RunContext};
use serde::{Deserialize, Serialize};

/// Dual-toggle configuration for `DocAclRagFilter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocAclConfig {
    /// Runtime toggle: when `false`, falls back to `MetadataFilter::None` (`NoOp`).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When `true` (default), anonymous requests without `ctx.principal` fail closed.
    #[serde(default = "default_true")]
    pub require_principal: bool,
}

fn default_true() -> bool {
    true
}

impl Default for DocAclConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            require_principal: true,
        }
    }
}

/// Pre-Filtered Document-Level ACL `RagFilterHook`:
/// compiles tenant isolation, clearance ceiling, and department/role visibility directly
/// into `MetadataFilter` executed BEFORE vector similarity scoring.
#[derive(Debug, Clone)]
pub struct DocAclRagFilter {
    config: DocAclConfig,
}

impl DocAclRagFilter {
    pub fn new(config: DocAclConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl RagFilterHook for DocAclRagFilter {
    async fn build_filter(
        &self,
        ctx: &RunContext,
        _query: &KnowledgeQuery,
    ) -> Result<MetadataFilter, RagoError> {
        if !self.config.enabled {
            return Ok(MetadataFilter::None);
        }

        let Some(principal) = &ctx.principal else {
            if self.config.require_principal {
                return Err(RagoError::PolicyDenied(
                    "enterprise RAG Doc-ACL requires an authenticated principal".to_string(),
                ));
            }
            return Ok(MetadataFilter::And(vec![
                MetadataFilter::Equals {
                    field: "tenant_id".to_string(),
                    value: ctx.tenant_id.clone(),
                },
                MetadataFilter::Equals {
                    field: "visibility".to_string(),
                    value: "public".to_string(),
                },
            ]));
        };

        let mut acl_branches = vec![MetadataFilter::Equals {
            field: "visibility".to_string(),
            value: "public".to_string(),
        }];
        if !principal.department_ids.is_empty() {
            acl_branches.push(MetadataFilter::In {
                field: "department_id".to_string(),
                values: principal.department_ids.clone(),
            });
        }
        if !principal.roles.is_empty() {
            acl_branches.push(MetadataFilter::In {
                field: "acl_roles".to_string(),
                values: principal.roles.clone(),
            });
        }

        Ok(MetadataFilter::And(vec![
            MetadataFilter::Equals {
                field: "tenant_id".to_string(),
                value: principal.tenant_id.clone(),
            },
            MetadataFilter::LteInt {
                field: "data_classification".to_string(),
                value: i64::from(u8::from(principal.clearance_level)),
            },
            MetadataFilter::Or(acl_branches),
        ]))
    }
}

/// Composes multiple `RagFilterHook`s (e.g. `DocAclRagFilter` + `VnAdminDocsRagFilter`)
/// with logical `AND` while ignoring `MetadataFilter::None`.
#[derive(Clone, Default)]
pub struct CompositeRagFilter {
    hooks: Vec<Arc<dyn RagFilterHook>>,
}

impl CompositeRagFilter {
    pub fn new(hooks: Vec<Arc<dyn RagFilterHook>>) -> Self {
        Self { hooks }
    }
}

#[async_trait]
impl RagFilterHook for CompositeRagFilter {
    async fn build_filter(
        &self,
        ctx: &RunContext,
        query: &KnowledgeQuery,
    ) -> Result<MetadataFilter, RagoError> {
        let mut active = Vec::new();
        for hook in &self.hooks {
            let f = hook.build_filter(ctx, query).await?;
            if f != MetadataFilter::None {
                active.push(f);
            }
        }
        match active.len() {
            0 => Ok(MetadataFilter::None),
            1 => Ok(active.into_iter().next().unwrap_or(MetadataFilter::None)),
            _ => Ok(MetadataFilter::And(active)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rago_core::{DataClassification, Principal};
    use rago_knowledge::{Document, InMemoryVectorStore, KnowledgeBase, LocalHashEmbedder};
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn doc_acl_prefilter_enforces_tenant_department_and_clearance_before_top_k() {
        let store = Arc::new(InMemoryVectorStore::new());
        let embedder = Arc::new(LocalHashEmbedder::new(64));
        let kb = KnowledgeBase::new(store, embedder)
            .with_filter_hook(Arc::new(DocAclRagFilter::new(DocAclConfig::default())));

        let mut hr_doc = Document::new(
            "doc-hr",
            "Chính sách lương HR",
            "Chính sách lương thưởng phòng nhân sự 2026.",
        );
        hr_doc.metadata = BTreeMap::from([
            ("tenant_id".to_string(), json!("corp-a")),
            ("department_id".to_string(), json!("hr")),
            ("data_classification".to_string(), json!(3)),
            ("visibility".to_string(), json!("restricted")),
        ]);

        let mut eng_doc = Document::new(
            "doc-eng",
            "Chính sách kỹ thuật",
            "Chính sách lương thưởng và quy trình kỹ thuật.",
        );
        eng_doc.metadata = BTreeMap::from([
            ("tenant_id".to_string(), json!("corp-a")),
            ("department_id".to_string(), json!("engineering")),
            ("data_classification".to_string(), json!(2)),
            ("visibility".to_string(), json!("restricted")),
        ]);

        kb.ingest_document(&hr_doc).await.unwrap();
        kb.ingest_document(&eng_doc).await.unwrap();

        // Anonymous request fails closed!
        let anon_ctx = RunContext::new();
        let err = kb
            .search(
                &anon_ctx,
                &KnowledgeQuery {
                    text: "lương thưởng".to_string(),
                    top_k: 5,
                    namespace: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, RagoError::PolicyDenied(_)));

        // Engineering Level 2 user sees ONLY `doc-eng`, NEVER `doc-hr`!
        let mut eng_ctx = RunContext::new().with_tenant_id("corp-a");
        eng_ctx.principal = Some(Principal {
            subject_id: "dev-1".to_string(),
            tenant_id: "corp-a".to_string(),
            roles: vec!["developer".to_string()],
            department_ids: vec!["engineering".to_string()],
            clearance_level: DataClassification::Level2Internal,
        });
        let hits = kb
            .search(
                &eng_ctx,
                &KnowledgeQuery {
                    text: "Chính sách lương thưởng".to_string(),
                    top_k: 5,
                    namespace: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_id, "doc-eng");
    }
}
