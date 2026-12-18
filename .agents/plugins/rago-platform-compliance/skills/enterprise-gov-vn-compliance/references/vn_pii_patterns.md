# Vietnamese PII Pack Specification (`gov-vn-data-sec`)

Implement these detectors inside `rago-gov-vn` via `rago_core::PiiDetectorPlugin`. Always return UTF-8 char-boundary byte spans and combine regex with structural/context validation to minimize false positives.

| Entity Type | Pattern / Structure | Validation & Context Rules | Mask Token Format |
| --- | --- | --- | --- |
| **CCCD (12 số)** | `\b0[0-9]{2}[0-9][0-9]{2}[0-9]{6}\b` | First 3 digits MUST be a valid Vietnam province/city code (`001`..`096`); 4th digit is valid century/gender code (`0`..`9`). Prefer nearby context (`CCCD`, `CMND`, `căn cước`, `số định danh`) when ambiguous, or strict province+length match. | `[[VN_CCCD_N]]` |
| **Mã số thuế (MST)** | `\b\d{10}(?:-\d{3})?\b` | Require context keywords (`MST`, `mã số thuế`, `tax`) or validate standard Vietnamese 10-digit MST checksum on digit 10 to prevent matching random 10-digit phone/order numbers. | `[[VN_MST_N]]` |
| **Mã BHYT** | `\b[A-Z]{2}\d{13}\b` (15-char old) or `\b\d{10}\b` (10-char BHXH/BHYT with context) | For 15-char format: validate 2-letter category prefix (`DN`, `HX`, `CH`, `NN`, `TK`, `HC`, `XK`, `HT`, `TB`, `NO`, `CT`, `XB`, `TN`, `CS`, `QN`, `CA`, `CY`, `XN`, `MS`, `CC`, `CK`, `CB`, `KC`, `HD`, `TE`, `BT`, `HN`, `DT`, `DK`, `XD`, `TS`, `TC`, `TQ`, `TA`, `TY`, `HG`, `LS`, `PV`, `CN`, `HS`, `SV`, `GB`, `GD`) + benefit level digit `1..5` + province code. | `[[VN_BHYT_N]]` |
| **Biển số xe VN** | `\b(?:[1-9][0-9])[A-Z]{1,2}[0-9]?-?\d{3}\.?\d{2}\b` or `\b(?:[1-9][0-9])[A-Z]{1,2}-?\d{4}\b` | Validate province code (`11`..`99`, excluding unused codes) and series format (car/motorcycle/diplomatic `NG`/`NN`/`QT`). | `[[VN_PLATE_N]]` |
| **STK Ngân hàng nội địa** | `\b\d{8,19}\b` | Context-gated (`STK`, `số tài khoản`, `tài khoản`, `ngân hàng`, `Vietcombank`, `BIDV`, `Agribank`, `VietinBank`, `Techcombank`, `MB`, `ACB`, `VPBank`, etc.) to prevent false positives on dates/document numbers. | `[[VN_BANK_ACCT_N]]` |
| **SĐT Việt Nam** | `(?:\+84|0)(?:3|5|7|8|9)\d{8}\b` | Standard mobile prefixes (`03x`, `05x`, `07x`, `08x`, `09x`, `+84...`) with optional spaces/dots/dashes. | `[[VN_PHONE_N]]` |

## Testing Requirements
- Positive & negative test cases for every entity type above.
- Mixed Vietnamese UTF-8 text (e.g. `"Ông Nguyễn Văn A, CCCD 001095012345, MST 0101234567, BHYT DN4010123456789, biển số 30K-123.45"`) masked before LLM call and unmasked cleanly (or kept redacted per policy) across SSE stream chunk splits.
