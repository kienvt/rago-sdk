/// Splits a potentially long Markdown message into platform-sized chunks (e.g., 4096 chars for
/// Telegram or 2000 chars for Zalo OA) while preserving:
/// 1. Valid UTF-8 character boundaries (Vietnamese diacritics & 4-byte emoji never corrupted).
/// 2. Balanced Markdown code fences (if split inside ```` ```lang ````, automatically closes ```` ``` ````
///    at the end of chunk N and re-opens ```` ```lang ```` at the start of chunk N+1!).
pub fn split_platform_message(text: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(64);
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;
    let mut open_fence: Option<String> = None;

    for raw_line in text.split_inclusive('\n') {
        let line_trimmed = raw_line.trim_start();
        let fence_toggle = line_trimmed
            .strip_prefix("```")
            .map(|rest| rest.trim().to_string());

        let line_chars = raw_line.chars().count();
        // Reserve space for a closing fence (`\n```\n` = 5 chars) when inside a code block.
        let reserve = if open_fence.is_some() { 6 } else { 0 };

        if current_chars > 0 && current_chars + line_chars + reserve > limit {
            if open_fence.is_some() {
                if !current.ends_with('\n') {
                    current.push('\n');
                }
                current.push_str("```");
            }
            chunks.push(current.trim_end().to_string());
            current = String::new();
            current_chars = 0;

            if let Some(ref lang) = open_fence {
                let reopen = if lang.is_empty() {
                    "```\n".to_string()
                } else {
                    format!("```{lang}\n")
                };
                current_chars = reopen.chars().count();
                current.push_str(&reopen);
            }
        }

        // If a single line itself exceeds the chunk limit, split safely on char boundaries.
        if current_chars + line_chars + reserve > limit {
            let mut slice = raw_line;
            while !slice.is_empty() {
                let avail = limit.saturating_sub(current_chars + reserve).max(16);
                let cut_byte = nth_char_byte_offset(slice, avail);
                let part = &slice[..cut_byte];
                current.push_str(part);
                current_chars += part.chars().count();
                slice = &slice[cut_byte..];

                if !slice.is_empty() {
                    if open_fence.is_some() {
                        if !current.ends_with('\n') {
                            current.push('\n');
                        }
                        current.push_str("```");
                    }
                    chunks.push(current.trim_end().to_string());
                    current = String::new();
                    current_chars = 0;
                    if let Some(ref lang) = open_fence {
                        let reopen = if lang.is_empty() {
                            "```\n".to_string()
                        } else {
                            format!("```{lang}\n")
                        };
                        current_chars = reopen.chars().count();
                        current.push_str(&reopen);
                    }
                }
            }
        } else {
            current.push_str(raw_line);
            current_chars += line_chars;
        }

        if let Some(lang) = fence_toggle {
            if open_fence.is_some() {
                open_fence = None;
            } else {
                open_fence = Some(lang);
            }
        }
    }

    if !current.trim().is_empty() {
        if open_fence.is_some() {
            if !current.ends_with('\n') {
                current.push('\n');
            }
            current.push_str("```");
        }
        chunks.push(current.trim_end().to_string());
    }

    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

fn nth_char_byte_offset(s: &str, max_chars: usize) -> usize {
    s.char_indices()
        .nth(max_chars)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(s.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_long_vietnamese_code_blocks_while_balancing_fences() {
        let mut msg = String::from("Kết quả phân tích tiếng Việt 🚀:\n```rust\n");
        for i in 0..25 {
            msg.push_str(&format!("let dong_{i} = \"Xin chào Việt Nam #{i}\";\n"));
        }
        msg.push_str("```\nHoàn tất.");

        let chunks = split_platform_message(&msg, 240);
        assert!(chunks.len() >= 3);
        for (idx, chunk) in chunks.iter().enumerate() {
            assert!(
                chunk.chars().count() <= 240,
                "chunk {idx} exceeded max_chars: {}",
                chunk.chars().count()
            );
            // Every chunk must have balanced ``` fence counts!
            let fence_count = chunk.matches("```").count();
            assert_eq!(
                fence_count % 2,
                0,
                "chunk {idx} has unbalanced code fence:\n{chunk}"
            );
        }
        // Re-opened chunks preserve `rust` language tag!
        assert!(chunks[1].starts_with("```rust"));
    }
}
