//! Safe, non-blocking custom `statusline_command` runner for the Perturn TUI.
//!
//! Executes a user-configured shell command with scrubbed secret environment variables, passes a
//! serialized [`StatuslineContext`] JSON payload on stdin, enforces a strict timeout with
//! `.kill_on_drop(true)`, strips ANSI escape sequences and control characters, and truncates the
//! first non-empty line to [`MAX_STATUSLINE_CHARS`]. Never fails the UI — returns `None` on any
//! spawn failure, timeout, non-zero exit, or empty output.

use std::env;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;

/// Default execution timeout for custom statusline commands in milliseconds.
pub const DEFAULT_STATUSLINE_TIMEOUT_MS: u64 = 1_500;

/// Maximum Unicode scalar values preserved in a rendered statusline segment.
pub const MAX_STATUSLINE_CHARS: usize = 120;

/// Hard upper bound on stdout bytes read from a statusline command (16 KiB).
const MAX_STATUSLINE_STDOUT_BYTES: u64 = 16 * 1024;

/// Explicit secret environment variable names always removed before running a statusline command.
const EXPLICIT_SECRET_ENV_VARS: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "PERTURN_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GITLAB_TOKEN",
    "NPM_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "HF_TOKEN",
    "AZURE_OPENAI_API_KEY",
    "MISTRAL_API_KEY",
    "GROQ_API_KEY",
    "DEEPSEEK_API_KEY",
    "XAI_API_KEY",
    "COHERE_API_KEY",
    "STRIPE_SECRET_KEY",
    "DATABASE_URL",
];

/// Suffixes identifying environment variables that likely contain credentials or tokens.
const SENSITIVE_ENV_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_API_TOKEN",
    "_SECRET",
    "_SECRET_KEY",
    "_ACCESS_KEY",
    "_PRIVATE_KEY",
    "_AUTH_TOKEN",
    "_BEARER_TOKEN",
    "_PASSWORD",
    "_PASSWD",
    "_TOKEN",
    "_CREDENTIAL",
    "_CREDENTIALS",
];

/// Session telemetry snapshot passed as JSON on stdin to a custom `statusline_command`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StatuslineContext {
    pub session_id: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router_model: Option<String>,
    pub turn_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub sandbox_mode: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    pub context_pct: u8,
    pub total_tokens: u64,
    pub cost_usd: f64,
}

/// Returns `true` if `name` is a known or pattern-matched sensitive secret environment variable.
pub fn is_sensitive_env_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return false;
    }
    if EXPLICIT_SECRET_ENV_VARS.contains(&upper.as_str()) {
        return true;
    }
    SENSITIVE_ENV_SUFFIXES
        .iter()
        .any(|suffix| upper.ends_with(suffix))
}

/// Executes `command` inside `cwd` with [`DEFAULT_STATUSLINE_TIMEOUT_MS`] timeout and returns the
/// sanitized single-line statusline text, or `None` on empty command, timeout, non-zero exit, or
/// empty output.
pub async fn render_statusline(
    command: &str,
    ctx: &StatuslineContext,
    cwd: &Path,
) -> Option<String> {
    render_statusline_with_timeout(
        command,
        ctx,
        cwd,
        Duration::from_millis(DEFAULT_STATUSLINE_TIMEOUT_MS),
    )
    .await
}

/// Same as [`render_statusline`], using an explicit `timeout`.
pub async fn render_statusline_with_timeout(
    command: &str,
    ctx: &StatuslineContext,
    cwd: &Path,
    timeout: Duration,
) -> Option<String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut stdin_bytes = serde_json::to_vec(ctx).ok()?;
    stdin_bytes.push(b'\n');

    let mut cmd = build_statusline_command(trimmed, cwd);
    let mut child = cmd.spawn().ok()?;

    let stdin = child.stdin.take();
    let stdout = child.stdout.take();

    let io_fut = drive_statusline_io(&mut child, stdin, stdout, stdin_bytes);

    let Ok((out_bytes, status_res)) = tokio::time::timeout(timeout, io_fut).await else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return None;
    };

    let status = status_res.ok()?;
    if !status.success() {
        return None;
    }

    let raw = String::from_utf8_lossy(&out_bytes);
    sanitize_statusline_output(&raw)
}

fn build_statusline_command(command: &str, cwd: &Path) -> Command {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("powershell");
        c.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            command,
        ]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c
    };

    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    scrub_secret_env(&mut cmd);
    cmd
}

fn scrub_secret_env(cmd: &mut Command) {
    for var in EXPLICIT_SECRET_ENV_VARS {
        cmd.env_remove(var);
    }
    for (key, _) in env::vars_os() {
        if key.to_str().is_some_and(is_sensitive_env_name) {
            cmd.env_remove(&key);
        }
    }
}

async fn drive_statusline_io(
    child: &mut tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stdin_bytes: Vec<u8>,
) -> (Vec<u8>, std::io::Result<std::process::ExitStatus>) {
    if let Some(mut s) = stdin {
        let _ = s.write_all(&stdin_bytes).await;
        let _ = s.shutdown().await;
        drop(s);
    }
    let out_fut = async move {
        let mut buf = Vec::new();
        if let Some(r) = stdout {
            let mut limited = r.take(MAX_STATUSLINE_STDOUT_BYTES);
            let _ = limited.read_to_end(&mut buf).await;
        }
        buf
    };
    tokio::join!(out_fut, child.wait())
}

