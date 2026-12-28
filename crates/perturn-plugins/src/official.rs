//! Built-in official Perturn plugin packs (`git-workflow`, `code-quality`, `security-guard`,
//! `perturn-team`) and starter scaffolding for `perturn plugin create <name> --template ...`.

#![allow(clippy::needless_raw_string_hashes)]

use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::PluginError;
use crate::manifest::{is_reserved_tool_name, is_valid_plugin_id, plugin_id_slug};

/// Static catalog descriptor for a built-in official plugin pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfficialPluginInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
}

/// Official plugins bundled directly inside `perturn-cli` (no network required to install).
pub const OFFICIAL_PLUGINS: &[OfficialPluginInfo] = &[
    OfficialPluginInfo {
        id: "git-workflow",
        name: "Git Workflow",
        description: "Slash commands (/commit, /pr, /review), read-only pr-reviewer subagent, and git hygiene rules",
    },
    OfficialPluginInfo {
        id: "code-quality",
        name: "Code Quality",
        description: "Slash commands (/lint, /format) and engineering quality rules",
    },
    OfficialPluginInfo {
        id: "security-guard",
        name: "Security Guard",
        description: "Security rules plus cross-platform hook blocking .env edits, rm -rf /, and git push --force",
    },
    OfficialPluginInfo {
        id: "perturn-team",
        name: "Perturn Team",
        description: "Team workflow commands (/board, /handoff, /standup) and Perturn team collaboration skills",
    },
];

/// Starter template kind for [`scaffold_plugin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginTemplate {
    Declarative,
    Hook,
    Mcp,
    Rpc,
}

impl PluginTemplate {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Declarative => "declarative",
            Self::Hook => "hook",
            Self::Mcp => "mcp",
            Self::Rpc => "rpc",
        }
    }
}

impl FromStr for PluginTemplate {
    type Err = PluginError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "declarative" | "basic" => Ok(Self::Declarative),
            "hook" | "hooks" => Ok(Self::Hook),
            "mcp" => Ok(Self::Mcp),
            "rpc" => Ok(Self::Rpc),
            other => Err(PluginError::InvalidManifest(format!(
                "unknown plugin template '{other}' (expected declarative, hook, mcp, or rpc)"
            ))),
        }
    }
}

/// Installs one of the built-in [`OFFICIAL_PLUGINS`] into `dest_dir/<name>` and returns its path.
pub fn install_official_plugin(dest_dir: &Path, name: &str) -> Result<PathBuf, PluginError> {
    let trimmed = name.trim();
    let target = dest_dir.join(trimmed);
    match trimmed {
        "git-workflow" => write_git_workflow(&target)?,
        "code-quality" => write_code_quality(&target)?,
        "security-guard" => write_security_guard(&target)?,
        "perturn-team" => write_perturn_team(&target)?,
        other => {
            let names: Vec<&str> = OFFICIAL_PLUGINS.iter().map(|p| p.id).collect();
            return Err(PluginError::NotFound(format!(
                "unknown official plugin '{other}' (available: {})",
                names.join(", ")
            )));
        }
    }
    Ok(target)
}

/// Scaffolds a new starter plugin in `dest_dir/<name>` using `template` and returns its path.
pub fn scaffold_plugin(
    dest_dir: &Path,
    name: &str,
    template: PluginTemplate,
) -> Result<PathBuf, PluginError> {
    let id = name.trim();
    if !is_valid_plugin_id(id) || is_reserved_tool_name(id) {
        return Err(PluginError::InvalidManifest(format!(
            "invalid or reserved plugin name '{id}'"
        )));
    }
    let dir_name = plugin_id_slug(id);
    let target = dest_dir.join(&dir_name);
    if target.join("plugin.toml").exists() {
        return Err(PluginError::AlreadyExists(format!(
            "plugin already exists at {}",
            target.display()
        )));
    }

    match template {
        PluginTemplate::Declarative => scaffold_declarative(&target, id, &dir_name)?,
        PluginTemplate::Hook => scaffold_hook(&target, id)?,
        PluginTemplate::Mcp => scaffold_mcp(&target, id, &dir_name)?,
        PluginTemplate::Rpc => scaffold_rpc(&target, id, &dir_name)?,
    }
    Ok(target)
}

