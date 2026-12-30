#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::{self, BoxStream, StreamExt};
use rago_core::{
    Message, MockModel, Model, ModelRequest, ModelResponse, ModelStreamChunk, ProviderErrorCode,
    RagoError,
};
use rago_provider::FallbackModel;
use tokio_util::sync::CancellationToken;

struct LateErrorStreamModel;

#[async_trait]
impl Model for LateErrorStreamModel {
    fn provider_id(&self) -> &str {
        "primary"
    }

    fn model_id(&self) -> &str {
        "primary-stream"
    }

    async fn generate(&self, _req: ModelRequest) -> Result<ModelResponse, RagoError> {
        Err(RagoError::provider(ProviderErrorCode::RateLimited, "429"))
    }

    async fn generate_stream(
        &self,
        _req: ModelRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk, RagoError>>, RagoError> {
        // Returns Ok(stream) immediately, then emits Err(RateLimited) as the FIRST stream item!
        let err = RagoError::provider(ProviderErrorCode::RateLimited, "stream 429 on first chunk");
        Ok(stream::once(async move { Err(err) }).boxed())
    }
}

#[tokio::test]
async fn i85_fallback_stream_fails_over_when_primary_errors_on_first_stream_chunk() {
    let primary: Arc<dyn Model> = Arc::new(LateErrorStreamModel);
    let backup = Arc::new(MockModel::new("backup", "backup-model"));
    backup.push_stream(vec![
        ModelStreamChunk::TextDelta("Recovered ".to_string()),
        ModelStreamChunk::TextDelta("from backup!".to_string()),
        ModelStreamChunk::Done,
    ]);

    let fb = FallbackModel::new(vec![primary, backup]).unwrap();
    let req = ModelRequest {
        model_id: "primary-stream".to_string(),
        messages: vec![Message::user("hi")],
        ..Default::default()
    };

    let mut stream = fb
        .generate_stream(req, CancellationToken::new())
        .await
        .unwrap();
    let mut text = String::new();
    while let Some(chunk) = stream.next().await {
        if let ModelStreamChunk::TextDelta(t) = chunk.unwrap() {
            text.push_str(&t);
        }
    }
    assert_eq!(
        text, "Recovered from backup!",
        "i85: FallbackModel must fail over when primary stream errors before first chunk!"
    );
}
