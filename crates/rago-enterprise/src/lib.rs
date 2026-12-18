#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! Rago Enterprise Module Pack (`rago-enterprise`).
//!
//! Strictly additive & dual-toggled (Cargo features + `platform.toml` runtime `enabled` flags):
//! - `enterprise-routing`: Hybrid Cloud/On-Prem `ModelRouterHook` + Air-Gapped fail-closed lock.
//! - `enterprise-iam`: OIDC / SAML 2.0 / LDAP-AD authentication, RAG Doc-ACL pre-filter,
//!   Multi-Level HITL approval workflow, and Department Quota & Chargeback ledger.
//! - `enterprise-audit`: `blake3` tamper-evident hash-chain + `verify_audit_chain()` +
//!   SIEM Syslog (RFC 5424), CEF, and OTLP exporters.

#[cfg(feature = "enterprise-iam")]
pub mod acl;
#[cfg(feature = "enterprise-audit")]
pub mod audit;
#[cfg(feature = "enterprise-iam")]
pub mod hitl;
#[cfg(feature = "enterprise-iam")]
pub mod iam;
#[cfg(feature = "enterprise-iam")]
pub mod quota;
#[cfg(feature = "enterprise-routing")]
pub mod routing;
#[cfg(feature = "enterprise-audit")]
pub mod siem;

#[cfg(feature = "enterprise-iam")]
pub use acl::{CompositeRagFilter, DocAclConfig, DocAclRagFilter};
#[cfg(feature = "enterprise-audit")]
pub use audit::{
    AuditChainError, ChainedAuditEntry, GENESIS_HASH, TamperEvidentAuditConfig,
    TamperEvidentAuditExporter, compute_entry_hash, verify_audit_chain,
};
#[cfg(feature = "enterprise-iam")]
pub use hitl::{
    ApprovalDecisionStep, ApprovalStage, MultiLevelHitlChain, MultiLevelHitlStatus, StageApproval,
};
#[cfg(feature = "enterprise-iam")]
pub use iam::{
    LdapGroupMapper, LdapMappingRule, OidcAuthenticator, OidcConfig, SamlAssertionInput,
    SamlAssertionMapper, SamlConfig,
};
#[cfg(feature = "enterprise-iam")]
pub use quota::{ChargebackEntry, DepartmentQuota, DepartmentQuotaLedger};
#[cfg(feature = "enterprise-routing")]
pub use routing::{
    ChainedModelRouter, HybridModelRouter, HybridRouterConfig, TenantRouteOverride,
    validate_air_gapped_url,
};
#[cfg(feature = "enterprise-audit")]
pub use siem::{
    HttpSiemSink, InMemorySiemSink, SiemFormat, SiemSink, format_cef, format_otlp_log_json,
    format_syslog_rfc5424,
};
