use rago_core::{ProviderErrorCode, RagoError};

/// Maps an upstream HTTP status code into a vendor-neutral, scrubbed `RagoError`.
/// Raw bodies, headers, vendor names, and model IDs are NEVER included.
pub fn scrub_http_status(status: u16) -> RagoError {
    match status {
        401 | 403 => RagoError::provider(
            ProviderErrorCode::AuthFailed,
            "model backend authentication failed",
        ),
        429 => RagoError::provider(
            ProviderErrorCode::RateLimited,
            "model backend rate limit reached",
        ),
        400 | 404 | 422 => RagoError::provider(
            ProviderErrorCode::InvalidRequest,
            "model backend rejected request parameters",
        ),
        408 | 504 => RagoError::provider(
            ProviderErrorCode::Timeout,
            "model backend request timed out",
        ),
        500..=599 => RagoError::provider(
            ProviderErrorCode::UpstreamUnavailable,
            "model backend temporarily unavailable",
        ),
        _ => RagoError::provider(
            ProviderErrorCode::InvalidResponse,
            "unexpected model backend error status",
        ),
    }
}

/// Maps a `reqwest::Error` into a scrubbed `RagoError` without leaking hostnames, URLs, or headers.
pub fn scrub_transport_error(err: &reqwest::Error) -> RagoError {
    if err.is_timeout() {
        RagoError::provider(
            ProviderErrorCode::Timeout,
            "model backend connection timed out",
        )
    } else if err.is_connect() {
        RagoError::provider(
            ProviderErrorCode::UpstreamUnavailable,
            "unable to reach model backend",
        )
    } else if err.is_decode() {
        RagoError::provider(
            ProviderErrorCode::InvalidResponse,
            "failed to decode model backend response",
        )
    } else {
        RagoError::provider(
            ProviderErrorCode::UpstreamUnavailable,
            "model backend transport failure",
        )
    }
}

pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

/// Logs bounded, secret-safe upstream HTTP error diagnostics via `tracing::warn!` for operator
/// observability (#103) while returning a strictly vendor-neutral scrubbed `RagoError` to callers.
pub async fn scrub_http_response(provider: &str, resp: reqwest::Response) -> RagoError {
    let status = resp.status().as_u16();
    let request_id = resp
        .headers()
        .get("x-request-id")
        .or_else(|| resp.headers().get("request-id"))
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Ok(body_text) = resp.text().await {
        let (err_type, err_code, err_param) =
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body_text) {
                let err_obj = val.get("error").unwrap_or(&val);
                let et = err_obj
                    .get("type")
                    .or_else(|| err_obj.get("status"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                let ec = err_obj.get("code").and_then(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                });
                let ep = err_obj
                    .get("param")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                (et, ec, ep)
            } else {
                (None, None, None)
            };
        tracing::warn!(
            provider = %provider,
            http_status = status,
            request_id = ?request_id,
            error_type = ?err_type,
            error_code = ?err_code,
            error_param = ?err_param,
            body_bytes = body_text.len(),
            "upstream model backend returned non-success HTTP status"
        );
    } else {
        tracing::warn!(
            provider = %provider,
            http_status = status,
            request_id = ?request_id,
            "upstream model backend returned non-success HTTP status"
        );
    }
    scrub_http_status(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubbed_errors_never_contain_vendor_keywords() {
        for status in [400, 401, 403, 404, 408, 422, 429, 500, 502, 503, 504] {
            let msg = scrub_http_status(status).to_string().to_lowercase();
            for forbidden in [
                "openai",
                "gpt",
                "chatgpt",
                "anthropic",
                "claude",
                "gemini",
                "http",
            ] {
                assert!(
                    !msg.contains(forbidden),
                    "scrubbed message '{msg}' leaked forbidden token '{forbidden}'"
                );
            }
        }
    }
}
