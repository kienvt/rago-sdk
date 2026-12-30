use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use globset::{Glob, GlobSetBuilder};
use ignore::WalkBuilder;
use rago_core::{
    RagoError, RunContext, TaintLevel, Tool, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_security::{PolicyAction, PolicyDecision, PolicyGate};
use regex::Regex;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::ast::BashAstInspector;
use crate::jail::WorkspaceJail;
use crate::jobs::JobManager;
use crate::output::process_output;
use crate::sandbox::{SandboxBackend, SandboxExecSpec, default_os_sandbox};

/// Shared configuration and sandbox context for all 8 terminal harness tools.
#[derive(Clone)]
pub struct HarnessContext {
    pub jail: WorkspaceJail,
    pub sandbox: Arc<dyn SandboxBackend>,
    pub jobs: JobManager,
    pub spill_dir: PathBuf,
    pub max_output_bytes: usize,
    pub default_timeout: Duration,
    /// Hard upper ceiling on per-command timeout requested by the model (#55).
    pub max_timeout: Duration,
    pub network_allowed: bool,
    pub shell_policy: Option<PolicyGate>,
}

impl HarnessContext {
    pub fn new(workspace_root: impl AsRef<std::path::Path>) -> Result<Self, RagoError> {
        let jail = WorkspaceJail::new(workspace_root)?;
        let spill_dir = jail.root().join(".rago_spill");
        Ok(Self {
            jail,
            sandbox: default_os_sandbox(),
            jobs: JobManager::new(),
            spill_dir,
            max_output_bytes: 16 * 1024,
            default_timeout: Duration::from_secs(30),
            max_timeout: Duration::from_secs(300),
            network_allowed: false,
            shell_policy: None,
        })
    }

    pub fn with_sandbox(mut self, sandbox: Arc<dyn SandboxBackend>) -> Self {
        self.sandbox = sandbox;
        self
    }

    pub fn with_max_output_bytes(mut self, max_bytes: usize) -> Self {
        self.max_output_bytes = max_bytes.max(128);
        self
    }

    pub fn with_default_timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = timeout;
        if timeout > self.max_timeout {
            self.max_timeout = timeout;
        }
        self
    }

    /// Sets the hard maximum timeout ceiling any model call to `exec_command` can request (#55).
    pub fn with_max_timeout(mut self, max_timeout: Duration) -> Self {
        self.max_timeout = max_timeout.max(Duration::from_secs(1));
        self
    }

    pub fn with_network_allowed(mut self, allowed: bool) -> Self {
        self.network_allowed = allowed;
        self
    }

    pub fn with_shell_policy(mut self, policy: PolicyGate) -> Self {
        self.shell_policy = Some(policy);
        self
    }
}

/// Returns all 8 standard Terminal Harness tools bound to `ctx`.
pub fn all_harness_tools(ctx: Arc<HarnessContext>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadFileTool(Arc::clone(&ctx))),
        Arc::new(WriteFileTool(Arc::clone(&ctx))),
        Arc::new(EditFileTool(Arc::clone(&ctx))),
        Arc::new(ListDirTool(Arc::clone(&ctx))),
        Arc::new(GrepSearchTool(Arc::clone(&ctx))),
        Arc::new(ExecCommandTool(Arc::clone(&ctx))),
        Arc::new(JobStatusTool(Arc::clone(&ctx))),
        Arc::new(JobKillTool(ctx)),
    ]
}

fn schema_value<T: JsonSchema>() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(T))
        .unwrap_or_else(|_| json!({"type": "object", "properties": {}}))
}

// ============================================================================
// 1. read_file
// ============================================================================

#[derive(Deserialize, JsonSchema)]
struct ReadFileArgs {
    /// Relative path inside the workspace.
    path: String,
    /// Optional 1-based start line (inclusive).
    start_line: Option<usize>,
    /// Optional 1-based end line (inclusive).
    end_line: Option<usize>,
}

pub struct ReadFileTool(pub Arc<HarnessContext>);

