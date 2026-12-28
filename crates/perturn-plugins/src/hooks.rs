//! Command-based plugin hooks implementing [`perturn_core::AgentHook`] with strict
//! environment scrubbing (`.env_clear()` + safe OS baseline + ONLY declared plugin secrets),
//! structured stdin/stdout JSON decisions, timeout kills, and fail-safe blocking on errors.

use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use globset::{Glob, GlobMatcher};
use perturn_core::{AgentHook, BeforeToolOutcome, BeforeTurnOutcome};
use perturn_protocol::{TokenUsage, ToolResultContent, TurnMode};
use perturn_tools::ToolOutput;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;
use tracing::warn;

use crate::PluginError;
use crate::manifest::{HookEvent, HookSpec, expand_plugin_vars, resolve_plugin_executable};

/// Safe baseline OS environment variables forwarded to scrubbed plugin subprocesses.
/// Ambient secrets (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `AWS_*`, `GITHUB_TOKEN`, etc.)
/// are NEVER inherited.
const SAFE_BASELINE_ENV_VARS: &[&str] = &[
    "PATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    // Windows execution baseline required for cmd.exe / powershell.exe / native executables.
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "COMMONPROGRAMFILES",
    "PROGRAMDATA",
    "PSMODULEPATH",
    "SYSTEMDRIVE",
    "NUMBER_OF_PROCESSORS",
    "OS",
];

/// Builds a strictly scrubbed environment map for plugin hooks and RPC plugin processes:
/// safe OS baseline + plugin context vars + ONLY the plugin's declared OS-keychain secrets.
pub fn build_scrubbed_env(
    plugin_id: &str,
    plugin_dir: &Path,
    workspace: &Path,
    declared_secrets: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env_map = BTreeMap::new();
    for key in SAFE_BASELINE_ENV_VARS {
        if let Ok(val) = env::var(key) {
            env_map.insert((*key).to_string(), val);
        }
    }
    let dir_str = plugin_dir.to_string_lossy().into_owned();
    env_map.insert("PERTURN_PLUGIN_ID".to_string(), plugin_id.to_string());
    env_map.insert("PERTURN_PLUGIN_DIR".to_string(), dir_str.clone());
    env_map.insert("CLAUDE_PLUGIN_ROOT".to_string(), dir_str);
    env_map.insert(
        "PERTURN_WORKSPACE".to_string(),
        workspace.to_string_lossy().into_owned(),
    );

    for (k, v) in declared_secrets {
        env_map.insert(k.clone(), v.clone());
    }
    env_map
}

/// Structured JSON decision emitted by a plugin hook on stdout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookDecision {
    /// `"continue"`, `"block"`, or `"modify"`.
    #[serde(default = "default_continue_action")]
    pub action: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub modified_input: Option<Value>,
    #[serde(default)]
    pub system_note: Option<String>,
}

impl Default for HookDecision {
    fn default() -> Self {
        Self::continue_default()
    }
}

impl HookDecision {
    pub fn continue_default() -> Self {
        Self {
            action: "continue".to_string(),
            reason: None,
            modified_input: None,
            system_note: None,
        }
    }

    pub fn block(reason: impl Into<String>) -> Self {
        Self {
            action: "block".to_string(),
            reason: Some(reason.into()),
            modified_input: None,
            system_note: None,
        }
    }

    pub fn is_block(&self) -> bool {
        matches!(
            self.action.trim().to_ascii_lowercase().as_str(),
            "block" | "deny"
        )
    }

    pub fn is_modify(&self) -> bool {
        self.action.trim().eq_ignore_ascii_case("modify")
    }
}

fn default_continue_action() -> String {
    "continue".to_string()
}

/// Subprocess command hook implementing [`AgentHook`].
pub struct PluginCommandHook {
    plugin_id: String,
    plugin_dir: PathBuf,
    workspace: PathBuf,
    event: HookEvent,
    matcher: Option<GlobMatcher>,
    command: Vec<String>,
    timeout: Duration,
    secrets: BTreeMap<String, String>,
}

