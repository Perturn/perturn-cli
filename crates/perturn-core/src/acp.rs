//! Native Agent Client Protocol (ACP) JSON-RPC 2.0 stdio server (`perturn acp`).
//!
//! Speaks the newline-delimited ACP v1 protocol for editors such as Zed, JetBrains IDEs,
//! Neovim, and Emacs over `stdin`/`stdout` (or arbitrary async streams for testing).
//!
//! Concurrency design (zero-deadlock):
//! - Outbound frames serialize through a single unbounded writer channel so `session/update`
//!   notifications, reverse `session/request_permission` requests, and final responses preserve
//!   strict FIFO wire ordering.
//! - The inbound reader loop immediately resolves reverse `session/request_permission` client
//!   responses, handles `session/cancel` notifications, and updates modes without blocking on
//!   in-flight `session/prompt` turns.
//! - An [`AgentSession`] actor executes prompts, session creation/loading, and model updates
//!   sequentially, flushing all per-turn `session/update` notifications before writing the final
//!   `session/prompt` JSON-RPC response.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::DateTime;
use perturn_protocol::rpc::{InboundFrame, RpcError, RpcRequest, RpcResponse, error_codes};
use perturn_protocol::{
    AgentEvent, ApprovalDecision, ApprovalRisk, ContentBlock, FileDiff, Message, ReasoningEffort,
    Role, SubagentStatus, ToolImageAttachment, ToolResultContent, TurnMode, UiRequest, UiResponse,
};
use perturn_session::{SessionError, SqliteSessionStore};
use perturn_tools::{SandboxMode, UiPromptHandler, detect_sandbox_backend, summarize_tool_call};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite,
    AsyncWriteExt as _, BufReader,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::CoreError;
use crate::agent::AgentSession;

/// Agent Client Protocol (ACP) major version negotiated during `initialize`.
pub const ACP_PROTOCOL_VERSION: u32 = 1;

