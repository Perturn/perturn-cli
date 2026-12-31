//! Background process manager with 64 KiB ring-buffered output and built-in tools
//! (`run_background`, `task_output`, `task_stop`).

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use perturn_protocol::ToolResultContent;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::sandbox::{
    SandboxBackend, SandboxMode, SandboxProcessGuard, build_sandboxed_command_detailed,
};
use crate::truncate::{DEFAULT_MAX_OUTPUT_BYTES, bound_output};
use crate::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};

/// Maximum combined stdout/stderr retained per background task (64 KiB ring buffer).
pub const MAX_BUFFER_BYTES: usize = 64 * 1024;

/// Lifecycle state of a managed background process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "code", rename_all = "snake_case")]
pub enum BackgroundTaskStatus {
    Running,
    Exited(i32),
    Killed,
}

/// Public snapshot describing a managed background task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTaskInfo {
    pub id: String,
    pub command: String,
    pub cwd: String,
    pub status: BackgroundTaskStatus,
    pub buffered_bytes: usize,
}

#[derive(Debug)]
struct RingBuffer {
    data: VecDeque<u8>,
    capacity: usize,
}

impl RingBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            data: VecDeque::with_capacity(capacity.min(4096)),
            capacity,
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if self.capacity == 0 || bytes.is_empty() {
            return;
        }
        if bytes.len() >= self.capacity {
            self.data.clear();
            let start = bytes.len() - self.capacity;
            self.data.extend(&bytes[start..]);
            return;
        }
        let overflow = (self.data.len() + bytes.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            self.data.drain(..overflow);
        }
        self.data.extend(bytes);
    }

    fn len(&self) -> usize {
        self.data.len()
    }

    fn to_lossy_string(&self) -> String {
        let mut bytes = Vec::with_capacity(self.data.len());
        let (a, b) = self.data.as_slices();
        bytes.extend_from_slice(a);
        bytes.extend_from_slice(b);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

struct TaskEntry {
    id: String,
    command: String,
    cwd: String,
    status: BackgroundTaskStatus,
    buffer: RingBuffer,
    kill_tx: Option<oneshot::Sender<()>>,
    sandbox_guard: Option<Arc<SandboxProcessGuard>>,
}

/// Thread-safe registry of spawned background shell processes with ring-buffered output.
#[derive(Default)]
pub struct BackgroundTaskManager {
    tasks: Mutex<BTreeMap<String, Arc<Mutex<TaskEntry>>>>,
}

impl BackgroundTaskManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawns `command` inside `cwd` as a background shell process under `sandbox_mode` and
    /// returns its task ID. Fails closed when sandboxing is requested (`sandbox_mode != Off`)
    /// without an available OS sandbox backend.
    pub fn spawn(
        &self,
        command: &str,
        cwd: &Path,
        sandbox_mode: SandboxMode,
    ) -> Result<String, String> {
        let trimmed = command.trim();
        if trimmed.is_empty() {
            return Err("background command must not be empty".to_string());
        }

        let mut built = build_sandboxed_command_detailed(trimmed, cwd, sandbox_mode);
        if sandbox_mode != SandboxMode::Off && built.backend == SandboxBackend::FallbackUnwrapped {
            return Err(format!(
                "sandbox {sandbox_mode} requested but no OS sandbox backend is available: {}",
                built.fallback_reason.as_deref().unwrap_or("unavailable")
            ));
        }
        built
            .command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let sandbox_guard = Arc::new(
            SandboxProcessGuard::prepare(sandbox_mode)
                .map_err(|err| format!("prepare sandbox process guard: {err}"))?,
        );
        let mut child = built
            .command
            .spawn()
            .map_err(|e| format!("spawn background command: {e}"))?;
        if let Err(err) = sandbox_guard.attach(&mut child) {
            sandbox_guard.terminate();
            let _ = child.start_kill();
            return Err(format!("attach sandbox process guard: {err}"));
        }
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let short = Uuid::new_v4().simple().to_string();
        let id = format!("bg-{}", &short[..8]);
        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();

        let entry = Arc::new(Mutex::new(TaskEntry {
            id: id.clone(),
            command: trimmed.to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            status: BackgroundTaskStatus::Running,
            buffer: RingBuffer::new(MAX_BUFFER_BYTES),
            kill_tx: Some(kill_tx),
            sandbox_guard: Some(Arc::clone(&sandbox_guard)),
        }));

        self.tasks
            .lock()
            .map_err(|_| "background task registry lock poisoned".to_string())?
            .insert(id.clone(), Arc::clone(&entry));

        let stdout_task = stdout.map(|pipe| spawn_pipe_reader(pipe, Arc::clone(&entry)));
        let stderr_task = stderr.map(|pipe| spawn_pipe_reader(pipe, Arc::clone(&entry)));

        tokio::spawn(async move {
            let final_status = tokio::select! {
                res = child.wait() => {
                    if let Some(h) = stdout_task {
                        let _ = tokio::time::timeout(Duration::from_millis(250), h).await;
                    }
                    if let Some(h) = stderr_task {
                        let _ = tokio::time::timeout(Duration::from_millis(250), h).await;
                    }
                    match res {
                        Ok(status) => BackgroundTaskStatus::Exited(status.code().unwrap_or(-1)),
                        Err(_) => BackgroundTaskStatus::Exited(-1),
                    }
                }
                _ = &mut kill_rx => {
                    sandbox_guard.terminate();
                    if let Some(h) = stdout_task {
                        h.abort();
                    }
                    if let Some(h) = stderr_task {
                        h.abort();
                    }
                    let _ = child.kill().await;
                    BackgroundTaskStatus::Killed
                }
            };
            drop(sandbox_guard);
            if let Ok(mut guard) = entry.lock() {
                if guard.status == BackgroundTaskStatus::Running {
                    guard.status = final_status;
                }
                guard.kill_tx = None;
                guard.sandbox_guard = None;
            }
        });

        Ok(id)
    }

    /// Lists metadata for all known background tasks.
    pub fn list(&self) -> Vec<BackgroundTaskInfo> {
        let entries: Vec<Arc<Mutex<TaskEntry>>> = self
            .tasks
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        entries
            .into_iter()
            .filter_map(|entry| {
                entry.lock().ok().map(|guard| BackgroundTaskInfo {
                    id: guard.id.clone(),
                    command: guard.command.clone(),
                    cwd: guard.cwd.clone(),
                    status: guard.status,
                    buffered_bytes: guard.buffer.len(),
                })
            })
            .collect()
    }

    /// Returns the current [`BackgroundTaskStatus`] for `id`, if known.
    pub fn status(&self, id: &str) -> Option<BackgroundTaskStatus> {
        let entry = self.tasks.lock().ok()?.get(id).cloned()?;
        let status = entry.lock().ok()?.status;
        Some(status)
    }

    /// Reads the ring-buffered combined stdout/stderr for `id`, optionally limited to the last
    /// `tail_lines` lines.
    pub fn output(&self, id: &str, tail_lines: Option<usize>) -> Option<String> {
        let entry = self.tasks.lock().ok()?.get(id).cloned()?;
        let raw = entry.lock().ok()?.buffer.to_lossy_string();
        match tail_lines {
            Some(0) => Some(String::new()),
            Some(limit) => {
                let lines: Vec<&str> = raw.lines().collect();
                let start = lines.len().saturating_sub(limit);
                Some(lines[start..].join("\n"))
            }
            None => Some(raw),
        }
    }

    /// Stops a running background task by ID. Returns `true` if a running task was signaled.
    pub fn kill(&self, id: &str) -> bool {
        let entry = self.tasks.lock().ok().and_then(|m| m.get(id).cloned());
        let Some(entry) = entry else {
            return false;
        };
        let (sandbox_guard, kill_tx) = {
            let Ok(mut guard) = entry.lock() else {
                return false;
            };
            if guard.status != BackgroundTaskStatus::Running {
                return false;
            }
            guard.status = BackgroundTaskStatus::Killed;
            (guard.sandbox_guard.take(), guard.kill_tx.take())
        };
        if let Some(sandbox_guard) = sandbox_guard {
            sandbox_guard.terminate();
        }
        if let Some(tx) = kill_tx {
            let _ = tx.send(());
        }
        true
    }

    /// Terminates every currently running background task.
    pub fn kill_all(&self) {
        let entries: Vec<Arc<Mutex<TaskEntry>>> = self
            .tasks
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        for entry in entries {
            let to_stop = entry.lock().ok().and_then(|mut guard| {
                if guard.status == BackgroundTaskStatus::Running {
                    guard.status = BackgroundTaskStatus::Killed;
                    Some((guard.sandbox_guard.take(), guard.kill_tx.take()))
                } else {
                    None
                }
            });
            if let Some((sandbox_guard, kill_tx)) = to_stop {
                if let Some(sandbox_guard) = sandbox_guard {
                    sandbox_guard.terminate();
                }
                if let Some(tx) = kill_tx {
                    let _ = tx.send(());
                }
            }
        }
    }
}

