#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use rago_core::{RagoError, RunContext, TaintLevel, Tool};
use rago_harness::{
    CsvInspectTool, HttpFetchConfig, HttpFetchTool, SqlReadOnlyTool, WorkspaceJail,
    is_read_only_sql,
};
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tempfile::tempdir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn issue1_11_sql_readonly_http_fetch_and_csv_inspect_toolkits() {
    // 1. SqlReadOnlyTool
    assert!(is_read_only_sql("SELECT id, name FROM users LIMIT 10;"));
    assert!(is_read_only_sql(
        "WITH cte AS (SELECT 1 AS x) SELECT * FROM cte"
    ));
    assert!(!is_read_only_sql("DROP TABLE users"));
    assert!(!is_read_only_sql("INSERT INTO users VALUES (1, 'a')"));
    assert!(!is_read_only_sql("SELECT 1; DELETE FROM users"));
    assert!(!is_read_only_sql("PRAGMA foreign_keys = OFF"));

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("analytics.db");
    {
        let opts = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new().connect_with(opts).await.unwrap();
        sqlx::query("CREATE TABLE invoices (id INTEGER PRIMARY KEY, region TEXT, amount REAL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO invoices VALUES (1, 'Hà Nội', 1500.5), (2, 'Đà Nẵng', 920.0)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    let sql_tool = SqlReadOnlyTool::open_sqlite_file(&db_path).await.unwrap();
    let res = sql_tool
        .execute(
            &RunContext::new(),
            json!({"query": "SELECT id, region, amount FROM invoices ORDER BY id ASC"}),
        )
        .await
        .unwrap();
    let parsed: Value = serde_json::from_str(&res.content).unwrap();
    assert_eq!(parsed["row_count"], 2);
    assert_eq!(parsed["rows"][0]["region"], "Hà Nội");

    let denied = sql_tool
        .execute(&RunContext::new(), json!({"query": "DELETE FROM invoices"}))
        .await
        .unwrap_err();
    assert!(matches!(denied, RagoError::PolicyDenied(_)));

    // 2. HttpFetchTool (allowlist + no redirect + Untrusted taint)
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/status"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"healthy": true})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/redirect"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "https://evil.example"))
        .mount(&server)
        .await;

    let http_tool = HttpFetchTool::new(HttpFetchConfig {
        allowed_hosts: vec!["127.0.0.1".to_string()],
        ..Default::default()
    })
    .unwrap();

    let ok = http_tool
        .execute(
            &RunContext::new(),
            json!({"url": format!("{}/api/status", server.uri())}),
        )
        .await
        .unwrap();
    assert_eq!(ok.taint, TaintLevel::Untrusted);
    let body: Value = serde_json::from_str(&ok.content).unwrap();
    assert_eq!(body["status"], 200);
    assert!(body["body"].as_str().unwrap().contains("healthy"));

    // Redirect returns raw 302 without following!
    let redir = http_tool
        .execute(
            &RunContext::new(),
            json!({"url": format!("{}/api/redirect", server.uri())}),
        )
        .await
        .unwrap();
    let redir_val: Value = serde_json::from_str(&redir.content).unwrap();
    assert_eq!(redir_val["status"], 302);

    // Non-allowlisted host MUST be denied
    let blocked = http_tool
        .execute(
            &RunContext::new(),
            json!({"url": "https://example.com/secret"}),
        )
        .await
        .unwrap_err();
    assert!(matches!(blocked, RagoError::PolicyDenied(_)));

    // 3. CsvInspectTool (WorkspaceJail + schema/head/filter + path escape blocked)
    let csv_path = dir.path().join("staff.csv");
    std::fs::write(
        &csv_path,
        "id,name,city\n1,\"Nguyễn An\",Hà Nội\n2,\"Trần Bình\",TP.HCM\n3,\"Lê Cường\",Hà Nội\n",
    )
    .unwrap();

    let jail = Arc::new(WorkspaceJail::new(dir.path()).unwrap());
    let csv_tool = CsvInspectTool::new(jail);

    let filtered = csv_tool
        .execute(
            &RunContext::new(),
            json!({"path": "staff.csv", "action": "filter", "column": "city", "contains": "hà nội"}),
        )
        .await
        .unwrap();
    let csv_val: Value = serde_json::from_str(&filtered.content).unwrap();
    assert_eq!(csv_val["total_rows"], 3);
    assert_eq!(csv_val["returned_rows"], 2);
    assert_eq!(csv_val["rows"][0]["name"], "Nguyễn An");

    let outside_dir = tempfile::tempdir().unwrap();
    let outside_file = outside_dir.path().join("secret.csv");
    std::fs::write(&outside_file, "secret\n42\n").unwrap();
    let escape = csv_tool
        .execute(
            &RunContext::new(),
            json!({"path": outside_file.to_string_lossy()}),
        )
        .await
        .unwrap_err();
    assert!(matches!(escape, RagoError::PolicyDenied(_)));
}