#[async_trait]
impl Tool for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read_file".to_string(),
            description: "Read a text file inside the workspace root jail.".to_string(),
            parameters_schema: schema_value::<ReadFileArgs>(),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Untrusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: ReadFileArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "read_file".to_string(),
                reason: e.to_string(),
            })?;
        let target = self.0.jail.resolve_existing(&parsed.path)?;
        let content =
            tokio::fs::read_to_string(&target)
                .await
                .map_err(|e| RagoError::ToolExecution {
                    tool: "read_file".to_string(),
                    reason: format!("failed reading '{}': {e}", parsed.path),
                })?;

        let lines: Vec<&str> = content.lines().collect();
        let start = parsed.start_line.unwrap_or(1).max(1);
        let end = parsed.end_line.unwrap_or(lines.len()).min(lines.len());
        let sliced = if start > lines.len() || start > end {
            String::new()
        } else {
            lines[(start - 1)..end]
                .iter()
                .enumerate()
                .map(|(idx, line)| format!("{}: {line}", start + idx))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let processed = process_output(&sliced, self.0.max_output_bytes, Some(&self.0.spill_dir));
        Ok(ToolOutput::untrusted(processed.text))
    }
}

// ============================================================================
// 2. write_file
// ============================================================================

#[derive(Deserialize, JsonSchema)]
struct WriteFileArgs {
    /// Relative path inside the workspace.
    path: String,
    /// Full file contents to write.
    content: String,
}

pub struct WriteFileTool(pub Arc<HarnessContext>);

#[async_trait]
impl Tool for WriteFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_file".to_string(),
            description: "Create or overwrite a file strictly inside the workspace root jail."
                .to_string(),
            parameters_schema: schema_value::<WriteFileArgs>(),
            capabilities: vec![ToolCapability::WriteFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: WriteFileArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "write_file".to_string(),
                reason: e.to_string(),
            })?;
        let target = self.0.jail.resolve_for_write(&parsed.path)?;
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| RagoError::ToolExecution {
                    tool: "write_file".to_string(),
                    reason: format!("failed creating parent directories: {e}"),
                })?;
        }
        tokio::fs::write(&target, parsed.content.as_bytes())
            .await
            .map_err(|e| RagoError::ToolExecution {
                tool: "write_file".to_string(),
                reason: format!("failed writing '{}': {e}", parsed.path),
            })?;
        Ok(ToolOutput::ok(format!(
            "Wrote {} bytes to {}",
            parsed.content.len(),
            parsed.path
        )))
    }
}

// ============================================================================
// 3. edit_file
// ============================================================================

#[derive(Deserialize, JsonSchema)]
struct EditFileArgs {
    /// Relative path inside the workspace.
    path: String,
    /// Exact non-empty text to replace.
    target: String,
    /// Replacement text.
    replacement: String,
    /// Whether to replace all occurrences when `target` matches multiple places (defaults to `false`).
    #[serde(default)]
    replace_all: bool,
}

pub struct EditFileTool(pub Arc<HarnessContext>);