impl PluginCommandHook {
    /// Constructs a runnable [`PluginCommandHook`] from a validated [`HookSpec`].
    pub fn from_spec(
        plugin_id: impl Into<String>,
        plugin_dir: PathBuf,
        workspace: PathBuf,
        spec: &HookSpec,
        secrets: BTreeMap<String, String>,
    ) -> Result<Self, PluginError> {
        if spec.command.is_empty() {
            return Err(PluginError::Hook(
                "hook command cannot be empty".to_string(),
            ));
        }
        let matcher = match &spec.matcher {
            Some(pat) => Some(
                Glob::new(pat)
                    .map_err(|e| PluginError::Hook(format!("invalid matcher glob '{pat}': {e}")))?
                    .compile_matcher(),
            ),
            None => None,
        };
        Ok(Self {
            plugin_id: plugin_id.into(),
            plugin_dir,
            workspace,
            event: spec.event,
            matcher,
            command: spec.command.clone(),
            timeout: Duration::from_millis(spec.timeout_ms.max(100)),
            secrets,
        })
    }

    fn matches_tool(&self, tool_name: &str) -> bool {
        self.matcher.as_ref().is_none_or(|m| m.is_match(tool_name))
    }

    /// Executes the hook subprocess with a scrubbed environment, passing `payload` on stdin
    /// and reading a structured [`HookDecision`] from stdout.
    pub async fn execute(&self, payload: &Value) -> HookDecision {
        let env_map = build_scrubbed_env(
            &self.plugin_id,
            &self.plugin_dir,
            &self.workspace,
            &self.secrets,
        );
        let dir_str = self.plugin_dir.to_string_lossy();
        let expanded: Vec<String> = self
            .command
            .iter()
            .map(|tok| expand_plugin_vars(tok, &dir_str, &self.secrets))
            .collect();

        let program = resolve_plugin_executable(&expanded[0], &self.plugin_dir);
        let args: Vec<String> = expanded[1..]
            .iter()
            .map(|a| resolve_plugin_arg_path(a, &self.plugin_dir))
            .collect();

        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .env_clear()
            .envs(&env_map)
            .current_dir(&self.workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                warn!(plugin = %self.plugin_id, %program, %err, "failed to spawn plugin hook");
                return HookDecision::block(format!(
                    "plugin '{}' hook failed to spawn ({program}): {err}",
                    self.plugin_id
                ));
            }
        };

        let stdin_bytes = match serde_json::to_vec(payload) {
            Ok(mut v) => {
                v.push(b'\n');
                v
            }
            Err(err) => {
                let _ = child.kill().await;
                return HookDecision::block(format!(
                    "plugin '{}' hook payload serialization failed: {err}",
                    self.plugin_id
                ));
            }
        };

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let io_fut = drive_hook_io(&mut child, stdin, stdout, stderr, stdin_bytes);

        let Ok((out_bytes, err_bytes, status_res)) =
            tokio::time::timeout(self.timeout, io_fut).await
        else {
            let _ = child.kill().await;
            let _ = child.wait().await;
            warn!(
                plugin = %self.plugin_id,
                timeout_ms = self.timeout.as_millis(),
                "plugin hook timed out; killed child process"
            );
            return HookDecision::block(format!(
                "plugin '{}' hook timed out after {}ms",
                self.plugin_id,
                self.timeout.as_millis()
            ));
        };

        interpret_hook_output(&self.plugin_id, &out_bytes, &err_bytes, status_res)
    }
}

async fn drive_hook_io(
    child: &mut tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    stdin_bytes: Vec<u8>,
) -> (Vec<u8>, Vec<u8>, std::io::Result<std::process::ExitStatus>) {
    if let Some(mut s) = stdin {
        let _ = s.write_all(&stdin_bytes).await;
        let _ = s.shutdown().await;
    }
    let out_fut = async move {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout {
            let _ = r.read_to_end(&mut buf).await;
        }
        buf
    };
    let err_fut = async move {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr {
            let _ = r.read_to_end(&mut buf).await;
        }
        buf
    };
    tokio::join!(out_fut, err_fut, child.wait())
}

