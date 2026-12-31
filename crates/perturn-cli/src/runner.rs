//! Session runner wiring Perturn authentication, key rotation, fail-closed provider policy,
//! `perturn-llm`, `perturn-tools`, `perturn-session`, and interactive/print/JSON UX.

use std::env;
use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use perturn_auth::{
    ApprovalPolicy, Config, OsSecretStore, PerturnPaths, RemoteRouter, build_http_client,
    fetch_harness_policy, resolve_valid_credential,
};
use perturn_core::{
    AcpServer, AcpSlashCommand, AgentSession, BatchTaskSpec, DEFAULT_AUTO_COMPACT_THRESHOLD_PCT,
    PermissionRulesConfig, SessionOptions, ToolApprovalOverride, create_isolated_worktree,
    diff_worktree_full, discover_models, merge_worktree_into_main, remove_worktree, run_rpc_stdio,
};
use perturn_llm::{AuthScheme, HttpLlmClient, LlmProvider, ProviderEndpoint, ProviderPolicy};
use perturn_mcp::{McpManager, McpToolPolicy};
use perturn_plugins::PluginManager;
use perturn_protocol::{
    AgentEvent, ApprovalDecision, ReasoningEffort, TurnMode, UiRequest, UiResponse, WireProtocol,
};
use perturn_session::SqliteSessionStore;
use perturn_tools::{
    BackgroundTaskManager, SandboxBackend, SandboxMode, ToolRegistry, UiPromptHandler,
    detect_sandbox_backend,
};
use perturn_tui::{
    GraphicsPreference, ThemeKind, TuiOptions, TuiUiBridge, detect_graphics_protocol, run_tui,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{CliTheme, RunMode};

/// Parameters for launching an agent session from CLI flags.
#[allow(clippy::struct_excessive_bools)]
pub struct LaunchParams {
    pub paths: PerturnPaths,
    pub cwd: PathBuf,
    pub config: Config,
    pub provider_override: Option<String>,
    pub model_override: Option<String>,
    pub effort_override: Option<ReasoningEffort>,
    pub sandbox_mode: SandboxMode,
    pub no_redact: bool,
    pub mode: RunMode,
    pub theme: CliTheme,
    pub turn_mode: TurnMode,
    pub prompt: Option<String>,
    pub resume_session: Option<Uuid>,
    pub auto_approve: bool,
    pub worktree: bool,
    pub worktree_name: Option<String>,
    pub worktree_merge: bool,
    pub max_turns: Option<usize>,
    pub max_budget_usd: Option<f64>,
    pub output_schema: Option<PathBuf>,
    pub transcript_out: Option<PathBuf>,
    pub allowed_tools: Option<Vec<String>>,
    pub no_mcp: bool,
}

struct ResolvedProvider {
    provider: String,
    wire: WireProtocol,
    model: String,
    endpoint: ProviderEndpoint,
    policy: ProviderPolicy,
}

/// Interactive stdin/stderr handler for tool approvals and `ask_user` prompts.
struct TerminalUiHandler;

#[async_trait]
impl UiPromptHandler for TerminalUiHandler {
    async fn prompt(&self, request: UiRequest) -> Option<UiResponse> {
        tokio::task::spawn_blocking(move || prompt_blocking(request))
            .await
            .ok()
            .flatten()
    }
}

fn prompt_blocking(request: UiRequest) -> Option<UiResponse> {
    let mut stderr = io::stderr().lock();
    let mut stdin = io::stdin().lock();
    match request {
        UiRequest::Approval {
            request_id,
            title,
            summary,
            risk,
            command,
            diff,
            ..
        } => {
            let _ = writeln!(stderr, "\n[approval required | {risk:?}] {title}");
            let _ = writeln!(stderr, "  {summary}");
            if let Some(cmd) = command {
                let _ = writeln!(stderr, "  $ {cmd}");
            }
            if let Some(d) = diff {
                let _ = writeln!(stderr, "{}", d.unified_diff);
            }
            let _ = write!(stderr, "Allow? [a]llow once / [s]ession allow / [d]eny: ");
            let _ = stderr.flush();
            let mut line = String::new();
            stdin.read_line(&mut line).ok()?;
            let choice = line.trim().to_ascii_lowercase();
            let decision = match choice.as_str() {
                "a" | "y" | "yes" | "allow" => ApprovalDecision::AllowOnce,
                "s" | "session" => ApprovalDecision::AllowSession,
                _ => ApprovalDecision::Deny,
            };
            Some(UiResponse::Approval {
                request_id,
                decision,
                feedback: None,
            })
        }
        UiRequest::Select {
            request_id,
            title,
            options,
        } => {
            let _ = writeln!(stderr, "\n[question] {title}");
            for (i, opt) in options.iter().enumerate() {
                let _ = writeln!(stderr, "  {}) {opt}", i + 1);
            }
            let _ = write!(stderr, "Choose number (or Enter to cancel): ");
            let _ = stderr.flush();
            let mut line = String::new();
            stdin.read_line(&mut line).ok()?;
            let selected_index = line
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .filter(|&i| i < options.len());
            Some(UiResponse::Select {
                request_id,
                selected_index,
            })
        }
        UiRequest::Input {
            request_id,
            title,
            placeholder,
        } => {
            let _ = writeln!(stderr, "\n[question] {title}");
            if let Some(ph) = placeholder {
                let _ = writeln!(stderr, "  ({ph})");
            }
            let _ = write!(stderr, "> ");
            let _ = stderr.flush();
            let mut line = String::new();
            stdin.read_line(&mut line).ok()?;
            let val = line.trim().to_string();
            Some(UiResponse::Input {
                request_id,
                value: (!val.is_empty()).then_some(val),
            })
        }
        UiRequest::Notify { level, message } => {
            let _ = writeln!(stderr, "[{level:?}] {message}");
            None
        }
    }
}

async fn resolve_provider(
    paths: &PerturnPaths,
    config: &Config,
    provider_override: Option<&str>,
    model_override: Option<&str>,
) -> Result<ResolvedProvider> {
    let http = build_http_client()?;
    let store = OsSecretStore;
    let connected_remote = RemoteRouter::read_from_dir(&paths.router_home_dir);

    // When connected to a Perturn team and no explicit --provider was passed, default to `perturn`.
    let provider_name = match provider_override {
        Some(p) => p.to_string(),
        None if connected_remote.is_some() => "perturn".to_string(),
        None => config.default_provider.clone(),
    };

    // Enforce fail-closed Perturn team provider policy whenever a machine is connected to a team.
    let policy = if let Some(ref remote) = connected_remote {
        let valid = resolve_valid_credential(&http, &paths.router_home_dir, &store, true).await;
        let active_key = valid
            .as_ref()
            .map_or(remote.key.as_str(), |r| r.key.as_str());
        let hp = fetch_harness_policy(&http, &remote.url, active_key).await;
        if !hp.is_provider_allowed(&provider_name) {
            bail!(
                "provider '{provider_name}' is not allowed by your team's Perturn policy ({:?}); use `--provider perturn` or ask an admin to allow direct providers in Settings -> Perturn",
                hp.source
            );
        }
        if hp.allowed {
            match hp.providers {
                None => ProviderPolicy::AllowAll,
                Some(mut list) => {
                    list.push("perturn".to_string());
                    ProviderPolicy::AllowList(list)
                }
            }
        } else {
            ProviderPolicy::AllowList(vec!["perturn".to_string()])
        }
    } else {
        ProviderPolicy::AllowAll
    };

    if provider_name.eq_ignore_ascii_case("perturn") {
        let valid = resolve_valid_credential(&http, &paths.router_home_dir, &store, true).await?;
        let model = model_override.map_or_else(|| "auto".to_string(), str::to_string);
        return Ok(ResolvedProvider {
            provider: "perturn".to_string(),
            wire: WireProtocol::OpenAiChat,
            model,
            endpoint: ProviderEndpoint {
                base_url: format!("{}/v1", valid.url),
                auth: AuthScheme::Bearer(valid.key),
            },
            policy,
        });
    }

    let cfg = config.providers.get(&provider_name).ok_or_else(|| {
        anyhow::anyhow!("unknown provider '{provider_name}' (check ~/.perturn/config.toml)")
    })?;

    let auth = match &cfg.api_key_env {
        None => AuthScheme::None,
        Some(var) => {
            let key = env::var(var)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "missing API key for provider '{provider_name}': set environment variable {var}"
                    )
                })?;
            match cfg.wire {
                WireProtocol::AnthropicMessages => AuthScheme::AnthropicApiKey(key),
                WireProtocol::GeminiNative => AuthScheme::GoogleApiKey(key),
                WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses => AuthScheme::Bearer(key),
            }
        }
    };

    let model = model_override
        .map(str::to_string)
        .or_else(|| cfg.default_model.clone())
        .unwrap_or_else(|| config.default_model.clone());

    Ok(ResolvedProvider {
        provider: provider_name,
        wire: cfg.wire,
        model,
        endpoint: ProviderEndpoint {
            base_url: cfg.base_url.clone(),
            auth,
        },
        policy,
    })
}

