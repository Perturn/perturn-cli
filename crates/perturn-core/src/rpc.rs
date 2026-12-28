//! Bidirectional JSON-RPC 2.0 & Extension Host server (`perturn --mode rpc`).
//!
//! Designed for zero-deadlock concurrency:
//! - Outbound frames serialize through one unbounded writer channel.
//! - Inbound reader resolves Core→Host reverse RPC responses (`host.invoke_tool`, `host.invoke_hook`),
//!   interactive `ui.respond` replies, `turn.steer`, `turn.follow_up`, and `turn.abort` immediately
//!   without ever waiting for an in-flight LLM turn to finish.
//! - The `AgentSession` actor processes turns, session switches, forks, and queued follow-ups sequentially.

use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use perturn_protocol::rpc::{
    HookPoint, HostCommandSpec, HostHookDecision, HostInvokeHookParams, HostInvokeToolParams,
    HostInvokeToolResult, HostToolSpec, InboundFrame, InitializeParams, InitializeResult,
    ModelSetParams, RegisterCommandsParams, RegisterHooksParams, RegisterToolsParams, RpcError,
    RpcRequest, RpcResponse, ServerCapabilities, SessionForkParams, SessionListParams,
    SessionMessagesParams, SessionStateResult, SessionSwitchParams, TurnQueueParams,
    TurnStartParams, UiRespondParams, agent_event_to_notification, error_codes,
};
use perturn_protocol::{
    AgentEvent, AttentionState, ContentBlock, PROTOCOL_VERSION, TokenUsage, TurnMode, UiRequest,
    UiResponse,
};
use perturn_session::SqliteSessionStore;
use perturn_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec, UiPromptHandler};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _,
    BufReader,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agent::AgentSession;
use crate::hooks::{AgentHook, BeforeToolOutcome, BeforeTurnOutcome};

const HOST_CALL_TIMEOUT: Duration = Duration::from_secs(120);
const UI_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Runs the bidirectional JSON-RPC v2 server on process `stdin` / `stdout`.
pub async fn run_rpc_stdio(session: AgentSession) -> std::io::Result<()> {
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    run_rpc_stream(session, stdin, stdout).await
}

/// Shared outbound writer + reverse-RPC correlation state for Core → Host calls.
struct RpcTransport {
    out_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    next_host_id: AtomicU64,
    pending_host_calls: Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>,
    pending_ui: Mutex<HashMap<String, oneshot::Sender<Option<UiResponse>>>>,
    inbound_closed: AtomicBool,
}

impl RpcTransport {
    fn new(out_tx: mpsc::UnboundedSender<String>) -> Self {
        Self {
            out_tx: Mutex::new(Some(out_tx)),
            next_host_id: AtomicU64::new(1),
            pending_host_calls: Mutex::new(HashMap::new()),
            pending_ui: Mutex::new(HashMap::new()),
            inbound_closed: AtomicBool::new(false),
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
        if let Ok(mut guard) = self.pending_host_calls.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.pending_ui.lock() {
            guard.clear();
        }
    }

    fn mark_inbound_closed(&self) {
        self.inbound_closed.store(true, Ordering::SeqCst);
        self.cancel_all_pending();
    }

    fn is_inbound_closed(&self) -> bool {
        self.inbound_closed.load(Ordering::SeqCst)
    }

    fn remove_pending_host_call(&self, id: u64) {
        if let Ok(mut guard) = self.pending_host_calls.lock() {
            guard.remove(&id);
        }
    }

    fn remove_pending_ui(&self, id: &str) {
        if let Ok(mut guard) = self.pending_ui.lock() {
            guard.remove(id);
        }
    }

    fn send_response(&self, resp: &RpcResponse) {
        if let Ok(line) = serde_json::to_string(resp) {
            let _ = self.send_raw(line);
        }
    }

    fn send_notification(&self, req: &RpcRequest) -> bool {
        serde_json::to_string(req).is_ok_and(|line| self.send_raw(line))
    }

    /// Sends a Core → Host JSON-RPC request and awaits the correlated response,
    /// aborting promptly on cancellation, timeout, or transport close.
    async fn call_host(
        &self,
        method: &str,
        params: Value,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, RpcError> {
        if self.is_inbound_closed() {
            return Err(RpcError::new(
                error_codes::HOST_CALL_FAILED,
                "RPC inbound stream closed before host call",
            ));
        }
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(RpcError::new(
                error_codes::HOST_CALL_FAILED,
                "host call cancelled",
            ));
        }

        let id = self.next_host_id.fetch_add(1, Ordering::SeqCst);
        let req = RpcRequest::request(json!(id), method, params);
        let line = serde_json::to_string(&req).map_err(|e| {
            RpcError::new(
                error_codes::INTERNAL_ERROR,
                format!("encode host call: {e}"),
            )
        })?;

        let (tx, rx) = oneshot::channel();
        if let Ok(mut guard) = self.pending_host_calls.lock() {
            guard.insert(id, tx);
        }
        if !self.send_raw(line) {
            self.remove_pending_host_call(id);
            return Err(RpcError::new(
                error_codes::HOST_CALL_FAILED,
                "RPC output channel closed before host call",
            ));
        }

        let cancel_fut = async {
            match cancel {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            () = cancel_fut => {
                self.remove_pending_host_call(id);
                Err(RpcError::new(
                    error_codes::HOST_CALL_FAILED,
                    format!("host call '{method}' cancelled"),
                ))
            }
            res = tokio::time::timeout(HOST_CALL_TIMEOUT, rx) => match res {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(_)) => Err(RpcError::new(
                    error_codes::HOST_CALL_FAILED,
                    "host closed channel without replying",
                )),
                Err(_) => {
                    self.remove_pending_host_call(id);
                    Err(RpcError::new(
                        error_codes::HOST_CALL_FAILED,
                        format!("host call '{method}' timed out"),
                    ))
                }
            }
        }
    }

    fn resolve_host_response(&self, resp: RpcResponse) {
        let Some(id) = resp.id.as_u64() else {
            return;
        };
        let tx = self
            .pending_host_calls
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

    fn resolve_ui_response(&self, response: UiResponse) -> bool {
        let req_id = match &response {
            UiResponse::Approval { request_id, .. }
            | UiResponse::Select { request_id, .. }
            | UiResponse::Input { request_id, .. } => request_id.clone(),
        };
        let tx = self
            .pending_ui
            .lock()
            .ok()
            .and_then(|mut g| g.remove(&req_id));
        if let Some(tx) = tx {
            let _ = tx.send(Some(response));
            true
        } else {
            false
        }
    }
}

/// Bridges core interactive `UiRequest`s over the JSON-RPC stream (`ui.request` -> `ui.respond`).
struct RpcUiHandler {
    transport: Arc<RpcTransport>,
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
}

#[async_trait]
impl UiPromptHandler for RpcUiHandler {
    async fn prompt(&self, request: UiRequest) -> Option<UiResponse> {
        let req_id = match &request {
            UiRequest::Approval { request_id, .. }
            | UiRequest::Select { request_id, .. }
            | UiRequest::Input { request_id, .. } => Some(request_id.clone()),
            UiRequest::Notify { .. } => None,
        };

        let Some(id) = req_id else {
            let note = agent_event_to_notification(&AgentEvent::UiRequest { request });
            let _ = self.transport.send_notification(&note);
            return None;
        };

        if self.transport.is_inbound_closed() {
            return None;
        }
        let cancel = self.active_cancel.lock().ok().and_then(|g| g.clone());
        if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return None;
        }

        let (tx, rx) = oneshot::channel();
        if let Ok(mut guard) = self.transport.pending_ui.lock() {
            guard.insert(id.clone(), tx);
        }

        let note = agent_event_to_notification(&AgentEvent::UiRequest { request });
        if !self.transport.send_notification(&note) {
            self.transport.remove_pending_ui(&id);
            return None;
        }

        let cancel_fut = async {
            match cancel.as_ref() {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            () = cancel_fut => {
                self.transport.remove_pending_ui(&id);
                None
            }
            res = tokio::time::timeout(UI_REQUEST_TIMEOUT, rx) => match res {
                Ok(Ok(reply)) => reply,
                Ok(Err(_)) => None,
                Err(_) => {
                    self.transport.remove_pending_ui(&id);
                    None
                }
            }
        }
    }
}

/// External tool registered via `host.register_tools`, executed over `host.invoke_tool`.
struct HostProxyTool {
    spec: HostToolSpec,
    transport: Arc<RpcTransport>,
}

#[async_trait]
impl Tool for HostProxyTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.spec.name.clone(),
            description: self.spec.description.clone(),
            input_schema: self.spec.input_schema.clone(),
            read_only: self.spec.read_only,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let params = serde_json::to_value(HostInvokeToolParams {
            name: self.spec.name.clone(),
            input,
            turn_mode: ctx.turn_mode.clone(),
        })
        .map_err(|e| ToolError::Execution(format!("encode host.invoke_tool: {e}")))?;

        let raw = self
            .transport
            .call_host("host.invoke_tool", params, Some(&ctx.cancel))
            .await
            .map_err(|e| {
                ToolError::Execution(format!("host tool '{}': {}", self.spec.name, e.message))
            })?;

        let parsed: HostInvokeToolResult = serde_json::from_value(raw)
            .map_err(|e| ToolError::Execution(format!("decode host.invoke_tool result: {e}")))?;
        Ok(ToolOutput {
            content: parsed.content,
            is_error: parsed.is_error,
            diff: parsed.diff,
            overflow_path: parsed.overflow_path,
        })
    }
}

