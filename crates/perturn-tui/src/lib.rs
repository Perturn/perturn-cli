//! Interactive `ratatui` + `crossterm` terminal UI for `perturn-cli`.
//!
//! Features:
//! - Branded Perturn startup header & live status footer (mode, model, git branch, context bar, cost)
//! - Streaming Markdown with `syntect` syntax highlighting
//! - Collapsible thinking blocks (`Ctrl+T`) and tool call cards with colored inline diffs (`Ctrl+O`)
//! - Modal interactive overlays for tool approvals, `ask_user` selects/inputs, and `/resume`
//! - Multi-line composer with history, `/` slash autocomplete, `@` file picker, `!` shell escape,
//!   and native pure-Rust image attachment resizing

pub mod app;
pub mod clipboard;
pub mod composer;
pub mod diff_view;
pub mod graphics;
pub mod graphs;
pub mod images;
pub mod logo;
pub mod markdown;
pub mod paste_image;
pub mod render;
pub mod theme;

use std::fmt::Write as _;
use std::io::{self, Stdout};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt as _;
use perturn_core::{
    AgentSession, CheckpointRecord, StatuslineContext, create_isolated_worktree,
    diff_worktree_full, format_budget_report, list_worktrees, merge_worktree_into_main,
    prune_perturn_worktrees, remove_worktree, render_statusline, resolve_worktree_target,
};
use perturn_mcp::{McpManager, McpServerSnapshot};
use perturn_plugins::{PluginManager, PluginSlashCommand, PluginSnapshot};
use perturn_protocol::{
    AgentEvent, ContentBlock, Message, NotifyLevel, TurnMode, UiRequest, UiResponse,
};
use perturn_session::{SessionSummary, SqliteSessionStore};
use perturn_tools::{BackgroundTaskManager, SandboxMode, UiPromptHandler};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use thiserror::Error;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub use app::{
    ActiveOverlay, ActiveStreamStep, AppAction, AppInit, McpAppCommand, PluginAppCommand,
    ToolCardStatus, TranscriptEntry, TuiApp, WorktreeAppCommand,
};
pub use graphics::{GraphicsPreference, TerminalGraphicsProtocol, detect_graphics_protocol};
pub use theme::{Theme, ThemeKind};

/// Options controlling the interactive terminal UI.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct TuiOptions {
    pub show_thinking: bool,
    pub expand_tools: bool,
    pub compact_header: bool,
    pub skip_startup_animation: bool,
    pub theme: ThemeKind,
    pub graphics_protocol: TerminalGraphicsProtocol,
    pub statusline_command: Option<String>,
}

impl Default for TuiOptions {
    fn default() -> Self {
        Self {
            show_thinking: false,
            expand_tools: true,
            compact_header: false,
            skip_startup_animation: false,
            theme: ThemeKind::Dark,
            graphics_protocol: detect_graphics_protocol(),
            statusline_command: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum TuiError {
    #[error("terminal I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("image error: {0}")]
    Image(String),
    #[error("core error: {0}")]
    Core(#[from] perturn_core::CoreError),
    #[error("session error: {0}")]
    Session(#[from] perturn_session::SessionError),
}

/// Interactive prompt envelope routed from [`TuiUiBridge`] into the TUI event loop.
pub struct IncomingUiPrompt {
    pub request: UiRequest,
    pub responder: oneshot::Sender<Option<UiResponse>>,
}

/// Async [`UiPromptHandler`] bridging core approval / `ask_user` prompts to the `ratatui` modal layer.
pub struct TuiUiBridge {
    tx: mpsc::UnboundedSender<IncomingUiPrompt>,
}

impl TuiUiBridge {
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<IncomingUiPrompt>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }
}

#[async_trait]
impl UiPromptHandler for TuiUiBridge {
    async fn prompt(&self, request: UiRequest) -> Option<UiResponse> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(IncomingUiPrompt {
                request,
                responder: resp_tx,
            })
            .ok()?;
        resp_rx.await.ok().flatten()
    }
}

enum WorkerCommand {
    RunTurn {
        blocks: Vec<ContentBlock>,
        mode: TurnMode,
        cancel: CancellationToken,
    },
    SwitchModel(String),
    SetEffort(Option<perturn_protocol::ReasoningEffort>),
    SetSandbox(SandboxMode),
    RefreshModels,
    NewSession,
    ForkSession(Option<String>),
    ExportSession(Option<String>),
    InvokeSkill {
        name: String,
        args: String,
        mode: TurnMode,
        cancel: CancellationToken,
    },
    SwitchSession(Uuid),
    Compact {
        cancel: CancellationToken,
    },
    ContextBudget(TurnMode),
    ListCheckpoints,
    RewindCheckpoint(String),
    ListMemories,
    Shutdown,
}

enum WorkerNotice {
    SessionChanged {
        session_id: Uuid,
        messages: Vec<Message>,
        note: String,
    },
    CompactFinished(Result<Option<(usize, usize)>, String>),
    ContextReport(String),
    ModelsLoaded(Vec<String>),
    SessionsList {
        for_resume: bool,
        sessions: Vec<SessionSummary>,
    },
    SubagentLoaded {
        id: Uuid,
        label: String,
        messages: Vec<Message>,
    },
    ShellFinished {
        command: String,
        output: String,
        exit_code: Option<i32>,
    },
    McpUpdated {
        open_modal: bool,
        servers: Vec<McpServerSnapshot>,
        perturn_proxy_enabled: bool,
        message: Option<String>,
        is_error: bool,
    },
    PluginsUpdated {
        open_modal: bool,
        plugins: Vec<PluginSnapshot>,
        commands: Vec<PluginSlashCommand>,
        message: Option<String>,
        is_error: bool,
    },
    CheckpointsList(Vec<CheckpointRecord>),
    RewindCompleted {
        messages: Vec<Message>,
        note: String,
    },
    StatuslineUpdated {
        generation: u64,
        text: Option<String>,
    },
    InfoMessage(String),
    Error(String),
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self, TuiError> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            Hide
        )?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;
        terminal.clear()?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            Show,
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableBracketedPaste
        );
        let _ = self.terminal.show_cursor();
    }
}

