mod completions;
mod runner;
mod updater;

use std::collections::BTreeMap;
use std::env;
use std::io::{self, IsTerminal as _, Read as _};
use std::path::PathBuf;

use anyhow::{Result, bail};
use chrono::Utc;
use clap::{Parser, Subcommand, ValueEnum};
use perturn_auth::{
    AuthError, Config, CredentialStoreKind, DEFAULT_TEAM_URL, IssuedCredential, McpAuthKind,
    OsSecretStore, PerturnPaths, REFRESH_LOCK_WAIT, RemoteRouter, SecretStore as _,
    WorkspaceTrustStore, authorize_device, build_http_client, current_signin_os,
    exchange_setup_token, fetch_setup_info, logout_local, mint_context_token, open_browser,
    persist_issued_credential, poll_authorization, refresh_credential_locked,
    resolve_valid_credential,
};
use perturn_core::{
    BatchTasksFile, DEFAULT_BATCH_CONCURRENCY, EvalReport, EvalSpec, EvalTranscript,
    create_isolated_worktree, diff_worktree_full, evaluate_transcript, format_eval_report,
    list_worktrees, merge_worktree_into_main, prune_perturn_worktrees, remove_worktree,
    resolve_worktree_target,
};
use perturn_mcp::{
    McpConfigFile, McpManager, McpServerAuth, McpServerConfig, McpToolPolicy, connect_server,
    resolve_auth_headers, sanitize_mcp_tool, scan_plaintext_header_warnings,
};
use perturn_plugins::{PluginManager, PluginTemplate, parse_remote_plugin_source};
use perturn_protocol::{PROTOCOL_VERSION, ReasoningEffort, TurnMode};
use perturn_session::SqliteSessionStore;
use perturn_session::legacy::import_legacy_pi_dir;
use perturn_tools::{SandboxMode, ToolRegistry, detect_sandbox_backend};
use perturn_tui::detect_graphics_protocol;
use serde_json::json;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use crate::completions::{CompletionShell, generate_completion_script};
use crate::runner::{BatchFileParams, LaunchParams, run_agent, run_batch_file, run_models_command};

#[derive(Debug, Parser)]
#[allow(clippy::struct_excessive_bools)]
#[command(
    name = "perturn",
    version,
    about = "Perturn — open-source Rust CLI AI coding agent",
    long_about = None
)]
struct Cli {
    /// One-shot prompt to execute headlessly and print the final response.
    #[arg(short = 'p', long = "print")]
    prompt: Option<String>,

    /// Execution mode (tui, repl, print, json, rpc, acp).
    #[arg(long, value_enum, default_value_t = RunMode::Tui)]
    mode: RunMode,

    /// TUI color theme (dark or light).
    #[arg(long, value_enum, default_value_t = CliTheme::Dark)]
    theme: CliTheme,

    /// Turn mode (agent = full, ask = read-only, plan = read-only planning).
    #[arg(long = "turn-mode", value_enum, default_value_t = CliTurnMode::Agent, global = true)]
    turn_mode: CliTurnMode,

    /// Reasoning effort / thinking budget (off, low, medium, high, max).
    #[arg(long, env = "PERTURN_EFFORT", global = true)]
    effort: Option<String>,

    /// OS shell command sandbox mode (off, read-only, workspace-write, workspace-offline).
    #[arg(long, env = "PERTURN_SANDBOX", global = true)]
    sandbox: Option<String>,

    /// Disable local outbound secret redaction on tool outputs before LLM egress.
    #[arg(long = "no-redact", global = true)]
    no_redact: bool,

    /// Auto-approve all tool calls without prompting (use with caution / in sandboxes).
    #[arg(short = 'y', long = "yes", global = true)]
    yes: bool,

    /// Run this session inside an isolated temporary `git worktree` checkout.
    #[arg(short = 'w', long, global = true)]
    worktree: bool,

    /// Optional label for the `--worktree` branch (`perturn/wt-<label>-<id>`).
    #[arg(long = "worktree-name", global = true)]
    worktree_name: Option<String>,

    /// Auto-merge changes from `--worktree` back into the primary checkout on clean exit (removes worktree on success).
    #[arg(long = "worktree-merge", global = true)]
    worktree_merge: bool,

    /// Maximum tool-call steps per turn (useful for headless/CI runs).
    #[arg(long, global = true)]
    max_turns: Option<usize>,

    /// Abort headless run if reported USD spend exceeds this cap.
    #[arg(long)]
    max_budget_usd: Option<f64>,

    /// Path to a JSON Schema file enforcing structured JSON output in headless mode.
    #[arg(long)]
    output_schema: Option<PathBuf>,

    /// Path to write a JSON transcript array at the end of a headless run (compatible with `perturn eval --transcript`).
    #[arg(long = "transcript-out")]
    transcript_out: Option<PathBuf>,

    /// Resume an existing session by UUID from ~/.perturn/sessions.db.
    #[arg(long, global = true)]
    resume: Option<Uuid>,

    /// Override the active provider (e.g. perturn, openai, anthropic, gemini, openrouter, ollama).
    #[arg(long, env = "PERTURN_PROVIDER", global = true)]
    provider: Option<String>,

    /// Override the active model identifier.
    #[arg(long, env = "PERTURN_MODEL", global = true)]
    model: Option<String>,

    /// Working directory for the agent session (defaults to current directory).
    #[arg(long, global = true)]
    cwd: Option<PathBuf>,

    /// Comma-separated allowlist of built-in tool names to expose (e.g. `web_search,web_fetch`).
    #[arg(long = "tools", global = true)]
    tools: Option<String>,

