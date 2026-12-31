use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use futures::stream::{BoxStream, StreamExt};
use rago_core::{ModelStreamChunk, PiiDetectorPlugin, RagoError};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::injection::{InjectionGuard, InjectionVerdict};
use crate::leak::{
    CanaryGuard, IdentityScrubMode, ModelIdentityScrubber, NgramLeakGuard, ScrubAction,
    remove_public_markers,
};
use crate::mask_vault::{
    DEFAULT_REDACTION_TEXT, MaskVault, MaskVaultSnapshot, UnmaskPolicy, redact_sensitive_json,
};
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
    /// Shown instead of hidden values under `UnmaskPolicy::KeepRedacted` (#138). Voice channels
    /// should use words that sound natural, e.g. `"thông tin đã được ẩn"`.
    pub redaction_text: String,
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
            redaction_text: DEFAULT_REDACTION_TEXT.to_string(),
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
    /// Vault size when it was last read from or written to storage.
    synced_len: Arc<AtomicUsize>,
    /// Storage holds a vault for this session that this process cannot decrypt.
    vault_locked: Arc<AtomicBool>,
}

/// Tells the model what placeholders mean; without it models claim the user never gave the
/// information and ask again (#161). Constant text, so it does not disturb prompt caching.
const PLACEHOLDER_DIRECTIVE: &str = "\n[Privacy placeholders: text like [[RAGO_PII_PHONE_1]] stands for a real detail that was already given and is hidden from you. Treat it as known: do not ask for it again and do not say it is missing or that you cannot access it. When asked to repeat, confirm or use such a detail, write the whole placeholder exactly as it appears; the real value is filled in afterwards.]";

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
            synced_len: Arc::new(AtomicUsize::new(0)),
            vault_locked: Arc::new(AtomicBool::new(false)),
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
        let mut prompt = remove_public_markers(base_instructions);
        if self.config.enable_mask_vault {
            prompt.push_str(PLACEHOLDER_DIRECTIVE);
        }
        if self.config.enable_canary {
            prompt.push_str(&self.canary.system_directive());
        }
        prompt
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

    /// See [`MaskVault::avoid_existing_placeholders`].
    pub async fn avoid_existing_placeholders(&self) {
        self.vault.lock().await.avoid_existing_placeholders();
    }

    /// Marks the stored vault as belonging to another key, so it must not be overwritten.
    pub fn lock_stored_vault(&self) {
        self.vault_locked.store(true, Ordering::Relaxed);
    }

    pub fn is_stored_vault_locked(&self) -> bool {
        self.vault_locked.load(Ordering::Relaxed)
    }

    /// Whether values were masked since the last `mark_vault_saved`.
    pub async fn has_unsaved_values(&self) -> bool {
        self.vault.lock().await.len() > self.synced_len.load(Ordering::Relaxed)
    }

    pub async fn mark_vault_saved(&self) {
        let len = self.vault.lock().await.len();
        self.synced_len.store(len, Ordering::Relaxed);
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
        let egress = EgressText {
            policy: self.config.unmask_policy,
            redaction: self.config.redaction_text.clone(),
        };

        let canary = self.canary.clone();
        let ngram = self.ngram.clone();
        let scrubber = self.scrubber.clone();
        let vault = Arc::clone(&self.vault);

        let (tx, rx) = mpsc::channel::<Result<ModelStreamChunk, RagoError>>(64);

        tokio::spawn(async move {
            let mut upstream = upstream;
            let mut pending = String::new();
            let mut rolling_window = String::new();
            let mut released_tail = String::new();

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

                // Reasoning marks a new content block: release held-back text first so that
                // blocks keep the order the model produced them in.
                if matches!(
                    chunk,
                    ModelStreamChunk::ThinkingDelta(_) | ModelStreamChunk::ThinkingBlock(_)
                ) && !pending.is_empty()
                    && !flush_final(
                        &mut pending,
                        &released_tail,
                        &rolling_window,
                        enable_canary,
                        enable_ngram,
                        &canary,
                        &ngram,
                        &scrubber,
                        &vault,
                        &egress,
                        &cancel,
                        &tx,
                    )
                    .await
                {
                    return;
                }

                match chunk {
                    ModelStreamChunk::ThinkingBlock(block) => {
                        // Replay-only copy; its displayable text already went through the checks
                        // above as `ThinkingDelta`.
                        if tx
                            .send(Ok(ModelStreamChunk::ThinkingBlock(block)))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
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
                        pending = egress.apply(&vault, &released_tail, &pending).await;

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

                        if let Some(cut) = emit_cut
                            && let safe_cut = egress.safe_cut(&pending, cut)
                            && safe_cut > 0
                        {
                            let to_emit = pending[..safe_cut].to_string();
                            let remainder = pending[safe_cut..].to_string();
                            pending = remainder;
                            released_tail.push_str(&to_emit);
                            released_tail = tail_within_bytes(&released_tail, 96).to_string();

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
                            &released_tail,
                            &rolling_window,
                            enable_canary,
                            enable_ngram,
                            &canary,
                            &ngram,
                            &scrubber,
                            &vault,
                            &egress,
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
                &released_tail,
                &rolling_window,
                enable_canary,
                enable_ngram,
                &canary,
                &ngram,
                &scrubber,
                &vault,
                &egress,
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
    released_tail: &str,
    rolling_window: &str,
    enable_canary: bool,
    enable_ngram: bool,
    canary: &CanaryGuard,
    ngram: &NgramLeakGuard,
    scrubber: &ModelIdentityScrubber,
    vault: &Arc<Mutex<MaskVault>>,
    egress: &EgressText,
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
        let final_text = egress.apply(vault, released_tail, &scrubbed).await;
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

/// Turns model output into what the caller may see.
struct EgressText {
    policy: UnmaskPolicy,
    redaction: String,
}

impl EgressText {
    async fn apply(&self, vault: &Mutex<MaskVault>, released_tail: &str, text: &str) -> String {
        let guard = vault.lock().await;
        match self.policy {
            UnmaskPolicy::UnmaskAuthorized => guard.unmask(text, self.policy),
            UnmaskPolicy::KeepRedacted => guard.redact(released_tail, text, &self.redaction),
        }
    }

    /// Moves `cut` back so that a value which may still be growing (a phone number, an e-mail, a
    /// number spelled out in words) is judged as a whole instead of leaking piece by piece (#138).
    fn safe_cut(&self, pending: &str, cut: usize) -> usize {
        const MAX_VALUE_BYTES: usize = 96;
        if self.policy != UnmaskPolicy::KeepRedacted {
            return cut;
        }
        let floor = cut.saturating_sub(MAX_VALUE_BYTES);
        let mut start = cut;
        // The word touching the cut is always incomplete until whitespace follows it.
        let mut touching = true;
        for (idx, word) in split_words_rev(&pending[..cut]) {
            let at_edge = std::mem::take(&mut touching) && idx + word.len() == cut;
            if idx < floor || !(at_edge || may_be_part_of_value(word)) {
                break;
            }
            start = idx;
        }
        start
    }
}

/// Yields `(byte offset, word)` from the last word to the first.
fn split_words_rev(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.rsplit(char::is_whitespace)
        .filter(|w| !w.is_empty())
        .map(move |w| (w.as_ptr() as usize - text.as_ptr() as usize, w))
}

fn may_be_part_of_value(word: &str) -> bool {
    const SPOKEN_DIGITS: &[&str] = &[
        "không", "một", "mốt", "hai", "ba", "bốn", "tư", "năm", "lăm", "sáu", "bảy", "bẩy", "tám",
        "chín",
    ];
    word.contains(|c: char| c.is_ascii_digit() || c == '@')
        || SPOKEN_DIGITS.contains(
            &word
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
                .as_str(),
        )
}

/// Prevents slicing in the middle of an incomplete `[[RAGO_...` placeholder near the holdback edge.
fn adjust_for_open_placeholder(prefix: &str) -> usize {
    if let Some(idx) = prefix.rfind("[[")
        && !prefix[idx..].contains("]]")
        && ("[[RAGO_".starts_with(&prefix[idx..]) || prefix[idx..].starts_with("[[RAGO_"))
    {
        return floor_char_boundary(prefix, idx);
    }
    if prefix.ends_with('[') {
        return prefix.len() - 1;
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

    async fn redacted(answer: &str, holdback_bytes: usize, chunk_chars: usize) -> String {
        let session = GuardedSession::new(
            GuardianConfig {
                holdback_bytes,
                unmask_policy: UnmaskPolicy::KeepRedacted,
                redaction_text: "***".to_string(),
                ..Default::default()
            },
            "System",
            vec![],
        );
        let chars: Vec<char> = answer.chars().collect();
        let mut chunks: Vec<Result<ModelStreamChunk, RagoError>> = chars
            .chunks(chunk_chars)
            .map(|c| Ok(ModelStreamChunk::TextDelta(c.iter().collect())))
            .collect();
        chunks.push(Ok(ModelStreamChunk::Done));
        let mut out = String::new();
        let mut guarded =
            session.guard_stream(stream::iter(chunks).boxed(), CancellationToken::new());
        while let Some(item) = guarded.next().await {
            if let ModelStreamChunk::TextDelta(t) = item.unwrap() {
                out.push_str(&t);
            }
        }
        out
    }

    #[tokio::test]
    async fn keep_redacted_hides_new_pii_at_every_chunk_size_and_holdback() {
        let answer = "Anh Nam: 0987 654 321, email nam.tran@x.vn, mã [[RAGO_PII_PHONE_1]]. Còn 12 đơn, giá 45.000 đồng ạ.";
        for holdback in [0, 16, 96] {
            for step in [1, 2, 3, 5, 11, 200] {
                assert_eq!(
                    redacted(answer, holdback, step).await,
                    "Anh Nam: ***, email ***, mã ***. Còn 12 đơn, giá 45.000 đồng ạ.",
                    "holdback={holdback} step={step}"
                );
            }
        }
    }

    #[tokio::test]
    async fn placeholders_split_across_chunks_never_leak_with_zero_holdback() {
        let session = GuardedSession::new(
            GuardianConfig {
                holdback_bytes: 0,
                ..Default::default()
            },
            "System",
            vec![],
        );
        session.guard_ingress("số em 0912345678").await.unwrap();
        let mut chunks: Vec<Result<ModelStreamChunk, RagoError>> = "Số [[RAGO_PII_PHONE_1]] ạ [1]"
            .chars()
            .map(|c| Ok(ModelStreamChunk::TextDelta(c.to_string())))
            .collect();
        chunks.push(Ok(ModelStreamChunk::Done));
        let mut out = String::new();
        let mut guarded =
            session.guard_stream(stream::iter(chunks).boxed(), CancellationToken::new());
        while let Some(item) = guarded.next().await {
            if let ModelStreamChunk::TextDelta(t) = item.unwrap() {
                out.push_str(&t);
            }
        }
        assert_eq!(out, "Số 0912345678 ạ [1]");
    }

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
