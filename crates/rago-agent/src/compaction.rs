use rago_core::{ContentPart, Message};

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
                        ContentPart::Text { text } => text.chars().count(),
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
        let drop_end = total.saturating_sub(self.keep_recent_messages);
        if drop_end <= 1 {
            return;
        }

        let dropped_count = drop_end - 1;
        let summary_msg = Message::assistant(format!(
            "[Context compacted: {dropped_count} earlier messages omitted to stay within context window.]"
        ));
        messages.splice(1..drop_end, std::iter::once(summary_msg));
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
