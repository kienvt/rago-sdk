#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod autonomy;
pub mod context;
pub mod tasks;
pub mod team;

pub use autonomy::{
    DelegateToMemberTool, DelegationPolicy, DelegationRecord, HandoffMode, HandoffRequest,
    HandoffSignal, HandoffTool, SwarmContextMode, SwarmRunner,
};
pub use context::{
    ContextMode, DEFAULT_MAX_NESTING_DEPTH, NESTING_DEPTH_KEY, build_child_input,
    derive_child_context, derive_child_context_with_options,
};
pub use tasks::{
    AddTaskTool, ListTasksTool, ReopenTaskTool, SharedTaskBoard, TaskBoard, TaskItem, TaskStatus,
};
pub use team::{
    BackgroundSubAgentHandle, CoordinateStrategy, FailurePolicy, RouteSelector, Team, TeamFactory,
    TeamMode,
};
