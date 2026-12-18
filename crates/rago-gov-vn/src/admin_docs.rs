use std::collections::BTreeMap;

use async_trait::async_trait;
use rago_core::{
    DataClassification, KnowledgeQuery, MetadataFilter, RagFilterHook, RagoError, RunContext,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Legal effectiveness status for Vietnamese administrative / statutory documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveStatus {
    Effective,
    Expired,
    Amended,
}

impl EffectiveStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Effective => "effective",
            Self::Expired => "expired",
            Self::Amended => "amended",
        }
    }
}

/// Structured metadata for Vietnamese statutory & public-administration documents
/// (Văn bản quy phạm pháp luật, Công văn, Nghị định, Thông tư).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VnAdminDocMetadata {
    /// Số hiệu văn bản (e.g., `"134/2025/QH15"`, `"142/2026/NĐ-CP"`).
    pub doc_number: String,
    /// Ngày ban hành ISO-8601 (e.g., `"2025-06-20"`).
    pub issued_date: String,
    /// Tình trạng hiệu lực (`Effective`, `Expired`, `Amended`).
    pub effective_status: EffectiveStatus,
    /// Cơ quan ban hành (e.g., `"Quốc hội"`, `"Chính phủ"`).
    pub issuing_authority: String,
    /// Điều (e.g., `"Điều 12"`).
    #[serde(default)]
    pub article: Option<String>,
    /// Khoản (e.g., `"Khoản 2"`).
    #[serde(default)]
    pub clause: Option<String>,
    /// Điểm (e.g., `"Điểm a"`).
    #[serde(default)]
    pub point: Option<String>,
    #[serde(default)]
    pub data_classification: DataClassification,
}

impl VnAdminDocMetadata {
    /// Exports structured metadata keys compatible with `rago-knowledge::Document::metadata`
    /// and `VnAdminDocsRagFilter` pre-filtering.
    pub fn to_vector_metadata(&self) -> BTreeMap<String, Value> {
        let mut map = BTreeMap::from([
            ("doc_number".to_string(), json!(self.doc_number)),
            ("issued_date".to_string(), json!(self.issued_date)),
            (
                "effective_status".to_string(),
                json!(self.effective_status.as_str()),
            ),
            (
                "issuing_authority".to_string(),
                json!(self.issuing_authority),
            ),
            (
                "data_classification".to_string(),
                json!(u8::from(self.data_classification)),
            ),
        ]);
        if let Some(a) = &self.article {
            map.insert("article".to_string(), json!(a));
        }
        if let Some(c) = &self.clause {
            map.insert("clause".to_string(), json!(c));
        }
        if let Some(p) = &self.point {
            map.insert("point".to_string(), json!(p));
        }
        map
    }
}

/// Dual-toggle configuration for `VnAdminDocsRagFilter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VnAdminDocsConfig {
    /// Runtime toggle: when `false`, behaves as `NoOpRagFilter`.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Restrict retrieval strictly to `effective_status == "effective"` documents.
    #[serde(default = "default_true")]
    pub effective_only: bool,
}

fn default_true() -> bool {
    true
}

impl Default for VnAdminDocsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            effective_only: true,
        }
    }
}

/// Pre-Filtered `RagFilterHook` prioritizing/enforcing `effective_status == "effective"`
/// Vietnamese administrative documents BEFORE vector similarity search.
#[derive(Debug, Clone)]
pub struct VnAdminDocsRagFilter {
    config: VnAdminDocsConfig,
}

impl VnAdminDocsRagFilter {
    pub fn new(config: VnAdminDocsConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl RagFilterHook for VnAdminDocsRagFilter {
    async fn build_filter(
        &self,
        _ctx: &RunContext,
        _query: &KnowledgeQuery,
    ) -> Result<MetadataFilter, RagoError> {
        if !self.config.enabled || !self.config.effective_only {
            return Ok(MetadataFilter::None);
        }
        Ok(MetadataFilter::Equals {
            field: "effective_status".to_string(),
            value: EffectiveStatus::Effective.as_str().to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rago_knowledge::{Document, InMemoryVectorStore, KnowledgeBase, LocalHashEmbedder};

    use super::*;

    #[tokio::test]
    async fn vn_admin_docs_filter_excludes_expired_regulations_at_prefilter_time() {
        let store = Arc::new(InMemoryVectorStore::new());
        let embedder = Arc::new(LocalHashEmbedder::new(64));
        let kb = KnowledgeBase::new(store, embedder).with_filter_hook(Arc::new(
            VnAdminDocsRagFilter::new(VnAdminDocsConfig::default()),
        ));

        let mut old_doc = Document::new(
            "nd-cu",
            "Nghị định 13/2023/NĐ-CP",
            "Điều 5. Quy định cũ về bảo vệ dữ liệu đã hết hiệu lực.",
        );
        old_doc.metadata = VnAdminDocMetadata {
            doc_number: "13/2023/NĐ-CP".to_string(),
            issued_date: "2023-04-17".to_string(),
            effective_status: EffectiveStatus::Expired,
            issuing_authority: "Chính phủ".to_string(),
            article: Some("Điều 5".to_string()),
            clause: Some("Khoản 1".to_string()),
            point: None,
            data_classification: DataClassification::Level1Public,
        }
        .to_vector_metadata();

        let mut current_doc = Document::new(
            "luat-moi",
            "Luật 91/2025/QH15",
            "Điều 5. Quy định hiện hành về bảo vệ dữ liệu cá nhân theo Luật 91/2025/QH15.",
        );
        current_doc.metadata = VnAdminDocMetadata {
            doc_number: "91/2025/QH15".to_string(),
            issued_date: "2025-06-26".to_string(),
            effective_status: EffectiveStatus::Effective,
            issuing_authority: "Quốc hội".to_string(),
            article: Some("Điều 5".to_string()),
            clause: Some("Khoản 2".to_string()),
            point: None,
            data_classification: DataClassification::Level1Public,
        }
        .to_vector_metadata();

        kb.ingest_document(&old_doc).await.unwrap();
        kb.ingest_document(&current_doc).await.unwrap();

        let hits = kb
            .search(
                &RunContext::new(),
                &KnowledgeQuery {
                    text: "Quy định bảo vệ dữ liệu".to_string(),
                    top_k: 5,
                    namespace: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_id, "luat-moi");
    }
}
