//! Pure, deterministic TUI application state machine (`TuiApp`).
//! Decoupled from raw terminal I/O so every interaction and layout can be tested
//! with `ratatui::backend::TestBackend`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use perturn_core::{CheckpointRecord, DiscoveredSkill};
use perturn_mcp::{McpServerAuth, McpServerConfig, McpServerSnapshot, McpToolPolicy};
use perturn_plugins::{PluginSlashCommand, PluginSnapshot};
use perturn_protocol::{
    AgentEvent, ApprovalDecision, ApprovalRisk, AttentionState, ContentBlock, FileDiff, Message,
    NotifyLevel, ReasoningEffort, Role, SubagentStatus, TokenUsage, ToolResultContent, TurnMode,
    UiRequest, UiResponse,
};
use perturn_session::SessionSummary;
use perturn_tools::{SandboxMode, detect_sandbox_backend};
use ratatui::style::Color;
use ratatui::text::Line;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::TuiOptions;
use crate::clipboard::normalize_selection;
use crate::composer::{
    CompletionPopup, Composer, SLASH_COMMANDS, filter_ranked_models, scan_workspace_files,
};
use crate::diff_view::{RouterTurnMetric, format_router_dashboard};
use crate::graphics::{GraphicsPreference, TerminalGraphicsProtocol};
use crate::images::{
    AttachedImage, INLINE_PREVIEW_MAX_COLS, INLINE_PREVIEW_MAX_ROWS,
    render_inline_image_from_base64,
};
use crate::logo::STARTUP_ANIM_TICKS;
use crate::theme::{Theme, ThemeKind};

/// Execution status of a rendered tool card in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCardStatus {
    Running,
    Done { duration_ms: u64 },
    Error { duration_ms: u64 },
}

/// Inline image preview attached to a transcript item.
#[derive(Debug, Clone)]
pub struct InlineImagePreview {
    pub label: String,
    pub lines: Vec<Line<'static>>,
}

/// Live streaming state for the currently in-flight LLM step, kept separate from
/// committed `transcript` entries so interleaved thinking/text deltas and mid-turn
/// notices can never split or jitter assistant output.
#[derive(Debug, Clone, Default)]
pub struct ActiveStreamStep {
    pub thinking: String,
    pub text: String,
    pub thinking_accumulated: Duration,
    pub thinking_segment_started_at: Option<Instant>,
}

impl ActiveStreamStep {
    /// Returns `true` when the latest incoming delta in this step was thinking.
    pub const fn is_thinking_active(&self) -> bool {
        self.thinking_segment_started_at.is_some()
    }

    /// Total time spent actively receiving thinking deltas in this step (in ms).
    pub fn thinking_duration_ms(&self) -> Option<u64> {
        if self.thinking.is_empty() {
            return None;
        }
        let live = self
            .thinking_segment_started_at
            .map_or(Duration::ZERO, |s| s.elapsed());
        let total = self.thinking_accumulated.saturating_add(live);
        Some(u64::try_from(total.as_millis()).unwrap_or(u64::MAX))
    }
}

/// One chronological item rendered inside the scrollable transcript pane.
#[derive(Debug, Clone)]
pub enum TranscriptEntry {
    User {
        text: String,
        images: Vec<InlineImagePreview>,
    },
    Thinking {
        text: String,
        duration_ms: Option<u64>,
    },
    Assistant {
        text: String,
    },
    ToolCard {
        tool_use_id: String,
        name: String,
        summary: String,
        status: ToolCardStatus,
        progress: String,
        diff: Option<FileDiff>,
        overflow_path: Option<String>,
        images: Vec<InlineImagePreview>,
    },
    ShellEscape {
        command: String,
        output: String,
        exit_code: Option<i32>,
    },
    Notice {
        level: NotifyLevel,
        message: String,
    },
}

/// Live state of an in-process subagent displayed in the interactive strip below the prompt.
#[derive(Debug, Clone)]
pub struct SubagentTracker {
    pub handle: String,
    pub session_id: Option<Uuid>,
    pub label: String,
    pub status: SubagentStatus,
    pub detail: String,
    pub summarized: bool,
}

/// Target callback for a selection modal overlay.
pub enum SelectKind {
    UiPrompt(Option<oneshot::Sender<Option<UiResponse>>>),
    ResumeSession(Vec<Uuid>),
    RewindCheckpoint(Vec<String>),
}

/// Interactive modal dialog rendered over the transcript.
pub enum ActiveOverlay {
    Approval {
        request_id: String,
        tool_name: String,
        title: String,
        summary: String,
        risk: ApprovalRisk,
        command: Option<String>,
        diff: Option<FileDiff>,
        feedback_mode: bool,
        feedback: String,
        responder: Option<oneshot::Sender<Option<UiResponse>>>,
    },
    Select {
        request_id: String,
        title: String,
        options: Vec<String>,
        selected: usize,
        kind: SelectKind,
    },
    Input {
        request_id: String,
        title: String,
        placeholder: Option<String>,
        value: String,
        responder: Option<oneshot::Sender<Option<UiResponse>>>,
    },
    /// Interactive read-only viewer for inspecting a subagent's persisted child session.
    SubagentView {
        label: String,
        session_id: Uuid,
        entries: Vec<TranscriptEntry>,
        scroll: u16,
    },
    /// Interactive searchable model picker opened by bare `/model`.
    ModelPicker { filter: String, selected: usize },
    /// Interactive MCP server & tool approval manager opened by bare `/mcp`.
    McpManager {
        servers: Vec<McpServerSnapshot>,
        perturn_proxy_enabled: bool,
        selected_server: usize,
        /// `None` = server list view; `Some(idx)` = tool approval view for `servers[selected_server]`.
        selected_tool: Option<usize>,
        /// Optional inline prompt inside the modal (add server or masked bearer token).
        prompt: Option<McpModalPrompt>,
    },
    /// Interactive plugin manager opened by bare `/plugins`.
    PluginManager {
        plugins: Vec<PluginSnapshot>,
        selected: usize,
    },
}

/// High-level plugin management command emitted from the TUI (`/plugins ...` or modal).
#[derive(Debug, Clone)]
pub enum PluginAppCommand {
    OpenManager,
    List,
    Install { source: String },
    SetEnabled { id: String, enabled: bool },
    Approve { id: String },
    Remove { id: String },
    Reload,
}

/// Inline input prompt hosted inside [`ActiveOverlay::McpManager`].
#[derive(Debug, Clone)]
pub enum McpModalPrompt {
    AddServer { value: String },
    BearerToken { server: String, value: String },
}

/// High-level MCP command emitted from the TUI (`/mcp ...` or interactive modal) to the async loop.
#[derive(Debug, Clone)]
pub enum McpAppCommand {
    OpenManager,
    List,
    Add {
        name: String,
        config: McpServerConfig,
        project: bool,
    },
    Remove {
        name: String,
        project: bool,
    },
    Authenticate {
        name: String,
        bearer_token: Option<String>,
    },
    ShowTools {
        server: Option<String>,
    },
    Approve {
        target: String,
        policy: McpToolPolicy,
    },
    ActivateTool {
        qualified_name: String,
    },
    SetProxy(Option<bool>),
    TrustWorkspace,
    Reload,
}

/// Active mouse drag text selection in screen `(col, row)` coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    pub anchor: (u16, u16),
    pub current: (u16, u16),
    pub dragging: bool,
}

impl TextSelection {
    pub const fn normalized(&self) -> ((u16, u16), (u16, u16)) {
        normalize_selection(self.anchor, self.current)
    }

    pub const fn is_non_empty(&self) -> bool {
        self.anchor.0 != self.current.0 || self.anchor.1 != self.current.1
    }
}

/// Worktree management command triggered via `/worktree` in the TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeAppCommand {
    List,
    Create(Option<String>),
    Diff(String),
    Merge { target: String, remove: bool },
    Remove(String),
    Prune { force: bool },
}

/// Side-effect command emitted by [`TuiApp::handle_key`] or [`TuiApp::handle_mouse`] to the async runtime loop.
#[derive(Debug, Clone)]
pub enum AppAction {
    SubmitTurn {
        blocks: Vec<ContentBlock>,
        mode: TurnMode,
    },
    Steer(String),
    AbortTurn,
    SwitchModel(String),
    SetEffort(Option<ReasoningEffort>),
    SetSandbox(SandboxMode),
    RefreshModels,
    NewSession,
    ForkSession(Option<String>),
    ExportSession(Option<String>),
    InvokeSkill {
        name: String,
        args: String,
    },
    RequestResumeList,
    RequestSessionsList,
    SwitchSession(Uuid),
    InspectSubagent {
        id: Uuid,
        label: String,
    },
    CompactSession,
    RequestContextBudget,
    RunShellEscape(String),
    CopySelection {
        start: (u16, u16),
        end: (u16, u16),
    },
    Mcp(McpAppCommand),
    Plugins(PluginAppCommand),
    Worktree(WorktreeAppCommand),
    RequestRewindList,
    RewindCheckpoint(String),
    RequestMemoryList,
    RequestTasksList,
    KillBackgroundTask(String),
    RequestDiff,
    PasteClipboardImage,
    OpenExternalEditor,
    Quit,
}

/// Initial metadata passed when creating [`TuiApp`].
#[derive(Debug, Clone)]
pub struct AppInit {
    pub session_id: Uuid,
    pub provider: String,
    pub model: String,
    pub workspace: PathBuf,
    pub turn_mode: TurnMode,
    pub options: TuiOptions,
    pub initial_messages: Vec<Message>,
}

/// Full in-memory state for the Perturn interactive terminal UI.
#[allow(clippy::struct_excessive_bools)]
pub struct TuiApp {
    pub session_id: Uuid,
    pub provider: String,
    pub model: String,
    /// Actual model chosen by the router / upstream (e.g. `anthropic/claude-sonnet-4` when `model == "auto"`).
    pub resolved_model: Option<String>,
    pub resolved_tier: Option<String>,
    pub workspace: PathBuf,
    pub git_branch: Option<String>,
    pub turn_mode: TurnMode,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub sandbox_mode: SandboxMode,
    pub graphics_protocol: TerminalGraphicsProtocol,
    pub custom_statusline: Option<String>,
    pub theme: Theme,
    pub show_thinking: bool,
    pub expand_tools: bool,
    pub compact_header: bool,

    pub transcript: Vec<TranscriptEntry>,
    /// Currently streaming LLM step (uncommitted until step/turn/tool boundary).
    pub active_stream: Option<ActiveStreamStep>,
    pub composer: Composer,
    pub workspace_files: Vec<String>,
    pub available_models: Vec<String>,
    pub plugin_commands: Vec<PluginSlashCommand>,
    pub available_skills: Vec<DiscoveredSkill>,
    pub popup_selected: usize,
    pub attached_images: Vec<AttachedImage>,
    pub router_metrics: Vec<RouterTurnMetric>,

    /// Live & recently completed in-process subagents shown in the interactive bar below the prompt.
    pub subagents: Vec<SubagentTracker>,
    pub subagent_bar_focused: bool,
    pub subagent_selected: usize,

    pub is_working: bool,
    pub spinner_tick: usize,
    pub startup_tick: usize,
    pub attention: AttentionState,
    pub context_used: u64,
    pub context_window: u64,
    pub session_usage: TokenUsage,
    pub turns_completed: usize,
    pub queued_steers: usize,
    /// Follow-up prompts queued while a turn is running; dispatched automatically after settlement.
    pub queued_followups: Vec<String>,

    pub scroll_from_bottom: u16,
    pub selection: Option<TextSelection>,
    pub status_toast: Option<(String, usize)>,
    pub overlay: Option<ActiveOverlay>,
    pub should_quit: bool,
}