/// Lifecycle hook plugin forwarding subscribed [`HookPoint`]s over `host.invoke_hook`.
struct RpcHostHookPlugin {
    subscribed: Mutex<HashSet<HookPoint>>,
    transport: Arc<RpcTransport>,
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
}

impl RpcHostHookPlugin {
    fn new(
        transport: Arc<RpcTransport>,
        active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    ) -> Self {
        Self {
            subscribed: Mutex::new(HashSet::new()),
            transport,
            active_cancel,
        }
    }

    fn set_hooks(&self, hooks: Vec<HookPoint>) {
        if let Ok(mut guard) = self.subscribed.lock() {
            guard.clear();
            for h in hooks {
                guard.insert(h);
            }
        }
    }

    fn is_subscribed(&self, point: HookPoint) -> bool {
        self.subscribed
            .lock()
            .is_ok_and(|guard| guard.contains(&point))
    }

    async fn invoke(
        &self,
        hook: HookPoint,
        payload: Value,
        cancellable: bool,
    ) -> Result<Option<HostHookDecision>, String> {
        if !self.is_subscribed(hook) {
            return Ok(None);
        }
        let params = serde_json::to_value(HostInvokeHookParams { hook, payload })
            .map_err(|e| format!("encode host hook '{hook:?}': {e}"))?;
        let cancel_tok = if cancellable {
            self.active_cancel.lock().ok().and_then(|g| g.clone())
        } else {
            None
        };
        let raw = self
            .transport
            .call_host("host.invoke_hook", params, cancel_tok.as_ref())
            .await
            .map_err(|e| format!("host hook '{hook:?}' failed: {}", e.message))?;
        let decision: HostHookDecision = serde_json::from_value(raw)
            .map_err(|e| format!("decode host hook '{hook:?}' decision: {e}"))?;
        Ok(Some(decision))
    }
}

fn is_host_block_action(action: &str) -> bool {
    matches!(
        action.trim().to_ascii_lowercase().as_str(),
        "block" | "deny"
    )
}

fn is_host_modify_action(action: &str) -> bool {
    action.trim().eq_ignore_ascii_case("modify")
}

#[async_trait]
impl AgentHook for RpcHostHookPlugin {
    async fn before_turn(
        &self,
        turn_id: &str,
        user_text: &str,
        mode: &TurnMode,
    ) -> BeforeTurnOutcome {
        match self
            .invoke(
                HookPoint::BeforeTurn,
                json!({
                    "turn_id": turn_id,
                    "user_text": user_text,
                    "mode": mode,
                }),
                true,
            )
            .await
        {
            Ok(None) => BeforeTurnOutcome::default(),
            Ok(Some(decision)) => BeforeTurnOutcome {
                block_reason: is_host_block_action(&decision.action).then(|| {
                    decision
                        .reason
                        .unwrap_or_else(|| "blocked by host".to_string())
                }),
                system_note: decision.system_note,
            },
            Err(err) => BeforeTurnOutcome {
                block_reason: Some(err),
                system_note: None,
            },
        }
    }

    async fn before_tool_call(
        &self,
        turn_id: &str,
        tool_name: &str,
        input: &Value,
        mode: &TurnMode,
    ) -> BeforeToolOutcome {
        match self
            .invoke(
                HookPoint::BeforeToolCall,
                json!({
                    "turn_id": turn_id,
                    "tool_name": tool_name,
                    "input": input,
                    "mode": mode,
                }),
                true,
            )
            .await
        {
            Ok(None) => BeforeToolOutcome::default(),
            Ok(Some(decision)) => BeforeToolOutcome {
                block_reason: is_host_block_action(&decision.action).then(|| {
                    decision
                        .reason
                        .unwrap_or_else(|| "blocked by host".to_string())
                }),
                modified_input: is_host_modify_action(&decision.action)
                    .then_some(decision.modified_input)
                    .flatten(),
            },
            Err(err) => BeforeToolOutcome {
                block_reason: Some(err),
                modified_input: None,
            },
        }
    }

    async fn after_tool_result(&self, turn_id: &str, tool_name: &str, output: &mut ToolOutput) {
        let _ = self
            .invoke(
                HookPoint::AfterToolResult,
                json!({
                    "turn_id": turn_id,
                    "tool_name": tool_name,
                    "is_error": output.is_error,
                    "content": output.content,
                    "diff": output.diff,
                }),
                true,
            )
            .await;
    }

