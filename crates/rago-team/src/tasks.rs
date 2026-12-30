use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{RagoError, RunContext, TaintLevel, Tool, ToolDefinition, ToolOutput};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Claimed,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskItem {
    pub id: String,
    pub description: String,
    pub assignee_id: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default = "default_pending")]
    pub status: TaskStatus,
    #[serde(default)]
    pub output: Option<String>,
}

fn default_pending() -> TaskStatus {
    TaskStatus::Pending
}

impl TaskItem {
    pub fn new(id: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            description: description.into(),
            assignee_id: None,
            depends_on: Vec::new(),
            status: TaskStatus::Pending,
            output: None,
        }
    }

    pub fn with_assignee(mut self, member_id: impl Into<String>) -> Self {
        self.assignee_id = Some(member_id.into());
        self
    }

    pub fn depends_on(mut self, dep_id: impl Into<String>) -> Self {
        self.depends_on.push(dep_id.into());
        self
    }
}

/// Shared task board with dependency DAG validation and dynamic mid-flight mutation
/// for `TeamMode::Tasks`.
#[derive(Debug, Clone, Default)]
pub struct TaskBoard {
    tasks: BTreeMap<String, TaskItem>,
}

impl TaskBoard {
    pub fn new(items: Vec<TaskItem>) -> Result<Self, RagoError> {
        let mut tasks = BTreeMap::new();
        for item in items {
            if tasks.insert(item.id.clone(), item).is_some() {
                return Err(RagoError::InvalidSpec(
                    "duplicate task id in TaskBoard".to_string(),
                ));
            }
        }
        let board = Self { tasks };
        board.validate_dag()?;
        Ok(board)
    }

    /// Dynamically adds a new task to the live board, validating uniqueness, dependency existence,
    /// and acyclicity atomically (rolls back on validation error).
    pub fn add_task(&mut self, item: TaskItem) -> Result<(), RagoError> {
        let id = item.id.clone();
        if id.trim().is_empty() {
            return Err(RagoError::InvalidSpec(
                "task id cannot be empty".to_string(),
            ));
        }
        if self.tasks.contains_key(&id) {
            return Err(RagoError::InvalidSpec(format!(
                "duplicate task id '{id}' in TaskBoard"
            )));
        }
        self.tasks.insert(id.clone(), item);
        if let Err(err) = self.validate_dag() {
            self.tasks.remove(&id);
            return Err(err);
        }
        Ok(())
    }

    /// Reopens a completed, failed, or cancelled task back to `Pending` for dynamic retry/re-planning.
    pub fn reopen_task(
        &mut self,
        id: &str,
        new_description: Option<String>,
    ) -> Result<(), RagoError> {
        let task = self
            .tasks
            .get_mut(id)
            .ok_or_else(|| RagoError::InvalidSpec(format!("cannot reopen unknown task '{id}'")))?;
        task.status = TaskStatus::Pending;
        task.output = None;
        if let Some(desc) = new_description
            && !desc.trim().is_empty()
        {
            task.description = desc;
        }
        Ok(())
    }

    /// Cancels a pending task if no non-cancelled task depends on it.
    pub fn cancel_task(&mut self, id: &str) -> Result<(), RagoError> {
        if !self.tasks.contains_key(id) {
            return Err(RagoError::InvalidSpec(format!(
                "cannot cancel unknown task '{id}'"
            )));
        }
        let has_active_dependent = self.tasks.values().any(|t| {
            t.id != id && t.status != TaskStatus::Cancelled && t.depends_on.iter().any(|d| d == id)
        });
        if has_active_dependent {
            return Err(RagoError::InvalidSpec(format!(
                "cannot cancel task '{id}' because active tasks depend on it"
            )));
        }
        if let Some(t) = self.tasks.get_mut(id) {
            t.status = TaskStatus::Cancelled;
        }
        Ok(())
    }

