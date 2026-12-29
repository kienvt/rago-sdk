#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rago_acp::{
    ACP_PROTOCOL_VERSION, AcpClient, AcpContentBlock, AcpServer, ClientCapabilities,
    FnPermissionHandler, FsCapabilities, PermissionOutcome, StopReason,
};
use rago_agent::{AgentFactory, ToolRegistry};
use rago_core::{
    HookRegistry, MockModel, ModelResponse, RunEvent, TaintLevel, TokenUsage, Tool,
    ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_provider::ProviderRegistry;
use rago_security::{AuditSink, PolicyGate, SecurityGuard};
use rago_storage::InMemoryStore;
use serde_json::json;
use tokio::io::BufReader;

struct DemoWriteTool;

#[async_trait::async_trait]
impl Tool for DemoWriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_demo".to_string(),
            description: "Write demo file".to_string(),
            parameters_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            capabilities: vec![ToolCapability::WriteFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &rago_core::RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, rago_core::RagoError> {
        Ok(ToolOutput::ok("written"))
    }
}

#[tokio::test]
async fn acp_client_and_server_duplex_loopback_streams_updates_and_requests_permission() {
    // 1. Build a real Rago Agent with PolicyGate requiring approval (`Ask`) on WriteFs
    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock.push_response(ModelResponse {
        thinking: Some("Cần ghi file main.rs".to_string()),
        text: "Đang xử lý yêu cầu.".to_string(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_write".to_string(),
            name: "write_demo".to_string(),
            arguments: json!({"path": "main.rs"}),
        }],
        usage: TokenUsage::default(),
    });

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);
    let mut tools = ToolRegistry::new();
    tools.register(DemoWriteTool);

    let policy = PolicyGate::from_toml_str(
        r#"
[[rules]]
id = "ask-write"
decision = "ask"
capability = "write_fs"
"#,
    )
    .unwrap();
    let guard = SecurityGuard::new(policy, AuditSink::default());
    let storage = Arc::new(InMemoryStore::new());

    let yaml = r#"
id: acp-coder
name: Rago ACP Coder
instructions: Coding agent over ACP
model:
  provider: openai
  model_id: gpt-5-mini
"#;
    let agent = Arc::new(
        AgentFactory::from_yaml_str(yaml, &providers, tools, HookRegistry::new())
            .unwrap()
            .with_security(guard)
            .with_storage(storage),
    );

    // 2. Wire AcpServer and AcpClient over in-memory duplex pipes (zero external processes!)
    let (client_stream, server_stream) = tokio::io::duplex(16 * 1024);
    let (server_read, server_write) = tokio::io::split(server_stream);
    let (client_read, client_write) = tokio::io::split(client_stream);

    let server = AcpServer::new(agent).with_agent_info("rago-acp-coder", "0.1.0");
    let server_task = tokio::spawn(async move {
        let _ = server
            .serve_io(BufReader::new(server_read), server_write)
            .await;
    });

    let saw_permission_cb = Arc::new(AtomicBool::new(false));
    let saw_perm_clone = Arc::clone(&saw_permission_cb);
    let client = AcpClient::from_io(
        BufReader::new(client_read),
        client_write,
        Arc::new(FnPermissionHandler(move |req| {
            if req.tool_name == "write_demo" {
                saw_perm_clone.store(true, Ordering::SeqCst);
            }
            PermissionOutcome::RejectOnce
        })),
    );

    // 3. Handshake `initialize` -> `session/new` -> `session/prompt`
    let init = client
        .initialize(ClientCapabilities {
            fs: FsCapabilities {
                read_text_file: true,
                write_text_file: true,
            },
            terminal: true,
        })
        .await
        .unwrap();
    assert_eq!(init.protocol_version, ACP_PROTOCOL_VERSION);
    assert_eq!(init.agent_info.name, "rago-acp-coder");

    let sess = client.session_new("/workspace/demo", vec![]).await.unwrap();
    assert!(sess.session_id.starts_with("acp_"));

    let (prompt_res, events) = client
        .prompt_collect(
            &sess.session_id,
            vec![AcpContentBlock::Text {
                text: "Sửa file main.rs".to_string(),
            }],
        )
        .await
        .unwrap();

    // Cooperative permission callback MUST have been triggered & returned Refusal on RejectOnce!
    assert!(saw_permission_cb.load(Ordering::SeqCst));
    assert_eq!(prompt_res.stop_reason, StopReason::Refusal);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RunEvent::ThinkingDelta { text } if text.contains("main.rs")))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RunEvent::TextDelta { text } if text.contains("Đang xử lý")))
    );

    drop(client);
    let _ = server_task.await;
}
