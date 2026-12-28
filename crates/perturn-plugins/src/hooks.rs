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
use perturn_core::hooks::PreCompactOutcome;
use perturn_core::{AgentHook, BeforeToolOutcome, BeforeTurnOutcome};
use perturn_protocol::{TokenUsage, ToolResultContent, TurnMode};
use perturn_tools::ToolOutput;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;
use tracing::warn;

use crate::PluginError;
use crate::manifest::{HookEvent, HookSpec, expand_plugin_dir_vars, resolve_plugin_executable};

const MIN_HOOK_TIMEOUT_MS: u64 = 100;
const MAX_HOOK_TIMEOUT_MS: u64 = 60_000;
const MAX_HOOK_OUTPUT_BYTES: u64 = 256 * 1024;

const HOOK_DECISION_KEYS: &[&str] = &[
    "action",
    "block",
    "reason",
    "modified_input",
    "system_note",
    "custom_instructions",
];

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
    /// Optional boolean or string shorthand (`"block": true` or `"block": "reason"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<Value>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub modified_input: Option<Value>,
    #[serde(default)]
    pub system_note: Option<String>,
    #[serde(default)]
    pub custom_instructions: Option<String>,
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
            block: None,
            reason: None,
            modified_input: None,
            system_note: None,
            custom_instructions: None,
        }
    }

    pub fn block(reason: impl Into<String>) -> Self {
        Self {
            action: "block".to_string(),
            block: None,
            reason: Some(reason.into()),
            modified_input: None,
            system_note: None,
            custom_instructions: None,
        }
    }

    pub fn is_block(&self) -> bool {
        if matches!(
            self.action.trim().to_ascii_lowercase().as_str(),
            "block" | "deny"
        ) {
            return true;
        }
        match self.block.as_ref() {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => !s.trim().is_empty(),
            _ => false,
        }
    }

    pub fn block_reason_or(&self, fallback: impl FnOnce() -> String) -> String {
        if let Some(reason) = &self.reason
            && !reason.trim().is_empty()
        {
            return reason.clone();
        }
        if let Some(Value::String(reason)) = &self.block
            && !reason.trim().is_empty()
        {
            return reason.clone();
        }
        fallback()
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
            timeout: Duration::from_millis(
                spec.timeout_ms
                    .clamp(MIN_HOOK_TIMEOUT_MS, MAX_HOOK_TIMEOUT_MS),
            ),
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
            .map(|tok| expand_plugin_dir_vars(tok, &dir_str))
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
    let in_fut = async move {
        if let Some(mut s) = stdin {
            let _ = s.write_all(&stdin_bytes).await;
            let _ = s.shutdown().await;
        }
    };
    let out_fut = async move {
        let mut buf = Vec::new();
        if let Some(r) = stdout {
            let mut limited = r.take(MAX_HOOK_OUTPUT_BYTES);
            let _ = limited.read_to_end(&mut buf).await;
        }
        buf
    };
    let err_fut = async move {
        let mut buf = Vec::new();
        if let Some(r) = stderr {
            let mut limited = r.take(MAX_HOOK_OUTPUT_BYTES);
            let _ = limited.read_to_end(&mut buf).await;
        }
        buf
    };
    let ((), out_bytes, err_bytes, status_res) =
        tokio::join!(in_fut, out_fut, err_fut, child.wait());
    (out_bytes, err_bytes, status_res)
}

