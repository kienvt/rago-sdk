use std::sync::Arc;

use rago_core::{AuditExporter, AuditRecord, NoOpAuditExporter, RagoError, Storage};

/// Fans out security & compliance audit records to durable `Storage` and `AuditExporter` (SIEM/hash-chain).
#[derive(Clone)]
pub struct AuditSink {
    storage: Option<Arc<dyn Storage>>,
    exporter: Arc<dyn AuditExporter>,
}

impl Default for AuditSink {
    fn default() -> Self {
        Self::new(None, Arc::new(NoOpAuditExporter))
    }
}

impl AuditSink {
    pub fn new(storage: Option<Arc<dyn Storage>>, exporter: Arc<dyn AuditExporter>) -> Self {
        Self { storage, exporter }
    }

    pub async fn emit(&self, record: &AuditRecord) -> Result<(), RagoError> {
        if let Some(store) = &self.storage {
            store.append_audit(record).await?;
        }
        self.exporter.export(record).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;

    struct CaptureExporter(Arc<Mutex<Vec<AuditRecord>>>);

    #[async_trait]
    impl AuditExporter for CaptureExporter {
        async fn export(&self, record: &AuditRecord) -> Result<(), RagoError> {
            self.0.lock().unwrap().push(record.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn audit_sink_forwards_records_to_exporter() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let sink = AuditSink::new(None, Arc::new(CaptureExporter(Arc::clone(&captured))));

        let rec = AuditRecord::new("tenant-a", "run-1", "agent-1", "policy_deny", "blocked");
        sink.emit(&rec).await.unwrap();

        let items = captured.lock().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].action, "policy_deny");
    }
}
