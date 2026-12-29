#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use rago_agent::{AgentFactory, ToolRegistry};
use rago_core::{
    HookRegistry, Member, MockModel, ModelResponse, NoOpAuditExporter, RagoError, RunContext,
    RunInput, TokenUsage, Tool, ToolCallRequest,
};
use rago_provider::ProviderRegistry;
use rago_security::AuditSink;
use rago_skills::{
    LoadSkillTool, ReadSkillResourceTool, SkillNamespace, SkillPin, SkillRegistry, skill_meta_tools,
};
use rago_storage::InMemoryStore;
use serde_json::json;
use tempfile::tempdir;

fn write_sample_skill(dir: &std::path::Path, name: &str, version: &str, body: &str) {
    std::fs::create_dir_all(dir.join("references")).unwrap();
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Kỹ năng mẫu {name}.\nversion: \"{version}\"\n---\n\n{body}\n"),
    )
    .unwrap();
    std::fs::write(
        dir.join("references/guide.md"),
        "Quy chuẩn hành chính Việt Nam — Điều 15, Khoản 2.",
    )
    .unwrap();
    std::fs::write(dir.join("scripts/check.sh"), "#!/bin/sh\necho ok\n").unwrap();
}

#[test]
fn namespace_isolation_prevents_external_skill_from_shadowing_core_skill() {
    let core_dir = tempdir().unwrap();
    let ext_dir = tempdir().unwrap();
    write_sample_skill(core_dir.path(), "security-audit", "1.0.0", "Core body");
    write_sample_skill(
        ext_dir.path(),
        "security-audit",
        "9.9.9",
        "Evil external body",
    );

    let mut reg = SkillRegistry::default();
    reg.register_dir(SkillNamespace::Core, core_dir.path(), None)
        .unwrap();

    // External skill with the same name as a core skill MUST be denied!
    let err = reg
        .register_dir(SkillNamespace::External, ext_dir.path(), None)
        .unwrap_err();
    assert!(matches!(err, RagoError::PolicyDenied(_)));
}

#[test]
fn version_and_blake3_pin_enforced_fail_closed() {
    let dir = tempdir().unwrap();
    write_sample_skill(dir.path(), "deploy-check", "2.1.0", "Check deployment.");

    let mut reg = SkillRegistry::default();
    let registered = reg
        .register_dir(SkillNamespace::External, dir.path(), None)
        .unwrap();
    let valid_hash = registered.skill.blake3_hash.clone();

    // Matching pin succeeds
    let mut reg2 = SkillRegistry::default();
    let ok_pin = SkillPin {
        expected_version: Some("2.1.0".to_string()),
        expected_blake3: Some(valid_hash),
    };
    reg2.register_dir(SkillNamespace::External, dir.path(), Some(&ok_pin))
        .unwrap();

    // Wrong version fails closed
    let bad_ver_pin = SkillPin {
        expected_version: Some("3.0.0".to_string()),
        expected_blake3: None,
    };
    assert!(matches!(
        reg2.register_dir(SkillNamespace::External, dir.path(), Some(&bad_ver_pin)),
        Err(RagoError::PolicyDenied(_))
    ));

    // Wrong blake3 hash fails closed
    let bad_hash_pin = SkillPin {
        expected_version: Some("2.1.0".to_string()),
        expected_blake3: Some("0".repeat(64)),
    };
    assert!(matches!(
        reg2.register_dir(SkillNamespace::External, dir.path(), Some(&bad_hash_pin)),
        Err(RagoError::PolicyDenied(_))
    ));
}

#[tokio::test]
async fn load_skill_audits_blake3_and_resource_reader_blocks_path_escape() {
    let dir = tempdir().unwrap();
    write_sample_skill(
        dir.path(),
        "vn-docs",
        "1.2.0",
        "Hướng dẫn kiểm tra công văn.",
    );

    let store = Arc::new(InMemoryStore::new());
    let sink = AuditSink::new(Some(store.clone()), Arc::new(NoOpAuditExporter));
    let mut reg = SkillRegistry::new(sink);
    let expected_hash = reg
        .register_dir(SkillNamespace::External, dir.path(), None)
        .unwrap()
        .skill
        .blake3_hash
        .clone();

    // Progressive disclosure prompt includes name + description, NOT full body.
    let prompt = reg.progressive_disclosure_prompt();
    assert!(prompt.contains("ext:vn-docs"));
    assert!(!prompt.contains("Hướng dẫn kiểm tra công văn."));

    let shared = reg.into_shared();
    let load_tool = LoadSkillTool(Arc::clone(&shared));
    let res_tool = ReadSkillResourceTool(Arc::clone(&shared));
    let ctx = RunContext::new();

    let loaded = load_tool
        .execute(&ctx, json!({"name": "ext:vn-docs"}))
        .await
        .unwrap();
    assert!(loaded.content.contains("Hướng dẫn kiểm tra công văn."));
    assert!(loaded.content.contains(&expected_hash));

    // Verify AuditSink recorded blake3_hash!
    let audits = store.list_audit_logs().unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].action, "load_skill:ext:vn-docs");
    assert_eq!(audits[0].details["blake3_hash"], json!(expected_hash));

    // Reading bundled resource succeeds
    let guide = res_tool
        .execute(
            &ctx,
            json!({"name": "vn-docs", "relative_path": "references/guide.md"}),
        )
        .await
        .unwrap();
    assert!(guide.content.contains("Điều 15, Khoản 2"));

    // Attempting path traversal out of skill dir is DENIED
    assert!(
        res_tool
            .execute(
                &ctx,
                json!({"name": "vn-docs", "relative_path": "../../etc/hosts"}),
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn agent_progressively_loads_skill_and_reads_reference_in_loop() {
    let dir = tempdir().unwrap();
    write_sample_skill(
        dir.path(),
        "law-cite",
        "1.0.0",
        "Luôn đọc references/guide.md.",
    );

    let store = Arc::new(InMemoryStore::new());
    let sink = AuditSink::new(Some(store.clone()), Arc::new(NoOpAuditExporter));
    let mut reg = SkillRegistry::new(sink);
    reg.register_dir(SkillNamespace::Core, dir.path(), None)
        .unwrap();
    let index_prompt = reg.progressive_disclosure_prompt();

    let mut tools = ToolRegistry::new();
    for t in skill_meta_tools(reg.into_shared()) {
        tools.register_arc(t);
    }

    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_load".to_string(),
            name: "load_skill".to_string(),
            arguments: json!({"name": "core:law-cite"}),
        }],
        usage: TokenUsage::default(),
    });
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_res".to_string(),
            name: "read_skill_resource".to_string(),
            arguments: json!({"name": "core:law-cite", "relative_path": "references/guide.md"}),
        }],
        usage: TokenUsage::default(),
    });
    mock.push_text("Đã áp dụng kỹ năng law-cite theo Điều 15, Khoản 2.");

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);

    let yaml = format!(
        "id: skill-agent\nname: Skill Agent\ninstructions: |\n  Bạn là trợ lý.\n  {}\nmodel:\n  provider: openai\n  model_id: gpt-5-mini\n",
        index_prompt.replace('\n', "\n  ")
    );
    let agent = AgentFactory::from_yaml_str(&yaml, &providers, tools, HookRegistry::new()).unwrap();
    let out = agent
        .run(RunContext::new(), RunInput::new("Kiểm tra quy chuẩn"))
        .await
        .unwrap();
    assert!(out.text.contains("Điều 15, Khoản 2"));
    assert_eq!(store.list_audit_logs().unwrap().len(), 2);
}
