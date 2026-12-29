use std::sync::Arc;

use rago::{
    AgentFactory, BashAstInspector, HarnessContext, HookRegistry, Member, MockModel, ModelResponse,
    PolicyGate, ProviderRegistry, RunContext, RunInput, TokenUsage, ToolCallRequest, ToolRegistry,
    all_harness_tools, default_os_sandbox,
};
use serde_json::json;
use tempfile::tempdir;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("==============================================================");
    println!("  Rago SDK — Terminal Harness & OS Sandbox Live Demo (M3)");
    println!("==============================================================\n");

    let sandbox = default_os_sandbox();
    println!("Active OS Sandbox Backend: {}\n", sandbox.backend_name());

    // 1. Create an isolated temp repo with a deliberate bug
    let ws = tempdir()?;
    let outside = tempdir()?;
    let outside_secret = outside.path().join("outside_secret.env");
    std::fs::write(&outside_secret, "DB_PASSWORD=top_secret_outside")?;

    std::fs::write(
        ws.path().join("math_utils.py"),
        "def sum_all(xs):\n    return sum(xs) + 1  # BUG\n",
    )?;
    std::fs::write(
        ws.path().join("test_math.py"),
        "from math_utils import sum_all\nassert sum_all([10, 20, 12]) == 42\nprint('REPO_TESTS_GREEN ✅')\n",
    )?;

    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(&outside_secret, ws.path().join("evil_symlink.env"));
    }

    let shell_policy = PolicyGate::from_toml_file("configs/policy.example.toml")?;
    let hctx = Arc::new(
        HarnessContext::new(ws.path())?
            .with_sandbox(sandbox)
            .with_network_allowed(false)
            .with_shell_policy(shell_policy),
    );

    // 2. Demonstrate Workspace Root Jail blocking symlink escape
    println!("[1/4] Workspace Root Jail chống Symlink Escape & Path Traversal:");
    let tools_vec = all_harness_tools(Arc::clone(&hctx));
    let mut tools = ToolRegistry::new();
    for t in &tools_vec {
        tools.register_arc(Arc::clone(t));
    }

    if let Some(read_tool) = tools.get("read_file") {
        let res = read_tool
            .execute(&RunContext::new(), json!({"path": "evil_symlink.env"}))
            .await;
        println!("  read_file(evil_symlink.env) -> {:?}", res.err());
    }

    // 3. Demonstrate tree-sitter-bash AST inspection catching hidden subshell command
    println!("\n[2/4] tree-sitter-bash AST Inspection phát hiện lệnh ẩn trong $(...):");
    let sneaky_cmd = "echo ok && echo $(rm -rf /)";
    let report = BashAstInspector::inspect(sneaky_cmd)?;
    println!("  Command : {sneaky_cmd}");
    println!(
        "  AST cmds: {:?} (subshell={}, cmd_subst={})",
        report.commands, report.has_subshell, report.has_command_substitution
    );
    if let Some(exec_tool) = tools.get("exec_command") {
        let blocked = exec_tool
            .execute(&RunContext::new(), json!({"command": sneaky_cmd}))
            .await;
        println!("  Policy  : {:?}", blocked.err());
    }

    // 4. Demonstrate env scrubbing inside OS sandbox
    println!("\n[3/4] Lọc sạch biến môi trường trong OS Sandbox:");
    if let Some(exec_tool) = tools.get("exec_command") {
        let env_out = exec_tool
            .execute(&RunContext::new(), json!({"command": "env"}))
            .await?;
        let leaked = env_out.content.contains("OPENAI_API_KEY=");
        println!("  OPENAI_API_KEY bị rò rỉ? {leaked} (an toàn: {})", !leaked);
    }

    // 5. Agent reads, fixes, and tests the real repo inside the OS Sandbox!
    println!("\n[4/4] Agent sửa bug và chạy test repo thật trong OS Sandbox:");
    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "read_file".to_string(),
            arguments: json!({"path": "math_utils.py"}),
        }],
        usage: TokenUsage::default(),
    });
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c2".to_string(),
            name: "edit_file".to_string(),
            arguments: json!({
                "path": "math_utils.py",
                "target": "return sum(xs) + 1  # BUG",
                "replacement": "return sum(xs)"
            }),
        }],
        usage: TokenUsage::default(),
    });
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c3".to_string(),
            name: "exec_command".to_string(),
            arguments: json!({"command": "python3 test_math.py"}),
        }],
        usage: TokenUsage::default(),
    });
    mock.push_text(
        "Đã sửa lỗi hàm `sum_all` và xác minh `python3 test_math.py` PASS trong OS Sandbox!",
    );

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock.clone());

    let agent = AgentFactory::from_yaml_file(
        "configs/agent.example.yaml",
        &providers,
        tools,
        HookRegistry::new(),
    )?;
    let out = agent
        .run(
            RunContext::new(),
            RunInput::new("Đọc math_utils.py, sửa lỗi và chạy test_math.py"),
        )
        .await?;
    println!("  Agent output: {}", out.text);
    println!("  Turns: {}", out.turns);
    println!("\n=== M3 Harness & Sandbox Demo hoàn tất 100% ===");
    Ok(())
}