    /// Disable MCP servers and RPC plugins for this session.
    #[arg(long = "no-mcp", global = true)]
    no_mcp: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RunMode {
    Tui,
    Repl,
    Print,
    Json,
    Rpc,
    Acp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliTheme {
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliTurnMode {
    Agent,
    Ask,
    Plan,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Sign in to a Perturn team through your browser (device authorization).
    Login {
        /// Team URL (defaults to existing remote.json URL or https://app.perturn.ai).
        #[arg(long)]
        url: Option<String>,
        /// Device label shown in the portal's Machines tab.
        #[arg(long)]
        device: Option<String>,
        /// Print the sign-in URL and code without launching a browser.
        #[arg(long)]
        no_browser: bool,
        /// Emit NDJSON progress events on stdout (authorize, connected, error).
        #[arg(long)]
        json: bool,
    },
    /// Connect this machine to a Perturn team using a setup token, key, or browser sign-in.
    Connect {
        /// Team or remote router URL.
        #[arg(long)]
        url: Option<String>,
        /// One-time amrs_ setup token from the portal's Machines tab.
        #[arg(long)]
        setup_token: Option<String>,
        /// Direct amrt_ access key.
        #[arg(long)]
        key: Option<String>,
        /// Device label shown in the portal's Machines tab.
        #[arg(long)]
        device: Option<String>,
        /// Print the sign-in URL and code without launching a browser.
        #[arg(long)]
        no_browser: bool,
        /// Emit NDJSON progress events on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Rotate this machine's short-lived access key using its single-use refresh token.
    Refresh {
        /// Force a refresh even if the current key has more than 24 hours left.
        #[arg(long)]
        force: bool,
    },
    /// Print a currently valid Perturn access key to stdout (refreshes proactively if due).
    Token {
        /// Do not refresh even when within 24 hours of expiry.
        #[arg(long)]
        no_refresh: bool,
    },
    /// Remove local Perturn team credentials and OS credential store slots.
    Logout,
    /// Manage persisted SQLite sessions (~/.perturn/sessions.db).
    Sessions {
        #[command(subcommand)]
        action: SessionsAction,
    },
    /// Manage Model Context Protocol (MCP) servers (~/.perturn/mcp.json).
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Manage user, project, and official Perturn plugins (~/.perturn/plugins/).
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Trust, inspect, or revoke project-local `.perturn/` executable configs (pinned by SHA-256).
    Trust {
        /// Revoke trust for the current workspace instead of trusting it.
        #[arg(long)]
        revoke: bool,
        /// Show trust status without changing anything.
        #[arg(long)]
        status: bool,
    },
    /// Check for, download, or apply a SHA-256-verified release update from GitHub Releases.
    Update {
        /// Check for updates without downloading.
        #[arg(long)]
        check: bool,
        /// Extract and atomically replace the current `perturn` executable in place.
        #[arg(long)]
        apply: bool,
        /// Override GitHub repository slug (`owner/repo`).
        #[arg(long)]
        repo: Option<String>,
    },
    /// Run deterministic evaluation assertions from a JSON or TOML eval suite.
    Eval {
        /// Path to eval spec (`.json` or `.toml`).
        spec: PathBuf,
        /// Path to transcript JSON array (`[{assistant_text, called_tools, turns, cost_usd}]`).
        #[arg(long)]
        transcript: PathBuf,
    },
    /// Inspect or initialize ~/.perturn/config.toml.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Check local environment, configuration, providers, and Perturn connection state.
    Doctor,
    /// List available models for the active provider (with live Perturn catalog discovery).
    Models {
        /// Case-insensitive substring or space-separated token filter on model slugs.
        #[arg(short, long)]
        filter: Option<String>,
        /// Emit machine-readable JSON (`provider`, `active`, `total`, `models`).
        #[arg(long)]
        json: bool,
    },
    /// Print shell completion scripts for bash, zsh, fish, or powershell.
    Completions {
        /// Target shell (`bash`, `zsh`, `fish`, or `powershell`).
        #[arg(value_enum)]
        shell: CompletionShell,
    },
    /// Run as an Agent Client Protocol (ACP) v1 stdio server for Zed, JetBrains, Neovim, and Emacs.
    Acp,
    /// Manage isolated git worktrees created by `--worktree` and `/batch`.
    Worktree {
        #[command(subcommand)]
        action: WorktreeAction,
    },
    /// Run parallel tasks across isolated git worktrees (either from a goal prompt or a JSON/TOML tasks file).
    Batch {
        /// High-level goal to decompose into parallel isolated worktree tasks.
        prompt: Option<String>,
        /// Optional JSON or TOML file listing explicit parallel tasks (`tasks = [{ label, prompt, max_steps }]`).
        #[arg(long = "tasks-file")]
        tasks_file: Option<PathBuf>,
        /// Maximum parallel worktree agents (1..=8).
        #[arg(short = 'j', long, default_value_t = DEFAULT_BATCH_CONCURRENCY)]
        concurrency: usize,
        /// Auto-merge clean worktree changes back into the primary checkout sequentially.
        #[arg(long)]
        merge: bool,
        /// Preserve worktrees even when a worker made no changes.
        #[arg(long = "keep-unchanged")]
        keep_unchanged: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
enum WorktreeAction {
    /// List active git worktrees (highlighting Perturn-managed `perturn/wt-*` branches).
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a new isolated `perturn/wt-<label>-<id>` worktree from HEAD.
    Create {
        /// Optional branch label (defaults to `session`).
        label: Option<String>,
    },
    /// Print the full unified diff (including newly created files) of an isolated worktree.
    Diff {
        /// Worktree branch name, suffix after `perturn/wt-`, or directory name/path.
        target: String,
    },
    /// Safely merge an isolated worktree's commits/diff back into the primary checkout.
    Merge {
        /// Worktree branch name, suffix after `perturn/wt-`, or directory name/path.
        target: String,
        /// Remove the temporary worktree and branch after a clean merge.
        #[arg(long)]
        remove: bool,
    },
    /// Remove an isolated worktree and delete its temporary branch.
    Remove {
        /// Worktree branch name, suffix after `perturn/wt-`, or directory name/path.
        target: String,
    },
    /// Prune finished `perturn/wt-*` worktrees (clean ones by default, or all with `--all`).
    Prune {
        /// Also remove Perturn worktrees that have uncommitted changes.
        #[arg(long)]
        all: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
enum SessionsAction {
    /// List recent sessions.
    List {
        /// Maximum sessions to show.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Delete a session by UUID.
    Delete { id: Uuid },
    /// Import legacy `pi` JSONL sessions (read-only) into ~/.perturn/sessions.db.
    ImportLegacy {
        /// Directory containing legacy JSONL files (defaults to ~/.perturn/sessions).
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliMcpAuth {
    None,
    Bearer,
    Oauth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliMcpPolicy {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliProxyMode {
    Status,
    On,
    Off,
}

#[derive(Debug, Clone, Subcommand)]
enum McpAction {
    /// List configured MCP servers, Perturn MCP proxy status, and live connectivity.
    List,
    /// Add or update an MCP server in ~/.perturn/mcp.json (or .perturn/mcp.json with --project).
    Add {
        /// Unique server name (used to namespace tools as mcp__<name>__<tool>).
        name: String,
        /// Command to run for a stdio MCP server.
        #[arg(long, conflicts_with = "url")]
        command: Option<String>,
        /// Arguments passed to the stdio command (repeatable).
        #[arg(long = "arg")]
        args: Vec<String>,
        /// Streamable HTTP endpoint URL.
        #[arg(long, conflicts_with = "command")]
        url: Option<String>,
        /// Auth mode for Streamable HTTP servers (none, bearer, oauth).
        #[arg(long, value_enum, default_value_t = CliMcpAuth::None)]
        auth: CliMcpAuth,
        /// Optional static HTTP header (`Key=Value`, repeatable).
        #[arg(long = "header")]
        headers: Vec<String>,
        /// Optional OAuth client ID (if the server does not support RFC 7591 registration).
        #[arg(long)]
        client_id: Option<String>,
        /// Optional OAuth scope.
        #[arg(long)]
        scope: Option<String>,
        /// Save into `<cwd>/.perturn/mcp.json` instead of global `~/.perturn/mcp.json`.
        #[arg(long)]
        project: bool,
    },
    /// Remove an MCP server entry by name and scrub its stored credentials.
    Remove {
        name: String,
        /// Remove from `<cwd>/.perturn/mcp.json` instead of global `~/.perturn/mcp.json`.
        #[arg(long)]
        project: bool,
    },
    /// Authenticate an MCP server (OAuth 2.1 browser flow, OS-keychain bearer token, or Perturn Portal).
    Auth {
        /// Server name (or `perturn` for Perturn's native MCP proxy).
        name: String,
        /// Store a static bearer token encrypted in the OS credential store.
        #[arg(long)]
        token: Option<String>,
        /// Print auth URL without automatically launching a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// List discovered tools, SHA-256 pins, and approval policies across connected MCP servers.
    Tools {
        /// Optional server name filter.
        server: Option<String>,
    },
    /// Approve/re-pin an MCP tool or entire server and set its execution policy (allow, ask, deny).
    Approve {
        /// Qualified tool name (`mcp__<server>__<tool>`) or server name.
        target: String,
        /// Execution policy for matching tool(s).
        #[arg(long, value_enum, default_value_t = CliMcpPolicy::Allow)]
        policy: CliMcpPolicy,
    },
    /// Inspect or toggle Perturn's native MCP Gateway proxy (<team_url>/mcp).
    Proxy {
        #[arg(value_enum, default_value_t = CliProxyMode::Status)]
        mode: CliProxyMode,
    },
    /// Trust the current workspace's `.perturn/mcp.json` & plugins (pinned by SHA-256).
    Trust,
    /// Connect to a configured MCP server and list its sanitized tools + SHA-256 pins.
    Test { name: String },
}

#[derive(Debug, Clone, Subcommand)]
enum PluginAction {
    /// List installed user & project plugins, scopes, and SHA-256 pin status.
    List,
    /// Install a plugin from a local directory, official pack (`official:...`), GitHub (`github:<owner>/<repo>[@ref]`), or HTTPS git URL.
    Install { source: String },
    /// Scaffold a new starter plugin directory in ~/.perturn/plugins/<name>.
    Create {
        name: String,
        /// Template: declarative, hook, mcp, or rpc.
        #[arg(long, default_value = "declarative")]
        template: String,
    },
    /// Enable a disabled plugin by ID.
    Enable { id: String },
    /// Disable a plugin by ID without removing it.
    Disable { id: String },
    /// Approve and re-pin a drifted plugin after reviewing its changes.
    Approve { id: String },
    /// Remove an installed user plugin and scrub its stored secrets.
    Remove { id: String },
    /// Store a scoped plugin secret encrypted in the OS credential store.
    Secret {
        id: String,
        key: String,
        value: String,
    },
}

#[derive(Debug, Clone, Copy, Subcommand)]
enum ConfigAction {
    /// Print resolved config paths.
    Path,
    /// Write a starter ~/.perturn/config.toml if one does not exist.
    Init {
        /// Overwrite an existing config.toml.
        #[arg(long)]
        force: bool,
    },
    /// Print the effective merged configuration as TOML.
    Show,
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> Result<()> {
    init_tracing();

    let cli = Cli::parse();
    let paths = PerturnPaths::discover();
    let cwd = match cli.cwd {
        Some(dir) => dir,
        None => env::current_dir()?,
    };
    let project_cfg = PerturnPaths::project_config_file(&cwd);

    match cli.command {
        Some(Commands::Login {
            url,
            device,
            no_browser,
            json,
        }) => run_connect(&paths, url, None, None, device, no_browser, json).await,
        Some(Commands::Connect {
            url,
            setup_token,
            key,
            device,
            no_browser,
            json,
        }) => run_connect(&paths, url, setup_token, key, device, no_browser, json).await,
        Some(Commands::Refresh { force }) => run_refresh(&paths, force).await,
        Some(Commands::Token { no_refresh }) => run_token(&paths, no_refresh).await,
        Some(Commands::Logout) => {
            let store = OsSecretStore;
            if logout_local(&paths.router_home_dir, &store) {
                println!("signed out: removed local Perturn credentials");
            } else {
                println!("not connected to a Perturn team");
            }
            Ok(())
        }
        Some(Commands::Sessions { action }) => run_sessions_command(&paths, action),
        Some(Commands::Mcp { action }) => run_mcp_command(&paths, &cwd, action).await,
        Some(Commands::Plugin { action }) => run_plugin_command(&paths, &cwd, action),
        Some(Commands::Trust { revoke, status }) => run_trust_command(&paths, &cwd, revoke, status),
        Some(Commands::Update { check, apply, repo }) => {
            run_update_command(check, apply, repo.as_deref()).await
        }
        Some(Commands::Eval { spec, transcript }) => run_eval_command(&spec, &transcript),
        Some(Commands::Config { action }) => run_config_command(&paths, &project_cfg, action),
        Some(Commands::Doctor) => run_doctor(&paths, &cwd, &project_cfg),
        Some(Commands::Models { filter, json }) => {
            let config = Config::load(&paths.config_file(), Some(&project_cfg))?;
            run_models_command(
                &paths,
                &config,
                cli.provider.as_deref(),
                cli.model.as_deref(),
                filter.as_deref(),
                json,
            )
            .await
        }
        Some(Commands::Completions { shell }) => {
            print!("{}", generate_completion_script(shell));
            Ok(())
        }
        Some(Commands::Acp) => {
            if cli.prompt.is_some() {
                bail!("--print/-p cannot be combined with `acp`");
            }
            warn_ignored_transcript_out(cli.transcript_out.as_deref(), "`acp`");
            validate_launch_flags(cli.max_turns, cli.max_budget_usd)?;
            let config = Config::load(&paths.config_file(), Some(&project_cfg))?;
            let turn_mode = match cli.turn_mode {
                CliTurnMode::Agent => TurnMode::Agent,
                CliTurnMode::Ask => TurnMode::Ask,
                CliTurnMode::Plan => TurnMode::Plan,
            };
            let effort_override = resolve_effort_override(cli.effort.as_deref(), &config)?;
            let sandbox_mode = resolve_sandbox_override(cli.sandbox.as_deref(), &config)?;
            run_agent(LaunchParams {
                paths,
                cwd,
                config,
                provider_override: cli.provider,
                model_override: cli.model,
                effort_override,
                sandbox_mode,
                no_redact: cli.no_redact,
                mode: RunMode::Acp,
                theme: cli.theme,
                turn_mode,
                prompt: None,
                resume_session: cli.resume,
                auto_approve: cli.yes,
                worktree: cli.worktree,
                worktree_name: cli.worktree_name,
                worktree_merge: cli.worktree_merge,
                max_turns: cli.max_turns,
                max_budget_usd: cli.max_budget_usd,
                output_schema: cli.output_schema,
                transcript_out: None,
                allowed_tools: parse_tools_allowlist(cli.tools.as_deref()),
                no_mcp: cli.no_mcp,
            })
            .await
        }
        Some(Commands::Worktree { action }) => run_worktree_command(&cwd, action),
        Some(Commands::Batch {
            prompt,
            tasks_file,
            concurrency,
            merge,
            keep_unchanged,
        }) => {
            validate_launch_flags(cli.max_turns, cli.max_budget_usd)?;
            let config = Config::load(&paths.config_file(), Some(&project_cfg))?;
            let effort_override = resolve_effort_override(cli.effort.as_deref(), &config)?;
            let sandbox_mode = resolve_sandbox_override(cli.sandbox.as_deref(), &config)?;
            if let Some(file_path) = tasks_file {
                warn_ignored_transcript_out(cli.transcript_out.as_deref(), "`batch --tasks-file`");
                let suite =
                    BatchTasksFile::load_from_path(&file_path).map_err(|e| anyhow::anyhow!(e))?;
                run_batch_file(BatchFileParams {
                    paths,
                    cwd,
                    config,
                    provider_override: cli.provider,
                    model_override: cli.model,
                    effort_override,
                    sandbox_mode,
                    no_redact: cli.no_redact,
                    auto_approve: cli.yes,
                    tasks: suite.tasks,
                    concurrency,
                    auto_merge: merge,
                    cleanup_unchanged: !keep_unchanged,
                    allowed_tools: parse_tools_allowlist(cli.tools.as_deref()),
                    max_turns: cli.max_turns,
                })
                .await
            } else if let Some(goal) = prompt
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
            {
                let merge_hint = if merge {
                    "Set `merge: true` so clean non-conflicting worktrees auto-merge back into the primary checkout."
                } else {
                    "Set `merge: false` so every worktree branch is preserved for review."
                };
                let batch_prompt = format!(
                    "Decompose the following goal into independent subtasks and execute them in parallel isolated git worktrees using the `batch` tool (concurrency: {concurrency}). {merge_hint} Summarize each worktree's branch, changed files, and status.\n\nGoal:\n{goal}"
                );
                let mode = if cli.mode == RunMode::Json {
                    RunMode::Json
                } else {
                    RunMode::Print
                };
                run_agent(LaunchParams {
                    paths,
                    cwd,
                    config,
                    provider_override: cli.provider,
                    model_override: cli.model,
                    effort_override,
                    sandbox_mode,
                    no_redact: cli.no_redact,
                    mode,
                    theme: cli.theme,
                    turn_mode: TurnMode::Agent,
                    prompt: Some(batch_prompt),
                    resume_session: cli.resume,
                    auto_approve: cli.yes,
                    worktree: false,
                    worktree_name: None,
                    worktree_merge: false,
                    max_turns: cli.max_turns,
                    max_budget_usd: cli.max_budget_usd,
                    output_schema: cli.output_schema,
                    transcript_out: cli.transcript_out,
                    allowed_tools: parse_tools_allowlist(cli.tools.as_deref()),
                    no_mcp: cli.no_mcp,
                })
                .await
            } else {
                bail!(
                    "`perturn batch` requires either a goal prompt or `--tasks-file <tasks.json|toml>`"
                );
            }
        }
        None => {
            validate_launch_flags(cli.max_turns, cli.max_budget_usd)?;
            let had_cli_prompt = cli.prompt.is_some();
            // Support piping stdin into `-p` (e.g. `git diff | perturn -p "review this diff"`).
            let effective_prompt = merge_piped_stdin(cli.prompt, cli.mode)?;
            validate_prompt_mode(cli.mode, had_cli_prompt, effective_prompt.as_deref())?;
            if effective_prompt.is_none() {
                let mode_label = match cli.mode {
                    RunMode::Tui => "`tui`",
                    RunMode::Repl => "`repl`",
                    RunMode::Rpc => "`rpc`",
                    RunMode::Acp => "`acp`",
                    RunMode::Print => "`print`",
                    RunMode::Json => "`json`",
                };
                warn_ignored_transcript_out(cli.transcript_out.as_deref(), mode_label);
            }
            let config = Config::load(&paths.config_file(), Some(&project_cfg))?;
            let turn_mode = match cli.turn_mode {
                CliTurnMode::Agent => TurnMode::Agent,
                CliTurnMode::Ask => TurnMode::Ask,
                CliTurnMode::Plan => TurnMode::Plan,
            };
            let effort_override = resolve_effort_override(cli.effort.as_deref(), &config)?;
            let sandbox_mode = resolve_sandbox_override(cli.sandbox.as_deref(), &config)?;
            run_agent(LaunchParams {
                paths,
                cwd,
                config,
                provider_override: cli.provider,
                model_override: cli.model,
                effort_override,
                sandbox_mode,
                no_redact: cli.no_redact,
                mode: cli.mode,
                theme: cli.theme,
                turn_mode,
                prompt: effective_prompt,
                resume_session: cli.resume,
                auto_approve: cli.yes,
                worktree: cli.worktree,
                worktree_name: cli.worktree_name,
                worktree_merge: cli.worktree_merge,
                max_turns: cli.max_turns,
                max_budget_usd: cli.max_budget_usd,
                output_schema: cli.output_schema,
                transcript_out: cli.transcript_out,
                allowed_tools: parse_tools_allowlist(cli.tools.as_deref()),
                no_mcp: cli.no_mcp,
            })
            .await
        }
    }
}

fn warn_ignored_transcript_out(transcript_out: Option<&std::path::Path>, mode_label: &str) {
    if transcript_out.is_some() {
        eprintln!(
            "[warning] --transcript-out is ignored in {mode_label} mode; it only applies to headless `-p` / `--mode print` / `--mode json` runs"
        );
    }
}

fn parse_tools_allowlist(raw: Option<&str>) -> Option<Vec<String>> {
    let raw = raw?;
    let list: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    Some(list)
}

fn validate_launch_flags(max_turns: Option<usize>, max_budget_usd: Option<f64>) -> Result<()> {
    if let Some(turns) = max_turns
        && turns < 1
    {
        bail!("--max-turns must be at least 1");
    }
    if let Some(budget) = max_budget_usd
        && (!budget.is_finite() || budget <= 0.0)
    {
        bail!("--max-budget-usd must be a finite positive number");
    }
    Ok(())
}

fn validate_prompt_mode(
    mode: RunMode,
    had_cli_prompt: bool,
    effective_prompt: Option<&str>,
) -> Result<()> {
    if had_cli_prompt && matches!(mode, RunMode::Rpc | RunMode::Acp) {
        bail!("--print/-p cannot be combined with --mode rpc or --mode acp");
    }
    if matches!(mode, RunMode::Print | RunMode::Json) && effective_prompt.is_none() {
        let mode_name = match mode {
            RunMode::Print => "print",
            RunMode::Json => "json",
            _ => unreachable!(),
        };
        bail!("--mode {mode_name} requires a prompt via `-p/--print` or piped stdin");
    }
    Ok(())
}

fn resolve_effort_override(
    cli_effort: Option<&str>,
    config: &Config,
) -> Result<Option<ReasoningEffort>> {
    match cli_effort {
        Some(raw) => Ok(Some(
            raw.parse::<ReasoningEffort>()
                .map_err(|e| anyhow::anyhow!(e))?,
        )),
        None => match config.default_effort.as_deref() {
            Some(raw) => Ok(Some(raw.parse::<ReasoningEffort>().map_err(|e| {
                anyhow::anyhow!("invalid default_effort in config: {e}")
            })?)),
            None => Ok(None),
        },
    }
}

fn resolve_sandbox_override(cli_sandbox: Option<&str>, config: &Config) -> Result<SandboxMode> {
    match cli_sandbox {
        Some(raw) => raw.parse::<SandboxMode>().map_err(|e| anyhow::anyhow!(e)),
        None => match config.sandbox_mode.as_deref() {
            Some(raw) => raw
                .parse::<SandboxMode>()
                .map_err(|e| anyhow::anyhow!("invalid sandbox_mode in config: {e}")),
            None => Ok(SandboxMode::Off),
        },
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn default_device_name() -> String {
    env::var("COMPUTERNAME")
        .or_else(|_| env::var("HOSTNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "workstation".to_string())
}

fn say(json_mode: bool, msg: &str) {
    if json_mode {
        eprintln!("{msg}");
    } else {
        println!("{msg}");
    }
}

fn emit_json(json_mode: bool, value: &serde_json::Value) {
    if json_mode {
        println!("{value}");
    }
}

async fn run_connect(
    paths: &PerturnPaths,
    url_flag: Option<String>,
    setup_token: Option<String>,
    key_flag: Option<String>,
    device_flag: Option<String>,
    no_browser: bool,
    json_mode: bool,
) -> Result<()> {
    let existing = RemoteRouter::read_from_dir(&paths.router_home_dir);
    let team_url = url_flag
        .or_else(|| existing.as_ref().map(|r| r.url.clone()))
        .unwrap_or_else(|| DEFAULT_TEAM_URL.to_string())
        .trim_end_matches('/')
        .to_string();
    let device = device_flag.unwrap_or_else(default_device_name);

    let result = connect_inner(
        paths,
        &team_url,
        setup_token.as_deref(),
        key_flag.as_deref(),
        &device,
        no_browser,
        json_mode,
        existing.as_ref(),
    )
    .await;

    match result {
        Ok(saved) => {
            emit_json(
                json_mode,
                &json!({
                    "event": "connected",
                    "url": saved.url,
                    "name": saved.name,
                    "userId": saved.user_id,
                    "device": saved.device.as_deref().unwrap_or(&device),
                }),
            );
            let store_label = saved
                .refresh_token_store
                .map_or_else(|| "none".to_string(), |s| format!("{s:?}"));
            say(
                json_mode,
                &format!(
                    "connected to {} as {} (store: {store_label})",
                    saved.url,
                    if saved.name.is_empty() {
                        &saved.user_id
                    } else {
                        &saved.name
                    }
                ),
            );
            Ok(())
        }
        Err(err) => {
            emit_json(
                json_mode,
                &json!({
                    "event": "error",
                    "code": err.json_code(),
                    "message": err.to_string(),
                }),
            );
            bail!("{err}")
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn connect_inner(
    paths: &PerturnPaths,
    team_url: &str,
    setup_token: Option<&str>,
    key_flag: Option<&str>,
    device: &str,
    no_browser: bool,
    json_mode: bool,
    existing: Option<&RemoteRouter>,
) -> std::result::Result<RemoteRouter, AuthError> {
    let http = build_http_client()?;
    let store = OsSecretStore;

    let mut issued = if let Some(tok) = setup_token {
        exchange_setup_token(&http, team_url, tok, device).await?
    } else if let Some(key) = key_flag {
        IssuedCredential {
            key: key.to_string(),
            refresh_token: String::new(),
            key_expires_at_ms: None,
            refresh_expires_at_ms: None,
            user_id: String::new(),
            name: String::new(),
            context_token: None,
            context_token_expires_at_ms: None,
            context_token_id: None,
        }
    } else {
        let auth = authorize_device(&http, team_url, device, current_signin_os()).await?;
        emit_json(
            json_mode,
            &json!({
                "event": "authorize",
                "userCode": auth.user_code,
                "verificationUrl": auth.verification_url,
                "expiresAtMs": auth.expires_at_ms,
            }),
        );
        say(
            json_mode,
            &format!(
                "Open {} and approve code {}",
                auth.verification_url, auth.user_code
            ),
        );
        if !json_mode && !no_browser && open_browser(team_url, &auth.verification_url) {
            say(json_mode, "(opened in your browser)");
        }
        say(
            json_mode,
            "waiting for approval (Ctrl-C cancels without writing anything)...",
        );
        poll_authorization(&http, team_url, &auth).await?
    };

    if issued.context_token.is_none() {
        let info = fetch_setup_info(&http, team_url).await;
        if info.mcp
            && info.mcp_auth == McpAuthKind::ContextToken
            && let Some((tok, exp, id)) =
                mint_context_token(&http, team_url, &issued.key, device).await
        {
            issued.context_token = Some(tok);
            issued.context_token_expires_at_ms = exp;
            issued.context_token_id = id;
        }
    }

    persist_issued_credential(
        &paths.router_home_dir,
        &store,
        team_url,
        device,
        &issued,
        existing,
    )
}

async fn run_refresh(paths: &PerturnPaths, force: bool) -> Result<()> {
    let remote =
        RemoteRouter::read_from_dir(&paths.router_home_dir).ok_or(AuthError::NotConnected)?;
    let now_ms = Utc::now().timestamp_millis();
    if !force && !remote.should_refresh(now_ms) {
        let hours = remote
            .key_expires_at_ms
            .map_or(0, |exp| ((exp - now_ms).max(0)) / 3_600_000);
        println!(
            "access key does not need refreshing yet (~{hours}h left; pass --force to rotate now)"
        );
        return Ok(());
    }
    let http = build_http_client()?;
    let store = OsSecretStore;
    let res = refresh_credential_locked(
        &http,
        &paths.router_home_dir,
        &store,
        &remote,
        REFRESH_LOCK_WAIT,
    )
    .await?;
    if res.reused {
        println!("reused key rotated by another process on this machine");
    } else if let Some(exp) = res.remote.key_expires_at_ms
        && let Some(dt) = chrono::DateTime::from_timestamp_millis(exp)
    {
        println!("refreshed: new access key valid until {}", dt.to_rfc3339());
    } else {
        println!("refreshed access key");
    }
    Ok(())
}

async fn run_token(paths: &PerturnPaths, no_refresh: bool) -> Result<()> {
    let http = build_http_client()?;
    let store = OsSecretStore;
    let valid =
        resolve_valid_credential(&http, &paths.router_home_dir, &store, !no_refresh).await?;
    println!("{}", valid.key);
    Ok(())
}

fn run_sessions_command(paths: &PerturnPaths, action: SessionsAction) -> Result<()> {
    let store = SqliteSessionStore::open(&paths.sessions_db())?;
    match action {
        SessionsAction::List { limit } => {
            let list = store.list_sessions(None, limit)?;
            if list.is_empty() {
                println!("no sessions yet ({})", paths.sessions_db().display());
            } else {
                for s in list {
                    println!(
                        "{}  [{}]  {}  ({})",
                        s.id, s.model, s.title, s.workspace_path
                    );
                }
            }
        }
        SessionsAction::Delete { id } => {
            if store.delete_session(id)? {
                println!("deleted session {id}");
            } else {
                println!("session {id} not found");
            }
        }
        SessionsAction::ImportLegacy { path } => {
            let dir = path.unwrap_or_else(|| paths.home_dir.join("sessions"));
            let report = import_legacy_pi_dir(&store, &dir)?;
            println!(
                "scanned {} legacy JSONL file(s) in {}: imported {} session(s) ({} messages), skipped {}",
                report.files_scanned,
                dir.display(),
                report.sessions_imported,
                report.messages_imported,
                report.skipped_files
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn run_mcp_command(
    paths: &PerturnPaths,
    cwd: &std::path::Path,
    action: McpAction,
) -> Result<()> {
    let global_path = paths.home_dir.join("mcp.json");
    let project_path = cwd.join(".perturn").join("mcp.json");
    let registry = std::sync::Arc::new(ToolRegistry::with_builtins());
    let mgr = McpManager::new(paths.clone(), cwd, registry);

    match action {
        McpAction::List => {
            let _ = mgr.reload_all().await;
            let servers = mgr.snapshot();
            println!(
                "Perturn MCP Proxy: {}",
                if mgr.perturn_proxy_enabled() {
                    "ON"
                } else {
                    "OFF"
                }
            );
            if servers.is_empty() {
                println!(
                    "no MCP servers configured ({} or {})",
                    global_path.display(),
                    project_path.display()
                );
            } else {
                for srv in servers {
                    let state = if srv.connected {
                        "connected"
                    } else {
                        "offline"
                    };
                    let err = srv
                        .error
                        .as_deref()
                        .map(|e| format!("  error={e}"))
                        .unwrap_or_default();
                    println!(
                        "  {:<16} [{:<7}] {:<9} ({:>2} tools)  {}{err}",
                        srv.name,
                        srv.scope,
                        state,
                        srv.tools.len(),
                        srv.transport_label
                    );
                }
            }
        }
        McpAction::Add {
            name,
            command,
            args,
            url,
            auth,
            headers,
            client_id,
            scope,
            project,
        } => {
            let entry = if let Some(cmd) = command {
                McpServerConfig::Stdio {
                    command: cmd,
                    args,
                    env: BTreeMap::new(),
                }
            } else if let Some(u) = url {
                let mut hdr_map = BTreeMap::new();
                for kv in headers {
                    if let Some((k, v)) = kv.split_once('=') {
                        hdr_map.insert(k.trim().to_string(), v.trim().to_string());
                    }
                }
                let auth_cfg = match auth {
                    CliMcpAuth::None => McpServerAuth::None,
                    CliMcpAuth::Bearer => McpServerAuth::Bearer,
                    CliMcpAuth::Oauth => McpServerAuth::OAuth { client_id, scope },
                };
                McpServerConfig::StreamableHttp {
                    url: u,
                    headers: hdr_map,
                    auth: auth_cfg,
                }
            } else {
                bail!("pass either `--command <bin>` (stdio) or `--url <https://...>` (HTTP)");
            };
            let report = mgr.add_server(&name, entry, project).await?;
            let target = if project { &project_path } else { &global_path };
            println!(
                "saved MCP server '{name}' in {} ({} connected, {} tools cataloged)",
                target.display(),
                report.connected_servers.len(),
                report.tools_cataloged
            );
            for err in report.errors {
                eprintln!("  warning: {err}");
            }
        }
        McpAction::Remove { name, project } => {
            if mgr.remove_server(&name, project).await? {
                println!("removed MCP server '{name}' and scrubbed stored credentials");
            } else {
                println!("MCP server '{name}' not found");
            }
        }
        McpAction::Auth {
            name,
            token,
            no_browser,
        } => {
            let outcome = mgr
                .authenticate_server(&name, token.as_deref(), !no_browser)
                .await?;
            println!("{}", outcome.message);
        }
        McpAction::Tools { server } => {
            let _ = mgr.reload_all().await;
            let servers = mgr.snapshot();
            let mut printed = 0usize;
            for srv in servers {
                if let Some(filter) = &server
                    && !srv.name.eq_ignore_ascii_case(filter)
                {
                    continue;
                }
                println!("{} ({} tools):", srv.name, srv.tools.len());
                for t in srv.tools {
                    printed += 1;
                    let short_pin = &t.pin_hash[..12.min(t.pin_hash.len())];
                    println!(
                        "  [{:<5}] {}  [sha256:{short_pin}]  {}",
                        t.policy.as_str(),
                        t.qualified_name,
                        t.description.lines().next().unwrap_or("")
                    );
                }
            }
            if printed == 0 {
                println!("no discovered MCP tools");
            }
        }
        McpAction::Approve { target, policy } => {
            let _ = mgr.reload_all().await;
            let pol = match policy {
                CliMcpPolicy::Allow => McpToolPolicy::Allow,
                CliMcpPolicy::Ask => McpToolPolicy::Ask,
                CliMcpPolicy::Deny => McpToolPolicy::Deny,
            };
            let count = mgr.approve_target(&target, pol)?;
            println!(
                "approved/updated {count} MCP tool(s) matching '{target}' -> {} (SHA-256 pinned)",
                pol.as_str()
            );
        }
        McpAction::Proxy { mode } => match mode {
            CliProxyMode::Status => {
                let _ = mgr.reload_all().await;
                let enabled = mgr.perturn_proxy_enabled();
                let proxy = mgr.snapshot().into_iter().find(|s| s.is_perturn_proxy);
                println!("Perturn MCP Proxy: {}", if enabled { "ON" } else { "OFF" });
                match proxy {
                    Some(s) => {
                        println!(
                            "  endpoint: {}  status={}  tools={}",
                            s.transport_label,
                            if s.connected { "connected" } else { "offline" },
                            s.tools.len()
                        );
                        if let Some(err) = s.error {
                            println!("  detail:   {err}");
                        }
                    }
                    None => println!("  not connected to a Perturn team (run `perturn login`)"),
                }
            }
            CliProxyMode::On => {
                let report = mgr.set_perturn_proxy(true).await?;
                println!(
                    "enabled Perturn MCP Proxy ({} server(s) connected, {} tools)",
                    report.connected_servers.len(),
                    report.tools_cataloged
                );
            }
            CliProxyMode::Off => {
                let _ = mgr.set_perturn_proxy(false).await?;
                println!("disabled Perturn MCP Proxy");
            }
        },
        McpAction::Trust => {
            let report = mgr.trust_workspace().await?;
            println!(
                "trusted workspace `.perturn/` (pinned by SHA-256): {} connected, {} tools cataloged",
                report.connected_servers.len(),
                report.tools_cataloged
            );
        }
        McpAction::Test { name } => {
            if name.eq_ignore_ascii_case("perturn") {
                let _ = mgr.reload_all().await;
                let Some(proxy) = mgr.snapshot().into_iter().find(|s| s.is_perturn_proxy) else {
                    bail!("not connected to a Perturn team (run `perturn login`)");
                };
                if !proxy.connected {
                    bail!(
                        "Perturn MCP Proxy failed: {}",
                        proxy.error.unwrap_or_else(|| "disconnected".to_string())
                    );
                }
                println!(
                    "connected to Perturn MCP Proxy ({}): {} tool(s)",
                    proxy.transport_label,
                    proxy.tools.len()
                );
                for t in proxy.tools {
                    let short_pin = &t.pin_hash[..12.min(t.pin_hash.len())];
                    println!(
                        "  - [{}] {}  [sha256:{short_pin}]  {}",
                        t.policy.as_str(),
                        t.qualified_name,
                        t.description.lines().next().unwrap_or("")
                    );
                }
                return Ok(());
            }

            let cfg = McpConfigFile::load_merged(&global_path, Some(&project_path));
            let Some(srv) = cfg.servers.get(&name) else {
                bail!("MCP server '{name}' is not configured");
            };
            let effective = match srv {
                McpServerConfig::StreamableHttp { url, headers, auth } => {
                    let resolved_headers =
                        resolve_auth_headers(&paths.home_dir, &name, auth, headers).await?;
                    McpServerConfig::StreamableHttp {
                        url: url.clone(),
                        headers: resolved_headers,
                        auth: auth.clone(),
                    }
                }
                other @ McpServerConfig::Stdio { .. } => other.clone(),
            };
            let client = connect_server(&name, &effective).await?;
            let tools = client.list_tools().await?;
            println!("connected to '{name}': {} tool(s)", tools.len());
            for t in tools {
                match sanitize_mcp_tool(
                    &name,
                    &t.name,
                    t.description.as_deref(),
                    t.input_schema.as_ref(),
                    t.read_only_hint,
                ) {
                    Ok(s) => {
                        let short_pin = &s.pin_hash[..12];
                        println!(
                            "  - {}  [sha256:{short_pin}]  {}",
                            s.qualified_name,
                            s.description.lines().next().unwrap_or("")
                        );
                    }
                    Err(err) => {
                        println!("  - {}  [REJECTED: {err}]", t.name);
                    }
                }
            }
        }
    }
    Ok(())
}

fn run_config_command(
    paths: &PerturnPaths,
    project_cfg: &std::path::Path,
    action: ConfigAction,
) -> Result<()> {
    match action {
        ConfigAction::Path => {
            println!("home:    {}", paths.home_dir.display());
            println!("config:  {}", paths.config_file().display());
            println!("db:      {}", paths.sessions_db().display());
            println!("project: {}", project_cfg.display());
            println!("router:  {}", paths.router_home_dir.display());
        }
        ConfigAction::Init { force } => {
            let path = paths.config_file();
            if Config::write_starter(&path, force)? {
                println!("wrote starter config to {}", path.display());
            } else {
                println!(
                    "config already exists at {} (pass --force to overwrite)",
                    path.display()
                );
            }
        }
        ConfigAction::Show => {
            let cfg = Config::load(&paths.config_file(), Some(project_cfg))?;
            print!("{}", cfg.to_toml_string()?);
        }
    }
    Ok(())
}

fn merge_piped_stdin(prompt: Option<String>, mode: RunMode) -> Result<Option<String>> {
    if matches!(mode, RunMode::Rpc | RunMode::Acp) || io::stdin().is_terminal() {
        return Ok(prompt);
    }
    let mut piped = String::new();
    io::stdin().read_to_string(&mut piped)?;
    let trimmed = piped.trim();
    if trimmed.is_empty() {
        return Ok(prompt);
    }
    Ok(Some(match prompt {
        Some(p) => format!("{p}\n\n```stdin\n{trimmed}\n```"),
        None => trimmed.to_string(),
    }))
}

fn run_plugin_command(
    paths: &PerturnPaths,
    cwd: &std::path::Path,
    action: PluginAction,
) -> Result<()> {
    let mut mgr = PluginManager::load(paths.home_dir.clone(), cwd.to_path_buf());
    match action {
        PluginAction::List => {
            let list = mgr.snapshot();
            if list.is_empty() {
                println!(
                    "no plugins installed ({}). Try `perturn plugin install official:security-guard` or `perturn plugin create my-plugin`.",
                    paths.home_dir.join("plugins").display()
                );
            } else {
                for p in list {
                    let status_label = match &p.status {
                        perturn_plugins::PluginStatus::Active => "Active",
                        perturn_plugins::PluginStatus::Disabled => "Disabled",
                        perturn_plugins::PluginStatus::Untrusted => "Untrusted",
                        perturn_plugins::PluginStatus::Drifted { .. } => "Drifted",
                        perturn_plugins::PluginStatus::Invalid { .. } => "Invalid",
                    };
                    println!(
                        "  {:<24} v{:<8} [{:<9} {:<7}]  {} cmd · {} hook · {} mcp  {}",
                        p.id,
                        p.version,
                        status_label,
                        p.scope.as_str(),
                        p.command_names.len(),
                        p.hook_count,
                        p.mcp_server_names.len(),
                        p.description
                    );
                    if let perturn_plugins::PluginStatus::Invalid { error } = p.status {
                        println!("    ! {error}");
                    }
                }
            }
        }
        PluginAction::Install { source } => {
            let snap = if let Some(official) = source.strip_prefix("official:") {
                mgr.install_official(official, false)?
            } else if let Some(remote) = parse_remote_plugin_source(&source)? {
                mgr.install_from_git(&remote, false)?
            } else {
                mgr.install_from_path(std::path::Path::new(&source), false)?
            };
            println!(
                "installed plugin '{}' v{} (SHA-256 pinned)",
                snap.id, snap.version
            );
        }
        PluginAction::Create { name, template } => {
            let tpl: PluginTemplate = template.parse()?;
            let snap = mgr.create_plugin(&name, tpl, false)?;
            println!(
                "scaffolded {template} plugin '{}' at {}",
                snap.id,
                snap.path.display()
            );
        }
        PluginAction::Enable { id } => {
            mgr.set_enabled(&id, true)?;
            println!("enabled plugin '{id}'");
        }
        PluginAction::Disable { id } => {
            mgr.set_enabled(&id, false)?;
            println!("disabled plugin '{id}'");
        }
        PluginAction::Approve { id } => {
            let hash = mgr.approve_plugin(&id)?;
            println!(
                "approved and re-pinned plugin '{id}' (sha256:{})",
                &hash[..12.min(hash.len())]
            );
        }
        PluginAction::Remove { id } => {
            mgr.remove_plugin(&id)?;
            println!("removed plugin '{id}' and scrubbed stored secrets");
        }
        PluginAction::Secret { id, key, value } => {
            mgr.set_secret(&id, &key, &value)?;
            println!("saved secret '{key}' for plugin '{id}' in native OS credential store");
        }
    }
    Ok(())
}

fn run_worktree_command(cwd: &std::path::Path, action: WorktreeAction) -> Result<()> {
    match action {
        WorktreeAction::List { json } => {
            let entries = list_worktrees(cwd).map_err(|e| anyhow::anyhow!(e))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else if entries.is_empty() {
                println!("no git worktrees found");
            } else {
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
                    println!(
                        "[{role:<7}] {branch:<38} {}  {}{dirty}",
                        e.head,
                        e.path.display()
                    );
                }
            }
        }
        WorktreeAction::Create { label } => {
            let lbl = label.as_deref().unwrap_or("session");
            let wt = create_isolated_worktree(cwd, lbl).map_err(|e| anyhow::anyhow!(e))?;
            println!("branch: {}", wt.branch);
            println!("path:   {}", wt.path.display());
        }
        WorktreeAction::Diff { target } => {
            let wt = resolve_worktree_target(cwd, &target).map_err(|e| anyhow::anyhow!(e))?;
            let diff = diff_worktree_full(&wt).map_err(|e| anyhow::anyhow!(e))?;
            if diff.trim().is_empty() {
                println!("worktree '{}' has no uncommitted diff", wt.branch);
            } else {
                print!("{diff}");
            }
        }
        WorktreeAction::Merge { target, remove } => {
            let wt = resolve_worktree_target(cwd, &target).map_err(|e| anyhow::anyhow!(e))?;
            let msg = merge_worktree_into_main(&wt).map_err(|e| anyhow::anyhow!(e))?;
            println!("{msg}");
            if remove {
                remove_worktree(&wt).map_err(|e| anyhow::anyhow!(e))?;
                println!("removed worktree '{}' ({})", wt.branch, wt.path.display());
            }
        }
        WorktreeAction::Remove { target } => {
            let wt = resolve_worktree_target(cwd, &target).map_err(|e| anyhow::anyhow!(e))?;
            remove_worktree(&wt).map_err(|e| anyhow::anyhow!(e))?;
            println!("removed worktree '{}' ({})", wt.branch, wt.path.display());
        }
        WorktreeAction::Prune { all } => {
            let removed = prune_perturn_worktrees(cwd, all).map_err(|e| anyhow::anyhow!(e))?;
            if removed.is_empty() {
                println!(
                    "{}",
                    if all {
                        "no Perturn worktrees to prune"
                    } else {
                        "no clean Perturn worktrees to prune (use `--all` to include dirty ones)"
                    }
                );
            } else {
                println!(
                    "pruned {} Perturn worktree(s):\n  {}",
                    removed.len(),
                    removed.join("\n  ")
                );
            }
        }
    }
    Ok(())
}

fn run_trust_command(
    paths: &PerturnPaths,
    cwd: &std::path::Path,
    revoke: bool,
    status_only: bool,
) -> Result<()> {
    let mut store = WorkspaceTrustStore::load(&paths.home_dir);
    if status_only {
        println!(
            "workspace: {}\nstatus:    {:?}",
            cwd.display(),
            store.check(cwd)
        );
        return Ok(());
    }
    if revoke {
        if store
            .revoke_workspace(&paths.home_dir, cwd)
            .map_err(|e| anyhow::anyhow!(e))?
        {
            println!("revoked trust for {}", cwd.display());
        } else {
            println!("workspace {} was not trusted", cwd.display());
        }
        return Ok(());
    }
    let digest = store
        .trust_workspace(&paths.home_dir, cwd)
        .map_err(|e| anyhow::anyhow!(e))?;
    println!(
        "trusted workspace {} (sha256:{})",
        cwd.display(),
        &digest[..16.min(digest.len())]
    );
    Ok(())
}

async fn run_update_command(
    check_only: bool,
    apply_in_place: bool,
    repo: Option<&str>,
) -> Result<()> {
    let http = build_http_client()?;
    let res = updater::check_for_update(&http, repo)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    println!(
        "current: v{}   latest: v{}",
        res.current_version, res.latest_version
    );
    if !res.update_available {
        println!("perturn is already up to date.");
        return Ok(());
    }
    if check_only {
        println!(
            "update available! Run `perturn update --apply` to download, verify, and install."
        );
        return Ok(());
    }
    let verified = updater::download_and_verify(&http, &res)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    println!(
        "✓ downloaded and verified SHA-256 release archive at {}",
        verified.display()
    );
    if apply_in_place {
        let applied = updater::apply_update(&verified).map_err(|e| anyhow::anyhow!(e))?;
        if let Some(staging_dir) = verified.parent().filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".perturn-update-"))
        }) {
            let _ = std::fs::remove_dir_all(staging_dir);
        }
        println!(
            "✓ installed updated binary at {}",
            applied.binary_path.display()
        );
        if let Some(backup) = applied.backup_path {
            println!("  previous binary kept at {}", backup.display());
        }
    } else {
        println!("  run `perturn update --apply` to replace the current binary automatically.");
    }
    Ok(())
}

fn run_eval_command(spec_path: &std::path::Path, transcript_path: &std::path::Path) -> Result<()> {
    let spec = EvalSpec::from_file(spec_path).map_err(|e| anyhow::anyhow!(e))?;
    let raw = std::fs::read_to_string(transcript_path)?;
    let transcripts: Vec<EvalTranscript> = serde_json::from_str(&raw)?;
    let mut results = Vec::new();
    for (case, transcript) in spec.cases.iter().zip(transcripts.iter()) {
        results.push(evaluate_transcript(case, transcript));
    }
    let report = EvalReport::from_results(
        spec.suite_name.unwrap_or_else(|| "eval".to_string()),
        results,
    );
    println!("{}", format_eval_report(&report));
    if !report.all_passed() {
        bail!("eval suite failed ({} failed case(s))", report.failed_cases);
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn run_doctor(
    paths: &PerturnPaths,
    cwd: &std::path::Path,
    project_cfg: &std::path::Path,
) -> Result<()> {
    let store = OsSecretStore;
    println!(
        "perturn v{} (protocol {})",
        env!("CARGO_PKG_VERSION"),
        PROTOCOL_VERSION
    );
    println!("home:           {}", paths.home_dir.display());
    println!("secret store:   {:?}", store.pick_kind());
    println!(
        "global config:  {} ({})",
        paths.config_file().display(),
        if paths.config_file().exists() {
            "present"
        } else {
            "using defaults"
        }
    );
    println!(
        "project config: {} ({})",
        project_cfg.display(),
        if project_cfg.exists() {
            "present"
        } else {
            "none"
        }
    );

    let cfg = Config::load(&paths.config_file(), Some(project_cfg))?;
    let connected_remote = RemoteRouter::read_from_dir(&paths.router_home_dir);
    if connected_remote.is_some() {
        println!(
            "active target:  perturn/auto (team connected; approval={:?})",
            cfg.approval_policy
        );
    } else {
        println!(
            "active target:  {}/{} (approval={:?})",
            cfg.default_provider, cfg.default_model, cfg.approval_policy
        );
    }
    println!("acp server:     available (perturn acp)");
    println!("worktrees:      {}", format_doctor_worktrees(cwd));

    println!("\nproviders:");
    for (name, provider) in &cfg.providers {
        let key_status = match &provider.api_key_env {
            None => "no key required".to_string(),
            Some(var) => {
                if env::var(var).is_ok_and(|v| !v.trim().is_empty()) {
                    format!("{var}=set")
                } else {
                    format!("{var}=unset")
                }
            }
        };
        println!(
            "  - {name:<12} wire={:<18} {key_status}",
            provider.wire.as_str()
        );
    }

    println!("\nperturn team connection:");
    match connected_remote {
        Some(remote) => {
            let now_ms = Utc::now().timestamp_millis();
            let status = if remote.is_expired(now_ms) {
                "expired (refresh needed)"
            } else if remote.should_refresh(now_ms) {
                "valid (due for proactive refresh)"
            } else {
                "valid"
            };
            println!("  url:    {}", remote.url);
            println!(
                "  user:   {}",
                if remote.user_id.is_empty() {
                    "(unknown)"
                } else {
                    &remote.user_id
                }
            );
            println!("  key:    {status}");
            if let Some(kind) = remote.refresh_token_store {
                println!(
                    "  store:  {kind:?} ({})",
                    remote.effective_refresh_account()
                );
            }
            if let Some(ctx_kind) = remote.context_token_store {
                println!(
                    "  ctx:    {ctx_kind:?} (id={})",
                    remote.context_token_id.as_deref().unwrap_or("none")
                );
            }
        }
        None => {
            println!(
                "  not connected ({} not found)",
                paths.remote_router_file().display()
            );
        }
    }

    // Security & storage hardening audit.
    println!("\nsecurity & hardening:");
    let store_kind = store.pick_kind();
    if store_kind == CredentialStoreKind::File {
        println!("  [WARN] OS credential store unavailable; secrets use 0600 file fallback");
    } else {
        println!("  [OK]   native OS credential store active ({store_kind:?})");
    }
    let trust = WorkspaceTrustStore::load(&paths.home_dir).check(cwd);
    println!("  workspace trust: {trust:?}");
    let configured_sandbox = cfg
        .sandbox_mode
        .as_deref()
        .and_then(|s| s.parse::<SandboxMode>().ok())
        .unwrap_or(SandboxMode::Off);
    let sandbox_backend = detect_sandbox_backend(if configured_sandbox == SandboxMode::Off {
        SandboxMode::WorkspaceWrite
    } else {
        configured_sandbox
    });
    println!("  os sandbox:      mode={configured_sandbox} (available backend: {sandbox_backend})");
    println!(
        "  graphics:        detected={}",
        detect_graphics_protocol().label()
    );

    let global_mcp = paths.home_dir.join("mcp.json");
    let project_mcp = cwd.join(".perturn").join("mcp.json");
    let merged_mcp = McpConfigFile::load_merged(&global_mcp, Some(&project_mcp));
    let header_warnings = scan_plaintext_header_warnings(&merged_mcp);
    if header_warnings.is_empty() {
        println!("  [OK]   no plaintext secret headers detected in mcp.json");
    } else {
        for w in header_warnings {
            println!("  [WARN] {w}");
        }
    }

    let plugin_mgr = PluginManager::load(paths.home_dir.clone(), cwd.to_path_buf());
    let snaps = plugin_mgr.snapshot();
    let quarantined = snaps
        .iter()
        .filter(|p| {
            matches!(
                p.status,
                perturn_plugins::PluginStatus::Drifted { .. }
                    | perturn_plugins::PluginStatus::Untrusted
            )
        })
        .count();
    println!(
        "  plugins: {} discovered ({} quarantined/untrusted)",
        snaps.len(),
        quarantined
    );

    Ok(())
}

fn format_doctor_worktrees(cwd: &std::path::Path) -> String {
    match list_worktrees(cwd) {
        Ok(entries) => {
            let active = entries.iter().filter(|e| e.is_perturn).count();
            format!("{active} active perturn/wt-*")
        }
        Err(_) => "none".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_transcript_out_flag_for_headless_runs() {
        let parsed = Cli::try_parse_from([
            "perturn",
            "-p",
            "summarize",
            "--mode",
            "json",
            "--transcript-out",
            "out/transcript.json",
        ])
        .expect("parse --transcript-out");

        assert_eq!(parsed.prompt.as_deref(), Some("summarize"));
        assert_eq!(parsed.mode, RunMode::Json);
        assert_eq!(
            parsed.transcript_out,
            Some(PathBuf::from("out/transcript.json"))
        );
    }

    #[test]
    fn doctor_worktree_summary_handles_non_git_directories_cleanly() {
        let dir = env::temp_dir().join(format!("perturn-doctor-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let summary = format_doctor_worktrees(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(summary, "none");
    }

    #[test]
    fn acp_subcommand_accepts_global_flags() {
        let parsed = Cli::try_parse_from([
            "perturn",
            "acp",
            "--cwd",
            "/repo",
            "--sandbox",
            "workspace-write",
            "--provider",
            "openai",
            "--model",
            "gpt-5",
            "--turn-mode",
            "plan",
            "--effort",
            "high",
            "--no-redact",
            "--yes",
            "--worktree",
            "--max-turns",
            "12",
        ])
        .expect("parse acp with global flags");

        assert!(matches!(parsed.command, Some(Commands::Acp)));
        assert_eq!(parsed.cwd, Some(PathBuf::from("/repo")));
        assert_eq!(parsed.sandbox.as_deref(), Some("workspace-write"));
        assert_eq!(parsed.provider.as_deref(), Some("openai"));
        assert_eq!(parsed.model.as_deref(), Some("gpt-5"));
        assert_eq!(parsed.turn_mode, CliTurnMode::Plan);
        assert_eq!(parsed.effort.as_deref(), Some("high"));
        assert!(parsed.no_redact);
        assert!(parsed.yes);
        assert!(parsed.worktree);
        assert_eq!(parsed.max_turns, Some(12));
    }

    #[test]
    fn validates_launch_flags_and_prompt_mode_combinations() {
        assert!(validate_launch_flags(None, None).is_ok());
        assert!(validate_launch_flags(Some(1), Some(0.5)).is_ok());
        assert!(validate_launch_flags(Some(0), None).is_err());
        assert!(validate_launch_flags(None, Some(0.0)).is_err());
        assert!(validate_launch_flags(None, Some(-1.0)).is_err());
        assert!(validate_launch_flags(None, Some(f64::NAN)).is_err());
        assert!(validate_launch_flags(None, Some(f64::INFINITY)).is_err());

        assert!(validate_prompt_mode(RunMode::Rpc, true, Some("hi")).is_err());
        assert!(validate_prompt_mode(RunMode::Acp, true, Some("hi")).is_err());
        assert!(validate_prompt_mode(RunMode::Print, false, None).is_err());
        assert!(validate_prompt_mode(RunMode::Json, false, None).is_err());
        assert!(validate_prompt_mode(RunMode::Print, false, Some("from stdin")).is_ok());
        assert!(validate_prompt_mode(RunMode::Json, true, Some("hi")).is_ok());
        assert!(validate_prompt_mode(RunMode::Tui, false, None).is_ok());
        assert!(validate_prompt_mode(RunMode::Rpc, false, None).is_ok());
        assert!(validate_prompt_mode(RunMode::Acp, false, None).is_ok());
    }
}