impl Drop for BackgroundTaskManager {
    fn drop(&mut self) {
        self.kill_all();
    }
}

fn spawn_pipe_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut pipe: R,
    entry: Arc<Mutex<TaskEntry>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        loop {
            match pipe.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut guard) = entry.lock() {
                        guard.buffer.push_bytes(&chunk[..n]);
                    }
                }
            }
        }
    })
}

// ---- Built-in tools ----

/// `run_background` tool (`read_only: false`): starts a detached long-running shell command.
pub struct RunBackgroundTool {
    manager: Arc<BackgroundTaskManager>,
}

impl RunBackgroundTool {
    pub fn new(manager: Arc<BackgroundTaskManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for RunBackgroundTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_background".to_string(),
            description: "Spawn a background shell command or watcher inside the workspace and return its task ID for inspection via `task_output` or termination via `task_stop`.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to run in the background" }
                },
                "required": ["command"]
            }),
            read_only: false,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let command = input
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ToolError::InvalidInput("missing required string 'command'".into()))?;
        let id = self
            .manager
            .spawn(command, &ctx.workspace_root, ctx.sandbox_mode)
            .map_err(ToolError::Execution)?;
        Ok(ToolOutput::text(format!(
            "Started background task {id} for command: {command}\nUse `task_output` with task_id=\"{id}\" to read logs or `task_stop` to terminate it."
        )))
    }
}