const PERMISSION_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Slash command advertised to ACP clients via `available_commands_update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpSlashCommand {
    pub name: String,
    pub description: String,
    pub input_hint: Option<String>,
}

/// Native Agent Client Protocol (ACP) JSON-RPC 2.0 server wrapping an [`AgentSession`].
pub struct AcpServer {
    session: AgentSession,
    initial_mode: TurnMode,
    extra_commands: Vec<AcpSlashCommand>,
}

impl AcpServer {
    /// Creates a new ACP server owning `session` (defaulting to [`TurnMode::Agent`]).
    pub fn new(session: AgentSession) -> Self {
        Self {
            session,
            initial_mode: TurnMode::Agent,
            extra_commands: Vec::new(),
        }
    }

    /// Overrides the initial [`TurnMode`] exposed to ACP clients.
    #[must_use]
    pub fn with_mode(mut self, mode: TurnMode) -> Self {
        self.initial_mode = mode;
        self
    }

    /// Registers additional slash commands (e.g., from plugins) advertised via
    /// `available_commands_update`.
    #[must_use]
    pub fn with_commands(mut self, commands: Vec<AcpSlashCommand>) -> Self {
        self.extra_commands = commands;
        self
    }

    /// Runs the ACP server on process `stdin` / `stdout`.
    pub async fn run_stdio(self) -> Result<(), CoreError> {
        run_acp_streams_with_config(
            self.session,
            self.initial_mode,
            self.extra_commands,
            tokio::io::stdin(),
            tokio::io::stdout(),
        )
        .await
    }

    /// Runs the ACP server over arbitrary async `reader` and `writer` streams.
    pub async fn run_streams<R, W>(self, reader: R, writer: W) -> Result<(), CoreError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        run_acp_streams_with_config(
            self.session,
            self.initial_mode,
            self.extra_commands,
            reader,
            writer,
        )
        .await
    }
}

/// Runs the native ACP JSON-RPC 2.0 server on process `stdin` / `stdout`.
pub async fn run_acp_stdio(session: AgentSession) -> Result<(), CoreError> {
    AcpServer::new(session).run_stdio().await
}

/// Runs the native ACP JSON-RPC 2.0 server over arbitrary async `reader` and `writer` streams.
pub async fn run_acp_streams<R, W>(
    session: AgentSession,
    reader: R,
    writer: W,
) -> Result<(), CoreError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    AcpServer::new(session).run_streams(reader, writer).await
}

/// Shared outbound writer + reverse JSON-RPC request correlation (Agent -> Client).
struct AcpTransport {
    out_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    next_request_id: AtomicU64,
    pending_client_calls: Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>,
}

impl AcpTransport {
    fn new(out_tx: mpsc::UnboundedSender<String>) -> Self {
        Self {
            out_tx: Mutex::new(Some(out_tx)),
            next_request_id: AtomicU64::new(1),
            pending_client_calls: Mutex::new(HashMap::new()),
        }
    }

    fn send_raw(&self, line: String) -> bool {
        if let Ok(guard) = self.out_tx.lock()
            && let Some(tx) = guard.as_ref()
        {
            return tx.send(line).is_ok();
        }
        false
    }

    fn close(&self) {
        if let Ok(mut guard) = self.out_tx.lock() {
            let _ = guard.take();
        }
    }

    fn cancel_all_pending(&self) {
        if let Ok(mut guard) = self.pending_client_calls.lock() {
            guard.clear();
        }
    }

    fn send_response(&self, resp: &RpcResponse) {
        if let Ok(line) = serde_json::to_string(resp) {
            let _ = self.send_raw(line);
        }
    }

    fn send_notification(&self, method: &str, params: Value) {
        let req = RpcRequest::notification(method, params);
        if let Ok(line) = serde_json::to_string(&req) {
            let _ = self.send_raw(line);
        }
    }

    /// Sends an Agent -> Client JSON-RPC request and awaits the correlated response,
    /// aborting immediately if `cancel` fires or the transport closes.
    async fn call_client(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, RpcError> {
        if cancel.is_cancelled() {
            return Err(RpcError::new(
                error_codes::HOST_CALL_FAILED,
                "request cancelled",
            ));
        }

        let id = self.next_request_id.fetch_add(1, Ordering::SeqCst);
        let req = RpcRequest::request(json!(id), method, params);
        let line = serde_json::to_string(&req).map_err(|e| {
            RpcError::new(
                error_codes::INTERNAL_ERROR,
                format!("encode ACP request '{method}': {e}"),
            )
        })?;

        let (tx, rx) = oneshot::channel();
        if let Ok(mut guard) = self.pending_client_calls.lock() {
            guard.insert(id, tx);
        }

        if !self.send_raw(line) {
            self.remove_pending(id);
            return Err(RpcError::new(
                error_codes::HOST_CALL_FAILED,
                "ACP output channel closed before request",
            ));
        }

        tokio::select! {
            () = cancel.cancelled() => {
                self.remove_pending(id);
                Err(RpcError::new(error_codes::HOST_CALL_FAILED, "request cancelled"))
            }
            res = tokio::time::timeout(PERMISSION_TIMEOUT, rx) => match res {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(_)) => Err(RpcError::new(
                    error_codes::HOST_CALL_FAILED,
                    "ACP client closed channel without replying",
                )),
                Err(_) => {
                    self.remove_pending(id);
                    Err(RpcError::new(
                        error_codes::HOST_CALL_FAILED,
                        format!("ACP client call '{method}' timed out"),
                    ))
                }
            }
        }
    }

    fn remove_pending(&self, id: u64) {
        if let Ok(mut guard) = self.pending_client_calls.lock() {
            guard.remove(&id);
        }
    }

    fn resolve_client_response(&self, resp: RpcResponse) {
        let id = resp
            .id
            .as_u64()
            .or_else(|| resp.id.as_str().and_then(|s| s.parse::<u64>().ok()));
        let Some(id) = id else {
            return;
        };
        let tx = self
            .pending_client_calls
            .lock()
            .ok()
            .and_then(|mut g| g.remove(&id));
        if let Some(tx) = tx {
            let outcome = match (resp.result, resp.error) {
                (Some(val), _) => Ok(val),
                (_, Some(err)) => Err(err),
                (None, None) => Ok(Value::Null),
            };
            let _ = tx.send(outcome);
        }
    }
}

/// Bridges core interactive `UiRequest::Approval` prompts to ACP `session/request_permission`.
struct AcpUiHandler {
    transport: Arc<AcpTransport>,
    active_session_id: Arc<Mutex<Uuid>>,
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
}

#[async_trait]
impl UiPromptHandler for AcpUiHandler {
    async fn prompt(&self, request: UiRequest) -> Option<UiResponse> {
        match request {
            UiRequest::Approval {
                request_id,
                tool_name,
                title,
                summary,
                risk,
                command,
                diff,
            } => {
                let session_id = self
                    .active_session_id
                    .lock()
                    .map_or_else(|_| Uuid::nil(), |g| *g)
                    .to_string();
                let cancel = self
                    .active_cancel
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .unwrap_or_default();

                let params = build_permission_params(
                    &session_id,
                    &request_id,
                    &tool_name,
                    &title,
                    &summary,
                    risk,
                    command.as_deref(),
                    diff.as_ref(),
                );

                match self
                    .transport
                    .call_client("session/request_permission", params, &cancel)
                    .await
                {
                    Ok(val) => Some(UiResponse::Approval {
                        request_id,
                        decision: parse_permission_decision(&val),
                        feedback: None,
                    }),
                    Err(err) => Some(UiResponse::Approval {
                        request_id,
                        decision: ApprovalDecision::Deny,
                        feedback: Some(err.message),
                    }),
                }
            }
            UiRequest::Notify { level, message } => {
                tracing::debug!(?level, "ACP notify: {message}");
                None
            }
            UiRequest::Select { .. } | UiRequest::Input { .. } => None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_permission_params(
    session_id: &str,
    request_id: &str,
    tool_name: &str,
    title: &str,
    summary: &str,
    risk: ApprovalRisk,
    command: Option<&str>,
    diff: Option<&FileDiff>,
) -> Value {
    let mut raw_input = json!({
        "tool": tool_name,
        "summary": summary,
        "risk": risk,
    });
    if let Some(cmd) = command
        && let Some(obj) = raw_input.as_object_mut()
    {
        obj.insert("command".to_string(), json!(cmd));
    }
    if let Some(file_diff) = diff
        && let Some(obj) = raw_input.as_object_mut()
    {
        obj.insert("addedLines".to_string(), json!(file_diff.added_lines));
        obj.insert("removedLines".to_string(), json!(file_diff.removed_lines));
        obj.insert("truncated".to_string(), json!(file_diff.truncated));
    }

    let mut tool_call = json!({
        "toolCallId": request_id,
        "title": title,
        "kind": acp_tool_kind(tool_name),
        "status": "pending",
        "rawInput": raw_input,
    });
    if let Some(file_diff) = diff
        && let Some(obj) = tool_call.as_object_mut()
    {
        obj.insert(
            "content".to_string(),
            Value::Array(build_diff_content_blocks(file_diff)),
        );
        obj.insert("locations".to_string(), json!([{ "path": file_diff.path }]));
    }

    json!({
        "sessionId": session_id,
        "toolCall": tool_call,
        "options": [
            {
                "optionId": "allow_once",
                "name": "Allow once",
                "kind": "allow_once"
            },
            {
                "optionId": "allow_always",
                "name": "Allow for session",
                "kind": "allow_always"
            },
            {
                "optionId": "reject_once",
                "name": "Reject",
                "kind": "reject_once"
            }
        ]
    })
}

struct PromptTurn {
    req_id: Option<Value>,
    requested_session_id: Option<Uuid>,
    blocks: Vec<ContentBlock>,
    mode: TurnMode,
    cancel: CancellationToken,
}

struct SessionInitReply {
    session_id: String,
    payload: Value,
    available_commands: Vec<AcpSlashCommand>,
}

enum ActorCmd {
    NewSession {
        mode: TurnMode,
        reply: oneshot::Sender<Result<SessionInitReply, RpcError>>,
    },
    LoadSession {
        session_id: Uuid,
        mode: TurnMode,
        reply: oneshot::Sender<Result<SessionInitReply, RpcError>>,
    },
    SetModel {
        model: String,
        reply: oneshot::Sender<String>,
    },
    RunPrompt(PromptTurn),
    Shutdown,
}

struct ActorState {
    transport: Arc<AcpTransport>,
    active_session_id: Arc<Mutex<Uuid>>,
    active_mode: Arc<Mutex<TurnMode>>,
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    is_working: Arc<AtomicBool>,
    extra_commands: Vec<AcpSlashCommand>,
}

impl ActorState {
    async fn run(self, mut session: AgentSession, mut cmd_rx: mpsc::UnboundedReceiver<ActorCmd>) {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                ActorCmd::NewSession { mode, reply } => {
                    let outcome = match session.new_session() {
                        Ok(id) => {
                            set_shared_uuid(&self.active_session_id, id);
                            let models = session.list_models().await;
                            let available_commands =
                                collect_available_commands(&session, &self.extra_commands);
                            Ok(SessionInitReply {
                                session_id: id.to_string(),
                                payload: build_session_state_payload(
                                    id,
                                    &mode,
                                    session.model(),
                                    &models,
                                ),
                                available_commands,
                            })
                        }
                        Err(err) => {
                            Err(RpcError::new(error_codes::INTERNAL_ERROR, err.to_string()))
                        }
                    };
                    let _ = reply.send(outcome);
                }
                ActorCmd::LoadSession {
                    session_id,
                    mode,
                    reply,
                } => {
                    let outcome = match session.switch_session(session_id) {
                        Ok(()) => {
                            set_shared_uuid(&self.active_session_id, session_id);
                            replay_session_history(&self.transport, session_id, session.messages());
                            let models = session.list_models().await;
                            let available_commands =
                                collect_available_commands(&session, &self.extra_commands);
                            Ok(SessionInitReply {
                                session_id: session_id.to_string(),
                                payload: build_session_state_payload(
                                    session_id,
                                    &mode,
                                    session.model(),
                                    &models,
                                ),
                                available_commands,
                            })
                        }
                        Err(CoreError::Session(SessionError::NotFound(missing))) => {
                            Err(RpcError::new(
                                error_codes::SESSION_NOT_FOUND,
                                format!("session not found: {missing}"),
                            ))
                        }
                        Err(err) => {
                            Err(RpcError::new(error_codes::INTERNAL_ERROR, err.to_string()))
                        }
                    };
                    let _ = reply.send(outcome);
                }
                ActorCmd::SetModel { model, reply } => {
                    session.set_model(model);
                    let _ = reply.send(session.model().to_string());
                }
                ActorCmd::RunPrompt(turn) => {
                    self.run_prompt_turn(&mut session, turn).await;
                    if let Ok(mut g) = self.active_cancel.lock() {
                        *g = None;
                    }
                    self.is_working.store(false, Ordering::SeqCst);
                }
                ActorCmd::Shutdown => {
                    session.notify_stop("acp_shutdown").await;
                    break;
                }
            }
        }
    }

    async fn run_prompt_turn(&self, session: &mut AgentSession, turn: PromptTurn) {
        if let Some(target_id) = turn.requested_session_id
            && target_id != session.session_id()
        {
            if let Err(err) = session.switch_session(target_id) {
                if let Some(id) = turn.req_id {
                    let code = match err {
                        CoreError::Session(SessionError::NotFound(_)) => {
                            error_codes::SESSION_NOT_FOUND
                        }
                        _ => error_codes::INTERNAL_ERROR,
                    };
                    self.transport
                        .send_response(&RpcResponse::err(id, RpcError::new(code, err.to_string())));
                }
                return;
            }
            set_shared_uuid(&self.active_session_id, target_id);
        }

        let sid_uuid = session.session_id();
        let sid = sid_uuid.to_string();

        let (blocks, mode) = match self
            .try_handle_slash_command(session, &sid, turn.blocks, turn.mode, &turn.cancel)
            .await
        {
            SlashCommandOutcome::HandledLocally { text, stop_reason } => {
                if !text.is_empty() {
                    send_session_update(
                        &self.transport,
                        &sid,
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": text },
                        }),
                    );
                }
                if let Some(id) = turn.req_id {
                    self.transport
                        .send_response(&RpcResponse::ok(id, json!({ "stopReason": stop_reason })));
                }
                return;
            }
            SlashCommandOutcome::RunTurn { blocks, mode } => (blocks, mode),
        };

        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
        let fwd_transport = Arc::clone(&self.transport);
        let fwd_store = Arc::clone(session.store());
        let fwd_sid = sid.clone();
        let forwarder = tokio::spawn(async move {
            forward_turn_events(ev_rx, &fwd_transport, &fwd_sid, Some((fwd_store, sid_uuid))).await
        });

        let outcome = session
            .run_turn_with_blocks(blocks, mode, turn.cancel.clone(), &ev_tx)
            .await;
        drop(ev_tx);
        let saw_aborted = forwarder.await.unwrap_or(false);

        if let Some(id) = turn.req_id {
            match outcome {
                Ok(_) => {
                    let stop_reason = if saw_aborted || turn.cancel.is_cancelled() {
                        "cancelled"
                    } else {
                        "end_turn"
                    };
                    self.transport
                        .send_response(&RpcResponse::ok(id, json!({ "stopReason": stop_reason })));
                }
                Err(CoreError::Aborted) => {
                    self.transport
                        .send_response(&RpcResponse::ok(id, json!({ "stopReason": "cancelled" })));
                }
                Err(err) => {
                    self.transport.send_response(&RpcResponse::err(
                        id,
                        RpcError::new(error_codes::INTERNAL_ERROR, err.to_string()),
                    ));
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn try_handle_slash_command(
        &self,
        session: &mut AgentSession,
        sid: &str,
        mut blocks: Vec<ContentBlock>,
        mode: TurnMode,
        cancel: &CancellationToken,
    ) -> SlashCommandOutcome {
        let Some(first_text) = blocks.first().and_then(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        }) else {
            return SlashCommandOutcome::RunTurn { blocks, mode };
        };

        let Some((cmd_name, args)) = parse_slash_command_invocation(first_text) else {
            return SlashCommandOutcome::RunTurn { blocks, mode };
        };
        let cmd_lower = cmd_name.to_ascii_lowercase();

        match cmd_lower.as_str() {
            "compact" => match session.compact_history(cancel.clone()).await {
                Ok(Some((before, after))) => SlashCommandOutcome::HandledLocally {
                    text: format!("Compacted conversation history ({before} -> {after} messages)."),
                    stop_reason: "end_turn",
                },
                Ok(None) => SlashCommandOutcome::HandledLocally {
                    text: "Conversation history is already compact (nothing to summarize)."
                        .to_string(),
                    stop_reason: "end_turn",
                },
                Err(CoreError::Aborted) => SlashCommandOutcome::HandledLocally {
                    text: String::new(),
                    stop_reason: "cancelled",
                },
                Err(err) => SlashCommandOutcome::HandledLocally {
                    text: format!("Compaction failed: {err}"),
                    stop_reason: "end_turn",
                },
            },
            "effort" => {
                let text = handle_effort_slash(session, args);
                SlashCommandOutcome::HandledLocally {
                    text,
                    stop_reason: "end_turn",
                }
            }
            "sandbox" => {
                let text = handle_sandbox_slash(session, args);
                SlashCommandOutcome::HandledLocally {
                    text,
                    stop_reason: "end_turn",
                }
            }
            "plan" => {
                let next_mode = if mode == TurnMode::Plan {
                    TurnMode::Agent
                } else {
                    TurnMode::Plan
                };
                let canonical = mode_id(&next_mode);
                if let Ok(mut g) = self.active_mode.lock() {
                    *g = next_mode.clone();
                }
                send_session_update(
                    &self.transport,
                    sid,
                    json!({
                        "sessionUpdate": "current_mode_update",
                        "currentModeId": canonical,
                    }),
                );
                let text = if next_mode == TurnMode::Plan {
                    "Turn mode set to plan (read-only planning). Run /plan again to return to agent mode."
                        .to_string()
                } else {
                    "Turn mode set to agent (full tools enabled).".to_string()
                };
                SlashCommandOutcome::HandledLocally {
                    text,
                    stop_reason: "end_turn",
                }
            }
            "clear" => match session.new_session() {
                Ok(new_id) => {
                    set_shared_uuid(&self.active_session_id, new_id);
                    SlashCommandOutcome::HandledLocally {
                        text: format!("Started fresh session #{}.", &new_id.to_string()[..8]),
                        stop_reason: "end_turn",
                    }
                }
                Err(err) => SlashCommandOutcome::HandledLocally {
                    text: format!("Failed to start fresh session: {err}"),
                    stop_reason: "end_turn",
                },
            },
            "worktree" => {
                let text = handle_worktree_slash(session.workspace(), args).await;
                SlashCommandOutcome::HandledLocally {
                    text,
                    stop_reason: "end_turn",
                }
            }
            "init" => {
                let expanded = "Inspect this repository (README, build manifests, directory layout, tests, and linters) and create or update a concise `AGENTS.md` at the workspace root documenting the project overview, key directories, build/test/lint commands, and coding conventions. Keep it practical and under 120 lines.".to_string();
                blocks[0] = ContentBlock::Text { text: expanded };
                SlashCommandOutcome::RunTurn { blocks, mode }
            }
            "review" => {
                let diff_target = args.split_whitespace().next();
                let diff_cmd = match diff_target {
                    Some(base) => format!("git diff {base}...HEAD"),
                    None => "git status --short && git diff".to_string(),
                };
                let expanded = format!(
                    "Run `{diff_cmd}` and provide a concise code review of the changes: highlight bugs, security issues, edge cases, or missing tests with exact file paths and line numbers."
                );
                blocks[0] = ContentBlock::Text { text: expanded };
                SlashCommandOutcome::RunTurn {
                    blocks,
                    mode: TurnMode::Ask,
                }
            }
            "batch" => {
                if !matches!(mode, TurnMode::Agent) {
                    return SlashCommandOutcome::HandledLocally {
                        text: "/batch requires Agent mode (switch out of Ask/Plan mode first)."
                            .to_string(),
                        stop_reason: "end_turn",
                    };
                }
                let goal = args.trim();
                if goal.is_empty() {
                    return SlashCommandOutcome::HandledLocally {
                        text: "Usage: /batch <goal to decompose across parallel git worktrees>"
                            .to_string(),
                        stop_reason: "end_turn",
                    };
                }
                let expanded = format!(
                    "Decompose the following goal into independent, non-overlapping subtasks and execute them in parallel isolated git worktrees using the `batch` tool (set `merge: false` unless explicitly requested so changes can be reviewed safely). Summarize each worktree's branch, changed files, test results, and merge readiness.\n\nGoal:\n{goal}"
                );
                blocks[0] = ContentBlock::Text { text: expanded };
                SlashCommandOutcome::RunTurn {
                    blocks,
                    mode: TurnMode::Agent,
                }
            }
            _ => {
                if let Some(skill) = session.rules().find_skill(cmd_name) {
                    let skill_name = skill.name.clone();
                    match session.rules().load_skill_body(&skill_name) {
                        Ok(body) => {
                            let trimmed_args = args.trim();
                            let expanded = if trimmed_args.is_empty() {
                                format!("Follow this skill (`{skill_name}`):\n\n{body}")
                            } else {
                                format!(
                                    "Follow this skill (`{skill_name}`):\n\n{body}\n\nUser request: {trimmed_args}"
                                )
                            };
                            blocks[0] = ContentBlock::Text { text: expanded };
                            SlashCommandOutcome::RunTurn { blocks, mode }
                        }
                        Err(err) => SlashCommandOutcome::HandledLocally {
                            text: format!("Failed to load skill '{skill_name}': {err}"),
                            stop_reason: "end_turn",
                        },
                    }
                } else {
                    SlashCommandOutcome::RunTurn { blocks, mode }
                }
            }
        }
    }
}

enum SlashCommandOutcome {
    HandledLocally {
        text: String,
        stop_reason: &'static str,
    },
    RunTurn {
        blocks: Vec<ContentBlock>,
        mode: TurnMode,
    },
}

#[allow(clippy::too_many_lines)]
async fn run_acp_streams_with_config<R, W>(
    mut session: AgentSession,
    initial_mode: TurnMode,
    extra_commands: Vec<AcpSlashCommand>,
    reader: R,
    mut writer: W,
) -> Result<(), CoreError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        while let Some(mut line) = out_rx.recv().await {
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let workspace = session.workspace().to_path_buf();
    let store = Arc::clone(session.store());
    let transport = Arc::new(AcpTransport::new(out_tx));
    let active_session_id = Arc::new(Mutex::new(session.session_id()));
    let active_mode = Arc::new(Mutex::new(initial_mode));
    let active_cancel: Arc<Mutex<Option<CancellationToken>>> = Arc::new(Mutex::new(None));
    let is_working = Arc::new(AtomicBool::new(false));

    let ui_handler = Arc::new(AcpUiHandler {
        transport: Arc::clone(&transport),
        active_session_id: Arc::clone(&active_session_id),
        active_cancel: Arc::clone(&active_cancel),
    });
    session.set_ui_handler(Some(ui_handler));

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<ActorCmd>();
    let actor_state = ActorState {
        transport: Arc::clone(&transport),
        active_session_id: Arc::clone(&active_session_id),
        active_mode: Arc::clone(&active_mode),
        active_cancel: Arc::clone(&active_cancel),
        is_working: Arc::clone(&is_working),
        extra_commands,
    };
    let actor_task = tokio::spawn(actor_state.run(session, cmd_rx));

    let ctx = DispatchCtx {
        transport: &transport,
        cmd_tx: &cmd_tx,
        workspace: &workspace,
        store: &store,
        active_session_id: &active_session_id,
        active_mode: &active_mode,
        active_cancel: &active_cancel,
        is_working: &is_working,
    };

    let mut reader = BufReader::new(reader);
    let mut read_err: Option<std::io::Error> = None;

    loop {
        let next_line = match read_bounded_line(&mut reader, MAX_FRAME_BYTES).await {
            Ok(BoundedLine::Line(line)) => line,
            Ok(BoundedLine::TooLong) => {
                transport.send_response(&RpcResponse::err(
                    Value::Null,
                    RpcError::new(
                        error_codes::INVALID_REQUEST,
                        format!("ACP JSON-RPC frame exceeds {MAX_FRAME_BYTES} byte limit"),
                    ),
                ));
                continue;
            }
            Ok(BoundedLine::Eof) => break,
            Err(err) => {
                read_err = Some(err);
                break;
            }
        };

        let trimmed = next_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let frame = match InboundFrame::parse_line(trimmed) {
            Ok(f) => f,
            Err(err) => {
                transport.send_response(&RpcResponse::err(Value::Null, err));
                continue;
            }
        };

        match frame {
            InboundFrame::Response(resp) => {
                transport.resolve_client_response(resp);
            }
            InboundFrame::Request(req) => {
                if handle_inbound_request(&req, &ctx).await {
                    break;
                }
            }
        }
    }

    cancel_active_turn(&active_cancel);
    transport.cancel_all_pending();
    let _ = cmd_tx.send(ActorCmd::Shutdown);
    drop(cmd_tx);
    let _ = actor_task.await;
    transport.close();
    let _ = writer_task.await;

    if let Some(err) = read_err {
        return Err(CoreError::Session(SessionError::Io(err)));
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn forward_turn_events(
    mut ev_rx: mpsc::UnboundedReceiver<AgentEvent>,
    transport: &AcpTransport,
    session_id: &str,
    session_store: Option<(Arc<SqliteSessionStore>, Uuid)>,
) -> bool {
    let mut saw_aborted = false;
    let mut started_tools: HashSet<String> = HashSet::new();
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut todo_progress_buf: HashMap<String, String> = HashMap::new();

    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::MessageDelta { text, .. } if !text.is_empty() => {
                send_session_update(
                    transport,
                    session_id,
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": text },
                    }),
                );
            }
            AgentEvent::ThinkingDelta { text, .. } if !text.is_empty() => {
                send_session_update(
                    transport,
                    session_id,
                    json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": text },
                    }),
                );
            }
            AgentEvent::ToolStarted {
                tool_use_id,
                name,
                summary,
                ..
            } => {
                let title = if summary.trim().is_empty() {
                    name.clone()
                } else {
                    summary
                };
                started_tools.insert(tool_use_id.clone());
                tool_names.insert(tool_use_id.clone(), name.clone());
                send_session_update(
                    transport,
                    session_id,
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": tool_use_id,
                        "title": title,
                        "kind": acp_tool_kind(&name),
                        "status": "in_progress",
                    }),
                );
            }
            AgentEvent::ToolProgress {
                tool_use_id, chunk, ..
            } if !chunk.is_empty() => {
                send_session_update(
                    transport,
                    session_id,
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": tool_use_id,
                        "status": "in_progress",
                        "content": [{
                            "type": "content",
                            "content": { "type": "text", "text": chunk }
                        }],
                    }),
                );
                if tool_names.get(&tool_use_id).map(String::as_str) == Some("todo") {
                    let entry = todo_progress_buf.entry(tool_use_id).or_default();
                    entry.push_str(&chunk);
                    if let Some(plan_entries) = parse_plan_entries_from_str(entry)
                        && !plan_entries.is_empty()
                    {
                        emit_plan_update(transport, session_id, &plan_entries);
                    }
                }
            }
            AgentEvent::ToolFinished {
                tool_use_id,
                name,
                is_error,
                duration_ms,
                diff,
                images,
                ..
            } => {
                emit_tool_finished_update(
                    transport,
                    session_id,
                    &mut started_tools,
                    &tool_use_id,
                    &name,
                    is_error,
                    duration_ms,
                    diff.as_ref(),
                    &images,
                );
                let progress_text = todo_progress_buf.remove(&tool_use_id);
                tool_names.remove(&tool_use_id);
                if name == "todo" && !is_error {
                    let from_store = session_store.as_ref().and_then(|(store, sid_uuid)| {
                        extract_todo_plan_entries_from_store(store, *sid_uuid, &tool_use_id)
                    });
                    if let Some(plan_entries) = from_store {
                        emit_plan_update(transport, session_id, &plan_entries);
                    } else if let Some(buf) = progress_text.as_deref()
                        && let Some(plan_entries) = parse_plan_entries_from_str(buf)
                        && !plan_entries.is_empty()
                    {
                        emit_plan_update(transport, session_id, &plan_entries);
                    }
                }
            }
            AgentEvent::SubagentProgress {
                subagent_id,
                label,
                status,
                detail,
            } => {
                emit_subagent_progress_update(
                    transport,
                    session_id,
                    &mut started_tools,
                    &subagent_id,
                    &label,
                    status,
                    &detail,
                );
            }
            AgentEvent::TurnSettled { aborted, .. } => {
                saw_aborted = aborted;
            }
            AgentEvent::Error { message, .. } => {
                tracing::warn!("ACP turn error: {message}");
                if !message.trim().is_empty() {
                    send_session_update(
                        transport,
                        session_id,
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("[error] {message}\n") },
                        }),
                    );
                }
            }
            AgentEvent::MessageDelta { .. }
            | AgentEvent::ThinkingDelta { .. }
            | AgentEvent::ToolProgress { .. }
            | AgentEvent::TurnStarted { .. }
            | AgentEvent::UiRequest { .. }
            | AgentEvent::AttentionChanged { .. }
            | AgentEvent::ContextUsage { .. }
            | AgentEvent::ModelResolved { .. }
            | AgentEvent::CompactionFinished { .. } => {}
        }
    }

    saw_aborted
}

#[allow(clippy::too_many_arguments)]
fn emit_tool_finished_update(
    transport: &AcpTransport,
    session_id: &str,
    started_tools: &mut HashSet<String>,
    tool_use_id: &str,
    name: &str,
    is_error: bool,
    duration_ms: u64,
    diff: Option<&FileDiff>,
    images: &[ToolImageAttachment],
) {
    if started_tools.insert(tool_use_id.to_string()) {
        send_session_update(
            transport,
            session_id,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": tool_use_id,
                "title": name,
                "kind": acp_tool_kind(name),
                "status": "in_progress",
            }),
        );
    }

    let mut content = Vec::new();
    let mut locations = Vec::new();
    let raw_output = if let Some(file_diff) = diff {
        locations.push(json!({ "path": file_diff.path }));
        content.extend(build_diff_content_blocks(file_diff));
        json!({
            "addedLines": file_diff.added_lines,
            "removedLines": file_diff.removed_lines,
            "truncated": file_diff.truncated,
            "durationMs": duration_ms,
        })
    } else {
        json!({
            "durationMs": duration_ms,
        })
    };
    for img in images {
        content.push(json!({
            "type": "content",
            "content": {
                "type": "image",
                "mimeType": img.media_type,
                "data": img.data_base64
            }
        }));
    }
    if content.is_empty() {
        let verb = if is_error { "failed" } else { "completed" };
        content.push(json!({
            "type": "content",
            "content": {
                "type": "text",
                "text": format!("{name} {verb} ({duration_ms}ms)")
            }
        }));
    }

    let status = if is_error { "failed" } else { "completed" };
    let mut update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": tool_use_id,
        "status": status,
        "content": content,
        "rawOutput": raw_output,
    });
    if !locations.is_empty()
        && let Some(obj) = update.as_object_mut()
    {
        obj.insert("locations".to_string(), Value::Array(locations));
    }
    send_session_update(transport, session_id, update);
}

fn emit_subagent_progress_update(
    transport: &AcpTransport,
    session_id: &str,
    started_tools: &mut HashSet<String>,
    subagent_id: &str,
    label: &str,
    status: SubagentStatus,
    detail: &str,
) {
    let tool_call_id = if subagent_id.starts_with("subagent:") {
        subagent_id.to_string()
    } else {
        format!("subagent:{subagent_id}")
    };
    let kind = if label.starts_with("wt:") {
        "execute"
    } else {
        "think"
    };
    let title = if label.trim().is_empty() {
        tool_call_id.clone()
    } else {
        label.to_string()
    };
    let acp_status = match status {
        SubagentStatus::Starting | SubagentStatus::Running => "in_progress",
        SubagentStatus::Done => "completed",
        SubagentStatus::Error | SubagentStatus::Aborted => "failed",
    };

    let first_seen = started_tools.insert(tool_call_id.clone());
    if first_seen {
        send_session_update(
            transport,
            session_id,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": tool_call_id,
                "title": title,
                "kind": kind,
                "status": "in_progress",
            }),
        );
    }

    let is_terminal = acp_status != "in_progress";
    if !first_seen || is_terminal || !detail.trim().is_empty() {
        let mut update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": tool_call_id,
            "title": title,
            "status": acp_status,
        });
        let text = if !detail.trim().is_empty() {
            Some(detail.to_string())
        } else if is_terminal {
            Some(format!("{title} {acp_status}"))
        } else {
            None
        };
        if let Some(body) = text
            && let Some(obj) = update.as_object_mut()
        {
            obj.insert(
                "content".to_string(),
                json!([{
                    "type": "content",
                    "content": { "type": "text", "text": body }
                }]),
            );
        }
        send_session_update(transport, session_id, update);
    }
}

fn emit_plan_update(transport: &AcpTransport, session_id: &str, entries: &[Value]) {
    send_session_update(
        transport,
        session_id,
        json!({
            "sessionUpdate": "plan",
            "entries": entries,
        }),
    );
}

struct DispatchCtx<'a> {
    transport: &'a Arc<AcpTransport>,
    cmd_tx: &'a mpsc::UnboundedSender<ActorCmd>,
    workspace: &'a Path,
    store: &'a Arc<SqliteSessionStore>,
    active_session_id: &'a Arc<Mutex<Uuid>>,
    active_mode: &'a Arc<Mutex<TurnMode>>,
    active_cancel: &'a Arc<Mutex<Option<CancellationToken>>>,
    is_working: &'a Arc<AtomicBool>,
}

/// Dispatches one inbound ACP request or notification. Returns `true` if the server should exit.
async fn handle_inbound_request(req: &RpcRequest, ctx: &DispatchCtx<'_>) -> bool {
    match req.method.as_str() {
        "session/prompt" => {
            dispatch_prompt(req, ctx);
            false
        }
        "session/new" => {
            match handle_new_session(&req.params, ctx).await {
                Ok(init) => {
                    if let Some(id) = req.id.clone() {
                        ctx.transport
                            .send_response(&RpcResponse::ok(id, init.payload));
                    }
                    emit_available_commands_update(
                        ctx.transport,
                        &init.session_id,
                        &init.available_commands,
                    );
                }
                Err(err) => {
                    send_optional_err(ctx.transport, req.id.clone(), err);
                }
            }
            false
        }
        "session/load" => {
            match handle_load_session(&req.params, ctx).await {
                Ok(init) => {
                    if let Some(id) = req.id.clone() {
                        ctx.transport
                            .send_response(&RpcResponse::ok(id, init.payload));
                    }
                    emit_available_commands_update(
                        ctx.transport,
                        &init.session_id,
                        &init.available_commands,
                    );
                }
                Err(err) => {
                    send_optional_err(ctx.transport, req.id.clone(), err);
                }
            }
            false
        }
        "session/cancel" => {
            let parsed: Result<CancelParams, RpcError> = parse_params(&req.params);
            match parsed.and_then(|p| {
                validate_active_session_id(p.session_id.as_deref(), ctx.active_session_id)
            }) {
                Ok(_) => {
                    cancel_active_turn(ctx.active_cancel);
                    if let Some(id) = req.id.clone() {
                        ctx.transport.send_response(&RpcResponse::ok(id, json!({})));
                    }
                }
                Err(err) => {
                    send_optional_err(ctx.transport, req.id.clone(), err);
                }
            }
            false
        }
        "shutdown" => {
            cancel_active_turn(ctx.active_cancel);
            if let Some(id) = req.id.clone() {
                ctx.transport.send_response(&RpcResponse::ok(id, json!({})));
            }
            true
        }
        _ => {
            let outcome = handle_sync_request(req, ctx).await;
            if let Some(id) = req.id.clone() {
                match outcome {
                    Ok(val) => ctx.transport.send_response(&RpcResponse::ok(id, val)),
                    Err(err) => ctx.transport.send_response(&RpcResponse::err(id, err)),
                }
            }
            false
        }
    }
}

fn dispatch_prompt(req: &RpcRequest, ctx: &DispatchCtx<'_>) {
    let params: PromptParams = match parse_params(&req.params) {
        Ok(p) => p,
        Err(err) => {
            send_optional_err(ctx.transport, req.id.clone(), err);
            return;
        }
    };

    let requested_session_id = match params.session_id.as_deref() {
        Some(raw) if !raw.trim().is_empty() => match Uuid::parse_str(raw.trim()) {
            Ok(id) => Some(id),
            Err(err) => {
                send_optional_err(
                    ctx.transport,
                    req.id.clone(),
                    RpcError::new(
                        error_codes::INVALID_PARAMS,
                        format!("invalid sessionId UUID '{raw}': {err}"),
                    ),
                );
                return;
            }
        },
        _ => None,
    };

    let blocks = parse_acp_prompt_blocks(&params.prompt);
    if blocks.is_empty() {
        send_optional_err(
            ctx.transport,
            req.id.clone(),
            RpcError::new(
                error_codes::INVALID_PARAMS,
                "session/prompt requires at least one supported content block",
            ),
        );
        return;
    }

    if ctx
        .is_working
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        send_optional_err(
            ctx.transport,
            req.id.clone(),
            RpcError::new(
                error_codes::TURN_BUSY,
                "a prompt turn is already running; send session/cancel first",
            ),
        );
        return;
    }

    let cancel = CancellationToken::new();
    if let Ok(mut g) = ctx.active_cancel.lock() {
        *g = Some(cancel.clone());
    }
    let mode = ctx
        .active_mode
        .lock()
        .map_or_else(|_| TurnMode::Agent, |g| g.clone());

    if ctx
        .cmd_tx
        .send(ActorCmd::RunPrompt(PromptTurn {
            req_id: req.id.clone(),
            requested_session_id,
            blocks,
            mode,
            cancel,
        }))
        .is_err()
    {
        ctx.is_working.store(false, Ordering::SeqCst);
        send_optional_err(
            ctx.transport,
            req.id.clone(),
            RpcError::new(error_codes::INTERNAL_ERROR, "ACP session actor closed"),
        );
    }
}

fn send_optional_err(transport: &AcpTransport, id: Option<Value>, err: RpcError) {
    if let Some(req_id) = id {
        transport.send_response(&RpcResponse::err(req_id, err));
    }
}

async fn handle_sync_request(req: &RpcRequest, ctx: &DispatchCtx<'_>) -> Result<Value, RpcError> {
    match req.method.as_str() {
        "initialize" => Ok(json!({
            "protocolVersion": ACP_PROTOCOL_VERSION,
            "agentInfo": {
                "name": "perturn",
                "title": "Perturn CLI",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {
                    "image": true,
                    "embeddedContext": true,
                },
                "sessionCapabilities": {
                    "list": {},
                },
            },
            "authMethods": [],
        })),
        "authenticate" => Ok(json!({})),
        "session/list" => handle_list_sessions(&req.params, ctx),
        "session/set_mode" => handle_set_mode(&req.params, ctx),
        "session/set_model" => handle_set_model(&req.params, ctx).await,
        other => Err(RpcError::new(
            error_codes::METHOD_NOT_FOUND,
            format!("unknown ACP method '{other}'"),
        )),
    }
}

fn handle_list_sessions(params: &Value, ctx: &DispatchCtx<'_>) -> Result<Value, RpcError> {
    let parsed: ListSessionsParams = parse_params(params)?;
    if let Some(raw_cwd) = parsed.cwd.as_deref() {
        validate_acp_cwd(raw_cwd, ctx.workspace)?;
    }
    let limit = parsed.limit.unwrap_or(50).clamp(1, 200);
    let offset = match parsed.cursor.as_deref() {
        Some(raw) if !raw.trim().is_empty() => raw.trim().parse::<usize>().map_err(|_| {
            RpcError::new(
                error_codes::INVALID_PARAMS,
                format!("invalid pagination cursor '{raw}'"),
            )
        })?,
        _ => 0,
    };
    let fetch_limit = offset.saturating_add(limit).saturating_add(1);
    let workspace_str = ctx.workspace.to_string_lossy().into_owned();
    let all = ctx
        .store
        .list_sessions(Some(&workspace_str), fetch_limit)
        .map_err(|e| RpcError::new(error_codes::INTERNAL_ERROR, e.to_string()))?;

    let page_slice = all.get(offset..).unwrap_or(&[]);
    let has_more = page_slice.len() > limit;
    let sessions: Vec<Value> = page_slice
        .iter()
        .take(limit)
        .map(|s| {
            json!({
                "sessionId": s.id.to_string(),
                "cwd": s.workspace_path,
                "title": s.title,
                "updatedAt": format_timestamp_ms(s.updated_at_ms),
                "_meta": {
                    "model": s.model,
                    "createdAt": format_timestamp_ms(s.created_at_ms),
                },
            })
        })
        .collect();

    let mut out = json!({ "sessions": sessions });
    if has_more && let Some(obj) = out.as_object_mut() {
        obj.insert(
            "nextCursor".to_string(),
            json!(offset.saturating_add(limit).to_string()),
        );
    }
    Ok(out)
}

async fn handle_new_session(
    params: &Value,
    ctx: &DispatchCtx<'_>,
) -> Result<SessionInitReply, RpcError> {
    let parsed: NewSessionParams = parse_params(params)?;
    if let Some(raw_cwd) = parsed.cwd.as_deref() {
        validate_acp_cwd(raw_cwd, ctx.workspace)?;
    }
    if ctx.is_working.load(Ordering::SeqCst) {
        return Err(RpcError::new(
            error_codes::TURN_BUSY,
            "cannot create a new session while a prompt turn is active",
        ));
    }
    let mode = ctx
        .active_mode
        .lock()
        .map_or_else(|_| TurnMode::Agent, |g| g.clone());
    let (tx, rx) = oneshot::channel();
    let _ = ctx.cmd_tx.send(ActorCmd::NewSession { mode, reply: tx });
    rx.await
        .map_err(|_| RpcError::new(error_codes::INTERNAL_ERROR, "ACP session actor closed"))?
}

async fn handle_load_session(
    params: &Value,
    ctx: &DispatchCtx<'_>,
) -> Result<SessionInitReply, RpcError> {
    let parsed: LoadSessionParams = parse_params(params)?;
    if let Some(raw_cwd) = parsed.cwd.as_deref() {
        validate_acp_cwd(raw_cwd, ctx.workspace)?;
    }
    if ctx.is_working.load(Ordering::SeqCst) {
        return Err(RpcError::new(
            error_codes::TURN_BUSY,
            "cannot load a session while a prompt turn is active",
        ));
    }
    let session_id = Uuid::parse_str(parsed.session_id.trim()).map_err(|e| {
        RpcError::new(
            error_codes::INVALID_PARAMS,
            format!("invalid sessionId UUID '{}': {e}", parsed.session_id),
        )
    })?;
    let mode = ctx
        .active_mode
        .lock()
        .map_or_else(|_| TurnMode::Agent, |g| g.clone());
    let (tx, rx) = oneshot::channel();
    let _ = ctx.cmd_tx.send(ActorCmd::LoadSession {
        session_id,
        mode,
        reply: tx,
    });
    rx.await
        .map_err(|_| RpcError::new(error_codes::INTERNAL_ERROR, "ACP session actor closed"))?
}

fn handle_set_mode(params: &Value, ctx: &DispatchCtx<'_>) -> Result<Value, RpcError> {
    let parsed: SetModeParams = parse_params(params)?;
    let active_id =
        validate_active_session_id(parsed.session_id.as_deref(), ctx.active_session_id)?;
    let mode = parse_mode_id(&parsed.mode_id).ok_or_else(|| {
        RpcError::new(
            error_codes::INVALID_PARAMS,
            format!(
                "unsupported modeId '{}' (expected one of: agent, ask, plan)",
                parsed.mode_id
            ),
        )
    })?;
    let canonical_id = mode_id(&mode);
    if let Ok(mut g) = ctx.active_mode.lock() {
        *g = mode;
    }
    let sid = active_id.to_string();
    send_session_update(
        ctx.transport,
        &sid,
        json!({
            "sessionUpdate": "current_mode_update",
            "currentModeId": canonical_id,
        }),
    );
    Ok(json!({}))
}

async fn handle_set_model(params: &Value, ctx: &DispatchCtx<'_>) -> Result<Value, RpcError> {
    let parsed: SetModelParams = parse_params(params)?;
    if ctx.is_working.load(Ordering::SeqCst) {
        return Err(RpcError::new(
            error_codes::TURN_BUSY,
            "cannot change model while a prompt turn is active",
        ));
    }
    let trimmed = parsed.model_id.trim();
    if trimmed.is_empty() {
        return Err(RpcError::new(
            error_codes::INVALID_PARAMS,
            "session/set_model requires a non-empty modelId",
        ));
    }
    let (tx, rx) = oneshot::channel();
    let _ = ctx.cmd_tx.send(ActorCmd::SetModel {
        model: trimmed.to_string(),
        reply: tx,
    });
    let _ = rx
        .await
        .map_err(|_| RpcError::new(error_codes::INTERNAL_ERROR, "ACP session actor closed"))?;
    Ok(json!({}))
}

#[derive(Debug, Default, Deserialize)]
struct ListSessionsParams {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
struct NewSessionParams {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default, rename = "mcpServers")]
    #[allow(dead_code)]
    mcp_servers: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct LoadSessionParams {
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CancelParams {
    #[serde(default, rename = "sessionId")]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PromptParams {
    #[serde(default, rename = "sessionId")]
    session_id: Option<String>,
    #[serde(default)]
    prompt: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct SetModeParams {
    #[serde(default, rename = "sessionId")]
    session_id: Option<String>,
    #[serde(rename = "modeId")]
    mode_id: String,
}

#[derive(Debug, Deserialize)]
struct SetModelParams {
    #[serde(default, rename = "sessionId")]
    #[allow(dead_code)]
    session_id: Option<String>,
    #[serde(rename = "modelId", alias = "model")]
    model_id: String,
}

enum BoundedLine {
    Line(String),
    TooLong,
    Eof,
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let n = (&mut *reader)
        .take(limit)
        .read_until(b'\n', &mut buf)
        .await?;
    if n == 0 {
        return Ok(BoundedLine::Eof);
    }
    let ended_with_newline = buf.last() == Some(&b'\n');
    if buf.len() > max_bytes && !ended_with_newline {
        loop {
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                Pin::new(&mut *reader).consume(pos + 1);
                break;
            }
            let len = chunk.len();
            Pin::new(&mut *reader).consume(len);
        }
        return Ok(BoundedLine::TooLong);
    }
    if ended_with_newline {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    }
    let line = String::from_utf8(buf).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid UTF-8 frame: {e}"),
        )
    })?;
    Ok(BoundedLine::Line(line))
}

fn validate_acp_cwd(raw: &str, workspace: &Path) -> Result<(), RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let requested = Path::new(trimmed);
    let matches = match (requested.canonicalize(), workspace.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => requested == workspace,
    };
    if !matches {
        return Err(RpcError::new(
            error_codes::INVALID_PARAMS,
            format!(
                "requested cwd '{trimmed}' does not match active workspace '{}'",
                workspace.display()
            ),
        ));
    }
    Ok(())
}

fn validate_active_session_id(
    requested: Option<&str>,
    active_session_id: &Arc<Mutex<Uuid>>,
) -> Result<Uuid, RpcError> {
    let active = active_session_id
        .lock()
        .map_or_else(|_| Uuid::nil(), |g| *g);
    if let Some(raw) = requested
        && !raw.trim().is_empty()
    {
        let parsed = Uuid::parse_str(raw.trim()).map_err(|e| {
            RpcError::new(
                error_codes::INVALID_PARAMS,
                format!("invalid sessionId UUID '{raw}': {e}"),
            )
        })?;
        if parsed != active {
            return Err(RpcError::new(
                error_codes::SESSION_NOT_FOUND,
                format!("session '{parsed}' is not the active session"),
            ));
        }
    }
    Ok(active)
}

fn parse_params<T: DeserializeOwned>(params: &Value) -> Result<T, RpcError> {
    let val = if params.is_null() {
        json!({})
    } else {
        params.clone()
    };
    serde_json::from_value(val)
        .map_err(|e| RpcError::new(error_codes::INVALID_PARAMS, format!("invalid params: {e}")))
}

fn set_shared_uuid(slot: &Arc<Mutex<Uuid>>, id: Uuid) {
    if let Ok(mut g) = slot.lock() {
        *g = id;
    }
}

fn cancel_active_turn(active_cancel: &Arc<Mutex<Option<CancellationToken>>>) {
    if let Ok(g) = active_cancel.lock()
        && let Some(c) = g.as_ref()
    {
        c.cancel();
    }
}

#[allow(clippy::needless_pass_by_value)]
fn send_session_update(transport: &AcpTransport, session_id: &str, update: Value) {
    transport.send_notification(
        "session/update",
        json!({
            "sessionId": session_id,
            "update": update,
        }),
    );
}

fn build_session_state_payload(
    session_id: Uuid,
    mode: &TurnMode,
    current_model: &str,
    available_models: &[String],
) -> Value {
    let mut seen = HashSet::new();
    let mut model_entries = Vec::with_capacity(available_models.len() + 1);
    if !current_model.is_empty() && seen.insert(current_model.to_string()) {
        model_entries.push(json!({
            "modelId": current_model,
            "name": current_model,
        }));
    }
    for m in available_models {
        if seen.insert(m.clone()) {
            model_entries.push(json!({
                "modelId": m,
                "name": m,
            }));
        }
    }

    json!({
        "sessionId": session_id.to_string(),
        "modes": {
            "currentModeId": mode_id(mode),
            "availableModes": [
                {
                    "id": "agent",
                    "name": "Agent",
                    "description": "Full coding agent with file editing and command execution",
                },
                {
                    "id": "ask",
                    "name": "Ask",
                    "description": "Read-only exploration and Q&A without modifying files",
                },
                {
                    "id": "plan",
                    "name": "Plan",
                    "description": "Read-only analysis and structured implementation planning",
                },
            ],
        },
        "models": {
            "currentModelId": current_model,
            "availableModels": model_entries,
        },
    })
}

fn parse_mode_id(raw: &str) -> Option<TurnMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "agent" => Some(TurnMode::Agent),
        "ask" => Some(TurnMode::Ask),
        "plan" => Some(TurnMode::Plan),
        _ => None,
    }
}

const fn mode_id(mode: &TurnMode) -> &'static str {
    match mode {
        TurnMode::Agent | TurnMode::Edit { .. } => "agent",
        TurnMode::Ask => "ask",
        TurnMode::Plan => "plan",
    }
}

fn acp_tool_kind(tool_name: &str) -> &'static str {
    match tool_name {
        "read" | "attach_image" | "load_skill" | "lsp" => "read",
        "write" | "edit" | "apply_patch" => "edit",
        "grep" | "glob" | "web_search" => "search",
        "bash" | "batch" | "run_background" | "task_output" | "task_stop" => "execute",
        "web_fetch" => "fetch",
        "todo" | "memory_save" | "memory_forget" | "task" | "tasks" => "think",
        _ => "other",
    }
}

fn builtin_acp_commands() -> Vec<AcpSlashCommand> {
    vec![
        AcpSlashCommand {
            name: "init".to_string(),
            description: "Inspect the workspace and create or update AGENTS.md".to_string(),
            input_hint: None,
        },
        AcpSlashCommand {
            name: "review".to_string(),
            description: "Review git diff for bugs, security issues, and missing tests".to_string(),
            input_hint: Some("[ref]".to_string()),
        },
        AcpSlashCommand {
            name: "compact".to_string(),
            description: "Compact older conversation history to free context".to_string(),
            input_hint: None,
        },
        AcpSlashCommand {
            name: "effort".to_string(),
            description: "Set reasoning effort / thinking budget".to_string(),
            input_hint: Some("off|low|medium|high|max".to_string()),
        },
        AcpSlashCommand {
            name: "sandbox".to_string(),
            description: "Set OS shell command sandbox mode".to_string(),
            input_hint: Some("off|read-only|workspace-write|workspace-offline".to_string()),
        },
        AcpSlashCommand {
            name: "plan".to_string(),
            description: "Toggle read-only Plan mode".to_string(),
            input_hint: None,
        },
        AcpSlashCommand {
            name: "clear".to_string(),
            description: "Start a fresh session".to_string(),
            input_hint: None,
        },
        AcpSlashCommand {
            name: "batch".to_string(),
            description: "Fan out parallel subtasks across isolated git worktrees".to_string(),
            input_hint: Some("<goal>".to_string()),
        },
        AcpSlashCommand {
            name: "worktree".to_string(),
            description: "List, diff, merge, or prune isolated git worktrees".to_string(),
            input_hint: Some("list|diff|merge|prune".to_string()),
        },
    ]
}

fn collect_available_commands(
    session: &AgentSession,
    extra_commands: &[AcpSlashCommand],
) -> Vec<AcpSlashCommand> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    let mut push_unique = |cmd: AcpSlashCommand| {
        let name = cmd.name.trim().trim_start_matches('/').to_string();
        if name.is_empty() {
            return;
        }
        if seen.insert(name.to_ascii_lowercase()) {
            let description = if cmd.description.trim().is_empty() {
                format!("Run /{name}")
            } else {
                cmd.description.trim().to_string()
            };
            let input_hint = cmd
                .input_hint
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty());
            out.push(AcpSlashCommand {
                name,
                description,
                input_hint,
            });
        }
    };

    for cmd in builtin_acp_commands() {
        push_unique(cmd);
    }
    for skill in &session.rules().skills {
        push_unique(AcpSlashCommand {
            name: skill.name.clone(),
            description: skill.description.clone(),
            input_hint: None,
        });
    }
    for extra in extra_commands {
        push_unique(extra.clone());
    }
    out
}

fn available_commands_to_json(commands: &[AcpSlashCommand]) -> Vec<Value> {
    commands
        .iter()
        .map(|cmd| {
            let mut item = json!({
                "name": cmd.name,
                "description": cmd.description,
            });
            if let Some(hint) = cmd.input_hint.as_deref()
                && !hint.trim().is_empty()
                && let Some(obj) = item.as_object_mut()
            {
                obj.insert("input".to_string(), json!({ "hint": hint }));
            }
            item
        })
        .collect()
}

fn emit_available_commands_update(
    transport: &AcpTransport,
    session_id: &str,
    commands: &[AcpSlashCommand],
) {
    send_session_update(
        transport,
        session_id,
        json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": available_commands_to_json(commands),
        }),
    );
}

fn parse_slash_command_invocation(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix('/')?;
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(idx) => (&rest[..idx], rest[idx..].trim()),
        None => (rest, ""),
    };
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some((name, args))
}

fn handle_effort_slash(session: &mut AgentSession, args: &str) -> String {
    let arg = args.split_whitespace().next().unwrap_or("");
    if arg.is_empty() {
        let current = session
            .reasoning_effort()
            .map_or("default", ReasoningEffort::as_str);
        return format!(
            "Current reasoning effort: {current}. Usage: /effort off|low|medium|high|max"
        );
    }
    match arg.parse::<ReasoningEffort>() {
        Ok(effort) => {
            session.set_reasoning_effort(Some(effort));
            format!("Reasoning effort set to {effort}.")
        }
        Err(_) => {
            format!("Invalid reasoning effort '{arg}'. Usage: /effort off|low|medium|high|max")
        }
    }
}

fn handle_sandbox_slash(session: &mut AgentSession, args: &str) -> String {
    let arg = args.split_whitespace().next().unwrap_or("");
    if arg.is_empty() {
        let cur = session.sandbox_mode();
        let backend = detect_sandbox_backend(cur);
        return format!(
            "Current OS sandbox mode: {cur} (backend: {backend}). Usage: /sandbox off|read-only|workspace-write|workspace-offline"
        );
    }
    match arg.parse::<SandboxMode>() {
        Ok(mode) => {
            session.set_sandbox_mode(mode);
            let backend = detect_sandbox_backend(mode);
            format!("OS sandbox mode set to {mode} (backend: {backend}).")
        }
        Err(_) => format!(
            "Invalid sandbox mode '{arg}'. Usage: /sandbox off|read-only|workspace-write|workspace-offline"
        ),
    }
}

async fn handle_worktree_slash(workspace: &Path, args: &str) -> String {
    let parts: Vec<String> = args.split_whitespace().map(ToString::to_string).collect();
    let ws = workspace.to_path_buf();
    tokio::task::spawn_blocking(move || run_worktree_slash_blocking(&ws, &parts))
        .await
        .unwrap_or_else(|e| format!("Worktree command failed: {e}"))
}

fn run_worktree_slash_blocking(workspace: &Path, parts: &[String]) -> String {
    match parts.first().map(String::as_str) {
        None | Some("list" | "ls") => match crate::worktree::list_worktrees(workspace) {
            Ok(entries) if entries.is_empty() => "No git worktrees found.".to_string(),
            Ok(entries) => {
                let mut out = format!("Git worktrees ({}):\n", entries.len());
                for entry in entries {
                    let branch = entry.branch.as_deref().unwrap_or("(detached)");
                    let tag = if entry.is_main {
                        " [main]"
                    } else if entry.is_perturn {
                        " [perturn]"
                    } else {
                        ""
                    };
                    let _ = writeln!(
                        out,
                        "- `{branch}`{tag} ({} dirty) — {}",
                        entry.dirty_files,
                        entry.path.display()
                    );
                }
                out.trim_end().to_string()
            }
            Err(err) => format!("Failed to list worktrees: {err}"),
        },
        Some("prune") => {
            let include_dirty = parts
                .iter()
                .skip(1)
                .any(|a| a == "--all" || a == "--force");
            match crate::worktree::prune_perturn_worktrees(workspace, include_dirty) {
                Ok(removed) if removed.is_empty() => {
                    "No eligible perturn/wt-* worktrees to prune.".to_string()
                }
                Ok(removed) => format!(
                    "Pruned {} worktree(s): {}",
                    removed.len(),
                    removed.join(", ")
                ),
                Err(err) => format!("Failed to prune worktrees: {err}"),
            }
        }
        Some("diff") => {
            let Some(target) = parts.get(1) else {
                return "Usage: /worktree diff <branch-or-name>".to_string();
            };
            match crate::worktree::resolve_worktree_target(workspace, target)
                .and_then(|wt| crate::worktree::diff_worktree_full(&wt))
            {
                Ok(diff) if diff.trim().is_empty() => {
                    format!("No changes in worktree '{target}'.")
                }
                Ok(diff) => diff,
                Err(err) => format!("Worktree diff failed: {err}"),
            }
        }
        Some("merge") => {
            let Some(target) = parts.get(1) else {
                return "Usage: /worktree merge <branch-or-name> [--remove]".to_string();
            };
            let remove = parts.iter().skip(2).any(|a| a == "--remove" || a == "-r");
            match crate::worktree::resolve_worktree_target(workspace, target) {
                Ok(wt) => match crate::worktree::merge_worktree_into_main(&wt) {
                    Ok(mut msg) => {
                        if remove {
                            match crate::worktree::remove_worktree(&wt) {
                                Ok(()) => msg.push_str(" Removed temporary worktree."),
                                Err(err) => {
                                    let _ = write!(msg, " (cleanup warning: {err})");
                                }
                            }
                        }
                        msg
                    }
                    Err(err) => format!("Worktree merge failed: {err}"),
                },
                Err(err) => format!("Worktree merge failed: {err}"),
            }
        }
        Some("remove" | "rm" | "delete") => {
            let Some(target) = parts.get(1) else {
                return "Usage: /worktree remove <branch-or-name>".to_string();
            };
            match crate::worktree::resolve_worktree_target(workspace, target)
                .and_then(|wt| crate::worktree::remove_worktree(&wt).map(|()| wt.branch))
            {
                Ok(branch) => format!("Removed worktree '{branch}'."),
                Err(err) => format!("Worktree remove failed: {err}"),
            }
        }
        _ => "Usage: /worktree [list | diff <name> | merge <name> [--remove] | remove <name> | prune [--all]]".to_string(),
    }
}

fn build_diff_content_blocks(file_diff: &FileDiff) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(2);
    if !file_diff.truncated
        && let Some((old_text, new_text)) = reconstruct_diff_texts(&file_diff.unified_diff)
    {
        blocks.push(json!({
            "type": "diff",
            "path": file_diff.path,
            "oldText": old_text,
            "newText": new_text,
        }));
    }
    blocks.push(json!({
        "type": "content",
        "content": { "type": "text", "text": file_diff.unified_diff }
    }));
    blocks
}

fn reconstruct_diff_texts(unified_diff: &str) -> Option<(Option<String>, String)> {
    let mut hunk_count = 0usize;
    let mut in_hunk = false;
    let mut old_lines: Vec<&str> = Vec::new();
    let mut new_lines: Vec<&str> = Vec::new();

    for line in unified_diff.lines() {
        if line.starts_with("@@ ") {
            hunk_count += 1;
            if hunk_count > 1 {
                return None;
            }
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if let Some(rest) = line.strip_prefix(' ') {
            old_lines.push(rest);
            new_lines.push(rest);
        } else if let Some(rest) = line.strip_prefix('-') {
            old_lines.push(rest);
        } else if let Some(rest) = line.strip_prefix('+') {
            new_lines.push(rest);
        }
    }

    if hunk_count != 1 || (old_lines.is_empty() && new_lines.is_empty()) {
        return None;
    }
    let old_text = if old_lines.is_empty() {
        None
    } else {
        Some(old_lines.join("\n"))
    };
    Some((old_text, new_lines.join("\n")))
}

fn extract_todo_plan_entries_from_store(
    store: &SqliteSessionStore,
    session_id: Uuid,
    tool_use_id: &str,
) -> Option<Vec<Value>> {
    let entries = store.list_entries(session_id, None, None).ok()?;
    for entry in entries.iter().rev() {
        for block in &entry.message.content {
            if let ContentBlock::ToolUse { id, name, input } = block
                && id == tool_use_id
                && name == "todo"
                && input.get("action").and_then(Value::as_str) == Some("write")
            {
                return input.get("items").and_then(parse_plan_entries_from_value);
            }
        }
    }
    None
}

fn parse_plan_entries_from_str(raw: &str) -> Option<Vec<Value>> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    parse_plan_entries_from_value(&val)
}

fn parse_plan_entries_from_value(val: &Value) -> Option<Vec<Value>> {
    let arr = val
        .as_array()
        .or_else(|| val.get("items").and_then(Value::as_array))?;
    let mut entries = Vec::with_capacity(arr.len());
    for item in arr {
        let content = item.get("content").and_then(Value::as_str)?.trim();
        if content.is_empty() {
            continue;
        }
        let raw_status = item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending");
        let status = match raw_status.trim().to_ascii_lowercase().as_str() {
            "done" | "completed" => "completed",
            "in_progress" | "in-progress" | "running" => "in_progress",
            _ => "pending",
        };
        let priority = item
            .get("priority")
            .and_then(Value::as_str)
            .filter(|p| matches!(*p, "low" | "medium" | "high"))
            .unwrap_or("medium");
        entries.push(json!({
            "content": content,
            "priority": priority,
            "status": status,
        }));
    }
    Some(entries)
}

fn format_timestamp_ms(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms).map_or_else(|| ms.to_string(), |dt| dt.to_rfc3339())
}

fn parse_acp_prompt_blocks(items: &[Value]) -> Vec<ContentBlock> {
    let mut blocks = Vec::with_capacity(items.len());
    for item in items {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "image" => {
                if let Some(data) = item.get("data").and_then(Value::as_str)
                    && !data.is_empty()
                {
                    let media_type = item
                        .get("mimeType")
                        .or_else(|| item.get("media_type"))
                        .and_then(Value::as_str)
                        .unwrap_or("image/png")
                        .to_string();
                    blocks.push(ContentBlock::Image {
                        media_type,
                        data_base64: data.to_string(),
                    });
                }
            }
            "resource" => {
                if let Some(res) = item.get("resource").and_then(Value::as_object) {
                    let uri = res.get("uri").and_then(Value::as_str).unwrap_or("");
                    let mime = res.get("mimeType").and_then(Value::as_str).unwrap_or("");
                    if let Some(text) = res.get("text").and_then(Value::as_str) {
                        let rendered = if uri.is_empty() {
                            text.to_string()
                        } else {
                            format!("[Embedded resource: {uri}]\n{text}")
                        };
                        blocks.push(ContentBlock::Text { text: rendered });
                    } else if let Some(blob) = res.get("blob").and_then(Value::as_str)
                        && mime.starts_with("image/")
                        && !blob.is_empty()
                    {
                        blocks.push(ContentBlock::Image {
                            media_type: mime.to_string(),
                            data_base64: blob.to_string(),
                        });
                    } else if !uri.is_empty() {
                        blocks.push(ContentBlock::Text {
                            text: format!("[Embedded resource: {uri}]"),
                        });
                    }
                }
            }
            "resource_link" => {
                if let Some(uri) = item.get("uri").and_then(Value::as_str)
                    && !uri.is_empty()
                {
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty());
                    let desc = item
                        .get("description")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty());
                    let label = name.map_or_else(|| uri.to_string(), |n| format!("{n} ({uri})"));
                    let text = match desc {
                        Some(d) => format!("[Resource link: {label} - {d}]"),
                        None => format!("[Resource link: {label}]"),
                    };
                    blocks.push(ContentBlock::Text { text });
                }
            }
            _ => {
                if let Some(text) = item.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    blocks.push(ContentBlock::Text {
                        text: text.to_string(),
                    });
                }
            }
        }
    }
    blocks
}

fn parse_permission_decision(val: &Value) -> ApprovalDecision {
    if let Some(outcome_obj) = val.get("outcome").and_then(Value::as_object) {
        let kind = outcome_obj
            .get("outcome")
            .and_then(Value::as_str)
            .unwrap_or("");
        if kind == "cancelled" {
            return ApprovalDecision::Deny;
        }
        if let Some(option_id) = outcome_obj.get("optionId").and_then(Value::as_str) {
            return map_option_id_to_decision(option_id);
        }
    }
    if let Some(option_id) = val.get("optionId").and_then(Value::as_str) {
        return map_option_id_to_decision(option_id);
    }
    if let Some(outcome_str) = val.get("outcome").and_then(Value::as_str) {
        return map_option_id_to_decision(outcome_str);
    }
    ApprovalDecision::Deny
}

fn map_option_id_to_decision(option_id: &str) -> ApprovalDecision {
    match option_id {
        "allow_once" => ApprovalDecision::AllowOnce,
        "allow_always" => ApprovalDecision::AllowSession,
        _ => ApprovalDecision::Deny,
    }
}

fn replay_session_history(transport: &AcpTransport, session_id: Uuid, messages: &[Message]) {
    let sid = session_id.to_string();
    for msg in messages {
        match msg.role {
            Role::User => {
                for block in &msg.content {
                    replay_user_block(transport, &sid, block);
                }
            }
            Role::Assistant => {
                for block in &msg.content {
                    replay_assistant_block(transport, &sid, block);
                }
            }
            Role::Tool => {
                for block in &msg.content {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } = block
                    {
                        send_session_update(
                            transport,
                            &sid,
                            json!({
                                "sessionUpdate": "tool_call_update",
                                "toolCallId": tool_use_id,
                                "status": if *is_error { "failed" } else { "completed" },
                                "content": tool_result_content_to_acp(content),
                            }),
                        );
                    }
                }
            }
            Role::System => {}
        }
    }
}

fn replay_user_block(transport: &AcpTransport, sid: &str, block: &ContentBlock) {
    match block {
        ContentBlock::Text { text } if !text.is_empty() => {
            send_session_update(
                transport,
                sid,
                json!({
                    "sessionUpdate": "user_message_chunk",
                    "content": { "type": "text", "text": text },
                }),
            );
        }
        ContentBlock::Image {
            media_type,
            data_base64,
        } => {
            send_session_update(
                transport,
                sid,
                json!({
                    "sessionUpdate": "user_message_chunk",
                    "content": {
                        "type": "image",
                        "mimeType": media_type,
                        "data": data_base64,
                    },
                }),
            );
        }
        _ => {}
    }
}

fn replay_assistant_block(transport: &AcpTransport, sid: &str, block: &ContentBlock) {
    match block {
        ContentBlock::Thinking { text, .. } if !text.is_empty() => {
            send_session_update(
                transport,
                sid,
                json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": text },
                }),
            );
        }
        ContentBlock::Text { text } if !text.is_empty() => {
            send_session_update(
                transport,
                sid,
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": text },
                }),
            );
        }
        ContentBlock::ToolUse { id, name, input } => {
            send_session_update(
                transport,
                sid,
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": id,
                    "title": summarize_tool_call(name, input),
                    "kind": acp_tool_kind(name),
                    "status": "in_progress",
                    "rawInput": input,
                }),
            );
        }
        _ => {}
    }
}

fn tool_result_content_to_acp(items: &[ToolResultContent]) -> Vec<Value> {
    items
        .iter()
        .map(|item| match item {
            ToolResultContent::Text { text } => json!({
                "type": "content",
                "content": { "type": "text", "text": text }
            }),
            ToolResultContent::Image {
                media_type,
                data_base64,
            } => json!({
                "type": "content",
                "content": {
                    "type": "image",
                    "mimeType": media_type,
                    "data": data_base64
                }
            }),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_auth::ApprovalPolicy;
    use perturn_llm::{LlmError, LlmProvider, LlmRequest, StreamEvent};
    use perturn_protocol::{TokenUsage, WireProtocol};
    use perturn_session::SqliteSessionStore;
    use perturn_tools::ToolRegistry;
    use std::sync::atomic::AtomicUsize;
    use tempfile::tempdir;

    /// Scripted mock LLM provider for deterministic ACP integration tests.
    struct MockAcpLlm {
        step: AtomicUsize,
        mode: MockLlmMode,
        observed_messages: Mutex<Vec<Message>>,
        observed_effort: Mutex<Option<ReasoningEffort>>,
        observed_calls: AtomicUsize,
    }

    enum MockLlmMode {
        /// Step 0: thinking + mutating `write` tool call; Step 1: streamed final answer.
        WriteThenReply,
        /// Step 0: `todo` write tool call; Step 1: final answer.
        TodoTool,
        /// Always replies with a short text message.
        SimpleReply(&'static str),
    }

    impl MockAcpLlm {
        fn write_then_reply() -> Self {
            Self {
                step: AtomicUsize::new(0),
                mode: MockLlmMode::WriteThenReply,
                observed_messages: Mutex::new(Vec::new()),
                observed_effort: Mutex::new(None),
                observed_calls: AtomicUsize::new(0),
            }
        }

        fn todo_then_reply() -> Self {
            Self {
                step: AtomicUsize::new(0),
                mode: MockLlmMode::TodoTool,
                observed_messages: Mutex::new(Vec::new()),
                observed_effort: Mutex::new(None),
                observed_calls: AtomicUsize::new(0),
            }
        }

        fn simple(reply: &'static str) -> Self {
            Self {
                step: AtomicUsize::new(0),
                mode: MockLlmMode::SimpleReply(reply),
                observed_messages: Mutex::new(Vec::new()),
                observed_effort: Mutex::new(None),
                observed_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl LlmProvider for MockAcpLlm {
        async fn stream(
            &self,
            req: &LlmRequest,
        ) -> Result<mpsc::Receiver<Result<StreamEvent, LlmError>>, LlmError> {
            self.observed_calls.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut guard) = self.observed_messages.lock() {
                guard.clone_from(&req.messages);
            }
            if let Ok(mut guard) = self.observed_effort.lock() {
                *guard = req.reasoning_effort;
            }
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel(16);

            match self.mode {
                MockLlmMode::WriteThenReply => {
                    if n == 0 {
                        let _ = tx
                            .send(Ok(StreamEvent::ThinkingDelta(
                                "Preparing to write hello.txt".to_string(),
                            )))
                            .await;
                        let _ = tx
                            .send(Ok(StreamEvent::ToolCallStart {
                                id: "tc_write_1".to_string(),
                                name: "write".to_string(),
                            }))
                            .await;
                        let _ = tx
                            .send(Ok(StreamEvent::ToolCallArgsDelta {
                                id: "tc_write_1".to_string(),
                                delta: r#"{"path":"hello.txt","content":"hello from acp\n"}"#
                                    .to_string(),
                            }))
                            .await;
                        let _ = tx
                            .send(Ok(StreamEvent::Done {
                                stop_reason: "tool_calls".to_string(),
                            }))
                            .await;
                    } else {
                        let _ = tx
                            .send(Ok(StreamEvent::TextDelta("Wrote ".to_string())))
                            .await;
                        let _ = tx
                            .send(Ok(StreamEvent::TextDelta("hello.txt.".to_string())))
                            .await;
                        let _ = tx
                            .send(Ok(StreamEvent::Usage(TokenUsage {
                                input_tokens: 32,
                                output_tokens: 8,
                                ..TokenUsage::default()
                            })))
                            .await;
                        let _ = tx
                            .send(Ok(StreamEvent::Done {
                                stop_reason: "stop".to_string(),
                            }))
                            .await;
                    }
                }
                MockLlmMode::TodoTool => {
                    if n == 0 {
                        let _ = tx
                            .send(Ok(StreamEvent::ToolCallStart {
                                id: "tc_todo_1".to_string(),
                                name: "todo".to_string(),
                            }))
                            .await;
                        let _ = tx
                            .send(Ok(StreamEvent::ToolCallArgsDelta {
                                id: "tc_todo_1".to_string(),
                                delta: r#"{"action":"write","items":[{"id":"1","content":"Audit module","status":"done"},{"id":"2","content":"Write tests","status":"in_progress"},{"id":"3","content":"Run clippy","status":"pending"}]}"#
                                    .to_string(),
                            }))
                            .await;
                        let _ = tx
                            .send(Ok(StreamEvent::Done {
                                stop_reason: "tool_calls".to_string(),
                            }))
                            .await;
                    } else {
                        let _ = tx
                            .send(Ok(StreamEvent::TextDelta("Plan updated.".to_string())))
                            .await;
                        let _ = tx
                            .send(Ok(StreamEvent::Done {
                                stop_reason: "stop".to_string(),
                            }))
                            .await;
                    }
                }
                MockLlmMode::SimpleReply(text) => {
                    let _ = tx.send(Ok(StreamEvent::TextDelta(text.to_string()))).await;
                    let _ = tx
                        .send(Ok(StreamEvent::Done {
                            stop_reason: "stop".to_string(),
                        }))
                        .await;
                }
            }
            Ok(rx)
        }

        async fn list_models(&self) -> Vec<String> {
            vec![
                "anthropic/claude-sonnet-4".to_string(),
                "openai/gpt-5".to_string(),
            ]
        }
    }

    fn open_test_session(
        workspace: &std::path::Path,
        llm: Arc<dyn LlmProvider>,
        approval_policy: ApprovalPolicy,
        store: Arc<SqliteSessionStore>,
    ) -> AgentSession {
        AgentSession::open(
            crate::SessionOptions {
                workspace: workspace.to_path_buf(),
                home_dir: None,
                provider: "perturn".to_string(),
                wire: WireProtocol::OpenAiChat,
                model: "auto".to_string(),
                approval_policy,
                max_steps_per_turn: 8,
                headless: false,
                system_prompt_extra: None,
                ui_handler: None,
                session_id: None,
                enable_subagents: false,
                auto_compact_threshold_pct: 85,
                subagent_meta: None,
            },
            llm,
            Arc::new(ToolRegistry::with_builtins()),
            store,
        )
        .expect("open session")
    }

    async fn send_frame(w: &mut tokio::io::DuplexStream, val: &Value) {
        let mut s = val.to_string();
        s.push('\n');
        w.write_all(s.as_bytes()).await.expect("write");
        w.flush().await.expect("flush");
    }

    async fn read_frame(lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>) -> Value {
        let line = lines
            .next_line()
            .await
            .expect("io")
            .expect("unexpected EOF");
        serde_json::from_str(&line).expect("valid json frame")
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn acp_initialize_authenticate_new_set_mode_and_set_model() {
        let dir = tempdir().expect("workspace");
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));
        let llm: Arc<dyn LlmProvider> = Arc::new(MockAcpLlm::simple("ok"));
        let session = open_test_session(dir.path(), llm, ApprovalPolicy::AutoRead, store);

        let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
        let (server_w, client_r) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(run_acp_streams(session, server_r, server_w));
        let mut client_lines = BufReader::new(client_r).lines();

        // 1. initialize
        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": 1 }
            }),
        )
        .await;
        let init_resp = read_frame(&mut client_lines).await;
        assert_eq!(init_resp["id"], 1);
        assert_eq!(init_resp["result"]["protocolVersion"], ACP_PROTOCOL_VERSION);
        assert_eq!(init_resp["result"]["agentInfo"]["name"], "perturn");
        assert_eq!(init_resp["result"]["agentInfo"]["title"], "Perturn CLI");
        assert_eq!(
            init_resp["result"]["agentInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(
            init_resp["result"]["agentCapabilities"]["loadSession"],
            true
        );
        assert_eq!(
            init_resp["result"]["agentCapabilities"]["promptCapabilities"]["image"],
            true
        );
        assert_eq!(
            init_resp["result"]["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            true
        );

        // 2. authenticate
        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "authenticate", "params": {}}),
        )
        .await;
        let auth_resp = read_frame(&mut client_lines).await;
        assert_eq!(auth_resp["id"], 2);
        assert_eq!(auth_resp["result"], json!({}));

        // 3. session/new
        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/new",
                "params": { "cwd": dir.path().to_string_lossy(), "mcpServers": [] }
            }),
        )
        .await;
        let new_resp = read_frame(&mut client_lines).await;
        assert_eq!(new_resp["id"], 3);
        let sid = new_resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId string");
        assert!(Uuid::parse_str(sid).is_ok());
        assert_eq!(new_resp["result"]["modes"]["currentModeId"], "agent");
        let mode_ids: Vec<&str> = new_resp["result"]["modes"]["availableModes"]
            .as_array()
            .expect("availableModes")
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(mode_ids, vec!["agent", "ask", "plan"]);
        assert_eq!(new_resp["result"]["models"]["currentModelId"], "auto");
        let available_models: Vec<&str> = new_resp["result"]["models"]["availableModels"]
            .as_array()
            .expect("availableModels")
            .iter()
            .filter_map(|m| m.get("modelId").and_then(Value::as_str))
            .collect();
        assert!(available_models.contains(&"auto"));
        assert!(available_models.contains(&"anthropic/claude-sonnet-4"));
        assert!(available_models.contains(&"openai/gpt-5"));

        // available_commands_update is emitted immediately after session/new succeeds.
        let cmds_note = read_frame(&mut client_lines).await;
        assert_eq!(cmds_note["method"], "session/update");
        assert_eq!(cmds_note["params"]["sessionId"], sid);
        assert_eq!(
            cmds_note["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );
        assert!(
            cmds_note["params"]["update"]["availableCommands"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        );

        // 4. session/set_mode emits current_mode_update then {}
        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "session/set_mode",
                "params": { "sessionId": sid, "modeId": "plan" }
            }),
        )
        .await;
        let mode_note = read_frame(&mut client_lines).await;
        assert_eq!(mode_note["method"], "session/update");
        assert_eq!(mode_note["params"]["sessionId"], sid);
        assert_eq!(
            mode_note["params"]["update"]["sessionUpdate"],
            "current_mode_update"
        );
        assert_eq!(mode_note["params"]["update"]["currentModeId"], "plan");
        let mode_resp = read_frame(&mut client_lines).await;
        assert_eq!(mode_resp["id"], 4);
        assert_eq!(mode_resp["result"], json!({}));

        // Invalid mode returns INVALID_PARAMS
        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "session/set_mode",
                "params": { "sessionId": sid, "modeId": "turbo" }
            }),
        )
        .await;
        let bad_mode = read_frame(&mut client_lines).await;
        assert_eq!(bad_mode["id"], 5);
        assert_eq!(bad_mode["error"]["code"], error_codes::INVALID_PARAMS);

        // 5. session/set_model updates active model
        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "session/set_model",
                "params": { "sessionId": sid, "modelId": "anthropic/claude-opus-4" }
            }),
        )
        .await;
        let set_model_resp = read_frame(&mut client_lines).await;
        assert_eq!(set_model_resp["id"], 6);
        assert_eq!(set_model_resp["result"], json!({}));

        // Verify updated model and mode are reflected in a subsequent session/new
        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 7, "method": "session/new", "params": {}}),
        )
        .await;
        let refreshed = read_frame(&mut client_lines).await;
        assert_eq!(refreshed["result"]["modes"]["currentModeId"], "plan");
        assert_eq!(
            refreshed["result"]["models"]["currentModelId"],
            "anthropic/claude-opus-4"
        );
        let refreshed_cmds = read_frame(&mut client_lines).await;
        assert_eq!(
            refreshed_cmds["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );

        // 6. shutdown
        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 8, "method": "shutdown", "params": {}}),
        )
        .await;
        let shut = read_frame(&mut client_lines).await;
        assert_eq!(shut["id"], 8);
        server_task.await.expect("join").expect("acp ok");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn acp_prompt_streaming_tool_calls_and_permission_roundtrip() {
        let dir = tempdir().expect("workspace");
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));
        let mock_llm = Arc::new(MockAcpLlm::write_then_reply());
        let llm: Arc<dyn LlmProvider> = Arc::clone(&mock_llm) as Arc<dyn LlmProvider>;
        let session = open_test_session(dir.path(), llm, ApprovalPolicy::AutoRead, store);

        let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
        let (server_w, client_r) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(run_acp_streams(session, server_r, server_w));
        let mut client_lines = BufReader::new(client_r).lines();

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {}}),
        )
        .await;
        let new_resp = read_frame(&mut client_lines).await;
        let sid = new_resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();
        let cmds_note = read_frame(&mut client_lines).await;
        assert_eq!(
            cmds_note["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );

        // Send multimodal ACP prompt (text + image + embedded resource + resource_link)
        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": {
                    "sessionId": sid,
                    "prompt": [
                        { "type": "text", "text": "Write hello.txt" },
                        { "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" },
                        {
                            "type": "resource",
                            "resource": {
                                "uri": "file:///repo/notes.md",
                                "mimeType": "text/markdown",
                                "text": "Remember to greet ACP"
                            }
                        },
                        {
                            "type": "resource_link",
                            "uri": "file:///repo/README.md",
                            "name": "README.md"
                        }
                    ]
                }
            }),
        )
        .await;

        let mut saw_thought = false;
        let mut saw_permission = false;
        let mut saw_tool_call = false;
        let mut saw_tool_update = false;
        let mut streamed_text = String::new();

        let stop_reason = loop {
            let msg = read_frame(&mut client_lines).await;
            if msg.get("id") == Some(&json!(2)) && msg.get("result").is_some() {
                break msg["result"]["stopReason"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
            }
            match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                "session/request_permission" => {
                    saw_permission = true;
                    let req_id = msg["id"].clone();
                    let option_ids: Vec<&str> = msg["params"]["options"]
                        .as_array()
                        .expect("options")
                        .iter()
                        .filter_map(|o| o.get("optionId").and_then(Value::as_str))
                        .collect();
                    assert_eq!(
                        option_ids,
                        vec!["allow_once", "allow_always", "reject_once"]
                    );
                    send_frame(
                        &mut client_w,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "outcome": {
                                    "outcome": "selected",
                                    "optionId": "allow_once"
                                }
                            }
                        }),
                    )
                    .await;
                }
                "session/update" => {
                    let upd = &msg["params"]["update"];
                    match upd["sessionUpdate"].as_str().unwrap_or("") {
                        "agent_thought_chunk" => {
                            saw_thought = true;
                            assert_eq!(upd["content"]["type"], "text");
                        }
                        "agent_message_chunk" => {
                            if let Some(t) = upd["content"]["text"].as_str() {
                                streamed_text.push_str(t);
                            }
                        }
                        "tool_call" => {
                            saw_tool_call = true;
                            assert_eq!(upd["toolCallId"], "tc_write_1");
                            assert_eq!(upd["kind"], "edit");
                            assert_eq!(upd["status"], "in_progress");
                        }
                        "tool_call_update" => {
                            saw_tool_update = true;
                            assert_eq!(upd["toolCallId"], "tc_write_1");
                            assert_eq!(upd["status"], "completed");
                            let content_arr = upd["content"].as_array().expect("content array");
                            assert!(
                                content_arr.iter().any(|b| b["type"] == "diff"
                                    && b["path"] == "hello.txt"
                                    && b["newText"] == "hello from acp"),
                                "expected structured diff block in {content_arr:?}"
                            );
                            assert!(
                                content_arr.iter().any(|b| b["type"] == "content"),
                                "expected unified diff text content block"
                            );
                            assert_eq!(upd["locations"][0]["path"], "hello.txt");
                            assert_eq!(upd["rawOutput"]["addedLines"], 1);
                            assert_eq!(upd["rawOutput"]["removedLines"], 0);
                            assert!(upd["rawOutput"]["durationMs"].is_u64());
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        };

        assert!(saw_thought, "expected agent_thought_chunk");
        assert!(saw_permission, "expected session/request_permission");
        assert!(saw_tool_call, "expected tool_call");
        assert!(saw_tool_update, "expected tool_call_update");
        assert_eq!(streamed_text, "Wrote hello.txt.");
        assert_eq!(stop_reason, "end_turn");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("hello.txt")).expect("written file"),
            "hello from acp\n"
        );

        // Verify multimodal prompt blocks reached the LLM.
        let observed = mock_llm.observed_messages.lock().expect("lock").clone();
        let first_user = observed
            .iter()
            .find(|m| m.role == Role::User)
            .expect("user message");
        assert_eq!(first_user.content.len(), 4);
        assert!(matches!(
            &first_user.content[1],
            ContentBlock::Image { media_type, .. } if media_type == "image/png"
        ));

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 9, "method": "shutdown", "params": {}}),
        )
        .await;
        let _ = read_frame(&mut client_lines).await;
        server_task.await.expect("join").expect("acp ok");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn acp_session_load_replays_existing_messages() {
        let dir = tempdir().expect("workspace");
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));
        let llm: Arc<dyn LlmProvider> = Arc::new(MockAcpLlm::simple("Hello from session A."));
        let session = open_test_session(dir.path(), llm, ApprovalPolicy::FullAuto, store);

        let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
        let (server_w, client_r) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(run_acp_streams(session, server_r, server_w));
        let mut client_lines = BufReader::new(client_r).lines();

        // Create Session A and run one prompt
        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {}}),
        )
        .await;
        let session_a = read_frame(&mut client_lines).await["result"]["sessionId"]
            .as_str()
            .expect("session_a")
            .to_string();
        let _ = read_frame(&mut client_lines).await; // available_commands_update

        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_a,
                    "prompt": [{ "type": "text", "text": "Hi session A" }]
                }
            }),
        )
        .await;
        loop {
            let msg = read_frame(&mut client_lines).await;
            if msg.get("id") == Some(&json!(2)) {
                assert_eq!(msg["result"]["stopReason"], "end_turn");
                break;
            }
        }

        // Switch away to a fresh Session B
        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "session/new", "params": {}}),
        )
        .await;
        let session_b = read_frame(&mut client_lines).await["result"]["sessionId"]
            .as_str()
            .expect("session_b")
            .to_string();
        let _ = read_frame(&mut client_lines).await; // available_commands_update
        assert_ne!(session_a, session_b);

        // Load Session A back and verify replay updates arrive BEFORE the session/load response
        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "session/load",
                "params": { "sessionId": session_a }
            }),
        )
        .await;

        let mut replayed_user = Vec::new();
        let mut replayed_agent = Vec::new();
        loop {
            let msg = read_frame(&mut client_lines).await;
            if msg.get("id") == Some(&json!(4)) {
                assert_eq!(msg["result"]["sessionId"], session_a);
                assert!(msg["result"]["modes"]["availableModes"].is_array());
                assert!(msg["result"]["models"]["availableModels"].is_array());
                break;
            }
            if msg.get("method").and_then(Value::as_str) == Some("session/update") {
                let upd = &msg["params"]["update"];
                match upd["sessionUpdate"].as_str().unwrap_or("") {
                    "user_message_chunk" => {
                        if let Some(t) = upd["content"]["text"].as_str() {
                            replayed_user.push(t.to_string());
                        }
                    }
                    "agent_message_chunk" => {
                        if let Some(t) = upd["content"]["text"].as_str() {
                            replayed_agent.push(t.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(replayed_user, vec!["Hi session A"]);
        assert_eq!(replayed_agent, vec!["Hello from session A."]);

        // available_commands_update arrives immediately after session/load succeeds.
        let load_cmds = read_frame(&mut client_lines).await;
        assert_eq!(load_cmds["method"], "session/update");
        assert_eq!(load_cmds["params"]["sessionId"], session_a);
        assert_eq!(
            load_cmds["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );

        // Loading an unknown UUID returns SESSION_NOT_FOUND
        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "session/load",
                "params": { "sessionId": Uuid::new_v4().to_string() }
            }),
        )
        .await;
        let missing = read_frame(&mut client_lines).await;
        assert_eq!(missing["error"]["code"], error_codes::SESSION_NOT_FOUND);

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 6, "method": "shutdown", "params": {}}),
        )
        .await;
        let _ = read_frame(&mut client_lines).await;
        server_task.await.expect("join").expect("acp ok");
    }

    #[tokio::test]
    async fn acp_session_cancel_aborts_pending_permission_without_deadlock() {
        let dir = tempdir().expect("workspace");
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));
        let llm: Arc<dyn LlmProvider> = Arc::new(MockAcpLlm::write_then_reply());
        let session = open_test_session(dir.path(), llm, ApprovalPolicy::AutoRead, store);

        let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
        let (server_w, client_r) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(run_acp_streams(session, server_r, server_w));
        let mut client_lines = BufReader::new(client_r).lines();

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {}}),
        )
        .await;
        let sid = read_frame(&mut client_lines).await["result"]["sessionId"]
            .as_str()
            .expect("sid")
            .to_string();
        let _ = read_frame(&mut client_lines).await; // available_commands_update

        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": {
                    "sessionId": sid,
                    "prompt": [{ "type": "text", "text": "Write hello.txt" }]
                }
            }),
        )
        .await;

        let mut sent_cancel = false;
        let stop_reason = loop {
            let msg = read_frame(&mut client_lines).await;
            if msg.get("method").and_then(Value::as_str) == Some("session/request_permission")
                && !sent_cancel
            {
                sent_cancel = true;
                send_frame(
                    &mut client_w,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/cancel",
                        "params": { "sessionId": sid }
                    }),
                )
                .await;
            }
            if msg.get("id") == Some(&json!(2)) && msg.get("result").is_some() {
                break msg["result"]["stopReason"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
            }
        };

        assert!(sent_cancel);
        assert_eq!(stop_reason, "cancelled");
        assert!(!dir.path().join("hello.txt").exists());

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {}}),
        )
        .await;
        let _ = read_frame(&mut client_lines).await;
        server_task.await.expect("join").expect("acp ok");
    }

    #[test]
    fn acp_tool_kind_maps_batch_to_execute() {
        assert_eq!(acp_tool_kind("batch"), "execute");
        assert_eq!(acp_tool_kind("bash"), "execute");
        assert_eq!(acp_tool_kind("write"), "edit");
        assert_eq!(acp_tool_kind("todo"), "think");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn acp_available_commands_includes_builtins_skills_and_custom_commands() {
        let dir = tempdir().expect("workspace");
        let skill_dir = dir
            .path()
            .join(".perturn")
            .join("skills")
            .join("rust-audit");
        std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: rust-audit\ndescription: Audit Rust crates for unsafe and lints\n---\nCheck unsafe_code and clippy.\n",
        )
        .expect("write skill");

        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));
        let llm: Arc<dyn LlmProvider> = Arc::new(MockAcpLlm::simple("ok"));
        let session = open_test_session(dir.path(), llm, ApprovalPolicy::FullAuto, store);

        let custom = vec![
            AcpSlashCommand {
                name: "/deploy".to_string(),
                description: "Deploy project artifact".to_string(),
                input_hint: Some("<env>".to_string()),
            },
            // Duplicate of built-in `review` (different case) must be deduplicated.
            AcpSlashCommand {
                name: "Review".to_string(),
                description: "Duplicate review".to_string(),
                input_hint: None,
            },
        ];

        let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
        let (server_w, client_r) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(
            AcpServer::new(session)
                .with_commands(custom)
                .run_streams(server_r, server_w),
        );
        let mut client_lines = BufReader::new(client_r).lines();

        // session/new emits available_commands_update right after the response.
        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {}}),
        )
        .await;
        let new_resp = read_frame(&mut client_lines).await;
        let sid = new_resp["result"]["sessionId"]
            .as_str()
            .expect("sid")
            .to_string();

        let cmds_note = read_frame(&mut client_lines).await;
        assert_eq!(cmds_note["method"], "session/update");
        assert_eq!(cmds_note["params"]["sessionId"], sid);
        assert_eq!(
            cmds_note["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );
        let cmds = cmds_note["params"]["update"]["availableCommands"]
            .as_array()
            .expect("availableCommands array");

        let names: Vec<&str> = cmds
            .iter()
            .filter_map(|c| c.get("name").and_then(Value::as_str))
            .collect();
        for expected in [
            "init",
            "review",
            "compact",
            "effort",
            "sandbox",
            "plan",
            "clear",
            "batch",
            "worktree",
            "rust-audit",
            "deploy",
        ] {
            assert!(
                names.contains(&expected),
                "expected command '{expected}' in {names:?}"
            );
        }
        assert_eq!(
            names
                .iter()
                .filter(|n| n.eq_ignore_ascii_case("review"))
                .count(),
            1,
            "duplicate command names should be deduplicated"
        );

        let deploy_cmd = cmds
            .iter()
            .find(|c| c["name"] == "deploy")
            .expect("deploy cmd");
        assert_eq!(deploy_cmd["description"], "Deploy project artifact");
        assert_eq!(deploy_cmd["input"]["hint"], "<env>");

        let effort_cmd = cmds
            .iter()
            .find(|c| c["name"] == "effort")
            .expect("effort cmd");
        assert_eq!(effort_cmd["input"]["hint"], "off|low|medium|high|max");

        // session/load also emits available_commands_update immediately after succeeding.
        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/load",
                "params": { "sessionId": sid }
            }),
        )
        .await;
        let load_resp = read_frame(&mut client_lines).await;
        assert_eq!(load_resp["id"], 2);
        let load_cmds = read_frame(&mut client_lines).await;
        assert_eq!(load_cmds["method"], "session/update");
        assert_eq!(
            load_cmds["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );
        let load_names: Vec<&str> = load_cmds["params"]["update"]["availableCommands"]
            .as_array()
            .expect("load commands")
            .iter()
            .filter_map(|c| c.get("name").and_then(Value::as_str))
            .collect();
        assert!(load_names.contains(&"rust-audit"));
        assert!(load_names.contains(&"deploy"));

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {}}),
        )
        .await;
        let _ = read_frame(&mut client_lines).await;
        server_task.await.expect("join").expect("acp ok");
    }

    async fn run_prompt_collect(
        client_w: &mut tokio::io::DuplexStream,
        client_lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
        req_id: u64,
        session_id: &str,
        text: &str,
    ) -> (String, Vec<Value>, String) {
        send_frame(
            client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": text }]
                }
            }),
        )
        .await;

        let mut updates = Vec::new();
        let mut reply_text = String::new();
        let stop_reason = loop {
            let msg = read_frame(client_lines).await;
            if msg.get("id") == Some(&json!(req_id)) {
                break msg["result"]["stopReason"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
            }
            if msg.get("method").and_then(Value::as_str) == Some("session/update") {
                let upd = msg["params"]["update"].clone();
                if upd["sessionUpdate"] == "agent_message_chunk"
                    && let Some(t) = upd["content"]["text"].as_str()
                {
                    reply_text.push_str(t);
                }
                updates.push(upd);
            }
        };
        (stop_reason, updates, reply_text)
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn acp_in_session_slash_commands_and_skill_expansion() {
        let dir = tempdir().expect("workspace");
        let skill_dir = dir
            .path()
            .join(".perturn")
            .join("skills")
            .join("rust-check");
        std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: rust-check\ndescription: Verify Rust invariants\n---\nAlways inspect clippy and unsafe.\n",
        )
        .expect("write skill");

        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));
        let mock_llm = Arc::new(MockAcpLlm::simple("Skill executed."));
        let llm: Arc<dyn LlmProvider> = Arc::clone(&mock_llm) as Arc<dyn LlmProvider>;
        let session = open_test_session(dir.path(), llm, ApprovalPolicy::FullAuto, store);

        let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
        let (server_w, client_r) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(run_acp_streams(session, server_r, server_w));
        let mut client_lines = BufReader::new(client_r).lines();

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {}}),
        )
        .await;
        let sid = read_frame(&mut client_lines).await["result"]["sessionId"]
            .as_str()
            .expect("sid")
            .to_string();
        let _ = read_frame(&mut client_lines).await; // available_commands_update

        // 1. /effort high (local state, no LLM call)
        let (stop, _, reply) =
            run_prompt_collect(&mut client_w, &mut client_lines, 2, &sid, "/effort high").await;
        assert_eq!(stop, "end_turn");
        assert!(
            reply.contains("Reasoning effort set to high"),
            "reply={reply}"
        );
        assert_eq!(mock_llm.observed_calls.load(Ordering::SeqCst), 0);

        // 2. /sandbox workspace-offline (local state, no LLM call)
        let (stop, _, reply) = run_prompt_collect(
            &mut client_w,
            &mut client_lines,
            3,
            &sid,
            "/sandbox workspace-offline",
        )
        .await;
        assert_eq!(stop, "end_turn");
        assert!(
            reply.contains("OS sandbox mode set to workspace-offline"),
            "reply={reply}"
        );
        assert_eq!(mock_llm.observed_calls.load(Ordering::SeqCst), 0);

        // 3. /plan toggles into plan mode with current_mode_update, then back to agent
        let (stop, updates, reply) =
            run_prompt_collect(&mut client_w, &mut client_lines, 4, &sid, "/plan").await;
        assert_eq!(stop, "end_turn");
        assert!(reply.contains("plan"), "reply={reply}");
        assert!(updates.iter().any(|u| {
            u["sessionUpdate"] == "current_mode_update" && u["currentModeId"] == "plan"
        }));
        let (stop, updates, reply) =
            run_prompt_collect(&mut client_w, &mut client_lines, 5, &sid, "/plan").await;
        assert_eq!(stop, "end_turn");
        assert!(reply.contains("agent"), "reply={reply}");
        assert!(updates.iter().any(|u| {
            u["sessionUpdate"] == "current_mode_update" && u["currentModeId"] == "agent"
        }));
        assert_eq!(mock_llm.observed_calls.load(Ordering::SeqCst), 0);

        // 4. /compact on short history handles locally without invoking LLM
        let (stop, _, reply) =
            run_prompt_collect(&mut client_w, &mut client_lines, 6, &sid, "/compact").await;
        assert_eq!(stop, "end_turn");
        assert!(reply.contains("already compact"), "reply={reply}");
        assert_eq!(mock_llm.observed_calls.load(Ordering::SeqCst), 0);

        // 5. /clear starts a fresh session locally without invoking LLM
        let (stop, _, reply) =
            run_prompt_collect(&mut client_w, &mut client_lines, 7, &sid, "/clear").await;
        assert_eq!(stop, "end_turn");
        assert!(reply.contains("Started fresh session #"), "reply={reply}");
        assert_eq!(mock_llm.observed_calls.load(Ordering::SeqCst), 0);

        // 6. /<skill> [args] expands SKILL.md body and runs an LLM turn with effort=high!
        let (stop, _, reply) = run_prompt_collect(
            &mut client_w,
            &mut client_lines,
            8,
            "",
            "/rust-check review acp.rs",
        )
        .await;
        assert_eq!(stop, "end_turn");
        assert_eq!(reply, "Skill executed.");
        assert_eq!(mock_llm.observed_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *mock_llm.observed_effort.lock().expect("effort"),
            Some(ReasoningEffort::High)
        );
        let observed = mock_llm.observed_messages.lock().expect("messages").clone();
        let prompt_text = observed
            .iter()
            .find(|m| m.role == Role::User)
            .and_then(|m| m.content.first())
            .and_then(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .expect("expanded user prompt");
        assert!(
            prompt_text.contains("Always inspect clippy and unsafe."),
            "expected skill body in prompt: {prompt_text}"
        );
        assert!(
            prompt_text.contains("User request: review acp.rs"),
            "expected user args in prompt: {prompt_text}"
        );

        // 7. /review main expands to git diff review prompt
        let (stop, _, _) =
            run_prompt_collect(&mut client_w, &mut client_lines, 9, "", "/review main").await;
        assert_eq!(stop, "end_turn");
        let observed = mock_llm.observed_messages.lock().expect("messages").clone();
        let last_user_text = observed
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .and_then(|m| m.content.first())
            .and_then(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .expect("review prompt");
        assert!(last_user_text.contains("git diff main...HEAD"));

        // 8. /batch <goal> expands to batch worktree prompt
        let (stop, _, _) = run_prompt_collect(
            &mut client_w,
            &mut client_lines,
            10,
            "",
            "/batch migrate logging across crates",
        )
        .await;
        assert_eq!(stop, "end_turn");
        let observed = mock_llm.observed_messages.lock().expect("messages").clone();
        let batch_user_text = observed
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .and_then(|m| m.content.first())
            .and_then(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .expect("batch prompt");
        assert!(batch_user_text.contains("`batch` tool"));
        assert!(batch_user_text.contains("migrate logging across crates"));

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 11, "method": "shutdown", "params": {}}),
        )
        .await;
        let _ = read_frame(&mut client_lines).await;
        server_task.await.expect("join").expect("acp ok");
    }

    #[tokio::test]
    async fn acp_session_list_returns_workspace_sessions() {
        let dir = tempdir().expect("workspace");
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));
        let llm: Arc<dyn LlmProvider> = Arc::new(MockAcpLlm::simple("Done."));
        let session = open_test_session(dir.path(), llm, ApprovalPolicy::FullAuto, store);

        let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
        let (server_w, client_r) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(run_acp_streams(session, server_r, server_w));
        let mut client_lines = BufReader::new(client_r).lines();

        // initialize advertises sessionCapabilities.list
        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        )
        .await;
        let init = read_frame(&mut client_lines).await;
        assert!(init["result"]["agentCapabilities"]["sessionCapabilities"]["list"].is_object());

        // Create two sessions
        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {}}),
        )
        .await;
        let sid_a = read_frame(&mut client_lines).await["result"]["sessionId"]
            .as_str()
            .expect("sid_a")
            .to_string();
        let _ = read_frame(&mut client_lines).await;

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "session/new", "params": {}}),
        )
        .await;
        let sid_b = read_frame(&mut client_lines).await["result"]["sessionId"]
            .as_str()
            .expect("sid_b")
            .to_string();
        let _ = read_frame(&mut client_lines).await;

        // session/list returns persisted workspace sessions with pagination support
        send_frame(
            &mut client_w,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "session/list",
                "params": { "cwd": dir.path().to_string_lossy(), "limit": 2 }
            }),
        )
        .await;
        let list_resp = read_frame(&mut client_lines).await;
        assert_eq!(list_resp["id"], 4);
        let sessions = list_resp["result"]["sessions"]
            .as_array()
            .expect("sessions array");
        assert_eq!(sessions.len(), 2);
        let listed_ids: Vec<&str> = sessions
            .iter()
            .filter_map(|s| s.get("sessionId").and_then(Value::as_str))
            .collect();
        assert!(listed_ids.contains(&sid_a.as_str()) || listed_ids.contains(&sid_b.as_str()));
        assert!(sessions[0]["updatedAt"].is_string());
        assert!(list_resp["result"]["nextCursor"].is_string());

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 5, "method": "shutdown", "params": {}}),
        )
        .await;
        let _ = read_frame(&mut client_lines).await;
        server_task.await.expect("join").expect("acp ok");
    }

    #[tokio::test]
    async fn acp_subagent_progress_and_batch_worktree_forwarding() {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let transport = AcpTransport::new(out_tx);
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<AgentEvent>();

        let _ = ev_tx.send(AgentEvent::SubagentProgress {
            subagent_id: "batch:111".to_string(),
            label: "wt:demo".to_string(),
            status: SubagentStatus::Starting,
            detail: "creating worktree".to_string(),
        });
        let _ = ev_tx.send(AgentEvent::SubagentProgress {
            subagent_id: "batch:111".to_string(),
            label: "wt:demo".to_string(),
            status: SubagentStatus::Running,
            detail: "running tests".to_string(),
        });
        let _ = ev_tx.send(AgentEvent::SubagentProgress {
            subagent_id: "batch:111".to_string(),
            label: "wt:demo".to_string(),
            status: SubagentStatus::Done,
            detail: "1 file changed".to_string(),
        });
        let _ = ev_tx.send(AgentEvent::SubagentProgress {
            subagent_id: "subagent:222".to_string(),
            label: "research".to_string(),
            status: SubagentStatus::Error,
            detail: "worker timed out".to_string(),
        });
        drop(ev_tx);

        let aborted = forward_turn_events(ev_rx, &transport, "sess-1", None).await;
        assert!(!aborted);
        transport.close();

        let mut updates = Vec::new();
        while let Some(line) = out_rx.recv().await {
            let v: Value = serde_json::from_str(&line).expect("json");
            updates.push(v["params"]["update"].clone());
        }

        // wt:demo -> tool_call (kind=execute) + 3 tool_call_updates (in_progress, in_progress, completed)
        assert_eq!(updates[0]["sessionUpdate"], "tool_call");
        assert_eq!(updates[0]["toolCallId"], "subagent:batch:111");
        assert_eq!(updates[0]["title"], "wt:demo");
        assert_eq!(updates[0]["kind"], "execute");
        assert_eq!(updates[0]["status"], "in_progress");

        assert_eq!(updates[1]["sessionUpdate"], "tool_call_update");
        assert_eq!(updates[1]["toolCallId"], "subagent:batch:111");
        assert_eq!(updates[1]["status"], "in_progress");
        assert_eq!(
            updates[1]["content"][0]["content"]["text"],
            "creating worktree"
        );

        assert_eq!(updates[2]["sessionUpdate"], "tool_call_update");
        assert_eq!(updates[2]["status"], "in_progress");
        assert_eq!(updates[2]["content"][0]["content"]["text"], "running tests");

        assert_eq!(updates[3]["sessionUpdate"], "tool_call_update");
        assert_eq!(updates[3]["status"], "completed");
        assert_eq!(
            updates[3]["content"][0]["content"]["text"],
            "1 file changed"
        );

        // research subagent -> tool_call (kind=think, no double subagent: prefix) + failed update
        assert_eq!(updates[4]["sessionUpdate"], "tool_call");
        assert_eq!(updates[4]["toolCallId"], "subagent:222");
        assert_eq!(updates[4]["kind"], "think");
        assert_eq!(updates[5]["sessionUpdate"], "tool_call_update");
        assert_eq!(updates[5]["toolCallId"], "subagent:222");
        assert_eq!(updates[5]["status"], "failed");
        assert_eq!(
            updates[5]["content"][0]["content"]["text"],
            "worker timed out"
        );
    }

    #[tokio::test]
    async fn acp_todo_tool_emits_live_plan_update() {
        let dir = tempdir().expect("workspace");
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));
        let llm: Arc<dyn LlmProvider> = Arc::new(MockAcpLlm::todo_then_reply());
        let session = open_test_session(dir.path(), llm, ApprovalPolicy::FullAuto, store);

        let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
        let (server_w, client_r) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(run_acp_streams(session, server_r, server_w));
        let mut client_lines = BufReader::new(client_r).lines();

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {}}),
        )
        .await;
        let sid = read_frame(&mut client_lines).await["result"]["sessionId"]
            .as_str()
            .expect("sid")
            .to_string();
        let _ = read_frame(&mut client_lines).await; // available_commands_update

        let (stop, updates, reply) =
            run_prompt_collect(&mut client_w, &mut client_lines, 2, &sid, "Track my plan").await;
        assert_eq!(stop, "end_turn");
        assert_eq!(reply, "Plan updated.");

        let plan_upd = updates
            .iter()
            .find(|u| u["sessionUpdate"] == "plan")
            .expect("expected live plan sessionUpdate");
        let entries = plan_upd["entries"].as_array().expect("plan entries");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["content"], "Audit module");
        assert_eq!(entries[0]["status"], "completed");
        assert_eq!(entries[1]["content"], "Write tests");
        assert_eq!(entries[1]["status"], "in_progress");
        assert_eq!(entries[2]["content"], "Run clippy");
        assert_eq!(entries[2]["status"], "pending");

        send_frame(
            &mut client_w,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {}}),
        )
        .await;
        let _ = read_frame(&mut client_lines).await;
        server_task.await.expect("join").expect("acp ok");
    }
}