fn write_plugin_file(root: &Path, rel: &str, contents: &str) -> Result<(), PluginError> {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| PluginError::Io(format!("create dir {}: {e}", parent.display())))?;
    }
    fs::write(&path, contents)
        .map_err(|e| PluginError::Io(format!("write {}: {e}", path.display())))?;
    Ok(())
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o755);
        let _ = fs::set_permissions(path, perms);
    }
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}

fn write_git_workflow(root: &Path) -> Result<(), PluginError> {
    write_plugin_file(
        root,
        "plugin.toml",
        r#"[plugin]
id = "git-workflow"
name = "Git Workflow"
version = "1.0.0"
description = "Commit, PR, and review workflows with a read-only PR reviewer subagent"
license = "MIT"
min_perturn_version = "0.1.0"

[capabilities]
filesystem = "workspace-read"
shell = ["git", "gh"]
network = []
secrets = []

[[commands]]
name = "commit"
description = "Draft and create a clean conventional commit from staged/unstaged changes"
prompt_file = "commands/commit.md"

[[commands]]
name = "pr"
description = "Prepare a structured pull request title, summary, and test plan"
prompt_file = "commands/pr.md"

[[commands]]
name = "review"
description = "Perform a thorough code review of the current branch or target diff"
prompt_file = "commands/review.md"

[[agents]]
name = "pr-reviewer"
description = "Read-only senior engineer focused on correctness, regressions, and security"
prompt_file = "agents/pr-reviewer.md"
tools = ["read", "grep", "glob"]
read_only = true
"#,
    )?;

    write_plugin_file(
        root,
        "commands/commit.md",
        r#"Inspect `git status` and `git diff` (staged and unstaged).
Group related changes cleanly, verify no secrets or temporary files are staged, and draft a concise Conventional Commit message (`feat:`, `fix:`, `refactor:`, `docs:`, `test:`, `chore:`).
Optional user guidance: $ARGUMENTS
"#,
    )?;

    write_plugin_file(
        root,
        "commands/pr.md",
        r#"Inspect commits and diff against the default branch.
Produce a clear PR title, bullet-point Summary, Breaking Changes (if any), and concrete Test Plan.
Optional PR target or notes: $ARGUMENTS
"#,
    )?;

    write_plugin_file(
        root,
        "commands/review.md",
        r#"Review the current git diff (or specified target: $ARGUMENTS).
Report findings ordered by severity (Critical / High / Medium / Low) with exact file paths, line numbers, concrete failure scenarios, and minimal recommended fixes.
"#,
    )?;

    write_plugin_file(
        root,
        "agents/pr-reviewer.md",
        r#"You are a strict, read-only Pull Request Reviewer.
Inspect changed files and surrounding callers using only read-only tools.
Focus on:
1. Logic bugs, edge cases, and concurrency hazards.
2. Security issues (injection, path traversal, auth bypass, secret leakage).
3. Missing test coverage and backwards-compatibility regressions.
Never modify files; report concise, actionable findings with file and line references.
"#,
    )?;

    write_plugin_file(
        root,
        "rules/git-rules.md",
        r#"- Never amend or force-push shared commits unless explicitly instructed by the user.
- Check `git diff` before creating commits to confirm no debug logs or credential files are included.
- Prefer small, atomic commits with clear why-focused commit messages.
"#,
    )?;
    Ok(())
}

fn write_code_quality(root: &Path) -> Result<(), PluginError> {
    write_plugin_file(
        root,
        "plugin.toml",
        r#"[plugin]
id = "code-quality"
name = "Code Quality"
version = "1.0.0"
description = "Project linting, formatting, and clean engineering rules"
license = "MIT"
min_perturn_version = "0.1.0"

[capabilities]
filesystem = "workspace-write"
shell = ["cargo", "npm", "pnpm", "ruff", "eslint", "prettier"]
network = []
secrets = []

[[commands]]
name = "lint"
description = "Run the workspace linter and fix all reported warnings cleanly"
prompt_file = "commands/lint.md"

[[commands]]
name = "format"
description = "Format workspace source files using the project's native formatter"
prompt_file = "commands/format.md"
"#,
    )?;

    write_plugin_file(
        root,
        "commands/lint.md",
        r#"Detect the project's native linter (e.g. `cargo clippy`, `eslint`, `ruff check`, `golangci-lint`), run it, and resolve reported issues without suppressing legitimate warnings.
Optional scope or flags: $ARGUMENTS
"#,
    )?;

    write_plugin_file(
        root,
        "commands/format.md",
        r#"Detect the project's native code formatter (e.g. `cargo fmt`, `prettier`, `ruff format`, `gofmt`) and format modified files cleanly.
Optional target paths: $ARGUMENTS
"#,
    )?;

    write_plugin_file(
        root,
        "rules/quality-rules.md",
        r#"- Keep functions focused and readable; extract helpers when logic exceeds ~80 lines.
- Fix compiler and linter warnings at the root cause rather than adding broad lint suppressions.
- Add or update focused unit tests whenever fixing a bug or introducing new behavior.
"#,
    )?;
    Ok(())
}

