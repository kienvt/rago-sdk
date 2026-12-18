#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! Rago Gov-VN Compliance Pack (`rago-gov-vn`).
//!
//! Strictly additive & dual-toggled (Cargo features + `platform.toml` runtime `enabled` flags):
//! - `gov-vn-compliance`: Luật AI 134/2025/QH15 & NĐ 142/2026/NĐ-CP (`AiRiskTier`, mandatory HITL,
//!   AI-generated watermark/disclosure, 72h Incident Alert Hook).
//! - `gov-vn-data-sec`: Luật An ninh dữ liệu 39/2026/QH16 (5-level classification + High-Water Mark
//!   forcing Level 3+ On-Prem) & Luật BVDLCN 91/2025/QH15 (VN PII Pack + Right-to-Erasure).
//! - `gov-vn-docs`: Hành chính công Việt Nam (OCR PDF dấu đỏ/bảng biểu adapter, metadata văn bản
//!   Số hiệu/Ngày ban hành/Hiệu lực, Strict Grounded Citation Mode, VNeID Identity Hook).

#[cfg(feature = "gov-vn-docs")]
pub mod admin_docs;
#[cfg(feature = "gov-vn-compliance")]
pub mod ai_law;
#[cfg(feature = "gov-vn-data-sec")]
pub mod data_sec;
#[cfg(feature = "gov-vn-data-sec")]
pub mod erasure;
#[cfg(feature = "gov-vn-docs")]
pub mod grounded;
#[cfg(feature = "gov-vn-docs")]
pub mod ocr;
#[cfg(feature = "gov-vn-data-sec")]
pub mod vn_pii;
#[cfg(feature = "gov-vn-docs")]
pub mod vneid;

#[cfg(feature = "gov-vn-docs")]
pub use admin_docs::{
    EffectiveStatus, VnAdminDocMetadata, VnAdminDocsConfig, VnAdminDocsRagFilter,
};
#[cfg(feature = "gov-vn-compliance")]
pub use ai_law::{
    AiLawComplianceHook, AiLawConfig, IncidentAlertSink, IncidentReport72h, MemoryIncidentSink,
    WebhookIncidentSink,
};
#[cfg(feature = "gov-vn-data-sec")]
pub use data_sec::{
    HighWaterMarkTracker, SovereignDataConfig, SovereignDataRouter, requires_encryption_at_rest,
    storage_partition_tag,
};
#[cfg(feature = "gov-vn-data-sec")]
pub use erasure::{ErasureCertificate, RightToErasureService};
#[cfg(feature = "gov-vn-docs")]
pub use grounded::{
    CompositeComplianceHook, DEFAULT_STRICT_GROUNDED_REFUSAL_VI, StrictGroundedConfig,
    StrictGroundedGuard,
};
#[cfg(feature = "gov-vn-docs")]
pub use ocr::{HttpVnOcrAdapter, OcrPageResult, OcrTable, VnAdminOcrAdapter, VnAdminOcrRequest};
#[cfg(feature = "gov-vn-data-sec")]
pub use vn_pii::{VnPiiConfig, VnPiiDetectorPlugin, is_valid_vn_mst_checksum};
#[cfg(feature = "gov-vn-docs")]
pub use vneid::{JwtVNeIdVerifier, VNeIdClaims, VNeIdConfig, VNeIdIdentityHook, VNeIdLevel};
