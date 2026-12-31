//! Zero-dependency shell completion script generator (`perturn completions <shell>`).

use std::fmt;

use clap::ValueEnum;

/// Supported shells for `perturn completions <shell>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[allow(dead_code)]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

impl fmt::Display for CompletionShell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bash => f.write_str("bash"),
            Self::Zsh => f.write_str("zsh"),
            Self::Fish => f.write_str("fish"),
            Self::Powershell => f.write_str("powershell"),
        }
    }
}

/// Generates an idiomatic shell completion script for `perturn`.
#[allow(dead_code)]
pub fn generate_completion_script(shell: CompletionShell) -> String {
    match shell {
        CompletionShell::Bash => BASH_COMPLETION.to_string(),
        CompletionShell::Zsh => ZSH_COMPLETION.to_string(),
        CompletionShell::Fish => FISH_COMPLETION.to_string(),
        CompletionShell::Powershell => POWERSHELL_COMPLETION.to_string(),
    }
}

const BASH_COMPLETION: &str = r#"# bash completion for perturn
# Install: eval "$(perturn completions bash)"

_perturn_completions() {
    local cur prev subcmd
    COMPREPLY=()
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"

    local subcommands="login connect refresh token logout sessions mcp plugin trust update eval config doctor models completions acp worktree batch"
    local top_flags="-p --print --mode --theme --turn-mode --effort --sandbox --no-redact -y --yes -w --worktree --worktree-name --worktree-merge --max-turns --max-budget-usd --output-schema --transcript-out --resume --provider --model --cwd --tools --no-mcp -h --help -V --version"

    subcmd=""
    local i
    for ((i = 1; i < COMP_CWORD; i++)); do
        case "${COMP_WORDS[i]}" in
            login|connect|refresh|token|logout|sessions|mcp|plugin|trust|update|eval|config|doctor|models|completions|acp|worktree|batch)
                subcmd="${COMP_WORDS[i]}"
                break
                ;;
        esac
    done

    case "${prev}" in
        --mode)
            COMPREPLY=( $(compgen -W "tui repl print json rpc acp" -- "${cur}") )
            return 0
            ;;
        --theme)
            COMPREPLY=( $(compgen -W "dark light" -- "${cur}") )
            return 0
            ;;
        --turn-mode)
            COMPREPLY=( $(compgen -W "agent ask plan" -- "${cur}") )
            return 0
            ;;
        --effort)
            COMPREPLY=( $(compgen -W "off low medium high max" -- "${cur}") )
            return 0
            ;;
        --sandbox)
            COMPREPLY=( $(compgen -W "off read-only workspace-write workspace-offline" -- "${cur}") )
            return 0
            ;;
        --provider)
            COMPREPLY=( $(compgen -W "perturn openai anthropic gemini openrouter ollama" -- "${cur}") )
            return 0
            ;;
        --cwd)
            COMPREPLY=( $(compgen -d -- "${cur}") )
            return 0
            ;;
        --output-schema|--transcript|--transcript-out|--tasks-file)
            COMPREPLY=( $(compgen -f -- "${cur}") )
            return 0
            ;;
    esac

    case "${subcmd}" in
        "")
            if [[ "${cur}" == -* ]]; then
                COMPREPLY=( $(compgen -W "${top_flags}" -- "${cur}") )
            else
                COMPREPLY=( $(compgen -W "${subcommands} ${top_flags}" -- "${cur}") )
            fi
            ;;
        login)
            COMPREPLY=( $(compgen -W "--url --device --no-browser --json --help" -- "${cur}") )
            ;;
        connect)
            COMPREPLY=( $(compgen -W "--url --setup-token --key --device --no-browser --json --help" -- "${cur}") )
            ;;
        refresh)
            COMPREPLY=( $(compgen -W "--force --help" -- "${cur}") )
            ;;
        token)
            COMPREPLY=( $(compgen -W "--no-refresh --help" -- "${cur}") )
            ;;
        sessions)
            COMPREPLY=( $(compgen -W "list delete import-legacy --help" -- "${cur}") )
            ;;
        mcp)
            COMPREPLY=( $(compgen -W "list add remove auth tools approve proxy trust test --help" -- "${cur}") )
            ;;
        plugin)
            COMPREPLY=( $(compgen -W "list install create enable disable approve remove secret --help" -- "${cur}") )
            ;;
        trust)
            COMPREPLY=( $(compgen -W "--revoke --status --help" -- "${cur}") )
            ;;
        update)
            COMPREPLY=( $(compgen -W "--check --apply --repo --help" -- "${cur}") )
            ;;
        eval)
            COMPREPLY=( $(compgen -W "--transcript --help" -- "${cur}") )
            ;;
        config)
            COMPREPLY=( $(compgen -W "path init show --help" -- "${cur}") )
            ;;
        models)
            COMPREPLY=( $(compgen -W "-f --filter --json --help" -- "${cur}") )
            ;;
        completions)
            COMPREPLY=( $(compgen -W "bash zsh fish powershell --help" -- "${cur}") )
            ;;
        worktree)
            COMPREPLY=( $(compgen -W "list create diff merge remove prune --help" -- "${cur}") )
            ;;
        batch)
            COMPREPLY=( $(compgen -W "--tasks-file --concurrency -j --merge --keep-unchanged --help" -- "${cur}") )
            ;;
        *)
            COMPREPLY=( $(compgen -W "--help" -- "${cur}") )
            ;;
    esac
}

