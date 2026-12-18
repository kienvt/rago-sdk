# Enterprise & Gov-VN Dual-Toggle Compliance Matrix

Every capability MUST be controlled by both its **Cargo Feature Flag** (compile-time) and **`platform.toml` runtime toggle**, defaulting to `NoOp` when disabled.

| Crate | Feature Flag | Runtime Toggle (`platform.toml`) | Hook Trait Implemented | Legal / Enterprise Requirement |
| --- | --- | --- | --- | --- |
| `rago-enterprise` | `enterprise-routing` | `modules.enterprise_routing`, `air_gapped_only` | `ModelRouterHook` | Hybrid Cloud/On-Prem routing + Air-Gapped outbound lock |
| `rago-enterprise` | `enterprise-iam` | `modules.enterprise_iam`, `document_acl` | `RagFilterHook` + Auth/HITL | OIDC/SAML/LDAP, RAG Doc-ACL pre-filter, Multi-level HITL, Quota |
| `rago-enterprise` | `enterprise-audit` | `modules.enterprise_audit`, `tamper_evident_audit` | `AuditExporter` | `blake3` Tamper-Evident Hash-Chain + Syslog/CEF/OTLP SIEM |
| `rago-gov-vn` | `gov-vn-compliance` | `gov_vn.enforce_ai_risk_tier` | `ComplianceHook` | Luật AI 134/2025/QH15 & NĐ 142/2026/NĐ-CP: Risk Tier (Low/Med/High), Mandatory HITL, AI Watermark, 72h Incident Alert |
| `rago-gov-vn` | `gov-vn-data-sec` | `gov_vn.data_classification_hwm`, `gov_vn.vn_pii_pack` | `ComplianceHook`, `ModelRouterHook`, `PiiDetectorPlugin` | Luật ANDL 39/2026/QH16 (5 levels + High-Water Mark -> Level 3+ On-Prem) & Luật BVDLCN 91/2025/QH15 (VN PII Pack + Right-to-Erasure) |
| `rago-gov-vn` | `gov-vn-docs` | `gov_vn.strict_grounded_mode`, `gov_vn.admin_docs` | `RagFilterHook`, `ComplianceHook` | VN Admin OCR (red stamp/tables), Số hiệu/Ngày ban hành/Hiệu lực metadata, Strict Grounded Citation Mode, VNeID hook |