    pub fn validate_dag(&self) -> Result<(), RagoError> {
        // Verify all dependencies exist and check for cycles using Kahn's algorithm.
        let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
        let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();

        for (id, task) in &self.tasks {
            indegree.entry(id.as_str()).or_insert(0);
            for dep in &task.depends_on {
                if !self.tasks.contains_key(dep) {
                    return Err(RagoError::InvalidSpec(format!(
                        "task '{id}' depends on unknown task '{dep}'"
                    )));
                }
                *indegree.entry(id.as_str()).or_insert(0) += 1;
                dependents
                    .entry(dep.as_str())
                    .or_default()
                    .push(id.as_str());
            }
        }

        let mut ready: Vec<&str> = indegree
            .iter()
            .filter_map(|(&k, &deg)| if deg == 0 { Some(k) } else { None })
            .collect();
        let mut visited = 0usize;

        while let Some(node) = ready.pop() {
            visited += 1;
            if let Some(children) = dependents.get(node) {
                for &child in children {
                    if let Some(deg) = indegree.get_mut(child) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            ready.push(child);
                        }
                    }
                }
            }
        }

        if visited != self.tasks.len() {
            return Err(RagoError::InvalidSpec(
                "cyclic dependency detected in TaskBoard".to_string(),
            ));
        }
        Ok(())
    }

    /// Returns all pending tasks whose dependencies are all `TaskStatus::Done`.
    pub fn ready_tasks(&self) -> Vec<TaskItem> {
        let done_ids: HashSet<&str> = self
            .tasks
            .iter()
            .filter_map(|(id, t)| {
                if t.status == TaskStatus::Done {
                    Some(id.as_str())
                } else {
                    None
                }
            })
            .collect();

        self.tasks
            .values()
            .filter(|t| {
                t.status == TaskStatus::Pending
                    && t.depends_on
                        .iter()
                        .all(|dep| done_ids.contains(dep.as_str()))
            })
            .cloned()
            .collect()
    }

    pub fn mark_claimed(&mut self, id: &str) {
        if let Some(t) = self.tasks.get_mut(id) {
            t.status = TaskStatus::Claimed;
        }
    }

    pub fn mark_done(&mut self, id: &str, output: String) {
        if let Some(t) = self.tasks.get_mut(id) {
            t.status = TaskStatus::Done;
            t.output = Some(output);
        }
    }

    pub fn mark_failed(&mut self, id: &str, err: String) {
        if let Some(t) = self.tasks.get_mut(id) {
            t.status = TaskStatus::Failed;
            t.output = Some(err);
        }
    }

    pub fn dependency_context(&self, task: &TaskItem) -> String {
        if task.depends_on.is_empty() {
            return String::new();
        }
        let mut lines = Vec::new();
        for dep in &task.depends_on {
            if let Some(t) = self.tasks.get(dep)
                && let Some(ref out) = t.output
            {
                lines.push(format!("[{dep}]: {out}"));
            }
        }
        lines.join("\n")
    }

    pub fn all_finished(&self) -> bool {
        self.tasks.values().all(|t| {
            matches!(
                t.status,
                TaskStatus::Done | TaskStatus::Failed | TaskStatus::Cancelled
            )
        })
    }

    pub fn get(&self, id: &str) -> Option<&TaskItem> {
        self.tasks.get(id)
    }

    pub fn items(&self) -> Vec<TaskItem> {
        self.tasks.values().cloned().collect()
    }
}

/// Metadata key carrying the parent `Team` run ID so `AddTaskTool`/`ListTasksTool`/`ReopenTaskTool`
/// always operate on the isolated per-run `TaskBoard` (S11).
pub const TEAM_RUN_ID_KEY: &str = "rago.team.run_id";
const DEFAULT_BOARD_RUN_KEY: &str = "_default";

/// Thread-safe shared `TaskBoard` handle enabling live dynamic re-planning during `TeamMode::Tasks`.
/// Each `Team` run gets its own isolated board instance keyed by `run_id` so concurrent or
/// sequential runs never leak tasks or return stale results from previous runs (S11).
#[derive(Debug, Clone, Default)]
pub struct SharedTaskBoard {
    template: Arc<TaskBoard>,
    runs: Arc<RwLock<HashMap<String, TaskBoard>>>,
    last_run_id: Arc<RwLock<Option<String>>>,
}

impl SharedTaskBoard {
    pub fn new(items: Vec<TaskItem>) -> Result<Self, RagoError> {
        let mut clean_items = items;
        for item in &mut clean_items {
            item.status = TaskStatus::Pending;
            item.output = None;
        }
        let template = TaskBoard::new(clean_items)?;
        let mut runs = HashMap::new();
        runs.insert(DEFAULT_BOARD_RUN_KEY.to_string(), template.clone());
        Ok(Self {
            template: Arc::new(template),
            runs: Arc::new(RwLock::new(runs)),
            last_run_id: Arc::new(RwLock::new(None)),
        })
    }