/// Filters `models` by case-insensitive whitespace-separated tokens matching anywhere in the slug.
pub(crate) fn filter_models(models: &[String], query: Option<&str>) -> Vec<String> {
    let tokens: Vec<String> = query
        .map(|q| {
            q.split_whitespace()
                .map(str::to_ascii_lowercase)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if tokens.is_empty() {
        return models.to_vec();
    }
    models
        .iter()
        .filter(|m| {
            let lower = m.to_ascii_lowercase();
            tokens.iter().all(|tok| lower.contains(tok))
        })
        .cloned()
        .collect()
}

/// Executes `perturn models [--filter <q>] [--json]` against the active resolved provider.
pub async fn run_models_command(
    paths: &PerturnPaths,
    config: &Config,
    provider_override: Option<&str>,
    model_override: Option<&str>,
    filter: Option<&str>,
    json_mode: bool,
) -> Result<()> {
    let resolved = resolve_provider(paths, config, provider_override, model_override).await?;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(format!("perturn-cli/{}", env!("CARGO_PKG_VERSION")))
        .build()?;
    let client = HttpLlmClient::new(http, resolved.endpoint, resolved.policy);
    let all_models = discover_models(&resolved.provider, &resolved.model, &client).await;
    let total = all_models.len();
    let filtered = filter_models(&all_models, filter);

    if json_mode {
        let payload = serde_json::json!({
            "provider": resolved.provider,
            "active": resolved.model,
            "total": total,
            "models": filtered,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "Models for {} (active: {}, {}/{}):",
            resolved.provider,
            resolved.model,
            filtered.len(),
            total
        );
        for slug in &filtered {
            if slug == &resolved.model {
                println!("* {slug}");
            } else {
                println!("  {slug}");
            }
        }
    }
    Ok(())
}

fn check_auto_approve_sandbox(
    auto_approve: bool,
    mode: SandboxMode,
    backend: SandboxBackend,
) -> Result<Option<String>> {
    if !auto_approve || mode == SandboxMode::Off {
        return Ok(None);
    }
    match backend {
        SandboxBackend::FallbackUnwrapped => bail!(
            "refusing to run `--yes` with `--sandbox {mode}`: no native OS sandbox backend is available on this host (install `bwrap` on Linux or pass `--sandbox off` explicitly)"
        ),
        SandboxBackend::WindowsJobObject => Ok(Some(format!(
            "[warning] `--yes` with `--sandbox {mode}` on Windows uses `windows-job-object` (Win32 Job Objects enforce process-tree + UI/clipboard + Restricted PowerShell + env scrubbing; kernel filesystem and network isolation require WSL or AppContainer)."
        ))),
        SandboxBackend::WindowsRestrictedEnv => Ok(Some(format!(
            "[warning] `--yes` with `--sandbox {mode}` on Windows uses `windows-restricted-env` (scrubbed env + Restricted PowerShell policy only; kernel filesystem/network isolation requires AppContainer or WSL)."
        ))),
        SandboxBackend::Bubblewrap | SandboxBackend::Seatbelt | SandboxBackend::None => Ok(None),
    }
}

/// Parameters for executing a deterministic `perturn batch --tasks-file <path>` fan-out.
#[allow(clippy::struct_excessive_bools)]
pub struct BatchFileParams {
    pub paths: PerturnPaths,
    pub cwd: PathBuf,
    pub config: Config,
    pub provider_override: Option<String>,
    pub model_override: Option<String>,
    pub effort_override: Option<ReasoningEffort>,
    pub sandbox_mode: SandboxMode,
    pub no_redact: bool,
    pub auto_approve: bool,
    pub tasks: Vec<BatchTaskSpec>,
    pub concurrency: usize,
    pub auto_merge: bool,
    pub cleanup_unchanged: bool,
    pub allowed_tools: Option<Vec<String>>,
    pub max_turns: Option<usize>,
}

/// Runs explicit parallel worktree tasks loaded from a JSON/TOML suite file.
pub async fn run_batch_file(params: BatchFileParams) -> Result<()> {
    if let Some(warning) = check_auto_approve_sandbox(
        params.auto_approve,
        params.sandbox_mode,
        detect_sandbox_backend(params.sandbox_mode),
    )? {
        eprintln!("{warning}");
    }
    if params.sandbox_mode == SandboxMode::ReadOnly {
        bail!(
            "`perturn batch` requires write access in isolated worktrees (cannot run with `--sandbox read-only`)"
        );
    }

    let resolved = resolve_provider(
        &params.paths,
        &params.config,
        params.provider_override.as_deref(),
        params.model_override.as_deref(),
    )
    .await?;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .user_agent(format!("perturn-cli/{}", env!("CARGO_PKG_VERSION")))
        .build()?;
    let llm: Arc<dyn LlmProvider> =
        Arc::new(HttpLlmClient::new(http, resolved.endpoint, resolved.policy));
    let tools = Arc::new(ToolRegistry::with_builtins());
    let store = Arc::new(SqliteSessionStore::open(&params.paths.sessions_db())?);

    let approval_policy = if params.auto_approve {
        ApprovalPolicy::FullAuto
    } else {
        params.config.approval_policy
    };
    let max_steps = params.max_turns.unwrap_or(params.config.max_steps_per_turn);
    let mut session = AgentSession::open(
        SessionOptions {
            workspace: params.cwd.clone(),
            home_dir: Some(params.paths.home_dir.clone()),
            provider: resolved.provider,
            wire: resolved.wire,
            model: resolved.model,
            approval_policy,
            max_steps_per_turn: max_steps,
            headless: true,
            system_prompt_extra: None,
            ui_handler: None,
            session_id: None,
            enable_subagents: true,
            auto_compact_threshold_pct: DEFAULT_AUTO_COMPACT_THRESHOLD_PCT,
            subagent_meta: None,
        },
        llm,
        tools,
        store,
    )?;
    if let Some(ref allowlist) = params.allowed_tools {
        session.restrict_tools(allowlist);
    }
    session.set_fast_model(params.config.fast_model.clone());
    session.set_reasoning_effort(params.effort_override);
    session.set_sandbox_mode(params.sandbox_mode);
    if params.no_redact {
        session.disable_local_dlp();
    } else {
        session.set_local_dlp(&params.config.dlp);
    }
    session.set_permission_rules(PermissionRulesConfig {
        allow: params.config.permissions.allow.clone(),
        ask: params.config.permissions.ask.clone(),
        deny: params.config.permissions.deny.clone(),
    });

    let runtime = session
        .batch_runtime()
        .ok_or_else(|| anyhow::anyhow!("batch worktree runtime unavailable"))?;
    let report = runtime
        .run_batch(
            params.tasks,
            params.concurrency,
            params.auto_merge,
            params.cleanup_unchanged,
            CancellationToken::new(),
        )
        .await;
    println!("{}", report.format_markdown());
    session.notify_stop("batch_exit").await;
    if report.failed > 0 && report.succeeded == 0 {
        bail!("all {} batch worktree task(s) failed", report.failed);
    }
    Ok(())
}

/// Runs the agent in print (`-p`), JSON (`--mode json`), or interactive streaming REPL mode.
#[allow(clippy::too_many_lines)]
pub async fn run_agent(params: LaunchParams) -> Result<()> {
    if let Some(warning) = check_auto_approve_sandbox(
        params.auto_approve,
        params.sandbox_mode,
        detect_sandbox_backend(params.sandbox_mode),
    )? {
        eprintln!("{warning}");
    }

    // Optional git worktree isolation (`--worktree` / `-w`): run edits in an isolated branch checkout.
    let worktree_handle = if params.worktree {
        let label = params.worktree_name.as_deref().unwrap_or("session");
        match create_isolated_worktree(&params.cwd, label) {
            Ok(wt) => {
                eprintln!(
                    "isolated git worktree created at {} (branch: {})",
                    wt.path.display(),
                    wt.branch
                );
                Some(wt)
            }
            Err(e) => bail!("failed to create --worktree sandbox: {e}"),
        }
    } else {
        None
    };
    let effective_cwd = worktree_handle
        .as_ref()
        .map_or_else(|| params.cwd.clone(), |wt| wt.path.clone());

    let resolved = resolve_provider(
        &params.paths,
        &params.config,
        params.provider_override.as_deref(),
        params.model_override.as_deref(),
    )
    .await?;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .user_agent(format!("perturn-cli/{}", env!("CARGO_PKG_VERSION")))
        .build()?;

    let llm: Arc<dyn LlmProvider> =
        Arc::new(HttpLlmClient::new(http, resolved.endpoint, resolved.policy));
    let tools = Arc::new(ToolRegistry::with_builtins());
    let bg_tasks = Arc::new(BackgroundTaskManager::new());
    let bg_allowed = params.allowed_tools.as_ref().is_none_or(|allow| {
        allow
            .iter()
            .any(|t| matches!(t.as_str(), "run_background" | "task_output" | "task_stop"))
    });
    if bg_allowed {
        tools.register_background_tasks(Arc::clone(&bg_tasks));
    }

    let chat_mode = env::var("PERTURN_CHAT").is_ok_and(|v| !v.trim().is_empty());

    // Load plugins (native plugin.toml + Claude Code compat) gated by WorkspaceTrustStore & SHA-256 pins.
    // Under `--no-mcp` (outside `PERTURN_CHAT`), skip only RPC plugin processes and MCP server reloads,
    // keeping declarative plugin hooks (such as `security-guard`) and prompt rules active.
    let mut plugin_mgr = PluginManager::load(params.paths.home_dir.clone(), effective_cwd.clone());
    if !params.no_mcp && !chat_mode {
        let (rpc_plugin_tools, plugin_errs) = plugin_mgr.start_rpc_plugins().await;
        for tool in rpc_plugin_tools {
            tools.register(tool);
        }
        for err in &plugin_errs {
            tracing::warn!(%err, "plugin startup warning");
        }
    }
    let plugin_hooks = if chat_mode {
        Vec::new()
    } else {
        plugin_mgr.hooks()
    };
    let plugin_prompt_extra = if chat_mode {
        None
    } else {
        let s = plugin_mgr.prompt_rules_section();
        (!s.trim().is_empty()).then_some(s)
    };
    let plugins = Arc::new(std::sync::Mutex::new(plugin_mgr));

    // Load Perturn MCP Proxy (when logged in) + trusted global/project MCP servers with live auth,
    // SHA-256 tool pinning, per-tool approval policies, and lazy `more_tools` activation.
    let mcp = Arc::new(McpManager::new(
        params.paths.clone(),
        &effective_cwd,
        Arc::clone(&tools),
    ));
    if !params.no_mcp {
        let mcp_report = mcp.reload_all().await;
        for drifted in &mcp_report.drifted_tools {
            tracing::warn!(tool = %drifted, "skipped MCP tool with drifted SHA-256 pin");
        }
    }

    let store = Arc::new(SqliteSessionStore::open(&params.paths.sessions_db())?);

    let is_rpc = params.mode == RunMode::Rpc;
    let is_acp = params.mode == RunMode::Acp;
    let automation_mode = env::var("PERTURN_AUTOMATION").is_ok_and(|v| !v.trim().is_empty());
    let headless = params.prompt.is_some()
        || matches!(params.mode, RunMode::Print | RunMode::Json)
        || automation_mode;
    let use_tui = !headless
        && !is_rpc
        && !is_acp
        && params.mode == RunMode::Tui
        && io::stdin().is_terminal()
        && io::stdout().is_terminal();

    let approval_policy = if params.auto_approve {
        ApprovalPolicy::FullAuto
    } else {
        params.config.approval_policy
    };
    let (ui_handler, tui_ui_rx): (
        Option<Arc<dyn UiPromptHandler>>,
        Option<mpsc::UnboundedReceiver<perturn_tui::IncomingUiPrompt>>,
    ) = if headless || is_rpc || is_acp {
        (None, None)
    } else if use_tui {
        let (bridge, rx) = TuiUiBridge::channel();
        (Some(Arc::new(bridge)), Some(rx))
    } else {
        (Some(Arc::new(TerminalUiHandler)), None)
    };

    let schema_note = if let Some(schema_path) = &params.output_schema {
        let raw_schema = std::fs::read_to_string(schema_path)
            .map_err(|e| anyhow::anyhow!("read --output-schema {}: {e}", schema_path.display()))?;
        Some(format!(
            "CRITICAL OUTPUT REQUIREMENT: Your final response MUST be strictly valid JSON matching this JSON Schema (no markdown fences, no commentary):\n{raw_schema}"
        ))
    } else {
        None
    };

    let max_steps = params.max_turns.unwrap_or(params.config.max_steps_per_turn);

    let enable_subagents = params.allowed_tools.as_ref().is_none_or(|allow| {
        allow
            .iter()
            .any(|t| matches!(t.as_str(), "task" | "tasks" | "batch"))
    });

    let mut session = AgentSession::open(
        SessionOptions {
            workspace: effective_cwd,
            home_dir: Some(params.paths.home_dir.clone()),
            provider: resolved.provider.clone(),
            wire: resolved.wire,
            model: resolved.model.clone(),
            approval_policy,
            max_steps_per_turn: max_steps,
            headless,
            system_prompt_extra: schema_note,
            ui_handler,
            session_id: params.resume_session,
            enable_subagents,
            auto_compact_threshold_pct: DEFAULT_AUTO_COMPACT_THRESHOLD_PCT,
            subagent_meta: None,
        },
        llm,
        tools,
        Arc::clone(&store),
    )?;
    if let Some(ref allowlist) = params.allowed_tools {
        session.restrict_tools(allowlist);
    }
    if chat_mode {
        session.set_chat_mode(true);
    }
    for hook in plugin_hooks {
        session.hooks().register(hook);
    }
    session.set_fast_model(params.config.fast_model.clone());
    session.set_reasoning_effort(params.effort_override);
    session.set_sandbox_mode(params.sandbox_mode);
    if params.no_redact {
        session.disable_local_dlp();
    } else {
        session.set_local_dlp(&params.config.dlp);
    }
    session.set_plugin_prompt_extra(plugin_prompt_extra);
    session.set_permission_rules(PermissionRulesConfig {
        allow: params.config.permissions.allow.clone(),
        ask: params.config.permissions.ask.clone(),
        deny: params.config.permissions.deny.clone(),
    });
    let mcp_policy_fn = mcp.policy_resolver();
    session.set_approval_override(Arc::new(move |tool_name| {
        mcp_policy_fn(tool_name).map(|pol| match pol {
            McpToolPolicy::Allow => ToolApprovalOverride::Allow,
            McpToolPolicy::Ask => ToolApprovalOverride::Ask,
            McpToolPolicy::Deny => ToolApprovalOverride::Deny,
        })
    }));

    let run_res = if let Some(prompt) = params.prompt {
        let res = run_one_shot(
            &mut session,
            &prompt,
            params.turn_mode,
            params.mode,
            params.max_budget_usd,
            params.transcript_out.as_deref(),
        )
        .await;
        session.notify_stop("print_exit").await;
        res
    } else if is_rpc {
        run_rpc_stdio(session).await.map_err(Into::into)
    } else if is_acp {
        let acp_commands: Vec<AcpSlashCommand> = if chat_mode {
            Vec::new()
        } else {
            plugins
                .lock()
                .map(|guard| {
                    guard
                        .commands()
                        .into_iter()
                        .map(|cmd| AcpSlashCommand {
                            name: cmd.name,
                            description: cmd.description,
                            input_hint: Some("[args]".to_string()),
                            prompt_template: Some(cmd.prompt_template),
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        AcpServer::new(session)
            .with_mode(params.turn_mode)
            .with_commands(acp_commands)
            .run_stdio()
            .await
            .map_err(Into::into)
    } else if let Some(ui_rx) = tui_ui_rx {
        let theme = match params.theme {
            CliTheme::Dark => ThemeKind::Dark,
            CliTheme::Light => ThemeKind::Light,
        };
        let graphics_protocol = params
            .config
            .terminal_graphics
            .as_deref()
            .and_then(|s| s.parse::<GraphicsPreference>().ok())
            .map_or_else(detect_graphics_protocol, GraphicsPreference::resolve);
        run_tui(
            session,
            store,
            Arc::clone(&mcp),
            Arc::clone(&plugins),
            Arc::clone(&bg_tasks),
            ui_rx,
            params.turn_mode,
            TuiOptions {
                theme,
                graphics_protocol,
                statusline_command: params.config.statusline_command.clone(),
                ..TuiOptions::default()
            },
        )
        .await
        .map_err(Into::into)
    } else {
        let res = run_repl(
            &mut session,
            &store,
            &resolved.provider,
            &resolved.model,
            params.turn_mode,
            params.mode == RunMode::Json,
        )
        .await;
        session.notify_stop("repl_exit").await;
        res
    };

    bg_tasks.kill_all();
    if let Some(wt) = worktree_handle {
        if let Ok(diff) = diff_worktree_full(&wt)
            && !diff.trim().is_empty()
        {
            if params.worktree_merge && run_res.is_ok() {
                match merge_worktree_into_main(&wt) {
                    Ok(msg) => {
                        eprintln!("\n[worktree] {msg}");
                        if let Err(e) = remove_worktree(&wt) {
                            eprintln!("[worktree] cleanup warning: {e}");
                        }
                    }
                    Err(err) => {
                        eprintln!(
                            "\n[worktree] Auto-merge failed ({err}). Preserved in {} (branch {}). Run `perturn worktree diff {}` or `perturn worktree merge {}`.",
                            wt.path.display(),
                            wt.branch,
                            wt.branch,
                            wt.branch
                        );
                    }
                }
            } else {
                eprintln!(
                    "\n[worktree] Changes preserved in {} (branch {}). Inspect with `perturn worktree diff {}` or merge with `perturn worktree merge {} --remove`.",
                    wt.path.display(),
                    wt.branch,
                    wt.branch,
                    wt.branch
                );
            }
        } else {
            eprintln!(
                "\n[worktree] No uncommitted changes; worktree path: {} (branch {}). Clean up with `perturn worktree prune`.",
                wt.path.display(),
                wt.branch
            );
        }
    }
    run_res
}

#[derive(Debug, Clone, Default)]
pub(crate) struct OneShotSummary {
    pub(crate) budget_exceeded: bool,
    pub(crate) aborted: bool,
    pub(crate) resolved_model: Option<String>,
    pub(crate) assistant_text: String,
    pub(crate) called_tools: Vec<String>,
    pub(crate) cost_usd: Option<f64>,
    pub(crate) step_cost_usd: Option<f64>,
    pub(crate) turns: usize,
    pub(crate) llm_steps: usize,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_write_tokens: u64,
    pub(crate) saw_tool_boundary: bool,
}

impl OneShotSummary {
    pub(crate) fn effective_cost_usd(&self) -> Option<f64> {
        self.cost_usd.or(self.step_cost_usd)
    }

    fn record_event(
        &mut self,
        ev: &AgentEvent,
        max_budget_usd: Option<f64>,
        budget_cancel: &CancellationToken,
    ) {
        match ev {
            AgentEvent::MessageDelta { text, .. } => {
                if !text.is_empty() {
                    if self.saw_tool_boundary
                        && !self.assistant_text.is_empty()
                        && !self.assistant_text.ends_with('\n')
                        && !text.starts_with('\n')
                    {
                        self.assistant_text.push('\n');
                    }
                    self.saw_tool_boundary = false;
                    self.assistant_text.push_str(text);
                }
            }
            AgentEvent::ToolStarted { name, .. } => {
                self.called_tools.push(name.clone());
                self.saw_tool_boundary = true;
            }
            AgentEvent::ToolFinished { .. } => {
                self.saw_tool_boundary = true;
            }
            AgentEvent::ModelResolved {
                model, cost_usd, ..
            } => {
                if !model.is_empty() {
                    self.resolved_model = Some(model.clone());
                }
                self.llm_steps += 1;
                if let Some(c) = cost_usd {
                    let step_spend = self.step_cost_usd.unwrap_or(0.0) + c;
                    self.step_cost_usd = Some(step_spend);
                    if let Some(cap) = max_budget_usd
                        && step_spend > cap
                    {
                        self.budget_exceeded = true;
                        budget_cancel.cancel();
                    }
                }
            }
            AgentEvent::TurnSettled {
                usage,
                aborted: ev_aborted,
                ..
            } => {
                self.turns += 1;
                self.aborted |= *ev_aborted;
                self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
                self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
                self.cache_read_tokens = self
                    .cache_read_tokens
                    .saturating_add(usage.cache_read_tokens);
                self.cache_write_tokens = self
                    .cache_write_tokens
                    .saturating_add(usage.cache_write_tokens);
                if let Some(c) = usage.cost_usd {
                    let spend = self.cost_usd.unwrap_or(0.0) + c;
                    self.cost_usd = Some(spend);
                    if let Some(cap) = max_budget_usd
                        && spend > cap
                    {
                        self.budget_exceeded = true;
                        budget_cancel.cancel();
                    }
                }
            }
            _ => {}
        }
    }
}

const fn ndjson_event_type(ev: &AgentEvent) -> &'static str {
    match ev {
        AgentEvent::TurnStarted { .. } => "turn.started",
        AgentEvent::MessageDelta { .. } => "message.delta",
        AgentEvent::ThinkingDelta { .. } => "thinking.delta",
        AgentEvent::ToolStarted { .. } => "tool.started",
        AgentEvent::ToolProgress { .. } => "tool.progress",
        AgentEvent::ToolFinished { .. } => "tool.finished",
        AgentEvent::UiRequest { .. } => "ui.request",
        AgentEvent::AttentionChanged { .. } => "attention.changed",
        AgentEvent::ContextUsage { .. } => "context.usage",
        AgentEvent::ModelResolved { .. } => "model.resolved",
        AgentEvent::CompactionFinished { .. } => "compaction.finished",
        AgentEvent::SubagentProgress { .. } => "subagent.progress",
        AgentEvent::TurnSettled { .. } => "turn.settled",
        AgentEvent::Error { .. } => "error",
    }
}

/// Formats one [`AgentEvent`] as a single canonical NDJSON line with dot-separated `"type"`.
pub(crate) fn format_ndjson_event(ev: &AgentEvent) -> Option<String> {
    let mut val = serde_json::to_value(ev).ok()?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert(
            "type".to_string(),
            serde_json::Value::String(ndjson_event_type(ev).to_string()),
        );
    }
    serde_json::to_string(&val).ok()
}

/// Formats the final `run.completed` NDJSON summary line for headless `--mode json` runs.
pub(crate) fn format_run_completed_ndjson(
    session_id: Uuid,
    provider: &str,
    model: &str,
    summary: &OneShotSummary,
    error: Option<&str>,
) -> Option<String> {
    let final_aborted = summary.aborted || summary.budget_exceeded || error.is_some();
    let mut val = serde_json::json!({
        "type": "run.completed",
        "session_id": session_id.to_string(),
        "provider": provider,
        "model": model,
        "resolved_model": summary.resolved_model,
        "assistant_text": summary.assistant_text,
        "called_tools": summary.called_tools,
        "cost_usd": summary.effective_cost_usd(),
        "turns": summary.turns,
        "llm_steps": summary.llm_steps,
        "usage": {
            "input_tokens": summary.input_tokens,
            "output_tokens": summary.output_tokens,
            "cache_read_tokens": summary.cache_read_tokens,
            "cache_write_tokens": summary.cache_write_tokens,
        },
        "aborted": final_aborted,
    });
    if let Some(err) = error
        && let Some(obj) = val.as_object_mut()
    {
        obj.insert(
            "error".to_string(),
            serde_json::Value::String(err.to_string()),
        );
    }
    serde_json::to_string(&val).ok()
}

/// Builds the JSON array payload written by `--transcript-out <PATH>`, directly compatible with
/// `perturn eval <suite> --transcript <PATH>`.
pub(crate) fn build_transcript_json(
    session_id: Uuid,
    provider: &str,
    model: &str,
    summary: &OneShotSummary,
    error: Option<&str>,
) -> serde_json::Value {
    let final_aborted = summary.aborted || summary.budget_exceeded || error.is_some();
    let mut entry = serde_json::json!({
        "session_id": session_id.to_string(),
        "provider": provider,
        "model": model,
        "resolved_model": summary.resolved_model,
        "assistant_text": summary.assistant_text,
        "called_tools": summary.called_tools,
        "turns": summary.turns,
        "llm_steps": summary.llm_steps,
        "cost_usd": summary.effective_cost_usd(),
        "usage": {
            "input_tokens": summary.input_tokens,
            "output_tokens": summary.output_tokens,
            "cache_read_tokens": summary.cache_read_tokens,
            "cache_write_tokens": summary.cache_write_tokens,
        },
        "aborted": final_aborted,
    });
    if let Some(err) = error
        && let Some(obj) = entry.as_object_mut()
    {
        obj.insert(
            "error".to_string(),
            serde_json::Value::String(err.to_string()),
        );
    }
    serde_json::Value::Array(vec![entry])
}

fn replace_file_atomic(tmp_path: &Path, dest: &Path) -> io::Result<()> {
    match std::fs::rename(tmp_path, dest) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) if dest.exists() => {
            let backup =
                dest.with_file_name(format!(".perturn-transcript-bak-{}.tmp", Uuid::new_v4()));
            std::fs::rename(dest, &backup)?;
            match std::fs::rename(tmp_path, dest) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&backup);
                    Ok(())
                }
                Err(err) => {
                    let _ = std::fs::rename(&backup, dest);
                    Err(err)
                }
            }
        }
        Err(err) => Err(err),
    }
}

fn write_transcript_out(
    path: &Path,
    session_id: Uuid,
    provider: &str,
    model: &str,
    summary: &OneShotSummary,
    error: Option<&str>,
) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| {
        anyhow::anyhow!(
            "create --transcript-out directory {}: {e}",
            parent.display()
        )
    })?;
    let payload = build_transcript_json(session_id, provider, model, summary, error);
    let rendered = format!("{}\n", serde_json::to_string_pretty(&payload)?);

    let tmp_path = parent.join(format!(".perturn-transcript-{}.tmp", Uuid::new_v4()));
    let write_res: io::Result<()> = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(rendered.as_bytes())?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(anyhow::anyhow!(
            "write --transcript-out {}: {e}",
            path.display()
        ));
    }

    if let Err(e) = replace_file_atomic(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(anyhow::anyhow!(
            "write --transcript-out {}: {e}",
            path.display()
        ));
    }
    Ok(())
}