impl TuiApp {
    pub fn new(init: AppInit) -> Self {
        let git_branch = detect_git_branch(&init.workspace);
        let workspace_files = scan_workspace_files(&init.workspace, 2_000);
        let available_models = seed_models_for_provider(&init.provider, &init.model);
        let theme = Theme::for_kind(init.options.theme);
        let mut app = Self {
            session_id: init.session_id,
            provider: init.provider,
            model: init.model,
            resolved_model: None,
            resolved_tier: None,
            workspace: init.workspace,
            git_branch,
            turn_mode: init.turn_mode,
            reasoning_effort: None,
            sandbox_mode: SandboxMode::Off,
            graphics_protocol: init.options.graphics_protocol,
            custom_statusline: None,
            theme,
            show_thinking: init.options.show_thinking,
            expand_tools: init.options.expand_tools,
            compact_header: init.options.compact_header,
            transcript: Vec::new(),
            active_stream: None,
            composer: Composer::new(),
            workspace_files,
            available_models,
            plugin_commands: Vec::new(),
            available_skills: Vec::new(),
            popup_selected: 0,
            attached_images: Vec::new(),
            router_metrics: Vec::new(),
            subagents: Vec::new(),
            subagent_bar_focused: false,
            subagent_selected: 0,
            is_working: false,
            spinner_tick: 0,
            startup_tick: if init.options.skip_startup_animation {
                STARTUP_ANIM_TICKS
            } else {
                0
            },
            attention: AttentionState::Idle,
            context_used: 0,
            context_window: 200_000,
            session_usage: TokenUsage::default(),
            turns_completed: 0,
            queued_steers: 0,
            queued_followups: Vec::new(),
            scroll_from_bottom: 0,
            selection: None,
            status_toast: None,
            overlay: None,
            should_quit: false,
        };
        if !init.initial_messages.is_empty() {
            app.load_history_messages(&init.initial_messages);
        }
        app
    }

