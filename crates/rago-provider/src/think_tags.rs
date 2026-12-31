use rago_core::ModelStreamChunk;

const OPEN: &str = "<think>";
const CLOSE: &str = "</think>";

/// How an OpenAI-compatible backend mixes reasoning into `content` (#131).
///
/// Backends that return reasoning in a separate `reasoning_content` field need no configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThinkTagMode {
    /// Splits a leading `<think>…</think>` block out of the answer and drops a stray `</think>`.
    #[default]
    Auto,
    /// The chat template already opened the block, so output starts inside it and only `</think>`
    /// is ever sent. Text is withheld from the answer until that tag arrives; if the stream ends
    /// without it, the whole text is returned as the answer.
    ImplicitOpen,
    /// Passes `content` through untouched.
    Off,
}

/// Incremental splitter that tolerates tags cut at any byte across stream chunks.
#[derive(Debug)]
pub(crate) struct ThinkTagSplitter {
    mode: ThinkTagMode,
    inside: bool,
    /// Nothing but whitespace has been seen since the start of the answer.
    at_start: bool,
    /// Trims the blank lines models put between `</think>` and the answer.
    trim_answer: bool,
    closed: bool,
    carry: String,
    /// Reasoning seen in `ImplicitOpen` mode before any `</think>` proves it was reasoning.
    unconfirmed: String,
}

impl ThinkTagSplitter {
    pub(crate) fn new(mode: ThinkTagMode) -> Self {
        Self {
            mode,
            inside: mode == ThinkTagMode::ImplicitOpen,
            at_start: true,
            trim_answer: false,
            closed: false,
            carry: String::new(),
            unconfirmed: String::new(),
        }
    }

    /// The backend sent reasoning through its own field, so `content` holds only the answer.
    pub(crate) fn saw_native_reasoning(&mut self) {
        if self.mode == ThinkTagMode::ImplicitOpen && self.unconfirmed.is_empty() {
            self.inside = false;
        }
    }

    pub(crate) fn push(&mut self, delta: &str) -> Vec<ModelStreamChunk> {
        if self.mode == ThinkTagMode::Off {
            return vec![ModelStreamChunk::TextDelta(delta.to_string())];
        }
        let mut out = Vec::new();
        let mut buf = std::mem::take(&mut self.carry);
        buf.push_str(delta);
        loop {
            // An opening tag only counts before the answer starts, so prose about `<think>` survives.
            let lead = buf.len() - buf.trim_start().len();
            if self.at_start && !self.closed && buf[lead..].starts_with(OPEN) {
                buf.drain(..lead + OPEN.len());
                self.inside = true;
                self.at_start = false;
                continue;
            }
            if !self.closed
                && let Some(idx) = buf.find(CLOSE)
            {
                let rest = buf.split_off(idx + CLOSE.len());
                buf.truncate(idx);
                self.emit(&buf, &mut out);
                buf = rest;
                self.closed = true;
                self.inside = false;
                self.unconfirmed.clear();
                self.trim_answer = true;
                continue;
            }
            break;
        }
        let keep = if self.closed {
            0
        } else {
            let open_tail = if self.at_start && buf.trim_start().len() < OPEN.len() {
                partial_tag_len(buf.trim_start(), OPEN)
            } else {
                0
            };
            open_tail.max(partial_tag_len(&buf, CLOSE))
        };
        self.carry = buf.split_off(buf.len() - keep);
        self.emit(&buf, &mut out);
        out
    }

    pub(crate) fn finish(&mut self) -> Vec<ModelStreamChunk> {
        let mut out = Vec::new();
        let rest = std::mem::take(&mut self.carry);
        self.emit(&rest, &mut out);
        if !self.unconfirmed.is_empty() {
            out.push(ModelStreamChunk::TextDelta(std::mem::take(
                &mut self.unconfirmed,
            )));
        }
        out
    }

    fn emit(&mut self, text: &str, out: &mut Vec<ModelStreamChunk>) {
        if self.inside {
            if text.is_empty() {
                return;
            }
            if self.mode == ThinkTagMode::ImplicitOpen {
                self.unconfirmed.push_str(text);
            }
            out.push(ModelStreamChunk::ThinkingDelta(text.to_string()));
            return;
        }
        let text = if self.trim_answer {
            text.trim_start()
        } else {
            text
        };
        if text.is_empty() {
            return;
        }
        if !text.trim().is_empty() {
            self.at_start = false;
            self.trim_answer = false;
        }
        out.push(ModelStreamChunk::TextDelta(text.to_string()));
    }
}