    /// Initializes a fresh, clean `TaskBoard` snapshot strictly scoped to `run_id`.
    pub async fn init_run(&self, run_id: &str) {
        let mut fresh = (*self.template).clone();
        for task in fresh.tasks.values_mut() {
            task.status = TaskStatus::Pending;
            task.output = None;
        }
        self.runs.write().await.insert(run_id.to_string(), fresh);
        *self.last_run_id.write().await = Some(run_id.to_string());
    }

    /// Restores a previously persisted `TaskBoard` snapshot (preserving `Done`/`Claimed`/`Pending`
    /// statuses and outputs) for resuming a paused `TeamMode::Tasks` checkpoint (#70).
    pub async fn restore_run(&self, run_id: &str, items: Vec<TaskItem>) -> Result<(), RagoError> {
        let board = TaskBoard::new(items)?;
        self.runs.write().await.insert(run_id.to_string(), board);
        *self.last_run_id.write().await = Some(run_id.to_string());
        Ok(())
    }

    fn resolve_run_key(ctx: &RunContext) -> String {
        ctx.metadata
            .get(TEAM_RUN_ID_KEY)
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| ctx.run_id.clone())
    }

    pub async fn add_task_for_run(&self, run_id: &str, item: TaskItem) -> Result<(), RagoError> {
        let mut runs = self.runs.write().await;
        let board = runs
            .entry(run_id.to_string())
            .or_insert_with(|| (*self.template).clone());
        board.add_task(item)
    }

    pub async fn reopen_task_for_run(
        &self,
        run_id: &str,
        id: &str,
        new_description: Option<String>,
    ) -> Result<(), RagoError> {
        let mut runs = self.runs.write().await;
        let board = runs
            .entry(run_id.to_string())
            .or_insert_with(|| (*self.template).clone());
        board.reopen_task(id, new_description)
    }

    pub async fn cancel_task_for_run(&self, run_id: &str, id: &str) -> Result<(), RagoError> {
        let mut runs = self.runs.write().await;
        let board = runs
            .entry(run_id.to_string())
            .or_insert_with(|| (*self.template).clone());
        board.cancel_task(id)
    }

    pub async fn ready_tasks_for_run(&self, run_id: &str) -> Vec<TaskItem> {
        let runs = self.runs.read().await;
        runs.get(run_id)
            .map(TaskBoard::ready_tasks)
            .unwrap_or_else(|| self.template.ready_tasks())
    }

    pub async fn mark_claimed_for_run(&self, run_id: &str, id: &str) {
        let mut runs = self.runs.write().await;
        if let Some(board) = runs.get_mut(run_id) {
            board.mark_claimed(id);
        }
    }

    pub async fn mark_done_for_run(&self, run_id: &str, id: &str, output: String) {
        let mut runs = self.runs.write().await;
        if let Some(board) = runs.get_mut(run_id) {
            board.mark_done(id, output);
        }
    }

    pub async fn mark_failed_for_run(&self, run_id: &str, id: &str, err: String) {
        let mut runs = self.runs.write().await;
        if let Some(board) = runs.get_mut(run_id) {
            board.mark_failed(id, err);
        }
    }

    pub async fn dependency_context_for_run(&self, run_id: &str, task: &TaskItem) -> String {
        let runs = self.runs.read().await;
        runs.get(run_id)
            .map(|b| b.dependency_context(task))
            .unwrap_or_default()
    }

    pub async fn all_finished_for_run(&self, run_id: &str) -> bool {
        let runs = self.runs.read().await;
        runs.get(run_id)
            .map(TaskBoard::all_finished)
            .unwrap_or(true)
    }

    pub async fn items_for_run(&self, run_id: &str) -> Vec<TaskItem> {
        let runs = self.runs.read().await;
        runs.get(run_id)
            .map(TaskBoard::items)
            .unwrap_or_else(|| self.template.items())
    }

    pub async fn add_task(&self, item: TaskItem) -> Result<(), RagoError> {
        let key = self
            .last_run_id
            .read()
            .await
            .clone()
            .unwrap_or_else(|| DEFAULT_BOARD_RUN_KEY.to_string());
        self.add_task_for_run(&key, item).await
    }

    pub async fn reopen_task(
        &self,
        id: &str,
        new_description: Option<String>,
    ) -> Result<(), RagoError> {
        let key = self
            .last_run_id
            .read()
            .await
            .clone()
            .unwrap_or_else(|| DEFAULT_BOARD_RUN_KEY.to_string());
        self.reopen_task_for_run(&key, id, new_description).await
    }

    pub async fn cancel_task(&self, id: &str) -> Result<(), RagoError> {
        let key = self
            .last_run_id
            .read()
            .await
            .clone()
            .unwrap_or_else(|| DEFAULT_BOARD_RUN_KEY.to_string());
        self.cancel_task_for_run(&key, id).await
    }

    pub async fn ready_tasks(&self) -> Vec<TaskItem> {
        let key = self
            .last_run_id
            .read()
            .await
            .clone()
            .unwrap_or_else(|| DEFAULT_BOARD_RUN_KEY.to_string());
        self.ready_tasks_for_run(&key).await
    }

    pub async fn mark_claimed(&self, id: &str) {
        let key = self
            .last_run_id
            .read()
            .await
            .clone()
            .unwrap_or_else(|| DEFAULT_BOARD_RUN_KEY.to_string());
        self.mark_claimed_for_run(&key, id).await;
    }

    pub async fn mark_done(&self, id: &str, output: String) {
        let key = self
            .last_run_id
            .read()
            .await
            .clone()
            .unwrap_or_else(|| DEFAULT_BOARD_RUN_KEY.to_string());
        self.mark_done_for_run(&key, id, output).await;
    }

    pub async fn mark_failed(&self, id: &str, err: String) {
        let key = self
            .last_run_id
            .read()
            .await
            .clone()
            .unwrap_or_else(|| DEFAULT_BOARD_RUN_KEY.to_string());
        self.mark_failed_for_run(&key, id, err).await;
    }

    pub async fn dependency_context(&self, task: &TaskItem) -> String {
        let key = self
            .last_run_id
            .read()
            .await
            .clone()
            .unwrap_or_else(|| DEFAULT_BOARD_RUN_KEY.to_string());
        self.dependency_context_for_run(&key, task).await
    }

    pub async fn all_finished(&self) -> bool {
        let key = self
            .last_run_id
            .read()
            .await
            .clone()
            .unwrap_or_else(|| DEFAULT_BOARD_RUN_KEY.to_string());
        self.all_finished_for_run(&key).await
    }

    pub async fn items(&self) -> Vec<TaskItem> {
        let key = self
            .last_run_id
            .read()
            .await
            .clone()
            .unwrap_or_else(|| DEFAULT_BOARD_RUN_KEY.to_string());
        self.items_for_run(&key).await
    }

    /// Returns the 3 dynamic planning tools (`add_task`, `list_tasks`, `reopen_task`) bound to this board.
    pub fn planning_tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(AddTaskTool::new(self.clone())),
            Arc::new(ListTasksTool::new(self.clone())),
            Arc::new(ReopenTaskTool::new(self.clone())),
        ]
    }
}