/// `task_output` tool (`read_only: true`): lists background tasks or reads ring-buffered output.
pub struct TaskOutputTool {
    manager: Arc<BackgroundTaskManager>,
}

impl TaskOutputTool {
    pub fn new(manager: Arc<BackgroundTaskManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for TaskOutputTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "task_output".to_string(),
            description: "Inspect status and recent output of a background task, or omit `task_id` to list all background tasks.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Background task ID (omit to list all tasks)" },
                    "tail_lines": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "Return only the last N lines of output" }
                }
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let task_id = input
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let Some(id) = task_id else {
            let tasks = self.manager.list();
            if tasks.is_empty() {
                return Ok(ToolOutput::text("No background tasks."));
            }
            let mut out = String::new();
            for task in tasks {
                let _ = writeln!(
                    out,
                    "{} | {:?} | {} bytes | {}",
                    task.id, task.status, task.buffered_bytes, task.command
                );
            }
            return Ok(ToolOutput::text(out));
        };

        let tail_lines = input
            .get("tail_lines")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());

        let Some(status) = self.manager.status(id) else {
            return Ok(ToolOutput::error(format!("unknown background task '{id}'")));
        };
        let body = self.manager.output(id, tail_lines).unwrap_or_default();
        let combined = format!("task_id: {id}\nstatus: {status:?}\n---\n{body}");
        let (bounded, overflow_path) = bound_output(&combined, DEFAULT_MAX_OUTPUT_BYTES);
        Ok(ToolOutput {
            content: vec![ToolResultContent::Text { text: bounded }],
            is_error: false,
            diff: None,
            overflow_path,
        })
    }
}

/// `task_stop` tool (`read_only: false`): terminates a running background task.
pub struct TaskStopTool {
    manager: Arc<BackgroundTaskManager>,
}

