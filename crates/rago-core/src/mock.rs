use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream::{self, BoxStream, StreamExt};
use tokio_util::sync::CancellationToken;

use crate::error::{ProviderErrorCode, RagoError};
use crate::traits::Model;
use crate::types::{ModelRequest, ModelResponse, ModelStreamChunk, TokenUsage};

#[derive(Debug, Clone)]
pub enum MockTurn {
    Response(ModelResponse),
    Stream(Vec<ModelStreamChunk>),
    Error {
        code: ProviderErrorCode,
        message: String,
    },
}

/// Deterministic mock model for unit and integration testing without external network calls.
#[derive(Debug, Clone)]
pub struct MockModel {
    provider_id: String,
    model_id: String,
    turns: Arc<Mutex<VecDeque<MockTurn>>>,
    recorded_requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl MockModel {
    pub fn new(provider_id: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            turns: Arc::new(Mutex::new(VecDeque::new())),
            recorded_requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn push_response(&self, resp: ModelResponse) -> &Self {
        if let Ok(mut guard) = self.turns.lock() {
            guard.push_back(MockTurn::Response(resp));
        }
        self
    }

    pub fn push_text(&self, text: impl Into<String>) -> &Self {
        self.push_response(ModelResponse {
            text: text.into(),
            thinking: None,
            tool_calls: Vec::new(),
            usage: TokenUsage {
                prompt_tokens: 10,
                completion_tokens: 12,
                total_tokens: 22,
            },
        })
    }

    pub fn push_stream(&self, chunks: Vec<ModelStreamChunk>) -> &Self {
        if let Ok(mut guard) = self.turns.lock() {
            guard.push_back(MockTurn::Stream(chunks));
        }
        self
    }

    pub fn push_error(&self, code: ProviderErrorCode, message: impl Into<String>) -> &Self {
        if let Ok(mut guard) = self.turns.lock() {
            guard.push_back(MockTurn::Error {
                code,
                message: message.into(),
            });
        }
        self
    }

    pub fn recorded_requests(&self) -> Vec<ModelRequest> {
        self.recorded_requests
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn next_turn(&self, req: ModelRequest) -> Result<MockTurn, RagoError> {
        if let Ok(mut rec) = self.recorded_requests.lock() {
            rec.push(req);
        }
        let turn = self
            .turns
            .lock()
            .map_err(|_| RagoError::Internal("mock model lock poisoned".to_string()))?
            .pop_front();
        turn.ok_or_else(|| {
            RagoError::provider(
                ProviderErrorCode::InvalidResponse,
                "mock model queue exhausted",
            )
        })
    }
}

#[async_trait]
impl Model for MockModel {
    fn provider_id(&self) -> &str {
        &self.provider_id
    }

    fn model_id(&self) -> &str {
        &self.model_id
    }

    async fn generate(&self, req: ModelRequest) -> Result<ModelResponse, RagoError> {
        match self.next_turn(req)? {
            MockTurn::Response(r) => Ok(r),
            MockTurn::Stream(chunks) => {
                let mut text = String::new();
                let mut thinking = String::new();
                let mut tool_calls = Vec::new();
                let mut usage = TokenUsage::default();
                for chunk in chunks {
                    match chunk {
                        ModelStreamChunk::ThinkingDelta(t) => thinking.push_str(&t),
                        ModelStreamChunk::ThinkingSignature(_)
                        | ModelStreamChunk::ThinkingBlock(_) => {}
                        ModelStreamChunk::TextDelta(d) => text.push_str(&d),
                        ModelStreamChunk::ToolCall(tc) => tool_calls.push(tc),
                        ModelStreamChunk::Usage(u) => usage.add_assign(u),
                        ModelStreamChunk::FinishReason(_) | ModelStreamChunk::Done => {}
                    }
                }
                Ok(ModelResponse {
                    text,
                    thinking: (!thinking.is_empty()).then_some(thinking),
                    tool_calls,
                    usage,
                })
            }
            MockTurn::Error { code, message } => Err(RagoError::provider(code, message)),
        }
    }

    async fn generate_stream(
        &self,
        req: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk, RagoError>>, RagoError> {
        if cancel.is_cancelled() {
            return Err(RagoError::Cancelled);
        }
        match self.next_turn(req)? {
            MockTurn::Stream(chunks) => {
                let items: Vec<Result<ModelStreamChunk, RagoError>> =
                    chunks.into_iter().map(Ok).collect();
                let s = stream::iter(items).take_while(move |_| {
                    let keep = !cancel.is_cancelled();
                    async move { keep }
                });
                Ok(s.boxed())
            }
            MockTurn::Response(resp) => {
                let mut chunks = Vec::new();
                if let Some(thinking) = resp.thinking
                    && !thinking.is_empty()
                {
                    chunks.push(Ok(ModelStreamChunk::ThinkingDelta(thinking)));
                }
                if !resp.text.is_empty() {
                    chunks.push(Ok(ModelStreamChunk::TextDelta(resp.text)));
                }
                for tc in resp.tool_calls {
                    chunks.push(Ok(ModelStreamChunk::ToolCall(tc)));
                }
                chunks.push(Ok(ModelStreamChunk::Usage(resp.usage)));
                chunks.push(Ok(ModelStreamChunk::Done));
                let s = stream::iter(chunks).take_while(move |_| {
                    let keep = !cancel.is_cancelled();
                    async move { keep }
                });
                Ok(s.boxed())
            }
            MockTurn::Error { code, message } => Err(RagoError::provider(code, message)),
        }
    }
}