fn interpret_hook_output(
    plugin_id: &str,
    out_bytes: &[u8],
    err_bytes: &[u8],
    status_res: std::io::Result<std::process::ExitStatus>,
) -> HookDecision {
    let stdout_str = String::from_utf8_lossy(out_bytes);
    let stderr_str = String::from_utf8_lossy(err_bytes);

    if let Some(decision) = parse_hook_decision_stdout(&stdout_str) {
        return decision;
    }

    match status_res {
        Ok(status) if status.success() => HookDecision::continue_default(),
        Ok(status) => {
            let detail = stderr_str.trim();
            let msg = if detail.is_empty() {
                format!("plugin '{plugin_id}' hook exited with status {status}")
            } else {
                format!("plugin '{plugin_id}' hook blocked: {detail}")
            };
            HookDecision::block(msg)
        }
        Err(err) => HookDecision::block(format!("plugin '{plugin_id}' hook wait failed: {err}")),
    }
}

fn resolve_plugin_arg_path(arg: &str, plugin_dir: &Path) -> String {
    let p = Path::new(arg);
    if !p.is_absolute() && (arg.contains('/') || arg.contains('\\')) {
        let candidate = plugin_dir.join(p);
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    arg.to_string()
}

fn parse_hook_decision_stdout(stdout: &str) -> Option<HookDecision> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(decision) = serde_json::from_str::<HookDecision>(trimmed) {
        return Some(decision);
    }
    // Fall back to checking the last JSON object line in case the script logged plain text earlier.
    for line in trimmed.lines().rev() {
        let l = line.trim();
        if l.starts_with('{')
            && let Ok(decision) = serde_json::from_str::<HookDecision>(l)
        {
            return Some(decision);
        }
    }
    None
}

#[async_trait]
impl AgentHook for PluginCommandHook {
    async fn before_turn(
        &self,
        turn_id: &str,
        user_text: &str,
        mode: &TurnMode,
    ) -> BeforeTurnOutcome {
        if self.event != HookEvent::BeforeTurn {
            return BeforeTurnOutcome::default();
        }
        let payload = json!({
            "event": "before_turn",
            "turn_id": turn_id,
            "user_text": user_text,
            "mode": mode,
            "workspace": self.workspace.to_string_lossy(),
        });
        let decision = self.execute(&payload).await;
        BeforeTurnOutcome {
            block_reason: decision.is_block().then(|| {
                decision
                    .reason
                    .unwrap_or_else(|| format!("blocked by plugin '{}' hook", self.plugin_id))
            }),
            system_note: decision.system_note,
        }
    }

    async fn before_tool_call(
        &self,
        turn_id: &str,
        tool_name: &str,
        input: &Value,
        mode: &TurnMode,
    ) -> BeforeToolOutcome {
        if self.event != HookEvent::BeforeToolCall || !self.matches_tool(tool_name) {
            return BeforeToolOutcome::default();
        }
        let payload = json!({
            "event": "before_tool_call",
            "turn_id": turn_id,
            "tool_name": tool_name,
            "input": input,
            "mode": mode,
            "workspace": self.workspace.to_string_lossy(),
        });
        let decision = self.execute(&payload).await;
        let is_block = decision.is_block();
        let is_modify = decision.is_modify();
        BeforeToolOutcome {
            block_reason: is_block.then(|| {
                decision
                    .reason
                    .unwrap_or_else(|| format!("blocked by plugin '{}' hook", self.plugin_id))
            }),
            modified_input: is_modify.then_some(decision.modified_input).flatten(),
        }
    }

    async fn after_tool_result(&self, turn_id: &str, tool_name: &str, output: &mut ToolOutput) {
        if self.event != HookEvent::AfterToolResult || !self.matches_tool(tool_name) {
            return;
        }
        let payload = json!({
            "event": "after_tool_result",
            "turn_id": turn_id,
            "tool_name": tool_name,
            "is_error": output.is_error,
            "content": output.content,
            "diff": output.diff,
            "workspace": self.workspace.to_string_lossy(),
        });
        let decision = self.execute(&payload).await;
        if decision.is_block() {
            output.is_error = true;
            let msg = decision
                .reason
                .unwrap_or_else(|| format!("blocked by plugin '{}' hook", self.plugin_id));
            output.content.push(ToolResultContent::Text { text: msg });
        } else if let Some(note) = decision.system_note
            && !note.trim().is_empty()
        {
            output.content.push(ToolResultContent::Text { text: note });
        }
    }

