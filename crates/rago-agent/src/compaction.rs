use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{ContentPart, Message, Model, ModelRequest, ModelSpec, RagoError, Role};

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

/// Default compactor. It leaves the conversation alone until the estimate exceeds
/// `max_context_tokens`, then stops at the first step that makes it fit (#145):
/// 1. Shrink large tool results that belong to earlier questions.
/// 2. Shrink the oldest tool results of the current question, one at a time.
/// 3. Drop the middle of the conversation, keeping the opening message, the current question and
///    the most recent `keep_recent_messages`.
///
/// `with_tool_result_pruning` switches step 1 to eager mode, which trades answer quality for fewer
/// prompt tokens.
#[derive(Debug, Clone, Copy)]
pub struct SlidingWindowCompactor {
    pub max_context_tokens: usize,
    pub keep_recent_messages: usize,
    pub prune_protect_recent_messages: usize,
    pub tool_result_prune_threshold_bytes: usize,
    pub tool_result_prune_preview_bytes: usize,
    /// Shrinks every large result older than `prune_protect_recent_messages` on each turn, even
    /// when the conversation fits and even if the current question still needs it.
    pub eager_tool_result_pruning: bool,
}

impl Default for SlidingWindowCompactor {
    fn default() -> Self {
        Self {
            max_context_tokens: 24_000,
            keep_recent_messages: 12,
            prune_protect_recent_messages: DEFAULT_PRUNE_PROTECT_RECENT_MESSAGES,
            tool_result_prune_threshold_bytes: DEFAULT_TOOL_PRUNE_THRESHOLD_BYTES,
            tool_result_prune_preview_bytes: DEFAULT_TOOL_PRUNE_PREVIEW_BYTES,
            eager_tool_result_pruning: false,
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

    /// Enables eager pruning. See [`Self::eager_tool_result_pruning`].
    pub fn with_tool_result_pruning(
        mut self,
        protect_recent_messages: usize,
        threshold_bytes: usize,
        preview_bytes: usize,
    ) -> Self {
        self.prune_protect_recent_messages = protect_recent_messages;
        self.tool_result_prune_threshold_bytes = threshold_bytes;
        self.tool_result_prune_preview_bytes = preview_bytes;
        self.eager_tool_result_pruning = true;
        self
    }

    /// Sizes the limit for a model with `context_window_tokens` set: the window minus the room its
    /// answer needs, minus `prompt_tokens` (instructions and tool schemas), minus 10% because token
    /// counts are estimates (#151). Returns `None` when the window is not configured.
    pub fn for_model(model: &ModelSpec, prompt_tokens: usize) -> Option<Self> {
        const MIN_CONTEXT_TOKENS: usize = 1_024;
        let window = usize::try_from(model.context_window_tokens?).unwrap_or(usize::MAX);
        let answer = model.max_output_tokens.map_or_else(
            || (window / 4).min(8_192),
            |n| usize::try_from(n).unwrap_or(usize::MAX),
        );
        let usable = window.saturating_sub(answer).saturating_sub(prompt_tokens);
        Some(Self {
            max_context_tokens: (usable - usable / 10).max(MIN_CONTEXT_TOKENS),
            ..Self::default()
        })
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
                        ContentPart::RedactedThinking { data } => data.len(),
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
        let protected_from = messages
            .len()
            .saturating_sub(self.prune_protect_recent_messages);
        if self.eager_tool_result_pruning {
            for msg in &mut messages[..protected_from] {
                self.prune_message(msg);
            }
            return;
        }
        let mut excess = Self::estimate_tokens(messages).saturating_sub(self.max_context_tokens);
        if excess == 0 {
            return;
        }
        let question = last_user_index(messages).unwrap_or(0);
        for msg in &mut messages[..question] {
            excess = excess.saturating_sub(self.prune_message(msg));
        }
        for msg in &mut messages[question.min(protected_from)..protected_from] {
            if excess == 0 {
                return;
            }
            excess = excess.saturating_sub(self.prune_message(msg));
        }
    }

    /// Shrinks the large tool results of one message and returns the estimated tokens saved.
    fn prune_message(&self, msg: &mut Message) -> usize {
        let mut saved_chars = 0usize;
        for part in &mut msg.content {
            if let ContentPart::ToolResult { output, .. } = part
                && output.len() > self.tool_result_prune_threshold_bytes
                && !output.ends_with("tokens]")
            {
                let chars_before = output.chars().count();
                let cut = floor_char_boundary(output, self.tool_result_prune_preview_bytes);
                let omitted = output.len().saturating_sub(cut);
                *output = format!(
                    "{}\n[... pruned {omitted} bytes from earlier tool result to save context tokens]",
                    &output[..cut]
                );
                saved_chars += chars_before.saturating_sub(output.chars().count());
            }
        }
        saved_chars / 3
    }

    /// Replaces the middle of the conversation with `summary`, never losing the current question.
    fn drop_middle(messages: &mut Vec<Message>, drop_end: usize, summary: Message) {
        let mut kept = vec![summary];
        if let Some(question) = last_user_index(messages)
            && (1..drop_end).contains(&question)
        {
            kept.push(messages[question].clone());
        }
        messages.splice(1..drop_end, kept);
        normalize_tool_history(messages);
    }
}

/// Keeps the last `turns` questions together with everything that followed them (#137).
pub(crate) fn keep_last_turns(messages: &mut Vec<Message>, turns: usize) {
    if turns == 0 {
        messages.clear();
        return;
    }
    let start = messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, m)| m.role == Role::User)
        .nth(turns - 1)
        .map_or(0, |(idx, _)| idx);
    messages.drain(..start);
}

