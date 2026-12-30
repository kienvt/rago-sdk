use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{ContentPart, Message, Model, ModelRequest, RagoError, Role};

/// Default threshold (bytes) above which stale tool results are pruned to save prompt tokens.
pub const DEFAULT_TOOL_PRUNE_THRESHOLD_BYTES: usize = 512;
/// Default UTF-8 preview prefix (bytes) preserved when pruning a stale tool result.
pub const DEFAULT_TOOL_PRUNE_PREVIEW_BYTES: usize = 160;
/// Default number of most-recent messages whose tool results remain unpruned.
pub const DEFAULT_PRUNE_PROTECT_RECENT_MESSAGES: usize = 4;

/// Strategy for compacting conversation history when approaching the model context window.
pub trait ContextCompactor: Send + Sync {
    fn compact(&self, messages: &mut Vec<Message>);
}

/// Asynchronous context compaction strategy (e.g., LLM-powered history summarization).
#[async_trait]
pub trait AsyncContextCompactor: Send + Sync {
    async fn compact_async(&self, messages: &mut Vec<Message>) -> Result<(), RagoError>;
}

/// Normalizes a conversation message sequence before sending it to an LLM so tool-call pairs
/// are ALWAYS structurally valid (#57, #61):
///
/// 1. Drops orphaned `ContentPart::ToolResult` parts whose `call_id` does not match an active
///    preceding `Assistant` `ContentPart::ToolCall` (e.g., after sliding-window compaction or
///    `Storage::list_messages(limit)` cutting mid-turn).
/// 2. Synthesizes a placeholder error `Message::tool_result(...)` for any unresolved `ToolCall`
///    before a subsequent non-`Tool` message or at the tail of the message history (e.g., when
///    the user sends a follow-up message while an earlier run is paused for approval).
pub fn normalize_tool_history(messages: &mut Vec<Message>) {
    let mut normalized: Vec<Message> = Vec::with_capacity(messages.len());
    let mut pending_call_ids: Vec<String> = Vec::new();
    let mut seen_pending: HashSet<String> = HashSet::new();

    let flush_missing_results =
        |out: &mut Vec<Message>, pending: &mut Vec<String>, seen: &mut HashSet<String>| {
            for missing_id in pending.drain(..) {
                seen.remove(&missing_id);
                out.push(Message::tool_result(
                    missing_id,
                    "[Tool execution did not complete before the next turn]",
                    true,
                ));
            }
        };

    for msg in messages.drain(..) {
        match msg.role {
            Role::Tool => {
                let mut kept_parts = Vec::with_capacity(msg.content.len());
                for part in msg.content {
                    match part {
                        ContentPart::ToolResult {
                            call_id,
                            output,
                            is_error,
                        } => {
                            if seen_pending.remove(&call_id) {
                                pending_call_ids.retain(|id| id != &call_id);
                                kept_parts.push(ContentPart::ToolResult {
                                    call_id,
                                    output,
                                    is_error,
                                });
                            }
                        }
                        other => {
                            if !pending_call_ids.is_empty() {
                                kept_parts.push(other);
                            }
                        }
                    }
                }
                if !kept_parts.is_empty() {
                    normalized.push(Message {
                        role: Role::Tool,
                        content: kept_parts,
                        timestamp: msg.timestamp,
                    });
                }
            }
            Role::Assistant => {
                if !pending_call_ids.is_empty() {
                    flush_missing_results(
                        &mut normalized,
                        &mut pending_call_ids,
                        &mut seen_pending,
                    );
                }
                for part in &msg.content {
                    if let ContentPart::ToolCall(tc) = part
                        && seen_pending.insert(tc.call_id.clone())
                    {
                        pending_call_ids.push(tc.call_id.clone());
                    }
                }
                normalized.push(msg);
            }
            _ => {
                if !pending_call_ids.is_empty() {
                    flush_missing_results(
                        &mut normalized,
                        &mut pending_call_ids,
                        &mut seen_pending,
                    );
                }
                normalized.push(msg);
            }
        }
    }

    if !pending_call_ids.is_empty() {
        flush_missing_results(&mut normalized, &mut pending_call_ids, &mut seen_pending);
    }

    *messages = normalized;
}

/// Adjusts a compaction cut index so we do not start the retained suffix with an orphaned
/// `Role::Tool` message whose owning `Assistant` `ToolCall` was dropped (#57).
fn align_compaction_cut(messages: &[Message], mut drop_end: usize) -> usize {
    while drop_end < messages.len() && messages[drop_end].role == Role::Tool {
        drop_end += 1;
    }
    drop_end
}

