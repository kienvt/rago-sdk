#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! Rago Agent Client Protocol (`rago-acp`) — JSON-RPC 2.0 over stdio/duplex.
//!
//! Provides both:
//! - [`AcpServer`]: exposes any `rago_core::Member` (`Agent` / `Team`) to IDEs (Zed, JetBrains, VS Code).
//! - [`AcpClient`]: supervises external ACP agents (`agy acp`, `claude-agent-acp`, `pi-acp`) with env scrubbing
//!   and cooperative permission callbacks, streaming updates as `rago_core::RunEvent`s.

pub mod client;
pub mod protocol;
pub mod server;

pub use client::{AcpClient, DenyAllPermissionHandler, FnPermissionHandler, PermissionHandler};
pub use protocol::{
    ACP_PROTOCOL_VERSION, AcpContentBlock, AgentCapabilities, AgentInfo, ClientCapabilities,
    FsCapabilities, InitializeParams, InitializeResult, McpServerSpec, PermissionOutcome,
    RequestPermissionParams, RequestPermissionResult, SessionCancelParams, SessionNewParams,
    SessionNewResult, SessionPromptParams, SessionPromptResult, SessionUpdate, SessionUpdateParams,
    StopReason,
};
pub use server::AcpServer;