complete -F _perturn_completions perturn
"#;

const ZSH_COMPLETION: &str = r#"#compdef perturn
# zsh completion for perturn
# Install: perturn completions zsh > "${fpath[1]}/_perturn"

_perturn() {
    local -a subcommands
    subcommands=(
        'login:Sign in to a Perturn team through your browser'
        'connect:Connect this machine to a Perturn team'
        'refresh:Rotate this machine access key'
        'token:Print a currently valid Perturn access key'
        'logout:Remove local Perturn team credentials'
        'sessions:Manage persisted SQLite sessions'
        'mcp:Manage Model Context Protocol (MCP) servers'
        'plugin:Manage user, project, and official Perturn plugins'
        'trust:Trust, inspect, or revoke project-local .perturn/ configs'
        'update:Check for, download, or apply a SHA-256-verified release update'
        'eval:Run deterministic evaluation assertions from a JSON or TOML suite'
        'config:Inspect or initialize ~/.perturn/config.toml'
        'doctor:Check local environment, configuration, and providers'
        'models:List available models for the active provider'
        'completions:Generate shell completion scripts'
        'acp:Run as an Agent Client Protocol (ACP) v1 stdio server'
        'worktree:Manage isolated git worktrees'
        'batch:Run parallel tasks across isolated git worktrees'
    )

    _arguments -C \
        '(-p --print)'{-p,--print}'[One-shot prompt to execute headlessly]:prompt:' \
        '--mode[Execution mode]:mode:(tui repl print json rpc acp)' \
        '--theme[TUI color theme]:theme:(dark light)' \
        '--turn-mode[Turn mode]:turn_mode:(agent ask plan)' \
        '--effort[Reasoning effort level]:effort:(off low medium high max)' \
        '--sandbox[OS shell command sandbox mode]:sandbox:(off read-only workspace-write workspace-offline)' \
        '--no-redact[Disable automatic secret redaction in output]' \
        '(-y --yes)'{-y,--yes}'[Auto-approve all tool calls without prompting]' \
        '(-w --worktree)'{-w,--worktree}'[Run session inside an isolated temporary git worktree]' \
        '--worktree-name[Optional label for the temporary git worktree branch]:label:' \
        '--worktree-merge[Auto-merge clean worktree changes back on exit]' \
        '--max-turns[Maximum tool-call steps per turn]:turns:' \
        '--max-budget-usd[Abort headless run if spend exceeds USD cap]:usd:' \
        '--output-schema[Path to JSON Schema file for structured output]:file:_files' \
        '--transcript-out[Path to write headless run transcript JSON]:file:_files' \
        '--resume[Resume an existing session by UUID]:uuid:' \
        '--provider[Override active provider]:provider:(perturn openai anthropic gemini openrouter ollama)' \
        '--model[Override active model identifier]:model:' \
        '--cwd[Working directory for the agent session]:directory:_directories' \
        '--tools[Comma-separated allowlist of built-in tool names]:tools:' \
        '--no-mcp[Disable MCP servers and RPC plugins for this session]' \
        '(-h --help)'{-h,--help}'[Print help]' \
        '(-V --version)'{-V,--version}'[Print version]' \
        '1:command:->cmd' \
        '*::arg:->args'

    case "$state" in
        cmd)
            _describe -t commands 'perturn subcommands' subcommands
            ;;
        args)
            case "$words[1]" in
                login)
                    _arguments \
                        '--url[Team URL]:url:' \
                        '--device[Device label]:device:' \
                        '--no-browser[Print sign-in URL without launching a browser]' \
                        '--json[Emit NDJSON progress events]'
                    ;;
                connect)
                    _arguments \
                        '--url[Team or remote router URL]:url:' \
                        '--setup-token[One-time setup token]:token:' \
                        '--key[Direct access key]:key:' \
                        '--device[Device label]:device:' \
                        '--no-browser[Print sign-in URL without launching a browser]' \
                        '--json[Emit NDJSON progress events]'
                    ;;
                refresh)
                    _arguments '--force[Force key rotation]'
                    ;;
                token)
                    _arguments '--no-refresh[Do not refresh proactively]'
                    ;;
                sessions)
                    local -a session_cmds
                    session_cmds=(
                        'list:List recent sessions'
                        'delete:Delete a session by UUID'
                        'import-legacy:Import legacy pi JSONL sessions'
                    )
                    _describe -t commands 'sessions actions' session_cmds
                    ;;
                mcp)
                    local -a mcp_cmds
                    mcp_cmds=(
                        'list:List configured MCP servers'
                        'add:Add or update an MCP server'
                        'remove:Remove an MCP server'
                        'auth:Authenticate an MCP server'
                        'tools:List discovered MCP tools'
                        'approve:Approve/re-pin an MCP tool or server'
                        'proxy:Inspect or toggle Perturn MCP Gateway proxy'
                        'trust:Trust workspace .perturn/mcp.json'
                        'test:Test connectivity to an MCP server'
                    )
                    _describe -t commands 'mcp actions' mcp_cmds
                    ;;
                plugin)
                    local -a plugin_cmds
                    plugin_cmds=(
                        'list:List installed plugins'
                        'install:Install a plugin'
                        'create:Scaffold a new starter plugin'
                        'enable:Enable a disabled plugin'
                        'disable:Disable a plugin'
                        'approve:Approve and re-pin a drifted plugin'
                        'remove:Remove an installed user plugin'
                        'secret:Store a scoped plugin secret'
                    )
                    _describe -t commands 'plugin actions' plugin_cmds
                    ;;
                trust)
                    _arguments \
                        '--revoke[Revoke trust for current workspace]' \
                        '--status[Show trust status without changing anything]'
                    ;;
                update)
                    _arguments \
                        '--check[Check for updates without downloading]' \
                        '--apply[Apply verified update in place]' \
                        '--repo[Override GitHub repository slug]:repo:'
                    ;;
                eval)
                    _arguments \
                        '--transcript[Path to transcript JSON array]:file:_files' \
                        '1:spec:_files'
                    ;;
                config)
                    local -a config_cmds
                    config_cmds=(
                        'path:Print resolved config paths'
                        'init:Write a starter ~/.perturn/config.toml'
                        'show:Print effective merged configuration'
                    )
                    _describe -t commands 'config actions' config_cmds
                    ;;
                models)
                    _arguments \
                        '(-f --filter)'{-f,--filter}'[Filter models by substring]:filter:' \
                        '--json[Emit machine-readable JSON]'
                    ;;
                completions)
                    _values 'shell' bash zsh fish powershell
                    ;;
                worktree)
                    local -a worktree_cmds
                    worktree_cmds=(
                        'list:List active git worktrees'
                        'create:Create a new isolated git worktree'
                        'diff:Print full unified diff of a worktree'
                        'merge:Safely merge worktree changes into primary checkout'
                        'remove:Remove an isolated worktree and delete its branch'
                        'prune:Prune finished Perturn worktrees'
                    )
                    _describe -t commands 'worktree actions' worktree_cmds
                    ;;
                batch)
                    _arguments \
                        '--tasks-file[Path to JSON or TOML tasks file]:file:_files' \
                        '(-j --concurrency)'{-j,--concurrency}'[Maximum parallel worktree agents]:count:' \
                        '--merge[Auto-merge clean worktree changes back into primary checkout]' \
                        '--keep-unchanged[Preserve worktrees even when no changes were made]'
                    ;;
            esac
            ;;
    esac
}

