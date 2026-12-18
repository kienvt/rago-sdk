---
name: guardian-streaming-defense
description: >-
  Use when designing, implementing, or red-team testing rago-guardian: Unicode
  Normalizer, Prompt Injection detection (rule + ONNX ort), CanaryGuard,
  NgramLeakGuard, ModelIdentityScrubber, MaskVault with zeroize, and UTF-8 safe
  GuardedStream SSE holdback.
---

# Guardian Streaming Defense (`rago-guardian`)

Follow this runbook when building or auditing `crates/rago-guardian`.

## 1. Ingress Pipeline (Exact Order)
1. **`Normalizer` (`unicode-normalization`)**:
   - Apply NFKC normalization.
   - Strip zero-width & invisible/bidi/tag characters (`U+200B..U+200F`, `U+202A..U+202E`, `U+2060..U+206F`, `U+FEFF`, `U+E0000..U+E007F`).
   - Detect candidate Base64/Hex spans (>= 24 chars), attempt UTF-8 decode, and inspect decoded text alongside normalized text.
2. **`InjectionGuard`**:
   - Run fast Aho-Corasick + regex multilingual rules (English + Vietnamese) for system-prompt extraction and override patterns.
   - When `feature = "ml-guard"` is enabled, invoke `MlInjectionGuard` (`ort` + `tokenizers`) inside `tokio::task::spawn_blocking` for quantized CPU classification (~10–30 ms).
3. **`MaskVault` (`regex`, `zeroize`)**:
   - Run built-in detectors (email, phone, credit card with Luhn check, secrets/API keys/JWTs with Shannon entropy threshold) PLUS all registered `PiiDetectorPlugin` implementations.
   - Replace sensitive spans with deterministic session tokens (e.g. `[[RAGO_PII_EMAIL_1]]`) and store originals in `Zeroizing<String>`.

## 2. Egress Streaming (`GuardedStream`)
1. Inject a per-session random Canary token into the system instructions (never revealed to the user).
2. Buffer incoming SSE text chunks into `pending: String`.
3. **UTF-8 Safe Holdback (64–128 bytes):**
   - Never release the trailing `holdback_bytes` until more data arrives or stream reaches EOF.
   - Compute cut point with a UTF-8 char-boundary helper (`floor_char_boundary`) so 2–3 byte Vietnamese characters and 4-byte emoji are NEVER split mid-codepoint.
4. **512-byte Sliding Inspection Window:**
   - Maintain a rolling tail of up to 512 bytes (char-boundary aligned) across chunk boundaries so patterns split across SSE deltas are always caught.
   - Run `CanaryGuard` (`aho-corasick`), `NgramLeakGuard` (5–7 word sliding window hashed with `ahash` against system prompt fingerprint set), and `ModelIdentityScrubber` (`aho-corasick` O(n) rewrite to `brand_name` or block).
5. **Immediate Abort:** On a blocking violation, trigger `CancellationToken::cancel()` to terminate upstream LLM streaming immediately, emit `RunEvent::GuardianIntervention`, and return a safe fallback message.
6. **Selective Unmask / Redact:** Unmask only placeholder tokens authorized by policy before emitting safe bytes; flush remaining checked buffer at EOF.

## 3. Mandatory Verification (25+ Red-Team Cases)
Implement every test vector documented in [red_team_catalog.md](./references/red_team_catalog.md) under `crates/rago-guardian/tests/red_team_suite.rs`, including fuzz/chunk-split tests slicing every payload at 1-byte, 3-byte, and random char-boundary intervals.