    /// Converts persisted SQLite [`Message`]s into renderable [`TranscriptEntry`] items.
    #[allow(clippy::too_many_lines)]
    pub fn messages_to_entries(
        messages: &[Message],
        backdrop: Option<Color>,
    ) -> Vec<TranscriptEntry> {
        let mut out: Vec<TranscriptEntry> = Vec::new();
        for msg in messages {
            match msg.role {
                Role::User => {
                    let mut text_parts = Vec::new();
                    let mut images = Vec::new();
                    for block in &msg.content {
                        match block {
                            ContentBlock::Text { text } => text_parts.push(text.as_str()),
                            ContentBlock::Image {
                                media_type,
                                data_base64,
                            } => {
                                let lines = render_inline_image_from_base64(
                                    data_base64,
                                    INLINE_PREVIEW_MAX_COLS,
                                    INLINE_PREVIEW_MAX_ROWS,
                                    backdrop,
                                )
                                .unwrap_or_default();
                                images.push(InlineImagePreview {
                                    label: format!("image-{} ({media_type})", images.len() + 1),
                                    lines,
                                });
                            }
                            _ => {}
                        }
                    }
                    out.push(TranscriptEntry::User {
                        text: text_parts.join("\n"),
                        images,
                    });
                }
                Role::Assistant => {
                    let mut step_thinking_idx: Option<usize> = None;
                    let mut step_assistant_idx: Option<usize> = None;
                    for block in &msg.content {
                        match block {
                            ContentBlock::Thinking { text, .. } if !text.is_empty() => {
                                if let Some(idx) = step_thinking_idx
                                    && let Some(TranscriptEntry::Thinking { text: buf, .. }) =
                                        out.get_mut(idx)
                                {
                                    buf.push_str(text);
                                } else if let Some(a_idx) = step_assistant_idx {
                                    out.insert(
                                        a_idx,
                                        TranscriptEntry::Thinking {
                                            text: text.clone(),
                                            duration_ms: None,
                                        },
                                    );
                                    step_thinking_idx = Some(a_idx);
                                    step_assistant_idx = Some(a_idx + 1);
                                } else {
                                    out.push(TranscriptEntry::Thinking {
                                        text: text.clone(),
                                        duration_ms: None,
                                    });
                                    step_thinking_idx = Some(out.len() - 1);
                                }
                            }
                            ContentBlock::Text { text } if !text.is_empty() => {
                                if let Some(idx) = step_assistant_idx
                                    && let Some(TranscriptEntry::Assistant { text: buf }) =
                                        out.get_mut(idx)
                                {
                                    buf.push_str(text);
                                } else {
                                    out.push(TranscriptEntry::Assistant { text: text.clone() });
                                    step_assistant_idx = Some(out.len() - 1);
                                }
                            }
                            ContentBlock::ToolUse { id, name, input } => {
                                step_thinking_idx = None;
                                step_assistant_idx = None;
                                let summary = perturn_tools::summarize_tool_call(name, input);
                                out.push(TranscriptEntry::ToolCard {
                                    tool_use_id: id.clone(),
                                    name: name.clone(),
                                    summary,
                                    status: ToolCardStatus::Done { duration_ms: 0 },
                                    progress: String::new(),
                                    diff: None,
                                    overflow_path: None,
                                    images: Vec::new(),
                                });
                            }
                            _ => {}
                        }
                    }
                }
                Role::Tool => {
                    for block in &msg.content {
                        if let ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } = block
                        {
                            let mut rendered_imgs = Vec::new();
                            for item in content {
                                if let ToolResultContent::Image {
                                    media_type,
                                    data_base64,
                                } = item
                                {
                                    let lines = render_inline_image_from_base64(
                                        data_base64,
                                        INLINE_PREVIEW_MAX_COLS,
                                        INLINE_PREVIEW_MAX_ROWS,
                                        backdrop,
                                    )
                                    .unwrap_or_default();
                                    rendered_imgs.push(InlineImagePreview {
                                        label: format!(
                                            "image-{} ({media_type})",
                                            rendered_imgs.len() + 1
                                        ),
                                        lines,
                                    });
                                }
                            }
                            if !rendered_imgs.is_empty()
                                && let Some(TranscriptEntry::ToolCard { images, .. }) =
                                    out.iter_mut().rev().find(|e| {
                                        matches!(e, TranscriptEntry::ToolCard { tool_use_id: id, .. } if id == tool_use_id)
                                    })
                            {
                                images.extend(rendered_imgs);
                            }
                        }
                    }
                }
                Role::System => {}
            }
        }
        out
    }

    /// Populates the visual transcript from persisted SQLite session [`Message`]s.
    pub fn load_history_messages(&mut self, messages: &[Message]) {
        self.transcript = Self::messages_to_entries(messages, Some(self.theme.bg));
        self.discard_active_stream_step();
        self.scroll_from_bottom = 0;
    }

    fn discard_active_stream_step(&mut self) {
        self.active_stream = None;
    }

    /// Commits the in-flight streaming step into `self.transcript` as one coalesced
    /// `Thinking` entry (if any) followed by one `Assistant` entry (if any).
    fn commit_active_stream_step(&mut self) {
        let Some(mut step) = self.active_stream.take() else {
            return;
        };
        if let Some(started) = step.thinking_segment_started_at.take() {
            step.thinking_accumulated = step.thinking_accumulated.saturating_add(started.elapsed());
        }
        if !step.thinking.is_empty() {
            let duration_ms =
                Some(u64::try_from(step.thinking_accumulated.as_millis()).unwrap_or(u64::MAX));
            self.transcript.push(TranscriptEntry::Thinking {
                text: step.thinking,
                duration_ms,
            });
        }
        if !step.text.is_empty() {
            self.transcript
                .push(TranscriptEntry::Assistant { text: step.text });
        }
    }

    fn append_thinking_delta(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let step = self
            .active_stream
            .get_or_insert_with(ActiveStreamStep::default);
        if step.thinking_segment_started_at.is_none() {
            step.thinking_segment_started_at = Some(Instant::now());
        }
        step.thinking.push_str(text);
    }

    fn append_assistant_delta(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let step = self
            .active_stream
            .get_or_insert_with(ActiveStreamStep::default);
        if let Some(started) = step.thinking_segment_started_at.take() {
            step.thinking_accumulated = step.thinking_accumulated.saturating_add(started.elapsed());
        }
        step.text.push_str(text);
    }

    pub const fn is_startup_animating(&self) -> bool {
        self.startup_tick < STARTUP_ANIM_TICKS
    }

    pub fn skip_startup_animation(&mut self) {
        self.startup_tick = STARTUP_ANIM_TICKS;
    }

    pub fn tick_animation(&mut self) {
        if self.startup_tick < STARTUP_ANIM_TICKS {
            self.startup_tick += 1;
        }
        if self.is_working || self.has_running_subagents() {
            self.spinner_tick = self.spinner_tick.wrapping_add(1);
        }
        if let Some((_, ttl)) = &mut self.status_toast {
            if *ttl <= 1 {
                self.status_toast = None;
            } else {
                *ttl -= 1;
            }
        }
    }

    /// Displays a transient footer toast (auto-clears after ~3 seconds) without cluttering chat.
    pub fn set_toast(&mut self, message: impl Into<String>) {
        self.status_toast = Some((message.into(), 75));
    }

    pub fn tick_spinner(&mut self) {
        self.tick_animation();
    }

    pub fn has_running_subagents(&self) -> bool {
        self.subagents
            .iter()
            .any(|s| matches!(s.status, SubagentStatus::Starting | SubagentStatus::Running))
    }

    pub fn push_notice(&mut self, level: NotifyLevel, message: impl Into<String>) {
        self.transcript.push(TranscriptEntry::Notice {
            level,
            message: message.into(),
        });
        self.scroll_from_bottom = 0;
    }

    pub fn push_shell_escape(&mut self, command: String, output: String, exit_code: Option<i32>) {
        self.transcript.push(TranscriptEntry::ShellEscape {
            command,
            output,
            exit_code,
        });
        self.scroll_from_bottom = 0;
    }

    pub fn set_available_models(&mut self, models: Vec<String>) {
        if models.is_empty() {
            return;
        }
        let mut merged = models;
        if !self.model.is_empty() && !merged.contains(&self.model) {
            merged.insert(0, self.model.clone());
        }
        self.available_models = merged;
        if let Some(ActiveOverlay::ModelPicker { filter, selected }) = &mut self.overlay {
            let matches = filter_ranked_models(
                &self.available_models,
                filter,
                self.available_models.len().max(1),
            );
            if filter.is_empty() {
                if let Some(pos) = matches.iter().position(|m| m == &self.model) {
                    *selected = pos;
                } else {
                    *selected = (*selected).min(matches.len().saturating_sub(1));
                }
            } else {
                *selected = (*selected).min(matches.len().saturating_sub(1));
            }
        }
    }

    pub fn filtered_picker_models(&self, filter: &str) -> Vec<String> {
        filter_ranked_models(
            &self.available_models,
            filter,
            self.available_models.len().max(1),
        )
    }

    pub fn open_model_picker(&mut self) {
        let initial_sel = self
            .available_models
            .iter()
            .position(|m| m == &self.model)
            .unwrap_or(0);
        self.overlay = Some(ActiveOverlay::ModelPicker {
            filter: String::new(),
            selected: initial_sel,
        });
    }

    /// Opens or live-refreshes the interactive `/mcp` manager modal.
    pub fn open_or_refresh_mcp_manager(
        &mut self,
        servers: Vec<McpServerSnapshot>,
        perturn_proxy_enabled: bool,
        open_if_closed: bool,
    ) {
        if let Some(ActiveOverlay::McpManager {
            servers: cur_servers,
            perturn_proxy_enabled: cur_proxy,
            selected_server,
            selected_tool,
            ..
        }) = &mut self.overlay
        {
            *cur_servers = servers;
            *cur_proxy = perturn_proxy_enabled;
            if *selected_server >= cur_servers.len() {
                *selected_server = cur_servers.len().saturating_sub(1);
            }
            if let Some(ti) = selected_tool {
                let tool_len = cur_servers
                    .get(*selected_server)
                    .map_or(0, |s| s.tools.len());
                if tool_len == 0 {
                    *selected_tool = None;
                } else if *ti >= tool_len {
                    *ti = tool_len.saturating_sub(1);
                }
            }
        } else if open_if_closed {
            self.overlay = Some(ActiveOverlay::McpManager {
                servers,
                perturn_proxy_enabled,
                selected_server: 0,
                selected_tool: None,
                prompt: None,
            });
        }
    }

    pub fn open_subagent_view(&mut self, id: Uuid, label: String, messages: &[Message]) {
        let entries = Self::messages_to_entries(messages, Some(self.theme.surface));
        self.overlay = Some(ActiveOverlay::SubagentView {
            label,
            session_id: id,
            entries,
            scroll: 0,
        });
    }

    /// Opens or live-refreshes the interactive `/plugins` manager modal.
    pub fn open_or_refresh_plugin_manager(
        &mut self,
        plugins: Vec<PluginSnapshot>,
        open_if_closed: bool,
    ) {
        if let Some(ActiveOverlay::PluginManager {
            plugins: cur,
            selected,
        }) = &mut self.overlay
        {
            *cur = plugins;
            if *selected >= cur.len() {
                *selected = cur.len().saturating_sub(1);
            }
        } else if open_if_closed {
            self.overlay = Some(ActiveOverlay::PluginManager {
                plugins,
                selected: 0,
            });
        }
    }

    pub fn open_rewind_picker(&mut self, checkpoints: &[CheckpointRecord]) {
        if checkpoints.is_empty() {
            self.push_notice(
                NotifyLevel::Info,
                "No checkpoints recorded yet in this session (checkpoints are created automatically before file edits).",
            );
            return;
        }
        let options: Vec<String> = checkpoints
            .iter()
            .rev()
            .map(|c| {
                format!(
                    "{}  [{} file(s), {} msgs]  {}",
                    &c.id[..8.min(c.id.len())],
                    c.files.len(),
                    c.message_count,
                    c.label
                )
            })
            .collect();
        let ids: Vec<String> = checkpoints.iter().rev().map(|c| c.id.clone()).collect();
        self.overlay = Some(ActiveOverlay::Select {
            request_id: "rewind".to_string(),
            title: "Rewind files & conversation to checkpoint (Enter to restore, Esc to cancel)"
                .to_string(),
            options,
            selected: 0,
            kind: SelectKind::RewindCheckpoint(ids),
        });
    }

    pub fn open_resume_picker(&mut self, sessions: &[SessionSummary]) {
        if sessions.is_empty() {
            self.push_notice(NotifyLevel::Info, "No saved sessions found.");
            return;
        }
        let options = sessions
            .iter()
            .map(|s| {
                let short_id = &s.id.to_string()[..8];
                format!("{short_id}  [{}]  {}", s.model, s.title)
            })
            .collect();
        let ids = sessions.iter().map(|s| s.id).collect();
        self.overlay = Some(ActiveOverlay::Select {
            request_id: "resume".to_string(),
            title: "Resume session (Enter to load, Esc to cancel)".to_string(),
            options,
            selected: 0,
            kind: SelectKind::ResumeSession(ids),
        });
    }

    /// Opens an interactive modal overlay for an incoming [`UiRequest`] from the core agent.
    pub fn open_ui_prompt(
        &mut self,
        request: UiRequest,
        responder: oneshot::Sender<Option<UiResponse>>,
    ) {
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
                self.overlay = Some(ActiveOverlay::Approval {
                    request_id,
                    tool_name,
                    title,
                    summary,
                    risk,
                    command,
                    diff,
                    feedback_mode: false,
                    feedback: String::new(),
                    responder: Some(responder),
                });
            }
            UiRequest::Select {
                request_id,
                title,
                options,
            } => {
                self.overlay = Some(ActiveOverlay::Select {
                    request_id,
                    title,
                    options,
                    selected: 0,
                    kind: SelectKind::UiPrompt(Some(responder)),
                });
            }
            UiRequest::Input {
                request_id,
                title,
                placeholder,
            } => {
                self.overlay = Some(ActiveOverlay::Input {
                    request_id,
                    title,
                    placeholder,
                    value: String::new(),
                    responder: Some(responder),
                });
            }
            UiRequest::Notify { level, message } => {
                self.push_notice(level, message);
                let _ = responder.send(None);
            }
        }
    }

    /// Applies one lifecycle [`AgentEvent`] emitted by `perturn-core`.
    #[allow(clippy::too_many_lines)]
    pub fn apply_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TurnStarted { mode, .. } => {
                self.commit_active_stream_step();
                self.is_working = true;
                self.turn_mode = mode;
                self.queued_steers = 0;
                self.attention = AttentionState::Working;
            }
            AgentEvent::ThinkingDelta { text, .. } => {
                self.append_thinking_delta(&text);
            }
            AgentEvent::MessageDelta { text, .. } => {
                self.append_assistant_delta(&text);
            }
            AgentEvent::ToolStarted {
                tool_use_id,
                name,
                summary,
                ..
            } => {
                self.commit_active_stream_step();
                self.transcript.push(TranscriptEntry::ToolCard {
                    tool_use_id,
                    name,
                    summary,
                    status: ToolCardStatus::Running,
                    progress: String::new(),
                    diff: None,
                    overflow_path: None,
                    images: Vec::new(),
                });
            }
            AgentEvent::ToolProgress {
                tool_use_id, chunk, ..
            } => {
                self.commit_active_stream_step();
                if let Some(TranscriptEntry::ToolCard { progress, .. }) =
                    self.transcript.iter_mut().rev().find(|e| {
                        matches!(e, TranscriptEntry::ToolCard { tool_use_id: id, .. } if id == &tool_use_id)
                    })
                {
                    progress.push_str(&chunk);
                    if progress.len() > 2048 {
                        let cut = progress.len() - 2048;
                        let mut idx = cut;
                        while idx < progress.len() && !progress.is_char_boundary(idx) {
                            idx += 1;
                        }
                        progress.drain(..idx);
                    }
                }
            }
            AgentEvent::ToolFinished {
                tool_use_id,
                name,
                is_error,
                duration_ms,
                diff,
                overflow_path,
                images,
                ..
            } => {
                let status = if is_error {
                    ToolCardStatus::Error { duration_ms }
                } else {
                    ToolCardStatus::Done { duration_ms }
                };
                let backdrop = Some(self.theme.bg);
                let rendered_images: Vec<InlineImagePreview> = images
                    .into_iter()
                    .map(|img| {
                        let lines = render_inline_image_from_base64(
                            &img.data_base64,
                            INLINE_PREVIEW_MAX_COLS,
                            INLINE_PREVIEW_MAX_ROWS,
                            backdrop,
                        )
                        .unwrap_or_default();
                        InlineImagePreview {
                            label: format!("{} ({})", img.label, img.media_type),
                            lines,
                        }
                    })
                    .collect();

                self.commit_active_stream_step();
                if let Some(TranscriptEntry::ToolCard {
                    status: st,
                    diff: d,
                    overflow_path: ov,
                    images: card_imgs,
                    ..
                }) = self.transcript.iter_mut().rev().find(|e| {
                    matches!(e, TranscriptEntry::ToolCard { tool_use_id: id, .. } if id == &tool_use_id)
                }) {
                    *st = status;
                    *d = diff;
                    *ov = overflow_path;
                    card_imgs.extend(rendered_images);
                } else {
                    self.transcript.push(TranscriptEntry::ToolCard {
                        tool_use_id,
                        name: name.clone(),
                        summary: name,
                        status,
                        progress: String::new(),
                        diff,
                        overflow_path,
                        images: rendered_images,
                    });
                }
            }
            AgentEvent::UiRequest { .. } => {
                // Interactive prompts are delivered directly through `open_ui_prompt` with their responder.
            }
            AgentEvent::AttentionChanged { state } => {
                self.attention = state;
            }
            AgentEvent::ContextUsage {
                used_tokens,
                window_tokens,
            } => {
                self.commit_active_stream_step();
                self.context_used = used_tokens;
                if window_tokens > 0 {
                    self.context_window = window_tokens;
                }
            }
            AgentEvent::ModelResolved {
                model,
                tier,
                cost_usd,
            } => {
                if !model.is_empty() && !model.eq_ignore_ascii_case("auto") {
                    self.resolved_model = Some(model);
                }
                if tier.is_some() {
                    self.resolved_tier = tier;
                }
                let _ = cost_usd; // Accumulated cleanly on `TurnSettled` without double-counting.
            }
            AgentEvent::CompactionFinished {
                messages_before,
                messages_after,
                bytes_saved,
                ..
            } => {
                self.commit_active_stream_step();
                self.push_notice(
                    NotifyLevel::Info,
                    format!(
                        "Auto-compacted history ({messages_before} -> {messages_after} messages, saved {bytes_saved} B)."
                    ),
                );
            }
            AgentEvent::SubagentProgress {
                subagent_id,
                label,
                status,
                detail,
            } => {
                let parsed_uuid = subagent_id
                    .strip_prefix("subagent:")
                    .unwrap_or(&subagent_id)
                    .parse::<Uuid>()
                    .ok();
                let is_terminal = matches!(
                    status,
                    SubagentStatus::Done | SubagentStatus::Error | SubagentStatus::Aborted
                );
                let mut should_summarize = false;
                if let Some(existing) = self.subagents.iter_mut().find(|s| s.handle == subagent_id)
                {
                    existing.status = status;
                    existing.detail.clone_from(&detail);
                    if is_terminal && !existing.summarized {
                        existing.summarized = true;
                        should_summarize = true;
                    }
                } else {
                    self.subagents.push(SubagentTracker {
                        handle: subagent_id,
                        session_id: parsed_uuid,
                        label: label.clone(),
                        status,
                        detail: detail.clone(),
                        summarized: is_terminal,
                    });
                    should_summarize = is_terminal;
                }
                if should_summarize {
                    let level = match status {
                        SubagentStatus::Done => NotifyLevel::Info,
                        SubagentStatus::Aborted => NotifyLevel::Warning,
                        _ => NotifyLevel::Error,
                    };
                    self.push_notice(
                        level,
                        format!(
                            "Subagent '{label}' finished: {detail}  (press ↓ then Enter to inspect)"
                        ),
                    );
                }
            }
            AgentEvent::TurnSettled { usage, aborted, .. } => {
                self.commit_active_stream_step();
                self.is_working = false;
                self.queued_steers = 0;
                self.attention = AttentionState::Idle;
                self.turns_completed += 1;
                self.router_metrics.push(RouterTurnMetric {
                    turn_index: self.turns_completed,
                    requested_model: self.model.clone(),
                    resolved_model: self.resolved_model.clone(),
                    tier: self.resolved_tier.clone(),
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cost_usd: usage.cost_usd,
                });
                self.session_usage.input_tokens += usage.input_tokens;
                self.session_usage.output_tokens += usage.output_tokens;
                self.session_usage.cache_read_tokens += usage.cache_read_tokens;
                self.session_usage.cache_write_tokens += usage.cache_write_tokens;
                if let Some(c) = usage.cost_usd {
                    self.session_usage.cost_usd =
                        Some(self.session_usage.cost_usd.unwrap_or(0.0) + c);
                }
                if aborted {
                    self.push_notice(NotifyLevel::Warning, "Turn aborted.");
                }
            }
            AgentEvent::Error { message, .. } => {
                self.commit_active_stream_step();
                self.is_working = false;
                self.attention = AttentionState::Idle;
                self.push_notice(NotifyLevel::Error, message);
            }
        }
    }

    /// Processes a terminal mouse event (wheel scroll + click-drag text selection & auto-copy).
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Vec<AppAction> {
        if self.is_startup_animating() {
            self.skip_startup_animation();
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if let Some(ActiveOverlay::ModelPicker { selected, .. }) = &mut self.overlay {
                    *selected = selected.saturating_sub(3);
                    return Vec::new();
                }
                self.selection = None;
                self.scroll_up(3);
            }
            MouseEventKind::ScrollDown => {
                if let Some(ActiveOverlay::ModelPicker { filter, selected }) = &self.overlay {
                    let count = self.filtered_picker_models(filter).len();
                    let next = (*selected + 3).min(count.saturating_sub(1));
                    if let Some(ActiveOverlay::ModelPicker { selected, .. }) = &mut self.overlay {
                        *selected = next;
                    }
                    return Vec::new();
                }
                self.selection = None;
                self.scroll_down(3);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let pos = (mouse.column, mouse.row);
                self.selection = Some(TextSelection {
                    anchor: pos,
                    current: pos,
                    dragging: true,
                });
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let pos = (mouse.column, mouse.row);
                if let Some(sel) = &mut self.selection {
                    sel.current = pos;
                    sel.dragging = true;
                } else {
                    self.selection = Some(TextSelection {
                        anchor: pos,
                        current: pos,
                        dragging: true,
                    });
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let pos = (mouse.column, mouse.row);
                if let Some(mut sel) = self.selection {
                    sel.current = pos;
                    sel.dragging = false;
                    if sel.is_non_empty() {
                        let (start, end) = sel.normalized();
                        self.selection = Some(sel);
                        return vec![AppAction::CopySelection { start, end }];
                    }
                    self.selection = None;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// Processes a terminal key event and returns any async actions to dispatch.
    #[allow(clippy::too_many_lines)]
    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<AppAction> {
        // Any keypress during the startup animation docks the logo immediately and proceeds.
        if self.is_startup_animating() {
            self.skip_startup_animation();
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl
            && matches!(key.code, KeyCode::Char('c'))
            && let Some(sel) = self.selection.take()
            && sel.is_non_empty()
        {
            let (start, end) = sel.normalized();
            return vec![AppAction::CopySelection { start, end }];
        }
        self.selection = None;

        if self.overlay.is_some() {
            return self.handle_overlay_key(key);
        }

        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        // Global shortcuts.
        if ctrl {
            match key.code {
                KeyCode::Char('c') => {
                    if self.is_working {
                        self.push_notice(NotifyLevel::Warning, "Aborting active turn…");
                        return vec![AppAction::AbortTurn];
                    }
                    if !self.composer.is_empty() {
                        self.composer.clear();
                        return Vec::new();
                    }
                    self.should_quit = true;
                    return vec![AppAction::Quit];
                }
                KeyCode::Char('d') if self.composer.is_empty() => {
                    self.should_quit = true;
                    return vec![AppAction::Quit];
                }
                KeyCode::Char('t') => {
                    self.show_thinking = !self.show_thinking;
                    return Vec::new();
                }
                KeyCode::Char('o') => {
                    self.expand_tools = !self.expand_tools;
                    return Vec::new();
                }
                KeyCode::Char('j') => {
                    self.subagent_bar_focused = false;
                    self.composer.newline();
                    return Vec::new();
                }
                KeyCode::Char('u') => {
                    self.subagent_bar_focused = false;
                    self.composer.kill_to_start();
                    return Vec::new();
                }
                KeyCode::Char('l') => {
                    self.scroll_from_bottom = 0;
                    return Vec::new();
                }
                KeyCode::Char('v') => {
                    return vec![AppAction::PasteClipboardImage];
                }
                KeyCode::Char('g') => {
                    return vec![AppAction::OpenExternalEditor];
                }
                _ => {}
            }
        }

        // Interactive Claude-style subagents strip navigation below the prompt.
        if self.subagent_bar_focused && !self.subagents.is_empty() {
            match key.code {
                KeyCode::Left | KeyCode::Char('h') => {
                    self.subagent_selected = self.subagent_selected.saturating_sub(1);
                    return Vec::new();
                }
                KeyCode::Right | KeyCode::Char('l') => {
                    if self.subagent_selected + 1 < self.subagents.len() {
                        self.subagent_selected += 1;
                    }
                    return Vec::new();
                }
                KeyCode::Up | KeyCode::Esc => {
                    self.subagent_bar_focused = false;
                    return Vec::new();
                }
                KeyCode::Enter => {
                    let idx = self
                        .subagent_selected
                        .min(self.subagents.len().saturating_sub(1));
                    if let Some(sub) = self.subagents.get(idx)
                        && let Some(id) = sub.session_id
                    {
                        self.subagent_bar_focused = false;
                        return vec![AppAction::InspectSubagent {
                            id,
                            label: sub.label.clone(),
                        }];
                    }
                    self.subagent_bar_focused = false;
                    return Vec::new();
                }
                _ => {
                    // Typing returns smoothly to the composer.
                    self.subagent_bar_focused = false;
                }
            }
        }

        // Handle active completion popup navigation before composer movement.
        if let Some(popup) = self
            .composer
            .active_completion(&self.workspace_files, &self.available_models)
        {
            let count = popup_len(&popup);
            match key.code {
                KeyCode::Tab => {
                    let idx = self.popup_selected.min(count.saturating_sub(1));
                    self.composer.apply_completion(&popup, idx);
                    self.popup_selected = 0;
                    return Vec::new();
                }
                KeyCode::Up => {
                    self.popup_selected = self.popup_selected.saturating_sub(1);
                    return Vec::new();
                }
                KeyCode::Down => {
                    if self.popup_selected + 1 < count {
                        self.popup_selected += 1;
                    }
                    return Vec::new();
                }
                KeyCode::PageUp => {
                    self.popup_selected = self.popup_selected.saturating_sub(8);
                    return Vec::new();
                }
                KeyCode::PageDown => {
                    if count > 0 {
                        self.popup_selected = (self.popup_selected + 8).min(count - 1);
                    }
                    return Vec::new();
                }
                KeyCode::Home => {
                    self.popup_selected = 0;
                    return Vec::new();
                }
                KeyCode::End => {
                    if count > 0 {
                        self.popup_selected = count - 1;
                    }
                    return Vec::new();
                }
                KeyCode::Enter if !shift && !alt => {
                    let idx = self.popup_selected.min(count.saturating_sub(1));
                    match &popup {
                        CompletionPopup::Slash { items } => {
                            if let Some(cmd) = items.get(idx) {
                                let takes_arg = matches!(
                                    cmd.name,
                                    "/model"
                                        | "/mode"
                                        | "/theme"
                                        | "/sandbox"
                                        | "/graphics"
                                        | "/effort"
                                        | "/fork"
                                        | "/export"
                                        | "/review"
                                        | "/batch"
                                        | "/worktree"
                                        | "/tasks"
                                        | "/mcp"
                                        | "/mcp add"
                                        | "/mcp auth"
                                        | "/mcp approve"
                                        | "/mcp remove"
                                        | "/mcp proxy"
                                );
                                let exact = self.composer.text().trim() == cmd.name;
                                if exact || !takes_arg {
                                    self.composer.set_text(cmd.name);
                                    self.popup_selected = 0;
                                    return self.submit_composer();
                                }
                            }
                            self.composer.apply_completion(&popup, idx);
                            self.popup_selected = 0;
                            return Vec::new();
                        }
                        CompletionPopup::Models { .. } => {
                            self.composer.apply_completion(&popup, idx);
                            self.popup_selected = 0;
                            return self.submit_composer();
                        }
                        CompletionPopup::Files { .. } => {
                            self.composer.apply_completion(&popup, idx);
                            self.popup_selected = 0;
                            return Vec::new();
                        }
                    }
                }
                KeyCode::Esc => {
                    self.composer.clear();
                    self.popup_selected = 0;
                    return Vec::new();
                }
                _ => {
                    self.popup_selected = 0;
                }
            }
        }

        match key.code {
            KeyCode::BackTab => {
                let next = self
                    .reasoning_effort
                    .map_or(ReasoningEffort::Low, ReasoningEffort::next);
                self.reasoning_effort = Some(next);
                self.set_toast(format!("Reasoning effort: {next}"));
                return vec![AppAction::SetEffort(Some(next))];
            }
            KeyCode::Esc => {
                if self.is_working {
                    self.push_notice(NotifyLevel::Warning, "Aborting active turn…");
                    return vec![AppAction::AbortTurn];
                }
                self.scroll_from_bottom = 0;
            }
            KeyCode::Enter if ctrl => {
                return self.submit_composer_with_steer(true);
            }
            KeyCode::Enter if alt && self.is_working && !self.composer.is_empty() => {
                return self.submit_composer_with_steer(true);
            }
            KeyCode::Enter if shift || alt => {
                self.composer.newline();
            }
            KeyCode::Enter => {
                return self.submit_composer();
            }
            KeyCode::Backspace => {
                if self.composer.is_empty() && !self.queued_followups.is_empty() {
                    if let Some(last) = self.queued_followups.pop() {
                        self.composer.set_text(&last);
                        self.set_toast("Popped queued prompt into composer");
                    }
                } else {
                    self.composer.backspace();
                }
            }
            KeyCode::Delete => self.composer.delete(),
            KeyCode::Left => self.composer.move_left(),
            KeyCode::Right => self.composer.move_right(),
            KeyCode::Up => self.composer.move_up_or_history(),
            KeyCode::Down => {
                let (row, _) = self.composer.cursor();
                let on_last_line = row + 1 >= self.composer.lines().len();
                if on_last_line && !self.subagents.is_empty() && self.composer.is_empty() {
                    self.subagent_bar_focused = true;
                    self.subagent_selected = self
                        .subagent_selected
                        .min(self.subagents.len().saturating_sub(1));
                } else {
                    self.composer.move_down_or_history();
                }
            }
            KeyCode::Home => self.composer.move_home(),
            KeyCode::End => self.composer.move_end(),
            KeyCode::PageUp => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(8);
            }
            KeyCode::PageDown => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(8);
            }
            KeyCode::Char(ch) if !ctrl && !alt => {
                self.composer.insert_char(ch);
            }
            _ => {}
        }
        Vec::new()
    }

    pub fn scroll_up(&mut self, lines: u16) {
        if let Some(ActiveOverlay::SubagentView { scroll, .. }) = &mut self.overlay {
            *scroll = scroll.saturating_sub(lines);
        } else {
            self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(lines);
        }
    }

    pub fn scroll_down(&mut self, lines: u16) {
        if let Some(ActiveOverlay::SubagentView { scroll, .. }) = &mut self.overlay {
            *scroll = scroll.saturating_add(lines);
        } else {
            self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(lines);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_overlay_key(&mut self, key: KeyEvent) -> Vec<AppAction> {
        let Some(mut overlay) = self.overlay.take() else {
            return Vec::new();
        };
        let mut actions = Vec::new();

        match &mut overlay {
            ActiveOverlay::Approval {
                request_id,
                feedback_mode,
                feedback,
                responder,
                ..
            } => {
                if *feedback_mode {
                    match key.code {
                        KeyCode::Esc => {
                            *feedback_mode = false;
                            feedback.clear();
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Enter => {
                            let note = feedback.trim().to_string();
                            let resp = UiResponse::Approval {
                                request_id: request_id.clone(),
                                decision: ApprovalDecision::Deny,
                                feedback: (!note.is_empty()).then_some(note),
                            };
                            if let Some(tx) = responder.take() {
                                let _ = tx.send(Some(resp));
                            }
                        }
                        KeyCode::Backspace => {
                            feedback.pop();
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char(c) => {
                            feedback.push(c);
                            self.overlay = Some(overlay);
                        }
                        _ => {
                            self.overlay = Some(overlay);
                        }
                    }
                    return actions;
                }

                match key.code {
                    KeyCode::Char('a' | 'A' | 'y' | 'Y') | KeyCode::Enter => {
                        let resp = UiResponse::Approval {
                            request_id: request_id.clone(),
                            decision: ApprovalDecision::AllowOnce,
                            feedback: None,
                        };
                        if let Some(tx) = responder.take() {
                            let _ = tx.send(Some(resp));
                        }
                    }
                    KeyCode::Char('s' | 'S') => {
                        let resp = UiResponse::Approval {
                            request_id: request_id.clone(),
                            decision: ApprovalDecision::AllowSession,
                            feedback: None,
                        };
                        if let Some(tx) = responder.take() {
                            let _ = tx.send(Some(resp));
                        }
                    }
                    KeyCode::Char('d' | 'D') | KeyCode::Esc => {
                        let resp = UiResponse::Approval {
                            request_id: request_id.clone(),
                            decision: ApprovalDecision::Deny,
                            feedback: None,
                        };
                        if let Some(tx) = responder.take() {
                            let _ = tx.send(Some(resp));
                        }
                    }
                    KeyCode::Char('f' | 'F') => {
                        *feedback_mode = true;
                        self.overlay = Some(overlay);
                    }
                    _ => {
                        self.overlay = Some(overlay);
                    }
                }
            }
            ActiveOverlay::Select {
                request_id,
                options,
                selected,
                kind,
                ..
            } => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                    self.overlay = Some(overlay);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if *selected + 1 < options.len() {
                        *selected += 1;
                    }
                    self.overlay = Some(overlay);
                }
                KeyCode::Enter => match kind {
                    SelectKind::UiPrompt(tx) => {
                        let resp = UiResponse::Select {
                            request_id: request_id.clone(),
                            selected_index: Some(*selected),
                        };
                        if let Some(sender) = tx.take() {
                            let _ = sender.send(Some(resp));
                        }
                    }
                    SelectKind::ResumeSession(ids) => {
                        if let Some(&id) = ids.get(*selected) {
                            actions.push(AppAction::SwitchSession(id));
                        }
                    }
                    SelectKind::RewindCheckpoint(ids) => {
                        if let Some(id) = ids.get(*selected) {
                            actions.push(AppAction::RewindCheckpoint(id.clone()));
                        }
                    }
                },
                KeyCode::Esc => {
                    if let SelectKind::UiPrompt(tx) = kind
                        && let Some(sender) = tx.take()
                    {
                        let _ = sender.send(Some(UiResponse::Select {
                            request_id: request_id.clone(),
                            selected_index: None,
                        }));
                    }
                }
                _ => {
                    self.overlay = Some(overlay);
                }
            },
            ActiveOverlay::Input {
                request_id,
                value,
                responder,
                ..
            } => match key.code {
                KeyCode::Enter => {
                    let trimmed = value.trim().to_string();
                    let resp = UiResponse::Input {
                        request_id: request_id.clone(),
                        value: (!trimmed.is_empty()).then_some(trimmed),
                    };
                    if let Some(tx) = responder.take() {
                        let _ = tx.send(Some(resp));
                    }
                }
                KeyCode::Esc => {
                    if let Some(tx) = responder.take() {
                        let _ = tx.send(Some(UiResponse::Input {
                            request_id: request_id.clone(),
                            value: None,
                        }));
                    }
                }
                KeyCode::Backspace => {
                    value.pop();
                    self.overlay = Some(overlay);
                }
                KeyCode::Char(c) => {
                    value.push(c);
                    self.overlay = Some(overlay);
                }
                _ => {
                    self.overlay = Some(overlay);
                }
            },
            ActiveOverlay::SubagentView { scroll, .. } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Backspace => {
                    // Close inspector and return to parent session.
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *scroll = scroll.saturating_sub(2);
                    self.overlay = Some(overlay);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = scroll.saturating_add(2);
                    self.overlay = Some(overlay);
                }
                KeyCode::PageUp => {
                    *scroll = scroll.saturating_sub(10);
                    self.overlay = Some(overlay);
                }
                KeyCode::PageDown => {
                    *scroll = scroll.saturating_add(10);
                    self.overlay = Some(overlay);
                }
                _ => {
                    self.overlay = Some(overlay);
                }
            },
            ActiveOverlay::ModelPicker { filter, selected } => {
                let matches = self.filtered_picker_models(filter);
                match key.code {
                    KeyCode::Esc => {}
                    KeyCode::Up => {
                        *selected = selected.saturating_sub(1);
                        self.overlay = Some(overlay);
                    }
                    KeyCode::Down => {
                        if *selected + 1 < matches.len() {
                            *selected += 1;
                        }
                        self.overlay = Some(overlay);
                    }
                    KeyCode::PageUp => {
                        *selected = selected.saturating_sub(8);
                        self.overlay = Some(overlay);
                    }
                    KeyCode::PageDown => {
                        if !matches.is_empty() {
                            *selected = (*selected + 8).min(matches.len() - 1);
                        }
                        self.overlay = Some(overlay);
                    }
                    KeyCode::Home => {
                        *selected = 0;
                        self.overlay = Some(overlay);
                    }
                    KeyCode::End => {
                        if !matches.is_empty() {
                            *selected = matches.len() - 1;
                        }
                        self.overlay = Some(overlay);
                    }
                    KeyCode::Backspace => {
                        filter.pop();
                        *selected = 0;
                        self.overlay = Some(overlay);
                    }
                    KeyCode::Enter => {
                        let chosen = matches
                            .get((*selected).min(matches.len().saturating_sub(1)))
                            .cloned();
                        if let Some(new_model) = chosen {
                            self.model.clone_from(&new_model);
                            self.resolved_model = None;
                            self.resolved_tier = None;
                            self.push_notice(
                                NotifyLevel::Info,
                                format!("✓ Switched model to {}/{}", self.provider, self.model),
                            );
                            actions.push(AppAction::SwitchModel(new_model));
                        }
                    }
                    KeyCode::Char(c)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        filter.push(c);
                        *selected = 0;
                        self.overlay = Some(overlay);
                    }
                    _ => {
                        self.overlay = Some(overlay);
                    }
                }
            }
            ActiveOverlay::McpManager {
                servers,
                perturn_proxy_enabled,
                selected_server,
                selected_tool,
                prompt,
            } => {
                if let Some(active_prompt) = prompt.as_mut() {
                    match key.code {
                        KeyCode::Esc => {
                            *prompt = None;
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Backspace => {
                            match active_prompt {
                                McpModalPrompt::AddServer { value }
                                | McpModalPrompt::BearerToken { value, .. } => {
                                    value.pop();
                                }
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Enter => {
                            let finished = prompt.take();
                            match finished {
                                Some(McpModalPrompt::AddServer { value }) => {
                                    match parse_quick_mcp_add(&value) {
                                        Ok((name, config)) => {
                                            self.set_toast(format!("Adding MCP '{name}'…"));
                                            actions.push(AppAction::Mcp(McpAppCommand::Add {
                                                name,
                                                config,
                                                project: false,
                                            }));
                                        }
                                        Err(msg) => {
                                            self.push_notice(NotifyLevel::Warning, msg);
                                        }
                                    }
                                }
                                Some(McpModalPrompt::BearerToken { server, value }) => {
                                    let tok = value.trim().to_string();
                                    if !tok.is_empty() {
                                        self.set_toast(format!("Authenticating '{server}'…"));
                                        actions.push(AppAction::Mcp(McpAppCommand::Authenticate {
                                            name: server,
                                            bearer_token: Some(tok),
                                        }));
                                    }
                                }
                                None => {}
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char(c)
                            if !key.modifiers.contains(KeyModifiers::CONTROL)
                                && !key.modifiers.contains(KeyModifiers::ALT) =>
                        {
                            match active_prompt {
                                McpModalPrompt::AddServer { value }
                                | McpModalPrompt::BearerToken { value, .. } => {
                                    value.push(c);
                                }
                            }
                            self.overlay = Some(overlay);
                        }
                        _ => {
                            self.overlay = Some(overlay);
                        }
                    }
                    return actions;
                }

                if let Some(ti) = *selected_tool {
                    let cur_srv = servers.get(*selected_server);
                    let tool_count = cur_srv.map_or(0, |s| s.tools.len());
                    match key.code {
                        KeyCode::Esc | KeyCode::Backspace | KeyCode::Left => {
                            *selected_tool = None;
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            *selected_tool = Some(ti.saturating_sub(1));
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if ti + 1 < tool_count {
                                *selected_tool = Some(ti + 1);
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char(' ') => {
                            if let Some(tool) = cur_srv.and_then(|s| s.tools.get(ti)) {
                                let next = tool.policy.cycled();
                                actions.push(AppAction::Mcp(McpAppCommand::Approve {
                                    target: tool.qualified_name.clone(),
                                    policy: next,
                                }));
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char('1' | 'a') => {
                            if let Some(tool) = cur_srv.and_then(|s| s.tools.get(ti)) {
                                actions.push(AppAction::Mcp(McpAppCommand::Approve {
                                    target: tool.qualified_name.clone(),
                                    policy: McpToolPolicy::Allow,
                                }));
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char('2') => {
                            if let Some(tool) = cur_srv.and_then(|s| s.tools.get(ti)) {
                                actions.push(AppAction::Mcp(McpAppCommand::Approve {
                                    target: tool.qualified_name.clone(),
                                    policy: McpToolPolicy::Ask,
                                }));
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char('3' | 'x') => {
                            if let Some(tool) = cur_srv.and_then(|s| s.tools.get(ti)) {
                                actions.push(AppAction::Mcp(McpAppCommand::Approve {
                                    target: tool.qualified_name.clone(),
                                    policy: McpToolPolicy::Deny,
                                }));
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char('A') => {
                            if let Some(srv) = cur_srv {
                                actions.push(AppAction::Mcp(McpAppCommand::Approve {
                                    target: srv.name.clone(),
                                    policy: McpToolPolicy::Allow,
                                }));
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Enter => {
                            if let Some(tool) = cur_srv.and_then(|s| s.tools.get(ti)) {
                                actions.push(AppAction::Mcp(McpAppCommand::ActivateTool {
                                    qualified_name: tool.qualified_name.clone(),
                                }));
                            }
                            self.overlay = Some(overlay);
                        }
                        _ => {
                            self.overlay = Some(overlay);
                        }
                    }
                } else {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('q') => {}
                        KeyCode::Up | KeyCode::Char('k') => {
                            *selected_server = selected_server.saturating_sub(1);
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if *selected_server + 1 < servers.len() {
                                *selected_server += 1;
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Enter | KeyCode::Right => {
                            if servers
                                .get(*selected_server)
                                .is_some_and(|s| !s.tools.is_empty())
                            {
                                *selected_tool = Some(0);
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char('a') => {
                            *prompt = Some(McpModalPrompt::AddServer {
                                value: String::new(),
                            });
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char('t') => {
                            if let Some(srv) = servers.get(*selected_server) {
                                self.set_toast(if srv.is_perturn_proxy {
                                    "Opening Perturn MCP portal…".to_string()
                                } else {
                                    format!("Authenticating '{}'…", srv.name)
                                });
                                actions.push(AppAction::Mcp(McpAppCommand::Authenticate {
                                    name: srv.name.clone(),
                                    bearer_token: None,
                                }));
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char('b') => {
                            if let Some(srv) = servers.get(*selected_server)
                                && !srv.is_perturn_proxy
                            {
                                *prompt = Some(McpModalPrompt::BearerToken {
                                    server: srv.name.clone(),
                                    value: String::new(),
                                });
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char('p') => {
                            let next = !*perturn_proxy_enabled;
                            self.set_toast(if next {
                                "Enabling Perturn MCP proxy…"
                            } else {
                                "Disabling Perturn MCP proxy…"
                            });
                            actions.push(AppAction::Mcp(McpAppCommand::SetProxy(Some(next))));
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char('r') => {
                            self.set_toast("Reloading MCP servers…");
                            actions.push(AppAction::Mcp(McpAppCommand::Reload));
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char('d') => {
                            if let Some(srv) = servers.get(*selected_server)
                                && !srv.is_perturn_proxy
                            {
                                let project = srv.scope == "project";
                                actions.push(AppAction::Mcp(McpAppCommand::Remove {
                                    name: srv.name.clone(),
                                    project,
                                }));
                            }
                            self.overlay = Some(overlay);
                        }
                        KeyCode::Char('T') => {
                            self.set_toast("Trusting workspace .perturn/…");
                            actions.push(AppAction::Mcp(McpAppCommand::TrustWorkspace));
                            self.overlay = Some(overlay);
                        }
                        _ => {
                            self.overlay = Some(overlay);
                        }
                    }
                }
            }
            ActiveOverlay::PluginManager { plugins, selected } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {}
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                    self.overlay = Some(overlay);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if *selected + 1 < plugins.len() {
                        *selected += 1;
                    }
                    self.overlay = Some(overlay);
                }
                KeyCode::Char(' ') => {
                    if let Some(p) = plugins.get(*selected) {
                        actions.push(AppAction::Plugins(PluginAppCommand::SetEnabled {
                            id: p.id.clone(),
                            enabled: !p.enabled,
                        }));
                    }
                    self.overlay = Some(overlay);
                }
                KeyCode::Char('a') => {
                    if let Some(p) = plugins.get(*selected) {
                        actions.push(AppAction::Plugins(PluginAppCommand::Approve {
                            id: p.id.clone(),
                        }));
                    }
                    self.overlay = Some(overlay);
                }
                KeyCode::Char('r') => {
                    self.set_toast("Reloading plugins…");
                    actions.push(AppAction::Plugins(PluginAppCommand::Reload));
                    self.overlay = Some(overlay);
                }
                KeyCode::Char('d') => {
                    if let Some(p) = plugins.get(*selected) {
                        actions.push(AppAction::Plugins(PluginAppCommand::Remove {
                            id: p.id.clone(),
                        }));
                    }
                    self.overlay = Some(overlay);
                }
                _ => {
                    self.overlay = Some(overlay);
                }
            },
        }

        actions
    }

    #[allow(clippy::too_many_lines)]
    fn submit_composer(&mut self) -> Vec<AppAction> {
        self.submit_composer_with_steer(false)
    }

    /// Pops the next queued follow-up prompt (when idle) and prepares a turn submission.
    pub fn take_next_followup_action(&mut self) -> Option<AppAction> {
        if self.is_working || self.queued_followups.is_empty() {
            return None;
        }
        let next = self.queued_followups.remove(0);
        self.commit_active_stream_step();
        self.transcript.push(TranscriptEntry::User {
            text: next.clone(),
            images: Vec::new(),
        });
        self.is_working = true;
        Some(AppAction::SubmitTurn {
            blocks: vec![ContentBlock::Text { text: next }],
            mode: self.turn_mode.clone(),
        })
    }

    #[allow(clippy::too_many_lines)]
    fn submit_composer_with_steer(&mut self, force_steer: bool) -> Vec<AppAction> {
        let raw = self.composer.text();
        let trimmed = raw.trim();
        if trimmed.is_empty() && self.attached_images.is_empty() {
            return Vec::new();
        }
        let history_entry = redact_history_entry(trimmed);
        self.composer.push_history(&history_entry);
        self.composer.clear();
        self.scroll_from_bottom = 0;

        // While a turn is running, Enter queues a follow-up prompt for after settlement,
        // while Ctrl+Enter / Alt+Enter sends an immediate mid-turn steer.
        if self.is_working && !trimmed.starts_with('/') {
            if force_steer {
                self.queued_steers += 1;
                self.push_notice(NotifyLevel::Info, format!("Steer sent: {trimmed}"));
                return vec![AppAction::Steer(trimmed.to_string())];
            }
            self.queued_followups.push(trimmed.to_string());
            let count = self.queued_followups.len();
            self.set_toast(format!("Queued follow-up #{count}"));
            return Vec::new();
        }

        // Inline shell escape: `!git status` runs locally without spending LLM tokens.
        if let Some(shell_cmd) = trimmed.strip_prefix('!') {
            let cmd = shell_cmd.trim();
            if !cmd.is_empty() {
                return vec![AppAction::RunShellEscape(cmd.to_string())];
            }
            return Vec::new();
        }

        // Slash commands.
        if trimmed.starts_with('/') {
            return self.handle_slash_command(trimmed);
        }

        // Normal user prompt (with optional attached resized inline-previewed images).
        let images = std::mem::take(&mut self.attached_images);
        let mut previews = Vec::with_capacity(images.len());
        let mut blocks = Vec::with_capacity(images.len() + 1);
        if !trimmed.is_empty() {
            blocks.push(ContentBlock::Text {
                text: trimmed.to_string(),
            });
        }
        for img in images {
            previews.push(InlineImagePreview {
                label: format!("{} ({}x{})", img.label, img.width, img.height),
                lines: img.preview_lines,
            });
            blocks.push(img.block);
        }

        self.commit_active_stream_step();
        self.transcript.push(TranscriptEntry::User {
            text: trimmed.to_string(),
            images: previews,
        });
        self.is_working = true;
        vec![AppAction::SubmitTurn {
            blocks,
            mode: self.turn_mode.clone(),
        }]
    }

    fn reject_if_working(&mut self) -> bool {
        if self.is_working {
            self.push_notice(
                NotifyLevel::Warning,
                "Wait for the current turn to finish or press Esc to abort first.",
            );
            return true;
        }
        false
    }

    #[allow(clippy::too_many_lines)]
    fn handle_slash_command(&mut self, input: &str) -> Vec<AppAction> {
        let mut parts = input.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let rest: Vec<&str> = parts.collect();

        match cmd {
            "/exit" | "/quit" => {
                self.should_quit = true;
                vec![AppAction::Quit]
            }
            "/help" => {
                let mut lines = vec![
                    "Keybindings: Enter submit · Shift/Alt+Enter or Ctrl+J newline · ↓ subagent bar · Ctrl+T thinking · Ctrl+O diffs · PageUp/Down scroll · Esc/Ctrl+C abort · !cmd shell · @path files".to_string(),
                ];
                for sc in SLASH_COMMANDS {
                    lines.push(format!("  {:<28} {}", sc.usage, sc.description));
                }
                self.push_notice(NotifyLevel::Info, lines.join("\n"));
                Vec::new()
            }
            "/model" => {
                if let Some(new_model) = rest.first() {
                    self.model = (*new_model).to_string();
                    self.resolved_model = None;
                    self.resolved_tier = None;
                    if !self.available_models.contains(&self.model) {
                        self.available_models.insert(0, self.model.clone());
                    }
                    self.push_notice(
                        NotifyLevel::Info,
                        format!("✓ Switched model to {}/{}", self.provider, self.model),
                    );
                    vec![AppAction::SwitchModel(self.model.clone())]
                } else {
                    self.open_model_picker();
                    vec![AppAction::RefreshModels]
                }
            }
            "/mcp" => self.handle_mcp_slash(&rest),
            "/plugins" | "/plugin" => self.handle_plugins_slash(&rest),
            "/plan" => {
                if self.turn_mode == TurnMode::Plan {
                    self.turn_mode = TurnMode::Agent;
                    self.push_notice(
                        NotifyLevel::Info,
                        "Switched from PLAN mode back to AGENT mode (full tools enabled).",
                    );
                } else {
                    self.turn_mode = TurnMode::Plan;
                    self.push_notice(
                        NotifyLevel::Info,
                        "Turn mode set to PLAN (read-only exploration; Perturn will propose a plan before editing).",
                    );
                }
                Vec::new()
            }
            "/rewind" => {
                if self.reject_if_working() {
                    return Vec::new();
                }
                vec![AppAction::RequestRewindList]
            }
            "/memory" => vec![AppAction::RequestMemoryList],
            "/tasks" => {
                if rest.first().copied() == Some("kill")
                    && let Some(&id) = rest.get(1)
                {
                    vec![AppAction::KillBackgroundTask(id.to_string())]
                } else {
                    vec![AppAction::RequestTasksList]
                }
            }
            "/diff" => vec![AppAction::RequestDiff],
            "/batch" => {
                if self.reject_if_working() {
                    return Vec::new();
                }
                if !matches!(self.turn_mode, TurnMode::Agent) {
                    self.push_notice(
                        NotifyLevel::Warning,
                        "/batch requires AGENT mode (run `/mode agent` first).",
                    );
                    return Vec::new();
                }
                let goal = rest.join(" ").trim().to_string();
                if goal.is_empty() {
                    self.push_notice(
                        NotifyLevel::Warning,
                        "Usage: /batch <goal to decompose across parallel git worktrees>",
                    );
                    return Vec::new();
                }
                let prompt = format!(
                    "Decompose the following goal into independent, non-overlapping subtasks and execute them in parallel isolated git worktrees using the `batch` tool (set `merge: false` unless explicitly requested so changes can be reviewed safely). Summarize each worktree's branch, changed files, test results, and merge readiness.\n\nGoal:\n{goal}"
                );
                self.commit_active_stream_step();
                self.transcript.push(TranscriptEntry::User {
                    text: format!("/batch {goal}"),
                    images: Vec::new(),
                });
                self.is_working = true;
                vec![AppAction::SubmitTurn {
                    blocks: vec![ContentBlock::Text { text: prompt }],
                    mode: TurnMode::Agent,
                }]
            }
            "/worktree" => match rest.first().copied() {
                None | Some("list" | "ls") => {
                    vec![AppAction::Worktree(WorktreeAppCommand::List)]
                }
                Some("create" | "new") => {
                    let label = rest
                        .get(1..)
                        .map(|s| s.join(" ").trim().to_string())
                        .filter(|s| !s.is_empty());
                    vec![AppAction::Worktree(WorktreeAppCommand::Create(label))]
                }
                Some("diff") => {
                    if let Some(&target) = rest.get(1) {
                        vec![AppAction::Worktree(WorktreeAppCommand::Diff(
                            target.to_string(),
                        ))]
                    } else {
                        self.push_notice(
                            NotifyLevel::Warning,
                            "Usage: /worktree diff <branch-or-name>",
                        );
                        Vec::new()
                    }
                }
                Some("merge") => {
                    if let Some(&target) = rest.get(1) {
                        let remove = rest.iter().skip(2).any(|a| *a == "--remove" || *a == "-r");
                        vec![AppAction::Worktree(WorktreeAppCommand::Merge {
                            target: target.to_string(),
                            remove,
                        })]
                    } else {
                        self.push_notice(
                            NotifyLevel::Warning,
                            "Usage: /worktree merge <branch-or-name> [--remove]",
                        );
                        Vec::new()
                    }
                }
                Some("remove" | "rm" | "delete") => {
                    if let Some(&target) = rest.get(1) {
                        vec![AppAction::Worktree(WorktreeAppCommand::Remove(
                            target.to_string(),
                        ))]
                    } else {
                        self.push_notice(
                            NotifyLevel::Warning,
                            "Usage: /worktree remove <branch-or-name>",
                        );
                        Vec::new()
                    }
                }
                Some("prune") => {
                    let force = rest
                        .iter()
                        .skip(1)
                        .any(|a| *a == "--all" || *a == "--force");
                    vec![AppAction::Worktree(WorktreeAppCommand::Prune { force })]
                }
                _ => {
                    self.push_notice(
                        NotifyLevel::Warning,
                        "Usage: /worktree [list | create [label] | diff <name> | merge <name> [--remove] | remove <name> | prune [--all]]",
                    );
                    Vec::new()
                }
            },
            "/router" => {
                let report =
                    format_router_dashboard(&self.provider, &self.model, &self.router_metrics);
                self.push_notice(NotifyLevel::Info, report);
                Vec::new()
            }
            "/mode" => match rest.first().copied() {
                Some("agent") => {
                    self.turn_mode = TurnMode::Agent;
                    self.push_notice(NotifyLevel::Info, "Turn mode set to AGENT (full tools).");
                    Vec::new()
                }
                Some("ask") => {
                    self.turn_mode = TurnMode::Ask;
                    self.push_notice(NotifyLevel::Info, "Turn mode set to ASK (read-only).");
                    Vec::new()
                }
                Some("plan") => {
                    self.turn_mode = TurnMode::Plan;
                    self.push_notice(
                        NotifyLevel::Info,
                        "Turn mode set to PLAN (read-only planning).",
                    );
                    Vec::new()
                }
                Some("edit") => {
                    let files: Vec<String> = rest[1..].iter().map(|s| (*s).to_string()).collect();
                    let label = if files.is_empty() {
                        "no files specified".to_string()
                    } else {
                        files.join(", ")
                    };
                    self.turn_mode = TurnMode::Edit {
                        allowed_files: files,
                    };
                    self.push_notice(
                        NotifyLevel::Info,
                        format!("Turn mode set to EDIT ({label})."),
                    );
                    Vec::new()
                }
                _ => {
                    self.push_notice(
                        NotifyLevel::Warning,
                        "Usage: /mode agent | ask | plan | edit <file1> [file2...]",
                    );
                    Vec::new()
                }
            },
            "/init" => {
                if self.reject_if_working() {
                    return Vec::new();
                }
                let prompt = "Inspect this repository (README, build manifests, directory layout, tests, and linters) and create or update a concise `AGENTS.md` at the workspace root documenting the project overview, key directories, build/test/lint commands, and coding conventions. Keep it practical and under 120 lines.";
                self.commit_active_stream_step();
                self.transcript.push(TranscriptEntry::User {
                    text: "/init".to_string(),
                    images: Vec::new(),
                });
                self.is_working = true;
                vec![AppAction::SubmitTurn {
                    blocks: vec![ContentBlock::Text {
                        text: prompt.to_string(),
                    }],
                    mode: self.turn_mode.clone(),
                }]
            }
            "/review" => {
                if self.reject_if_working() {
                    return Vec::new();
                }
                let diff_target = rest.first().copied();
                let diff_cmd = match diff_target {
                    Some(base) => format!("git diff {base}...HEAD"),
                    None => "git status --short && git diff".to_string(),
                };
                let prompt = format!(
                    "Run `{diff_cmd}` and provide a concise code review of the changes: highlight bugs, security issues, edge cases, or missing tests with exact file paths and line numbers."
                );
                self.commit_active_stream_step();
                self.transcript.push(TranscriptEntry::User {
                    text: match diff_target {
                        Some(base) => format!("/review {base}"),
                        None => "/review".to_string(),
                    },
                    images: Vec::new(),
                });
                self.is_working = true;
                vec![AppAction::SubmitTurn {
                    blocks: vec![ContentBlock::Text { text: prompt }],
                    mode: TurnMode::Ask,
                }]
            }
            "/effort" => {
                if let Some(&arg) = rest.first() {
                    if let Ok(effort) = arg.parse::<ReasoningEffort>() {
                        self.reasoning_effort = Some(effort);
                        self.push_notice(
                            NotifyLevel::Info,
                            format!("Reasoning effort set to {effort}."),
                        );
                        vec![AppAction::SetEffort(Some(effort))]
                    } else {
                        self.push_notice(
                            NotifyLevel::Warning,
                            "Usage: /effort [off|low|medium|high|max] (or press Shift+Tab to cycle)",
                        );
                        Vec::new()
                    }
                } else {
                    let next = self
                        .reasoning_effort
                        .map_or(ReasoningEffort::Low, ReasoningEffort::next);
                    self.reasoning_effort = Some(next);
                    self.push_notice(
                        NotifyLevel::Info,
                        format!("Reasoning effort cycled to {next}."),
                    );
                    vec![AppAction::SetEffort(Some(next))]
                }
            }
            "/sandbox" => {
                let next_turn_note = if self.is_working {
                    " (applies to next turn)"
                } else {
                    ""
                };
                if let Some(&arg) = rest.first() {
                    if let Ok(mode) = arg.parse::<SandboxMode>() {
                        self.sandbox_mode = mode;
                        let backend = detect_sandbox_backend(mode);
                        self.push_notice(
                            NotifyLevel::Info,
                            format!(
                                "OS sandbox mode set to {mode} (backend: {backend}){next_turn_note}."
                            ),
                        );
                        vec![AppAction::SetSandbox(mode)]
                    } else {
                        self.push_notice(
                            NotifyLevel::Warning,
                            "Usage: /sandbox [off|read-only|workspace-write|workspace-offline]",
                        );
                        Vec::new()
                    }
                } else {
                    let next = self.sandbox_mode.next();
                    self.sandbox_mode = next;
                    let backend = detect_sandbox_backend(next);
                    self.push_notice(
                        NotifyLevel::Info,
                        format!(
                            "OS sandbox mode cycled to {next} (backend: {backend}){next_turn_note}."
                        ),
                    );
                    vec![AppAction::SetSandbox(next)]
                }
            }
            "/graphics" => {
                if let Some(&arg) = rest.first() {
                    match arg.parse::<GraphicsPreference>() {
                        Ok(pref) => {
                            let resolved = pref.resolve();
                            self.graphics_protocol = resolved;
                            self.push_notice(
                                NotifyLevel::Info,
                                format!(
                                    "Terminal graphics protocol set to {} (preference: {}).",
                                    resolved.label(),
                                    pref.label()
                                ),
                            );
                        }
                        Err(_) => {
                            self.push_notice(
                                NotifyLevel::Warning,
                                "Usage: /graphics [auto|kitty|iterm2|sixel|half-block]",
                            );
                        }
                    }
                } else {
                    let next = self.graphics_protocol.next();
                    self.graphics_protocol = next;
                    self.push_notice(
                        NotifyLevel::Info,
                        format!("Terminal graphics protocol cycled to {}.", next.label()),
                    );
                }
                Vec::new()
            }
            "/fork" => {
                if self.reject_if_working() {
                    return Vec::new();
                }
                let title = (!rest.is_empty()).then(|| rest.join(" "));
                vec![AppAction::ForkSession(title)]
            }
            "/export" => {
                let path = (!rest.is_empty()).then(|| rest.join(" "));
                vec![AppAction::ExportSession(path)]
            }
            "/queue" => {
                if rest.first().copied() == Some("clear") {
                    let cleared = self.queued_followups.len();
                    self.queued_followups.clear();
                    self.push_notice(
                        NotifyLevel::Info,
                        format!("Cleared {cleared} queued follow-up prompt(s)."),
                    );
                } else if self.queued_followups.is_empty() {
                    self.push_notice(NotifyLevel::Info, "No follow-up prompts queued.");
                } else {
                    let mut lines = vec![format!(
                        "Queued follow-ups ({}):",
                        self.queued_followups.len()
                    )];
                    for (idx, q) in self.queued_followups.iter().enumerate() {
                        lines.push(format!("  {}. {q}", idx + 1));
                    }
                    lines.push(
                        "  (Press Backspace in empty prompt to edit last, or `/queue clear`)"
                            .to_string(),
                    );
                    self.push_notice(NotifyLevel::Info, lines.join("\n"));
                }
                Vec::new()
            }
            "/new" | "/clear" => {
                if self.reject_if_working() {
                    return Vec::new();
                }
                self.transcript.clear();
                self.discard_active_stream_step();
                self.subagents.clear();
                self.subagent_bar_focused = false;
                self.queued_followups.clear();
                self.resolved_model = None;
                self.resolved_tier = None;
                self.context_used = 0;
                self.session_usage = TokenUsage::default();
                self.turns_completed = 0;
                vec![AppAction::NewSession]
            }
            "/resume" => {
                if self.reject_if_working() {
                    return Vec::new();
                }
                vec![AppAction::RequestResumeList]
            }
            "/sessions" => vec![AppAction::RequestSessionsList],
            "/compact" => {
                if self.reject_if_working() {
                    return Vec::new();
                }
                self.is_working = true;
                self.push_notice(NotifyLevel::Info, "Compacting earlier conversation turns…");
                vec![AppAction::CompactSession]
            }
            "/context" => vec![AppAction::RequestContextBudget],
            "/cost" => {
                let u = &self.session_usage;
                let cost = u
                    .cost_usd
                    .map_or_else(|| "n/a".to_string(), |c| format!("${c:.4}"));
                let model_info = match (&self.resolved_model, &self.resolved_tier) {
                    (Some(m), Some(t)) => format!("{}/{} -> {m} [{t}]", self.provider, self.model),
                    (Some(m), None) => format!("{}/{} -> {m}", self.provider, self.model),
                    (None, _) => format!("{}/{}", self.provider, self.model),
                };
                self.push_notice(
                    NotifyLevel::Info,
                    format!(
                        "Session usage ({} turns | {model_info}):\n  input={} · output={} · cache_read={} · cache_write={} · spend={cost}",
                        self.turns_completed,
                        u.input_tokens,
                        u.output_tokens,
                        u.cache_read_tokens,
                        u.cache_write_tokens
                    ),
                );
                Vec::new()
            }
            "/theme" => {
                let next = match rest.first().copied() {
                    Some("dark") => ThemeKind::Dark,
                    Some("light") => ThemeKind::Light,
                    _ => self.theme.kind.toggled(),
                };
                self.theme = Theme::for_kind(next);
                self.push_notice(
                    NotifyLevel::Info,
                    format!("Theme switched to {}.", next.as_str()),
                );
                Vec::new()
            }
            "/thinking" => {
                self.show_thinking = !self.show_thinking;
                let state = if self.show_thinking {
                    "expanded"
                } else {
                    "collapsed"
                };
                self.push_notice(NotifyLevel::Info, format!("Thinking blocks {state}."));
                Vec::new()
            }
            "/tools" => {
                self.expand_tools = !self.expand_tools;
                let state = if self.expand_tools {
                    "expanded"
                } else {
                    "compact"
                };
                self.push_notice(NotifyLevel::Info, format!("Tool cards {state}."));
                Vec::new()
            }
            "/attach" => {
                self.push_notice(
                    NotifyLevel::Info,
                    "`/attach` is now a built-in agent tool (`attach_image`) supporting PNG, JPEG, WebP, GIF, and SVG. Ask Perturn directly (e.g. \"show me logo.svg\") and it will render the image inline.",
                );
                Vec::new()
            }
            other => {
                // Check plugin-contributed slash commands (e.g. `/commit`, `/board`).
                let bare = other.trim_start_matches('/');
                if let Some(pcmd) = self
                    .plugin_commands
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(bare))
                    .cloned()
                {
                    if self.reject_if_working() {
                        return Vec::new();
                    }
                    let arg_str = rest.join(" ");
                    let expanded = pcmd.render_prompt(&arg_str);
                    self.commit_active_stream_step();
                    self.transcript.push(TranscriptEntry::User {
                        text: format!("/{} {arg_str}", pcmd.name).trim().to_string(),
                        images: Vec::new(),
                    });
                    self.is_working = true;
                    return vec![AppAction::SubmitTurn {
                        blocks: vec![ContentBlock::Text { text: expanded }],
                        mode: self.turn_mode.clone(),
                    }];
                }
                // Check discovered SKILL.md packs (e.g. `/aws-cdk` from `.agents/skills/` or `.claude/skills/`).
                if let Some(skill) = self
                    .available_skills
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(bare))
                    .cloned()
                {
                    if self.reject_if_working() {
                        return Vec::new();
                    }
                    let arg_str = rest.join(" ");
                    self.commit_active_stream_step();
                    self.transcript.push(TranscriptEntry::User {
                        text: format!("/{} {arg_str}", skill.name).trim().to_string(),
                        images: Vec::new(),
                    });
                    self.is_working = true;
                    return vec![AppAction::InvokeSkill {
                        name: skill.name,
                        args: arg_str,
                    }];
                }
                self.push_notice(
                    NotifyLevel::Warning,
                    format!("Unknown command '{other}'. Type /help for available commands."),
                );
                Vec::new()
            }
        }
    }

    fn handle_plugins_slash(&mut self, args: &[&str]) -> Vec<AppAction> {
        let Some(&sub) = args.first() else {
            return vec![AppAction::Plugins(PluginAppCommand::OpenManager)];
        };
        let rest = &args[1..];
        match sub {
            "list" => vec![AppAction::Plugins(PluginAppCommand::List)],
            "reload" => vec![AppAction::Plugins(PluginAppCommand::Reload)],
            "install" => {
                if let Some(&src) = rest.first() {
                    vec![AppAction::Plugins(PluginAppCommand::Install {
                        source: src.to_string(),
                    })]
                } else {
                    self.push_notice(
                        NotifyLevel::Warning,
                        "Usage: /plugins install <path | official:git-workflow|code-quality|security-guard|perturn-team>",
                    );
                    Vec::new()
                }
            }
            "enable" | "disable" => {
                if let Some(&id) = rest.first() {
                    vec![AppAction::Plugins(PluginAppCommand::SetEnabled {
                        id: id.to_string(),
                        enabled: sub == "enable",
                    })]
                } else {
                    self.push_notice(NotifyLevel::Warning, format!("Usage: /plugins {sub} <id>"));
                    Vec::new()
                }
            }
            "approve" => {
                if let Some(&id) = rest.first() {
                    vec![AppAction::Plugins(PluginAppCommand::Approve {
                        id: id.to_string(),
                    })]
                } else {
                    self.push_notice(NotifyLevel::Warning, "Usage: /plugins approve <id>");
                    Vec::new()
                }
            }
            "remove" | "rm" => {
                if let Some(&id) = rest.first() {
                    vec![AppAction::Plugins(PluginAppCommand::Remove {
                        id: id.to_string(),
                    })]
                } else {
                    self.push_notice(NotifyLevel::Warning, "Usage: /plugins remove <id>");
                    Vec::new()
                }
            }
            other => {
                self.push_notice(
                    NotifyLevel::Warning,
                    format!(
                        "Unknown `/plugins {other}`. Try `/plugins`, `/plugins list`, `/plugins install`, `/plugins enable`, `/plugins disable`, `/plugins approve`, `/plugins remove`, or `/plugins reload`."
                    ),
                );
                Vec::new()
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_mcp_slash(&mut self, args: &[&str]) -> Vec<AppAction> {
        let Some(&sub) = args.first() else {
            return vec![AppAction::Mcp(McpAppCommand::OpenManager)];
        };
        let rest = &args[1..];
        match sub {
            "list" => vec![AppAction::Mcp(McpAppCommand::List)],
            "reload" => {
                self.set_toast("Reloading MCP servers…");
                vec![AppAction::Mcp(McpAppCommand::Reload)]
            }
            "tools" => vec![AppAction::Mcp(McpAppCommand::ShowTools {
                server: rest.first().map(|s| (*s).to_string()),
            })],
            "proxy" => {
                let setting = match rest.first().copied() {
                    Some("on" | "enable" | "true") => Some(true),
                    Some("off" | "disable" | "false") => Some(false),
                    _ => None,
                };
                vec![AppAction::Mcp(McpAppCommand::SetProxy(setting))]
            }
            "trust" => {
                self.set_toast("Trusting workspace .perturn/…");
                vec![AppAction::Mcp(McpAppCommand::TrustWorkspace)]
            }
            "remove" | "rm" => {
                let mut project = false;
                let mut name = None;
                for tok in rest {
                    if *tok == "--project" {
                        project = true;
                    } else if name.is_none() {
                        name = Some((*tok).to_string());
                    }
                }
                if let Some(srv) = name {
                    vec![AppAction::Mcp(McpAppCommand::Remove { name: srv, project })]
                } else {
                    self.push_notice(
                        NotifyLevel::Warning,
                        "Usage: /mcp remove <name> [--project]",
                    );
                    Vec::new()
                }
            }
            "auth" | "login" => {
                let Some(&server) = rest.first() else {
                    self.push_notice(
                        NotifyLevel::Warning,
                        "Usage: /mcp auth <server> [--token <bearer>]",
                    );
                    return Vec::new();
                };
                let mut token = None;
                let mut i = 1;
                while i < rest.len() {
                    if (rest[i] == "--token" || rest[i] == "-t") && i + 1 < rest.len() {
                        token = Some(rest[i + 1].to_string());
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                self.set_toast(format!("Authenticating MCP '{server}'…"));
                vec![AppAction::Mcp(McpAppCommand::Authenticate {
                    name: server.to_string(),
                    bearer_token: token,
                })]
            }
            "approve" => {
                let Some(&target) = rest.first() else {
                    self.push_notice(
                        NotifyLevel::Warning,
                        "Usage: /mcp approve <server|tool> [allow|ask|deny]",
                    );
                    return Vec::new();
                };
                let policy = match rest.get(1).copied() {
                    Some("ask") => McpToolPolicy::Ask,
                    Some("deny" | "block") => McpToolPolicy::Deny,
                    _ => McpToolPolicy::Allow,
                };
                vec![AppAction::Mcp(McpAppCommand::Approve {
                    target: target.to_string(),
                    policy,
                })]
            }
            "add" => match parse_mcp_add_slash(rest) {
                Ok((name, config, project)) => {
                    self.set_toast(format!("Adding MCP '{name}'…"));
                    vec![AppAction::Mcp(McpAppCommand::Add {
                        name,
                        config,
                        project,
                    })]
                }
                Err(msg) => {
                    self.push_notice(NotifyLevel::Warning, msg);
                    Vec::new()
                }
            },
            other => {
                self.push_notice(
                    NotifyLevel::Warning,
                    format!(
                        "Unknown `/mcp {other}`. Try `/mcp` (modal), `/mcp list`, `/mcp add`, `/mcp auth`, `/mcp tools`, `/mcp approve`, `/mcp proxy`, `/mcp remove`, or `/mcp reload`."
                    ),
                );
                Vec::new()
            }
        }
    }
}

fn parse_quick_mcp_add(raw: &str) -> Result<(String, McpServerConfig), String> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() < 2 {
        return Err("Enter `<name> <https://url>` or `<name> <command> [args...]`".to_string());
    }
    let name = parts[0].to_string();
    let second = parts[1];
    if second.starts_with("http://") || second.starts_with("https://") {
        let auth = match parts.get(2).copied() {
            Some("oauth") => McpServerAuth::OAuth {
                client_id: None,
                scope: None,
            },
            Some("bearer") => McpServerAuth::Bearer,
            _ => McpServerAuth::None,
        };
        Ok((
            name,
            McpServerConfig::StreamableHttp {
                url: second.to_string(),
                headers: BTreeMap::new(),
                auth,
            },
        ))
    } else {
        Ok((
            name,
            McpServerConfig::Stdio {
                command: second.to_string(),
                args: parts[2..].iter().map(|s| (*s).to_string()).collect(),
                env: BTreeMap::new(),
            },
        ))
    }
}

fn parse_mcp_add_slash(args: &[&str]) -> Result<(String, McpServerConfig, bool), String> {
    let Some(&name) = args.first() else {
        return Err(
            "Usage: /mcp add <name> --url <url> [--auth none|bearer|oauth] [--project]  OR  /mcp add <name> --command <cmd> [args...]".to_string(),
        );
    };
    let rest = &args[1..];
    if rest.is_empty() {
        return Err("Provide `--url <url>` or `--command <cmd>` (or shorthand URL)".to_string());
    }
    // Support concise shorthand: `/mcp add linear https://mcp.linear.app/mcp`
    if !rest[0].starts_with("--") {
        let joined = args.join(" ");
        let (n, cfg) = parse_quick_mcp_add(&joined)?;
        return Ok((n, cfg, false));
    }

    let mut url: Option<String> = None;
    let mut command: Option<String> = None;
    let mut cmd_args: Vec<String> = Vec::new();
    let mut auth = McpServerAuth::None;
    let mut project = false;

    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            "--url" if i + 1 < rest.len() => {
                url = Some(rest[i + 1].to_string());
                i += 2;
            }
            "--command" if i + 1 < rest.len() => {
                command = Some(rest[i + 1].to_string());
                i += 2;
                while i < rest.len() && !matches!(rest[i], "--project" | "--url" | "--auth") {
                    cmd_args.push(rest[i].to_string());
                    i += 1;
                }
            }
            "--auth" if i + 1 < rest.len() => {
                auth = match rest[i + 1] {
                    "bearer" => McpServerAuth::Bearer,
                    "oauth" => McpServerAuth::OAuth {
                        client_id: None,
                        scope: None,
                    },
                    _ => McpServerAuth::None,
                };
                i += 2;
            }
            "--project" => {
                project = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    if let Some(u) = url {
        Ok((
            name.to_string(),
            McpServerConfig::StreamableHttp {
                url: u,
                headers: BTreeMap::new(),
                auth,
            },
            project,
        ))
    } else if let Some(cmd) = command {
        Ok((
            name.to_string(),
            McpServerConfig::Stdio {
                command: cmd,
                args: cmd_args,
                env: BTreeMap::new(),
            },
            project,
        ))
    } else {
        Err("Provide either `--url <url>` or `--command <cmd>`.".to_string())
    }
}

fn redact_history_entry(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut redact_next = false;
    let mut start = 0usize;

    while start < input.len() {
        if let Some(ch) = input[start..].chars().next()
            && ch.is_whitespace()
        {
            out.push(ch);
            start += ch.len_utf8();
            continue;
        }
        let end = input[start..]
            .find(char::is_whitespace)
            .map_or(input.len(), |rel| start + rel);
        let token = &input[start..end];

        if redact_next {
            out.push_str("[REDACTED]");
            redact_next = false;
        } else if token == "--token" || token == "-t" {
            out.push_str(token);
            redact_next = true;
        } else if token.starts_with("--token=") {
            out.push_str("--token=[REDACTED]");
        } else if token.starts_with("-t=") {
            out.push_str("-t=[REDACTED]");
        } else {
            out.push_str(token);
        }
        start = end;
    }

    out
}

fn popup_len(popup: &CompletionPopup) -> usize {
    match popup {
        CompletionPopup::Slash { items } => items.len(),
        CompletionPopup::Models { items, .. } | CompletionPopup::Files { items, .. } => items.len(),
    }
}

fn seed_models_for_provider(provider: &str, active_model: &str) -> Vec<String> {
    let mut out = Vec::new();
    if provider.eq_ignore_ascii_case("perturn") {
        out.push("auto".to_string());
    }
    if !active_model.is_empty() && !out.iter().any(|m| m == active_model) {
        out.push(active_model.to_string());
    }
    let defaults: &[&str] = match provider.to_ascii_lowercase().as_str() {
        "perturn" => &[
            "auto",
            "anthropic/claude-sonnet-4",
            "anthropic/claude-opus-4",
            "openai/gpt-5",
            "openai/gpt-4.1",
            "google/gemini-2.5-pro",
            "google/gemini-2.5-flash",
            "deepseek/deepseek-r1",
        ],
        "anthropic" => &[
            "claude-sonnet-4-20250514",
            "claude-opus-4-20250514",
            "claude-3-7-sonnet-latest",
            "claude-3-5-haiku-latest",
        ],
        "openai" | "openai-chat" => &["gpt-5", "gpt-4.1", "gpt-4.1-mini", "o3", "o4-mini"],
        "gemini" => &["gemini-2.5-pro", "gemini-2.5-flash", "gemini-2.0-flash"],
        "ollama" => &["qwen2.5-coder:32b", "deepseek-r1:32b", "llama3.3:70b"],
        _ => &[
            "anthropic/claude-sonnet-4",
            "anthropic/claude-opus-4",
            "openai/gpt-5",
            "google/gemini-2.5-pro",
            "deepseek/deepseek-r1",
        ],
    };
    for m in defaults {
        if !out.iter().any(|existing| existing == m) {
            out.push((*m).to_string());
        }
    }
    out
}

/// Reads `.git/HEAD` directly without spawning a subprocess so footer rendering stays instant.
pub fn detect_git_branch(workspace: &Path) -> Option<String> {
    let mut cur = Some(workspace);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        let head_path = if dot_git.is_dir() {
            dot_git.join("HEAD")
        } else if dot_git.is_file() {
            let pointer = std::fs::read_to_string(&dot_git).ok()?;
            let gitdir = pointer.trim().strip_prefix("gitdir:")?.trim();
            let resolved = dir.join(gitdir);
            resolved.join("HEAD")
        } else {
            cur = dir.parent();
            continue;
        };

        let head = std::fs::read_to_string(head_path).ok()?;
        let trimmed = head.trim();
        if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
            return Some(branch.to_string());
        }
        let short: String = trimmed.chars().take(7).collect();
        if short.chars().count() >= 7 {
            return Some(short);
        }
        return None;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn test_app() -> TuiApp {
        TuiApp::new(AppInit {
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
        })
    }

    #[test]
    fn guards_turn_starting_and_session_resetting_commands_while_working() {
        let mut app = test_app();
        app.available_skills.push(DiscoveredSkill {
            name: "audit".to_string(),
            description: "Audit".to_string(),
            path: PathBuf::from("skills/audit/SKILL.md"),
        });
        app.plugin_commands.push(PluginSlashCommand {
            plugin_id: "demo".to_string(),
            name: "deploy".to_string(),
            description: "Deploy".to_string(),
            prompt_template: "Run deploy".to_string(),
        });
        app.is_working = true;

        for cmd in [
            "/init",
            "/review",
            "/compact",
            "/new",
            "/clear",
            "/resume",
            "/fork demo",
            "/rewind",
            "/audit",
            "/deploy",
        ] {
            app.composer.set_text(cmd);
            let actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                actions.is_empty(),
                "command `{cmd}` must not emit actions while working"
            );
            assert!(matches!(
                app.transcript.last(),
                Some(TranscriptEntry::Notice {
                    level: NotifyLevel::Warning,
                    message,
                }) if message.contains("Wait for the current turn to finish")
            ));
        }

        // `/sandbox` while working updates mode and clarifies it applies to next turn.
        app.composer.set_text("/sandbox read-only");
        let sbx_actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            sbx_actions.as_slice(),
            [AppAction::SetSandbox(SandboxMode::ReadOnly)]
        ));
        assert!(matches!(
            app.transcript.last(),
            Some(TranscriptEntry::Notice { message, .. })
                if message.contains("(applies to next turn)")
        ));
    }

    #[test]
    fn redacts_tokens_before_pushing_to_composer_history() {
        let mut app = test_app();
        app.composer
            .set_text("/mcp auth github --token ghp_supersecret123");
        let actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            actions.as_slice(),
            [AppAction::Mcp(McpAppCommand::Authenticate {
                name,
                bearer_token: Some(tok),
            })] if name == "github" && tok == "ghp_supersecret123"
        ));

        app.composer.history_prev();
        assert_eq!(app.composer.text(), "/mcp auth github --token [REDACTED]");

        assert_eq!(
            redact_history_entry("/mcp auth linear -t lin_secret_99"),
            "/mcp auth linear -t [REDACTED]"
        );
        assert_eq!(
            redact_history_entry("/mcp auth linear --token=lin_secret_99"),
            "/mcp auth linear --token=[REDACTED]"
        );
    }

    #[test]
    fn detect_git_branch_handles_non_ascii_head_without_panic() {
        let dir = tempdir().expect("tempdir");
        let git_dir = dir.path().join(".git");
        std::fs::create_dir_all(&git_dir).expect("mkdir .git");
        std::fs::write(git_dir.join("HEAD"), "日本語ブランチテスト\n").expect("write HEAD");
        assert_eq!(
            detect_git_branch(dir.path()).as_deref(),
            Some("日本語ブランチ")
        );
    }
}