fn write_ndjson_line(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

async fn run_one_shot(
    session: &mut AgentSession,
    prompt: &str,
    turn_mode: TurnMode,
    run_mode: RunMode,
    max_budget_usd: Option<f64>,
    transcript_out: Option<&Path>,
) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let json_mode = run_mode == RunMode::Json;
    let cancel = CancellationToken::new();
    let budget_cancel = cancel.clone();
    let printer = tokio::spawn(async move {
        let mut printed_text = false;
        let mut summary = OneShotSummary::default();
        while let Some(ev) = rx.recv().await {
            summary.record_event(&ev, max_budget_usd, &budget_cancel);
            if json_mode {
                if let Some(line) = format_ndjson_event(&ev) {
                    write_ndjson_line(&line);
                }
            } else {
                render_single_text_event(ev, &mut printed_text);
            }
        }
        summary
    });

    let ctrl_c_cancel = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            ctrl_c_cancel.cancel();
        }
    });

    let res = session.run_turn(prompt, turn_mode, cancel, &tx).await;
    drop(tx);
    let mut summary = printer.await.unwrap_or_default();
    let is_error = res.is_err();
    let err_msg = res.as_ref().err().map(ToString::to_string);
    let final_aborted = summary.aborted || summary.budget_exceeded || is_error;
    summary.aborted = final_aborted;

    let transcript_err = if let Some(path) = transcript_out {
        write_transcript_out(
            path,
            session.session_id(),
            session.provider(),
            session.model(),
            &summary,
            err_msg.as_deref(),
        )
        .err()
    } else {
        None
    };
    if json_mode
        && let Some(line) = format_run_completed_ndjson(
            session.session_id(),
            session.provider(),
            session.model(),
            &summary,
            err_msg.as_deref(),
        )
    {
        write_ndjson_line(&line);
    }
    if summary.budget_exceeded {
        bail!(
            "aborted: exceeded --max-budget-usd (${:.4})",
            max_budget_usd.unwrap_or(0.0)
        );
    }
    res?;
    if let Some(err) = transcript_err {
        return Err(err);
    }
    Ok(())
}