compdef _perturn perturn
"#;

const FISH_COMPLETION: &str = r#"# fish completion for perturn
# Install: perturn completions fish > ~/.config/fish/completions/perturn.fish

set -l __perturn_subcommands login connect refresh token logout sessions mcp plugin trust update eval config doctor models completions acp worktree batch

complete -c perturn -f

# Top-level flags
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -s p -l print -r -d 'One-shot prompt to execute headlessly'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l mode -x -a 'tui repl print json rpc acp' -d 'Execution mode'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l theme -x -a 'dark light' -d 'TUI color theme'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l turn-mode -x -a 'agent ask plan' -d 'Turn mode'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l effort -x -a 'off low medium high max' -d 'Reasoning effort level'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l sandbox -x -a 'off read-only workspace-write workspace-offline' -d 'OS shell command sandbox mode'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l no-redact -d 'Disable automatic secret redaction'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -s y -l yes -d 'Auto-approve all tool calls without prompting'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -s w -l worktree -d 'Run inside an isolated temporary git worktree'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l worktree-name -r -d 'Optional label for the temporary git worktree branch'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l worktree-merge -d 'Auto-merge clean worktree changes back on exit'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l max-turns -r -d 'Maximum tool-call steps per turn'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l max-budget-usd -r -d 'Abort headless run if USD spend exceeds cap'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l output-schema -r -F -d 'Path to JSON Schema file for structured output'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l transcript-out -r -F -d 'Path to write headless run transcript JSON'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l resume -r -d 'Resume an existing session by UUID'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l provider -x -a 'perturn openai anthropic gemini openrouter ollama' -d 'Override active provider'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l model -r -d 'Override active model identifier'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l cwd -r -a '(__fish_complete_directories)' -d 'Working directory for the agent session'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l tools -r -d 'Comma-separated allowlist of built-in tool names'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -l no-mcp -d 'Disable MCP servers and RPC plugins for this session'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -s h -l help -d 'Print help'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -s V -l version -d 'Print version'