fn last_user_index(messages: &[Message]) -> Option<usize> {
    messages.iter().rposition(|m| m.role == Role::User)
}

impl ContextCompactor for SlidingWindowCompactor {
    fn compact(&self, messages: &mut Vec<Message>) {
        self.prune_stale_tool_results(messages);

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
        Self::drop_middle(messages, drop_end, summary_msg);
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
                SlidingWindowCompactor::drop_middle(messages, drop_end, summary_msg);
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
    use rago_core::ToolCallRequest;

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

    fn tool_turn(i: usize, output: &str) -> [Message; 2] {
        let id = format!("c{i}");
        [
            Message::assistant_with_parts(vec![ContentPart::ToolCall(ToolCallRequest {
                call_id: id.clone(),
                name: "q".into(),
                arguments: serde_json::json!({}),
            })]),
            Message::tool_result(id, output, false),
        ]
    }

    #[test]
    fn results_the_current_question_needs_survive_while_there_is_room() {
        let data = "x".repeat(3_000);
        let mut msgs = vec![Message::user("so sánh")];
        (0..5).for_each(|i| msgs.extend(tool_turn(i, &data)));
        let before = msgs.clone();
        SlidingWindowCompactor::default().compact(&mut msgs);
        assert_eq!(msgs, before);
    }

    #[test]
    fn earlier_questions_are_pruned_before_the_current_one() {
        let data = "x".repeat(3_000);
        let mut msgs = vec![Message::user("câu cũ")];
        (0..3).for_each(|i| msgs.extend(tool_turn(i, &data)));
        msgs.push(Message::user("câu mới"));
        (3..6).for_each(|i| msgs.extend(tool_turn(i, &data)));
        let full = |m: &[Message]| format!("{m:?}").matches(&data).count();

        // Old results are enough to get under the limit.
        let mut fits = msgs.clone();
        SlidingWindowCompactor::new(4_000, 12).compact(&mut fits);
        assert_eq!(full(&fits), 3);

        // Not enough: the oldest result of the current question goes too, the latest stay.
        SlidingWindowCompactor::new(2_600, 12).compact(&mut msgs);
        assert_eq!(full(&msgs), 2);
    }

    #[test]
    fn the_current_question_is_never_dropped() {
        let mut msgs = vec![Message::user("câu cũ"), Message::assistant("ok")];
        msgs.push(Message::user("CÂU ĐANG HỎI"));
        (0..12).for_each(|i| msgs.extend(tool_turn(i, &"y".repeat(400))));
        SlidingWindowCompactor::new(500, 6).compact(&mut msgs);
        assert!(msgs.len() < 12);
        assert!(msgs.iter().any(|m| m.text_content() == "CÂU ĐANG HỎI"));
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