async fn run_repl(
    session: &mut AgentSession,
    store: &Arc<SqliteSessionStore>,
    provider: &str,
    model: &str,
    mut turn_mode: TurnMode,
    json_mode: bool,
) -> Result<()> {
    eprintln!(
        "Perturn v{} | {provider}/{model} | session {} | /help for commands",
        env!("CARGO_PKG_VERSION"),
        session.session_id()
    );

    loop {
        let mode_badge = match &turn_mode {
            TurnMode::Agent => "agent",
            TurnMode::Ask => "ask",
            TurnMode::Plan => "plan",
            TurnMode::Edit { .. } => "edit",
        };
        eprint!("\nperturn[{mode_badge}]> ");
        let _ = io::stderr().flush();

        let line = tokio::task::spawn_blocking(|| {
            let mut s = String::new();
            match io::stdin().lock().read_line(&mut s) {
                Ok(0) | Err(_) => None,
                Ok(_) => Some(s),
            }
        })
        .await?;

        let Some(raw) = line else {
            break;
        };
        let input = raw.trim();
        if input.is_empty() {
            continue;
        }
        if matches!(input, "/exit" | "/quit") {
            break;
        }
        if input == "/help" {
            eprintln!("Commands:");
            eprintln!("  /mode agent              Full agent mode (reads, writes, shell)");
            eprintln!("  /mode ask                Read-only exploration mode");
            eprintln!("  /mode edit <f1> [f2...]  Scoped edit mode limited to named files");
            eprintln!("  /sessions                List recent sessions in ~/.perturn/sessions.db");
            eprintln!("  /exit, /quit             Leave the session");
            continue;
        }
        if input == "/sessions" {
            for s in store.list_sessions(None, 15)? {
                eprintln!("  {}  [{}]  {}", s.id, s.model, s.title);
            }
            continue;
        }
        if let Some(rest) = input.strip_prefix("/mode") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            match parts.first().copied() {
                Some("agent") => {
                    turn_mode = TurnMode::Agent;
                    eprintln!("switched to agent mode");
                }
                Some("ask") => {
                    turn_mode = TurnMode::Ask;
                    eprintln!("switched to ask (read-only) mode");
                }
                Some("edit") => {
                    let files: Vec<String> = parts[1..].iter().map(|s| (*s).to_string()).collect();
                    turn_mode = TurnMode::Edit {
                        allowed_files: files,
                    };
                    eprintln!("switched to edit mode");
                }
                _ => eprintln!("usage: /mode agent | ask | edit <file1> [file2...]"),
            }
            continue;
        }

        let (tx, mut rx) = mpsc::unbounded_channel();
        let printer = tokio::spawn(async move {
            render_events(&mut rx, json_mode).await;
        });

        let cancel = CancellationToken::new();
        let turn_res = session
            .run_turn(input, turn_mode.clone(), cancel, &tx)
            .await;
        drop(tx);
        let _ = printer.await;
        if let Err(err) = turn_res {
            eprintln!("\nerror: {err}");
        }
    }

    Ok(())
}