/// Tool allowing an Agent/Planner to dynamically add a new task and its dependencies mid-execution.
#[derive(Clone)]
pub struct AddTaskTool {
    board: SharedTaskBoard,
}

impl AddTaskTool {
    pub fn new(board: SharedTaskBoard) -> Self {
        Self { board }
    }
}

#[async_trait]
impl Tool for AddTaskTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "add_task".to_string(),
            description: "Dynamically add a new task with optional assignee and dependencies to the live TaskBoard.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Unique task identifier." },
                    "description": { "type": "string", "description": "Clear task instructions." },
                    "assignee_id": { "type": ["string", "null"], "description": "Optional member ID to assign." },
                    "depends_on": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Task IDs that must finish before this task starts."
                    }
                },
                "required": ["id", "description"],
                "additionalProperties": false
            }),
            capabilities: Vec::new(),
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let id =
            args.get("id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| RagoError::ToolExecution {
                    tool: "add_task".to_string(),
                    reason: "missing required field 'id'".to_string(),
                })?;
        let description = args
            .get("description")
            .and_then(|v| v.as_str())
            .ok_or_else(|| RagoError::ToolExecution {
                tool: "add_task".to_string(),
                reason: "missing required field 'description'".to_string(),
            })?;

        let mut item = TaskItem::new(id, description);
        if let Some(assignee) = args.get("assignee_id").and_then(|v| v.as_str())
            && !assignee.trim().is_empty()
        {
            item = item.with_assignee(assignee);
        }
        if let Some(deps) = args.get("depends_on").and_then(|v| v.as_array()) {
            for d in deps {
                if let Some(dep_id) = d.as_str() {
                    item = item.depends_on(dep_id);
                }
            }
        }

        let run_key = SharedTaskBoard::resolve_run_key(ctx);
        self.board.add_task_for_run(&run_key, item).await?;
        Ok(ToolOutput::ok(format!(
            "Task '{id}' added to live TaskBoard."
        )))
    }
}

