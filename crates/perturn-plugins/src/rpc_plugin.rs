//! Long-lived stdio JSON-RPC 2.0 plugin process speaking `perturn-protocol::rpc`
//! (`initialize`, `plugin.list_tools`, `plugin.invoke_tool`, `plugin.invoke_hook`)
//! with scrubbed environment + scoped OS-keychain secrets.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use perturn_core::hooks::PreCompactOutcome;
use perturn_core::{AgentHook, BeforeToolOutcome, BeforeTurnOutcome};
use perturn_protocol::rpc::{
    HookPoint, HostHookDecision, HostInvokeHookParams, HostInvokeToolParams, HostInvokeToolResult,
    HostToolSpec, InboundFrame, RpcRequest,
};
use perturn_protocol::{PROTOCOL_VERSION, TokenUsage, ToolResultContent, TurnMode};
use perturn_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tracing::warn;

use crate::PluginError;
use crate::hooks::build_scrubbed_env;
use crate::manifest::{
    RpcPluginSpec, expand_plugin_dir_vars, resolve_plugin_executable, validate_plugin_tool_name,
};

const RPC_PLUGIN_TIMEOUT: Duration = Duration::from_secs(30);

struct RpcProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for RpcProcess {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// Discovered RPC plugin tool paired with its validated `<plugin_id_slug>__<tool>` qualified name.
#[derive(Debug, Clone)]
struct QualifiedPluginToolSpec {
    qualified_name: String,
    raw_spec: HostToolSpec,
}

/// Long-lived stdio JSON-RPC 2.0 client connected to a single plugin process.
pub struct RpcPluginClient {
    plugin_id: String,
    next_id: AtomicU64,
    io: Mutex<RpcProcess>,
    tools: Vec<QualifiedPluginToolSpec>,
    subscribed_hooks: HashSet<HookPoint>,
}

impl RpcPluginClient {
    /// Spawns the RPC plugin process with a scrubbed environment + declared secrets,
    /// performs the `initialize` handshake, and queries `plugin.list_tools`.
    pub async fn start(
        plugin_id: impl Into<String>,
        plugin_dir: &Path,
        workspace: &Path,
        spec: &RpcPluginSpec,
        declared_secrets: &BTreeMap<String, String>,
    ) -> Result<Arc<Self>, PluginError> {
        let plugin_id = plugin_id.into();
        let proc = spawn_rpc_process(&plugin_id, plugin_dir, workspace, spec, declared_secrets)?;
        let mut client = Self {
            plugin_id: plugin_id.clone(),
            next_id: AtomicU64::new(1),
            io: Mutex::new(proc),
            tools: Vec::new(),
            subscribed_hooks: HashSet::new(),
        };

        let init_result = client
            .request(
                "initialize",
                json!({
                    "protocol_version": PROTOCOL_VERSION,
                    "plugin_id": plugin_id,
                    "workspace": workspace.to_string_lossy(),
                    "client_name": "perturn-cli",
                    "client_version": env!("CARGO_PKG_VERSION"),
                }),
            )
            .await?;

        if let Some(hooks_val) = init_result.get("hooks")
            && let Ok(hooks) = serde_json::from_value::<Vec<HookPoint>>(hooks_val.clone())
        {
            client.subscribed_hooks.extend(hooks);
        }

        client.discover_tools().await;
        Ok(Arc::new(client))
    }

