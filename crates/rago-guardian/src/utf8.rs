/// Returns the largest byte index `<= index` that is a valid UTF-8 character boundary in `s`.
/// Guarantees that multi-byte Vietnamese diacritics (2–3 bytes) and emoji (4 bytes) are NEVER split.
pub fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Returns the smallest byte index `>= index` that is a valid UTF-8 character boundary in `s`.
pub fn ceil_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Returns a trailing slice of `s` of at most `max_bytes`, aligned to a valid UTF-8 boundary.
pub fn tail_within_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let start = ceil_char_boundary(s, s.len().saturating_sub(max_bytes));
    &s[start..]
}

/// Splits `s` into `(safe_prefix, holdback_suffix)` where `holdback_suffix` is at least
/// `min_holdback_bytes` long (unless `s.len() <= min_holdback_bytes`, in which case prefix is empty),
/// strictly aligned to a valid UTF-8 character boundary.
pub fn split_holdback(s: &str, min_holdback_bytes: usize) -> (&str, &str) {
    if s.len() <= min_holdback_bytes {
        return ("", s);
    }
    let raw_cut = s.len().saturating_sub(min_holdback_bytes);
    let cut = floor_char_boundary(s, raw_cut);
    s.split_at(cut)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_and_ceil_never_panic_on_vietnamese_and_emoji() {
        let s = "Nghị định Trí tuệ nhân tạo 🚀🔐🇻🇳";
        for idx in 0..=s.len() + 5 {
            let f = floor_char_boundary(s, idx);
            let c = ceil_char_boundary(s, idx);
            assert!(s.is_char_boundary(f));
            assert!(s.is_char_boundary(c));
            assert!(f <= c);
        }
    }

    #[test]
    fn split_holdback_preserves_exact_concatenation_for_all_sizes() {
        let s = "Ông Nguyễn Văn Ánh — mật khẩu bảo mật 🚀🔐🇻🇳 tiếng Việt có dấu đầy đủ";
        for holdback in 0..=s.len() + 4 {
            let (prefix, suffix) = split_holdback(s, holdback);
            assert_eq!(format!("{prefix}{suffix}"), s);
            if s.len() > holdback {
                assert!(suffix.len() >= holdback);
            } else {
                assert!(prefix.is_empty());
            }
        }
    }

    #[test]
    fn tail_within_bytes_respects_limit_and_boundary() {
        let s = "Tiếng Việt 🚀🔐🇻🇳";
        for limit in 0..=s.len() + 2 {
            let tail = tail_within_bytes(s, limit);
            assert!(tail.len() <= limit);
            assert!(s.ends_with(tail));
        }
    }
}