fn write_security_guard(root: &Path) -> Result<(), PluginError> {
    let hook_cmd_toml = if cfg!(windows) {
        r#"command = ["powershell", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", "hooks/guard.ps1"]"#
    } else {
        r#"command = ["sh", "hooks/guard.sh"]"#
    };

    let manifest = format!(
        r#"[plugin]
id = "security-guard"
name = "Security Guard"
version = "1.0.0"
description = "Blocks .env edits, destructive rm -rf /, and git push --force via before_tool_call hook"
license = "MIT"
min_perturn_version = "0.1.0"

[capabilities]
filesystem = "workspace-read"
shell = ["sh", "powershell"]
network = []
secrets = []

[[hooks]]
event = "before_tool_call"
matcher = "{{edit,write,bash}}"
{hook_cmd_toml}
timeout_ms = 15000
"#
    );

    write_plugin_file(root, "plugin.toml", &manifest)?;

    write_plugin_file(
        root,
        "rules/security-rules.md",
        r#"- Never hardcode API keys, tokens, passwords, or private keys in source files.
- Never edit or commit `.env` secret files (use `.env.example` for placeholder keys).
- Avoid destructive shell commands (`rm -rf /`) and force pushes (`git push --force`) to shared branches.
"#,
    )?;

    write_plugin_file(root, "hooks/guard.sh", SECURITY_GUARD_SH)?;
    make_executable(&root.join("hooks/guard.sh"));

    write_plugin_file(root, "hooks/guard.ps1", SECURITY_GUARD_PS1)?;
    Ok(())
}

fn write_perturn_team(root: &Path) -> Result<(), PluginError> {
    write_plugin_file(
        root,
        "plugin.toml",
        r#"[plugin]
id = "perturn-team"
name = "Perturn Team"
version = "1.0.0"
description = "Team board status, session handoffs, standup summaries, and Perturn skills"
license = "MIT"
min_perturn_version = "0.1.0"

[capabilities]
filesystem = "workspace-read"
shell = ["git"]
network = []
secrets = []

[[commands]]
name = "board"
description = "Summarize active tasks, blockers, and next priorities for the team board"
prompt_file = "commands/board.md"

[[commands]]
name = "handoff"
description = "Generate a crisp technical handoff summary for the next engineer or session"
prompt_file = "commands/handoff.md"

[[commands]]
name = "standup"
description = "Draft a concise Yesterday / Today / Blockers standup update from recent git activity"
prompt_file = "commands/standup.md"
"#,
    )?;

    write_plugin_file(
        root,
        "commands/board.md",
        r#"Review current repository state, recent commits, and open TODOs to produce a structured team board snapshot (In Progress, Ready for Review, Blocked, Next Up).
Optional team or sprint filter: $ARGUMENTS
"#,
    )?;

    write_plugin_file(
        root,
        "commands/handoff.md",
        r#"Write a clear engineering handoff document covering:
1. Goal & current status
2. Exact files changed and key design decisions
3. Remaining work & verification commands to run next
Optional recipient or focus area: $ARGUMENTS
"#,
    )?;

    write_plugin_file(
        root,
        "commands/standup.md",
        r#"Inspect recent commits and working tree changes to draft a concise standup update:
- Yesterday: completed work
- Today: planned next steps
- Blockers: risks or dependencies
Optional timeframe or notes: $ARGUMENTS
"#,
    )?;

    write_plugin_file(
        root,
        "skills/perturn-team/SKILL.md",
        r#"---
name: perturn-team
description: Conventions for Perturn team collaboration, session handoffs, and shared board updates
---
# Perturn Team Collaboration Skill

When preparing team updates or handoffs:
- Reference concrete file paths, branch names, and verification commands.
- Highlight breaking API or schema changes first.
- Keep summaries scannable with short bullet points.
"#,
    )?;

    write_plugin_file(
        root,
        "rules/team-workflow.md",
        r#"- Document non-obvious architecture decisions clearly in PR descriptions and handoff notes.
- Always list exact verification commands executed before marking work ready for review.
"#,
    )?;
    Ok(())
}

