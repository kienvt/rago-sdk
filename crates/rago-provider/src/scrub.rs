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