fn interpret_hook_output(
    plugin_id: &str,
    out_bytes: &[u8],
    err_bytes: &[u8],
    status_res: std::io::Result<std::process::ExitStatus>,
) -> HookDecision {
    let stdout_str = String::from_utf8_lossy(out_bytes);
    let stderr_str = String::from_utf8_lossy(err_bytes);

    match status_res {
        Ok(status) if status.success() => {
            parse_hook_decision_stdout(&stdout_str).unwrap_or_else(HookDecision::continue_default)
        }
        Ok(status) => {
            if let Some(decision) = parse_hook_decision_stdout(&stdout_str)
                && decision.is_block()
            {
                return decision;
            }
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

fn try_parse_hook_decision_json(raw: &str) -> Option<HookDecision> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    if !HOOK_DECISION_KEYS.iter().any(|k| obj.contains_key(*k)) {
        return None;
    }
    serde_json::from_value::<HookDecision>(val).ok()
}

fn parse_hook_decision_stdout(stdout: &str) -> Option<HookDecision> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(decision) = try_parse_hook_decision_json(trimmed) {
        return Some(decision);
    }
    // Fall back to checking the last JSON object line in case the script logged plain text earlier.
    for line in trimmed.lines().rev() {
        let l = line.trim();
        if l.starts_with('{')
            && let Some(decision) = try_parse_hook_decision_json(l)
        {
            return Some(decision);
        }
    }
    None
}

#[async_trait]
impl AgentHook for PluginCommandHook {
    async fn on_session_start(&self, session_id: &str, workspace: &str) -> Option<String> {
        if self.event != HookEvent::SessionStart {
            return None;
        }
        let payload = json!({
            "event": "session_start",
            "session_id": session_id,
            "workspace": workspace,
        });
        let decision = self.execute(&payload).await;
        decision.system_note.filter(|s| !s.trim().is_empty())
    }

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
        let is_block = decision.is_block();
        let block_reason = is_block.then(|| {
            decision.block_reason_or(|| format!("blocked by plugin '{}' hook", self.plugin_id))
        });
        BeforeTurnOutcome {
            block_reason,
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
        let block_reason = is_block.then(|| {
            decision.block_reason_or(|| format!("blocked by plugin '{}' hook", self.plugin_id))
        });
        BeforeToolOutcome {
            block_reason,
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
            let msg =
                decision.block_reason_or(|| format!("blocked by plugin '{}' hook", self.plugin_id));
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

    async fn pre_compact(
        &self,
        session_id: &str,
        message_count: usize,
        used_tokens: usize,
    ) -> PreCompactOutcome {
        if self.event != HookEvent::PreCompact {
            return PreCompactOutcome::default();
        }
        let payload = json!({
            "event": "pre_compact",
            "session_id": session_id,
            "message_count": message_count,
            "used_tokens": used_tokens,
            "workspace": self.workspace.to_string_lossy(),
        });
        let decision = self.execute(&payload).await;
        let is_block = decision.is_block();
        PreCompactOutcome {
            block_reason: is_block.then(|| {
                decision.block_reason_or(|| format!("blocked by plugin '{}' hook", self.plugin_id))
            }),
            custom_instructions: decision
                .custom_instructions
                .filter(|s| !s.trim().is_empty()),
        }
    }

    async fn post_compact(
        &self,
        session_id: &str,
        messages_before: usize,
        messages_after: usize,
        summary: &str,
    ) {
        if self.event != HookEvent::PostCompact {
            return;
        }
        let payload = json!({
            "event": "post_compact",
            "session_id": session_id,
            "messages_before": messages_before,
            "messages_after": messages_after,
            "summary": summary,
            "workspace": self.workspace.to_string_lossy(),
        });
        let _ = self.execute(&payload).await;
    }

    async fn on_stop(&self, session_id: &str, reason: &str) {
        if self.event != HookEvent::OnStop {
            return;
        }
        let payload = json!({
            "event": "on_stop",
            "session_id": session_id,
            "reason": reason,
            "workspace": self.workspace.to_string_lossy(),
        });
        let _ = self.execute(&payload).await;
    }

    async fn on_subagent_stop(
        &self,
        subagent_id: &str,
        label: &str,
        succeeded: bool,
        summary: &str,
    ) {
        if self.event != HookEvent::SubagentStop || !self.matches_tool(label) {
            return;
        }
        let payload = json!({
            "event": "subagent_stop",
            "subagent_id": subagent_id,
            "label": label,
            "succeeded": succeeded,
            "summary": summary,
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

    fn capture_stdin_command(dest: &Path) -> Vec<String> {
        let dest_str = dest.to_string_lossy().into_owned();
        #[cfg(windows)]
        {
            vec![
                "powershell".to_string(),
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                format!(
                    "$raw = [Console]::In.ReadToEnd(); [System.IO.File]::WriteAllText('{dest_str}', $raw); Write-Output '{{\"action\":\"continue\"}}'"
                ),
            ]
        }
        #[cfg(not(windows))]
        {
            vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("cat > '{dest_str}'; printf '%s\\n' '{{\"action\":\"continue\"}}'"),
            ]
        }
    }

    #[tokio::test]
    async fn session_start_and_pre_compact_command_hooks_parse_decisions() {
        let dir = tempdir().expect("tempdir");

        // 1. session_start returns system_note
        let start_spec = HookSpec {
            event: HookEvent::SessionStart,
            matcher: None,
            command: echo_json_command(r#"{"system_note":"Welcome from plugin"}"#),
            timeout_ms: 30_000,
        };
        let start_hook = PluginCommandHook::from_spec(
            "test-plugin",
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            &start_spec,
            BTreeMap::new(),
        )
        .expect("start hook");
        assert_eq!(
            start_hook
                .on_session_start("sess-1", "/workspace")
                .await
                .as_deref(),
            Some("Welcome from plugin")
        );

        // 2. pre_compact parses block + custom_instructions
        let pre_compact_spec = HookSpec {
            event: HookEvent::PreCompact,
            matcher: None,
            command: echo_json_command(
                r#"{"block":true,"reason":"keep context","custom_instructions":"Preserve git hashes"}"#,
            ),
            timeout_ms: 30_000,
        };
        let pre_compact_hook = PluginCommandHook::from_spec(
            "test-plugin",
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            &pre_compact_spec,
            BTreeMap::new(),
        )
        .expect("pre_compact hook");
        let outcome = pre_compact_hook.pre_compact("sess-1", 24, 80_000).await;
        assert_eq!(outcome.block_reason.as_deref(), Some("keep context"));
        assert_eq!(
            outcome.custom_instructions.as_deref(),
            Some("Preserve git hashes")
        );
    }

    #[tokio::test]
    async fn post_compact_on_stop_and_subagent_stop_receive_json_payloads() {
        let dir = tempdir().expect("tempdir");

        let post_file = dir.path().join("post_compact.json");
        let post_spec = HookSpec {
            event: HookEvent::PostCompact,
            matcher: None,
            command: capture_stdin_command(&post_file),
            timeout_ms: 30_000,
        };
        let post_hook = PluginCommandHook::from_spec(
            "test-plugin",
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            &post_spec,
            BTreeMap::new(),
        )
        .expect("post_compact hook");
        post_hook
            .post_compact("sess-1", 24, 3, "short summary")
            .await;
        let post_payload: Value =
            serde_json::from_str(&std::fs::read_to_string(&post_file).expect("read post"))
                .expect("parse post json");
        assert_eq!(post_payload["event"], "post_compact");
        assert_eq!(post_payload["messages_before"], 24);
        assert_eq!(post_payload["messages_after"], 3);
        assert_eq!(post_payload["summary"], "short summary");

        let stop_file = dir.path().join("on_stop.json");
        let stop_spec = HookSpec {
            event: HookEvent::OnStop,
            matcher: None,
            command: capture_stdin_command(&stop_file),
            timeout_ms: 30_000,
        };
        let stop_hook = PluginCommandHook::from_spec(
            "test-plugin",
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            &stop_spec,
            BTreeMap::new(),
        )
        .expect("on_stop hook");
        stop_hook.on_stop("sess-1", "completed").await;
        let stop_payload: Value =
            serde_json::from_str(&std::fs::read_to_string(&stop_file).expect("read stop"))
                .expect("parse stop json");
        assert_eq!(stop_payload["event"], "on_stop");
        assert_eq!(stop_payload["session_id"], "sess-1");
        assert_eq!(stop_payload["reason"], "completed");

        let sub_file = dir.path().join("subagent_stop.json");
        let sub_spec = HookSpec {
            event: HookEvent::SubagentStop,
            matcher: Some("reviewer*".to_string()),
            command: capture_stdin_command(&sub_file),
            timeout_ms: 30_000,
        };
        let sub_hook = PluginCommandHook::from_spec(
            "test-plugin",
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            &sub_spec,
            BTreeMap::new(),
        )
        .expect("subagent_stop hook");
        // Non-matching label should not invoke the hook.
        sub_hook
            .on_subagent_stop("sub-0", "planner", true, "ignored")
            .await;
        assert!(!sub_file.exists());
        // Matching label invokes the hook and delivers structured JSON.
        sub_hook
            .on_subagent_stop("sub-1", "reviewer-1", true, "LGTM")
            .await;
        let sub_payload: Value =
            serde_json::from_str(&std::fs::read_to_string(&sub_file).expect("read sub"))
                .expect("parse sub json");
        assert_eq!(sub_payload["event"], "subagent_stop");
        assert_eq!(sub_payload["subagent_id"], "sub-1");
        assert_eq!(sub_payload["label"], "reviewer-1");
        assert_eq!(sub_payload["succeeded"], true);
        assert_eq!(sub_payload["summary"], "LGTM");
    }

    #[test]
    fn parse_hook_decision_requires_recognized_keys_and_clamps_timeout() {
        assert!(parse_hook_decision_stdout(r#"{"status":"ok"}"#).is_none());
        assert!(parse_hook_decision_stdout("{}").is_none());
        assert!(parse_hook_decision_stdout(r#"{"action":"continue"}"#).is_some());
        assert!(
            parse_hook_decision_stdout(r#"{"block":"disallowed"}"#)
                .is_some_and(|d| d.is_block() && d.block_reason_or(String::new) == "disallowed")
        );

        let dir = tempdir().expect("dir");
        let long_spec = HookSpec {
            event: HookEvent::BeforeTurn,
            matcher: None,
            command: vec!["true".to_string()],
            timeout_ms: 999_999,
        };
        let hook = PluginCommandHook::from_spec(
            "demo",
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            &long_spec,
            BTreeMap::new(),
        )
        .expect("hook");
        assert_eq!(hook.timeout, Duration::from_millis(MAX_HOOK_TIMEOUT_MS));
    }
}