#[async_trait]
impl Tool for EditFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "edit_file".to_string(),
            description: "Replace exact text inside an existing workspace file.".to_string(),
            parameters_schema: schema_value::<EditFileArgs>(),
            capabilities: vec![ToolCapability::WriteFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: EditFileArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "edit_file".to_string(),
                reason: e.to_string(),
            })?;
        if parsed.target.is_empty() {
            return Err(RagoError::InvalidToolArgs {
                tool: "edit_file".to_string(),
                reason: "target must not be empty".to_string(),
            });
        }
        let target_path = self.0.jail.resolve_existing(&parsed.path)?;
        let content = tokio::fs::read_to_string(&target_path).await.map_err(|e| {
            RagoError::ToolExecution {
                tool: "edit_file".to_string(),
                reason: format!("failed reading '{}': {e}", parsed.path),
            }
        })?;
        let occurrences = content.matches(&parsed.target).count();
        if occurrences == 0 {
            return Err(RagoError::ToolExecution {
                tool: "edit_file".to_string(),
                reason: format!("target substring not found in '{}'", parsed.path),
            });
        }
        // #114: Reject ambiguous multi-location matches unless caller explicitly opts into `replace_all: true`.
        if occurrences > 1 && !parsed.replace_all {
            return Err(RagoError::ToolExecution {
                tool: "edit_file".to_string(),
                reason: format!(
                    "target matched {occurrences} occurrences in '{}'; provide more surrounding context or set replace_all=true",
                    parsed.path
                ),
            });
        }
        let updated = if parsed.replace_all {
            content.replace(&parsed.target, &parsed.replacement)
        } else {
            content.replacen(&parsed.target, &parsed.replacement, 1)
        };
        tokio::fs::write(&target_path, updated.as_bytes())
            .await
            .map_err(|e| RagoError::ToolExecution {
                tool: "edit_file".to_string(),
                reason: format!("failed writing '{}': {e}", parsed.path),
            })?;
        Ok(ToolOutput::ok(format!(
            "Replaced {occurrences} occurrence(s) in {}",
            parsed.path
        )))
    }
}

// ============================================================================
// 4. list_dir
// ============================================================================

#[derive(Deserialize, JsonSchema)]
struct ListDirArgs {
    /// Optional relative directory inside workspace (defaults to ".").
    path: Option<String>,
    /// Optional glob pattern filter (e.g. "**/*.rs").
    glob: Option<String>,
    /// Optional max results (defaults to 200).
    max_entries: Option<usize>,
}

pub struct ListDirTool(pub Arc<HarnessContext>);

#[async_trait]
impl Tool for ListDirTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "list_dir".to_string(),
            description: "List files and directories inside the workspace jail with optional glob."
                .to_string(),
            parameters_schema: schema_value::<ListDirArgs>(),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: ListDirArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "list_dir".to_string(),
                reason: e.to_string(),
            })?;
        let base_rel = parsed.path.as_deref().unwrap_or(".");
        let base = self.0.jail.resolve_existing(base_rel)?;
        let root = self.0.jail.root().to_path_buf();
        let max_entries = parsed.max_entries.unwrap_or(200).max(1);

        let glob_matcher = match &parsed.glob {
            Some(pat) => {
                let mut builder = GlobSetBuilder::new();
                builder.add(Glob::new(pat).map_err(|e| RagoError::InvalidToolArgs {
                    tool: "list_dir".to_string(),
                    reason: format!("invalid glob '{pat}': {e}"),
                })?);
                Some(builder.build().map_err(|e| RagoError::InvalidToolArgs {
                    tool: "list_dir".to_string(),
                    reason: e.to_string(),
                })?)
            }
            None => None,
        };

        let entries = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for entry in WalkBuilder::new(&base).hidden(false).build().flatten() {
                if entry.depth() == 0 {
                    continue;
                }
                let p = entry.path();
                if let Ok(canon) = std::fs::canonicalize(p)
                    && !canon.starts_with(&root)
                {
                    continue;
                }
                let rel = p.strip_prefix(&root).unwrap_or(p);
                let rel_str = rel.to_string_lossy().into_owned();
                if let Some(ref gm) = glob_matcher
                    && !gm.is_match(rel)
                {
                    continue;
                }
                out.push(rel_str);
                if out.len() >= max_entries {
                    break;
                }
            }
            out.sort();
            out
        })
        .await
        .map_err(|e| RagoError::Internal(format!("list_dir worker failed: {e}")))?;

        Ok(ToolOutput::ok(entries.join("\n")))
    }
}

// ============================================================================
// 5. grep_search
// ============================================================================

#[derive(Deserialize, JsonSchema)]
struct GrepSearchArgs {
    /// Regular expression pattern to search for.
    pattern: String,
    /// Optional relative directory or file path (defaults to ".").
    path: Option<String>,
    /// Maximum matching lines to return (defaults to 100).
    max_matches: Option<usize>,
}