/// Launches the full interactive `ratatui` TUI bound to `session`, `store`, `mcp`, `plugins`,
/// `bg_tasks`, and `ui_rx`.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub async fn run_tui(
    mut session: AgentSession,
    store: Arc<SqliteSessionStore>,
    mcp: Arc<McpManager>,
    plugins: Arc<std::sync::Mutex<PluginManager>>,
    bg_tasks: Arc<BackgroundTaskManager>,
    mut ui_rx: mpsc::UnboundedReceiver<IncomingUiPrompt>,
    turn_mode: TurnMode,
    options: TuiOptions,
) -> Result<(), TuiError> {
    let steer_handle = session.steer_handle();
    let workspace = session.workspace().to_path_buf();
    let statusline_cmd = options.statusline_command.clone();
    let initial_sandbox = session.sandbox_mode();
    let mut app = TuiApp::new(AppInit {
        session_id: session.session_id(),
        provider: session.provider().to_string(),
        model: session.model().to_string(),
        workspace: workspace.clone(),
        turn_mode,
        options,
        initial_messages: session.messages().to_vec(),
    });
    app.reasoning_effort = session.reasoning_effort();
    app.sandbox_mode = initial_sandbox;
    app.available_skills.clone_from(&session.rules().skills);
    if let Ok(guard) = plugins.lock() {
        app.plugin_commands = guard.commands();
    }

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<WorkerCommand>();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (notice_tx, mut notice_rx) = mpsc::unbounded_channel::<WorkerNotice>();

    let worker_notice_tx = notice_tx.clone();
    let worker = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                WorkerCommand::RunTurn {
                    blocks,
                    mode,
                    cancel,
                } => {
                    let _ = session
                        .run_turn_with_blocks(blocks, mode, cancel, &ev_tx)
                        .await;
                }
                WorkerCommand::SwitchModel(model) => {
                    session.set_model(model);
                }
                WorkerCommand::SetEffort(effort) => {
                    session.set_reasoning_effort(effort);
                }
                WorkerCommand::SetSandbox(mode) => {
                    session.set_sandbox_mode(mode);
                }
                WorkerCommand::RefreshModels => {
                    let models = session.list_models().await;
                    let _ = worker_notice_tx.send(WorkerNotice::ModelsLoaded(models));
                }
                WorkerCommand::NewSession => match session.new_session() {
                    Ok(id) => {
                        let _ = worker_notice_tx.send(WorkerNotice::SessionChanged {
                            session_id: id,
                            messages: Vec::new(),
                            note: format!("Started new session #{}.", &id.to_string()[..8]),
                        });
                    }
                    Err(e) => {
                        let _ = worker_notice_tx.send(WorkerNotice::Error(e.to_string()));
                    }
                },
                WorkerCommand::ForkSession(title) => {
                    match session.fork_current_session(title.as_deref()) {
                        Ok(forked) => {
                            let _ = worker_notice_tx.send(WorkerNotice::SessionChanged {
                                session_id: forked.id,
                                messages: session.messages().to_vec(),
                                note: format!(
                                    "✓ Forked session to #{} ({}).",
                                    &forked.id.to_string()[..8],
                                    forked.title
                                ),
                            });
                        }
                        Err(e) => {
                            let _ = worker_notice_tx
                                .send(WorkerNotice::Error(format!("Fork failed: {e}")));
                        }
                    }
                }
                WorkerCommand::ExportSession(path_arg) => {
                    let md = session.export_markdown();
                    let short_id = &session.session_id().to_string()[..8];
                    let target = path_arg.map_or_else(
                        || {
                            session
                                .workspace()
                                .join(format!("perturn-session-{short_id}.md"))
                        },
                        |raw| {
                            let p = std::path::PathBuf::from(&raw);
                            if p.is_absolute() {
                                p
                            } else {
                                session.workspace().join(p)
                            }
                        },
                    );
                    match std::fs::write(&target, md) {
                        Ok(()) => {
                            let _ = worker_notice_tx.send(WorkerNotice::InfoMessage(format!(
                                "✓ Exported session transcript to {}",
                                target.display()
                            )));
                        }
                        Err(e) => {
                            let _ = worker_notice_tx
                                .send(WorkerNotice::Error(format!("Export failed: {e}")));
                        }
                    }
                }
                WorkerCommand::InvokeSkill {
                    name,
                    args,
                    mode,
                    cancel,
                } => match session.rules().load_skill_body(&name) {
                    Ok(body) => {
                        let prompt = if args.trim().is_empty() {
                            format!("Follow this skill (`{name}`):\n\n{body}")
                        } else {
                            format!(
                                "Follow this skill (`{name}`):\n\n{body}\n\nUser request: {args}"
                            )
                        };
                        let _ = session
                            .run_turn_with_blocks(
                                vec![ContentBlock::Text { text: prompt }],
                                mode,
                                cancel,
                                &ev_tx,
                            )
                            .await;
                    }
                    Err(e) => {
                        let _ = ev_tx.send(AgentEvent::Error {
                            message: format!("Failed to load skill '{name}': {e}"),
                            retryable: false,
                        });
                    }
                },
                WorkerCommand::SwitchSession(id) => match session.switch_session(id) {
                    Ok(()) => {
                        let _ = worker_notice_tx.send(WorkerNotice::SessionChanged {
                            session_id: id,
                            messages: session.messages().to_vec(),
                            note: format!("Resumed session #{}.", &id.to_string()[..8]),
                        });
                    }
                    Err(e) => {
                        let _ = worker_notice_tx.send(WorkerNotice::Error(e.to_string()));
                    }
                },
                WorkerCommand::Compact { cancel } => {
                    let res = session
                        .compact_history(cancel)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = worker_notice_tx.send(WorkerNotice::CompactFinished(res));
                }
                WorkerCommand::ContextBudget(mode) => {
                    let budget = session.context_budget(&mode);
                    let mut report = format_budget_report(&budget);
                    let rules = session.rules();
                    let _ = write!(
                        report,
                        "\n  loaded rules: {} always, {}/{} path-scoped, {} skills",
                        rules.always_rules.len(),
                        rules.active_path_rule_count(),
                        rules.path_rules.len(),
                        rules.skills.len()
                    );
                    let _ = worker_notice_tx.send(WorkerNotice::ContextReport(report));
                }
                WorkerCommand::ListCheckpoints => {
                    let cps = session.checkpoints();
                    let _ = worker_notice_tx.send(WorkerNotice::CheckpointsList(cps));
                }
                WorkerCommand::RewindCheckpoint(id) => match session.rewind_to(&id, true, true) {
                    Ok((file_rep, msg_count)) => {
                        let restored = file_rep.as_ref().map_or(0, |r| r.restored_files.len());
                        let removed = file_rep.as_ref().map_or(0, |r| r.removed_files.len());
                        let msgs = msg_count.unwrap_or_else(|| session.messages().len());
                        let _ = worker_notice_tx.send(WorkerNotice::RewindCompleted {
                            messages: session.messages().to_vec(),
                            note: format!(
                                "✓ Rewound to checkpoint {} ({restored} file(s) restored, {removed} new file(s) removed, {msgs} messages).",
                                &id[..8.min(id.len())]
                            ),
                        });
                    }
                    Err(err) => {
                        let _ = worker_notice_tx
                            .send(WorkerNotice::Error(format!("Rewind failed: {err}")));
                    }
                },
                WorkerCommand::ListMemories => {
                    let entries = session.memory_store().list_memories();
                    if entries.is_empty() {
                        let _ = worker_notice_tx.send(WorkerNotice::InfoMessage(
                            "No saved memories yet. Ask Perturn to remember preferences or project facts (uses `memory_save`).".to_string(),
                        ));
                    } else {
                        let mut lines = vec![format!("Persisted memories ({}):", entries.len())];
                        for m in entries {
                            lines.push(format!(
                                "  [{}] {} ({}) — {}",
                                m.scope.as_str(),
                                m.name,
                                m.kind.as_str(),
                                m.description
                            ));
                        }
                        let _ = worker_notice_tx.send(WorkerNotice::InfoMessage(lines.join("\n")));
                    }
                }
                WorkerCommand::Shutdown => {
                    session.notify_stop("tui_exit").await;
                    break;
                }
            }
        }
    });

    // Fetch live provider/team models in the background right away for `/model` autocomplete.
    let _ = cmd_tx.send(WorkerCommand::RefreshModels);
    let mut statusline_gen: u64 = 0;
    let mut statusline_task: Option<tokio::task::JoinHandle<()>> = None;
    spawn_statusline_refresh(
        statusline_cmd.as_deref(),
        &app,
        &workspace,
        &notice_tx,
        &mut statusline_gen,
        &mut statusline_task,
    );

    let mut guard = TerminalGuard::enter()?;
    let mut term_events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(40));
    let mut active_cancel: Option<CancellationToken> = None;

    while !app.should_quit {
        guard.terminal.draw(|frame| render::render(frame, &app))?;

        tokio::select! {
            _ = tick.tick() => {
                app.tick_animation();
            }
            Some(ev) = ev_rx.recv() => {
                let settled_cleanly = matches!(ev, AgentEvent::TurnSettled { aborted: false, .. });
                if matches!(ev, AgentEvent::TurnSettled { .. } | AgentEvent::Error { .. }) {
                    active_cancel = None;
                    if settled_cleanly {
                        paste_image::send_terminal_notification("Perturn", "Turn finished");
                    }
                }
                app.apply_agent_event(ev);
                if settled_cleanly {
                    spawn_statusline_refresh(
                        statusline_cmd.as_deref(),
                        &app,
                        &workspace,
                        &notice_tx,
                        &mut statusline_gen,
                        &mut statusline_task,
                    );
                }
                if settled_cleanly && let Some(next_action) = app.take_next_followup_action() {
                    dispatch_action(
                        next_action,
                        &app.turn_mode,
                        &cmd_tx,
                        &steer_handle,
                        &mut active_cancel,
                        &store,
                        &mcp,
                        &plugins,
                        &bg_tasks,
                        &workspace,
                        &notice_tx,
                    );
                }
            }
            Some(prompt) = ui_rx.recv() => {
                if let UiRequest::Approval { ref title, .. } = prompt.request {
                    paste_image::send_terminal_notification("Perturn Approval", title);
                }
                app.open_ui_prompt(prompt.request, prompt.responder);
            }
            Some(notice) = notice_rx.recv() => {
                let session_changed = apply_worker_notice(&mut app, notice, statusline_gen);
                if session_changed {
                    if let Some(prev) = statusline_task.take() {
                        prev.abort();
                    }
                    statusline_gen = statusline_gen.wrapping_add(1);
                    if !app.is_working {
                        spawn_statusline_refresh(
                            statusline_cmd.as_deref(),
                            &app,
                            &workspace,
                            &notice_tx,
                            &mut statusline_gen,
                            &mut statusline_task,
                        );
                    }
                }
            }
            maybe_term = term_events.next() => {
                let Some(Ok(event)) = maybe_term else {
                    break;
                };
                match event {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        let prev_mode = app.turn_mode.clone();
                        let prev_model = app.model.clone();
                        let prev_effort = app.reasoning_effort;
                        let prev_sandbox = app.sandbox_mode;
                        let actions = app.handle_key(key);
                        let statusline_dirty = app.turn_mode != prev_mode
                            || app.model != prev_model
                            || app.reasoning_effort != prev_effort
                            || app.sandbox_mode != prev_sandbox;
                        for action in actions {
                            match action {
                                AppAction::CopySelection { start, end } => {
                                    let text = clipboard::extract_selection_text(
                                        guard.terminal.current_buffer_mut(),
                                        start,
                                        end,
                                    );
                                    if !text.is_empty() {
                                        clipboard::copy_to_clipboard(&text);
                                        app.set_toast(format!(
                                            "✓ Copied {} chars",
                                            text.chars().count()
                                        ));
                                    }
                                }
                                AppAction::PasteClipboardImage => {
                                    if let Some(img) = paste_image::read_clipboard_image() {
                                        let label =
                                            format!("✓ Pasted {} ({}x{})", img.label, img.width, img.height);
                                        app.attached_images.push(img);
                                        app.set_toast(label);
                                    } else {
                                        app.set_toast("No image in clipboard");
                                    }
                                }
                                AppAction::OpenExternalEditor => {
                                    let initial = app.composer.text();
                                    let _ = disable_raw_mode();
                                    let _ = execute!(
                                        guard.terminal.backend_mut(),
                                        Show,
                                        LeaveAlternateScreen,
                                        DisableMouseCapture
                                    );
                                    let edited = paste_image::open_external_editor(&initial);
                                    let _ = enable_raw_mode();
                                    let _ = execute!(
                                        guard.terminal.backend_mut(),
                                        EnterAlternateScreen,
                                        EnableMouseCapture,
                                        Hide
                                    );
                                    let _ = guard.terminal.clear();
                                    match edited {
                                        Ok(Some(text)) => app.composer.set_text(&text),
                                        Ok(None) => {}
                                        Err(e) => app.push_notice(
                                            NotifyLevel::Warning,
                                            format!("External editor failed: {e}"),
                                        ),
                                    }
                                }
                                other => {
                                    dispatch_action(
                                        other,
                                        &app.turn_mode,
                                        &cmd_tx,
                                        &steer_handle,
                                        &mut active_cancel,
                                        &store,
                                        &mcp,
                                        &plugins,
                                        &bg_tasks,
                                        &workspace,
                                        &notice_tx,
                                    );
                                }
                            }
                        }
                        if statusline_dirty && !app.is_working {
                            spawn_statusline_refresh(
                                statusline_cmd.as_deref(),
                                &app,
                                &workspace,
                                &notice_tx,
                                &mut statusline_gen,
                                &mut statusline_task,
                            );
                        }
                    }
                    Event::Paste(text) => {
                        if app.overlay.is_none() {
                            app.composer.insert_str(&text);
                        }
                    }
                    Event::Mouse(mouse) => {
                        let actions = app.handle_mouse(mouse);
                        for action in actions {
                            if let AppAction::CopySelection { start, end } = action {
                                let text = clipboard::extract_selection_text(
                                    guard.terminal.current_buffer_mut(),
                                    start,
                                    end,
                                );
                                if !text.is_empty() {
                                    clipboard::copy_to_clipboard(&text);
                                    app.set_toast(format!(
                                        "✓ Copied {} chars",
                                        text.chars().count()
                                    ));
                                }
                            }
                        }
                    }
                    Event::Resize(_, _) | Event::Key(_) | Event::FocusGained | Event::FocusLost => {}
                }
            }
        }
    }

    if let Some(task) = statusline_task.take() {
        task.abort();
    }
    if let Some(cancel) = active_cancel.take() {
        cancel.cancel();
    }
    let _ = cmd_tx.send(WorkerCommand::Shutdown);
    drop(guard);
    let _ = worker.await;
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn apply_worker_notice(app: &mut TuiApp, notice: WorkerNotice, statusline_gen: u64) -> bool {
    match notice {
        WorkerNotice::SessionChanged {
            session_id,
            messages,
            note,
        } => {
            app.session_id = session_id;
            app.custom_statusline = None;
            app.load_history_messages(&messages);
            app.push_notice(NotifyLevel::Info, note);
            return true;
        }
        WorkerNotice::CompactFinished(Ok(Some((before, after)))) => {
            app.is_working = false;
            app.set_toast(format!("✓ Compacted {before}->{after} msgs"));
            app.push_notice(
                NotifyLevel::Info,
                format!("✓ Compacted conversation history ({before} -> {after} messages)."),
            );
        }
        WorkerNotice::CompactFinished(Ok(None)) => {
            app.is_working = false;
            app.set_toast("✓ History already compact");
            app.push_notice(
                NotifyLevel::Info,
                "✓ Conversation history is already compact (<= 5 messages); nothing to summarize.",
            );
        }
        WorkerNotice::CompactFinished(Err(err)) => {
            app.is_working = false;
            app.set_toast("✗ Compact failed");
            app.push_notice(NotifyLevel::Error, format!("Compaction failed: {err}"));
        }
        WorkerNotice::ContextReport(report) => {
            app.push_notice(NotifyLevel::Info, report);
        }
        WorkerNotice::ModelsLoaded(models) => {
            app.set_available_models(models);
        }
        WorkerNotice::SubagentLoaded {
            id,
            label,
            messages,
        } => {
            app.open_subagent_view(id, label, &messages);
        }
        WorkerNotice::SessionsList {
            for_resume,
            sessions,
        } => {
            if for_resume {
                app.open_resume_picker(&sessions);
            } else if sessions.is_empty() {
                app.push_notice(NotifyLevel::Info, "No saved sessions yet.");
            } else {
                let list: Vec<String> = sessions
                    .iter()
                    .map(|s| format!("  {}  [{}]  {}", &s.id.to_string()[..8], s.model, s.title))
                    .collect();
                app.push_notice(
                    NotifyLevel::Info,
                    format!("Recent sessions:\n{}", list.join("\n")),
                );
            }
        }
        WorkerNotice::ShellFinished {
            command,
            output,
            exit_code,
        } => {
            app.push_shell_escape(command, output, exit_code);
        }
        WorkerNotice::McpUpdated {
            open_modal,
            servers,
            perturn_proxy_enabled,
            message,
            is_error,
        } => {
            app.open_or_refresh_mcp_manager(servers, perturn_proxy_enabled, open_modal);
            if let Some(msg) = message {
                let first_line = msg.lines().next().unwrap_or(&msg).to_string();
                if first_line.len() <= 48 {
                    app.set_toast(first_line);
                }
                if !open_modal || is_error || app.overlay.is_none() {
                    app.push_notice(
                        if is_error {
                            NotifyLevel::Error
                        } else {
                            NotifyLevel::Info
                        },
                        msg,
                    );
                }
            }
        }
        WorkerNotice::PluginsUpdated {
            open_modal,
            plugins,
            commands,
            message,
            is_error,
        } => {
            app.plugin_commands = commands;
            app.open_or_refresh_plugin_manager(plugins, open_modal);
            if let Some(msg) = message {
                let first_line = msg.lines().next().unwrap_or(&msg).to_string();
                if first_line.len() <= 48 {
                    app.set_toast(first_line);
                }
                if !open_modal || is_error || app.overlay.is_none() {
                    app.push_notice(
                        if is_error {
                            NotifyLevel::Error
                        } else {
                            NotifyLevel::Info
                        },
                        msg,
                    );
                }
            }
        }
        WorkerNotice::CheckpointsList(cps) => {
            app.open_rewind_picker(&cps);
        }
        WorkerNotice::RewindCompleted { messages, note } => {
            app.load_history_messages(&messages);
            app.set_toast("✓ Rewound checkpoint");
            app.push_notice(NotifyLevel::Info, note);
        }
        WorkerNotice::StatuslineUpdated { generation, text } => {
            if generation == statusline_gen {
                app.custom_statusline = text;
            }
        }
        WorkerNotice::InfoMessage(msg) => {
            app.push_notice(NotifyLevel::Info, msg);
        }
        WorkerNotice::Error(msg) => {
            app.push_notice(NotifyLevel::Error, msg);
        }
    }
    false
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn dispatch_action(
    action: AppAction,
    turn_mode: &TurnMode,
    cmd_tx: &mpsc::UnboundedSender<WorkerCommand>,
    steer_handle: &Arc<std::sync::Mutex<Vec<String>>>,
    active_cancel: &mut Option<CancellationToken>,
    store: &Arc<SqliteSessionStore>,
    mcp: &Arc<McpManager>,
    plugins: &Arc<std::sync::Mutex<PluginManager>>,
    bg_tasks: &Arc<BackgroundTaskManager>,
    workspace: &Path,
    notice_tx: &mpsc::UnboundedSender<WorkerNotice>,
) {
    match action {
        AppAction::SubmitTurn { blocks, mode } => {
            let cancel = CancellationToken::new();
            *active_cancel = Some(cancel.clone());
            let _ = cmd_tx.send(WorkerCommand::RunTurn {
                blocks,
                mode,
                cancel,
            });
        }
        AppAction::Steer(msg) => {
            if let Ok(mut q) = steer_handle.lock() {
                q.push(msg);
            }
        }
        AppAction::AbortTurn => {
            if let Some(cancel) = active_cancel.as_ref() {
                cancel.cancel();
            }
        }
        AppAction::SwitchModel(model) => {
            let _ = cmd_tx.send(WorkerCommand::SwitchModel(model));
        }
        AppAction::SetEffort(effort) => {
            let _ = cmd_tx.send(WorkerCommand::SetEffort(effort));
        }
        AppAction::SetSandbox(mode) => {
            let _ = cmd_tx.send(WorkerCommand::SetSandbox(mode));
        }
        AppAction::RefreshModels => {
            let _ = cmd_tx.send(WorkerCommand::RefreshModels);
        }
        AppAction::NewSession => {
            let _ = cmd_tx.send(WorkerCommand::NewSession);
        }
        AppAction::ForkSession(title) => {
            let _ = cmd_tx.send(WorkerCommand::ForkSession(title));
        }
        AppAction::ExportSession(path) => {
            let _ = cmd_tx.send(WorkerCommand::ExportSession(path));
        }
        AppAction::InvokeSkill { name, args } => {
            let cancel = CancellationToken::new();
            *active_cancel = Some(cancel.clone());
            let _ = cmd_tx.send(WorkerCommand::InvokeSkill {
                name,
                args,
                mode: turn_mode.clone(),
                cancel,
            });
        }
        AppAction::RequestResumeList => {
            let sessions = store.list_sessions(None, 15).unwrap_or_default();
            let _ = notice_tx.send(WorkerNotice::SessionsList {
                for_resume: true,
                sessions,
            });
        }
        AppAction::RequestSessionsList => {
            let sessions = store.list_sessions(None, 15).unwrap_or_default();
            let _ = notice_tx.send(WorkerNotice::SessionsList {
                for_resume: false,
                sessions,
            });
        }
        AppAction::SwitchSession(id) => {
            let _ = cmd_tx.send(WorkerCommand::SwitchSession(id));
        }
        AppAction::InspectSubagent { id, label } => {
            let messages = store
                .list_entries(id, None, None)
                .map(|entries| entries.into_iter().map(|e| e.message).collect())
                .unwrap_or_default();
            let _ = notice_tx.send(WorkerNotice::SubagentLoaded {
                id,
                label,
                messages,
            });
        }
        AppAction::CompactSession => {
            let cancel = CancellationToken::new();
            *active_cancel = Some(cancel.clone());
            let _ = cmd_tx.send(WorkerCommand::Compact { cancel });
        }
        AppAction::RequestContextBudget => {
            let _ = cmd_tx.send(WorkerCommand::ContextBudget(turn_mode.clone()));
        }
        AppAction::RunShellEscape(command) => {
            let cwd = workspace.to_path_buf();
            let tx = notice_tx.clone();
            tokio::spawn(async move {
                let (output, exit_code) = run_local_shell(&command, &cwd).await;
                let _ = tx.send(WorkerNotice::ShellFinished {
                    command,
                    output,
                    exit_code,
                });
            });
        }
        AppAction::Mcp(mcp_cmd) => {
            let mgr = Arc::clone(mcp);
            let plugs = Arc::clone(plugins);
            let tx = notice_tx.clone();
            tokio::spawn(async move {
                let is_trust = matches!(mcp_cmd, McpAppCommand::TrustWorkspace);
                let notice = execute_mcp_app_command(&mgr, mcp_cmd).await;
                let _ = tx.send(notice);
                if is_trust && let Ok(mut pm) = plugs.lock() {
                    pm.reload();
                    let _ = tx.send(WorkerNotice::PluginsUpdated {
                        open_modal: false,
                        plugins: pm.snapshot(),
                        commands: pm.commands(),
                        message: None,
                        is_error: false,
                    });
                }
            });
        }
        AppAction::Worktree(wt_cmd) => {
            let ws = workspace.to_path_buf();
            let tx = notice_tx.clone();
            tokio::spawn(async move {
                let notice =
                    tokio::task::spawn_blocking(move || handle_worktree_app_command(&ws, wt_cmd))
                        .await
                        .unwrap_or_else(|e| {
                            WorkerNotice::Error(format!("worktree task failed: {e}"))
                        });
                let _ = tx.send(notice);
            });
        }
        AppAction::Plugins(pcmd) => {
            let plugs = Arc::clone(plugins);
            let tx = notice_tx.clone();
            tokio::spawn(async move {
                let notice = execute_plugin_app_command(&plugs, pcmd);
                let _ = tx.send(notice);
            });
        }
        AppAction::RequestRewindList => {
            let _ = cmd_tx.send(WorkerCommand::ListCheckpoints);
        }
        AppAction::RewindCheckpoint(id) => {
            let _ = cmd_tx.send(WorkerCommand::RewindCheckpoint(id));
        }
        AppAction::RequestMemoryList => {
            let _ = cmd_tx.send(WorkerCommand::ListMemories);
        }
        AppAction::RequestTasksList => {
            let tasks = bg_tasks.list();
            let msg = if tasks.is_empty() {
                "No background tasks running.".to_string()
            } else {
                let mut lines = vec![format!("Background tasks ({}):", tasks.len())];
                for t in tasks {
                    lines.push(format!("  {}  [{:?}]  {}", t.id, t.status, t.command));
                }
                lines.join("\n")
            };
            let _ = notice_tx.send(WorkerNotice::InfoMessage(msg));
        }
        AppAction::KillBackgroundTask(id) => {
            let msg = if bg_tasks.kill(&id) {
                format!("✓ Stopped background task '{id}'.")
            } else {
                format!("Background task '{id}' not found or already exited.")
            };
            let _ = notice_tx.send(WorkerNotice::InfoMessage(msg));
        }
        AppAction::RequestDiff => {
            let cwd = workspace.to_path_buf();
            let tx = notice_tx.clone();
            tokio::spawn(async move {
                let notice = match diff_view::collect_workspace_diff(&cwd) {
                    Ok(summary) => {
                        WorkerNotice::InfoMessage(diff_view::format_workspace_diff(&summary))
                    }
                    Err(e) => WorkerNotice::Error(format!("git diff failed: {e}")),
                };
                let _ = tx.send(notice);
            });
        }
        AppAction::CopySelection { .. }
        | AppAction::PasteClipboardImage
        | AppAction::OpenExternalEditor => {}
        AppAction::Quit => {
            if let Some(cancel) = active_cancel.as_ref() {
                cancel.cancel();
            }
            let _ = cmd_tx.send(WorkerCommand::Shutdown);
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn execute_mcp_app_command(mgr: &McpManager, cmd: McpAppCommand) -> WorkerNotice {
    let mut open_modal = false;
    let mut message: Option<String> = None;
    let mut is_error = false;

    match cmd {
        McpAppCommand::OpenManager => {
            open_modal = true;
        }
        McpAppCommand::List => {
            let servers = mgr.snapshot();
            let proxy_state = if mgr.perturn_proxy_enabled() {
                "enabled"
            } else {
                "disabled"
            };
            if servers.is_empty() {
                message = Some(format!(
                    "No MCP servers configured (Perturn MCP proxy: {proxy_state}). Use `/mcp` or `/mcp add <name> --url <url>` to add one."
                ));
            } else {
                let mut lines = vec![format!("MCP servers (Perturn proxy: {proxy_state}):")];
                for srv in &servers {
                    let status = if srv.connected {
                        "connected"
                    } else {
                        "offline"
                    };
                    let err = srv
                        .error
                        .as_deref()
                        .map(|e| format!(" — {e}"))
                        .unwrap_or_default();
                    lines.push(format!(
                        "  {} [{}] ({status}, {} tools) {}{err}",
                        srv.name,
                        srv.scope,
                        srv.tools.len(),
                        srv.transport_label
                    ));
                }
                message = Some(lines.join("\n"));
            }
        }
        McpAppCommand::Add {
            name,
            config,
            project,
        } => match mgr.add_server(&name, config, project).await {
            Ok(report) => {
                let err_tail = if report.errors.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", report.errors.join("; "))
                };
                message = Some(format!(
                    "✓ Added MCP server '{name}'. Connected: {}, cataloged {} tools.{err_tail}",
                    report.connected_servers.len(),
                    report.tools_cataloged
                ));
            }
            Err(err) => {
                is_error = true;
                message = Some(format!("Failed to add MCP server '{name}': {err}"));
            }
        },
        McpAppCommand::Remove { name, project } => match mgr.remove_server(&name, project).await {
            Ok(true) => {
                message = Some(format!(
                    "✓ Removed MCP server '{name}' and cleared its credentials."
                ));
            }
            Ok(false) => {
                is_error = true;
                message = Some(format!("MCP server '{name}' not found."));
            }
            Err(err) => {
                is_error = true;
                message = Some(format!("Failed to remove MCP server '{name}': {err}"));
            }
        },
        McpAppCommand::Authenticate { name, bearer_token } => {
            match mgr
                .authenticate_server(&name, bearer_token.as_deref(), true)
                .await
            {
                Ok(out) => {
                    message = Some(out.message);
                }
                Err(err) => {
                    is_error = true;
                    message = Some(format!("MCP auth failed for '{name}': {err}"));
                }
            }
        }
        McpAppCommand::ShowTools { server } => {
            let servers = mgr.snapshot();
            let mut lines = Vec::new();
            for srv in &servers {
                if let Some(filter) = &server
                    && !srv.name.eq_ignore_ascii_case(filter)
                {
                    continue;
                }
                lines.push(format!("{} ({} tools):", srv.name, srv.tools.len()));
                for t in &srv.tools {
                    let active = if t.active { " active" } else { "" };
                    let short_pin = &t.pin_hash[..8.min(t.pin_hash.len())];
                    lines.push(format!(
                        "  [{}] {} (sha256:{short_pin}{active}) — {}",
                        t.policy.as_str(),
                        t.qualified_name,
                        t.description.lines().next().unwrap_or("")
                    ));
                }
            }
            if lines.is_empty() {
                message = Some("No discovered MCP tools match that filter.".to_string());
            } else {
                message = Some(lines.join("\n"));
            }
        }
        McpAppCommand::Approve { target, policy } => match mgr.approve_target(&target, policy) {
            Ok(count) => {
                message = Some(format!(
                    "✓ Updated {count} MCP tool(s) matching '{target}' -> {} (SHA-256 pinned).",
                    policy.as_str()
                ));
            }
            Err(err) => {
                is_error = true;
                message = Some(format!("MCP approve failed: {err}"));
            }
        },
        McpAppCommand::ActivateTool { qualified_name } => {
            match mgr.activate_tool(&qualified_name) {
                Ok(true) => {
                    message = Some(format!(
                        "✓ Activated tool '{qualified_name}' for this session."
                    ));
                }
                Ok(false) => {
                    is_error = true;
                    message = Some(format!(
                        "Tool '{qualified_name}' is not in the approved catalog (approve/re-pin it first)."
                    ));
                }
                Err(err) => {
                    is_error = true;
                    message = Some(err.to_string());
                }
            }
        }
        McpAppCommand::SetProxy(setting) => match setting {
            None => {
                let enabled = mgr.perturn_proxy_enabled();
                let proxy = mgr.snapshot().into_iter().find(|s| s.is_perturn_proxy);
                let detail = match proxy {
                    Some(s) if s.connected => {
                        format!("connected ({}, {} tools)", s.transport_label, s.tools.len())
                    }
                    Some(s) => format!(
                        "disconnected ({} — {})",
                        s.transport_label,
                        s.error.as_deref().unwrap_or("offline")
                    ),
                    None => "not signed in to a Perturn team (`perturn login`)".to_string(),
                };
                message = Some(format!(
                    "Perturn MCP Proxy: {} ({detail})",
                    if enabled { "ON" } else { "OFF" }
                ));
            }
            Some(enabled) => match mgr.set_perturn_proxy(enabled).await {
                Ok(report) => {
                    message = Some(format!(
                        "✓ Perturn MCP Proxy {} ({} server(s) connected, {} tools).",
                        if enabled { "enabled" } else { "disabled" },
                        report.connected_servers.len(),
                        report.tools_cataloged
                    ));
                }
                Err(err) => {
                    is_error = true;
                    message = Some(format!("Failed to update Perturn MCP proxy: {err}"));
                }
            },
        },
        McpAppCommand::TrustWorkspace => match mgr.trust_workspace().await {
            Ok(report) => {
                message = Some(format!(
                    "✓ Trusted workspace `.perturn/` (pinned by SHA-256). Connected: {}, cataloged {} tools.",
                    report.connected_servers.len(),
                    report.tools_cataloged
                ));
            }
            Err(err) => {
                is_error = true;
                message = Some(format!("Failed to trust workspace: {err}"));
            }
        },
        McpAppCommand::Reload => {
            let report = mgr.reload_all().await;
            let err_note = if report.errors.is_empty() {
                String::new()
            } else {
                format!("\nErrors: {}", report.errors.join("; "))
            };
            message = Some(format!(
                "✓ Reloaded MCP: {} connected, {} tools cataloged, {} drifted.{err_note}",
                report.connected_servers.len(),
                report.tools_cataloged,
                report.drifted_tools.len()
            ));
        }
    }

    WorkerNotice::McpUpdated {
        open_modal,
        servers: mgr.snapshot(),
        perturn_proxy_enabled: mgr.perturn_proxy_enabled(),
        message,
        is_error,
    }
}

fn execute_plugin_app_command(
    plugins: &Arc<std::sync::Mutex<PluginManager>>,
    cmd: PluginAppCommand,
) -> WorkerNotice {
    let Ok(mut mgr) = plugins.lock() else {
        return WorkerNotice::Error("plugin manager lock poisoned".to_string());
    };
    let mut open_modal = false;
    let mut message: Option<String> = None;
    let mut is_error = false;

    match cmd {
        PluginAppCommand::OpenManager => {
            mgr.reload();
            open_modal = true;
        }
        PluginAppCommand::List => {
            mgr.reload();
            let list = mgr.snapshot();
            if list.is_empty() {
                message = Some(
                    "No plugins installed. Try `/plugins install official:security-guard` or `perturn plugin create my-plugin`.".to_string(),
                );
            } else {
                let mut lines = vec![format!("Installed plugins ({}):", list.len())];
                for p in &list {
                    lines.push(format!(
                        "  {} v{} [{:?}, {}] — {}",
                        p.id,
                        p.version,
                        p.status,
                        p.scope.as_str(),
                        p.description
                    ));
                }
                message = Some(lines.join("\n"));
            }
        }
        PluginAppCommand::Install { source } => {
            let res = if let Some(official) = source.strip_prefix("official:") {
                mgr.install_official(official, false)
            } else {
                mgr.install_from_path(Path::new(&source), false)
            };
            match res {
                Ok(snap) => {
                    message = Some(format!(
                        "✓ Installed plugin '{}' v{} (SHA-256 pinned). Hooks & MCP take full effect on reload/next session.",
                        snap.id, snap.version
                    ));
                }
                Err(err) => {
                    is_error = true;
                    message = Some(format!("Plugin install failed: {err}"));
                }
            }
        }
        PluginAppCommand::SetEnabled { id, enabled } => match mgr.set_enabled(&id, enabled) {
            Ok(()) => {
                message = Some(format!(
                    "✓ Plugin '{id}' {}.",
                    if enabled { "enabled" } else { "disabled" }
                ));
            }
            Err(err) => {
                is_error = true;
                message = Some(err.to_string());
            }
        },
        PluginAppCommand::Approve { id } => match mgr.approve_plugin(&id) {
            Ok(hash) => {
                message = Some(format!(
                    "✓ Approved and re-pinned plugin '{id}' (sha256:{}).",
                    &hash[..12.min(hash.len())]
                ));
            }
            Err(err) => {
                is_error = true;
                message = Some(err.to_string());
            }
        },
        PluginAppCommand::Remove { id } => match mgr.remove_plugin(&id) {
            Ok(()) => {
                message = Some(format!("✓ Removed plugin '{id}' and cleared its secrets."));
            }
            Err(err) => {
                is_error = true;
                message = Some(format!("Remove plugin '{id}' failed: {err}"));
            }
        },
        PluginAppCommand::Reload => {
            mgr.reload();
            message = Some(format!("✓ Reloaded {} plugin(s).", mgr.snapshot().len()));
        }
    }

    WorkerNotice::PluginsUpdated {
        open_modal,
        plugins: mgr.snapshot(),
        commands: mgr.commands(),
        message,
        is_error,
    }
}

async fn run_local_shell(command: &str, cwd: &Path) -> (String, Option<i32>) {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("powershell");
        c.args(["-NoLogo", "-NoProfile", "-Command", command]);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c
    };

    cmd.current_dir(cwd);
    match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
        Ok(Ok(out)) => {
            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.trim().is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&err);
            }
            if combined.trim().is_empty() {
                combined = "(no output)".to_string();
            }
            (combined, out.status.code())
        }
        Ok(Err(e)) => (format!("failed to spawn shell: {e}"), None),
        Err(_) => ("command timed out after 30s".to_string(), None),
    }
}

