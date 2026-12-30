#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rago_core::{RunContext, Tool};
use rago_harness::{
    DirectSandbox, ExecCommandTool, HarnessContext, JobState, SandboxBackend, SandboxExecSpec,
    build_bubblewrap_args, default_os_sandbox, sandbox_container_cwd,
};
use serde_json::json;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn issue54_bubblewrap_mounts_lib64_maps_cwd_and_os_sandbox_runs_pwd_and_ls() {
    let dir = tempdir().unwrap();
    let sub = dir.path().join("subdir");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("hello.txt"), "hi").unwrap();

    let spec = SandboxExecSpec {
        workspace_root: dir.path().to_path_buf(),
        cwd: sub.clone(),
        command: "pwd && ls".to_string(),
        extra_env: BTreeMap::new(),
        network_allowed: false,
        timeout: Duration::from_secs(5),
        use_pty: false,
    };

    // #54: Bubblewrap args MUST include `/lib64` via `--ro-bind-try` AND `--chdir /workspace/subdir`!
    let args = build_bubblewrap_args(&spec);
    assert!(
        args.windows(3)
            .any(|w| w[0] == "--ro-bind-try" && w[1] == "/lib64" && w[2] == "/lib64"),
        "#54: bwrap args missing /lib64 mount: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--chdir" && w[1] == "/workspace/subdir"),
        "#54: bwrap args ignored cwd subdir: {args:?}"
    );
    assert_eq!(sandbox_container_cwd(&spec), "/workspace/subdir");

    // #54: Run real `pwd && ls` inside the native OS sandbox (Seatbelt on macOS, bwrap on Linux)!
    let native = default_os_sandbox();
    if native.backend_name() != "unavailable" {
        let out = native.exec(spec, CancellationToken::new()).await.unwrap();
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
        assert!(out.stdout.contains("subdir"), "stdout: {}", out.stdout);
        assert!(out.stdout.contains("hello.txt"), "stdout: {}", out.stdout);
    }
}

#[tokio::test]
async fn issue55_timeout_ceiling_clamps_model_timeout_and_bounded_capture_survives_noisy_output() {
    let dir = tempdir().unwrap();
    let hctx = Arc::new(
        HarnessContext::new(dir.path())
            .unwrap()
            .with_sandbox(Arc::new(DirectSandbox))
            .with_max_timeout(Duration::from_secs(1)),
    );
    let exec_tool = ExecCommandTool(hctx);

    // #55: Model asks for 99999s timeout, but max_timeout=1s clamps it cleanly!
    let started = std::time::Instant::now();
    let out = exec_tool
        .execute(
            &RunContext::new(),
            json!({"command": "sleep 10", "timeout_secs": 99999}),
        )
        .await
        .unwrap();
    assert!(out.content.contains("timed_out=true"));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "#55: timeout ceiling was not enforced!"
    );

    // #55: Command outputting > 3 MiB is capped smoothly in RAM without OOM!
    let noisy = DirectSandbox
        .exec(
            SandboxExecSpec {
                workspace_root: dir.path().to_path_buf(),
                cwd: dir.path().to_path_buf(),
                command: "head -c 3500000 /dev/zero | tr '\\0' 'A'".to_string(),
                extra_env: BTreeMap::new(),
                network_allowed: false,
                timeout: Duration::from_secs(10),
                use_pty: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(noisy.stdout.len() < 2 * 1024 * 1024 + 512);
    assert!(noisy.stdout.contains("truncated at capture memory cap"));
}

#[tokio::test]
async fn issue56_pty_kills_child_on_timeout_and_background_job_cancels_with_run() {
    let dir = tempdir().unwrap();

    // #56a: PTY timeout kills child quickly and marks timed_out=true!
    let started = std::time::Instant::now();
    let pty_out = DirectSandbox
        .exec(
            SandboxExecSpec {
                workspace_root: dir.path().to_path_buf(),
                cwd: dir.path().to_path_buf(),
                command: "sleep 30".to_string(),
                extra_env: BTreeMap::new(),
                network_allowed: false,
                timeout: Duration::from_millis(300),
                use_pty: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(pty_out.timed_out);
    assert!(started.elapsed() < Duration::from_secs(3));

    // #56b: Background job launched via ExecCommandTool is linked to `ctx.cancel`!
    let hctx = Arc::new(
        HarnessContext::new(dir.path())
            .unwrap()
            .with_sandbox(Arc::new(DirectSandbox)),
    );
    let exec_tool = ExecCommandTool(Arc::clone(&hctx));
    let ctx = RunContext::new();
    let res = exec_tool
        .execute(&ctx, json!({"command": "sleep 30", "background": true}))
        .await
        .unwrap();
    let val: serde_json::Value = serde_json::from_str(&res.content).unwrap();
    let job_id = val["job_id"].as_str().unwrap().to_string();

    // Cancel the parent run -> background job MUST transition to Killed automatically!
    ctx.cancel.cancel();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let snap = hctx.jobs.status(&job_id).unwrap();
    assert_eq!(
        snap.state,
        JobState::Killed,
        "#56: background job survived parent run cancellation!"
    );
}