# Subcommands
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a login -d 'Sign in to a Perturn team through your browser'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a connect -d 'Connect this machine to a Perturn team'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a refresh -d 'Rotate this machine access key'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a token -d 'Print a currently valid Perturn access key'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a logout -d 'Remove local Perturn team credentials'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a sessions -d 'Manage persisted SQLite sessions'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a mcp -d 'Manage Model Context Protocol (MCP) servers'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a plugin -d 'Manage user, project, and official Perturn plugins'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a trust -d 'Trust, inspect, or revoke project-local .perturn/ configs'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a update -d 'Check for, download, or apply a release update'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a eval -d 'Run deterministic evaluation assertions'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a config -d 'Inspect or initialize ~/.perturn/config.toml'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a doctor -d 'Check local environment, configuration, and providers'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a models -d 'List available models for the active provider'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a completions -d 'Generate shell completion scripts'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a acp -d 'Run as an Agent Client Protocol (ACP) v1 stdio server'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a worktree -d 'Manage isolated git worktrees'
complete -c perturn -n "not __fish_seen_subcommand_from $__perturn_subcommands" -a batch -d 'Run parallel tasks across isolated git worktrees'

# Subcommand options and actions
complete -c perturn -n '__fish_seen_subcommand_from login' -l url -r -d 'Team URL'
complete -c perturn -n '__fish_seen_subcommand_from login' -l device -r -d 'Device label'
complete -c perturn -n '__fish_seen_subcommand_from login' -l no-browser -d 'Print sign-in URL without launching a browser'
complete -c perturn -n '__fish_seen_subcommand_from login' -l json -d 'Emit NDJSON progress events'