/// Strips ANSI escape sequences and control characters, selects the first non-empty line, trims
/// surrounding whitespace, and truncates cleanly to [`MAX_STATUSLINE_CHARS`] characters (`…`).
pub fn sanitize_statusline_output(raw: &str) -> Option<String> {
    let stripped = strip_ansi_sequences(raw);
    for line in stripped.lines() {
        let mut cleaned = String::with_capacity(line.len());
        for ch in line.chars() {
            if ch == '\t' {
                cleaned.push(' ');
            } else if !ch.is_control() {
                cleaned.push(ch);
            }
        }
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() <= MAX_STATUSLINE_CHARS {
            return Some(trimmed.to_string());
        }
        let mut truncated: String = trimmed
            .chars()
            .take(MAX_STATUSLINE_CHARS.saturating_sub(1))
            .collect();
        truncated.push('…');
        return Some(truncated);
    }
    None
}

fn strip_ansi_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }

        match chars.peek().copied() {
            // CSI: ESC [ ... final_byte (0x40..=0x7E)
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // OSC / DCS / SOS / PM / APC: terminated by BEL (\x07) or ST (ESC \)
            Some(']' | 'P' | 'X' | '^' | '_') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            // Character set designation: ESC ( X
            Some('(' | ')' | '*' | '+') => {
                chars.next();
                chars.next();
            }
            // Single-character escape sequence
            Some(_) => {
                chars.next();
            }
            None => break,
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use tempfile::tempdir;

    fn sample_context() -> StatuslineContext {
        StatuslineContext {
            session_id: "sess-123".to_string(),
            provider: "perturn".to_string(),
            model: "claude-sonnet-4".to_string(),
            router_model: Some("auto".to_string()),
            turn_mode: "agent".to_string(),
            effort: Some("high".to_string()),
            sandbox_mode: "workspace-only".to_string(),
            cwd: "/workspace/demo".to_string(),
            git_branch: Some("main".to_string()),
            context_pct: 42,
            total_tokens: 12_345,
            cost_usd: 0.125,
        }
    }

    #[test]
    fn sanitizes_ansi_control_chars_multiline_and_truncation() {
        let raw = "\n\x1b[32m  \x1b]8;;https://example.com\x07hello\x1b]8;;\x07\x07\tworld \x1b[0m\nsecond line";
        assert_eq!(
            sanitize_statusline_output(raw).as_deref(),
            Some("hello world")
        );

        assert_eq!(sanitize_statusline_output("\x1b[31m   \x07\n\t\r\n"), None);

        let long = "α".repeat(MAX_STATUSLINE_CHARS + 25);
        let truncated = sanitize_statusline_output(&long).expect("truncated");
        assert_eq!(truncated.chars().count(), MAX_STATUSLINE_CHARS);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn scrubs_sensitive_env_vars_from_statusline_command() {
        assert!(is_sensitive_env_name("OPENAI_API_KEY"));
        assert!(is_sensitive_env_name("ANTHROPIC_API_KEY"));
        assert!(is_sensitive_env_name("OPENROUTER_API_KEY"));
        assert!(is_sensitive_env_name("GEMINI_API_KEY"));
        assert!(is_sensitive_env_name("AWS_SECRET_ACCESS_KEY"));
        assert!(is_sensitive_env_name("GITHUB_TOKEN"));
        assert!(is_sensitive_env_name("GH_TOKEN"));
        assert!(is_sensitive_env_name("custom_service_secret"));
        assert!(!is_sensitive_env_name("PATH"));
        assert!(!is_sensitive_env_name("HOME"));

        let dir = tempdir().expect("tempdir");
        let cmd = build_statusline_command("echo ok", dir.path());
        let removed: Vec<&OsStr> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| v.is_none().then_some(k))
            .collect();
        for secret in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
            "GEMINI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "GH_TOKEN",
        ] {
            assert!(
                removed.contains(&OsStr::new(secret)),
                "expected {secret} to be scrubbed"
            );
        }
        assert_eq!(cmd.as_std().get_current_dir(), Some(dir.path()));
    }

    #[tokio::test]
    async fn renders_json_stdin_round_trip_and_handles_empty_or_failing_commands() {
        let dir = tempdir().expect("tempdir");
        let ctx = sample_context();

        // Empty / whitespace commands are rejected immediately.
        assert_eq!(render_statusline("", &ctx, dir.path()).await, None);
        assert_eq!(render_statusline("   \t  ", &ctx, dir.path()).await, None);

        // Real stdin JSON round-trip.
        #[cfg(windows)]
        let roundtrip_cmd = r#"$d = [Console]::In.ReadToEnd() | ConvertFrom-Json; Write-Output "$($d.model)|$($d.git_branch)|$($d.context_pct)%|$($d.sandbox_mode)""#;
        #[cfg(not(windows))]
        let roundtrip_cmd = "cat";

        let rendered = render_statusline(roundtrip_cmd, &ctx, dir.path())
            .await
            .expect("rendered statusline");
        #[cfg(windows)]
        assert_eq!(rendered, "claude-sonnet-4|main|42%|workspace-only");
        #[cfg(not(windows))]
        {
            assert!(rendered.contains("sess-123"));
            assert!(rendered.contains("claude-sonnet-4"));
        }

        // Non-zero exit returns None without failing.
        #[cfg(windows)]
        let fail_cmd = "Write-Output 'ignored'; exit 1";
        #[cfg(not(windows))]
        let fail_cmd = "echo ignored; exit 1";
        assert_eq!(render_statusline(fail_cmd, &ctx, dir.path()).await, None);
    }

    #[tokio::test]
    async fn times_out_slow_statusline_command_safely() {
        let dir = tempdir().expect("tempdir");
        let ctx = sample_context();

        #[cfg(windows)]
        let slow_cmd = "Start-Sleep -Seconds 5; Write-Output 'late'";
        #[cfg(not(windows))]
        let slow_cmd = "sleep 5; echo late";

        let res =
            render_statusline_with_timeout(slow_cmd, &ctx, dir.path(), Duration::from_millis(200))
                .await;
        assert_eq!(res, None);
    }
}
