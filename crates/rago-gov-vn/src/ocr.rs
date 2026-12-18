use async_trait::async_trait;
use rago_core::RagoError;
use serde::{Deserialize, Serialize};

/// OCR request options tuned for Vietnamese public-administration scanned PDFs
/// (red official stamps / dấu đỏ and multi-column tables).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VnAdminOcrRequest {
    pub filename: String,
    pub mime_type: String,
    pub content_base64: String,
    #[serde(default = "default_true")]
    pub preserve_tables: bool,
    #[serde(default = "default_true")]
    pub detect_red_stamp: bool,
    #[serde(default = "default_lang")]
    pub language: String,
}

fn default_true() -> bool {
    true
}

fn default_lang() -> String {
    "vi".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrTable {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// Structured OCR output for one page or document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrPageResult {
    pub page_number: u32,
    pub text: String,
    #[serde(default)]
    pub tables: Vec<OcrTable>,
    #[serde(default)]
    pub red_stamp_detected: bool,
    #[serde(default)]
    pub extracted_doc_number: Option<String>,
    #[serde(default)]
    pub confidence: f32,
}

/// Adapter trait for pluggable On-Prem Vietnamese OCR engines (PaddleOCR, VietOCR, Surya, etc.).
#[async_trait]
pub trait VnAdminOcrAdapter: Send + Sync {
    async fn recognize(&self, req: &VnAdminOcrRequest) -> Result<Vec<OcrPageResult>, RagoError>;
}

/// HTTP adapter calling an On-Prem Vietnamese OCR microservice.
#[derive(Debug, Clone)]
pub struct HttpVnOcrAdapter {
    endpoint: String,
    bearer_token: Option<String>,
    client: reqwest::Client,
}

impl HttpVnOcrAdapter {
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            bearer_token: None,
            client: reqwest::Client::new(),
        }
    }

    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }
}

#[derive(Deserialize)]
struct OcrResponseBody {
    pages: Vec<OcrPageResult>,
}

#[async_trait]
impl VnAdminOcrAdapter for HttpVnOcrAdapter {
    async fn recognize(&self, req: &VnAdminOcrRequest) -> Result<Vec<OcrPageResult>, RagoError> {
        let mut http_req = self.client.post(&self.endpoint).json(req);
        if let Some(tok) = &self.bearer_token {
            http_req = http_req.bearer_auth(tok);
        }
        let resp = http_req
            .send()
            .await
            .map_err(|_| RagoError::Internal("VN admin OCR HTTP request failed".to_string()))?;
        if !resp.status().is_success() {
            return Err(RagoError::Internal(format!(
                "VN admin OCR service returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body: OcrResponseBody = resp
            .json()
            .await
            .map_err(|e| RagoError::Internal(format!("invalid OCR response payload: {e}")))?;
        Ok(body.pages)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn http_vn_ocr_adapter_parses_red_stamp_tables_and_doc_number() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/ocr/vn-admin"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "pages": [{
                    "page_number": 1,
                    "text": "ỦY BAN NHÂN DÂN — Số: 120/QĐ-UBND — Điều 1. Ban hành quy chế.",
                    "tables": [{
                        "headers": ["STT", "Hạng mục"],
                        "rows": [["1", "Cấp phép"]]
                    }],
                    "red_stamp_detected": true,
                    "extracted_doc_number": "120/QĐ-UBND",
                    "confidence": 0.98
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let adapter = HttpVnOcrAdapter::new(format!("{}/v1/ocr/vn-admin", server.uri()));
        let pages = adapter
            .recognize(&VnAdminOcrRequest {
                filename: "quyet-dinh-120.pdf".to_string(),
                mime_type: "application/pdf".to_string(),
                content_base64: "JVBERi0xLjQ=".to_string(),
                preserve_tables: true,
                detect_red_stamp: true,
                language: "vi".to_string(),
            })
            .await
            .unwrap();

        assert_eq!(pages.len(), 1);
        assert!(pages[0].red_stamp_detected);
        assert_eq!(
            pages[0].extracted_doc_number.as_deref(),
            Some("120/QĐ-UBND")
        );
        assert_eq!(pages[0].tables.len(), 1);
    }
}