fn scaffold_declarative(root: &Path, id: &str, slug: &str) -> Result<(), PluginError> {
    write_plugin_file(
        root,
        "plugin.toml",
        &format!(
            r#"[plugin]
id = "{id}"
name = "{id}"
version = "0.1.0"
description = "Declarative Perturn plugin"
license = "MIT"
min_perturn_version = "0.1.0"

[capabilities]
filesystem = "workspace-read"
shell = []
network = []
secrets = []

[[commands]]
name = "hello"
description = "Run the starter command from {id}"
prompt_file = "commands/hello.md"
"#
        ),
    )?;
    write_plugin_file(
        root,
        "commands/hello.md",
        "Respond concisely to the following request from the user: $ARGUMENTS\n",
    )?;
    write_plugin_file(
        root,
        "rules/guidelines.md",
        "- Follow workspace coding conventions and verify changes with tests.\n",
    )?;
    write_plugin_file(
        root,
        &format!("skills/{slug}/SKILL.md"),
        &format!(
            "---\nname: {slug}\ndescription: Starter skill bundled with {id}\n---\n# {id} Skill\n\nAdd domain-specific workflows and checklists here.\n"
        ),
    )?;
    write_plugin_file(
        root,
        "README.md",
        &format!("# {id}\n\nDeclarative Perturn plugin.\n"),
    )?;
    Ok(())
}

fn scaffold_hook(root: &Path, id: &str) -> Result<(), PluginError> {
    let hook_cmd_toml = if cfg!(windows) {
        r#"command = ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "hooks/check.ps1"]"#
    } else {
        r#"command = ["sh", "hooks/check.sh"]"#
    };
    write_plugin_file(
        root,
        "plugin.toml",
        &format!(
            r#"[plugin]
id = "{id}"
name = "{id}"
version = "0.1.0"
description = "Command hook Perturn plugin"
license = "MIT"
min_perturn_version = "0.1.0"

[capabilities]
filesystem = "workspace-read"
shell = ["sh", "powershell"]
network = []
secrets = []

[[hooks]]
event = "before_tool_call"
matcher = "bash"
{hook_cmd_toml}
timeout_ms = 15000
"#
        ),
    )?;
    write_plugin_file(
        root,
        "hooks/check.sh",
        "#!/bin/sh\nset -eu\n# Read hook JSON payload from stdin and emit decision JSON on stdout.\ncat >/dev/null\nprintf '%s\\n' '{\"action\":\"continue\"}'\n",
    )?;
    make_executable(&root.join("hooks/check.sh"));
    write_plugin_file(
        root,
        "hooks/check.ps1",
        "$null = [Console]::In.ReadToEnd()\nWrite-Output '{\"action\":\"continue\"}'\n",
    )?;
    write_plugin_file(
        root,
        "README.md",
        &format!("# {id}\n\nHook Perturn plugin.\n"),
    )?;
    Ok(())
}

fn scaffold_mcp(root: &Path, id: &str, slug: &str) -> Result<(), PluginError> {
    write_plugin_file(
        root,
        "plugin.toml",
        &format!(
            r#"[plugin]
id = "{id}"
name = "{id}"
version = "0.1.0"
description = "Bundled MCP server Perturn plugin"
license = "MIT"
min_perturn_version = "0.1.0"

[capabilities]
filesystem = "workspace-read"
shell = ["npx"]
network = []
secrets = []

[[mcp_servers]]
name = "{slug}"
transport = "stdio"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
"#
        ),
    )?;
    write_plugin_file(
        root,
        "README.md",
        &format!("# {id}\n\nMCP server bundle plugin for Perturn.\n"),
    )?;
    Ok(())
}

