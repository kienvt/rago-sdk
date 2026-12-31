use std::sync::LazyLock;

use rago_core::{PiiDetectorPlugin, PiiSpan};
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Official 63 Vietnam province/city codes used in the first 3 digits of 12-digit CCCD.
const VALID_VN_PROVINCE_CODES: &[u16] = &[
    1, 2, 4, 6, 8, 10, 11, 12, 14, 15, 17, 19, 20, 22, 24, 25, 26, 27, 30, 31, 33, 34, 35, 36, 37,
    38, 40, 42, 44, 45, 46, 48, 49, 51, 52, 54, 56, 58, 60, 62, 64, 66, 67, 68, 70, 72, 74, 75, 77,
    79, 80, 82, 83, 84, 86, 87, 89, 91, 92, 93, 94, 95, 96,
];

/// Official 43 two-letter Vietnam BHYT participant category prefixes (15-char cards).
const VALID_BHYT_PREFIXES: &[&str] = &[
    "DN", "HX", "CH", "NN", "TK", "HC", "XK", "HT", "TB", "NO", "CT", "XB", "TN", "CS", "QN", "CA",
    "CY", "XN", "MS", "CC", "CK", "CB", "KC", "HD", "TE", "BT", "HN", "DT", "DK", "XD", "TS", "TC",
    "TQ", "TA", "TY", "HG", "LS", "PV", "CN", "HS", "SV", "GB", "GD",
];

static CCCD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\b0\d{11}\b").ok());
static MST_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b\d{10}(?:-\d{3})?\b").ok());
static BHYT_15_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b([A-Z]{2})([1-5])(\d{2})\d{10}\b").ok());
static BHYT_10_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\b\d{10}\b").ok());
static PLATE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\b([1-9][0-9])(?:[A-Z]{1,2}[0-9]?|NG|NN|QT)-?(?:\d{3}\.\d{2}|\d{4,5})\b").ok()
});
static BANK_ACCT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\b\d{8,19}\b").ok());
static VN_PHONE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:\+84|\b0)(?:3|5|7|8|9)(?:[\s.-]?\d){8}\b").ok());

/// Digits read out one by one ("không chín một hai…"), as speech recognition transcribes them (#139).
/// At least four in a row; shorter runs are ordinary counting words.
static SPOKEN_DIGITS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    const DIGIT: &str = "(?:không|một|mốt|hai|ba|bốn|tư|năm|lăm|sáu|bảy|bẩy|tám|chín)";
    Regex::new(&format!(r"(?i)\b{DIGIT}(?:[\s,.-]+{DIGIT}){{3,}}\b")).ok()
});

/// Dual-toggle configuration for the Vietnam PII Pack (Luật BVDLCN 91/2025/QH15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VnPiiConfig {
    /// Runtime toggle: when `false`, detector returns empty spans (`NoOp`).
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

impl Default for VnPiiConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Validates standard 10-digit Vietnamese Tax ID (Mã số thuế) check digit on position 10.
/// Formula: `sum = sum(d[i] * weight[i])` for `i in 0..9`, `d[9] == 10 - (sum % 11)`.
pub fn is_valid_vn_mst_checksum(mst: &str) -> bool {
    let base = mst.split('-').next().unwrap_or(mst);
    if base.len() != 10 || !base.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let weights: [u32; 9] = [31, 29, 23, 19, 17, 13, 7, 5, 3];
    let digits: Vec<u32> = base.bytes().map(|b| u32::from(b - b'0')).collect();
    let sum: u32 = digits[..9]
        .iter()
        .zip(weights.iter())
        .map(|(d, w)| d * w)
        .sum();
    let expected = 10u32.saturating_sub(sum % 11);
    expected < 10 && digits[9] == expected
}

fn is_valid_vn_province_code(code_str: &str) -> bool {
    code_str
        .parse::<u16>()
        .is_ok_and(|code| VALID_VN_PROVINCE_CODES.contains(&code))
}

fn is_valid_plate_province_code(code_str: &str) -> bool {
    code_str
        .parse::<u16>()
        .is_ok_and(|c| (11..=99).contains(&c) && !matches!(c, 13 | 42 | 44 | 45 | 46))
}