/// UTF-8 safe floor char boundary helper (never splits multi-byte Vietnamese diacritics or emoji).
pub(crate) fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut i = max_bytes;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Default token-lean compactor combining two passes:
/// 1. **Stale Tool-Result Pruning:** shrinks large `ToolResult` payloads older than
///    `prune_protect_recent_messages` to a compact UTF-8 preview, saving 40–70% prompt tokens
///    in multi-turn tool loops even before hitting the full context limit.
/// 2. **Sliding-Window Compaction:** when estimated tokens still exceed `max_context_tokens`,
///    preserves the opening user message and the most recent `keep_recent_messages`.
#[derive(Debug, Clone, Copy)]
pub struct SlidingWindowCompactor {
    pub max_context_tokens: usize,
    pub keep_recent_messages: usize,
    pub prune_protect_recent_messages: usize,
    pub tool_result_prune_threshold_bytes: usize,
    pub tool_result_prune_preview_bytes: usize,
}

impl Default for SlidingWindowCompactor {
    fn default() -> Self {
        Self {
            max_context_tokens: 24_000,
            keep_recent_messages: 12,
            prune_protect_recent_messages: DEFAULT_PRUNE_PROTECT_RECENT_MESSAGES,
            tool_result_prune_threshold_bytes: DEFAULT_TOOL_PRUNE_THRESHOLD_BYTES,
            tool_result_prune_preview_bytes: DEFAULT_TOOL_PRUNE_PREVIEW_BYTES,
        }
    }
}

impl SlidingWindowCompactor {
    pub fn new(max_context_tokens: usize, keep_recent_messages: usize) -> Self {
        Self {
            max_context_tokens,
            keep_recent_messages,
            ..Self::default()
        }
    }

    pub fn with_tool_result_pruning(
        mut self,
        protect_recent_messages: usize,
        threshold_bytes: usize,
        preview_bytes: usize,
    ) -> Self {
        self.prune_protect_recent_messages = protect_recent_messages;
        self.tool_result_prune_threshold_bytes = threshold_bytes;
        self.tool_result_prune_preview_bytes = preview_bytes;
        self
    }

    pub fn estimate_tokens(messages: &[Message]) -> usize {
        // Conservative ~3 chars/token estimate that accounts for multi-byte Vietnamese diacritics.
        let total_chars: usize = messages
            .iter()
            .map(|m| {
                m.content
                    .iter()
                    .map(|p| match p {
                        ContentPart::Text { text } | ContentPart::Thinking { text, .. } => {
                            text.chars().count()
                        }
                        ContentPart::Image { .. } => 256,
                        ContentPart::File { filename, .. } => filename.chars().count() + 128,
                        ContentPart::ToolCall(tc) => {
                            tc.name.len() + tc.arguments.to_string().chars().count()
                        }
                        ContentPart::ToolResult { output, .. } => output.chars().count(),
                    })
                    .sum::<usize>()
                    + 8
            })
            .sum();
        total_chars.div_ceil(3)
    }

    fn prune_stale_tool_results(&self, messages: &mut [Message]) {
        if self.tool_result_prune_threshold_bytes == 0 {
            return;
        }
        let cutoff = messages
            .len()
            .saturating_sub(self.prune_protect_recent_messages);
        if cutoff == 0 {
            return;
        }
        for msg in &mut messages[..cutoff] {
            for part in &mut msg.content {
                if let ContentPart::ToolResult { output, .. } = part
                    && output.len() > self.tool_result_prune_threshold_bytes
                    && !output.ends_with("tokens]")
                {
                    let original_bytes = output.len();
                    let cut = floor_char_boundary(output, self.tool_result_prune_preview_bytes);
                    let preview = &output[..cut];
                    let omitted = original_bytes.saturating_sub(cut);
                    *output = format!(
                        "{preview}\n[... pruned {omitted} bytes from earlier tool result to save context tokens]"
                    );
                }
            }
        }
    }
}

impl ContextCompactor for SlidingWindowCompactor {
    fn compact(&self, messages: &mut Vec<Message>) {
        // Pass 1: Prune stale, oversized ToolResult payloads first (works even on short histories).
        self.prune_stale_tool_results(messages);

        // Pass 2: Sliding-window drop if estimated tokens still exceed context budget.
        if messages.len() <= self.keep_recent_messages + 1 {
            return;
        }
        if Self::estimate_tokens(messages) <= self.max_context_tokens {
            return;
        }

        let total = messages.len();
        let drop_end =
            align_compaction_cut(messages, total.saturating_sub(self.keep_recent_messages));
        if drop_end <= 1 {
            normalize_tool_history(messages);
            return;
        }

        let dropped_count = drop_end - 1;
        let summary_msg = Message::assistant(format!(
            "[Context compacted: {dropped_count} earlier messages omitted to stay within context window.]"
        ));
        messages.splice(1..drop_end, std::iter::once(summary_msg));
        normalize_tool_history(messages);
    }
}

/// LLM-backed context compactor that summarizes older conversation turns instead of dropping them.
///
/// First runs `SlidingWindowCompactor`'s stale tool-result pruning; if tokens still exceed
/// `max_context_tokens`, invokes `summarizer_model` to produce a dense structured summary of
/// dropped turns. Automatically falls back to `SlidingWindowCompactor` if the summarizer fails.
#[derive(Clone)]
pub struct LlmSummarizationCompactor {
    summarizer: Arc<dyn Model>,
    fallback: SlidingWindowCompactor,
    summary_prompt: String,
    max_summary_tokens: u32,
}

