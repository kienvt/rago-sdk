use std::time::Duration;

use async_trait::async_trait;
use rago_core::RagoError;
use serde::{Deserialize, Serialize};

use crate::store::SearchHit;

/// Model-agnostic pluggable reranker trait.
/// Callers can supply any local/remote cross-encoder (vLLM, TEI, Cohere, Jina, ONNX)
/// or keep `NoOpReranker` for zero-model deployments.
#[async_trait]
pub trait Reranker: Send + Sync {
    fn name(&self) -> &str;
    async fn rerank(
        &self,
        query: &str,
        hits: Vec<SearchHit>,
        top_k: usize,
    ) -> Result<Vec<SearchHit>, RagoError>;
}

/// Default zero-latency pass-through reranker requiring no model or network calls.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoOpReranker;

#[async_trait]
impl Reranker for NoOpReranker {
    fn name(&self) -> &str {
        "noop"
    }

    async fn rerank(
        &self,
        _query: &str,
        mut hits: Vec<SearchHit>,
        top_k: usize,
    ) -> Result<Vec<SearchHit>, RagoError> {
        hits.truncate(top_k);
        Ok(hits)
    }
}

/// Generic HTTP JSON reranker compatible with standard Cohere / Jina / vLLM / TEI `/rerank` APIs.
/// Does NOT hardcode any model name; callers pass their chosen `endpoint` and `model_id`.
#[derive(Debug, Clone)]
pub struct HttpReranker {
    endpoint: String,
    model_id: String,
    api_key: Option<String>,
    fail_open_on_error: bool,
    client: reqwest::Client,
}

impl HttpReranker {
    pub fn new(
        endpoint: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Result<Self, RagoError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| {
                RagoError::Internal(format!("failed building HTTP reranker client: {e}"))
            })?;
        Ok(Self {
            endpoint: endpoint.into(),
            model_id: model_id.into(),
            api_key: None,
            fail_open_on_error: false,
            client,
        })
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// When `true`, degrades gracefully to the original fused ranking if the remote
    /// reranker endpoint is unreachable or returns an error.
    pub fn with_fail_open(mut self, enabled: bool) -> Self {
        self.fail_open_on_error = enabled;
        self
    }
}

#[derive(Serialize)]
struct RerankRequest<'a> {
    model: &'a str,
    query: &'a str,
    documents: Vec<&'a str>,
    top_n: usize,
}

#[derive(Deserialize)]
struct RerankResponse {
    #[serde(default)]
    results: Vec<RerankItem>,
}

#[derive(Deserialize)]
struct RerankItem {
    index: usize,
    #[serde(alias = "score")]
    relevance_score: f32,
}

#[async_trait]
impl Reranker for HttpReranker {
    fn name(&self) -> &str {
        "http-reranker"
    }

    #[tracing::instrument(skip_all, fields(model = %self.model_id, candidates = hits.len(), top_k))]
    async fn rerank(
        &self,
        query: &str,
        mut hits: Vec<SearchHit>,
        top_k: usize,
    ) -> Result<Vec<SearchHit>, RagoError> {
        if hits.is_empty() || top_k == 0 {
            return Ok(Vec::new());
        }

        let top_n = top_k.min(hits.len());
        let body = RerankRequest {
            model: &self.model_id,
            query,
            documents: hits.iter().map(|h| h.text.as_str()).collect(),
            top_n,
        };

        let mut req = self.client.post(&self.endpoint).json(&body);
        if let Some(ref key) = self.api_key {
            req = req.bearer_auth(key);
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(_) if self.fail_open_on_error => {
                hits.truncate(top_k);
                return Ok(hits);
            }
            Err(_) => {
                return Err(RagoError::provider(
                    rago_core::ProviderErrorCode::UpstreamUnavailable,
                    "reranker service unreachable",
                ));
            }
        };

        if !resp.status().is_success() {
            if self.fail_open_on_error {
                hits.truncate(top_k);
                return Ok(hits);
            }
            return Err(RagoError::provider(
                rago_core::ProviderErrorCode::UpstreamUnavailable,
                format!("reranker returned HTTP status {}", resp.status().as_u16()),
            ));
        }

        let parsed: RerankResponse = match resp.json().await {
            Ok(p) => p,
            Err(_) if self.fail_open_on_error => {
                hits.truncate(top_k);
                return Ok(hits);
            }
            Err(_) => {
                return Err(RagoError::provider(
                    rago_core::ProviderErrorCode::InvalidResponse,
                    "reranker returned malformed JSON payload",
                ));
            }
        };

        let mut reranked: Vec<SearchHit> = Vec::with_capacity(top_n);
        let mut items = parsed.results;
        items.sort_by(|a, b| {
            b.relevance_score
                .partial_cmp(&a.relevance_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for item in items.into_iter().take(top_k) {
            if let Some(orig) = hits.get(item.index) {
                let mut cloned = orig.clone();
                cloned.score = item.relevance_score;
                reranked.push(cloned);
            }
        }
        Ok(reranked)
    }
}
