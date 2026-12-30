#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod ast;
pub mod data_tools;
#[cfg(feature = "docker-sandbox")]
pub mod docker;
pub mod jail;
pub mod jobs;
pub mod output;
pub mod sandbox;
pub mod tools;

pub use ast::{BashAstInspector, BashAstReport};
pub use data_tools::{
    CsvInspectTool, HttpFetchConfig, HttpFetchTool, SqlReadOnlyTool, is_read_only_sql,
};
#[cfg(feature = "docker-sandbox")]
pub use docker::{DockerSandbox, DockerSandboxConfig, build_docker_container_spec};
pub use jail::WorkspaceJail;
pub use jobs::{JobManager, JobSnapshot, JobState};
pub use output::{ProcessedOutput, process_output, strip_ansi};
pub use sandbox::{
    BubblewrapSandbox, DEFAULT_MAX_CAPTURE_BYTES, DirectSandbox, SandboxBackend, SandboxExecOutput,
    SandboxExecSpec, SeatbeltSandbox, UnavailableSandbox, build_bubblewrap_args,
    build_seatbelt_profile, default_os_sandbox, sandbox_container_cwd, scrubbed_env,
};
pub use tools::{
    EditFileTool, ExecCommandTool, GrepSearchTool, HarnessContext, JobKillTool, JobStatusTool,
    ListDirTool, ReadFileTool, WriteFileTool, all_harness_tools,
};