complete -c perturn -n '__fish_seen_subcommand_from connect' -l url -r -d 'Team or remote router URL'
complete -c perturn -n '__fish_seen_subcommand_from connect' -l setup-token -r -d 'One-time setup token'
complete -c perturn -n '__fish_seen_subcommand_from connect' -l key -r -d 'Direct access key'
complete -c perturn -n '__fish_seen_subcommand_from connect' -l device -r -d 'Device label'
complete -c perturn -n '__fish_seen_subcommand_from connect' -l no-browser -d 'Print sign-in URL without launching a browser'
complete -c perturn -n '__fish_seen_subcommand_from connect' -l json -d 'Emit NDJSON progress events'

complete -c perturn -n '__fish_seen_subcommand_from refresh' -l force -d 'Force key rotation'
complete -c perturn -n '__fish_seen_subcommand_from token' -l no-refresh -d 'Do not refresh proactively'

complete -c perturn -n '__fish_seen_subcommand_from sessions' -a 'list delete import-legacy'
complete -c perturn -n '__fish_seen_subcommand_from mcp' -a 'list add remove auth tools approve proxy trust test'
complete -c perturn -n '__fish_seen_subcommand_from plugin' -a 'list install create enable disable approve remove secret'

complete -c perturn -n '__fish_seen_subcommand_from trust' -l revoke -d 'Revoke trust for current workspace'
complete -c perturn -n '__fish_seen_subcommand_from trust' -l status -d 'Show trust status'

complete -c perturn -n '__fish_seen_subcommand_from update' -l check -d 'Check for updates without downloading'
complete -c perturn -n '__fish_seen_subcommand_from update' -l apply -d 'Apply verified update in place'
complete -c perturn -n '__fish_seen_subcommand_from update' -l repo -r -d 'Override GitHub repository slug'

complete -c perturn -n '__fish_seen_subcommand_from eval' -l transcript -r -F -d 'Path to transcript JSON array'
complete -c perturn -n '__fish_seen_subcommand_from config' -a 'path init show'

complete -c perturn -n '__fish_seen_subcommand_from models' -s f -l filter -r -d 'Filter models by substring'
complete -c perturn -n '__fish_seen_subcommand_from models' -l json -d 'Emit machine-readable JSON'

complete -c perturn -n '__fish_seen_subcommand_from completions' -a 'bash zsh fish powershell'
complete -c perturn -n '__fish_seen_subcommand_from worktree' -a 'list create diff merge remove prune'

complete -c perturn -n '__fish_seen_subcommand_from batch' -l tasks-file -r -F -d 'Path to JSON or TOML tasks file'
complete -c perturn -n '__fish_seen_subcommand_from batch' -s j -l concurrency -r -d 'Maximum parallel worktree agents'
complete -c perturn -n '__fish_seen_subcommand_from batch' -l merge -d 'Auto-merge clean worktree changes back into primary checkout'
complete -c perturn -n '__fish_seen_subcommand_from batch' -l keep-unchanged -d 'Preserve worktrees even when no changes were made'
"#;