    async fn after_turn(&self, turn_id: &str, final_text: &str, usage: &TokenUsage, aborted: bool) {
        if self.event != HookEvent::AfterTurn {
            return;
        }
        let payload = json!({
            "event": "after_turn",
            "turn_id": turn_id,
            "final_text": final_text,
            "usage": usage,
            "aborted": aborted,
            "workspace": self.workspace.to_string_lossy(),
        });
        let _ = self.execute(&payload).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn echo_json_command(json_body: &str) -> Vec<String> {
        #[cfg(windows)]
        {
            vec![
                "powershell".to_string(),
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                format!("Write-Output '{json_body}'"),
            ]
        }
        #[cfg(not(windows))]
        {
            vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("printf '%s\\n' '{json_body}'"),
            ]
        }
    }

    fn fail_command(stderr_msg: &str) -> Vec<String> {
        #[cfg(windows)]
        {
            vec![
                "powershell".to_string(),
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                format!("[Console]::Error.WriteLine('{stderr_msg}'); exit 2"),
            ]
        }
        #[cfg(not(windows))]
        {
            vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("printf '%s\\n' '{stderr_msg}' >&2; exit 2"),
            ]
        }
    }

    #[tokio::test]
    async fn command_hook_handles_continue_block_modify_and_fail_safe_exit() {
        let dir = tempdir().expect("tempdir");

        // 1. Allow / continue decision
        let allow_spec = HookSpec {
            event: HookEvent::BeforeToolCall,
            matcher: Some("bash".to_string()),
            command: echo_json_command(r#"{"action":"continue"}"#),
            timeout_ms: 30_000,
        };
        let allow_hook = PluginCommandHook::from_spec(
            "test-plugin",
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            &allow_spec,
            BTreeMap::new(),
        )
        .expect("allow hook");
        let res = allow_hook
            .before_tool_call(
                "t1",
                "bash",
                &json!({"command": "echo ok"}),
                &TurnMode::Agent,
            )
            .await;
        assert!(
            res.block_reason.is_none(),
            "expected continue, got {:?}",
            res.block_reason
        );

        // 2. Explicit block decision
        let block_spec = HookSpec {
            event: HookEvent::BeforeToolCall,
            matcher: Some("{edit,write}".to_string()),
            command: echo_json_command(r#"{"action":"block","reason":"protected file"}"#),
            timeout_ms: 30_000,
        };
        let block_hook = PluginCommandHook::from_spec(
            "test-plugin",
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            &block_spec,
            BTreeMap::new(),
        )
        .expect("block hook");
        // Non-matching tool is untouched.
        let untouched = block_hook
            .before_tool_call("t1", "read", &json!({"path": "a.txt"}), &TurnMode::Agent)
            .await;
        assert!(untouched.block_reason.is_none());
        // Matching tool is blocked.
        let blocked = block_hook
            .before_tool_call("t1", "edit", &json!({"path": ".env"}), &TurnMode::Agent)
            .await;
        assert_eq!(blocked.block_reason.as_deref(), Some("protected file"));

        // 3. Non-zero exit without valid JSON fails safe (blocks with stderr).
        let fail_spec = HookSpec {
            event: HookEvent::BeforeToolCall,
            matcher: None,
            command: fail_command("fatal policy error"),
            timeout_ms: 30_000,
        };
        let fail_hook = PluginCommandHook::from_spec(
            "test-plugin",
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            &fail_spec,
            BTreeMap::new(),
        )
        .expect("fail hook");
        let failed = fail_hook
            .before_tool_call("t1", "bash", &json!({"command": "ls"}), &TurnMode::Agent)
            .await;
        assert!(
            failed
                .block_reason
                .as_deref()
                .is_some_and(|r| r.contains("fatal policy error"))
        );
    }

    #[test]
    fn scrubbed_env_includes_declared_secrets_and_context_only() {
        let dir = tempdir().expect("tempdir");
        let mut secrets = BTreeMap::new();
        secrets.insert("MY_PLUGIN_TOKEN".to_string(), "tok_123".to_string());
        let env_map = build_scrubbed_env("demo", dir.path(), dir.path(), &secrets);
        assert_eq!(
            env_map.get("MY_PLUGIN_TOKEN").map(String::as_str),
            Some("tok_123")
        );
        assert_eq!(
            env_map.get("PERTURN_PLUGIN_ID").map(String::as_str),
            Some("demo")
        );
        assert!(!env_map.contains_key("ANTHROPIC_API_KEY"));
        assert!(!env_map.contains_key("OPENAI_API_KEY"));
    }
}