/// Tool allowing an Agent/Leader to inspect the current live TaskBoard state.
#[derive(Clone)]
pub struct ListTasksTool {
    board: SharedTaskBoard,
}

impl ListTasksTool {
    pub fn new(board: SharedTaskBoard) -> Self {
        Self { board }
    }
}

#[async_trait]
impl Tool for ListTasksTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "list_tasks".to_string(),
            description: "List all tasks, statuses, assignees, dependencies, and outputs on the live TaskBoard.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            capabilities: Vec::new(),
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let run_key = SharedTaskBoard::resolve_run_key(ctx);
        let items = self.board.items_for_run(&run_key).await;
        let json_str = serde_json::to_string_pretty(&items)?;
        Ok(ToolOutput::ok(json_str))
    }
}

/// Tool allowing a Reviewer/Leader to reopen a task with revised instructions for re-execution.
#[derive(Clone)]
pub struct ReopenTaskTool {
    board: SharedTaskBoard,
}

impl ReopenTaskTool {
    pub fn new(board: SharedTaskBoard) -> Self {
        Self { board }
    }
}

#[async_trait]
impl Tool for ReopenTaskTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "reopen_task".to_string(),
            description: "Reopen an existing task to Pending with optional updated feedback so it executes again.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Task ID to reopen." },
                    "new_description": { "type": ["string", "null"], "description": "Optional revised instructions/feedback." }
                },
                "required": ["id"],
                "additionalProperties": false
            }),
            capabilities: Vec::new(),
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let id =
            args.get("id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| RagoError::ToolExecution {
                    tool: "reopen_task".to_string(),
                    reason: "missing required field 'id'".to_string(),
                })?;
        let new_desc = args
            .get("new_description")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        let run_key = SharedTaskBoard::resolve_run_key(ctx);
        self.board
            .reopen_task_for_run(&run_key, id, new_desc)
            .await?;
        Ok(ToolOutput::ok(format!("Task '{id}' reopened to Pending.")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_cycles_and_missing_dependencies() {
        let cyclic = vec![
            TaskItem::new("a", "step a").depends_on("b"),
            TaskItem::new("b", "step b").depends_on("a"),
        ];
        assert!(TaskBoard::new(cyclic).is_err());

        let missing = vec![TaskItem::new("a", "step a").depends_on("ghost")];
        assert!(TaskBoard::new(missing).is_err());
    }

    #[test]
    fn releases_tasks_in_dependency_waves() {
        let mut board = TaskBoard::new(vec![
            TaskItem::new("t1", "research"),
            TaskItem::new("t2", "legal check"),
            TaskItem::new("t3", "synthesize")
                .depends_on("t1")
                .depends_on("t2"),
        ])
        .unwrap();

        let wave1: Vec<String> = board.ready_tasks().into_iter().map(|t| t.id).collect();
        assert_eq!(wave1, vec!["t1", "t2"]);

        board.mark_done("t1", "res1".to_string());
        assert_eq!(board.ready_tasks().len(), 1); // only t2 ready

        board.mark_done("t2", "res2".to_string());
        let wave2: Vec<String> = board.ready_tasks().into_iter().map(|t| t.id).collect();
        assert_eq!(wave2, vec!["t3"]);
    }

    #[test]
    fn dynamic_add_reopen_and_atomic_rollback_on_invalid_dep() {
        let mut board = TaskBoard::new(vec![TaskItem::new("t1", "initial")]).unwrap();
        // Adding a task with unknown dependency fails atomically without mutating board.
        assert!(
            board
                .add_task(TaskItem::new("bad", "x").depends_on("missing"))
                .is_err()
        );
        assert_eq!(board.items().len(), 1);

        // Valid dynamic add succeeds.
        board
            .add_task(TaskItem::new("t2", "follow-up").depends_on("t1"))
            .unwrap();
        assert_eq!(board.items().len(), 2);

        board.mark_done("t1", "ok".to_string());
        assert_eq!(board.ready_tasks().len(), 1);
        assert_eq!(board.ready_tasks()[0].id, "t2");

        // Reopen puts task back into Pending with revised instructions.
        board
            .reopen_task("t1", Some("re-run with stricter check".to_string()))
            .unwrap();
        assert_eq!(board.get("t1").unwrap().status, TaskStatus::Pending);
        assert_eq!(
            board.get("t1").unwrap().description,
            "re-run with stricter check"
        );
    }
}
