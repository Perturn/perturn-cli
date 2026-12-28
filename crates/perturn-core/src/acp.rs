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
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use perturn_protocol::rpc::{InboundFrame, RpcError, RpcRequest, RpcResponse, error_codes};
use perturn_protocol::{
    AgentEvent, ApprovalDecision, ApprovalRisk, ContentBlock, FileDiff, Message, Role,
    ToolImageAttachment, ToolResultContent, TurnMode, UiRequest, UiResponse,
};
use perturn_session::SessionError;
use perturn_tools::{UiPromptHandler, summarize_tool_call};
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

/// Native Agent Client Protocol (ACP) JSON-RPC 2.0 server wrapping an [`AgentSession`].
pub struct AcpServer {
    session: AgentSession,
    initial_mode: TurnMode,
}

impl AcpServer {
    /// Creates a new ACP server owning `session` (defaulting to [`TurnMode::Agent`]).
    pub fn new(session: AgentSession) -> Self {
        Self {
            session,
            initial_mode: TurnMode::Agent,
        }
    }

    /// Overrides the initial [`TurnMode`] exposed to ACP clients.
    #[must_use]
    pub fn with_mode(mut self, mode: TurnMode) -> Self {
        self.initial_mode = mode;
        self
    }

    /// Runs the ACP server on process `stdin` / `stdout`.
    pub async fn run_stdio(self) -> Result<(), CoreError> {
        run_acp_streams_with_mode(
            self.session,
            self.initial_mode,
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
        run_acp_streams_with_mode(self.session, self.initial_mode, reader, writer).await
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
            json!([{
                "type": "content",
                "content": { "type": "text", "text": file_diff.unified_diff }
            }]),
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

enum ActorCmd {
    NewSession {
        mode: TurnMode,
        reply: oneshot::Sender<Result<Value, RpcError>>,
    },
    LoadSession {
        session_id: Uuid,
        mode: TurnMode,
        reply: oneshot::Sender<Result<Value, RpcError>>,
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
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    is_working: Arc<AtomicBool>,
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
                            Ok(build_session_state_payload(
                                id,
                                &mode,
                                session.model(),
                                &models,
                            ))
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
                            Ok(build_session_state_payload(
                                session_id,
                                &mode,
                                session.model(),
                                &models,
                            ))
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

        let sid = session.session_id().to_string();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
        let fwd_transport = Arc::clone(&self.transport);
        let forwarder =
            tokio::spawn(async move { forward_turn_events(ev_rx, &fwd_transport, &sid).await });

        let outcome = session
            .run_turn_with_blocks(turn.blocks, turn.mode, turn.cancel.clone(), &ev_tx)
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
}

#[allow(clippy::too_many_lines)]
async fn run_acp_streams_with_mode<R, W>(
    mut session: AgentSession,
    initial_mode: TurnMode,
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
        active_cancel: Arc::clone(&active_cancel),
        is_working: Arc::clone(&is_working),
    };
    let actor_task = tokio::spawn(actor_state.run(session, cmd_rx));

    let ctx = DispatchCtx {
        transport: &transport,
        cmd_tx: &cmd_tx,
        workspace: &workspace,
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
) -> bool {
    let mut saw_aborted = false;
    let mut started_tools: HashSet<String> = HashSet::new();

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
            | AgentEvent::CompactionFinished { .. }
            | AgentEvent::SubagentProgress { .. } => {}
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
    if let Some(file_diff) = diff {
        locations.push(json!({ "path": file_diff.path }));
        content.push(json!({
            "type": "content",
            "content": { "type": "text", "text": file_diff.unified_diff }
        }));
    }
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
    });
    if !locations.is_empty()
        && let Some(obj) = update.as_object_mut()
    {
        obj.insert("locations".to_string(), Value::Array(locations));
    }
    send_session_update(transport, session_id, update);
}

struct DispatchCtx<'a> {
    transport: &'a Arc<AcpTransport>,
    cmd_tx: &'a mpsc::UnboundedSender<ActorCmd>,
    workspace: &'a Path,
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
            },
            "authMethods": [],
        })),
        "authenticate" => Ok(json!({})),
        "session/new" => handle_new_session(&req.params, ctx).await,
        "session/load" => handle_load_session(&req.params, ctx).await,
        "session/set_mode" => handle_set_mode(&req.params, ctx),
        "session/set_model" => handle_set_model(&req.params, ctx).await,
        other => Err(RpcError::new(
            error_codes::METHOD_NOT_FOUND,
            format!("unknown ACP method '{other}'"),
        )),
    }
}

async fn handle_new_session(params: &Value, ctx: &DispatchCtx<'_>) -> Result<Value, RpcError> {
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

async fn handle_load_session(params: &Value, ctx: &DispatchCtx<'_>) -> Result<Value, RpcError> {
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
        "bash" | "run_background" | "task_output" | "task_stop" => "execute",
        "web_fetch" => "fetch",
        "todo" | "memory_save" | "memory_forget" | "task" | "tasks" => "think",
        _ => "other",
    }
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
    }

    enum MockLlmMode {
        /// Step 0: thinking + mutating `write` tool call; Step 1: streamed final answer.
        WriteThenReply,
        /// Always replies with a short text message.
        SimpleReply(&'static str),
    }

    impl MockAcpLlm {
        fn write_then_reply() -> Self {
            Self {
                step: AtomicUsize::new(0),
                mode: MockLlmMode::WriteThenReply,
                observed_messages: Mutex::new(Vec::new()),
            }
        }

        fn simple(reply: &'static str) -> Self {
            Self {
                step: AtomicUsize::new(0),
                mode: MockLlmMode::SimpleReply(reply),
                observed_messages: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl LlmProvider for MockAcpLlm {
        async fn stream(
            &self,
            req: &LlmRequest,
        ) -> Result<mpsc::Receiver<Result<StreamEvent, LlmError>>, LlmError> {
            if let Ok(mut guard) = self.observed_messages.lock() {
                guard.clone_from(&req.messages);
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
                            assert!(upd["content"].is_array());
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
}
