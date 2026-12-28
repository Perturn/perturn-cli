//! OS-level shell command sandboxing helper (`bwrap` on Linux, `sandbox-exec` Seatbelt on macOS,
//! secret-scrubbed PowerShell on Windows) with API key environment scrubbing.

use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// Sensitive API key environment variables scrubbed from child shell processes whenever
/// sandboxing is active.
pub const SCRUBBED_SECRET_ENV_VARS: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
];

/// Isolation tier applied to spawned shell commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    /// No OS sandbox or environment scrubbing (standard shell execution).
    #[default]
    Off,
    /// Restrict filesystem writes to the workspace (and `/tmp`) while scrubbing secret env vars.
    WorkspaceOnly,
    /// Restrict filesystem writes to the workspace (and `/tmp`), disable network access where
    /// supported by the OS sandbox, and scrub secret env vars.
    WorkspaceOffline,
}

/// Concrete sandboxing mechanism chosen for a built command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxBackend {
    None,
    Bubblewrap,
    Seatbelt,
    WindowsRestrictedEnv,
    FallbackUnwrapped,
}

/// Detailed result containing the configured [`tokio::process::Command`], chosen backend, and an
/// optional human-readable fallback note when the preferred OS sandbox binary is unavailable.
pub struct SandboxCommand {
    pub command: Command,
    pub backend: SandboxBackend,
    pub fallback_reason: Option<String>,
}

/// Builds a [`tokio::process::Command`] configured for `mode` inside `cwd`, scrubbing sensitive
/// API key environment variables whenever `mode != SandboxMode::Off`.
pub fn build_sandboxed_command(command: &str, cwd: &Path, mode: SandboxMode) -> Command {
    build_sandboxed_command_detailed(command, cwd, mode).command
}

/// Same as [`build_sandboxed_command`], additionally returning the resolved [`SandboxBackend`]
/// and any fallback explanation for callers that log diagnostics.
pub fn build_sandboxed_command_detailed(
    command: &str,
    cwd: &Path,
    mode: SandboxMode,
) -> SandboxCommand {
    if mode == SandboxMode::Off {
        let mut cmd = build_plain_shell(command);
        cmd.current_dir(cwd);
        return SandboxCommand {
            command: cmd,
            backend: SandboxBackend::None,
            fallback_reason: None,
        };
    }

    #[cfg(target_os = "linux")]
    let mut built = build_linux_sandbox(command, cwd, mode);

    #[cfg(target_os = "macos")]
    let mut built = build_macos_sandbox(command, cwd, mode);

    #[cfg(windows)]
    let mut built = build_windows_sandbox(command, cwd, mode);

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let mut built = {
        let mut cmd = build_plain_shell(command);
        cmd.current_dir(cwd);
        SandboxCommand {
            command: cmd,
            backend: SandboxBackend::FallbackUnwrapped,
            fallback_reason: Some(
                "OS sandbox not implemented for this target; running with scrubbed environment only"
                    .to_string(),
            ),
        }
    };

    scrub_secret_env(&mut built.command);
    built
}

/// Constructs the `bwrap` argument list for Linux workspace isolation.
pub fn bwrap_args(cwd: &Path, command: &str, mode: SandboxMode) -> Vec<String> {
    let cwd_str = cwd.to_string_lossy().into_owned();
    let mut args = vec![
        "--ro-bind".to_string(),
        "/".to_string(),
        "/".to_string(),
        "--bind".to_string(),
        cwd_str.clone(),
        cwd_str.clone(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--tmpfs".to_string(),
        "/tmp".to_string(),
        "--chdir".to_string(),
        cwd_str,
    ];
    if mode == SandboxMode::WorkspaceOffline {
        args.push("--unshare-net".to_string());
    }
    args.push("--".to_string());
    args.push("sh".to_string());
    args.push("-c".to_string());
    args.push(command.to_string());
    args
}

/// Generates a macOS Seatbelt (`sandbox-exec -p`) profile permitting reads and restricting writes
/// strictly to `cwd` and `/tmp` (plus denying network for [`SandboxMode::WorkspaceOffline`]).
pub fn seatbelt_profile(cwd: &Path, mode: SandboxMode) -> String {
    let escaped_cwd = escape_seatbelt_string(&cwd.to_string_lossy());
    let network_rule = match mode {
        SandboxMode::WorkspaceOffline => "(deny network*)",
        SandboxMode::WorkspaceOnly | SandboxMode::Off => "(allow network*)",
    };
    format!(
        "(version 1)\n\
         (deny default)\n\
         (allow process*)\n\
         (allow sysctl-read)\n\
         (allow mach*)\n\
         (allow file-read*)\n\
         (allow file-write* (subpath \"{escaped_cwd}\") (subpath \"/tmp\") (subpath \"/private/tmp\") (literal \"/dev/null\"))\n\
         {network_rule}\n"
    )
}

fn escape_seatbelt_string(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

fn build_plain_shell(command: &str) -> Command {
    if cfg!(windows) {
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            command,
        ]);
        cmd
    } else {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]);
        cmd
    }
}