/// Safely inspects up to `window_bytes` of UTF-8 text preceding `start_byte` (char-boundary aligned).
fn preceding_context_lower(text: &str, start_byte: usize, window_bytes: usize) -> String {
    let mut from = start_byte.saturating_sub(window_bytes);
    while from < start_byte && !text.is_char_boundary(from) {
        from += 1;
    }
    text[from..start_byte].to_lowercase()
}

fn has_any_keyword(haystack: &str, keywords: &[&str]) -> bool {
    keywords.iter().any(|kw| haystack.contains(kw))
}

/// Vietnamese Personal Data Detector implementing `rago_core::PiiDetectorPlugin`
/// for Luật BVDLCN 91/2025/QH15 (CCCD 12 số, MST, BHYT, Biển số xe VN, STK ngân hàng, SĐT VN).
#[derive(Debug, Clone)]
pub struct VnPiiDetectorPlugin {
    config: VnPiiConfig,
}

impl Default for VnPiiDetectorPlugin {
    fn default() -> Self {
        Self::new(VnPiiConfig::default())
    }
}

impl VnPiiDetectorPlugin {
    pub fn new(config: VnPiiConfig) -> Self {
        Self { config }
    }
}

impl PiiDetectorPlugin for VnPiiDetectorPlugin {
    fn plugin_id(&self) -> &str {
        "vn-pii-pack"
    }

