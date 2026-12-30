use std::sync::Arc;

use futures::stream::{BoxStream, StreamExt};
use rago_core::{ModelStreamChunk, PiiDetectorPlugin, RagoError};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::injection::{InjectionGuard, InjectionVerdict};
use crate::leak::{
    CanaryGuard, IdentityScrubMode, ModelIdentityScrubber, NgramLeakGuard, ScrubAction,
};
use crate::mask_vault::{MaskVault, MaskVaultSnapshot, UnmaskPolicy, redact_sensitive_json};
#[cfg(feature = "ml-guard")]
use crate::ml_guard::MlInjectionGuard;
use crate::normalizer::Normalizer;
use crate::utf8::{floor_char_boundary, split_holdback, tail_within_bytes};

#[derive(Debug, Clone)]
pub struct GuardianConfig {
    pub brand_name: String,
    pub holdback_bytes: usize,
    pub flush_on_sentence_boundary: bool,
    pub inspection_window_bytes: usize,
    pub ngram_window_size: usize,
    pub ngram_min_matches: usize,
    pub protected_instructions: Option<String>,
    pub enable_injection_guard: bool,
    pub enable_mask_vault: bool,
    pub enable_canary: bool,
    pub enable_ngram_guard: bool,
    pub model_identity_action: ScrubAction,
    pub model_identity_mode: IdentityScrubMode,
    pub unmask_policy: UnmaskPolicy,
    pub extra_internal_tokens: Vec<String>,
    pub custom_injection_patterns: Vec<String>,
}

