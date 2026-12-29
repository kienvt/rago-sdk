use std::sync::Arc;

use rago::{
    AgentFactory, AuditSink, HookRegistry, InMemoryStore, McpManager, McpServerConfig, Member,
    MockModel, ModelResponse, NoOpAuditExporter, ProviderRegistry, RunContext, RunInput,
    SkillNamespace, SkillRegistry, TokenUsage, ToolCallRequest, ToolRegistry, skill_meta_tools,
};
use serde_json::json;
use tempfile::tempdir;

const DEMO_MCP_SERVER_PY: &str = r#"
import json, sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    method = req.get("method")
    req_id = req.get("id")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "demo-vn-mcp", "version": "1.0.0"}
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [{
                    "name": "lookup_decree",
                    "description": "Tra cứu số hiệu văn bản hành chính từ MCP server ngoài",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"code": {"type": "string"}},
                        "required": ["code"]
                    }
                }]
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        code = req.get("params", {}).get("arguments", {}).get("code", "")
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{
                    "type": "text",
                    "text": f"Văn bản {code}: Hiệu lực thi hành từ 2026 — nguồn MCP ngoài"
                }],
                "isError": False
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("==============================================================");
    println!("  Rago SDK — MCP Client (rmcp) & SKILL.md Live Demo (M3)");
    println!("==============================================================\n");

    let tmp = tempdir()?;

    // 1. Connect to a real stdio MCP server via official `rmcp`
    let mcp_script = tmp.path().join("demo_mcp.py");
    std::fs::write(&mcp_script, DEMO_MCP_SERVER_PY)?;

    let mut mcp = McpManager::new();
    mcp.connect_server(McpServerConfig::stdio(
        "congbao",
        "python3",
        vec!["-u".to_string(), mcp_script.to_string_lossy().into_owned()],
    ))
    .await?;

    let mcp_tools = mcp.discover_all_tools().await?;
    println!("[1/3] MCP Tools phát hiện qua rmcp (auto-namespaced + Untrusted):");
    for t in &mcp_tools {
        let def = t.definition();
        println!(
            "  - {} (default_taint={:?}): {}",
            def.name, def.default_taint, def.description
        );
    }

    // 2. Register a sample SKILL.md with Progressive Disclosure + blake3 audit
    let skill_dir = tmp.path().join("vn-citation-skill");
    std::fs::create_dir_all(skill_dir.join("references"))?;
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: vn-citation\ndescription: Quy tắc trích dẫn Số hiệu, Điều, Khoản văn bản pháp quy VN.\nversion: \"1.0.0\"\n---\n\n# Quy tắc trích dẫn\nLuôn đọc `references/format.md` trước khi kết luận.\n",
    )?;
    std::fs::write(
        skill_dir.join("references/format.md"),
        "Mẫu trích dẫn chuẩn: [Số hiệu] — Điều X, Khoản Y (Còn hiệu lực).",
    )?;

    let audit_store = Arc::new(InMemoryStore::new());
    let audit_sink = AuditSink::new(Some(audit_store.clone()), Arc::new(NoOpAuditExporter));
    let mut skills = SkillRegistry::new(audit_sink);
    let reg = skills.register_dir(SkillNamespace::External, &skill_dir, None)?;
    println!("\n[2/3] Đăng ký SKILL.md với blake3 hash:");
    println!("  - qualified_name: {}", reg.qualified_name);
    println!("  - blake3_hash   : {}", reg.skill.blake3_hash);
    println!(
        "  - Progressive Disclosure prompt:\n{}",
        skills.progressive_disclosure_prompt()
    );

    // 3. Run Agent invoking BOTH `ext:vn-citation` skill AND `congbao__lookup_decree` MCP tool
    println!("\n[3/3] Agent tự gọi load_skill -> read_skill_resource -> congbao__lookup_decree:");
    let mut tools = ToolRegistry::new();
    for t in mcp_tools {
        tools.register_arc(t);
    }
    for t in skill_meta_tools(skills.into_shared()) {
        tools.register_arc(t);
    }

    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![
            ToolCallRequest {
                call_id: "c_skill".to_string(),
                name: "load_skill".to_string(),
                arguments: json!({"name": "ext:vn-citation"}),
            },
            ToolCallRequest {
                call_id: "c_mcp".to_string(),
                name: "congbao__lookup_decree".to_string(),
                arguments: json!({"code": "134/2025/QH15"}),
            },
        ],
        usage: TokenUsage::default(),
    });
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_ref".to_string(),
            name: "read_skill_resource".to_string(),
            arguments: json!({"name": "ext:vn-citation", "relative_path": "references/format.md"}),
        }],
        usage: TokenUsage::default(),
    });
    mock.push_text("Trích dẫn chuẩn: [134/2025/QH15] — Luật Trí tuệ nhân tạo (Còn hiệu lực) ✅");

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);

    let agent = AgentFactory::from_yaml_file(
        "configs/agent.example.yaml",
        &providers,
        tools,
        HookRegistry::new(),
    )?;
    let out = agent
        .run(
            RunContext::new(),
            RunInput::new("Tra cứu văn bản 134/2025/QH15 theo đúng quy tắc trích dẫn"),
        )
        .await?;
    println!("  Agent output: {}", out.text);

    let audits = audit_store.list_audit_logs()?;
    println!(
        "  Skill Audit Trail ({} bản ghi có blake3_hash):",
        audits.len()
    );
    for a in audits {
        println!(
            "    - action={} blake3={}",
            a.action,
            a.details
                .get("blake3_hash")
                .and_then(|v| v.as_str())
                .unwrap_or("-")
        );
    }

    mcp.shutdown_all().await;
    println!("\n=== M3 MCP & Skills Demo hoàn tất 100% ===");
    Ok(())
}