    fn detect(&self, text: &str) -> Vec<PiiSpan> {
        if !self.config.enabled || text.is_empty() {
            return Vec::new();
        }

        let mut spans = Vec::new();

        // 1. CCCD 12 số (validated against 63 Vietnam province/city codes).
        if let Some(re) = CCCD_RE.as_ref() {
            for m in re.find_iter(text) {
                let s = m.as_str();
                if is_valid_vn_province_code(&s[..3]) {
                    spans.push(PiiSpan {
                        byte_range: m.start()..m.end(),
                        entity_type: "VN_CCCD".to_string(),
                        confidence: 0.96,
                    });
                }
            }
        }

        // 2. Mã BHYT 15 ký tự (official 43 prefixes + benefit level 1..5 + province code).
        if let Some(re) = BHYT_15_RE.as_ref() {
            for caps in re.captures_iter(text) {
                if let (Some(full), Some(prefix), Some(prov)) =
                    (caps.get(0), caps.get(1), caps.get(3))
                    && VALID_BHYT_PREFIXES.contains(&prefix.as_str())
                {
                    let prov_3 = format!("0{}", prov.as_str());
                    if is_valid_vn_province_code(&prov_3) {
                        spans.push(PiiSpan {
                            byte_range: full.start()..full.end(),
                            entity_type: "VN_BHYT".to_string(),
                            confidence: 0.97,
                        });
                    }
                }
            }
        }

        // 2b. Mã BHXH / BHYT 10 số (context-gated).
        if let Some(re) = BHYT_10_RE.as_ref() {
            for m in re.find_iter(text) {
                let ctx = preceding_context_lower(text, m.start(), 48);
                if has_any_keyword(&ctx, &["bhyt", "bhxh", "bảo hiểm y tế", "bảo hiểm xã hội"])
                {
                    spans.push(PiiSpan {
                        byte_range: m.start()..m.end(),
                        entity_type: "VN_BHYT".to_string(),
                        confidence: 0.93,
                    });
                }
            }
        }

        // 3. Mã số thuế (MST) 10 số hoặc 10-3 chi nhánh (context-gated or mod-11 checksum).
        if let Some(re) = MST_RE.as_ref() {
            for m in re.find_iter(text) {
                let s = m.as_str();
                let ctx = preceding_context_lower(text, m.start(), 48);
                let has_mst_ctx =
                    has_any_keyword(&ctx, &["mst", "mã số thuế", "ma so thue", "tax id", "tax"]);
                let is_branch = s.contains('-');
                if has_mst_ctx || (is_branch && is_valid_vn_mst_checksum(s)) {
                    spans.push(PiiSpan {
                        byte_range: m.start()..m.end(),
                        entity_type: "VN_MST".to_string(),
                        confidence: if has_mst_ctx { 0.96 } else { 0.88 },
                    });
                }
            }
        }

        // 4. Biển số xe Việt Nam.
        if let Some(re) = PLATE_RE.as_ref() {
            for caps in re.captures_iter(text) {
                if let (Some(full), Some(prov)) = (caps.get(0), caps.get(1))
                    && is_valid_plate_province_code(prov.as_str())
                {
                    spans.push(PiiSpan {
                        byte_range: full.start()..full.end(),
                        entity_type: "VN_PLATE".to_string(),
                        confidence: 0.94,
                    });
                }
            }
        }

        // 5. Số tài khoản ngân hàng nội địa (strictly context-gated to avoid false positives).
        if let Some(re) = BANK_ACCT_RE.as_ref() {
            for m in re.find_iter(text) {
                let ctx = preceding_context_lower(text, m.start(), 64);
                if has_any_keyword(
                    &ctx,
                    &[
                        "stk",
                        "số tài khoản",
                        "so tai khoan",
                        "tài khoản",
                        "ngân hàng",
                        "vietcombank",
                        "vcb",
                        "bidv",
                        "agribank",
                        "vietinbank",
                        "techcombank",
                        "mbbank",
                        "mb bank",
                        "acb",
                        "vpbank",
                        "sacombank",
                        "tpbank",
                    ],
                ) {
                    spans.push(PiiSpan {
                        byte_range: m.start()..m.end(),
                        entity_type: "VN_BANK_ACCT".to_string(),
                        confidence: 0.92,
                    });
                }
            }
        }

        // 6. Số điện thoại Việt Nam.
        if let Some(re) = VN_PHONE_RE.as_ref() {
            for m in re.find_iter(text) {
                spans.push(PiiSpan {
                    byte_range: m.start()..m.end(),
                    entity_type: "VN_PHONE".to_string(),
                    confidence: 0.92,
                });
            }
        }

        // 7. Số đọc bằng lời: từ 6 chữ số trở lên, hoặc từ 4 chữ số khi ngay trước đó nhắc tới mã.
        if let Some(re) = SPOKEN_DIGITS_RE.as_ref() {
            for m in re.find_iter(text) {
                let ctx = preceding_context_lower(text, m.start(), 48);
                let is_code = has_any_keyword(
                    &ctx,
                    &[
                        "otp",
                        "mã pin",
                        "mật khẩu",
                        "mã xác thực",
                        "mã xác nhận",
                        "cvv",
                    ],
                );
                if is_code || m.as_str().split_whitespace().count() >= 6 {
                    spans.push(PiiSpan {
                        byte_range: m.start()..m.end(),
                        entity_type: if is_code {
                            "SECRET_OTP".to_string()
                        } else {
                            "VN_SPOKEN_NUMBER".to_string()
                        },
                        confidence: 0.9,
                    });
                }
            }
        }

        // Guarantee every returned byte range aligns with UTF-8 char boundaries.
        spans.retain(|s| {
            s.byte_range.start < s.byte_range.end
                && s.byte_range.end <= text.len()
                && text.is_char_boundary(s.byte_range.start)
                && text.is_char_boundary(s.byte_range.end)
        });
        spans
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::stream::{self, StreamExt};
    use rago_core::ModelStreamChunk;
    use rago_guardian::{GuardedSession, GuardianConfig, MaskVault, UnmaskPolicy};
    use tokio_util::sync::CancellationToken;

    use super::*;

    #[test]
    fn detects_all_six_vietnamese_pii_types_and_avoids_false_positives() {
        let plugin = VnPiiDetectorPlugin::default();
        let text = "Ông Nguyễn Văn A, CCCD 001095012345, MST 0101234567, BHYT DN4010123456789, biển số 30K-123.45, STK Vietcombank 0011004567890, SĐT 0912345678.";
        let spans = plugin.detect(text);
        let types: Vec<&str> = spans.iter().map(|s| s.entity_type.as_str()).collect();

        assert!(types.contains(&"VN_CCCD"), "missing VN_CCCD in {types:?}");
        assert!(types.contains(&"VN_MST"), "missing VN_MST in {types:?}");
        assert!(types.contains(&"VN_BHYT"), "missing VN_BHYT in {types:?}");
        assert!(types.contains(&"VN_PLATE"), "missing VN_PLATE in {types:?}");
        assert!(
            types.contains(&"VN_BANK_ACCT"),
            "missing VN_BANK_ACCT in {types:?}"
        );
        assert!(types.contains(&"VN_PHONE"), "missing VN_PHONE in {types:?}");

        // Negative cases: invalid province code CCCD (099...) & context-free 10-digit order ID.
        let benign = "Mã đơn hàng 9876543210, mã giả 099095012345, ngày 18/12/2026.";
        let neg_spans = plugin.detect(benign);
        assert!(
            neg_spans.is_empty(),
            "expected zero false positives, got {neg_spans:?}"
        );

        // Digits read out loud, as transcribed by speech recognition.
        let spoken = plugin.detect("Số em là không chín một hai ba bốn năm sáu bảy tám ạ");
        assert_eq!(spoken.len(), 1);
        assert_eq!(spoken[0].entity_type, "VN_SPOKEN_NUMBER");
        let code = plugin.detect("mã OTP là bốn tám hai chín một ba");
        assert_eq!(code[0].entity_type, "SECRET_OTP");
        assert!(
            plugin
                .detect("Nhà em có hai ba người, năm nay không đi")
                .is_empty()
        );

        // Runtime toggle disabled -> empty.
        let disabled = VnPiiDetectorPlugin::new(VnPiiConfig { enabled: false });
        assert!(disabled.detect(text).is_empty());
    }

    #[tokio::test]
    async fn vn_pii_masks_before_llm_and_unmasks_cleanly_across_vietnamese_sse_splits() {
        let plugin: Arc<dyn PiiDetectorPlugin> = Arc::new(VnPiiDetectorPlugin::default());
        let raw = "Hồ sơ công dân Nguyễn Văn A: CCCD 001095012345, MST 0101234567, BHYT DN4010123456789, biển số 30K-123.45, STK Vietcombank 0011004567890.";

        // Direct MaskVault roundtrip.
        let mut vault = MaskVault::new().with_plugins(vec![Arc::clone(&plugin)]);
        let masked = vault.mask(raw);
        assert!(!masked.contains("001095012345"));
        assert!(!masked.contains("DN4010123456789"));
        assert!(!masked.contains("30K-123.45"));
        assert!(!masked.contains("0011004567890"));
        assert!(masked.contains("[[RAGO_VN_CCCD_1]]"));
        assert_eq!(vault.unmask(&masked, UnmaskPolicy::UnmaskAuthorized), raw);

        // Full GuardedSession SSE streaming split every 3 chars!
        let session = GuardedSession::new(
            GuardianConfig {
                holdback_bytes: 64,
                unmask_policy: UnmaskPolicy::UnmaskAuthorized,
                ..Default::default()
            },
            "Trợ lý hành chính công.",
            vec![plugin],
        );
        let ingress = session.guard_ingress(raw).await.unwrap();
        assert!(!ingress.sanitized_text.contains("001095012345"));

        // Model echoes the masked placeholders split arbitrarily across SSE chunks.
        let chars: Vec<char> = ingress.sanitized_text.chars().collect();
        let mut chunks: Vec<Result<ModelStreamChunk, rago_core::RagoError>> = chars
            .chunks(3)
            .map(|c| Ok(ModelStreamChunk::TextDelta(c.iter().collect())))
            .collect();
        chunks.push(Ok(ModelStreamChunk::Done));

        let mut guarded =
            session.guard_stream(stream::iter(chunks).boxed(), CancellationToken::new());
        let mut out = String::new();
        while let Some(item) = guarded.next().await {
            if let ModelStreamChunk::TextDelta(t) = item.unwrap() {
                out.push_str(&t);
            }
        }
        assert_eq!(out, raw);
    }
}