    async fn after_turn(&self, turn_id: &str, final_text: &str, usage: &TokenUsage, aborted: bool) {
        let _ = self
            .invoke(
                HookPoint::AfterTurn,
                json!({
                    "turn_id": turn_id,
                    "final_text": final_text,
                    "usage": usage,
                    "aborted": aborted,
                }),
                false,
            )
            .await;
    }

    async fn on_session_start(&self, session_id: &str, workspace: &str) -> Option<String> {
        let decision = self
            .invoke(
                HookPoint::SessionStart,
                json!({
                    "session_id": session_id,
                    "workspace": workspace,
                }),
                false,
            )
            .await
            .ok()
            .flatten()?;
        decision.system_note
    }

    async fn pre_compact(
        &self,
        session_id: &str,
        message_count: usize,
        used_tokens: usize,
    ) -> crate::hooks::PreCompactOutcome {
        match self
            .invoke(
                HookPoint::PreCompact,
                json!({
                    "session_id": session_id,
                    "message_count": message_count,
                    "used_tokens": used_tokens,
                }),
                true,
            )
            .await
        {
            Ok(None) => crate::hooks::PreCompactOutcome::default(),
            Ok(Some(decision)) => crate::hooks::PreCompactOutcome {
                block_reason: is_host_block_action(&decision.action).then(|| {
                    decision
                        .reason
                        .unwrap_or_else(|| "blocked by host".to_string())
                }),
                custom_instructions: decision.custom_instructions.or(decision.system_note),
            },
            Err(err) => crate::hooks::PreCompactOutcome {
                block_reason: Some(err),
                custom_instructions: None,
            },
        }
    }

    async fn post_compact(
        &self,
        session_id: &str,
        messages_before: usize,
        messages_after: usize,
        summary: &str,
    ) {
        let _ = self
            .invoke(
                HookPoint::PostCompact,
                json!({
                    "session_id": session_id,
                    "messages_before": messages_before,
                    "messages_after": messages_after,
                    "summary": summary,
                }),
                false,
            )
            .await;
    }

    async fn on_stop(&self, session_id: &str, reason: &str) {
        let _ = self
            .invoke(
                HookPoint::OnStop,
                json!({
                    "session_id": session_id,
                    "reason": reason,
                }),
                false,
            )
            .await;
    }

    async fn on_subagent_stop(
        &self,
        subagent_id: &str,
        label: &str,
        succeeded: bool,
        summary: &str,
    ) {
        let _ = self
            .invoke(
                HookPoint::SubagentStop,
                json!({
                    "subagent_id": subagent_id,
                    "label": label,
                    "succeeded": succeeded,
                    "summary": summary,
                }),
                false,
            )
            .await;
    }
}

struct QueuedTurn {
    blocks: Vec<ContentBlock>,
    mode: TurnMode,
    model_override: Option<String>,
}

struct TurnQueueState {
    is_working: bool,
    follow_ups: VecDeque<QueuedTurn>,
}

enum ActorCmd {
    RunTurn {
        turn: QueuedTurn,
        cancel: CancellationToken,
    },
    GetState {
        reply: oneshot::Sender<SessionStateResult>,
    },
    NewSession {
        reply: oneshot::Sender<Result<Uuid, String>>,
    },
    SwitchSession {
        id: Uuid,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Compact {
        cancel: CancellationToken,
        reply: oneshot::Sender<Result<Option<(usize, usize)>, String>>,
    },
    SetModel {
        model: String,
        reply: oneshot::Sender<(String, String)>,
    },
    ListModels {
        reply: oneshot::Sender<(String, String, Vec<String>)>,
    },
    Shutdown {
        reason: &'static str,
    },
}

/// Runs the bidirectional JSON-RPC v2 server over arbitrary async `reader` and `writer` streams.
#[allow(clippy::too_many_lines)]
pub async fn run_rpc_stream<R, W>(
    mut session: AgentSession,
    mut reader: R,
    mut writer: W,
) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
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

    let active_cancel: Arc<Mutex<Option<CancellationToken>>> = Arc::new(Mutex::new(None));
    let transport = Arc::new(RpcTransport::new(out_tx));
    let ui_handler = Arc::new(RpcUiHandler {
        transport: Arc::clone(&transport),
        active_cancel: Arc::clone(&active_cancel),
    });
    session.set_ui_handler(Some(ui_handler));

    let host_hook_plugin = Arc::new(RpcHostHookPlugin::new(
        Arc::clone(&transport),
        Arc::clone(&active_cancel),
    ));
    session
        .hooks()
        .register(Arc::clone(&host_hook_plugin) as Arc<dyn AgentHook>);