async fn render_events(rx: &mut mpsc::UnboundedReceiver<AgentEvent>, json_mode: bool) {
    let mut printed_text = false;
    while let Some(ev) = rx.recv().await {
        if json_mode {
            if let Some(line) = format_ndjson_event(&ev) {
                write_ndjson_line(&line);
            }
            continue;
        }
        render_single_text_event(ev, &mut printed_text);
    }
}

fn render_single_text_event(ev: AgentEvent, printed_text: &mut bool) {
    match ev {
        AgentEvent::MessageDelta { text, .. } => {
            print!("{text}");
            let _ = io::stdout().flush();
            *printed_text = true;
        }
        AgentEvent::ToolStarted { summary, .. } => {
            if *printed_text {
                println!();
                *printed_text = false;
            }
            eprintln!("-> {summary}");
        }
        AgentEvent::ToolFinished {
            name,
            is_error,
            duration_ms,
            diff,
            ..
        } => {
            let status = if is_error { "error" } else { "ok" };
            eprintln!("<- {name} ({status}, {duration_ms}ms)");
            if let Some(d) = diff {
                eprintln!("   {} (+{} -{})", d.path, d.added_lines, d.removed_lines);
            }
        }
        AgentEvent::TurnSettled { usage, aborted, .. } => {
            if *printed_text {
                println!();
                *printed_text = false;
            }
            if aborted {
                eprintln!("[aborted]");
            } else if usage.input_tokens > 0 || usage.output_tokens > 0 {
                eprintln!(
                    "[tokens: in={} out={} cache_read={}]",
                    usage.input_tokens, usage.output_tokens, usage.cache_read_tokens
                );
            }
        }
        AgentEvent::CompactionFinished {
            messages_before,
            messages_after,
            bytes_saved,
            ..
        } => {
            eprintln!(
                "[compacted history: {messages_before} -> {messages_after} messages, saved {bytes_saved} B]"
            );
        }
        AgentEvent::SubagentProgress {
            label,
            status,
            detail,
            ..
        } => {
            eprintln!("[subagent {label} | {status:?}] {detail}");
        }
        AgentEvent::Error { message, .. } => {
            eprintln!("\n[error] {message}");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_protocol::TokenUsage;
    use serde_json::Value;

    #[test]
    fn filters_models_case_insensitively_across_multiple_tokens() {
        let catalog = vec![
            "auto".to_string(),
            "anthropic/claude-sonnet-4".to_string(),
            "anthropic/claude-opus-4".to_string(),
            "openai/gpt-5".to_string(),
            "google/gemini-2.5-pro".to_string(),
        ];
        assert_eq!(filter_models(&catalog, None).len(), 5);
        assert_eq!(filter_models(&catalog, Some("   ")).len(), 5);
        assert_eq!(
            filter_models(&catalog, Some("CLAUDE")),
            vec![
                "anthropic/claude-sonnet-4".to_string(),
                "anthropic/claude-opus-4".to_string()
            ]
        );
        assert_eq!(
            filter_models(&catalog, Some("claude opus")),
            vec!["anthropic/claude-opus-4".to_string()]
        );
        assert_eq!(filter_models(&catalog, Some("llama 70b")).len(), 0);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn serializes_all_streaming_ndjson_events_and_run_completed_summary() {
        let events = vec![
            (
                "turn.started",
                AgentEvent::TurnStarted {
                    turn_id: "t1".to_string(),
                    mode: TurnMode::Agent,
                },
            ),
            (
                "message.delta",
                AgentEvent::MessageDelta {
                    turn_id: "t1".to_string(),
                    text: "hello".to_string(),
                },
            ),
            (
                "thinking.delta",
                AgentEvent::ThinkingDelta {
                    turn_id: "t1".to_string(),
                    text: "hmm".to_string(),
                },
            ),
            (
                "tool.started",
                AgentEvent::ToolStarted {
                    turn_id: "t1".to_string(),
                    tool_use_id: "call_1".to_string(),
                    name: "read".to_string(),
                    summary: "read Cargo.toml".to_string(),
                },
            ),
            (
                "tool.progress",
                AgentEvent::ToolProgress {
                    turn_id: "t1".to_string(),
                    tool_use_id: "call_1".to_string(),
                    chunk: "ok".to_string(),
                },
            ),
            (
                "tool.finished",
                AgentEvent::ToolFinished {
                    turn_id: "t1".to_string(),
                    tool_use_id: "call_1".to_string(),
                    name: "read".to_string(),
                    is_error: false,
                    duration_ms: 12,
                    diff: None,
                    overflow_path: None,
                    images: Vec::new(),
                },
            ),
            (
                "model.resolved",
                AgentEvent::ModelResolved {
                    model: "anthropic/claude-sonnet-4".to_string(),
                    tier: Some("high".to_string()),
                    cost_usd: Some(0.0042),
                },
            ),
            (
                "context.usage",
                AgentEvent::ContextUsage {
                    used_tokens: 1200,
                    window_tokens: 200_000,
                },
            ),
            (
                "turn.settled",
                AgentEvent::TurnSettled {
                    turn_id: "t1".to_string(),
                    usage: TokenUsage {
                        input_tokens: 100,
                        output_tokens: 25,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        cost_usd: Some(0.0042),
                    },
                    aborted: false,
                },
            ),
            (
                "error",
                AgentEvent::Error {
                    message: "boom".to_string(),
                    retryable: false,
                },
            ),
        ];

        for (expected_type, ev) in events {
            let line = format_ndjson_event(&ev).expect("serialize ndjson");
            assert!(!line.contains('\n'), "NDJSON line must not contain newline");
            let parsed: Value = serde_json::from_str(&line).expect("valid json");
            assert_eq!(parsed["type"], expected_type);
        }

        let sid = Uuid::nil();
        let one_shot = OneShotSummary {
            budget_exceeded: false,
            aborted: false,
            resolved_model: Some("anthropic/claude-sonnet-4".to_string()),
            assistant_text: "hello world".to_string(),
            called_tools: vec!["read".to_string(), "grep".to_string()],
            cost_usd: Some(0.0042),
            step_cost_usd: None,
            turns: 1,
            llm_steps: 2,
            input_tokens: 100,
            output_tokens: 25,
            cache_read_tokens: 40,
            cache_write_tokens: 10,
            saw_tool_boundary: false,
        };
        let completed_line = format_run_completed_ndjson(sid, "perturn", "auto", &one_shot, None)
            .expect("serialize run.completed");
        assert!(!completed_line.contains('\n'));
        let summary: Value = serde_json::from_str(&completed_line).expect("valid json");
        assert_eq!(summary["type"], "run.completed");
        assert_eq!(summary["session_id"], sid.to_string());
        assert_eq!(summary["provider"], "perturn");
        assert_eq!(summary["model"], "auto");
        assert_eq!(summary["resolved_model"], "anthropic/claude-sonnet-4");
        assert_eq!(summary["assistant_text"], "hello world");
        assert_eq!(summary["called_tools"], serde_json::json!(["read", "grep"]));
        assert_eq!(summary["cost_usd"], 0.0042);
        assert_eq!(summary["turns"], 1);
        assert_eq!(summary["llm_steps"], 2);
        assert_eq!(summary["usage"]["input_tokens"], 100);
        assert_eq!(summary["usage"]["output_tokens"], 25);
        assert_eq!(summary["usage"]["cache_read_tokens"], 40);
        assert_eq!(summary["usage"]["cache_write_tokens"], 10);
        assert_eq!(summary["aborted"], false);
        assert!(summary.get("error").is_none());

        let err_line =
            format_run_completed_ndjson(sid, "perturn", "auto", &one_shot, Some("upstream 503"))
                .expect("serialize run.completed with error");
        let err_summary: Value = serde_json::from_str(&err_line).expect("valid json");
        assert_eq!(err_summary["aborted"], true);
        assert_eq!(err_summary["error"], "upstream 503");
    }

    #[test]
    fn transcript_out_json_is_compatible_with_eval_transcript() {
        let sid = Uuid::nil();
        let one_shot = OneShotSummary {
            budget_exceeded: false,
            aborted: true,
            resolved_model: Some("openai/gpt-5".to_string()),
            assistant_text: "All tests pass.".to_string(),
            called_tools: vec!["read".to_string(), "bash".to_string()],
            cost_usd: Some(0.0125),
            step_cost_usd: None,
            turns: 2,
            llm_steps: 3,
            input_tokens: 500,
            output_tokens: 120,
            cache_read_tokens: 200,
            cache_write_tokens: 50,
            saw_tool_boundary: false,
        };
        let dir = env::temp_dir().join(format!("perturn-transcript-test-{}", Uuid::new_v4()));
        let out_path = dir.join("nested").join("transcript.json");
        write_transcript_out(&out_path, sid, "perturn", "auto", &one_shot, None)
            .expect("write transcript");
        // Verify atomic overwrite when destination already exists and optional error field compatibility.
        write_transcript_out(
            &out_path,
            sid,
            "perturn",
            "auto",
            &one_shot,
            Some("aborted by budget"),
        )
        .expect("overwrite transcript atomically");

        let raw = std::fs::read_to_string(&out_path).expect("read transcript");
        let _ = std::fs::remove_dir_all(&dir);
        let parsed: Vec<perturn_core::EvalTranscript> =
            serde_json::from_str(&raw).expect("compatible with perturn_core::EvalTranscript");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].assistant_text, "All tests pass.");
        assert_eq!(parsed[0].called_tools, vec!["read", "bash"]);
        assert_eq!(parsed[0].turns, 2);
        assert_eq!(parsed[0].cost_usd, Some(0.0125));

        let raw_val: Value = serde_json::from_str(&raw).expect("valid json array");
        assert_eq!(raw_val[0]["session_id"], sid.to_string());
        assert_eq!(raw_val[0]["provider"], "perturn");
        assert_eq!(raw_val[0]["model"], "auto");
        assert_eq!(raw_val[0]["resolved_model"], "openai/gpt-5");
        assert_eq!(raw_val[0]["llm_steps"], 3);
        assert_eq!(raw_val[0]["usage"]["input_tokens"], 500);
        assert_eq!(raw_val[0]["usage"]["output_tokens"], 120);
        assert_eq!(raw_val[0]["usage"]["cache_read_tokens"], 200);
        assert_eq!(raw_val[0]["usage"]["cache_write_tokens"], 50);
        assert_eq!(raw_val[0]["aborted"], true);
        assert_eq!(raw_val[0]["error"], "aborted by budget");
    }

    #[test]
    fn one_shot_summary_tracks_mid_turn_budget_and_separates_text_across_tool_boundaries() {
        let cancel = CancellationToken::new();
        let mut summary = OneShotSummary::default();

        summary.record_event(
            &AgentEvent::ModelResolved {
                model: "anthropic/claude-sonnet-4".to_string(),
                tier: Some("mid".to_string()),
                cost_usd: Some(0.03),
            },
            Some(0.05),
            &cancel,
        );
        assert!(!summary.budget_exceeded);
        assert!(!cancel.is_cancelled());
        assert_eq!(summary.llm_steps, 1);

        summary.record_event(
            &AgentEvent::MessageDelta {
                turn_id: "t1".to_string(),
                text: "Checking Cargo.toml...".to_string(),
            },
            Some(0.05),
            &cancel,
        );
        summary.record_event(
            &AgentEvent::ToolStarted {
                turn_id: "t1".to_string(),
                tool_use_id: "c1".to_string(),
                name: "read".to_string(),
                summary: "read Cargo.toml".to_string(),
            },
            Some(0.05),
            &cancel,
        );
        summary.record_event(
            &AgentEvent::ToolFinished {
                turn_id: "t1".to_string(),
                tool_use_id: "c1".to_string(),
                name: "read".to_string(),
                is_error: false,
                duration_ms: 5,
                diff: None,
                overflow_path: None,
                images: Vec::new(),
            },
            Some(0.05),
            &cancel,
        );
        summary.record_event(
            &AgentEvent::ModelResolved {
                model: "anthropic/claude-sonnet-4".to_string(),
                tier: Some("mid".to_string()),
                cost_usd: Some(0.04),
            },
            Some(0.05),
            &cancel,
        );
        assert!(summary.budget_exceeded);
        assert!(cancel.is_cancelled());
        assert_eq!(summary.llm_steps, 2);
        assert!((summary.effective_cost_usd().unwrap_or(0.0) - 0.07).abs() < 1e-9);

        summary.record_event(
            &AgentEvent::MessageDelta {
                turn_id: "t1".to_string(),
                text: r#"{"ok":true}"#.to_string(),
            },
            Some(0.05),
            &cancel,
        );
        assert_eq!(
            summary.assistant_text,
            "Checking Cargo.toml...\n{\"ok\":true}"
        );
    }

    #[test]
    fn auto_approve_sandbox_guard_fails_closed_on_fallback_and_warns_on_windows() {
        assert!(
            check_auto_approve_sandbox(
                true,
                SandboxMode::WorkspaceWrite,
                SandboxBackend::FallbackUnwrapped
            )
            .is_err()
        );
        let win_warn = check_auto_approve_sandbox(
            true,
            SandboxMode::WorkspaceWrite,
            SandboxBackend::WindowsRestrictedEnv,
        )
        .expect("windows restricted env warns instead of failing");
        assert!(win_warn.as_deref().is_some_and(|w| w.contains("[warning]")));

        for mode in [
            SandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite,
            SandboxMode::WorkspaceOffline,
        ] {
            let job_warn = check_auto_approve_sandbox(true, mode, SandboxBackend::WindowsJobObject)
                .expect("windows job object warns instead of failing");
            assert!(
                job_warn
                    .as_deref()
                    .is_some_and(|w| w.contains("[warning]") && w.contains("Win32 Job Objects")),
                "expected [warning] for WindowsJobObject in mode {mode}, got {job_warn:?}"
            );
            assert!(
                check_auto_approve_sandbox(false, mode, SandboxBackend::WindowsJobObject)
                    .expect("non-yes ok")
                    .is_none()
            );
        }
        assert!(
            check_auto_approve_sandbox(true, SandboxMode::Off, SandboxBackend::WindowsJobObject)
                .expect("sandbox off ok")
                .is_none()
        );

        assert!(
            check_auto_approve_sandbox(
                true,
                SandboxMode::WorkspaceWrite,
                SandboxBackend::Bubblewrap
            )
            .expect("bwrap ok")
            .is_none()
        );
        assert!(
            check_auto_approve_sandbox(
                false,
                SandboxMode::WorkspaceWrite,
                SandboxBackend::FallbackUnwrapped
            )
            .expect("non-yes ok")
            .is_none()
        );
        assert!(
            check_auto_approve_sandbox(true, SandboxMode::Off, SandboxBackend::FallbackUnwrapped)
                .expect("sandbox off ok")
                .is_none()
        );
    }
}
