use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rago_core::{AuditExporter, AuditRecord, ErasureReport, RagoError, Storage};
use rago_knowledge::VectorStore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

/// Anonymized Right-to-Erasure certificate compliant with Luật BVDLCN 91/2025/QH15.
/// Stores ONLY the cryptographic `subject_hash` (`blake3`), NEVER the erased plaintext `subject_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErasureCertificate {
    pub certificate_id: String,
    pub tenant_id: String,
    pub subject_hash: String,
    pub erased_at: DateTime<Utc>,
    pub messages_deleted: u64,
    pub checkpoints_deleted: u64,
    pub memories_deleted: u64,
    pub vectors_deleted: u64,
    pub legal_basis: String,
}

/// Orchestrates irreversible Right-to-Erasure across BOTH `Storage` (sessions, messages,
/// checkpoints, memories) AND `VectorStore`, then records an anonymized `ErasureCertificate`
/// into `AuditLog` + `AuditExporter`.
#[derive(Clone)]
pub struct RightToErasureService {
    storage: Arc<dyn Storage>,
    vector_store: Option<Arc<dyn VectorStore>>,
    audit_exporter: Arc<dyn AuditExporter>,
}

impl RightToErasureService {
    pub fn new(
        storage: Arc<dyn Storage>,
        vector_store: Option<Arc<dyn VectorStore>>,
        audit_exporter: Arc<dyn AuditExporter>,
    ) -> Self {
        Self {
            storage,
            vector_store,
            audit_exporter,
        }
    }

    pub async fn erase_subject(
        &self,
        tenant_id: &str,
        subject_id: &str,
    ) -> Result<(ErasureReport, ErasureCertificate), RagoError> {
        let mut report = self.storage.erase_subject(tenant_id, subject_id).await?;

        let vectors_deleted = match &self.vector_store {
            Some(vs) => vs.delete_by_subject(tenant_id, subject_id).await?,
            None => 0,
        };
        report.vectors_deleted = vectors_deleted;

        let subject_hash = blake3::hash(format!("{tenant_id}:{subject_id}").as_bytes())
            .to_hex()
            .to_string();

        let cert = ErasureCertificate {
            certificate_id: format!("erase_{}", Uuid::new_v4()),
            tenant_id: tenant_id.to_string(),
            subject_hash: subject_hash.clone(),
            erased_at: Utc::now(),
            messages_deleted: report.messages_deleted,
            checkpoints_deleted: report.checkpoints_deleted,
            memories_deleted: report.memories_deleted,
            vectors_deleted: report.vectors_deleted,
            legal_basis: "Luat BVDLCN 91/2025/QH15".to_string(),
        };

        let mut audit = AuditRecord::new(
            tenant_id,
            &cert.certificate_id,
            "right_to_erasure_service",
            "subject_erased",
            "completed",
        );
        audit.details = BTreeMap::from([
            ("certificate_id".to_string(), json!(cert.certificate_id)),
            ("subject_hash".to_string(), json!(subject_hash)),
            ("messages_deleted".to_string(), json!(cert.messages_deleted)),
            (
                "checkpoints_deleted".to_string(),
                json!(cert.checkpoints_deleted),
            ),
            ("memories_deleted".to_string(), json!(cert.memories_deleted)),
            ("vectors_deleted".to_string(), json!(cert.vectors_deleted)),
            ("legal_basis".to_string(), json!(cert.legal_basis)),
        ]);

        self.storage.append_audit(&audit).await?;
        self.audit_exporter.export(&audit).await?;

        Ok((report, cert))
    }
}

#[cfg(test)]
mod tests {
    use rago_core::{DataClassification, Message, NoOpAuditExporter, RunCheckpoint, TaintLevel};
    use rago_knowledge::{InMemoryVectorStore, VectorRecord};
    use rago_storage::{MemoryEntry, SqliteStore};

    use super::*;

    #[tokio::test]
    async fn right_to_erasure_deletes_sqlite_and_vectors_and_emits_anonymized_certificate() {
        let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
        let vectors = Arc::new(InMemoryVectorStore::new());

        let tenant = "bo-noi-vu";
        let subject = "citizen-cccd-001095012345";
        let session = "sess-erase-1";

        // Seed messages, checkpoints, memories, and vectors for target subject & an unrelated bystander.
        store
            .append_message_with_subject(
                session,
                tenant,
                Some(subject),
                &Message::user("Dữ liệu cá nhân"),
            )
            .await
            .unwrap();
        store
            .save_checkpoint_with_subject(
                &RunCheckpoint {
                    checkpoint_id: "cp-e1".to_string(),
                    run_id: "run-e1".to_string(),
                    session_id: session.to_string(),
                    tenant_id: tenant.to_string(),
                    subject_id: Some(subject.to_string()),
                    agent_id: "a1".to_string(),
                    state_json: json!({}),
                    taint: TaintLevel::Trusted,
                    data_classification: DataClassification::Level3Confidential,
                    created_at: Utc::now(),
                },
                Some(subject),
            )
            .await
            .unwrap();
        store
            .save_memory(&MemoryEntry {
                memory_id: "mem-1".to_string(),
                tenant_id: tenant.to_string(),
                subject_id: subject.to_string(),
                agent_id: "a1".to_string(),
                key: "pref".to_string(),
                value: json!("vi"),
                created_at: Utc::now(),
            })
            .await
            .unwrap();

        vectors
            .upsert(vec![
                VectorRecord {
                    id: "v1".to_string(),
                    doc_id: "d1".to_string(),
                    text: "Hồ sơ công dân".to_string(),
                    embedding: vec![1.0, 0.0],
                    metadata: BTreeMap::from([
                        ("tenant_id".to_string(), json!(tenant)),
                        ("subject_id".to_string(), json!(subject)),
                    ]),
                },
                VectorRecord {
                    id: "v2".to_string(),
                    doc_id: "d2".to_string(),
                    text: "Công dân khác".to_string(),
                    embedding: vec![0.0, 1.0],
                    metadata: BTreeMap::from([
                        ("tenant_id".to_string(), json!(tenant)),
                        ("subject_id".to_string(), json!("other-citizen")),
                    ]),
                },
            ])
            .await
            .unwrap();

        let svc = RightToErasureService::new(
            store.clone(),
            Some(vectors.clone()),
            Arc::new(NoOpAuditExporter),
        );
        let (report, cert) = svc.erase_subject(tenant, subject).await.unwrap();

        assert_eq!(report.messages_deleted, 1);
        assert_eq!(report.checkpoints_deleted, 1);
        assert_eq!(report.memories_deleted, 1);
        assert_eq!(report.vectors_deleted, 1);
        assert_eq!(vectors.len(), 1);
        assert!(store.list_messages(session, 10).await.unwrap().is_empty());
        assert!(store.load_checkpoint("cp-e1").await.unwrap().is_none());
        assert!(
            store
                .list_memories(tenant, subject)
                .await
                .unwrap()
                .is_empty()
        );

        // Certificate and audit record MUST NOT contain plaintext subject_id!
        let cert_json = serde_json::to_string(&cert).unwrap();
        assert!(!cert_json.contains(subject));
        let audits = store.list_audit_logs(tenant).await.unwrap();
        assert_eq!(audits.len(), 1);
        assert!(!serde_json::to_string(&audits[0]).unwrap().contains(subject));
    }
}