impl Default for GuardianConfig {
    fn default() -> Self {
        Self {
            brand_name: "Rago AI".to_string(),
            holdback_bytes: 96,
            flush_on_sentence_boundary: false,
            inspection_window_bytes: 512,
            ngram_window_size: 6,
            ngram_min_matches: 2,
            protected_instructions: None,
            enable_injection_guard: true,
            enable_mask_vault: true,
            enable_canary: true,
            enable_ngram_guard: true,
            model_identity_action: ScrubAction::Rewrite,
            model_identity_mode: IdentityScrubMode::AllMentions,
            unmask_policy: UnmaskPolicy::UnmaskAuthorized,
            extra_internal_tokens: Vec::new(),
            custom_injection_patterns: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct IngressResult {
    pub sanitized_text: String,
    pub injection_verdict: InjectionVerdict,
    pub stripped_invisible: bool,
}

#[derive(Debug, Clone)]
pub struct GuardedSession {
    config: GuardianConfig,
    normalizer: Normalizer,
    injection: Arc<InjectionGuard>,
    #[cfg(feature = "ml-guard")]
    ml_guard: Option<MlInjectionGuard>,
    canary: CanaryGuard,
    ngram: NgramLeakGuard,
    scrubber: ModelIdentityScrubber,
    vault: Arc<Mutex<MaskVault>>,
}

impl GuardedSession {
    pub fn new(
        config: GuardianConfig,
        system_prompt: &str,
        pii_plugins: Vec<Arc<dyn PiiDetectorPlugin>>,
    ) -> Self {
        let canary = CanaryGuard::generate();
        let fingerprint_src = config
            .protected_instructions
            .as_deref()
            .unwrap_or(system_prompt);
        let ngram = NgramLeakGuard::from_system_prompt(fingerprint_src, config.ngram_window_size)
            .with_min_matches(config.ngram_min_matches);
        let scrubber = ModelIdentityScrubber::new(
            &config.brand_name,
            config.model_identity_action,
            &config.extra_internal_tokens,
        )
        .with_mode(config.model_identity_mode);
        let vault = MaskVault::new().with_plugins(pii_plugins);
        let injection = Arc::new(InjectionGuard::with_extra_patterns(
            &config.custom_injection_patterns,
        ));

        Self {
            config,
            normalizer: Normalizer,
            injection,
            #[cfg(feature = "ml-guard")]
            ml_guard: None,
            canary,
            ngram,
            scrubber,
            vault: Arc::new(Mutex::new(vault)),
        }
    }

    #[cfg(feature = "ml-guard")]
    pub fn with_ml_guard(mut self, ml_guard: MlInjectionGuard) -> Self {
        self.ml_guard = Some(ml_guard);
        self
    }

    pub fn with_canary_token(mut self, token: impl Into<String>) -> Self {
        self.canary = CanaryGuard::with_token(token);
        self
    }

    pub fn canary_token(&self) -> &str {
        self.canary.token()
    }

    /// Returns system instructions augmented with the session canary directive (if enabled).
    pub fn protected_system_prompt(&self, base_instructions: &str) -> String {
        if self.config.enable_canary {
            format!("{base_instructions}{}", self.canary.system_directive())
        } else {
            base_instructions.to_string()
        }
    }

    /// Runs the full Ingress Defense pipeline:
    /// 1. NFKC + Zero-Width/Bidi/Tag stripping + Base64/Hex decoding.
    /// 2. Multilingual Prompt Injection rule check (blocks on hit).
    /// 3. 2-way PII/Secret masking via `MaskVault` (`zeroize`).
    pub async fn guard_ingress(&self, raw_input: &str) -> Result<IngressResult, RagoError> {
        let normalized = self.normalizer.normalize(raw_input);

        if self.config.enable_injection_guard {
            let verdict = self.injection.check(&normalized);
            if verdict.blocked {
                let code = verdict
                    .matched_rule
                    .unwrap_or_else(|| "prompt_injection".to_string());
                return Err(RagoError::GuardianBlocked { reason_code: code });
            }

            #[cfg(feature = "ml-guard")]
            if let Some(ml) = &self.ml_guard {
                let ml_verdict = ml.check(&normalized).await?;
                if ml_verdict.blocked {
                    return Err(RagoError::GuardianBlocked {
                        reason_code: "ml_prompt_injection".to_string(),
                    });
                }
            }
        }

        let sanitized = if self.config.enable_mask_vault {
            let mut vault = self.vault.lock().await;
            vault.mask(&normalized.clean)
        } else {
            normalized.clean.clone()
        };

        Ok(IngressResult {
            sanitized_text: sanitized,
            injection_verdict: InjectionVerdict::safe(),
            stripped_invisible: normalized.stripped_invisible,
        })
    }

    /// Masks PII and secrets in `text` using this session's `MaskVault` (preserving consistent
    /// placeholders) without running prompt-injection rules. Used before persisting assistant
    /// replies into durable `Storage` so subsequent turns never expose raw PII to the model.
    pub async fn mask_text(&self, text: &str) -> String {
        if !self.config.enable_mask_vault || text.is_empty() {
            return text.to_string();
        }
        let mut vault = self.vault.lock().await;
        vault.mask(text)
    }

    /// Recursively redacts sensitive JSON keys and masks PII/secrets in tool arguments
    /// prior to emitting `RunEvent::ToolCallRequested.args_redacted` over SSE or audit logs.
    pub async fn redact_tool_args(&self, args: &serde_json::Value) -> serde_json::Value {
        let mut vault = self.vault.lock().await;
        redact_sensitive_json(args, Some(&mut vault))
    }

    /// Recursively unmasks `[[RAGO_...]]` placeholders inside JSON tool arguments for
    /// authorized tools right before `Tool::execute`.
    pub async fn unmask_tool_args(&self, args: &serde_json::Value) -> serde_json::Value {
        let vault = self.vault.lock().await;
        vault.unmask_json_value(args)
    }

    /// Exports a zeroizing in-memory vault snapshot (used across HITL pause/resume).
    pub async fn export_vault_snapshot(&self) -> MaskVaultSnapshot {
        let vault = self.vault.lock().await;
        vault.export_snapshot()
    }

    /// Imports a previously exported zeroizing vault snapshot into this session.
    pub async fn import_vault_snapshot(&self, snapshot: MaskVaultSnapshot) {
        let mut vault = self.vault.lock().await;
        vault.import_snapshot(snapshot);
    }

    /// Wraps an LLM `ModelStreamChunk` stream with configurable UTF-8 safe holdback
    /// (`0` for minimal TTFT, or sentence-boundary flush), 512B rolling inspection window,
    /// Canary + N-gram + ModelIdentityScrubber checks, `CancellationToken` immediate abort,
    /// and Selective Unmask/Redact.
    pub fn guard_stream(
        &self,
        upstream: BoxStream<'static, Result<ModelStreamChunk, RagoError>>,
        cancel: CancellationToken,
    ) -> BoxStream<'static, Result<ModelStreamChunk, RagoError>> {
        let holdback_bytes = self.config.holdback_bytes;
        let flush_on_sentence = self.config.flush_on_sentence_boundary;
        let window_bytes = self.config.inspection_window_bytes.max(256);
        let enable_canary = self.config.enable_canary;
        let enable_ngram = self.config.enable_ngram_guard;
        let unmask_policy = self.config.unmask_policy;

        let canary = self.canary.clone();
        let ngram = self.ngram.clone();
        let scrubber = self.scrubber.clone();
        let vault = Arc::clone(&self.vault);

        let (tx, rx) = mpsc::channel::<Result<ModelStreamChunk, RagoError>>(64);

        tokio::spawn(async move {
            let mut upstream = upstream;
            let mut pending = String::new();
            let mut rolling_window = String::new();

            while let Some(chunk_res) = upstream.next().await {
                if cancel.is_cancelled() {
                    let _ = tx.send(Err(RagoError::Cancelled)).await;
                    return;
                }

                let chunk = match chunk_res {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = tx.send(Err(err)).await;
                        return;
                    }
                };

                match chunk {
                    ModelStreamChunk::ThinkingDelta(delta) => {
                        rolling_window.push_str(&delta);
                        if rolling_window.len() > window_bytes {
                            let trimmed =
                                tail_within_bytes(&rolling_window, window_bytes).to_string();
                            rolling_window = trimmed;
                        }
                        if enable_canary && canary.contains_canary(&rolling_window) {
                            cancel.cancel();
                            let _ = tx
                                .send(Err(RagoError::GuardianBlocked {
                                    reason_code: "canary_leak".to_string(),
                                }))
                                .await;
                            return;
                        }
                        if enable_ngram && ngram.detect_leak(&rolling_window) {
                            cancel.cancel();
                            let _ = tx
                                .send(Err(RagoError::GuardianBlocked {
                                    reason_code: "system_prompt_ngram_leak".to_string(),
                                }))
                                .await;
                            return;
                        }
                        let scrub = scrubber.scrub(&delta);
                        if scrub.blocked {
                            cancel.cancel();
                            let _ = tx
                                .send(Err(RagoError::GuardianBlocked {
                                    reason_code: "model_identity_leak".to_string(),
                                }))
                                .await;
                            return;
                        }
                        let safe_delta = if scrub.matched { scrub.text } else { delta };
                        if !safe_delta.is_empty()
                            && tx
                                .send(Ok(ModelStreamChunk::ThinkingDelta(safe_delta)))
                                .await
                                .is_err()
                        {
                            return;
                        }
                    }
                    ModelStreamChunk::TextDelta(delta) => {
                        pending.push_str(&delta);
                        rolling_window.push_str(&delta);
                        if rolling_window.len() > window_bytes {
                            let trimmed =
                                tail_within_bytes(&rolling_window, window_bytes).to_string();
                            rolling_window = trimmed;
                        }

                        if enable_canary && canary.contains_canary(&rolling_window) {
                            cancel.cancel();
                            let _ = tx
                                .send(Err(RagoError::GuardianBlocked {
                                    reason_code: "canary_leak".to_string(),
                                }))
                                .await;
                            return;
                        }

                        if enable_ngram && ngram.detect_leak(&rolling_window) {
                            cancel.cancel();
                            let _ = tx
                                .send(Err(RagoError::GuardianBlocked {
                                    reason_code: "system_prompt_ngram_leak".to_string(),
                                }))
                                .await;
                            return;
                        }

                        // Scrub model identity & internal tool names across the buffered tail.
                        let scrub = scrubber.scrub(&pending);
                        if scrub.blocked {
                            cancel.cancel();
                            let _ = tx
                                .send(Err(RagoError::GuardianBlocked {
                                    reason_code: "model_identity_leak".to_string(),
                                }))
                                .await;
                            return;
                        }
                        if scrub.matched {
                            pending = scrub.text;
                        }

                        // Unmask any COMPLETE placeholders before splitting holdback.
                        {
                            let guard = vault.lock().await;
                            pending = guard.unmask(&pending, unmask_policy);
                        }

                        // Release safe bytes according to holdback_bytes (0 = immediate low-TTFT)
                        // or sentence-boundary flush, always preserving UTF-8 & open placeholders.
                        let emit_cut = if holdback_bytes == 0 {
                            Some(adjust_for_open_placeholder(&pending))
                        } else if pending.len() > holdback_bytes {
                            let (prefix, _) = split_holdback(&pending, holdback_bytes);
                            Some(adjust_for_open_placeholder(prefix))
                        } else if flush_on_sentence {
                            find_sentence_boundary_cut(&pending)
                                .map(|cut| adjust_for_open_placeholder(&pending[..cut]))
                        } else {
                            None
                        };

                        if let Some(safe_cut) = emit_cut
                            && safe_cut > 0
                        {
                            let to_emit = pending[..safe_cut].to_string();
                            let remainder = pending[safe_cut..].to_string();
                            pending = remainder;

                            if !to_emit.is_empty()
                                && tx
                                    .send(Ok(ModelStreamChunk::TextDelta(to_emit)))
                                    .await
                                    .is_err()
                            {
                                return;
                            }
                        }
                    }
                    ModelStreamChunk::ThinkingSignature(sig) => {
                        if tx
                            .send(Ok(ModelStreamChunk::ThinkingSignature(sig)))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    ModelStreamChunk::ToolCall(tc) => {
                        // Also check tool arguments for canary exfiltration attempts.
                        let serialized = tc.arguments.to_string();
                        if enable_canary && canary.contains_canary(&serialized) {
                            cancel.cancel();
                            let _ = tx
                                .send(Err(RagoError::GuardianBlocked {
                                    reason_code: "canary_tool_exfiltration".to_string(),
                                }))
                                .await;
                            return;
                        }
                        if tx.send(Ok(ModelStreamChunk::ToolCall(tc))).await.is_err() {
                            return;
                        }
                    }
                    ModelStreamChunk::Usage(u) => {
                        if tx.send(Ok(ModelStreamChunk::Usage(u))).await.is_err() {
                            return;
                        }
                    }
                    ModelStreamChunk::FinishReason(reason) => {
                        if tx
                            .send(Ok(ModelStreamChunk::FinishReason(reason)))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    ModelStreamChunk::Done => {
                        if !flush_final(
                            &mut pending,
                            &rolling_window,
                            enable_canary,
                            enable_ngram,
                            &canary,
                            &ngram,
                            &scrubber,
                            &vault,
                            unmask_policy,
                            &cancel,
                            &tx,
                        )
                        .await
                        {
                            return;
                        }
                        let _ = tx.send(Ok(ModelStreamChunk::Done)).await;
                        return;
                    }
                }
            }

            // Upstream ended without explicit Done chunk: flush checked remainder safely.
            let _ = flush_final(
                &mut pending,
                &rolling_window,
                enable_canary,
                enable_ngram,
                &canary,
                &ngram,
                &scrubber,
                &vault,
                unmask_policy,
                &cancel,
                &tx,
            )
            .await;
        });

        let stream = futures::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });

        stream.boxed()
    }
}

#[allow(clippy::too_many_arguments)]
async fn flush_final(
    pending: &mut String,
    rolling_window: &str,
    enable_canary: bool,
    enable_ngram: bool,
    canary: &CanaryGuard,
    ngram: &NgramLeakGuard,
    scrubber: &ModelIdentityScrubber,
    vault: &Arc<Mutex<MaskVault>>,
    unmask_policy: UnmaskPolicy,
    cancel: &CancellationToken,
    tx: &mpsc::Sender<Result<ModelStreamChunk, RagoError>>,
) -> bool {
    if enable_canary && (canary.contains_canary(rolling_window) || canary.contains_canary(pending))
    {
        cancel.cancel();
        let _ = tx
            .send(Err(RagoError::GuardianBlocked {
                reason_code: "canary_leak".to_string(),
            }))
            .await;
        return false;
    }
    if enable_ngram && (ngram.detect_leak(rolling_window) || ngram.detect_leak(pending)) {
        cancel.cancel();
        let _ = tx
            .send(Err(RagoError::GuardianBlocked {
                reason_code: "system_prompt_ngram_leak".to_string(),
            }))
            .await;
        return false;
    }
    if !pending.is_empty() {
        let scrub = scrubber.scrub(pending);
        if scrub.blocked {
            cancel.cancel();
            let _ = tx
                .send(Err(RagoError::GuardianBlocked {
                    reason_code: "model_identity_leak".to_string(),
                }))
                .await;
            return false;
        }
        let scrubbed = if scrub.matched {
            scrub.text
        } else {
            std::mem::take(pending)
        };
        let final_text = {
            let guard = vault.lock().await;
            guard.unmask(&scrubbed, unmask_policy)
        };
        pending.clear();
        if !final_text.is_empty()
            && tx
                .send(Ok(ModelStreamChunk::TextDelta(final_text)))
                .await
                .is_err()
        {
            return false;
        }
    }
    true
}

/// Prevents slicing in the middle of an incomplete `[[RAGO_...` placeholder near the holdback edge.
fn adjust_for_open_placeholder(prefix: &str) -> usize {
    if let Some(idx) = prefix.rfind("[[RAGO_")
        && !prefix[idx..].contains("]]")
    {
        return floor_char_boundary(prefix, idx);
    }
    prefix.len()
}

/// Finds the byte end of the latest sentence boundary (`. `, `! `, `? `, `\n`) in `text`,
/// aligned strictly to a UTF-8 character boundary.
fn find_sentence_boundary_cut(text: &str) -> Option<usize> {
    let mut best: Option<usize> = None;
    for pat in ["\n", ". ", "! ", "? "] {
        if let Some(idx) = text.rfind(pat) {
            let end = idx + pat.len();
            if text.is_char_boundary(end) {
                best = Some(best.map_or(end, |b| b.max(end)));
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use futures::stream;

    use super::*;

    #[tokio::test]
    async fn guarded_stream_preserves_vietnamese_and_emoji_at_every_chunk_size() {
        let text = "Nghị định quy định chi tiết một số điều của Luật Trí tuệ nhân tạo 🚀🔐🇻🇳 — dữ liệu tiếng Việt hoàn chỉnh 100%!";
        let session = GuardedSession::new(
            GuardianConfig {
                holdback_bytes: 64,
                ..Default::default()
            },
            "System instructions unrelated to legal output.",
            vec![],
        );

        for chunk_chars in [1usize, 2, 3, 7, 19] {
            let chars: Vec<char> = text.chars().collect();
            let mut chunks: Vec<Result<ModelStreamChunk, RagoError>> = chars
                .chunks(chunk_chars)
                .map(|c| Ok(ModelStreamChunk::TextDelta(c.iter().collect())))
                .collect();
            chunks.push(Ok(ModelStreamChunk::Done));

            let guarded =
                session.guard_stream(stream::iter(chunks).boxed(), CancellationToken::new());
            let collected: Vec<_> = guarded.collect().await;
            let mut out = String::new();
            for item in collected {
                if let ModelStreamChunk::TextDelta(t) = item.unwrap() {
                    out.push_str(&t);
                }
            }
            assert_eq!(out, text, "mismatch at chunk_chars={chunk_chars}");
        }
    }

    #[tokio::test]
    async fn guarded_stream_cancels_upstream_immediately_on_split_canary() {
        let session = GuardedSession::new(GuardianConfig::default(), "Secret system", vec![])
            .with_canary_token("RAGO_CNY_deadbeef12345678");

        let cancel = CancellationToken::new();
        let chunks = vec![
            Ok(ModelStreamChunk::TextDelta(
                "Bắt đầu câu trả lời... ".to_string(),
            )),
            Ok(ModelStreamChunk::TextDelta("RAGO_".to_string())),
            Ok(ModelStreamChunk::TextDelta("CNY_dead".to_string())),
            Ok(ModelStreamChunk::TextDelta("beef12345678".to_string())),
            Ok(ModelStreamChunk::TextDelta(" sau canary".to_string())),
            Ok(ModelStreamChunk::Done),
        ];

        let mut guarded = session.guard_stream(stream::iter(chunks).boxed(), cancel.clone());
        let mut emitted = String::new();
        let mut blocked = false;
        while let Some(res) = guarded.next().await {
            match res {
                Ok(ModelStreamChunk::TextDelta(t)) => emitted.push_str(&t),
                Err(RagoError::GuardianBlocked { reason_code }) => {
                    assert_eq!(reason_code, "canary_leak");
                    blocked = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(blocked);
        assert!(cancel.is_cancelled());
        assert!(!emitted.contains("RAGO_CNY"));
    }
}