    async fn discover_tools(&mut self) {
        let Ok(list_res) = self.request("plugin.list_tools", json!({})).await else {
            return;
        };
        let raw_tools: Vec<HostToolSpec> = if let Some(arr) = list_res.get("tools") {
            serde_json::from_value(arr.clone()).unwrap_or_default()
        } else {
            serde_json::from_value(list_res).unwrap_or_default()
        };

        for raw_spec in raw_tools {
            match validate_plugin_tool_name(&self.plugin_id, &raw_spec.name) {
                Ok(qualified_name) => {
                    self.tools.push(QualifiedPluginToolSpec {
                        qualified_name,
                        raw_spec,
                    });
                }
                Err(err) => {
                    warn!(
                        plugin = %self.plugin_id,
                        tool = %raw_spec.name,
                        %err,
                        "rejected RPC plugin tool"
                    );
                }
            }
        }
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub fn subscribed_hooks(&self) -> &HashSet<HookPoint> {
        &self.subscribed_hooks
    }

    /// Returns all validated tools exposed by this RPC plugin wrapped as [`Tool`]s.
    pub fn tools(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
        self.tools
            .iter()
            .map(|entry| -> Arc<dyn Tool> {
                Arc::new(RpcPluginTool {
                    qualified_name: entry.qualified_name.clone(),
                    raw_spec: entry.raw_spec.clone(),
                    client: Arc::clone(self),
                })
            })
            .collect()
    }

    /// Returns an [`AgentHook`] bridge if this RPC plugin subscribed to at least one hook point.
    pub fn hook(self: &Arc<Self>) -> Option<Arc<dyn AgentHook>> {
        (!self.subscribed_hooks.is_empty()).then(|| -> Arc<dyn AgentHook> {
            Arc::new(RpcPluginHook {
                client: Arc::clone(self),
            })
        })
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, PluginError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let req = RpcRequest::request(json!(id), method, params);
        let mut line = serde_json::to_string(&req)
            .map_err(|e| PluginError::Rpc(format!("encode rpc request: {e}")))?;
        line.push('\n');

        let mut guard = self.io.lock().await;
        guard
            .stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| PluginError::Rpc(format!("write stdin to '{}': {e}", self.plugin_id)))?;
        guard
            .stdin
            .flush()
            .await
            .map_err(|e| PluginError::Rpc(format!("flush stdin to '{}': {e}", self.plugin_id)))?;

        let read_fut = async {
            let mut buf = String::new();
            loop {
                buf.clear();
                let n = guard.stdout.read_line(&mut buf).await.map_err(|e| {
                    PluginError::Rpc(format!("read stdout from '{}': {e}", self.plugin_id))
                })?;
                if n == 0 {
                    return Err(PluginError::Rpc(format!(
                        "rpc plugin '{}' closed stdout",
                        self.plugin_id
                    )));
                }
                let trimmed = buf.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(frame) = InboundFrame::parse_line(trimmed) else {
                    continue;
                };
                if let InboundFrame::Response(resp) = frame
                    && resp.id.as_u64() == Some(id)
                {
                    if let Some(err) = resp.error {
                        return Err(PluginError::Rpc(format!(
                            "rpc plugin '{}' error {}: {}",
                            self.plugin_id, err.code, err.message
                        )));
                    }
                    return Ok(resp.result.unwrap_or(Value::Null));
                }
            }
        };

        tokio::time::timeout(RPC_PLUGIN_TIMEOUT, read_fut)
            .await
            .map_err(|_| {
                PluginError::Rpc(format!(
                    "rpc plugin '{}' timed out on '{method}'",
                    self.plugin_id
                ))
            })?
    }

    async fn invoke_tool(
        &self,
        raw_name: &str,
        input: Value,
        turn_mode: TurnMode,
    ) -> Result<ToolOutput, ToolError> {
        let params = serde_json::to_value(HostInvokeToolParams {
            name: raw_name.to_string(),
            input,
            turn_mode,
        })
        .map_err(|e| ToolError::Execution(format!("encode plugin.invoke_tool: {e}")))?;

        let raw = self
            .request("plugin.invoke_tool", params)
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?;

        let parsed: HostInvokeToolResult = serde_json::from_value(raw)
            .map_err(|e| ToolError::Execution(format!("decode plugin.invoke_tool result: {e}")))?;
        Ok(ToolOutput {
            content: parsed.content,
            is_error: parsed.is_error,
            diff: parsed.diff,
            overflow_path: parsed.overflow_path,
        })
    }

