#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use rago_mcp::{McpOAuthConfig, fetch_oauth_client_credentials_token};
use serde_json::json;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn mcp_oauth_client_credentials_fetches_access_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string_contains("grant_type=client_credentials"))
        .and(body_string_contains("client_id=rago-mcp-client"))
        .and(body_string_contains("client_secret=top-secret-val"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "oauth_tok_live_9876",
            "token_type": "Bearer",
            "expires_in": 3600
        })))
        .mount(&server)
        .await;

    let cfg = McpOAuthConfig {
        client_id: "rago-mcp-client".to_string(),
        client_secret: Some("top-secret-val".to_string()),
        token_url: format!("{}/oauth/token", server.uri()),
        scopes: vec!["mcp:tools".to_string()],
        access_token: None,
    };

    let token = fetch_oauth_client_credentials_token(&cfg, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(token, "oauth_tok_live_9876");
}