fn scrub_secret_env(cmd: &mut Command) {
    for var in SCRUBBED_SECRET_ENV_VARS {
        cmd.env_remove(var);
    }
}

#[cfg(target_os = "linux")]
fn build_linux_sandbox(command: &str, cwd: &Path, mode: SandboxMode) -> SandboxCommand {
    if find_in_path("bwrap") {
        let mut cmd = Command::new("bwrap");
        cmd.args(bwrap_args(cwd, command, mode)).current_dir(cwd);
        SandboxCommand {
            command: cmd,
            backend: SandboxBackend::Bubblewrap,
            fallback_reason: None,
        }
    } else {
        let mut cmd = build_plain_shell(command);
        cmd.current_dir(cwd);
        SandboxCommand {
            command: cmd,
            backend: SandboxBackend::FallbackUnwrapped,
            fallback_reason: Some(
                "bwrap is not installed; falling back to unsandboxed shell with scrubbed API key env vars"
                    .to_string(),
            ),
        }
    }
}

#[cfg(target_os = "macos")]
fn build_macos_sandbox(command: &str, cwd: &Path, mode: SandboxMode) -> SandboxCommand {
    if Path::new("/usr/bin/sandbox-exec").is_file() || find_in_path("sandbox-exec") {
        let profile = seatbelt_profile(cwd, mode);
        let mut cmd = Command::new("sandbox-exec");
        cmd.args(["-p", &profile, "sh", "-c", command])
            .current_dir(cwd);
        SandboxCommand {
            command: cmd,
            backend: SandboxBackend::Seatbelt,
            fallback_reason: None,
        }
    } else {
        let mut cmd = build_plain_shell(command);
        cmd.current_dir(cwd);
        SandboxCommand {
            command: cmd,
            backend: SandboxBackend::FallbackUnwrapped,
            fallback_reason: Some(
                "sandbox-exec is not available; falling back to unsandboxed shell with scrubbed API key env vars"
                    .to_string(),
            ),
        }
    }
}

#[cfg(windows)]
fn build_windows_sandbox(command: &str, cwd: &Path, mode: SandboxMode) -> SandboxCommand {
    let mut cmd = Command::new("powershell");
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        command,
    ])
    .current_dir(cwd);
    let fallback_reason = (mode == SandboxMode::WorkspaceOffline).then(|| {
        "Windows shell sandboxing scrubs secret env vars and pins workspace cwd (network isolation requires AppContainer)".to_string()
    });
    SandboxCommand {
        command: cmd,
        backend: SandboxBackend::WindowsRestrictedEnv,
        fallback_reason,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn find_in_path(binary: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(binary).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use tempfile::tempdir;

    #[test]
    fn sandbox_scrubs_secret_env_vars_only_when_enabled() {
        let dir = tempdir().expect("tempdir");

        let off_cmd = build_sandboxed_command("echo ok", dir.path(), SandboxMode::Off);
        let off_removed: Vec<&OsStr> = off_cmd
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| v.is_none().then_some(k))
            .collect();
        assert_eq!(off_removed.len(), 0);

        let on_cmd = build_sandboxed_command("echo ok", dir.path(), SandboxMode::WorkspaceOnly);
        let on_removed: Vec<&OsStr> = on_cmd
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| v.is_none().then_some(k))
            .collect();
        for secret in SCRUBBED_SECRET_ENV_VARS {
            assert!(
                on_removed.contains(&OsStr::new(secret)),
                "expected {secret} to be scrubbed"
            );
        }
        assert_eq!(on_cmd.as_std().get_current_dir(), Some(dir.path()));
    }

    #[test]
    fn bwrap_args_include_unshare_net_only_for_offline_mode() {
        let cwd = Path::new("/workspace/demo");
        let online = bwrap_args(cwd, "cargo test", SandboxMode::WorkspaceOnly);
        assert!(online.contains(&"--ro-bind".to_string()));
        assert!(online.contains(&"--bind".to_string()));
        assert!(!online.contains(&"--unshare-net".to_string()));

        let offline = bwrap_args(cwd, "cargo test", SandboxMode::WorkspaceOffline);
        assert!(offline.contains(&"--unshare-net".to_string()));
        assert_eq!(offline.last().map(String::as_str), Some("cargo test"));
    }

    #[test]
    fn seatbelt_profile_restricts_writes_and_toggles_network() {
        let cwd = Path::new("/Users/dev/project");
        let online = seatbelt_profile(cwd, SandboxMode::WorkspaceOnly);
        assert!(online.contains("(subpath \"/Users/dev/project\")"));
        assert!(online.contains("(subpath \"/tmp\")"));
        assert!(online.contains("(allow network*)"));

        let offline = seatbelt_profile(cwd, SandboxMode::WorkspaceOffline);
        assert!(offline.contains("(deny network*)"));
    }
}
