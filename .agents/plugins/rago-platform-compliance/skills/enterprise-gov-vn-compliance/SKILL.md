---
name: enterprise-gov-vn-compliance
description: >-
  Use when implementing or auditing rago-enterprise (Hybrid Model Router,
  Air-Gapped mode, OIDC/SAML/LDAP IAM, RAG Doc-ACL, Multi-level HITL, blake3
  hash-chain audit, SIEM Syslog/CEF) or rago-gov-vn (Luật AI 134/2025/QH15,
  Luật An ninh dữ liệu 39/2026/QH16, Luật BVDLCN 91/2025/QH15, VN PII Pack,
  Right-to-Erasure, VN Admin Docs OCR & Strict Grounded Citation Mode).
---

# Enterprise & Gov-VN Compliance Packs (`rago-enterprise`, `rago-gov-vn`)

Consult [compliance_matrix.md](./references/compliance_matrix.md) and [vn_pii_patterns.md](./references/vn_pii_patterns.md) before writing code.

## 1. `rago-enterprise` (3 Independent Cargo Features)
1. **`enterprise-routing` (`ModelRouterHook`)**:
   - Dynamically route between `openai` (Public Cloud) and `openai-compat` (On-Prem vLLM/SGLang/Ollama) based on tenant policy and `DataClassification`.
   - When `air_gapped_only = true`, reject any route pointing outside the configured internal host allowlist (fail-closed; never fall back to public OpenAI).
2. **`enterprise-iam` (`RagFilterHook` + Auth + Quota)**:
   - Support OIDC, SAML 2.0, and LDAP/AD principal resolution into `RunContext::principal`.
   - Enforce Document-Level ACL pre-filters (`tenant_id`, `department_ids`, `roles`, `clearance_level`) in `RagFilterHook`.
   - Support Multi-Level HITL approval chains (e.g., Level 1 Manager -> Level 2 Security Officer) persisted in `RunCheckpoint`.
   - Track per-department token/cost quotas and chargeback ledger.
3. **`enterprise-audit` (`AuditExporter`)**:
   - Compute tamper-evident hash chain using `blake3`: `entry_hash = blake3(prev_hash || seq_no || canonical_json(record))`.
   - Provide `verify_audit_chain(records)` that detects any inserted, deleted, reordered, or 1-byte modified entry.
   - Export audit events in Syslog (RFC 5424), CEF (Common Event Format), and OTLP formats.

## 2. `rago-gov-vn` (3 Independent Cargo Features)
1. **`gov-vn-compliance` (`ComplianceHook` — Luật AI 134/2025/QH15 & NĐ 142/2026/NĐ-CP)**:
   - Enforce `AiRiskTier` (`Low`, `Medium`, `High`) from `AgentSpec`.
   - `High` risk automatically upgrades all mutating/decision tool calls to mandatory HITL (`Ask`) and attaches AI-generated disclosure metadata/watermark.
   - Trigger **72h Incident Alert Hook** on severe events (Level 3+ data leak attempt, sandbox violation, severe prompt leak) producing a structured incident payload with SLA deadline timestamp (`detected_at + 72h`).
2. **`gov-vn-data-sec` (Luật ANDL 39/2026/QH16 & Luật BVDLCN 91/2025/QH15)**:
   - Implement 5-level `DataClassification` (`Level1`..`Level5`) with **High-Water Mark**: any combined context inherits `max(level)` of all inputs/retrieved documents.
   - Level 3+ (`>= Level3`) forces `RouteDecision::OnPremOnly` and requires encryption-at-rest + storage partition tagging.
   - Register **VN PII Pack** (`PiiDetectorPlugin`) into `MaskVault` using patterns & validators from [vn_pii_patterns.md](./references/vn_pii_patterns.md).
   - Implement **Right-to-Erasure** (`erase_subject(tenant_id, subject_id)`) deleting records across `Storage` (messages, memories, checkpoints) AND `VectorStore`, then recording an anonymized erasure certificate in `AuditLog`.
3. **`gov-vn-docs` (Hành chính công Việt Nam)**:
   - `VnAdminOcrAdapter` trait + HTTP/process adapter for Vietnamese red-stamp & table-heavy scanned PDFs.
   - Metadata model: `doc_number` (Số hiệu), `issued_date` (Ngày ban hành), `effective_status` (`Effective`/`Expired`/`Amended`), `article`/`clause` (`Điều`/`Khoản`) citation anchors; prioritize `Effective` documents in `RagFilterHook`.
   - **Strict Grounded Citation Mode:** Verify every claim/response cites retrieved chunk IDs + `doc_number` + `Điều/Khoản`; if retrieval is empty or grounding fails, refuse with a standardized Vietnamese refusal message.
   - Expose extensible `VNeIdIdentityHook` trait for VNeID Level 1/2 identity claim verification.

## 3. Verification
- Test each feature toggle BOTH at compile-time (excluded from `standard` profile) AND runtime (`enabled = false` falls back to `NoOp`).
- Write dedicated compliance tests for Air-Gapped block, `verify_audit_chain` tamper detection, High-Water Mark escalation, VN PII masking + unmasking, Right-to-Erasure completeness, and Strict Grounded refusal.