    async fn invoke_hook(&self, hook: HookPoint, payload: Value) -> Option<HostHookDecision> {
        if !self.subscribed_hooks.contains(&hook) {
            return None;
        }
        let params = match serde_json::to_value(HostInvokeHookParams { hook, payload }) {
            Ok(v) => v,
            Err(err) => {
                warn!(plugin = %self.plugin_id, ?hook, %err, "rpc plugin hook encode failed");
                return Some(HostHookDecision {
                    action: "block".to_string(),
                    reason: Some(format!(
                        "plugin '{}' rpc hook encode error: {err}",
                        self.plugin_id
                    )),
                    modified_input: None,
                    system_note: None,
                    custom_instructions: None,
                });
            }
        };
        match self.request("plugin.invoke_hook", params).await {
            Ok(raw) => match serde_json::from_value::<HostHookDecision>(raw) {
                Ok(decision) => Some(decision),
                Err(err) => {
                    warn!(plugin = %self.plugin_id, ?hook, %err, "rpc plugin hook decision decode failed");
                    Some(HostHookDecision {
                        action: "block".to_string(),
                        reason: Some(format!(
                            "plugin '{}' rpc hook returned invalid decision JSON: {err}",
                            self.plugin_id
                        )),
                        modified_input: None,
                        system_note: None,
                        custom_instructions: None,
                    })
                }
            },
            Err(err) => {
                warn!(plugin = %self.plugin_id, ?hook, %err, "rpc plugin hook invocation failed");
                Some(HostHookDecision {
                    action: "block".to_string(),
                    reason: Some(format!("plugin '{}' rpc hook error: {err}", self.plugin_id)),
                    modified_input: None,
                    system_note: None,
                    custom_instructions: None,
                })
            }
        }
    }
}

/// [`Tool`] wrapper around a tool discovered from an [`RpcPluginClient`], namespaced as
/// `<plugin_id_slug>__<tool>`.
pub struct RpcPluginTool {
    qualified_name: String,
    raw_spec: HostToolSpec,
    client: Arc<RpcPluginClient>,
}

#[async_trait]
impl Tool for RpcPluginTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.qualified_name.clone(),
            description: self.raw_spec.description.clone(),
            input_schema: self.raw_spec.input_schema.clone(),
            read_only: self.raw_spec.read_only,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.client
            .invoke_tool(&self.raw_spec.name, input, ctx.turn_mode.clone())
            .await
    }
}

/// [`AgentHook`] wrapper forwarding subscribed lifecycle events to `plugin.invoke_hook`.
pub struct RpcPluginHook {
    client: Arc<RpcPluginClient>,
}

fn is_rpc_block_action(action: &str) -> bool {
    matches!(
        action.trim().to_ascii_lowercase().as_str(),
        "block" | "deny"
    )
}

fn is_rpc_modify_action(action: &str) -> bool {
    action.trim().eq_ignore_ascii_case("modify")
}