impl TaskStopTool {
    pub fn new(manager: Arc<BackgroundTaskManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for TaskStopTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "task_stop".to_string(),
            description: "Terminate a running background task by its task ID.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Background task ID to stop" }
                },
                "required": ["task_id"]
            }),
            read_only: false,
        }
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let id = input
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidInput("missing required string 'task_id'".into()))?;
        if self.manager.kill(id) {
            Ok(ToolOutput::text(format!("Stopped background task {id}.")))
        } else {
            Ok(ToolOutput::error(format!(
                "background task '{id}' is not running or does not exist"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_protocol::TurnMode;
    use tempfile::tempdir;

    #[test]
    fn ring_buffer_caps_at_configured_capacity() {
        let mut rb = RingBuffer::new(10);
        rb.push_bytes(b"01234567");
        rb.push_bytes(b"89abcd");
        assert_eq!(rb.len(), 10);
        assert_eq!(rb.to_lossy_string(), "456789abcd");
    }

    #[tokio::test]
    async fn spawn_read_output_and_cleanup_background_task() {
        let dir = tempdir().expect("tempdir");
        let mgr = Arc::new(BackgroundTaskManager::new());
        let ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Agent);

        let run_tool = RunBackgroundTool::new(Arc::clone(&mgr));
        let started = run_tool
            .execute(json!({"command": "echo perturn_bg_hello"}), &ctx)
            .await
            .expect("run_background");
        assert!(!started.is_error);

        let tasks = mgr.list();
        assert_eq!(tasks.len(), 1);
        let id = tasks[0].id.clone();

        // Wait up to 5s for the short echo command to exit and flush stdout.
        for _ in 0..100 {
            if !matches!(mgr.status(&id), Some(BackgroundTaskStatus::Running)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(mgr.status(&id), Some(BackgroundTaskStatus::Exited(0)));

        let out = mgr.output(&id, Some(10)).expect("task output");
        assert!(out.contains("perturn_bg_hello"), "got output: {out:?}");

        let output_tool = TaskOutputTool::new(Arc::clone(&mgr));
        let tool_res = output_tool
            .execute(json!({"task_id": id, "tail_lines": 5}), &ctx)
            .await
            .expect("task_output tool");
        assert!(!tool_res.is_error);
        assert!(format!("{:?}", tool_res.content).contains("perturn_bg_hello"));

        mgr.kill_all();
    }

    #[tokio::test]
    async fn run_background_respects_workspace_write_sandbox_and_scrubs_openai_api_key() {
        let dir = tempdir().expect("tempdir");
        let mgr = Arc::new(BackgroundTaskManager::new());
        let ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Agent)
            .with_sandbox_mode(SandboxMode::WorkspaceWrite);

        let check_cmd = if cfg!(windows) {
            "if ($env:OPENAI_API_KEY) { Write-Output 'LEAKED' } else { Write-Output 'SCRUBBED' }"
        } else {
            "if [ -n \"${OPENAI_API_KEY:-}\" ]; then echo LEAKED; else echo SCRUBBED; fi"
        };

        let run_tool = RunBackgroundTool::new(Arc::clone(&mgr));
        let backend = crate::sandbox::detect_sandbox_backend(SandboxMode::WorkspaceWrite);
        let result = run_tool.execute(json!({"command": check_cmd}), &ctx).await;

        if backend == SandboxBackend::FallbackUnwrapped {
            let err = result.expect_err("expected fail-closed error when unwrapped");
            assert!(
                matches!(err, ToolError::Execution(ref msg) if msg.contains("no OS sandbox backend is available")),
                "unexpected error: {err:?}"
            );
            return;
        }

        let started = result.expect("run_background workspace-write");
        assert!(!started.is_error);

        let tasks = mgr.list();
        assert_eq!(tasks.len(), 1);
        let id = tasks[0].id.clone();

        for _ in 0..100 {
            if !matches!(mgr.status(&id), Some(BackgroundTaskStatus::Running)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(mgr.status(&id), Some(BackgroundTaskStatus::Exited(0)));

        let out = mgr.output(&id, Some(20)).expect("task output");
        assert!(out.contains("SCRUBBED"), "got output: {out:?}");
        assert!(!out.contains("LEAKED"), "got output: {out:?}");

        mgr.kill_all();
    }

    #[tokio::test]
    async fn kill_terminates_running_sandboxed_background_task() {
        let dir = tempdir().expect("tempdir");
        let mgr = Arc::new(BackgroundTaskManager::new());

        let backend = crate::sandbox::detect_sandbox_backend(SandboxMode::WorkspaceWrite);
        if backend == SandboxBackend::FallbackUnwrapped {
            return;
        }

        let sleep_cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 60"
        } else {
            "sleep 60"
        };
        let id = mgr
            .spawn(sleep_cmd, dir.path(), SandboxMode::WorkspaceWrite)
            .expect("spawn sandboxed background sleeper");
        assert_eq!(mgr.status(&id), Some(BackgroundTaskStatus::Running));
        assert!(mgr.kill(&id));
        assert_eq!(mgr.status(&id), Some(BackgroundTaskStatus::Killed));
        assert!(
            !mgr.kill(&id),
            "second kill on stopped task must return false"
        );
    }
}