pub struct GrepSearchTool(pub Arc<HarnessContext>);

#[async_trait]
impl Tool for GrepSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "grep_search".to_string(),
            description: "Search for a regex pattern across files inside the workspace jail."
                .to_string(),
            parameters_schema: schema_value::<GrepSearchArgs>(),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Untrusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: GrepSearchArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "grep_search".to_string(),
                reason: e.to_string(),
            })?;
        let re = Regex::new(&parsed.pattern).map_err(|e| RagoError::InvalidToolArgs {
            tool: "grep_search".to_string(),
            reason: format!("invalid regex '{}': {e}", parsed.pattern),
        })?;
        let base_rel = parsed.path.as_deref().unwrap_or(".");
        let base = self.0.jail.resolve_existing(base_rel)?;
        let root = self.0.jail.root().to_path_buf();
        let max_matches = parsed.max_matches.unwrap_or(100).max(1);

        let hits = tokio::task::spawn_blocking(move || {
            let mut results = Vec::new();
            for entry in WalkBuilder::new(&base).build().flatten() {
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let p = entry.path();
                if let Ok(canon) = std::fs::canonicalize(p)
                    && !canon.starts_with(&root)
                {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(p) {
                    let rel = p.strip_prefix(&root).unwrap_or(p).to_string_lossy();
                    for (idx, line) in text.lines().enumerate() {
                        if re.is_match(line) {
                            results.push(format!("{rel}:{}: {line}", idx + 1));
                            if results.len() >= max_matches {
                                return results;
                            }
                        }
                    }
                }
            }
            results
        })
        .await
        .map_err(|e| RagoError::Internal(format!("grep_search worker failed: {e}")))?;

        let raw = hits.join("\n");
        let processed = process_output(&raw, self.0.max_output_bytes, Some(&self.0.spill_dir));
        Ok(ToolOutput::untrusted(processed.text))
    }
}

// ============================================================================
// 6. exec_command
// ============================================================================

#[derive(Deserialize, JsonSchema)]
struct ExecCommandArgs {
    /// Shell command to execute inside the OS sandbox.
    command: String,
    /// Optional relative working directory inside workspace (defaults to ".").
    cwd: Option<String>,
    /// Optional timeout in seconds.
    timeout_secs: Option<u64>,
    /// Execute inside an interactive PTY (`portable-pty`).
    use_pty: Option<bool>,
    /// Run in background and return a `job_id` immediately.
    background: Option<bool>,
}

pub struct ExecCommandTool(pub Arc<HarnessContext>);