const POWERSHELL_COMPLETION: &str = r#"# PowerShell completion for perturn
# Install: perturn completions powershell | Out-String | Invoke-Expression

Register-ArgumentCompleter -Native -CommandName perturn -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)

    $subcommands = @(
        @{ Name = 'login';       Tip = 'Sign in to a Perturn team through your browser' }
        @{ Name = 'connect';     Tip = 'Connect this machine to a Perturn team' }
        @{ Name = 'refresh';     Tip = 'Rotate this machine access key' }
        @{ Name = 'token';       Tip = 'Print a currently valid Perturn access key' }
        @{ Name = 'logout';      Tip = 'Remove local Perturn team credentials' }
        @{ Name = 'sessions';    Tip = 'Manage persisted SQLite sessions' }
        @{ Name = 'mcp';         Tip = 'Manage Model Context Protocol (MCP) servers' }
        @{ Name = 'plugin';      Tip = 'Manage user, project, and official Perturn plugins' }
        @{ Name = 'trust';       Tip = 'Trust, inspect, or revoke project-local .perturn/ configs' }
        @{ Name = 'update';      Tip = 'Check for, download, or apply a release update' }
        @{ Name = 'eval';        Tip = 'Run deterministic evaluation assertions' }
        @{ Name = 'config';      Tip = 'Inspect or initialize ~/.perturn/config.toml' }
        @{ Name = 'doctor';      Tip = 'Check local environment, configuration, and providers' }
        @{ Name = 'models';      Tip = 'List available models for the active provider' }
        @{ Name = 'completions'; Tip = 'Generate shell completion scripts' }
        @{ Name = 'acp';         Tip = 'Run as an Agent Client Protocol (ACP) v1 stdio server' }
        @{ Name = 'worktree';    Tip = 'Manage isolated git worktrees' }
        @{ Name = 'batch';       Tip = 'Run parallel tasks across isolated git worktrees' }
    )

    $topFlags = @(
        @{ Name = '--print';          Tip = 'One-shot prompt to execute headlessly' }
        @{ Name = '-p';               Tip = 'One-shot prompt to execute headlessly' }
        @{ Name = '--mode';           Tip = 'Execution mode (tui, repl, print, json, rpc, acp)' }
        @{ Name = '--theme';          Tip = 'TUI color theme (dark, light)' }
        @{ Name = '--turn-mode';      Tip = 'Turn mode (agent, ask, plan)' }
        @{ Name = '--effort';         Tip = 'Reasoning effort level (off, low, medium, high, max)' }
        @{ Name = '--sandbox';        Tip = 'OS shell command sandbox mode (off, read-only, workspace-write, workspace-offline)' }
        @{ Name = '--no-redact';      Tip = 'Disable automatic secret redaction' }
        @{ Name = '--yes';            Tip = 'Auto-approve all tool calls without prompting' }
        @{ Name = '-y';               Tip = 'Auto-approve all tool calls without prompting' }
        @{ Name = '--worktree';       Tip = 'Run session inside an isolated temporary git worktree' }
        @{ Name = '-w';               Tip = 'Run session inside an isolated temporary git worktree' }
        @{ Name = '--worktree-name';  Tip = 'Optional label for the temporary git worktree branch' }
        @{ Name = '--worktree-merge'; Tip = 'Auto-merge clean worktree changes back on exit' }
        @{ Name = '--max-turns';      Tip = 'Maximum tool-call steps per turn' }
        @{ Name = '--max-budget-usd'; Tip = 'Abort headless run if USD spend exceeds cap' }
        @{ Name = '--output-schema';  Tip = 'Path to JSON Schema file for structured output' }
        @{ Name = '--transcript-out'; Tip = 'Path to write headless run transcript JSON' }
        @{ Name = '--resume';         Tip = 'Resume an existing session by UUID' }
        @{ Name = '--provider';       Tip = 'Override active provider' }
        @{ Name = '--model';          Tip = 'Override active model identifier' }
        @{ Name = '--cwd';            Tip = 'Working directory for the agent session' }
        @{ Name = '--tools';          Tip = 'Comma-separated allowlist of built-in tool names' }
        @{ Name = '--no-mcp';         Tip = 'Disable MCP servers and RPC plugins for this session' }
        @{ Name = '--help';           Tip = 'Print help' }
        @{ Name = '--version';        Tip = 'Print version' }
    )

    $elements = @($commandAst.CommandElements | ForEach-Object { $_.Extent.Text })
    $prev = if ($elements.Count -ge 2) {
        if ($wordToComplete) { $elements[$elements.Count - 2] } else { $elements[$elements.Count - 1] }
    } else {
        ''
    }

    $valueChoices = @{
        '--mode'      = @('tui', 'repl', 'print', 'json', 'rpc', 'acp')
        '--theme'     = @('dark', 'light')
        '--turn-mode' = @('agent', 'ask', 'plan')
        '--effort'    = @('off', 'low', 'medium', 'high', 'max')
        '--sandbox'   = @('off', 'read-only', 'workspace-write', 'workspace-offline')
        '--provider'  = @('perturn', 'openai', 'anthropic', 'gemini', 'openrouter', 'ollama')
    }

    if ($valueChoices.ContainsKey($prev)) {
        return $valueChoices[$prev] |
            Where-Object { $_ -like "$wordToComplete*" } |
            ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
    }

    $subcmdNames = $subcommands | ForEach-Object { $_.Name }
    $activeSubcmd = $null
    for ($i = 1; $i -lt $elements.Count; $i++) {
        if ($subcmdNames -contains $elements[$i]) {
            $activeSubcmd = $elements[$i]
            break
        }
    }

    $subcmdOptions = @{
        'login'       = @('--url', '--device', '--no-browser', '--json', '--help')
        'connect'     = @('--url', '--setup-token', '--key', '--device', '--no-browser', '--json', '--help')
        'refresh'     = @('--force', '--help')
        'token'       = @('--no-refresh', '--help')
        'logout'      = @('--help')
        'sessions'    = @('list', 'delete', 'import-legacy', '--help')
        'mcp'         = @('list', 'add', 'remove', 'auth', 'tools', 'approve', 'proxy', 'trust', 'test', '--help')
        'plugin'      = @('list', 'install', 'create', 'enable', 'disable', 'approve', 'remove', 'secret', '--help')
        'trust'       = @('--revoke', '--status', '--help')
        'update'      = @('--check', '--apply', '--repo', '--help')
        'eval'        = @('--transcript', '--help')
        'config'      = @('path', 'init', 'show', '--help')
        'doctor'      = @('--help')
        'models'      = @('-f', '--filter', '--json', '--help')
        'completions' = @('bash', 'zsh', 'fish', 'powershell', '--help')
        'acp'         = @('--help')
        'worktree'    = @('list', 'create', 'diff', 'merge', 'remove', 'prune', '--help')
        'batch'       = @('--tasks-file', '--concurrency', '-j', '--merge', '--keep-unchanged', '--help')
    }

    if ($activeSubcmd -and $subcmdOptions.ContainsKey($activeSubcmd)) {
        return $subcmdOptions[$activeSubcmd] |
            Where-Object { $_ -like "$wordToComplete*" } |
            ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
    }

    $candidates = if ($wordToComplete -like '-*') { $topFlags } else { $subcommands + $topFlags }
    $candidates |
        Where-Object { $_.Name -like "$wordToComplete*" } |
        ForEach-Object {
            [System.Management.Automation.CompletionResult]::new($_.Name, $_.Name, 'ParameterValue', $_.Tip)
        }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    const EXPECTED_SUBCOMMANDS: &[&str] = &[
        "login",
        "connect",
        "refresh",
        "token",
        "logout",
        "sessions",
        "mcp",
        "plugin",
        "trust",
        "update",
        "eval",
        "config",
        "doctor",
        "models",
        "completions",
        "acp",
        "worktree",
        "batch",
    ];

    const EXPECTED_TOP_FLAGS: &[&str] = &[
        "--print",
        "--mode",
        "--theme",
        "--turn-mode",
        "--effort",
        "--sandbox",
        "--no-redact",
        "--yes",
        "--worktree",
        "--worktree-name",
        "--worktree-merge",
        "--max-turns",
        "--max-budget-usd",
        "--output-schema",
        "--transcript-out",
        "--resume",
        "--provider",
        "--model",
        "--cwd",
        "--tools",
        "--no-mcp",
    ];

    #[test]
    fn display_and_value_enum_cover_all_shells() {
        let cases = [
            (CompletionShell::Bash, "bash"),
            (CompletionShell::Zsh, "zsh"),
            (CompletionShell::Fish, "fish"),
            (CompletionShell::Powershell, "powershell"),
        ];

        for (shell, expected) in cases {
            assert_eq!(shell.to_string(), expected);
            assert_eq!(
                CompletionShell::from_str(expected, true).expect("valid shell"),
                shell
            );
        }
        assert!(CompletionShell::from_str("tcsh", true).is_err());
    }

    #[test]
    fn all_shells_include_expected_subcommands_and_flags() {
        let shells = [
            (
                CompletionShell::Bash,
                "complete -F _perturn_completions perturn",
            ),
            (CompletionShell::Zsh, "#compdef perturn"),
            (CompletionShell::Fish, "complete -c perturn"),
            (
                CompletionShell::Powershell,
                "Register-ArgumentCompleter -Native -CommandName perturn",
            ),
        ];

        for (shell, signature) in shells {
            let script = generate_completion_script(shell);
            assert!(
                !script.trim().is_empty(),
                "{shell} completion script must not be empty"
            );
            assert!(
                script.contains(signature),
                "{shell} completion script missing signature `{signature}`"
            );

            for subcmd in EXPECTED_SUBCOMMANDS {
                assert!(
                    script.contains(subcmd),
                    "{shell} completion script missing subcommand `{subcmd}`"
                );
            }

            for flag in EXPECTED_TOP_FLAGS {
                let needle = if shell == CompletionShell::Fish {
                    format!("-l {}", flag.trim_start_matches("--"))
                } else {
                    (*flag).to_string()
                };
                assert!(
                    script.contains(&needle),
                    "{shell} completion script missing flag `{flag}` (expected `{needle}`)"
                );
            }
        }

        let ps = generate_completion_script(CompletionShell::Powershell);
        assert!(ps.contains("'--mode'      = @('tui', 'repl', 'print', 'json', 'rpc', 'acp')"));
        assert!(ps.contains("'acp'         = @('--help')"));

        let zsh = generate_completion_script(CompletionShell::Zsh);
        for item in [
            "worktree)",
            "list:",
            "create:",
            "diff:",
            "merge:",
            "remove:",
            "prune:",
            "batch)",
            "--tasks-file",
            "--concurrency",
            "--merge",
            "--keep-unchanged",
        ] {
            assert!(zsh.contains(item), "zsh completion missing `{item}`");
        }

        let fish = generate_completion_script(CompletionShell::Fish);
        for item in [
            "__fish_seen_subcommand_from worktree",
            "list create diff merge remove prune",
            "__fish_seen_subcommand_from batch",
            "-l tasks-file",
            "-l concurrency",
            "-l merge",
            "-l keep-unchanged",
        ] {
            assert!(fish.contains(item), "fish completion missing `{item}`");
        }
    }
}