impl LlmSummarizationCompactor {
    pub fn new(summarizer: Arc<dyn Model>, max_context_tokens: usize, keep_recent: usize) -> Self {
        Self {
            summarizer,
            fallback: SlidingWindowCompactor::new(max_context_tokens, keep_recent),
            summary_prompt: "Summarize the earlier conversation turns concisely, preserving key facts, decisions, file paths, identifiers, and user constraints. Respond in the same language as the conversation."
                .to_string(),
            max_summary_tokens: 512,
        }
    }

    pub fn with_summary_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.summary_prompt = prompt.into();
        self
    }

    pub fn with_max_summary_tokens(mut self, max_tokens: u32) -> Self {
        self.max_summary_tokens = max_tokens;
        self
    }
}

#[async_trait]
impl AsyncContextCompactor for LlmSummarizationCompactor {
    async fn compact_async(&self, messages: &mut Vec<Message>) -> Result<(), RagoError> {
        self.fallback.prune_stale_tool_results(messages);

        if messages.len() <= self.fallback.keep_recent_messages + 1 {
            return Ok(());
        }
        if SlidingWindowCompactor::estimate_tokens(messages) <= self.fallback.max_context_tokens {
            return Ok(());
        }

        let total = messages.len();
        let drop_end = align_compaction_cut(
            messages,
            total.saturating_sub(self.fallback.keep_recent_messages),
        );
        if drop_end <= 1 {
            normalize_tool_history(messages);
            return Ok(());
        }

        let mut transcript = String::new();
        for msg in &messages[1..drop_end] {
            let text = msg.text_content();
            if !text.trim().is_empty() {
                transcript.push_str(&format!("{:?}: {}\n", msg.role, text.trim()));
            }
        }
        if transcript.is_empty() {
            self.fallback.compact(messages);
            return Ok(());
        }

        let req = ModelRequest {
            model_id: self.summarizer.model_id().to_string(),
            instructions: Some(self.summary_prompt.clone()),
            messages: vec![Message::user(transcript)],
            temperature: Some(0.1),
            max_output_tokens: Some(self.max_summary_tokens),
            ..Default::default()
        };

        match self.summarizer.generate(req).await {
            Ok(resp) if !resp.text.trim().is_empty() => {
                let summary_msg = Message::assistant(format!(
                    "[Summary of {} earlier messages]\n{}",
                    drop_end - 1,
                    resp.text.trim()
                ));
                messages.splice(1..drop_end, std::iter::once(summary_msg));
                normalize_tool_history(messages);
            }
            _ => {
                self.fallback.compact(messages);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliding_window_compacts_when_over_budget() {
        let compactor = SlidingWindowCompactor::new(20, 2);
        let mut msgs: Vec<Message> = (0..6)
            .map(|i| Message::user(format!("Tin nhắn dài số {i} có nhiều ký tự tiếng Việt")))
            .collect();

        compactor.compact(&mut msgs);
        assert_eq!(msgs.len(), 4); // first + summary + 2 recent
        assert!(msgs[1].text_content().contains("Context compacted"));
    }

    #[test]
    fn prunes_stale_vietnamese_tool_results_while_preserving_recent_ones() {
        let compactor = SlidingWindowCompactor::default().with_tool_result_pruning(2, 100, 40);
        let huge_vn = "Báo cáo chi tiết kiểm toán văn bản tiếng Việt 🚀 ".repeat(40);
        let recent_vn = "Kết quả tool gần nhất cần giữ nguyên vẹn để LLM trả lời 🚀 ".repeat(10);

        let mut msgs = vec![
            Message::user("Phân tích giúp tôi"),
            Message::tool_result("c1", huge_vn.clone(), false),
            Message::assistant("Đã đọc xong báo cáo 1"),
            Message::tool_result("c2", recent_vn.clone(), false),
        ];

        let before = SlidingWindowCompactor::estimate_tokens(&msgs);
        compactor.compact(&mut msgs);
        let after = SlidingWindowCompactor::estimate_tokens(&msgs);

        // Token count drops sharply even though messages.len() == 4 (< keep_recent_messages)!
        assert!(
            after < before / 2,
            "expected >50% token reduction, before={before}, after={after}"
        );
        // Old tool result was pruned cleanly on UTF-8 boundary.
        match &msgs[1].content[0] {
            ContentPart::ToolResult { output, .. } => {
                assert!(output.contains("pruned"));
                assert!(output.len() < 200);
            }
            _ => panic!("expected ToolResult"),
        }
        // Recent tool result (within last 2 messages) stayed 100% intact.
        match &msgs[3].content[0] {
            ContentPart::ToolResult { output, .. } => assert_eq!(output, &recent_vn),
            _ => panic!("expected ToolResult"),
        }
    }
}