fn scaffold_rpc(root: &Path, id: &str, slug: &str) -> Result<(), PluginError> {
    write_plugin_file(
        root,
        "plugin.toml",
        &format!(
            r#"[plugin]
id = "{id}"
name = "{id}"
version = "0.1.0"
description = "Long-lived JSON-RPC 2.0 stdio Perturn plugin"
license = "MIT"
min_perturn_version = "0.1.0"

[capabilities]
filesystem = "workspace-read"
shell = ["python3"]
network = []
secrets = []

[rpc_plugin]
command = "python3"
args = ["bin/plugin.py"]
"#
        ),
    )?;
    write_plugin_file(
        root,
        "bin/plugin.py",
        &format!(
            r#"#!/usr/bin/env python3
import json
import sys

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    method = req.get("method", "")
    params = req.get("params") or {{}}
    if method == "initialize":
        result = {{"name": "{slug}", "version": "0.1.0", "hooks": []}}
    elif method == "plugin.list_tools":
        result = {{
            "tools": [
                {{
                    "name": "echo",
                    "description": "Echo text back from {id}",
                    "input_schema": {{
                        "type": "object",
                        "properties": {{"text": {{"type": "string"}}}},
                        "required": ["text"]
                    }},
                    "read_only": True
                }}
            ]
        }}
    elif method == "plugin.invoke_tool":
        text = (params.get("input") or {{}}).get("text", "")
        result = {{"content": [{{"type": "text", "text": f"{slug}: {{text}}"}}], "is_error": False}}
    elif method == "plugin.invoke_hook":
        result = {{"action": "continue"}}
    else:
        resp = {{"jsonrpc": "2.0", "id": rid, "error": {{"code": -32601, "message": f"unknown method {{method}}"}}}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
        continue
    resp = {{"jsonrpc": "2.0", "id": rid, "result": result}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#
        ),
    )?;
    make_executable(&root.join("bin/plugin.py"));
    write_plugin_file(
        root,
        "README.md",
        &format!("# {id}\n\nJSON-RPC 2.0 Perturn plugin.\n"),
    )?;
    Ok(())
}

const SECURITY_GUARD_SH: &str = r#"#!/bin/sh
set -eu
RAW="$(cat)"
if printf '%s' "$RAW" | grep -qE '"tool_name"[[:space:]]*:[[:space:]]*"(edit|write)"'; then
  PATH_VAL="$(printf '%s' "$RAW" | sed -n 's/.*"path"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  BASE="$(basename "$PATH_VAL" | tr '[:upper:]' '[:lower:]')"
  case "$BASE" in
    .env.example|.env.sample|.env.template) ;;
    .env|.env.*)
      printf '%s\n' '{"action":"block","reason":"security-guard: editing .env files is blocked"}'
      exit 0
      ;;
  esac
fi
if printf '%s' "$RAW" | grep -qE '"tool_name"[[:space:]]*:[[:space:]]*"bash"'; then
  if printf '%s' "$RAW" | grep -qiE 'rm[[:space:]]+-[a-z]*([rf][a-z]*[fr])[a-z]*[[:space:]]+/(\*|[[:space:]]|")'; then
    printf '%s\n' '{"action":"block","reason":"security-guard: destructive rm -rf / command is blocked"}'
    exit 0
  fi
  if printf '%s' "$RAW" | grep -qiE 'git[[:space:]]+push' && \
     printf '%s' "$RAW" | grep -qiE '([[:space:]]--force([[:space:]"]|$)|[[:space:]]-f([[:space:]"]|$))' && \
     ! printf '%s' "$RAW" | grep -qiE -- '--force-with-lease'; then
    printf '%s\n' '{"action":"block","reason":"security-guard: git push --force is blocked (use --force-with-lease if required)"}'
    exit 0
  fi
fi
printf '%s\n' '{"action":"continue"}'
"#;

