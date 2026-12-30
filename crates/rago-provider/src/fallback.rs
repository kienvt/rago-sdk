use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::{self, BoxStream, StreamExt};
use rago_core::{
    Model, ModelRequest, ModelResponse, ModelStreamChunk, ProviderErrorCode, RagoError,
};
use tokio_util::sync::CancellationToken;

/// Resilience wrapper that tries an ordered chain of `Model` backends (primary -> backups).
///
/// Automatically fails over only on transient/recoverable backend errors
/// (`RateLimited`, `UpstreamUnavailable`, `Timeout`, `StreamInterrupted`).
/// Never fails over on `Cancelled`, `AuthFailed`, `InvalidRequest`, or policy/guardian blocks.
#[derive(Clone)]
pub struct FallbackModel {
    backends: Vec<Arc<dyn Model>>,
}

impl FallbackModel {
    /// Builds a fallback chain from at least one `Model`.
    pub fn new(backends: Vec<Arc<dyn Model>>) -> Result<Self, RagoError> {
        if backends.is_empty() {
            return Err(RagoError::InvalidSpec(
                "FallbackModel requires at least one backend model".to_string(),
            ));
        }
        Ok(Self { backends })
    }

    pub fn backends(&self) -> &[Arc<dyn Model>] {
        &self.backends
    }
}

fn should_failover(err: &RagoError) -> bool {
    matches!(
        err,
        RagoError::Provider {
            code: ProviderErrorCode::RateLimited
                | ProviderErrorCode::UpstreamUnavailable
                | ProviderErrorCode::Timeout
                | ProviderErrorCode::StreamInterrupted,
            ..
        }
    )
}

#[async_trait]
impl Model for FallbackModel {
    fn provider_id(&self) -> &str {
        self.backends
            .first()
            .map_or("fallback", |m| m.provider_id())
    }

    fn model_id(&self) -> &str {
        self.backends.first().map_or("fallback", |m| m.model_id())
    }

    #[tracing::instrument(skip_all, fields(backends = self.backends.len()))]
    async fn generate(&self, req: ModelRequest) -> Result<ModelResponse, RagoError> {
        let mut last_err: Option<RagoError> = None;
        for (idx, backend) in self.backends.iter().enumerate() {
            let mut attempt_req = req.clone();
            if idx > 0 {
                attempt_req.model_id = backend.model_id().to_string();
            }
            match backend.generate(attempt_req).await {
                Ok(resp) => return Ok(resp),
                Err(err) => {
                    if !should_failover(&err) || idx + 1 >= self.backends.len() {
                        return Err(err);
                    }
                    tracing::warn!(
                        failed_index = idx,
                        error_code = err.safe_code(),
                        "primary model backend failed; failing over to next backend"
                    );
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            RagoError::provider(
                ProviderErrorCode::UpstreamUnavailable,
                "all fallback model backends exhausted",
            )
        }))
    }