#[allow(clippy::too_many_lines)]
fn handle_worktree_app_command(workspace: &Path, cmd: WorktreeAppCommand) -> WorkerNotice {
    match cmd {
        WorktreeAppCommand::List => match list_worktrees(workspace) {
            Ok(entries) => {
                if entries.is_empty() {
                    WorkerNotice::InfoMessage("No git worktrees found.".to_string())
                } else {
                    let mut lines = vec![format!("Git worktrees ({}):", entries.len())];
                    for e in entries {
                        let role = if e.is_main {
                            "main"
                        } else if e.is_perturn {
                            "perturn"
                        } else {
                            "linked"
                        };
                        let branch = e.branch.as_deref().unwrap_or("(detached)");
                        let dirty = if e.dirty_files > 0 {
                            format!(" [{} dirty]", e.dirty_files)
                        } else {
                            String::new()
                        };
                        lines.push(format!(
                            "  [{role:<7}] {branch} ({}) -> {}{dirty}",
                            e.head,
                            e.path.display()
                        ));
                    }
                    WorkerNotice::InfoMessage(lines.join("\n"))
                }
            }
            Err(e) => WorkerNotice::Error(format!("worktree list failed: {e}")),
        },
        WorktreeAppCommand::Create(label) => {
            let lbl = label.as_deref().unwrap_or("session");
            match create_isolated_worktree(workspace, lbl) {
                Ok(wt) => WorkerNotice::InfoMessage(format!(
                    "✓ Created isolated worktree '{}' at {}",
                    wt.branch,
                    wt.path.display()
                )),
                Err(e) => WorkerNotice::Error(format!("worktree create failed: {e}")),
            }
        }
        WorktreeAppCommand::Diff(target) => match resolve_worktree_target(workspace, &target)
            .and_then(|wt| diff_worktree_full(&wt).map(|d| (wt, d)))
        {
            Ok((wt, diff)) => {
                if diff.trim().is_empty() {
                    WorkerNotice::InfoMessage(format!(
                        "Worktree '{}' has no uncommitted diff.",
                        wt.branch
                    ))
                } else {
                    let preview: String = diff.chars().take(6_000).collect();
                    let suffix = if diff.chars().count() > 6_000 {
                        "\n... (truncated; run `perturn worktree diff` for full patch)"
                    } else {
                        ""
                    };
                    WorkerNotice::InfoMessage(format!(
                        "Diff for worktree '{}':\n```diff\n{preview}{suffix}\n```",
                        wt.branch
                    ))
                }
            }
            Err(e) => WorkerNotice::Error(format!("worktree diff failed: {e}")),
        },
        WorktreeAppCommand::Merge { target, remove } => {
            match resolve_worktree_target(workspace, &target) {
                Ok(wt) => match merge_worktree_into_main(&wt) {
                    Ok(mut msg) => {
                        if remove {
                            match remove_worktree(&wt) {
                                Ok(()) => msg.push_str(" Removed worktree and temporary branch."),
                                Err(e) => {
                                    let _ = write!(msg, " (cleanup warning: {e})");
                                }
                            }
                        }
                        WorkerNotice::InfoMessage(format!("✓ {msg}"))
                    }
                    Err(e) => WorkerNotice::Error(format!("worktree merge failed: {e}")),
                },
                Err(e) => WorkerNotice::Error(format!("worktree merge failed: {e}")),
            }
        }
        WorktreeAppCommand::Remove(target) => {
            match resolve_worktree_target(workspace, &target)
                .and_then(|wt| remove_worktree(&wt).map(|()| wt.branch))
            {
                Ok(branch) => {
                    WorkerNotice::InfoMessage(format!("✓ Removed worktree and branch '{branch}'."))
                }
                Err(e) => WorkerNotice::Error(format!("worktree remove failed: {e}")),
            }
        }
        WorktreeAppCommand::Prune { force } => match prune_perturn_worktrees(workspace, force) {
            Ok(removed) if removed.is_empty() => WorkerNotice::InfoMessage(if force {
                "No Perturn worktrees to prune.".to_string()
            } else {
                "No clean Perturn worktrees to prune (use `/worktree prune --all` to include dirty ones)."
                    .to_string()
            }),
            Ok(removed) => WorkerNotice::InfoMessage(format!(
                "✓ Pruned {} Perturn worktree(s): {}",
                removed.len(),
                removed.join(", ")
            )),
            Err(e) => WorkerNotice::Error(format!("worktree prune failed: {e}")),
        },
    }
}