#[async_trait]
impl Tool for ExecCommandTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "exec_command".to_string(),
            description: "Execute a shell command inside the isolated OS sandbox with AST inspection and env scrubbing.".to_string(),
            parameters_schema: schema_value::<ExecCommandArgs>(),
            capabilities: vec![ToolCapability::ExecShell],
            default_taint: TaintLevel::Untrusted,
        }
    }

    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: ExecCommandArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "exec_command".to_string(),
                reason: e.to_string(),
            })?;

        // 1. Inspect command via `tree-sitter-bash` AST before running (S13: reject both Deny and Ask!).
        let ast_report = BashAstInspector::inspect(&parsed.command)?;
        if let Some(policy) = &self.0.shell_policy {
            for simple_cmd in &ast_report.simple_commands {
                let action = PolicyAction {
                    tool_name: "exec_command".to_string(),
                    capabilities: vec![ToolCapability::ExecShell],
                    target_paths: ast_report.redirections.clone(),
                    command_line: Some(simple_cmd.clone()),
                    scope: None,
                };
                let eval = policy.evaluate(&action, None);
                match eval.decision {
                    PolicyDecision::Deny => {
                        return Err(RagoError::PolicyDenied(format!(
                            "shell AST policy denied '{}': {}",
                            simple_cmd, eval.reason
                        )));
                    }
                    PolicyDecision::Ask => {
                        return Err(RagoError::PolicyDenied(format!(
                            "shell AST policy requires explicit approval for '{}': {}",
                            simple_cmd, eval.reason
                        )));
                    }
                    PolicyDecision::Allow => {}
                }
            }
        }

        // 2. Jail working directory.
        let cwd = match &parsed.cwd {
            Some(rel) => self.0.jail.resolve_existing(rel)?,
            None => self.0.jail.root().to_path_buf(),
        };

        // #55: Clamp model-supplied timeout strictly to `self.0.max_timeout` ceiling!
        let timeout = parsed
            .timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(self.0.default_timeout)
            .min(self.0.max_timeout);

        let spec = SandboxExecSpec {
            workspace_root: self.0.jail.root().to_path_buf(),
            cwd,
            command: parsed.command,
            extra_env: BTreeMap::new(),
            network_allowed: self.0.network_allowed,
            timeout,
            use_pty: parsed.use_pty.unwrap_or(false),
        };

        // 3. Background job (linked to `ctx.cancel` so cancelling the run kills the job — #56)
        // vs synchronous execution.
        if parsed.background.unwrap_or(false) {
            let job_id = self.0.jobs.spawn_job_linked(
                Arc::clone(&self.0.sandbox),
                spec,
                ctx.cancel.clone(),
            )?;
            return Ok(ToolOutput::ok(
                json!({ "job_id": job_id, "status": "running" }).to_string(),
            ));
        }

        let exec_out = self.0.sandbox.exec(spec, ctx.cancel.clone()).await?;
        let combined = if exec_out.stderr.is_empty() {
            exec_out.stdout
        } else if exec_out.stdout.is_empty() {
            format!("STDERR:\n{}", exec_out.stderr)
        } else {
            format!("{}\nSTDERR:\n{}", exec_out.stdout, exec_out.stderr)
        };

        let processed = process_output(&combined, self.0.max_output_bytes, Some(&self.0.spill_dir));
        let mut out = ToolOutput {
            content: format!(
                "[backend={} exit_code={} timed_out={}]\n{}",
                exec_out.backend, exec_out.exit_code, exec_out.timed_out, processed.text
            ),
            is_error: exec_out.exit_code != 0 || exec_out.timed_out,
            taint: TaintLevel::Untrusted,
            metadata: BTreeMap::new(),
        };
        out.metadata
            .insert("exit_code".to_string(), json!(exec_out.exit_code));
        out.metadata
            .insert("backend".to_string(), json!(exec_out.backend));
        out.metadata
            .insert("ast_commands".to_string(), json!(ast_report.commands));
        Ok(out)
    }
}

// ============================================================================
// 7. job_status & 8. job_kill
// ============================================================================

#[derive(Deserialize, JsonSchema)]
struct JobIdArgs {
    /// Background job identifier returned by `exec_command(background = true)`.
    job_id: String,
}

pub struct JobStatusTool(pub Arc<HarnessContext>);

#[async_trait]
impl Tool for JobStatusTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "job_status".to_string(),
            description: "Inspect status and output of a background shell job.".to_string(),
            parameters_schema: schema_value::<JobIdArgs>(),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: JobIdArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "job_status".to_string(),
                reason: e.to_string(),
            })?;
        let snap = self.0.jobs.status(&parsed.job_id)?;
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&snap)?))
    }
}

pub struct JobKillTool(pub Arc<HarnessContext>);

#[async_trait]
impl Tool for JobKillTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "job_kill".to_string(),
            description: "Terminate a background shell job and its entire process group."
                .to_string(),
            parameters_schema: schema_value::<JobIdArgs>(),
            capabilities: vec![ToolCapability::ExecShell],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: JobIdArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "job_kill".to_string(),
                reason: e.to_string(),
            })?;
        let killed = self.0.jobs.kill(&parsed.job_id)?;
        Ok(ToolOutput::ok(
            json!({ "job_id": parsed.job_id, "killed": killed }).to_string(),
        ))
    }
}
