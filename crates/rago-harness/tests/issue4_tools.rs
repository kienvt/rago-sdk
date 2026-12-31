#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Tests for the built-in tools added for issue #4.

use std::sync::Arc;

use rago_core::{
    DataClassification, Principal, RagoError, RunContext, TaintLevel, Tool, ToolCapability,
};
use rago_harness::{HttpApiTool, SearxngSearch, TavilySearch, WebSearchTool};
use serde_json::json;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn ctx() -> RunContext {
    let mut ctx = RunContext::new().with_tenant_id("t1").with_session_id("s1");
    ctx.principal = Some(Principal {
        subject_id: "u1".into(),
        tenant_id: "t1".into(),
        roles: vec![],
        department_ids: vec![],
        clearance_level: DataClassification::Level1Public,
    });
    ctx
}

#[tokio::test]
async fn i153_an_api_declared_in_yaml_becomes_a_tool() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/orders/A%2F1%20b/items"))
        .and(query_param("expand", "price"))
        .and(query_param("status", "open"))
        .and(header("x-user", "u1@t1"))
        .and(header("x-home", std::env::var("HOME").unwrap()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "items": [{ "name": "Bút" }] }, "debug": "nội bộ"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let tool = HttpApiTool::from_yaml_str(&format!(
        r#"
name: get_order_items
description: Lists the items of an order.
url: {}/v1/orders/{{order_id}}/items?expand=price
headers:
  X-User: "{{subject_id}}@{{tenant_id}}"
  X-Home: "${{HOME}}"
parameters:
  - {{ name: order_id, required: true, description: Order code }}
  - {{ name: status, enum: [open, closed], default: open }}
response_pointer: /data/items
"#,
        server.uri()
    ))
    .unwrap();

    let def = tool.definition();
    assert_eq!(def.name, "get_order_items");
    assert_eq!(def.capabilities, [ToolCapability::Network]);
    assert_eq!(def.parameters_schema["required"], json!(["order_id"]));
    assert_eq!(
        def.parameters_schema["properties"]["status"]["enum"],
        json!(["open", "closed"])
    );

    let out = tool
        .execute(&ctx(), json!({ "order_id": "A/1 b" }))
        .await
        .unwrap();
    assert_eq!(out.content, r#"[{"name":"Bút"}]"#);
    assert_eq!(out.taint, TaintLevel::Untrusted);

    for bad in [
        json!({}),
        json!({ "order_id": ".." }),
        json!({ "order_id": "" }),
        json!({ "order_id": "1", "status": "deleted" }),
    ] {
        assert!(
            matches!(
                tool.execute(&ctx(), bad.clone()).await,
                Err(RagoError::InvalidToolArgs { .. })
            ),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn i153_writes_send_a_json_body_and_failures_are_reported_as_errors() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/tickets"))
        .and(body_json(
            json!({ "source": "agent", "title": "Lỗi", "priority": 2 }),
        ))
        .respond_with(ResponseTemplate::new(422).set_body_string("x".repeat(500)))
        .expect(1)
        .mount(&server)
        .await;
    let tool = HttpApiTool::from_yaml_str(&format!(
        r#"
name: create_ticket
description: Opens a ticket.
method: post
url: {}/tickets
body: {{ source: agent }}
parameters:
  - {{ name: title, required: true }}
  - {{ name: priority, type: integer }}
max_response_bytes: 100
"#,
        server.uri()
    ))
    .unwrap();
    assert!(
        tool.definition()
            .capabilities
            .contains(&ToolCapability::ExternalWrite)
    );
    let out = tool
        .execute(&ctx(), json!({ "title": "Lỗi", "priority": 2 }))
        .await
        .unwrap();
    assert!(out.is_error);
    assert!(out.content.starts_with("HTTP 422: xxx"));
    assert!(out.content.len() < 150);
}

#[test]
fn i153_mistakes_in_the_declaration_are_found_when_it_is_loaded() {
    let load = |extra: &str| {
        HttpApiTool::from_yaml_str(&format!("name: x\ndescription: x\n{extra}")).map(|_| ())
    };
    assert!(load("url: https://api.example.com/a").is_ok());
    for bad in [
        "url: ftp://example.com/a",
        "url: https://{host}/a\nparameters: [{ name: host, required: true }]",
        "url: https://user:pass@example.com/a",
        "url: https://example.com/{id}",
        "url: https://example.com/{id}\nparameters: [{ name: id }]",
        "url: https://example.com/a\nparameters: [{ name: id, in: path, required: true }]",
        "url: https://example.com/a\nmethod: TRACE",
        "url: https://example.com/a\nheaders: { X-Key: \"${RAGO_TEST_NOT_SET}\" }",
        "url: https://example.com/a\ntimeout: 5",
    ] {
        assert!(load(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn i155_web_search_formats_results_of_each_provider() {
    let server = MockServer::start().await;
    let results = json!({ "results": [
        { "title": "Một", "url": "https://a.example", "content": "đoạn trích" },
        { "title": "Xấu", "url": "javascript:alert(1)", "content": "" },
        { "title": "Hai", "url": "https://b.example", "content": "khác" }
    ]});
    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("q", "giá vàng"))
        .and(query_param("format", "json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&results))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/tavily"))
        .and(header("authorization", "Bearer key"))
        .and(body_json(json!({ "query": "giá vàng", "max_results": 5 })))
        .respond_with(ResponseTemplate::new(200).set_body_json(&results))
        .mount(&server)
        .await;
    let searxng = SearxngSearch::new(&server.uri()).unwrap();
    let tavily = TavilySearch::new("key")
        .unwrap()
        .with_endpoint(format!("{}/tavily", server.uri()));
    for tool in [
        WebSearchTool::new(Arc::new(searxng)),
        WebSearchTool::new(Arc::new(tavily)),
    ] {
        let out = tool
            .execute(&ctx(), json!({ "query": " giá vàng " }))
            .await
            .unwrap();
        assert_eq!(
            out.content,
            "1. Một\nhttps://a.example\nđoạn trích\n\n2. Hai\nhttps://b.example\nkhác"
        );
        assert_eq!(out.taint, TaintLevel::Untrusted);
    }
    // Personal data in a query must not end up in an error message.
    let down = WebSearchTool::new(Arc::new(SearxngSearch::new("http://127.0.0.1:1").unwrap()));
    let err = down
        .execute(&ctx(), json!({ "query": "0912345678" }))
        .await
        .unwrap_err();
    assert!(!err.to_string().contains("0912345678"));
}

/// Run with `TEST_POSTGRES_URL=postgres://… cargo test --features postgres -- --ignored`.
#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "needs TEST_POSTGRES_URL"]
async fn i133_postgres_is_queried_read_only() {
    use rago_harness::PostgresReadOnlyTool;
    use std::time::Duration;

    let url = std::env::var("TEST_POSTGRES_URL").expect("set TEST_POSTGRES_URL");
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS rago_tool_test;
         CREATE TABLE rago_tool_test (id INT, ten TEXT, gia NUMERIC, luc TIMESTAMPTZ, the JSONB);
         INSERT INTO rago_tool_test SELECT n, 'tên ' || n, n * 1.5, now(), '{\"a\":1}' FROM generate_series(1, 5) n;
         CREATE OR REPLACE FUNCTION rago_sneaky() RETURNS INT LANGUAGE sql AS
           'DELETE FROM rago_tool_test RETURNING 1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let tool = PostgresReadOnlyTool::connect(&url)
        .await
        .unwrap()
        .with_max_rows(3)
        .with_timeout(Duration::from_secs(1));
    let run = async |sql: &str| tool.execute(&ctx(), json!({ "query": sql })).await;

    let out = run("SELECT * FROM rago_tool_test ORDER BY id; -- hết").await;
    assert!(out.is_err(), "a comment after the semicolon is not trimmed");
    let out = run("SELECT * FROM rago_tool_test ORDER BY id -- hết")
        .await
        .unwrap();
    let out: serde_json::Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(out["row_count"], 3);
    assert_eq!(out["truncated"], true);
    assert_eq!(out["rows"][1]["ten"], "tên 2");
    assert_eq!(out["rows"][1]["gia"], 3.0);
    assert_eq!(out["rows"][1]["the"]["a"], 1);

    let err = run("SELECT nope FROM rago_tool_test").await.unwrap_err();
    assert!(err.to_string().contains("nope"), "{err}");
    // A function that hides a write gets past the check but not past the transaction.
    let err = run("SELECT rago_sneaky()").await.unwrap_err();
    assert!(err.to_string().contains("read-only"), "{err}");
    let slow = "SELECT count(*) FROM generate_series(1, 1000000000)";
    assert!(matches!(
        run(slow).await,
        Err(RagoError::ToolTimeout { .. })
    ));
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM rago_tool_test")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 5);
}