    let steer_handle = session.steer_handle();
    let tools = Arc::clone(session.tools());
    let store: Arc<SqliteSessionStore> = Arc::clone(session.store());
    let workspace = session.workspace().to_string_lossy().into_owned();
    let provider = session.provider().to_string();
    let active_model = Arc::new(Mutex::new(session.model().to_string()));
    let active_session_id = Arc::new(Mutex::new(session.session_id()));
    let turn_state = Arc::new(Mutex::new(TurnQueueState {
        is_working: false,
        follow_ups: VecDeque::new(),
    }));
    let attention = Arc::new(Mutex::new(AttentionState::Idle));
    let host_commands: Arc<Mutex<Vec<HostCommandSpec>>> = Arc::new(Mutex::new(Vec::new()));

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let ev_transport = Arc::clone(&transport);
    let ev_attention = Arc::clone(&attention);
    let event_forwarder = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            if let AgentEvent::AttentionChanged { ref state } = ev
                && let Ok(mut g) = ev_attention.lock()
            {
                *g = state.clone();
            }
            // `RpcUiHandler` already emits `ui.request` synchronously before awaiting `ui.respond`.
            if matches!(ev, AgentEvent::UiRequest { .. }) {
                continue;
            }
            let note = agent_event_to_notification(&ev);
            let _ = ev_transport.send_notification(&note);
        }
    });

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ActorCmd>();
    let actor_turn_state = Arc::clone(&turn_state);
    let actor_attention = Arc::clone(&attention);
    let actor_cancel = Arc::clone(&active_cancel);
    let actor_session_id = Arc::clone(&active_session_id);
    let actor_model = Arc::clone(&active_model);
    let actor_task = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                ActorCmd::RunTurn { turn, cancel } => {
                    let mut next_turn = Some(turn);
                    let mut cur_cancel = cancel;
                    while let Some(t) = next_turn {
                        if let Some(m) = t.model_override {
                            session.set_model(m);
                            if let Ok(mut g) = actor_model.lock() {
                                *g = session.model().to_string();
                            }
                        }
                        let _ = session
                            .run_turn_with_blocks(t.blocks, t.mode, cur_cancel.clone(), &ev_tx)
                            .await;
                        next_turn = if let Ok(mut st) = actor_turn_state.lock() {
                            if let Some(queued) = st.follow_ups.pop_front() {
                                cur_cancel = CancellationToken::new();
                                if let Ok(mut g) = actor_cancel.lock() {
                                    *g = Some(cur_cancel.clone());
                                }
                                Some(queued)
                            } else {
                                st.is_working = false;
                                if let Ok(mut g) = actor_cancel.lock() {
                                    *g = None;
                                }
                                None
                            }
                        } else {
                            if let Ok(mut g) = actor_cancel.lock() {
                                *g = None;
                            }
                            None
                        };
                    }
                }
                ActorCmd::GetState { reply } => {
                    let att = actor_attention
                        .lock()
                        .map_or(AttentionState::Idle, |g| g.clone());
                    let state = SessionStateResult {
                        session_id: session.session_id(),
                        provider: session.provider().to_string(),
                        model: session.model().to_string(),
                        workspace: session.workspace().to_string_lossy().into_owned(),
                        is_working: is_turn_working(&actor_turn_state),
                        message_count: session.messages().len(),
                        attention: att,
                        context_budget: session.context_budget(&TurnMode::Agent),
                    };
                    let _ = reply.send(state);
                }
                ActorCmd::NewSession { reply } => {
                    let res = session.new_session().map_err(|e| e.to_string());
                    if let Ok(id) = res
                        && let Ok(mut g) = actor_session_id.lock()
                    {
                        *g = id;
                    }
                    let _ = reply.send(res);
                }
                ActorCmd::SwitchSession { id, reply } => {
                    let res = session.switch_session(id).map_err(|e| e.to_string());
                    if res.is_ok()
                        && let Ok(mut g) = actor_session_id.lock()
                    {
                        *g = id;
                    }
                    let _ = reply.send(res);
                }
                ActorCmd::Compact { cancel, reply } => {
                    let res = session
                        .compact_history(cancel)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = reply.send(res);
                }
                ActorCmd::SetModel { model, reply } => {
                    session.set_model(model);
                    let cur_model = session.model().to_string();
                    if let Ok(mut g) = actor_model.lock() {
                        g.clone_from(&cur_model);
                    }
                    let _ = reply.send((session.provider().to_string(), cur_model));
                }
                ActorCmd::ListModels { reply } => {
                    let models = session.list_models().await;
                    let _ = reply.send((
                        session.provider().to_string(),
                        session.model().to_string(),
                        models,
                    ));
                }
                ActorCmd::Shutdown { reason } => {
                    session.notify_stop(reason).await;
                    break;
                }
            }
        }
    });

    let mut saw_shutdown = false;
    let mut read_err: Option<std::io::Error> = None;
    loop {
        let line = match read_bounded_line(&mut reader, MAX_FRAME_BYTES).await {
            Ok(BoundedLine::Line(l)) => l,
            Ok(BoundedLine::TooLong) => {
                transport.send_response(&RpcResponse::err(
                    Value::Null,
                    RpcError::new(
                        error_codes::INVALID_REQUEST,
                        format!("JSON-RPC frame exceeds {MAX_FRAME_BYTES} byte limit"),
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

        let trimmed = line.trim();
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
                transport.resolve_host_response(resp);
            }
            InboundFrame::Request(req) => {
                let id = req.id.clone();
                let should_shutdown = req.method == "shutdown";
                let outcome = handle_rpc_request(
                    &req,
                    &RpcDispatchCtx {
                        transport: &transport,
                        cmd_tx: &cmd_tx,
                        steer_handle: &steer_handle,
                        tools: &tools,
                        store: &store,
                        host_hook_plugin: &host_hook_plugin,
                        host_commands: &host_commands,
                        active_session_id: &active_session_id,
                        turn_state: &turn_state,
                        active_cancel: &active_cancel,
                        provider: &provider,
                        active_model: &active_model,
                        workspace: &workspace,
                    },
                )
                .await;

                if let RpcDispatchResult::Reply(reply) = outcome
                    && let Some(req_id) = id
                {
                    match reply {
                        Ok(val) => transport.send_response(&RpcResponse::ok(req_id, val)),
                        Err(err) => transport.send_response(&RpcResponse::err(req_id, err)),
                    }
                }
                if should_shutdown {
                    saw_shutdown = true;
                    break;
                }
            }
        }
    }

    if let Ok(mut g) = active_cancel.lock()
        && let Some(c) = g.take()
    {
        c.cancel();
    }
    transport.mark_inbound_closed();
    let stop_reason = if saw_shutdown {
        "rpc_shutdown"
    } else {
        "rpc_eof"
    };
    let _ = cmd_tx.send(ActorCmd::Shutdown {
        reason: stop_reason,
    });
    drop(cmd_tx);
    let _ = actor_task.await;
    let _ = event_forwarder.await;
    transport.close();
    let _ = writer_task.await;

    if let Some(err) = read_err {
        return Err(err);
    }
    Ok(())
}

fn is_turn_working(state: &Arc<Mutex<TurnQueueState>>) -> bool {
    state.lock().is_ok_and(|g| g.is_working)
}

enum RpcDispatchResult {
    Reply(Result<Value, RpcError>),
    Deferred,
}

struct RpcDispatchCtx<'a> {
    transport: &'a Arc<RpcTransport>,
    cmd_tx: &'a mpsc::UnboundedSender<ActorCmd>,
    steer_handle: &'a Arc<Mutex<Vec<String>>>,
    tools: &'a Arc<perturn_tools::ToolRegistry>,
    store: &'a Arc<SqliteSessionStore>,
    host_hook_plugin: &'a Arc<RpcHostHookPlugin>,
    host_commands: &'a Arc<Mutex<Vec<HostCommandSpec>>>,
    active_session_id: &'a Arc<Mutex<Uuid>>,
    turn_state: &'a Arc<Mutex<TurnQueueState>>,
    active_cancel: &'a Arc<Mutex<Option<CancellationToken>>>,
    provider: &'a str,
    active_model: &'a Arc<Mutex<String>>,
    workspace: &'a str,
}

#[allow(clippy::too_many_lines)]
async fn handle_rpc_request(req: &RpcRequest, ctx: &RpcDispatchCtx<'_>) -> RpcDispatchResult {
    match req.method.as_str() {
        "session.state" if is_turn_working(ctx.turn_state) => {
            let (tx, rx) = oneshot::channel();
            let _ = ctx.cmd_tx.send(ActorCmd::GetState { reply: tx });
            if let Some(req_id) = req.id.clone() {
                let transport = Arc::clone(ctx.transport);
                tokio::spawn(async move {
                    let resp = match rx.await {
                        Ok(state) => match to_json(state) {
                            Ok(val) => RpcResponse::ok(req_id, val),
                            Err(err) => RpcResponse::err(req_id, err),
                        },
                        Err(_) => RpcResponse::err(
                            req_id,
                            RpcError::new(error_codes::INTERNAL_ERROR, "session actor closed"),
                        ),
                    };
                    transport.send_response(&resp);
                });
            }
            RpcDispatchResult::Deferred
        }
        "model.list" if is_turn_working(ctx.turn_state) => {
            let (tx, rx) = oneshot::channel();
            let _ = ctx.cmd_tx.send(ActorCmd::ListModels { reply: tx });
            if let Some(req_id) = req.id.clone() {
                let transport = Arc::clone(ctx.transport);
                tokio::spawn(async move {
                    let resp = match rx.await {
                        Ok((provider, active, models)) => RpcResponse::ok(
                            req_id,
                            json!({
                                "provider": provider,
                                "active": active,
                                "models": models,
                            }),
                        ),
                        Err(_) => RpcResponse::err(
                            req_id,
                            RpcError::new(error_codes::INTERNAL_ERROR, "session actor closed"),
                        ),
                    };
                    transport.send_response(&resp);
                });
            }
            RpcDispatchResult::Deferred
        }
        _ => RpcDispatchResult::Reply(handle_rpc_request_sync(req, ctx).await),
    }
}

#[allow(clippy::too_many_lines)]
async fn handle_rpc_request_sync(
    req: &RpcRequest,
    ctx: &RpcDispatchCtx<'_>,
) -> Result<Value, RpcError> {
    match req.method.as_str() {
        "initialize" => {
            let _params: InitializeParams = parse_params(&req.params)?;
            let sid = ctx
                .active_session_id
                .lock()
                .map_or_else(|_| Uuid::nil(), |g| *g);
            let cur_model = ctx
                .active_model
                .lock()
                .map_or_else(|_| String::new(), |g| g.clone());
            let res = InitializeResult {
                protocol_version: PROTOCOL_VERSION.to_string(),
                server_name: "perturn-cli".to_string(),
                server_version: env!("CARGO_PKG_VERSION").to_string(),
                session_id: sid,
                provider: ctx.provider.to_string(),
                model: cur_model,
                workspace: ctx.workspace.to_string(),
                capabilities: ServerCapabilities {
                    extension_host: true,
                    turn_modes: true,
                    structured_approvals: true,
                    paginated_messages: true,
                    in_process_subagents: true,
                },
            };
            to_json(res)
        }
        "turn.start" => {
            let p: TurnStartParams = parse_params(&req.params)?;
            let mut blocks = Vec::with_capacity(p.images.len() + 1);
            if !p.text.trim().is_empty() {
                blocks.push(ContentBlock::Text { text: p.text });
            }
            blocks.extend(p.images);
            if blocks.is_empty() {
                return Err(RpcError::new(
                    error_codes::INVALID_PARAMS,
                    "turn.start requires non-empty `text` or `images`",
                ));
            }
            {
                let mut state = ctx.turn_state.lock().map_err(|_| {
                    RpcError::new(error_codes::INTERNAL_ERROR, "turn state lock poisoned")
                })?;
                if state.is_working {
                    return Err(RpcError::new(
                        error_codes::TURN_BUSY,
                        "a turn is already running; use `turn.steer`, `turn.follow_up`, or `turn.abort`",
                    ));
                }
                state.is_working = true;
            }
            let cancel = CancellationToken::new();
            if let Ok(mut g) = ctx.active_cancel.lock() {
                *g = Some(cancel.clone());
            }
            if ctx
                .cmd_tx
                .send(ActorCmd::RunTurn {
                    turn: QueuedTurn {
                        blocks,
                        mode: p.mode,
                        model_override: p.model_override,
                    },
                    cancel,
                })
                .is_err()
            {
                if let Ok(mut st) = ctx.turn_state.lock() {
                    st.is_working = false;
                }
                return Err(RpcError::new(
                    error_codes::INTERNAL_ERROR,
                    "session actor closed",
                ));
            }
            Ok(json!({ "accepted": true }))
        }
        "turn.steer" => {
            let p: TurnQueueParams = parse_params(&req.params)?;
            if let Ok(mut q) = ctx.steer_handle.lock() {
                q.push(p.text);
            }
            Ok(json!({ "queued": true }))
        }
        "turn.follow_up" => {
            let p: TurnQueueParams = parse_params(&req.params)?;
            let queued = QueuedTurn {
                blocks: vec![ContentBlock::Text { text: p.text }],
                mode: p.mode.unwrap_or_default(),
                model_override: None,
            };
            let should_start = {
                let mut state = ctx.turn_state.lock().map_err(|_| {
                    RpcError::new(error_codes::INTERNAL_ERROR, "turn state lock poisoned")
                })?;
                if state.is_working {
                    state.follow_ups.push_back(queued);
                    None
                } else {
                    state.is_working = true;
                    Some(queued)
                }
            };
            if let Some(turn) = should_start {
                let cancel = CancellationToken::new();
                if let Ok(mut g) = ctx.active_cancel.lock() {
                    *g = Some(cancel.clone());
                }
                if ctx.cmd_tx.send(ActorCmd::RunTurn { turn, cancel }).is_err() {
                    if let Ok(mut st) = ctx.turn_state.lock() {
                        st.is_working = false;
                    }
                    return Err(RpcError::new(
                        error_codes::INTERNAL_ERROR,
                        "session actor closed",
                    ));
                }
                Ok(json!({ "queued": false, "started": true }))
            } else {
                Ok(json!({ "queued": true }))
            }
        }
        "turn.abort" => {
            if let Ok(g) = ctx.active_cancel.lock()
                && let Some(c) = g.as_ref()
            {
                c.cancel();
            }
            ctx.transport.cancel_all_pending();
            Ok(json!({ "aborted": true }))
        }
        "session.state" => {
            let (tx, rx) = oneshot::channel();
            let _ = ctx.cmd_tx.send(ActorCmd::GetState { reply: tx });
            let state = rx
                .await
                .map_err(|_| RpcError::new(error_codes::INTERNAL_ERROR, "session actor closed"))?;
            to_json(state)
        }
        "session.messages" => {
            let p: SessionMessagesParams = parse_params(&req.params)?;
            let sid = p.session_id.unwrap_or_else(|| {
                ctx.active_session_id
                    .lock()
                    .map_or_else(|_| Uuid::nil(), |g| *g)
            });
            let limit = p.limit.unwrap_or(50).min(200);
            let entries = ctx
                .store
                .list_entries(sid, p.after_seq, Some(limit + 1))
                .map_err(|e| RpcError::new(error_codes::INTERNAL_ERROR, e.to_string()))?;
            let has_more = entries.len() > limit;
            let page: Vec<_> = entries.into_iter().take(limit).collect();
            let next_after_seq = page.last().map(|e| e.seq);
            Ok(json!({
                "session_id": sid,
                "entries": page,
                "has_more": has_more,
                "next_after_seq": next_after_seq,
            }))
        }
        "session.list" => {
            let p: SessionListParams = parse_params(&req.params)?;
            let ws = p.workspace_only.then_some(ctx.workspace);
            let sessions = ctx
                .store
                .list_sessions(ws, p.limit.unwrap_or(20))
                .map_err(|e| RpcError::new(error_codes::INTERNAL_ERROR, e.to_string()))?;
            Ok(json!({ "sessions": sessions }))
        }
        "session.new" => {
            if is_turn_working(ctx.turn_state) {
                return Err(RpcError::new(
                    error_codes::TURN_BUSY,
                    "cannot create a new session while a turn is active",
                ));
            }
            let (tx, rx) = oneshot::channel();
            let _ = ctx.cmd_tx.send(ActorCmd::NewSession { reply: tx });
            let id = rx
                .await
                .map_err(|_| RpcError::new(error_codes::INTERNAL_ERROR, "session actor closed"))?
                .map_err(|e| RpcError::new(error_codes::INTERNAL_ERROR, e))?;
            Ok(json!({ "session_id": id }))
        }
        "session.switch" => {
            let p: SessionSwitchParams = parse_params(&req.params)?;
            if is_turn_working(ctx.turn_state) {
                return Err(RpcError::new(
                    error_codes::TURN_BUSY,
                    "cannot switch sessions while a turn is active",
                ));
            }
            let (tx, rx) = oneshot::channel();
            let _ = ctx.cmd_tx.send(ActorCmd::SwitchSession {
                id: p.session_id,
                reply: tx,
            });
            rx.await
                .map_err(|_| RpcError::new(error_codes::INTERNAL_ERROR, "session actor closed"))?
                .map_err(|e| RpcError::new(error_codes::SESSION_NOT_FOUND, e))?;
            Ok(json!({ "session_id": p.session_id }))
        }
        "session.fork" => {
            let p: SessionForkParams = parse_params(&req.params)?;
            let src_id = p.session_id.unwrap_or_else(|| {
                ctx.active_session_id
                    .lock()
                    .map_or_else(|_| Uuid::nil(), |g| *g)
            });
            let forked = ctx
                .store
                .fork_session(src_id, p.up_to_seq, p.title.as_deref())
                .map_err(|e| RpcError::new(error_codes::SESSION_NOT_FOUND, e.to_string()))?;
            to_json(forked)
        }
        "session.compact" => {
            if is_turn_working(ctx.turn_state) {
                return Err(RpcError::new(
                    error_codes::TURN_BUSY,
                    "cannot compact session history while a turn is active",
                ));
            }
            let (tx, rx) = oneshot::channel();
            let _ = ctx.cmd_tx.send(ActorCmd::Compact {
                cancel: CancellationToken::new(),
                reply: tx,
            });
            let res = rx
                .await
                .map_err(|_| RpcError::new(error_codes::INTERNAL_ERROR, "session actor closed"))?
                .map_err(|e| RpcError::new(error_codes::INTERNAL_ERROR, e))?;
            match res {
                Some((before, after)) => Ok(json!({
                    "compacted": true,
                    "messages_before": before,
                    "messages_after": after,
                })),
                None => Ok(json!({ "compacted": false })),
            }
        }
        "model.set" => {
            let p: ModelSetParams = parse_params(&req.params)?;
            let trimmed = p.model.trim();
            if trimmed.is_empty() {
                return Err(RpcError::new(
                    error_codes::INVALID_PARAMS,
                    "model.set requires a non-empty `model`",
                ));
            }
            if is_turn_working(ctx.turn_state) {
                return Err(RpcError::new(
                    error_codes::TURN_BUSY,
                    "cannot change model while a turn is active",
                ));
            }
            let (tx, rx) = oneshot::channel();
            let _ = ctx.cmd_tx.send(ActorCmd::SetModel {
                model: trimmed.to_string(),
                reply: tx,
            });
            let (provider, model) = rx
                .await
                .map_err(|_| RpcError::new(error_codes::INTERNAL_ERROR, "session actor closed"))?;
            Ok(json!({
                "provider": provider,
                "model": model,
            }))
        }
        "model.list" => {
            let (tx, rx) = oneshot::channel();
            let _ = ctx.cmd_tx.send(ActorCmd::ListModels { reply: tx });
            let (provider, active, models) = rx
                .await
                .map_err(|_| RpcError::new(error_codes::INTERNAL_ERROR, "session actor closed"))?;
            Ok(json!({
                "provider": provider,
                "active": active,
                "models": models,
            }))
        }
        "commands.list" => {
            let mut cmds = builtin_rpc_commands();
            if let Ok(extra) = ctx.host_commands.lock() {
                cmds.extend(extra.iter().cloned());
            }
            Ok(json!({ "commands": cmds }))
        }
        "ui.respond" => {
            let p: UiRespondParams = parse_params(&req.params)?;
            let matched = ctx.transport.resolve_ui_response(p.response);
            Ok(json!({ "matched": matched }))
        }
        "host.register_tools" => {
            let p: RegisterToolsParams = parse_params(&req.params)?;
            let mut names = Vec::with_capacity(p.tools.len());
            for spec in p.tools {
                names.push(spec.name.clone());
                ctx.tools.register(Arc::new(HostProxyTool {
                    spec,
                    transport: Arc::clone(ctx.transport),
                }));
            }
            Ok(json!({ "registered": names }))
        }
        "host.register_commands" => {
            let p: RegisterCommandsParams = parse_params(&req.params)?;
            let count = p.commands.len();
            if let Ok(mut guard) = ctx.host_commands.lock() {
                guard.extend(p.commands);
            }
            Ok(json!({ "registered": count }))
        }
        "host.register_hooks" => {
            let p: RegisterHooksParams = parse_params(&req.params)?;
            let count = p.hooks.len();
            ctx.host_hook_plugin.set_hooks(p.hooks);
            Ok(json!({ "registered": count }))
        }
        "shutdown" => Ok(json!({ "ok": true })),
        other => Err(RpcError::new(
            error_codes::METHOD_NOT_FOUND,
            format!("unknown RPC method '{other}'"),
        )),
    }
}

fn builtin_rpc_commands() -> Vec<HostCommandSpec> {
    vec![
        HostCommandSpec {
            name: "/new".to_string(),
            description: "Start a fresh persisted session".to_string(),
        },
        HostCommandSpec {
            name: "/compact".to_string(),
            description: "Summarize older turns to free context window space".to_string(),
        },
        HostCommandSpec {
            name: "/plan".to_string(),
            description: "Toggle read-only Plan Mode".to_string(),
        },
        HostCommandSpec {
            name: "/diff".to_string(),
            description: "Show live uncommitted workspace git diff summary".to_string(),
        },
        HostCommandSpec {
            name: "/rewind".to_string(),
            description: "Rewind workspace files and conversation back to an earlier checkpoint"
                .to_string(),
        },
        HostCommandSpec {
            name: "/mcp".to_string(),
            description: "Manage MCP servers, Perturn MCP proxy, auth, and tool approvals"
                .to_string(),
        },
        HostCommandSpec {
            name: "/plugins".to_string(),
            description: "Manage installed plugins, official packs, hooks, and SHA-256 pins"
                .to_string(),
        },
        HostCommandSpec {
            name: "/model".to_string(),
            description: "Switch active model".to_string(),
        },
        HostCommandSpec {
            name: "/mode".to_string(),
            description: "Switch turn mode (agent|ask|plan|edit)".to_string(),
        },
        HostCommandSpec {
            name: "/memory".to_string(),
            description: "Inspect persisted cross-session user and project memories".to_string(),
        },
        HostCommandSpec {
            name: "/tasks".to_string(),
            description: "List or stop running background tasks and watchers".to_string(),
        },
        HostCommandSpec {
            name: "/router".to_string(),
            description: "Show Perturn router model decisions, tiers, and estimated savings"
                .to_string(),
        },
        HostCommandSpec {
            name: "/cost".to_string(),
            description: "Display session token usage and cost breakdown".to_string(),
        },
    ]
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

fn parse_params<T: DeserializeOwned>(params: &Value) -> Result<T, RpcError> {
    let val = if params.is_null() {
        json!({})
    } else {
        params.clone()
    };
    serde_json::from_value(val)
        .map_err(|e| RpcError::new(error_codes::INVALID_PARAMS, format!("invalid params: {e}")))
}

fn to_json<T: serde::Serialize>(val: T) -> Result<Value, RpcError> {
    serde_json::to_value(val)
        .map_err(|e| RpcError::new(error_codes::INTERNAL_ERROR, format!("serialize: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_auth::ApprovalPolicy;
    use perturn_llm::{LlmError, LlmProvider, LlmRequest, StreamEvent};
    use perturn_protocol::{ApprovalDecision, ToolResultContent, WireProtocol};
    use perturn_tools::ToolRegistry;
    use std::sync::atomic::AtomicUsize;
    use tempfile::tempdir;

    /// Scripted mock LLM that invokes the host-registered `team_lookup` tool on step 0,
    /// then confirms the host tool's output + injected `before_turn` system note on step 1.
    struct MockRpcLlm {
        step: AtomicUsize,
    }

    #[async_trait]
    impl LlmProvider for MockRpcLlm {
        async fn stream(
            &self,
            req: &LlmRequest,
        ) -> Result<mpsc::Receiver<Result<StreamEvent, LlmError>>, LlmError> {
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel(16);
            if n == 0 {
                assert!(
                    req.system_prompt.contains("HOST_INJECTED_NOTE"),
                    "expected before_turn hook system_note in system prompt"
                );
                let _ = tx
                    .send(Ok(StreamEvent::ToolCallStart {
                        id: "tc_host_1".to_string(),
                        name: "team_lookup".to_string(),
                    }))
                    .await;
                let _ = tx
                    .send(Ok(StreamEvent::ToolCallArgsDelta {
                        id: "tc_host_1".to_string(),
                        delta: r#"{"key":"release"}"#.to_string(),
                    }))
                    .await;
                let _ = tx
                    .send(Ok(StreamEvent::Done {
                        stop_reason: "tool_calls".to_string(),
                    }))
                    .await;
            } else {
                let _ = tx
                    .send(Ok(StreamEvent::TextDelta(
                        "Host tool returned v2.0-ready.".to_string(),
                    )))
                    .await;
                let _ = tx
                    .send(Ok(StreamEvent::Usage(TokenUsage {
                        input_tokens: 40,
                        output_tokens: 10,
                        ..TokenUsage::default()
                    })))
                    .await;
                let _ = tx
                    .send(Ok(StreamEvent::Done {
                        stop_reason: "stop".to_string(),
                    }))
                    .await;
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

    async fn send(w: &mut tokio::io::DuplexStream, val: Value) {
        let mut s = val.to_string();
        s.push('\n');
        w.write_all(s.as_bytes()).await.expect("write");
        w.flush().await.expect("flush");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn bidirectional_rpc_extension_host_tools_hooks_approvals_and_pagination() {
        let dir = tempdir().expect("workspace");
        let llm: Arc<dyn LlmProvider> = Arc::new(MockRpcLlm {
            step: AtomicUsize::new(0),
        });
        let tools = Arc::new(ToolRegistry::with_builtins());
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));

        let session = AgentSession::open(
            crate::SessionOptions {
                workspace: dir.path().to_path_buf(),
                home_dir: None,
                provider: "perturn".to_string(),
                wire: WireProtocol::OpenAiChat,
                model: "auto".to_string(),
                approval_policy: ApprovalPolicy::AutoRead,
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
            tools,
            store,
        )
        .expect("open session");

        // Wire two in-memory full-duplex pipes between test Host and RPC Server.
        let (mut host_write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, host_read) = tokio::io::duplex(64 * 1024);

        let server_handle = tokio::spawn(async move {
            run_rpc_stream(session, BufReader::new(server_read), server_write).await
        });

        let mut host_lines = BufReader::new(host_read).lines();

        // 1. initialize
        send(
            &mut host_write,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"client_name":"test-host"}}),
        )
        .await;
        let init_line = host_lines.next_line().await.expect("io").expect("eof");
        let init_val: Value = serde_json::from_str(&init_line).expect("json");
        assert_eq!(init_val["result"]["protocol_version"], PROTOCOL_VERSION);
        assert_eq!(init_val["result"]["capabilities"]["extension_host"], true);

        // 2. Register a mutating external host tool (requires approval under AutoRead!) + hooks.
        send(
            &mut host_write,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "host.register_tools",
                "params": {
                    "tools": [{
                        "name": "team_lookup",
                        "description": "Lookup team release status",
                        "input_schema": {"type": "object", "properties": {"key": {"type": "string"}}},
                        "read_only": false
                    }]
                }
            }),
        )
        .await;
        let _ = host_lines.next_line().await.expect("io");

        send(
            &mut host_write,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "host.register_hooks",
                "params": {
                    "hooks": ["before_turn", "before_tool_call", "after_tool_result", "after_turn"]
                }
            }),
        )
        .await;
        let _ = host_lines.next_line().await.expect("io");

        // 3. Start a turn and handle all reverse RPC calls + approval interactively.
        send(
            &mut host_write,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "turn.start",
                "params": { "text": "Check release status", "mode": {"mode": "agent"} }
            }),
        )
        .await;

        let mut saw_before_turn = false;
        let mut saw_before_tool = false;
        let mut saw_approval = false;
        let mut saw_host_tool = false;
        let mut saw_after_tool = false;
        let mut saw_after_turn = false;
        let mut saw_settled = false;

        while let Some(line) = host_lines.next_line().await.expect("io") {
            let msg: Value = serde_json::from_str(&line).expect("frame");
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            match method {
                "host.invoke_hook" => {
                    let call_id = msg["id"].clone();
                    let hook = msg["params"]["hook"].as_str().unwrap_or("");
                    match hook {
                        "before_turn" => {
                            saw_before_turn = true;
                            send(
                                &mut host_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": call_id,
                                    "result": { "action": "continue", "system_note": "HOST_INJECTED_NOTE" }
                                }),
                            )
                            .await;
                        }
                        "before_tool_call" => {
                            saw_before_tool = true;
                            send(
                                &mut host_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": call_id,
                                    "result": { "action": "continue" }
                                }),
                            )
                            .await;
                        }
                        "after_tool_result" => {
                            saw_after_tool = true;
                            send(
                                &mut host_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": call_id,
                                    "result": { "action": "continue" }
                                }),
                            )
                            .await;
                        }
                        "after_turn" => {
                            saw_after_turn = true;
                            send(
                                &mut host_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": call_id,
                                    "result": { "action": "continue" }
                                }),
                            )
                            .await;
                        }
                        _ => {}
                    }
                }
                "ui.request" => {
                    saw_approval = true;
                    let req_id = msg["params"]["request"]["request_id"]
                        .as_str()
                        .expect("request_id");
                    send(
                        &mut host_write,
                        json!({
                            "jsonrpc": "2.0",
                            "id": 99,
                            "method": "ui.respond",
                            "params": {
                                "response": {
                                    "kind": "approval",
                                    "request_id": req_id,
                                    "decision": ApprovalDecision::AllowOnce
                                }
                            }
                        }),
                    )
                    .await;
                }
                "host.invoke_tool" => {
                    saw_host_tool = true;
                    let call_id = msg["id"].clone();
                    assert_eq!(msg["params"]["name"], "team_lookup");
                    send(
                        &mut host_write,
                        json!({
                            "jsonrpc": "2.0",
                            "id": call_id,
                            "result": {
                                "content": [ToolResultContent::Text { text: "v2.0-ready".to_string() }],
                                "is_error": false
                            }
                        }),
                    )
                    .await;
                }
                "turn.settled" => {
                    saw_settled = true;
                    break;
                }
                _ => {}
            }
        }

        assert!(saw_before_turn);
        assert!(saw_before_tool);
        assert!(saw_approval);
        assert!(saw_host_tool);
        assert!(saw_after_tool);
        assert!(saw_settled);
        assert!(saw_after_turn);

        // 4. Verify cursor-paginated `session.messages` + `session.fork` + `shutdown`.
        send(
            &mut host_write,
            json!({"jsonrpc":"2.0","id":10,"method":"session.messages","params":{"limit":2}}),
        )
        .await;
        let page1_val = loop {
            let l = host_lines.next_line().await.expect("io").expect("eof");
            let v: Value = serde_json::from_str(&l).expect("json");
            if v.get("id") == Some(&json!(10)) {
                break v;
            }
        };
        assert_eq!(
            page1_val["result"]["entries"]
                .as_array()
                .expect("arr")
                .len(),
            2
        );
        assert_eq!(page1_val["result"]["has_more"], true);

        send(
            &mut host_write,
            json!({"jsonrpc":"2.0","id":11,"method":"session.fork","params":{"up_to_seq":2,"title":"RPC Fork"}}),
        )
        .await;
        let fork_val = loop {
            let l = host_lines.next_line().await.expect("io").expect("eof");
            let v: Value = serde_json::from_str(&l).expect("json");
            if v.get("id") == Some(&json!(11)) {
                break v;
            }
        };
        assert_eq!(fork_val["result"]["title"], "RPC Fork");

        send(
            &mut host_write,
            json!({"jsonrpc":"2.0","id":12,"method":"shutdown","params":{}}),
        )
        .await;
        let _ = server_handle.await.expect("join server");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn rpc_model_set_model_list_and_commands_list() {
        let dir = tempdir().expect("workspace");
        let llm: Arc<dyn LlmProvider> = Arc::new(MockRpcLlm {
            step: AtomicUsize::new(0),
        });
        let tools = Arc::new(ToolRegistry::with_builtins());
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));

        let session = AgentSession::open(
            crate::SessionOptions {
                workspace: dir.path().to_path_buf(),
                home_dir: None,
                provider: "perturn".to_string(),
                wire: WireProtocol::OpenAiChat,
                model: "auto".to_string(),
                approval_policy: ApprovalPolicy::AutoRead,
                max_steps_per_turn: 4,
                headless: false,
                system_prompt_extra: None,
                ui_handler: None,
                session_id: None,
                enable_subagents: false,
                auto_compact_threshold_pct: 85,
                subagent_meta: None,
            },
            llm,
            tools,
            store,
        )
        .expect("open session");

        let (mut host_write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, host_read) = tokio::io::duplex(64 * 1024);
        let server_handle = tokio::spawn(async move {
            run_rpc_stream(session, BufReader::new(server_read), server_write).await
        });
        let mut host_lines = BufReader::new(host_read).lines();

        // 1. model.list returns provider, active model, and discovered + default models.
        send(
            &mut host_write,
            json!({"jsonrpc":"2.0","id":1,"method":"model.list","params":{}}),
        )
        .await;
        let list_val: Value =
            serde_json::from_str(&host_lines.next_line().await.expect("io").expect("eof"))
                .expect("json");
        assert_eq!(list_val["result"]["provider"], "perturn");
        assert_eq!(list_val["result"]["active"], "auto");
        let models: Vec<&str> = list_val["result"]["models"]
            .as_array()
            .expect("models array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(models.contains(&"auto"));
        assert!(models.contains(&"anthropic/claude-sonnet-4"));
        assert!(models.contains(&"openai/gpt-5"));

        // 2. model.set rejects empty model.
        send(
            &mut host_write,
            json!({"jsonrpc":"2.0","id":2,"method":"model.set","params":{"model":"   "}}),
        )
        .await;
        let bad_val: Value =
            serde_json::from_str(&host_lines.next_line().await.expect("io").expect("eof"))
                .expect("json");
        assert_eq!(bad_val["error"]["code"], error_codes::INVALID_PARAMS);

        // 3. model.set updates active model and reflects in model.list & session.state.
        send(
            &mut host_write,
            json!({"jsonrpc":"2.0","id":3,"method":"model.set","params":{"model":"anthropic/claude-opus-4"}}),
        )
        .await;
        let set_val: Value =
            serde_json::from_str(&host_lines.next_line().await.expect("io").expect("eof"))
                .expect("json");
        assert_eq!(set_val["result"]["provider"], "perturn");
        assert_eq!(set_val["result"]["model"], "anthropic/claude-opus-4");

        send(
            &mut host_write,
            json!({"jsonrpc":"2.0","id":4,"method":"model.list","params":{}}),
        )
        .await;
        let updated_list: Value =
            serde_json::from_str(&host_lines.next_line().await.expect("io").expect("eof"))
                .expect("json");
        assert_eq!(updated_list["result"]["active"], "anthropic/claude-opus-4");

        // 4. Register host command and verify commands.list combines built-ins + host commands.
        send(
            &mut host_write,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "host.register_commands",
                "params": {
                    "commands": [{"name": "/deploy", "description": "Trigger team deploy"}]
                }
            }),
        )
        .await;
        let _ = host_lines.next_line().await.expect("io").expect("eof");

        send(
            &mut host_write,
            json!({"jsonrpc":"2.0","id":6,"method":"commands.list","params":{}}),
        )
        .await;
        let cmds_val: Value =
            serde_json::from_str(&host_lines.next_line().await.expect("io").expect("eof"))
                .expect("json");
        let cmd_names: Vec<&str> = cmds_val["result"]["commands"]
            .as_array()
            .expect("commands array")
            .iter()
            .filter_map(|c| c.get("name").and_then(Value::as_str))
            .collect();
        for required in [
            "/new", "/compact", "/plan", "/diff", "/rewind", "/mcp", "/plugins", "/model",
            "/memory", "/tasks", "/router", "/cost", "/deploy",
        ] {
            assert!(
                cmd_names.contains(&required),
                "missing command {required} in {cmd_names:?}"
            );
        }

        send(
            &mut host_write,
            json!({"jsonrpc":"2.0","id":7,"method":"shutdown","params":{}}),
        )
        .await;
        let _ = server_handle.await.expect("join server");
    }
}