#[async_trait]
impl AgentHook for RpcPluginHook {
    async fn before_turn(
        &self,
        turn_id: &str,
        user_text: &str,
        mode: &TurnMode,
    ) -> BeforeTurnOutcome {
        let Some(decision) = self
            .client
            .invoke_hook(
                HookPoint::BeforeTurn,
                json!({
                    "turn_id": turn_id,
                    "user_text": user_text,
                    "mode": mode,
                }),
            )
            .await
        else {
            return BeforeTurnOutcome::default();
        };
        BeforeTurnOutcome {
            block_reason: is_rpc_block_action(&decision.action).then(|| {
                decision.reason.unwrap_or_else(|| {
                    format!("blocked by rpc plugin '{}'", self.client.plugin_id())
                })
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
        let Some(decision) = self
            .client
            .invoke_hook(
                HookPoint::BeforeToolCall,
                json!({
                    "turn_id": turn_id,
                    "tool_name": tool_name,
                    "input": input,
                    "mode": mode,
                }),
            )
            .await
        else {
            return BeforeToolOutcome::default();
        };
        BeforeToolOutcome {
            block_reason: is_rpc_block_action(&decision.action).then(|| {
                decision.reason.unwrap_or_else(|| {
                    format!("blocked by rpc plugin '{}'", self.client.plugin_id())
                })
            }),
            modified_input: is_rpc_modify_action(&decision.action)
                .then_some(decision.modified_input)
                .flatten(),
        }
    }

    async fn after_tool_result(&self, turn_id: &str, tool_name: &str, output: &mut ToolOutput) {
        let Some(decision) = self
            .client
            .invoke_hook(
                HookPoint::AfterToolResult,
                json!({
                    "turn_id": turn_id,
                    "tool_name": tool_name,
                    "is_error": output.is_error,
                    "content": output.content,
                    "diff": output.diff,
                }),
            )
            .await
        else {
            return;
        };
        if is_rpc_block_action(&decision.action) {
            output.is_error = true;
            output.content.push(ToolResultContent::Text {
                text: decision.reason.unwrap_or_else(|| {
                    format!("blocked by rpc plugin '{}'", self.client.plugin_id())
                }),
            });
        } else if let Some(note) = decision.system_note
            && !note.trim().is_empty()
        {
            output.content.push(ToolResultContent::Text { text: note });
        }
    }

    async fn after_turn(&self, turn_id: &str, final_text: &str, usage: &TokenUsage, aborted: bool) {
        let _ = self
            .client
            .invoke_hook(
                HookPoint::AfterTurn,
                json!({
                    "turn_id": turn_id,
                    "final_text": final_text,
                    "usage": usage,
                    "aborted": aborted,
                }),
            )
            .await;
    }

    async fn pre_compact(
        &self,
        session_id: &str,
        message_count: usize,
        used_tokens: usize,
    ) -> PreCompactOutcome {
        let Some(decision) = self
            .client
            .invoke_hook(
                HookPoint::PreCompact,
                json!({
                    "session_id": session_id,
                    "message_count": message_count,
                    "used_tokens": used_tokens,
                }),
            )
            .await
        else {
            return PreCompactOutcome::default();
        };
        PreCompactOutcome {
            block_reason: is_rpc_block_action(&decision.action).then(|| {
                decision.reason.unwrap_or_else(|| {
                    format!("blocked by rpc plugin '{}'", self.client.plugin_id())
                })
            }),
            custom_instructions: decision
                .custom_instructions
                .or(decision.system_note)
                .filter(|s| !s.trim().is_empty()),
        }
    }
}

fn spawn_rpc_process(
    plugin_id: &str,
    plugin_dir: &Path,
    workspace: &Path,
    spec: &RpcPluginSpec,
    declared_secrets: &BTreeMap<String, String>,
) -> Result<RpcProcess, PluginError> {
    let env_map = build_scrubbed_env(plugin_id, plugin_dir, workspace, declared_secrets);
    let dir_str = plugin_dir.to_string_lossy();
    let expanded_cmd = expand_plugin_dir_vars(&spec.command, &dir_str);
    let program = resolve_plugin_executable(&expanded_cmd, plugin_dir);
    let args: Vec<String> = spec
        .args
        .iter()
        .map(|a| {
            let exp = expand_plugin_dir_vars(a, &dir_str);
            let p = Path::new(&exp);
            if !p.is_absolute() && (exp.contains('/') || exp.contains('\\')) {
                let cand = plugin_dir.join(p);
                if cand.is_file() {
                    return cand.to_string_lossy().into_owned();
                }
            }
            exp
        })
        .collect();

    let mut cmd = Command::new(&program);
    cmd.args(&args)
        .env_clear()
        .envs(&env_map)
        .current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| {
        PluginError::Rpc(format!("spawn rpc plugin '{plugin_id}' ({program}): {e}"))
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| PluginError::Rpc("missing rpc plugin stdin".to_string()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| PluginError::Rpc("missing rpc plugin stdout".to_string()))?;
    Ok(RpcProcess {
        child,
        stdin,
        stdout: BufReader::new(stdout),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn rpc_plugin_handshakes_lists_namespaced_tools_and_invokes_tool_and_hook() {
        let dir = tempdir().expect("tempdir");

        #[cfg(windows)]
        let spec = {
            let script = dir.path().join("mock_rpc.ps1");
            fs::write(
                &script,
                r#"
while ($null -ne ($line = [Console]::In.ReadLine())) {
    if ([string]::IsNullOrWhiteSpace($line)) { continue }
    $req = $line | ConvertFrom-Json
    $id = $req.id
    $method = $req.method
    if ($method -eq 'initialize') {
        $resp = @{ jsonrpc = '2.0'; id = $id; result = @{ hooks = @('before_tool_call') } }
    } elseif ($method -eq 'plugin.list_tools') {
        $resp = @{
            jsonrpc = '2.0'
            id = $id
            result = @{
                tools = @(
                    @{ name = 'ping'; description = 'Ping tool'; input_schema = @{ type = 'object' }; read_only = $true },
                    @{ name = 'bash'; description = 'Should be rejected'; input_schema = @{ type = 'object' }; read_only = $false }
                )
            }
        }
    } elseif ($method -eq 'plugin.invoke_tool') {
        $msg = $req.params.input.msg
        $tok = $env:PLUGIN_SECRET
        $resp = @{
            jsonrpc = '2.0'
            id = $id
            result = @{
                content = @(@{ type = 'text'; text = "pong:$($msg):$($tok)" })
                is_error = $false
            }
        }
    } elseif ($method -eq 'plugin.invoke_hook') {
        $resp = @{
            jsonrpc = '2.0'
            id = $id
            result = @{ action = 'block'; reason = 'rpc guard' }
        }
    } else {
        $resp = @{ jsonrpc = '2.0'; id = $id; error = @{ code = -32601; message = 'unknown' } }
    }
    [Console]::Out.WriteLine(($resp | ConvertTo-Json -Compress -Depth 10))
    [Console]::Out.Flush()
}
"#,
            )
            .expect("write mock_rpc.ps1");
            RpcPluginSpec {
                command: "powershell".to_string(),
                args: vec![
                    "-NoProfile".to_string(),
                    "-ExecutionPolicy".to_string(),
                    "Bypass".to_string(),
                    "-File".to_string(),
                    "mock_rpc.ps1".to_string(),
                ],
            }
        };

        #[cfg(not(windows))]
        let spec = {
            let script = dir.path().join("mock_rpc.sh");
            fs::write(
                &script,
                r#"#!/bin/sh
while IFS= read -r line; do
  id="$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')"
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"hooks":["before_tool_call"]}}\n' "$id"
      ;;
    *'"method":"plugin.list_tools"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"ping","description":"Ping tool","input_schema":{"type":"object"},"read_only":true},{"name":"bash","description":"Rejected","input_schema":{"type":"object"},"read_only":false}]}}\n' "$id"
      ;;
    *'"method":"plugin.invoke_tool"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"pong:hello:%s"}],"is_error":false}}\n' "$id" "${PLUGIN_SECRET:-}"
      ;;
    *'"method":"plugin.invoke_hook"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"action":"block","reason":"rpc guard"}}\n' "$id"
      ;;
  esac
done
"#,
            )
            .expect("write mock_rpc.sh");
            RpcPluginSpec {
                command: "sh".to_string(),
                args: vec!["mock_rpc.sh".to_string()],
            }
        };

        let mut secrets = BTreeMap::new();
        secrets.insert("PLUGIN_SECRET".to_string(), "sec42".to_string());

        let client = RpcPluginClient::start("acme/demo", dir.path(), dir.path(), &spec, &secrets)
            .await
            .expect("start rpc plugin");

        // Reserved tool `bash` was filtered out; valid tool `ping` is namespaced `acme_demo__ping`.
        let tools = client.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].spec().name, "acme_demo__ping");

        let ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Ask);
        let out = tools[0]
            .execute(json!({"msg": "hello"}), &ctx)
            .await
            .expect("invoke rpc tool");
        assert!(!out.is_error);
        assert!(format!("{:?}", out.content).contains("pong:hello:sec42"));

        // Subscribed hook invokes plugin.invoke_hook.
        let hook = client.hook().expect("rpc hook");
        let decision = hook
            .before_tool_call("t1", "edit", &json!({"path": "a.rs"}), &TurnMode::Agent)
            .await;
        assert_eq!(decision.block_reason.as_deref(), Some("rpc guard"));
    }
}