fn spawn_statusline_refresh(
    command: Option<&str>,
    app: &TuiApp,
    workspace: &Path,
    notice_tx: &mpsc::UnboundedSender<WorkerNotice>,
    statusline_gen: &mut u64,
    statusline_task: &mut Option<tokio::task::JoinHandle<()>>,
) {
    let Some(cmd) = command.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if let Some(prev) = statusline_task.take() {
        prev.abort();
    }
    *statusline_gen = statusline_gen.wrapping_add(1);
    let generation = *statusline_gen;
    let turn_mode = match &app.turn_mode {
        TurnMode::Agent => "agent",
        TurnMode::Ask => "ask",
        TurnMode::Plan => "plan",
        TurnMode::Edit { .. } => "edit",
    };
    let pct = app
        .context_used
        .saturating_mul(100)
        .checked_div(app.context_window)
        .unwrap_or(0)
        .min(100);
    let ctx = StatuslineContext {
        session_id: app.session_id.to_string(),
        provider: app.provider.clone(),
        model: app.model.clone(),
        router_model: app.resolved_model.clone(),
        turn_mode: turn_mode.to_string(),
        effort: app.reasoning_effort.map(|e| e.to_string()),
        sandbox_mode: app.sandbox_mode.as_str().to_string(),
        cwd: workspace.to_string_lossy().into_owned(),
        git_branch: app.git_branch.clone(),
        context_pct: u8::try_from(pct).unwrap_or(100),
        total_tokens: app.session_usage.input_tokens + app.session_usage.output_tokens,
        cost_usd: app.session_usage.cost_usd.unwrap_or(0.0),
    };
    let command_str = cmd.to_string();
    let workspace_dir = workspace.to_path_buf();
    let tx = notice_tx.clone();
    let handle = tokio::spawn(async move {
        let rendered = render_statusline(&command_str, &ctx, &workspace_dir).await;
        let _ = tx.send(WorkerNotice::StatuslineUpdated {
            generation,
            text: rendered,
        });
    });
    *statusline_task = Some(handle);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn statusline_generation_drops_stale_updates_and_clears_on_session_change() {
        let mut app = TuiApp::new(AppInit {
            session_id: Uuid::nil(),
            provider: "perturn".to_string(),
            model: "auto".to_string(),
            workspace: PathBuf::from("/workspace/demo"),
            turn_mode: TurnMode::Agent,
            options: TuiOptions {
                skip_startup_animation: true,
                ..TuiOptions::default()
            },
            initial_messages: Vec::new(),
        });

        // Stale generation (1 != 2) is ignored.
        assert!(!apply_worker_notice(
            &mut app,
            WorkerNotice::StatuslineUpdated {
                generation: 1,
                text: Some("stale".to_string()),
            },
            2,
        ));
        assert!(app.custom_statusline.is_none());

        // Matching generation applies.
        assert!(!apply_worker_notice(
            &mut app,
            WorkerNotice::StatuslineUpdated {
                generation: 2,
                text: Some("fresh".to_string()),
            },
            2,
        ));
        assert_eq!(app.custom_statusline.as_deref(), Some("fresh"));

        // SessionChanged clears custom_statusline and returns true to trigger refresh.
        assert!(apply_worker_notice(
            &mut app,
            WorkerNotice::SessionChanged {
                session_id: Uuid::now_v7(),
                messages: Vec::new(),
                note: "Switched".to_string(),
            },
            2,
        ));
        assert!(app.custom_statusline.is_none());
    }
}
