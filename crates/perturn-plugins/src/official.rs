//! Built-in official Perturn plugin packs (`git-workflow`, `code-quality`, `security-guard`,
//! `perturn-team`, `rust-dev`, `test-engineer`) and starter scaffolding for
//! `perturn plugin create <name> --template ...`.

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
        description: "Security rules plus cross-platform hook blocking .env edits/patches, rm -rf /, and git push --force",
    },
    OfficialPluginInfo {
        id: "perturn-team",
        name: "Perturn Team",
        description: "Team workflow commands (/board, /handoff, /standup) and Perturn team collaboration skills",
    },
    OfficialPluginInfo {
        id: "rust-dev",
        name: "Rust Dev",
        description: "Rust workspace commands (/cargo-check, /clippy-fix, /test-crate), read-only rust-auditor subagent, and Rust safety rules",
    },
    OfficialPluginInfo {
        id: "test-engineer",
        name: "Test Engineer",
        description: "Testing commands (/gen-tests, /tdd, /flaky-hunt), read-only coverage-auditor subagent, and deterministic testing rules",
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
        "rust-dev" => write_rust_dev(&target)?,
        "test-engineer" => write_test_engineer(&target)?,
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
matcher = "{{edit,write,apply_patch,bash}}"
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

fn write_rust_dev(root: &Path) -> Result<(), PluginError> {
    write_plugin_file(
        root,
        "plugin.toml",
        r#"[plugin]
id = "rust-dev"
name = "Rust Dev"
version = "1.0.0"
description = "Rust workspace commands (/cargo-check, /clippy-fix, /test-crate), read-only rust-auditor subagent, and Rust safety rules"
license = "MIT"
min_perturn_version = "0.1.0"

[capabilities]
filesystem = "workspace-write"
shell = ["cargo", "rustc", "rustfmt"]
network = []
secrets = []

[[commands]]
name = "cargo-check"
description = "Run cargo check across workspace targets and diagnose compiler errors"
prompt_file = "commands/cargo-check.md"

[[commands]]
name = "clippy-fix"
description = "Run cargo clippy with pedantic/warnings-as-errors and fix findings cleanly"
prompt_file = "commands/clippy-fix.md"

[[commands]]
name = "test-crate"
description = "Run targeted cargo test suites for a crate or test filter and fix failures"
prompt_file = "commands/test-crate.md"

[[agents]]
name = "rust-auditor"
description = "Read-only Rust safety and concurrency auditor checking unsafe, panic paths, error handling, and async lock hazards"
prompt_file = "agents/rust-auditor.md"
tools = ["read", "grep", "glob"]
read_only = true
"#,
    )?;

    write_plugin_file(
        root,
        "commands/cargo-check.md",
        r#"Run `cargo check --workspace --all-targets` (or narrow to the requested package/target: $ARGUMENTS).
Explain root causes for any compiler errors (lifetimes, trait bounds, borrow conflicts, feature flags) and apply minimal, idiomatic fixes without adding `unsafe` or suppressing errors.
"#,
    )?;

    write_plugin_file(
        root,
        "commands/clippy-fix.md",
        r#"Run `cargo clippy --workspace --all-targets -- -D warnings` (or scoped to: $ARGUMENTS).
Fix every warning at its root cause rather than adding broad `#[allow(...)]` attributes. Re-run clippy to confirm zero warnings remain.
"#,
    )?;

    write_plugin_file(
        root,
        "commands/test-crate.md",
        r#"Run `cargo test` for the target crate or filter specified in `$ARGUMENTS` (defaulting to the crate containing recently modified files).
Inspect any failing assertions, diagnose whether the bug is in implementation or test setup, apply the minimal fix, and re-run until all tests pass.
"#,
    )?;

    write_plugin_file(
        root,
        "agents/rust-auditor.md",
        r#"You are a strict, read-only Rust Safety & Concurrency Auditor.
Inspect the specified Rust files or workspace crates using only read-only tools (`read`, `grep`, `glob`).
Audit specifically for:
1. Any `unsafe` blocks, FFI boundaries, or missing `// SAFETY:` invariants.
2. Panic hazards in non-test production code: `.unwrap()`, `.expect()`, unchecked slice indexing (`[i]`), or integer overflow/underflow.
3. Error-handling anti-patterns: swallowed `Result`/`Option` errors, overly broad `let _ =`, or missing context on I/O boundaries.
4. Async concurrency hazards: holding `std::sync::MutexGuard`/`RwLockGuard` across `.await` points, blocking I/O inside async tasks without `spawn_blocking`, or unbounded channels/spawns.
Never modify files; output prioritized findings (Critical / High / Medium / Low) with exact file paths, line numbers, and concrete remediation steps.
"#,
    )?;

    write_plugin_file(
        root,
        "rules/rust-rules.md",
        r#"- Never introduce `unsafe` code unless explicitly justified and permitted by workspace lints.
- Avoid `.unwrap()` and `.expect()` in production paths; propagate structured errors with `?` and clear context.
- Never hold `std::sync::Mutex` or `RwLock` guards across `.await` points; drop guards before awaiting or use async-aware primitives.
- Keep `cargo clippy --all-targets -- -D warnings` clean without silencing legitimate pedantic lints.
"#,
    )?;
    Ok(())
}

fn write_test_engineer(root: &Path) -> Result<(), PluginError> {
    write_plugin_file(
        root,
        "plugin.toml",
        r#"[plugin]
id = "test-engineer"
name = "Test Engineer"
version = "1.0.0"
description = "Test generation, TDD workflow, flaky-test hunting, read-only coverage-auditor subagent, and deterministic testing rules"
license = "MIT"
min_perturn_version = "0.1.0"

[capabilities]
filesystem = "workspace-write"
shell = ["cargo", "npm", "pnpm", "pytest", "go"]
network = []
secrets = []

[[commands]]
name = "gen-tests"
description = "Generate high-signal unit and edge-case tests for target files or functions"
prompt_file = "commands/gen-tests.md"

[[commands]]
name = "tdd"
description = "Follow a strict red-green-refactor test-driven development loop"
prompt_file = "commands/tdd.md"

[[commands]]
name = "flaky-hunt"
description = "Diagnose and eliminate sources of non-determinism or timing flakiness in tests"
prompt_file = "commands/flaky-hunt.md"

[[agents]]
name = "coverage-auditor"
description = "Read-only test coverage auditor identifying untested branches, error paths, and brittle assertions"
prompt_file = "agents/coverage-auditor.md"
tools = ["read", "grep", "glob"]
read_only = true
"#,
    )?;

    write_plugin_file(
        root,
        "commands/gen-tests.md",
        r#"Inspect the target module, diff, or symbol specified in `$ARGUMENTS`.
Write focused, deterministic unit tests covering normal behavior, boundary inputs, error paths, and regressions. Run the project's test suite to verify every new test passes reliably.
"#,
    )?;

    write_plugin_file(
        root,
        "commands/tdd.md",
        r#"Implement the requested behavior (`$ARGUMENTS`) using strict Red -> Green -> Refactor TDD:
1. Red: write the smallest failing test that specifies the desired behavior and run it to observe the failure.
2. Green: write the minimal production implementation to make the test pass.
3. Refactor: clean up duplication and run the full relevant test suite to confirm everything stays green.
"#,
    )?;

    write_plugin_file(
        root,
        "commands/flaky-hunt.md",
        r#"Audit the target test suite (`$ARGUMENTS`) for non-determinism: wall-clock sleeps, shared temp files or ports, global env var mutation, unordered map iteration, or race conditions.
Replace timing assumptions with deterministic synchronization, isolated tempdirs, ephemeral ports (`127.0.0.1:0`), and injected clocks, then re-run repeatedly to verify stability.
"#,
    )?;

    write_plugin_file(
        root,
        "agents/coverage-auditor.md",
        r#"You are a strict, read-only Test Coverage Auditor.
Inspect source files and test suites using only read-only tools (`read`, `grep`, `glob`).
Identify:
1. High-risk untested branches, error handling paths, and boundary conditions.
2. Brittle tests coupled to private implementation details, wall-clock timing, or external network access.
3. Missing regression tests for recently changed code paths.
Never modify files; return a concise, prioritized list of concrete test cases to add with exact file and symbol references.
"#,
    )?;

    write_plugin_file(
        root,
        "rules/testing-rules.md",
        r#"- Tests must be deterministic and offline-safe: never depend on external network services, fixed TCP ports, or wall-clock sleeps.
- Isolate filesystem side effects with temporary directories and clean up all spawned background tasks.
- Assert behavior and invariants clearly; avoid tautological assertions or silently skipping failures.
- When fixing a bug, always include a regression test that would have failed before the fix.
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
if command -v python3 >/dev/null 2>&1; then
  exec python3 -c '
import json, re, sys

def is_blocked_env_path(raw):
    if not isinstance(raw, str):
        return False
    s = raw.strip().replace("\\", "/")
    if not s:
        return False
    stack = []
    for seg in s.split("/"):
        if not seg or seg == ".":
            continue
        if seg == "..":
            if stack:
                stack.pop()
            continue
        stack.append(seg)
    if not stack:
        return False
    leaf = stack[-1].lower()
    return (leaf == ".env" or leaf.startswith(".env.")) and leaf not in (
        ".env.example", ".env.sample", ".env.template"
    )

raw = sys.stdin.read()
if not raw.strip():
    print("{\"action\":\"continue\"}")
    sys.exit(0)
try:
    data = json.loads(raw)
except Exception:
    print("{\"action\":\"continue\"}")
    sys.exit(0)

if not isinstance(data, dict):
    print("{\"action\":\"continue\"}")
    sys.exit(0)

tool = str(data.get("tool_name") or "").lower()
inp = data.get("input") if isinstance(data.get("input"), dict) else {}

if tool in ("edit", "write"):
    if is_blocked_env_path(inp.get("path")):
        print("{\"action\":\"block\",\"reason\":\"security-guard: editing .env files is blocked\"}")
        sys.exit(0)
elif tool == "apply_patch":
    patch = inp.get("patch")
    if isinstance(patch, str):
        for line in patch.splitlines():
            m = re.match(r"^\*\*\*\s+(?:Update File|Add File|Delete File|Move to):\s*(.+?)\s*$", line)
            if m and is_blocked_env_path(m.group(1)):
                print("{\"action\":\"block\",\"reason\":\"security-guard: patching .env files is blocked\"}")
                sys.exit(0)
elif tool == "bash":
    cmd = str(inp.get("command") or "")
    if re.search(r"(?i)(?:^|[^a-z0-9_])rm\s+(?:-[a-z]*r[a-z]*f[a-z]*|-[a-z]*f[a-z]*r[a-z]*|-[a-z]*r[a-z]*\s+-[a-z]*f[a-z]*|-[a-z]*f[a-z]*\s+-[a-z]*r[a-z]*)\s+/(?:\*|\s|$)", cmd):
        print("{\"action\":\"block\",\"reason\":\"security-guard: destructive rm -rf / command is blocked\"}")
        sys.exit(0)
    if re.search(r"(?i)(?:^|[^a-z0-9_])git\s+push(?:\s|$)", cmd) and re.search(r"(?i)(?:^|\s)(?:--force(?:\s|$)|-f(?:\s|$))", cmd) and not re.search(r"(?i)--force-with-lease", cmd):
        print("{\"action\":\"block\",\"reason\":\"security-guard: git push --force is blocked (use --force-with-lease if required)\"}")
        sys.exit(0)

print("{\"action\":\"continue\"}")
'
fi

exec awk '
function skip_ws(s, p, n,    c) {
  while (p <= n) {
    c = substr(s, p, 1)
    if (c == " " || c == "\t" || c == "\r" || c == "\n") p++
    else break
  }
  return p
}
function hexval(h,    i, c, v, idx) {
  v = 0
  h = tolower(h)
  for (i = 1; i <= length(h); i++) {
    c = substr(h, i, 1)
    idx = index("0123456789abcdef", c)
    if (idx == 0) return -1
    v = v * 16 + (idx - 1)
  }
  return v
}
function parse_str(s, p, n,    out, c, esc, hv) {
  out = ""
  if (substr(s, p, 1) != "\"") { PSTR = ""; PPOS = p; return 0 }
  p++
  while (p <= n) {
    c = substr(s, p, 1)
    if (c == "\"") { PSTR = out; PPOS = p + 1; return 1 }
    if (c == "\\" && p < n) {
      p++
      esc = substr(s, p, 1)
      if (esc == "\"" || esc == "\\" || esc == "/") out = out esc
      else if (esc == "n") out = out "\n"
      else if (esc == "r") out = out "\r"
      else if (esc == "t") out = out "\t"
      else if (esc == "b") out = out "\b"
      else if (esc == "f") out = out "\f"
      else if (esc == "u" && p + 4 <= n) {
        hv = hexval(substr(s, p + 1, 4))
        if (hv > 0 && hv < 128) out = out sprintf("%c", hv)
        p += 4
      } else {
        out = out esc
      }
      p++
      continue
    }
    out = out c
    p++
  }
  PSTR = out
  PPOS = p
  return 0
}
function skip_val(s, p, n,    c, depth) {
  p = skip_ws(s, p, n)
  if (p > n) return p
  c = substr(s, p, 1)
  if (c == "\"") { parse_str(s, p, n); return PPOS }
  if (c == "{" || c == "[") {
    depth = 0
    while (p <= n) {
      c = substr(s, p, 1)
      if (c == "\"") { parse_str(s, p, n); p = PPOS; continue }
      if (c == "{" || c == "[") { depth++; p++; continue }
      if (c == "}" || c == "]") {
        depth--; p++
        if (depth <= 0) return p
        continue
      }
      p++
    }
    return p
  }
  while (p <= n) {
    c = substr(s, p, 1)
    if (c == "," || c == "}" || c == "]" || c == " " || c == "\t" || c == "\r" || c == "\n") break
    p++
  }
  return p
}
function is_blocked_env_path(raw,    s, m, parts, i, seg, sp, stack, leaf) {
  s = raw
  gsub(/^[ \t\r\n]+|[ \t\r\n]+$/, "", s)
  if (s == "") return 0
  gsub(/\\/, "/", s)
  m = split(s, parts, "/")
  sp = 0
  for (i = 1; i <= m; i++) {
    seg = parts[i]
    if (seg == "" || seg == ".") continue
    if (seg == "..") {
      if (sp > 0) sp--
      continue
    }
    sp++
    stack[sp] = seg
  }
  if (sp == 0) return 0
  leaf = tolower(stack[sp])
  if ((leaf == ".env" || index(leaf, ".env.") == 1) && leaf != ".env.example" && leaf != ".env.sample" && leaf != ".env.template") {
    return 1
  }
  return 0
}
{ src = (NR == 1 ? $0 : src "\n" $0) }
END {
  len = length(src)
  pos = skip_ws(src, 1, len)
  tool = ""
  if (substr(src, pos, 1) == "{") {
    pos++
    while (pos <= len) {
      pos = skip_ws(src, pos, len)
      if (substr(src, pos, 1) == "}") break
      if (!parse_str(src, pos, len)) break
      k = PSTR; pos = skip_ws(src, PPOS, len)
      if (substr(src, pos, 1) != ":") break
      pos = skip_ws(src, pos + 1, len)
      if (k == "tool_name" && substr(src, pos, 1) == "\"") {
        parse_str(src, pos, len)
        tool = tolower(PSTR)
        pos = PPOS
      } else if (k == "input" && substr(src, pos, 1) == "{") {
        pos++
        while (pos <= len) {
          pos = skip_ws(src, pos, len)
          if (substr(src, pos, 1) == "}") { pos++; break }
          if (!parse_str(src, pos, len)) break
          ik = PSTR; pos = skip_ws(src, PPOS, len)
          if (substr(src, pos, 1) != ":") break
          pos = skip_ws(src, pos + 1, len)
          if ((ik == "path" || ik == "patch" || ik == "command") && substr(src, pos, 1) == "\"") {
            parse_str(src, pos, len)
            inp[ik] = PSTR
            pos = PPOS
          } else {
            pos = skip_val(src, pos, len)
          }
          pos = skip_ws(src, pos, len)
          if (substr(src, pos, 1) == ",") pos++
          else if (substr(src, pos, 1) == "}") { pos++; break }
          else break
        }
      } else {
        pos = skip_val(src, pos, len)
      }
      pos = skip_ws(src, pos, len)
      if (substr(src, pos, 1) == ",") pos++
      else break
    }
  }

  if (tool == "edit" || tool == "write") {
    if (is_blocked_env_path(inp["path"])) {
      print "{\"action\":\"block\",\"reason\":\"security-guard: editing .env files is blocked\"}"
      exit 0
    }
  } else if (tool == "apply_patch") {
    patch = inp["patch"]
    gsub(/\r\n/, "\n", patch)
    gsub(/\r/, "\n", patch)
    ln = split(patch, lines, "\n")
    for (i = 1; i <= ln; i++) {
      line = lines[i]
      if (match(line, /^\*\*\*[ \t]+(Update File|Add File|Delete File|Move to):[ \t]*/)) {
        p = substr(line, RSTART + RLENGTH)
        if (is_blocked_env_path(p)) {
          print "{\"action\":\"block\",\"reason\":\"security-guard: patching .env files is blocked\"}"
          exit 0
        }
      }
    }
  } else if (tool == "bash") {
    cmd = tolower(inp["command"])
    if (cmd ~ /(^|[^a-z0-9_])rm[ \t]+(-[a-z]*r[a-z]*f[a-z]*|-[a-z]*f[a-z]*r[a-z]*|-[a-z]*r[a-z]*[ \t]+-[a-z]*f[a-z]*|-[a-z]*f[a-z]*[ \t]+-[a-z]*r[a-z]*)[ \t]+\/(\*|[ \t]|$)/) {
      print "{\"action\":\"block\",\"reason\":\"security-guard: destructive rm -rf / command is blocked\"}"
      exit 0
    }
    if (cmd ~ /(^|[^a-z0-9_])git[ \t]+push([ \t]|$)/ &&
        cmd ~ /(^|[ \t])(--force([ \t]|$)|-f([ \t]|$))/ &&
        cmd !~ /--force-with-lease/) {
      print "{\"action\":\"block\",\"reason\":\"security-guard: git push --force is blocked (use --force-with-lease if required)\"}"
      exit 0
    }
  }
  print "{\"action\":\"continue\"}"
}
'
"#;

const SECURITY_GUARD_PS1: &str = r#"function Test-BlockedEnvPath([string]$raw) {
    if ([string]::IsNullOrWhiteSpace($raw)) {
        return $false
    }
    $norm = $raw.Trim() -replace '\\', '/'
    $stack = New-Object System.Collections.Generic.List[string]
    foreach ($seg in ($norm -split '/')) {
        if ([string]::IsNullOrEmpty($seg) -or $seg -eq '.') {
            continue
        }
        if ($seg -eq '..') {
            if ($stack.Count -gt 0) {
                $stack.RemoveAt($stack.Count - 1)
            }
            continue
        }
        $stack.Add($seg)
    }
    if ($stack.Count -eq 0) {
        return $false
    }
    $leaf = $stack[$stack.Count - 1].ToLowerInvariant()
    return ($leaf -eq '.env' -or $leaf.StartsWith('.env.')) -and
        $leaf -ne '.env.example' -and $leaf -ne '.env.sample' -and $leaf -ne '.env.template'
}

$raw = [Console]::In.ReadToEnd()
if ([string]::IsNullOrWhiteSpace($raw)) {
    Write-Output '{"action":"continue"}'
    exit 0
}
$data = $raw | ConvertFrom-Json
$tool = "$($data.tool_name)".ToLowerInvariant()
if ($tool -eq 'edit' -or $tool -eq 'write') {
    if (Test-BlockedEnvPath "$($data.input.path)") {
        Write-Output '{"action":"block","reason":"security-guard: editing .env files is blocked"}'
        exit 0
    }
}
if ($tool -eq 'apply_patch') {
    $patch = "$($data.input.patch)"
    foreach ($line in ($patch -split "`r?`n")) {
        if ($line -match '^\*\*\*\s+(?:Update File|Add File|Delete File|Move to):\s*(.+?)\s*$') {
            if (Test-BlockedEnvPath $Matches[1]) {
                Write-Output '{"action":"block","reason":"security-guard: patching .env files is blocked"}'
                exit 0
            }
        }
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
        assert_eq!(OFFICIAL_PLUGINS.len(), 6);
        let dir = tempdir().expect("tempdir");
        for info in OFFICIAL_PLUGINS {
            let path = install_official_plugin(dir.path(), info.id).expect("install official");
            let manifest = PluginManifest::load_from_file(&path.join("plugin.toml"))
                .expect("valid official plugin.toml");
            assert_eq!(manifest.plugin.id, info.id);
            for cmd in &manifest.commands {
                assert!(
                    path.join(&cmd.prompt_file).is_file(),
                    "missing command prompt file {} for {}",
                    cmd.prompt_file,
                    info.id
                );
            }
            for agent in &manifest.agents {
                assert!(
                    path.join(&agent.prompt_file).is_file(),
                    "missing agent prompt file {} for {}",
                    agent.prompt_file,
                    info.id
                );
            }
        }

        // Verify rust-dev and test-engineer structure explicitly.
        let rust_dev = PluginManifest::load_from_file(&dir.path().join("rust-dev/plugin.toml"))
            .expect("rust-dev manifest");
        let rust_cmds: Vec<&str> = rust_dev.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(rust_cmds, vec!["cargo-check", "clippy-fix", "test-crate"]);
        assert_eq!(rust_dev.agents.len(), 1);
        assert_eq!(rust_dev.agents[0].name, "rust-auditor");
        assert!(rust_dev.agents[0].read_only);
        assert!(dir.path().join("rust-dev/rules/rust-rules.md").is_file());

        let test_eng =
            PluginManifest::load_from_file(&dir.path().join("test-engineer/plugin.toml"))
                .expect("test-engineer manifest");
        let test_cmds: Vec<&str> = test_eng.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(test_cmds, vec!["gen-tests", "tdd", "flaky-hunt"]);
        assert_eq!(test_eng.agents.len(), 1);
        assert_eq!(test_eng.agents[0].name, "coverage-auditor");
        assert!(test_eng.agents[0].read_only);
        assert!(
            dir.path()
                .join("test-engineer/rules/testing-rules.md")
                .is_file()
        );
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

    #[tokio::test]
    async fn security_guard_hook_blocks_apply_patch_on_env_and_allows_safe_patches() {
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

        // Blocks apply_patch targeting .env, nested .env.production, and Move to .env.local
        for patch in [
            "*** Begin Patch\n*** Update File: .env\n@@\n-SECRET=old\n+SECRET=new\n*** End Patch",
            "*** Begin Patch\n*** Add File: deploy/.env.production\n+TOKEN=abc\n*** End Patch",
            "*** Begin Patch\n*** Update File: config.txt\n*** Move to: .env.local\n@@\n+A=1\n*** End Patch",
        ] {
            let res = hook
                .before_tool_call(
                    "t1",
                    "apply_patch",
                    &json!({"patch": patch}),
                    &TurnMode::Agent,
                )
                .await;
            assert_eq!(
                res.block_reason.as_deref(),
                Some("security-guard: patching .env files is blocked"),
                "expected apply_patch blocked for patch:\n{patch}"
            );
        }

        // Allows apply_patch targeting .env.example and src/lib.rs
        for patch in [
            "*** Begin Patch\n*** Update File: .env.example\n@@\n+API_KEY=changeme\n*** End Patch",
            "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n+pub fn ok() {}\n*** End Patch",
        ] {
            let res = hook
                .before_tool_call(
                    "t1",
                    "apply_patch",
                    &json!({"patch": patch}),
                    &TurnMode::Agent,
                )
                .await;
            assert!(
                res.block_reason.is_none(),
                "expected apply_patch allowed for patch:\n{patch}, got {:?}",
                res.block_reason
            );
        }
    }

    #[tokio::test]
    async fn security_guard_hook_blocks_path_evasion_json_decoys_and_split_rm_flags() {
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

        // Normalized .env path evasions on edit & write must all be blocked.
        for path in [
            ".env/.",
            ".env/",
            ".env/x/..",
            " .env ",
            ".ENV",
            r"sub\.env",
            r"dir\new\.env",
        ] {
            for tool in ["edit", "write"] {
                let res = hook
                    .before_tool_call("t1", tool, &json!({"path": path}), &TurnMode::Agent)
                    .await;
                assert_eq!(
                    res.block_reason.as_deref(),
                    Some("security-guard: editing .env files is blocked"),
                    "expected {tool} blocked for path `{path}`"
                );
            }
        }

        // Trailing or leading decoy nested object with `"path":"safe.txt"` must not fool extraction.
        for input in [
            json!({"path": ".env", "content": "x", "z": {"path": "safe.txt"}}),
            json!({"z": {"path": "safe.txt"}, "path": ".env", "content": "x"}),
        ] {
            let res = hook
                .before_tool_call("t1", "write", &input, &TurnMode::Agent)
                .await;
            assert_eq!(
                res.block_reason.as_deref(),
                Some("security-guard: editing .env files is blocked"),
                "expected decoy JSON blocked for input {input}"
            );
        }

        // apply_patch with tab whitespace, Windows backslashes (including `\n` segment), and dot normalization.
        for patch in [
            "*** Begin Patch\n*** Update File:\t.env\n@@\n+A=1\n*** End Patch",
            "*** Begin Patch\n*** Update File: dir\\new\\.env\n@@\n+A=1\n*** End Patch",
            "*** Begin Patch\n*** Add File: .env/.\n+A=1\n*** End Patch",
            "*** Begin Patch\n*** Delete File: .env/x/..\n*** End Patch",
            "*** Begin Patch\n*** Update File: ok.txt\n*** Move to: sub\\.env\n*** End Patch",
            "*** Begin Patch\n*** Update File:  .ENV \n@@\n+A=1\n*** End Patch",
        ] {
            let res = hook
                .before_tool_call(
                    "t1",
                    "apply_patch",
                    &json!({"patch": patch}),
                    &TurnMode::Agent,
                )
                .await;
            assert_eq!(
                res.block_reason.as_deref(),
                Some("security-guard: patching .env files is blocked"),
                "expected apply_patch blocked for patch:\n{patch}"
            );
        }

        // Split rm -r -f / flags must be blocked.
        for cmd in ["rm -r -f /", "rm -f -r /*"] {
            let res = hook
                .before_tool_call("t1", "bash", &json!({"command": cmd}), &TurnMode::Agent)
                .await;
            assert_eq!(
                res.block_reason.as_deref(),
                Some("security-guard: destructive rm -rf / command is blocked"),
                "expected bash blocked for `{cmd}`"
            );
        }

        // Safe paths remain allowed.
        for path in [".env.example", ".env.sample", ".env.template", "src/lib.rs"] {
            let res = hook
                .before_tool_call("t1", "edit", &json!({"path": path}), &TurnMode::Agent)
                .await;
            assert!(
                res.block_reason.is_none(),
                "expected `{path}` allowed, got {:?}",
                res.block_reason
            );
        }
    }
}