/// Splits a complete, non-streamed answer into `(reasoning, answer)`.
pub(crate) fn split_think_tags(mode: ThinkTagMode, text: &str) -> (String, String) {
    // With the full text at hand a lone `</think>` identifies everything before it as reasoning.
    let mode = if mode == ThinkTagMode::Auto
        && text.contains(CLOSE)
        && !text[..text.find(CLOSE).unwrap_or(0)].contains(OPEN)
    {
        ThinkTagMode::ImplicitOpen
    } else {
        mode
    };
    let mut splitter = ThinkTagSplitter::new(mode);
    let mut chunks = splitter.push(text);
    let confirmed = splitter.unconfirmed.is_empty();
    chunks.extend(splitter.finish());
    let (mut reasoning, mut answer) = (String::new(), String::new());
    for chunk in chunks {
        match chunk {
            ModelStreamChunk::ThinkingDelta(t) if confirmed => reasoning.push_str(&t),
            ModelStreamChunk::TextDelta(t) => answer.push_str(&t),
            _ => {}
        }
    }
    (reasoning, answer)
}

/// Length of the longest suffix of `text` that could still grow into `tag`.
fn partial_tag_len(text: &str, tag: &str) -> usize {
    (1..tag.len())
        .rev()
        .find(|&n| text.ends_with(&tag[..n]))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(mode: ThinkTagMode, text: &str, step: usize) -> (String, String) {
        let mut s = ThinkTagSplitter::new(mode);
        let chars: Vec<char> = text.chars().collect();
        let mut chunks = Vec::new();
        for c in chars.chunks(step) {
            chunks.extend(s.push(&c.iter().collect::<String>()));
        }
        chunks.extend(s.finish());
        let (mut th, mut tx) = (String::new(), String::new());
        for c in chunks {
            match c {
                ModelStreamChunk::ThinkingDelta(t) => th.push_str(&t),
                ModelStreamChunk::TextDelta(t) => tx.push_str(&t),
                _ => {}
            }
        }
        (th, tx)
    }

    #[test]
    fn splits_tags_at_every_chunk_size() {
        for step in 1..12 {
            let p = |a: &str, b: &str| (a.to_string(), b.to_string());
            let auto = ThinkTagMode::Auto;
            let implicit = ThinkTagMode::ImplicitOpen;
            assert_eq!(
                run(auto, "<think>nghĩ</think>\n\nĐáp án", step),
                p("nghĩ", "Đáp án")
            );
            assert_eq!(run(auto, "Đáp án a < b", step), p("", "Đáp án a < b"));
            assert_eq!(
                run(auto, "Thẻ <think> dùng để nghĩ", step),
                p("", "Thẻ <think> dùng để nghĩ")
            );
            assert_eq!(
                run(implicit, "nghĩ</think>\n\nĐáp án", step),
                p("nghĩ", "Đáp án")
            );
            assert_eq!(
                run(implicit, "<think>nghĩ</think>Đáp án", step),
                p("nghĩ", "Đáp án")
            );
            // No closing tag: the user must still get the answer.
            assert_eq!(run(implicit, "Đáp án", step).1, "Đáp án");
        }
    }

    #[test]
    fn splits_complete_answers() {
        let p = |a: &str, b: &str| (a.to_string(), b.to_string());
        let auto = ThinkTagMode::Auto;
        assert_eq!(
            split_think_tags(auto, "nháp</think>\n\nxong"),
            p("nháp", "xong")
        );
        assert_eq!(split_think_tags(auto, "<think>a</think>b"), p("a", "b"));
        assert_eq!(
            split_think_tags(auto, "chỉ có đáp án"),
            p("", "chỉ có đáp án")
        );
        assert_eq!(
            split_think_tags(ThinkTagMode::ImplicitOpen, "chỉ có đáp án"),
            p("", "chỉ có đáp án")
        );
        assert_eq!(
            split_think_tags(ThinkTagMode::Off, "a</think>b"),
            p("", "a</think>b")
        );
    }
}
