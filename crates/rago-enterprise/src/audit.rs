use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rago_core::{AuditExporter, AuditRecord, RagoError};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::siem::SiemSink;

/// 64-hex-zero genesis anchor for the first audit record in a chain.
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Tamper-evident hash-chained audit entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChainedAuditEntry {
    pub seq_no: u64,
    pub prev_hash: String,
    pub entry_hash: String,
    pub record: AuditRecord,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AuditChainError {
    #[error("sequence gap or reorder at index {index}: expected seq_no {expected}, got {actual}")]
    SequenceMismatch {
        index: usize,
        expected: u64,
        actual: u64,
    },
    #[error("broken previous hash link at seq_no {seq_no}: expected {expected}, got {actual}")]
    PrevHashMismatch {
        seq_no: u64,
        expected: String,
        actual: String,
    },
    #[error("tampered entry detected at seq_no {seq_no}: recomputed hash {expected} != {actual}")]
    EntryHashMismatch {
        seq_no: u64,
        expected: String,
        actual: String,
    },
    #[error("serialization error during hash verification: {0}")]
    Serialization(String),
}

/// Computes `blake3(prev_hash || "|" || seq_no || "|" || canonical_json(record))`.
pub fn compute_entry_hash(
    prev_hash: &str,
    seq_no: u64,
    record: &AuditRecord,
) -> Result<String, RagoError> {
    let canonical = serde_json::to_string(record)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(prev_hash.as_bytes());
    hasher.update(b"|");
    hasher.update(seq_no.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(canonical.as_bytes());
    Ok(hasher.finalize().to_hex().to_string())
}

/// Cryptographically verifies an entire sequence of `ChainedAuditEntry` records.
/// Detects ANY inserted, deleted, reordered, or 1-byte modified record.
pub fn verify_audit_chain(entries: &[ChainedAuditEntry]) -> Result<(), AuditChainError> {
    let mut expected_prev = GENESIS_HASH.to_string();

    for (idx, entry) in entries.iter().enumerate() {
        let expected_seq = (idx as u64) + 1;
        if entry.seq_no != expected_seq {
            return Err(AuditChainError::SequenceMismatch {
                index: idx,
                expected: expected_seq,
                actual: entry.seq_no,
            });
        }
        if entry.prev_hash != expected_prev {
            return Err(AuditChainError::PrevHashMismatch {
                seq_no: entry.seq_no,
                expected: expected_prev,
                actual: entry.prev_hash.clone(),
            });
        }
        let recomputed = compute_entry_hash(&entry.prev_hash, entry.seq_no, &entry.record)
            .map_err(|e| AuditChainError::Serialization(e.to_string()))?;
        if entry.entry_hash != recomputed {
            return Err(AuditChainError::EntryHashMismatch {
                seq_no: entry.seq_no,
                expected: recomputed,
                actual: entry.entry_hash.clone(),
            });
        }
        expected_prev = entry.entry_hash.clone();
    }

    Ok(())
}

/// Dual-toggle configuration for `TamperEvidentAuditExporter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TamperEvidentAuditConfig {
    /// Runtime toggle: when `false`, `export()` behaves as `NoOp`.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

impl Default for TamperEvidentAuditConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug)]
struct ChainState {
    next_seq: u64,
    last_hash: String,
    entries: Vec<ChainedAuditEntry>,
}

/// `AuditExporter` maintaining an in-order `blake3` cryptographic hash-chain and optionally
/// fanning out every chained record to SIEM sinks (Syslog / CEF / OTLP).
#[derive(Clone)]
pub struct TamperEvidentAuditExporter {
    config: TamperEvidentAuditConfig,
    state: Arc<Mutex<ChainState>>,
    sinks: Vec<Arc<dyn SiemSink>>,
}

impl TamperEvidentAuditExporter {
    pub fn new(config: TamperEvidentAuditConfig) -> Self {
        Self {
            config,
            state: Arc::new(Mutex::new(ChainState {
                next_seq: 1,
                last_hash: GENESIS_HASH.to_string(),
                entries: Vec::new(),
            })),
            sinks: Vec::new(),
        }
    }

    pub fn with_siem_sink(mut self, sink: Arc<dyn SiemSink>) -> Self {
        self.sinks.push(sink);
        self
    }

    pub fn entries(&self) -> Result<Vec<ChainedAuditEntry>, RagoError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| RagoError::Internal("audit chain lock poisoned".to_string()))?;
        Ok(guard.entries.clone())
    }
}

#[async_trait]
impl AuditExporter for TamperEvidentAuditExporter {
    async fn export(&self, record: &AuditRecord) -> Result<(), RagoError> {
        if !self.config.enabled {
            return Ok(());
        }

        // Narrow critical section: never hold std::sync::Mutex across `.await`.
        let entry = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| RagoError::Internal("audit chain lock poisoned".to_string()))?;
            let seq_no = guard.next_seq;
            let prev_hash = guard.last_hash.clone();
            let entry_hash = compute_entry_hash(&prev_hash, seq_no, record)?;
            let chained = ChainedAuditEntry {
                seq_no,
                prev_hash,
                entry_hash: entry_hash.clone(),
                record: record.clone(),
            };
            guard.next_seq = seq_no.saturating_add(1);
            guard.last_hash = entry_hash;
            guard.entries.push(chained.clone());
            chained
        };

        for sink in &self.sinks {
            sink.send(&entry).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn audit_hash_chain_detects_single_byte_tamper_deletion_and_reorder() {
        let exporter = TamperEvidentAuditExporter::new(TamperEvidentAuditConfig::default());
        for i in 1..=4 {
            let rec = AuditRecord::new(
                "tenant-vn",
                format!("run-{i}"),
                "agent-1",
                "tool_call",
                "ok",
            );
            exporter.export(&rec).await.unwrap();
        }

        let entries = exporter.entries().unwrap();
        assert_eq!(entries.len(), 4);
        assert!(verify_audit_chain(&entries).is_ok());

        // 1. 1-byte modification on entry #2 -> EntryHashMismatch!
        let mut tampered = entries.clone();
        tampered[1].record.outcome = "oK".to_string();
        assert!(matches!(
            verify_audit_chain(&tampered),
            Err(AuditChainError::EntryHashMismatch { seq_no: 2, .. })
        ));

        // 2. Deleting entry #2 -> SequenceMismatch!
        let mut deleted = entries.clone();
        deleted.remove(1);
        assert!(matches!(
            verify_audit_chain(&deleted),
            Err(AuditChainError::SequenceMismatch { index: 1, .. })
        ));

        // 3. Swapping entry #2 and #3 -> SequenceMismatch!
        let mut swapped = entries.clone();
        swapped.swap(1, 2);
        assert!(matches!(
            verify_audit_chain(&swapped),
            Err(AuditChainError::SequenceMismatch { .. })
        ));

        // 4. Forging prev_hash -> PrevHashMismatch!
        let mut bad_prev = entries.clone();
        bad_prev[2].prev_hash = GENESIS_HASH.to_string();
        assert!(matches!(
            verify_audit_chain(&bad_prev),
            Err(AuditChainError::PrevHashMismatch { seq_no: 3, .. })
        ));
    }
}
