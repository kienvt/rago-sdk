#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Custom headers on Streamable HTTP connections (issue #4, item 154).

use rago_mcp::{McpClient, McpServerConfig};
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn i154_custom_headers_reach_the_server() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("x-api-key", "k-123"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1..)
        .mount(&server)
        .await;
    let cfg =
        McpServerConfig::streamable_http("remote", server.uri()).with_header("X-Api-Key", "k-123");
    // The handshake cannot succeed against this stub; what matters is the request it received.
    let _ = McpClient::connect(cfg).await;
}