    #[tracing::instrument(skip_all, fields(backends = self.backends.len()))]
    async fn generate_stream(
        &self,
        req: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk, RagoError>>, RagoError> {
        if cancel.is_cancelled() {
            return Err(RagoError::Cancelled);
        }
        let mut last_err: Option<RagoError> = None;
        for (idx, backend) in self.backends.iter().enumerate() {
            let mut attempt_req = req.clone();
            if idx > 0 {
                attempt_req.model_id = backend.model_id().to_string();
            }
            match backend.generate_stream(attempt_req, cancel.clone()).await {
                Ok(mut stream) => {
                    // #85: Peek the FIRST stream item before committing to this backend so
                    // errors emitted immediately after stream creation (e.g., SSE 429/503 or
                    // early stream failure) still fail over cleanly to the next backup model!
                    match stream.next().await {
                        Some(Ok(first_chunk)) => {
                            let combined = stream::once(async move { Ok(first_chunk) })
                                .chain(stream)
                                .boxed();
                            return Ok(combined);
                        }
                        Some(Err(err)) => {
                            if !should_failover(&err) || idx + 1 >= self.backends.len() {
                                return Err(err);
                            }
                            tracing::warn!(
                                failed_index = idx,
                                error_code = err.safe_code(),
                                "primary model stream failed before first chunk; failing over to next backend"
                            );
                            last_err = Some(err);
                        }
                        None => {
                            return Ok(stream::empty().boxed());
                        }
                    }
                }
                Err(err) => {
                    if !should_failover(&err) || idx + 1 >= self.backends.len() {
                        return Err(err);
                    }
                    tracing::warn!(
                        failed_index = idx,
                        error_code = err.safe_code(),
                        "primary model stream failed to open; failing over to next backend"
                    );
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            RagoError::provider(
                ProviderErrorCode::UpstreamUnavailable,
                "all fallback model backends exhausted",
            )
        }))
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use rago_core::{Message, MockModel};

    use super::*;

    fn sample_req() -> ModelRequest {
        ModelRequest {
            model_id: "primary-model".to_string(),
            messages: vec![Message::user("Xin chào")],
            ..Default::default()
        }
    }

    #[test]
    fn rejects_empty_backend_list() {
        assert!(FallbackModel::new(Vec::new()).is_err());
    }

    #[tokio::test]
    async fn fails_over_on_rate_limit_and_unavailable() {
        let primary = Arc::new(MockModel::new("openai", "primary-model"));
        primary.push_error(ProviderErrorCode::RateLimited, "rate limited");

        let backup = Arc::new(MockModel::new("openai-compat", "backup-local"));
        backup.push_text("Phản hồi từ máy chủ dự phòng");

        let fallback =
            FallbackModel::new(vec![primary, Arc::clone(&backup) as Arc<dyn Model>]).unwrap();
        let resp = fallback.generate(sample_req()).await.unwrap();
        assert_eq!(resp.text, "Phản hồi từ máy chủ dự phòng");
        // Ensure backup received its own model_id
        assert_eq!(backup.recorded_requests()[0].model_id, "backup-local");
    }

    #[tokio::test]
    async fn does_not_fail_over_on_auth_failed() {
        let primary = Arc::new(MockModel::new("openai", "primary-model"));
        primary.push_error(ProviderErrorCode::AuthFailed, "bad key");

        let backup = Arc::new(MockModel::new("openai-compat", "backup-local"));
        backup.push_text("should never be called");

        let fallback =
            FallbackModel::new(vec![primary, Arc::clone(&backup) as Arc<dyn Model>]).unwrap();
        let err = fallback.generate(sample_req()).await.unwrap_err();
        assert!(matches!(
            err,
            RagoError::Provider {
                code: ProviderErrorCode::AuthFailed,
                ..
            }
        ));
        assert!(backup.recorded_requests().is_empty());
    }

    #[tokio::test]
    async fn stream_fails_over_cleanly_to_backup() {
        let primary = Arc::new(MockModel::new("openai", "primary-model"));
        primary.push_error(ProviderErrorCode::UpstreamUnavailable, "503");

        let backup = Arc::new(MockModel::new("openai-compat", "backup-local"));
        backup.push_stream(vec![
            ModelStreamChunk::ThinkingDelta("Đang kiểm tra...".to_string()),
            ModelStreamChunk::TextDelta("Xong!".to_string()),
            ModelStreamChunk::Done,
        ]);

        let fallback = FallbackModel::new(vec![primary, backup]).unwrap();
        let mut stream = fallback
            .generate_stream(sample_req(), CancellationToken::new())
            .await
            .unwrap();
        let mut saw_thinking = false;
        let mut text = String::new();
        while let Some(chunk) = stream.next().await {
            match chunk.unwrap() {
                ModelStreamChunk::ThinkingDelta(_) => saw_thinking = true,
                ModelStreamChunk::TextDelta(t) => text.push_str(&t),
                _ => {}
            }
        }
        assert!(saw_thinking);
        assert_eq!(text, "Xong!");
    }
}