const SECURITY_GUARD_PS1: &str = r#"$raw = [Console]::In.ReadToEnd()
if ([string]::IsNullOrWhiteSpace($raw)) {
    Write-Output '{"action":"continue"}'
    exit 0
}
$data = $raw | ConvertFrom-Json
$tool = "$($data.tool_name)".ToLowerInvariant()
if ($tool -eq 'edit' -or $tool -eq 'write') {
    $p = "$($data.input.path)" -replace '\\', '/'
    $leaf = ($p -split '/')[-1].ToLowerInvariant()
    if (($leaf -eq '.env' -or $leaf.StartsWith('.env.')) -and
        $leaf -ne '.env.example' -and $leaf -ne '.env.sample' -and $leaf -ne '.env.template') {
        Write-Output '{"action":"block","reason":"security-guard: editing .env files is blocked"}'
        exit 0
    }
}
if ($tool -eq 'bash') {
    $cmd = "$($data.input.command)"
    if ($cmd -match '(?i)\brm\s+(-[a-z]*r[a-z]*f[a-z]*|-[a-z]*f[a-z]*r[a-z]*|-[a-z]*r[a-z]*\s+-[a-z]*f[a-z]*|-[a-z]*f[a-z]*\s+-[a-z]*r[a-z]*)\s+/(\*|\s|$)') {
        Write-Output '{"action":"block","reason":"security-guard: destructive rm -rf / command is blocked"}'
        exit 0
    }
    if ($cmd -match '(?i)\bgit\s+push\b' -and $cmd -match '(?i)(^|\s)(--force(\s|$)|-f(\s|$))' -and $cmd -notmatch '(?i)--force-with-lease') {
        Write-Output '{"action":"block","reason":"security-guard: git push --force is blocked (use --force-with-lease if required)"}'
        exit 0
    }
}
Write-Output '{"action":"continue"}'
exit 0
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::PluginCommandHook;
    use crate::manifest::PluginManifest;
    use perturn_core::AgentHook as _;
    use perturn_protocol::TurnMode;
    use serde_json::json;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    #[test]
    fn installs_all_official_plugins_with_valid_manifests() {
        let dir = tempdir().expect("tempdir");
        for info in OFFICIAL_PLUGINS {
            let path = install_official_plugin(dir.path(), info.id).expect("install official");
            let manifest = PluginManifest::load_from_file(&path.join("plugin.toml"))
                .expect("valid official plugin.toml");
            assert_eq!(manifest.plugin.id, info.id);
        }
    }

    #[test]
    fn scaffolds_all_four_plugin_templates() {
        let dir = tempdir().expect("tempdir");
        for (name, tpl) in [
            ("my-decl", PluginTemplate::Declarative),
            ("my-hook", PluginTemplate::Hook),
            ("my-mcp", PluginTemplate::Mcp),
            ("my-rpc", PluginTemplate::Rpc),
        ] {
            let path = scaffold_plugin(dir.path(), name, tpl).expect("scaffold");
            let manifest = PluginManifest::load_from_file(&path.join("plugin.toml"))
                .expect("valid scaffolded manifest");
            assert_eq!(manifest.plugin.id, name);
        }
    }

    #[tokio::test]
    async fn security_guard_hook_blocks_env_rm_rf_and_force_push_and_allows_safe_calls() {
        let dir = tempdir().expect("tempdir");
        let plugin_dir = install_official_plugin(dir.path(), "security-guard").expect("install");
        let manifest =
            PluginManifest::load_from_file(&plugin_dir.join("plugin.toml")).expect("manifest");
        let mut spec = manifest.hooks[0].clone();
        spec.timeout_ms = 30_000;
        let hook = PluginCommandHook::from_spec(
            &manifest.plugin.id,
            plugin_dir,
            dir.path().to_path_buf(),
            &spec,
            BTreeMap::new(),
        )
        .expect("build guard hook");

        // Blocks .env edit
        let env_res = hook
            .before_tool_call("t1", "edit", &json!({"path": ".env"}), &TurnMode::Agent)
            .await;
        assert!(env_res.block_reason.is_some());

        // Allows .env.example edit
        let example_res = hook
            .before_tool_call(
                "t1",
                "edit",
                &json!({"path": ".env.example"}),
                &TurnMode::Agent,
            )
            .await;
        assert!(
            example_res.block_reason.is_none(),
            "expected .env.example allowed, got {:?}",
            example_res.block_reason
        );

        // Blocks rm -rf /
        let rm_res = hook
            .before_tool_call(
                "t1",
                "bash",
                &json!({"command": "rm -rf /"}),
                &TurnMode::Agent,
            )
            .await;
        assert!(rm_res.block_reason.is_some());

        // Blocks git push --force
        let push_res = hook
            .before_tool_call(
                "t1",
                "bash",
                &json!({"command": "git push --force origin main"}),
                &TurnMode::Agent,
            )
            .await;
        assert!(push_res.block_reason.is_some());

        // Allows git status
        let safe_res = hook
            .before_tool_call(
                "t1",
                "bash",
                &json!({"command": "git status"}),
                &TurnMode::Agent,
            )
            .await;
        assert!(safe_res.block_reason.is_none());
    }
}
