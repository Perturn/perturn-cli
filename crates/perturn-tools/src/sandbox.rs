//! OS-level shell command sandboxing helper (`bwrap` on Linux, `sandbox-exec` Seatbelt on macOS,
//! Win32 Job Object + UI Restrictions + secret-scrubbed restricted PowerShell on Windows) with
//! comprehensive secret environment scrubbing.

use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// Legacy configuration alias accepted for [`SandboxMode::WorkspaceWrite`].
pub const WORKSPACE_ONLY_ALIAS: &str = "workspace-only";

/// Sensitive environment variables explicitly scrubbed from child shell processes whenever
/// sandboxing is active.
pub const SCRUBBED_SECRET_ENV_VARS: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GITLAB_TOKEN",
    "GL_TOKEN",
    "HF_TOKEN",
    "VAULT_TOKEN",
    "PYPI_TOKEN",
    "VERCEL_TOKEN",
    "CLOUDFLARE_API_TOKEN",
    "FLY_API_TOKEN",
    "AZURE_CLIENT_SECRET",
    "JWT_SECRET",
    "PERTURN_API_KEY",
    "PERTURN_TOKEN",
    "STRIPE_SECRET_KEY",
    "STRIPE_WEBHOOK_SECRET",
    "SLACK_TOKEN",
    "DATABASE_URL",
    "REDIS_URL",
    "MONGODB_URI",
    "NPM_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "KUBECONFIG",
    "DOCKER_AUTH_CONFIG",
    "SSH_AUTH_SOCK",
    "SENTRY_DSN",
];

/// Suffixes matched (case-insensitively) against the current process environment to scrub
/// additional secrets from sandboxed child processes.
const SENSITIVE_ENV_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_SECRET_KEY",
    "_ACCESS_TOKEN",
    "_AUTH_TOKEN",
    "_PRIVATE_KEY",
    "_PASSWORD",
    "_PASSWD",
    "_TOKEN",
    "_API_TOKEN",
    "_BEARER_TOKEN",
    "_SECRET",
    "_ACCESS_KEY",
    "_CREDENTIAL",
    "_CREDENTIALS",
    "_DSN",
    "_CONNECTION_STRING",
];

/// Home-relative credential directories masked inside OS sandboxes unless they are equal to or an
/// ancestor of the active workspace directory.
const SENSITIVE_HOME_DIRS: &[&str] = &[".perturn", ".ssh", ".aws", ".kube", ".gnupg", ".docker"];

/// Isolation tier applied to spawned shell commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    /// No OS sandbox or environment scrubbing (standard shell execution).
    #[default]
    Off,
    /// Read-only workspace (no filesystem writes outside `/tmp` where supported), network disabled
    /// where supported, and full secret environment scrubbing.
    ReadOnly,
    /// Restrict filesystem writes to the workspace (and `/tmp`), allow network access, and scrub
    /// secret environment variables.
    #[serde(alias = "workspace-only")]
    WorkspaceWrite,
    /// Restrict filesystem writes to the workspace (and `/tmp`), disable network access where
    /// supported by the OS sandbox, and scrub secret environment variables.
    WorkspaceOffline,
}

impl SandboxMode {
    /// Canonical kebab-case string representation used in config files and CLI flags.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::WorkspaceOffline => "workspace-offline",
        }
    }

    /// Compact label for status bars and TUI badges.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::ReadOnly => "ro",
            Self::WorkspaceWrite => "ws",
            Self::WorkspaceOffline => "offline",
        }
    }

    /// Advances to the next sandbox mode for interactive TUI cycling.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::ReadOnly,
            Self::ReadOnly => Self::WorkspaceWrite,
            Self::WorkspaceWrite => Self::WorkspaceOffline,
            Self::WorkspaceOffline => Self::Off,
        }
    }
}

impl fmt::Display for SandboxMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SandboxMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "read-only" | "readonly" => Ok(Self::ReadOnly),
            "workspace-write" | WORKSPACE_ONLY_ALIAS | "workspace" => Ok(Self::WorkspaceWrite),
            "workspace-offline" | "offline" => Ok(Self::WorkspaceOffline),
            other => Err(format!(
                "unknown sandbox mode '{other}'; expected one of: off, read-only, workspace-write, workspace-offline"
            )),
        }
    }
}

/// Concrete sandboxing mechanism chosen for a built command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SandboxBackend {
    None,
    Bubblewrap,
    Seatbelt,
    WindowsJobObject,
    WindowsRestrictedEnv,
    FallbackUnwrapped,
}

impl SandboxBackend {
    /// Canonical kebab-case name of this backend for diagnostics and status reporting.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Bubblewrap => "bubblewrap",
            Self::Seatbelt => "seatbelt",
            Self::WindowsJobObject => "windows-job-object",
            Self::WindowsRestrictedEnv => "windows-restricted-env",
            Self::FallbackUnwrapped => "fallback-unwrapped",
        }
    }
}

impl fmt::Display for SandboxBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Detailed result containing the configured [`tokio::process::Command`], chosen backend, and an
/// optional human-readable fallback note when the preferred OS sandbox binary is unavailable or
/// provides partial isolation.
pub struct SandboxCommand {
    pub command: Command,
    pub backend: SandboxBackend,
    pub fallback_reason: Option<String>,
}

/// Cross-platform RAII guard binding a spawned sandboxed child process to OS-level process-tree
/// containment (Win32 Job Object + UI Restrictions on Windows; zero-cost no-op on non-Windows
/// platforms where `bwrap` / `sandbox-exec` handle containment).
#[derive(Debug, Default)]
pub struct SandboxProcessGuard {
    #[cfg(windows)]
    job: Option<crate::win_sandbox::WindowsJobGuard>,
}

impl SandboxProcessGuard {
    /// Pre-creates OS-level process-tree containment BEFORE `Command::spawn()` whenever
    /// `mode != SandboxMode::Off` (creates a Win32 Job Object on Windows; no-op elsewhere).
    #[cfg_attr(not(windows), allow(clippy::unnecessary_wraps))]
    pub fn prepare(mode: SandboxMode) -> Result<Self, String> {
        if mode == SandboxMode::Off {
            return Ok(Self::default());
        }

        #[cfg(windows)]
        {
            let job = crate::win_sandbox::WindowsJobGuard::create(mode)?;
            Ok(Self { job: Some(job) })
        }

        #[cfg(not(windows))]
        {
            Ok(Self {})
        }
    }

    /// Assigns `child` to this pre-created OS process-tree guard (Win32 `AssignProcessToJobObject`
    /// on Windows; no-op elsewhere or when prepared for `SandboxMode::Off`).
    #[cfg_attr(not(windows), allow(clippy::unused_self, clippy::unnecessary_wraps))]
    pub fn attach(&self, child: &mut tokio::process::Child) -> Result<(), String> {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.assign_child(child)?;
        }

        #[cfg(not(windows))]
        {
            let _ = child;
        }

        Ok(())
    }

    /// Convenience helper combining [`Self::prepare`] and [`Self::attach`] for an already-spawned
    /// child process. Prefer calling `prepare` before `spawn()` and `attach` immediately after.
    pub fn attach_new(
        mode: SandboxMode,
        child: &mut tokio::process::Child,
    ) -> Result<Self, String> {
        let guard = Self::prepare(mode)?;
        guard.attach(child)?;
        Ok(guard)
    }

    /// Returns `true` if `child` is currently attached to an active OS process-tree guard
    /// (Win32 `IsProcessInJob` on Windows; `false` when no job guard is attached).
    #[cfg_attr(not(windows), allow(clippy::unused_self))]
    pub fn is_process_contained(&self, child: &tokio::process::Child) -> bool {
        #[cfg(windows)]
        {
            self.job
                .as_ref()
                .is_some_and(|job| job.is_process_in_job(child))
        }

        #[cfg(not(windows))]
        {
            let _ = child;
            false
        }
    }

    /// Terminates the entire guarded process tree on platforms with a process-tree guard
    /// (Win32 `TerminateJobObject` on Windows; no-op elsewhere).
    #[cfg_attr(not(windows), allow(clippy::unused_self))]
    pub fn terminate(&self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            let _ = job.terminate(1);
        }
    }
}

/// Returns `true` if `name` matches an explicit scrubbed secret variable or a sensitive suffix
/// (such as `_API_KEY`, `_SECRET_KEY`, `_TOKEN`, `_PASSWORD`, `_SECRET`, `_CREDENTIAL`, `_DSN`,
/// or `_CONNECTION_STRING`).
pub fn is_sensitive_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SCRUBBED_SECRET_ENV_VARS.contains(&upper.as_str())
        || SENSITIVE_ENV_SUFFIXES
            .iter()
            .any(|suffix| upper.ends_with(suffix))
}

/// Detects the active [`SandboxBackend`] on the current host for `mode` without constructing a
/// shell command (useful for CLI/TUI status indicators and `doctor` diagnostics).
pub fn detect_sandbox_backend(mode: SandboxMode) -> SandboxBackend {
    if mode == SandboxMode::Off {
        return SandboxBackend::None;
    }

    #[cfg(target_os = "linux")]
    {
        if find_in_path("bwrap") {
            SandboxBackend::Bubblewrap
        } else {
            SandboxBackend::FallbackUnwrapped
        }
    }

    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/sandbox-exec").is_file() || find_in_path("sandbox-exec") {
            SandboxBackend::Seatbelt
        } else {
            SandboxBackend::FallbackUnwrapped
        }
    }

    #[cfg(windows)]
    {
        if crate::win_sandbox::is_job_object_available() {
            SandboxBackend::WindowsJobObject
        } else {
            SandboxBackend::FallbackUnwrapped
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        SandboxBackend::FallbackUnwrapped
    }
}

/// Builds a [`tokio::process::Command`] configured for `mode` inside `cwd`, scrubbing sensitive
/// environment variables whenever `mode != SandboxMode::Off`.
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
        cmd.current_dir(cwd).kill_on_drop(true);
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
        cmd.current_dir(cwd).kill_on_drop(true);
        SandboxCommand {
            command: cmd,
            backend: SandboxBackend::FallbackUnwrapped,
            fallback_reason: Some(
                "OS sandbox not implemented for this target; running with scrubbed environment only"
                    .to_string(),
            ),
        }
    };

    built.command.kill_on_drop(true);
    scrub_secret_env(&mut built.command);
    built
}

/// Constructs the `bwrap` argument list for Linux filesystem, PID/session, and network isolation,
/// masking sensitive `$HOME` credential directories when `HOME` is set in the environment.
pub fn bwrap_args(cwd: &Path, command: &str, mode: SandboxMode) -> Vec<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    bwrap_args_with_home(cwd, command, mode, home.as_deref())
}

/// Testable helper constructing the `bwrap` argument list using an explicit `home_dir`.
///
/// Isolates PID namespace (`--unshare-pid`), terminates descendants when the parent exits
/// (`--die-with-parent`), creates a new session (`--new-session`, preventing `TIOCSTI`), and
/// overlays empty tmpfs mounts over existing sensitive credential directories under `home_dir`
/// unless they are equal to or an ancestor of `cwd`.
pub fn bwrap_args_with_home(
    cwd: &Path,
    command: &str,
    mode: SandboxMode,
    home_dir: Option<&Path>,
) -> Vec<String> {
    let cwd_str = cwd.to_string_lossy().into_owned();
    let mut args = vec!["--ro-bind".to_string(), "/".to_string(), "/".to_string()];
    if matches!(
        mode,
        SandboxMode::WorkspaceWrite | SandboxMode::WorkspaceOffline | SandboxMode::Off
    ) {
        args.extend(["--bind".to_string(), cwd_str.clone(), cwd_str.clone()]);
    }
    args.extend([
        "--unshare-pid".to_string(),
        "--die-with-parent".to_string(),
        "--new-session".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--tmpfs".to_string(),
        "/tmp".to_string(),
    ]);
    if let Some(home) = home_dir {
        for rel in SENSITIVE_HOME_DIRS {
            let candidate = home.join(rel);
            if candidate.is_dir() && !is_same_or_ancestor(&candidate, cwd) {
                args.extend([
                    "--tmpfs".to_string(),
                    candidate.to_string_lossy().into_owned(),
                ]);
            }
        }
    }
    if matches!(mode, SandboxMode::ReadOnly | SandboxMode::WorkspaceOffline) {
        args.push("--unshare-net".to_string());
    }
    args.extend([
        "--chdir".to_string(),
        cwd_str,
        "--".to_string(),
        "sh".to_string(),
        "-c".to_string(),
        command.to_string(),
    ]);
    args
}

/// Generates a macOS Seatbelt (`sandbox-exec -p`) profile permitting minimal Mach lookups and
/// reads, denying reads of sensitive `$HOME` credential directories, restricting writes according
/// to `mode`, and denying network for [`SandboxMode::ReadOnly`] and
/// [`SandboxMode::WorkspaceOffline`].
pub fn seatbelt_profile(cwd: &Path, mode: SandboxMode) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    seatbelt_profile_with_home(cwd, mode, home.as_deref())
}

/// Testable helper generating a macOS Seatbelt (`sandbox-exec -p`) profile using an explicit
/// `home_dir`.
pub fn seatbelt_profile_with_home(
    cwd: &Path,
    mode: SandboxMode,
    home_dir: Option<&Path>,
) -> String {
    let write_rule = match mode {
        SandboxMode::ReadOnly => {
            "(allow file-write* (subpath \"/tmp\") (subpath \"/private/tmp\") (literal \"/dev/null\"))"
                .to_string()
        }
        SandboxMode::WorkspaceWrite | SandboxMode::WorkspaceOffline | SandboxMode::Off => {
            let escaped_cwd = escape_seatbelt_string(&cwd.to_string_lossy());
            format!(
                "(allow file-write* (subpath \"{escaped_cwd}\") (subpath \"/tmp\") (subpath \"/private/tmp\") (literal \"/dev/null\"))"
            )
        }
    };
    let network_rule = match mode {
        SandboxMode::ReadOnly | SandboxMode::WorkspaceOffline => "(deny network*)",
        SandboxMode::WorkspaceWrite | SandboxMode::Off => "(allow network*)",
    };
    let mut deny_home_rules = String::new();
    if let Some(home) = home_dir {
        for rel in SENSITIVE_HOME_DIRS {
            let subpath = join_posix_subpath(home, rel);
            if !is_same_or_ancestor(Path::new(&subpath), cwd) {
                let escaped = escape_seatbelt_string(&subpath);
                let _ = writeln!(deny_home_rules, "(deny file-read* (subpath \"{escaped}\"))");
            }
        }
    }
    format!(
        "(version 1)\n\
         (deny default)\n\
         (allow process*)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup (global-name \"com.apple.system.logger\") (global-name \"com.apple.system.notification_center\") (global-name \"com.apple.SystemConfiguration.configd\"))\n\
         (allow file-read*)\n\
         {deny_home_rules}\
         {write_rule}\n\
         {network_rule}\n"
    )
}

fn is_same_or_ancestor(dir: &Path, cwd: &Path) -> bool {
    if cwd.starts_with(dir) {
        return true;
    }
    if let (Ok(canon_dir), Ok(canon_cwd)) = (dir.canonicalize(), cwd.canonicalize()) {
        return canon_cwd.starts_with(&canon_dir);
    }
    false
}

fn join_posix_subpath(base: &Path, child: &str) -> String {
    let base_str = base.to_string_lossy();
    let trimmed = base_str.trim_end_matches(['/', '\\']);
    format!("{trimmed}/{child}")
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
    for (key, _) in std::env::vars_os() {
        if let Some(name) = key.to_str()
            && is_sensitive_env_name(name)
        {
            cmd.env_remove(&key);
        }
    }
}

#[cfg(target_os = "linux")]
fn build_linux_sandbox(command: &str, cwd: &Path, mode: SandboxMode) -> SandboxCommand {
    if find_in_path("bwrap") {
        let mut cmd = Command::new("bwrap");
        cmd.args(bwrap_args(cwd, command, mode))
            .current_dir(cwd)
            .kill_on_drop(true);
        SandboxCommand {
            command: cmd,
            backend: SandboxBackend::Bubblewrap,
            fallback_reason: None,
        }
    } else {
        let mut cmd = build_plain_shell(command);
        cmd.current_dir(cwd).kill_on_drop(true);
        SandboxCommand {
            command: cmd,
            backend: SandboxBackend::FallbackUnwrapped,
            fallback_reason: Some(
                "bwrap is not installed; falling back to unsandboxed shell with scrubbed secret env vars"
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
            .current_dir(cwd)
            .kill_on_drop(true);
        SandboxCommand {
            command: cmd,
            backend: SandboxBackend::Seatbelt,
            fallback_reason: None,
        }
    } else {
        let mut cmd = build_plain_shell(command);
        cmd.current_dir(cwd).kill_on_drop(true);
        SandboxCommand {
            command: cmd,
            backend: SandboxBackend::FallbackUnwrapped,
            fallback_reason: Some(
                "sandbox-exec is not available; falling back to unsandboxed shell with scrubbed secret env vars"
                    .to_string(),
            ),
        }
    }
}

#[cfg(any(windows, test))]
fn windows_display_path(cwd: &Path) -> String {
    let raw = cwd.to_string_lossy();
    raw.strip_prefix(r"\\?\")
        .filter(|rest| !rest.starts_with(r"UNC\"))
        .unwrap_or(raw.as_ref())
        .to_string()
}

#[cfg(any(windows, test))]
fn windows_command_script(command: &str, mode: SandboxMode) -> String {
    if mode == SandboxMode::ReadOnly {
        format!(
            "$ErrorActionPreference='Stop'; Set-Location -LiteralPath $env:PERTURN_SANDBOX_CWD; {command}"
        )
    } else {
        command.to_string()
    }
}

#[cfg(any(windows, test))]
fn build_windows_sandbox(command: &str, cwd: &Path, mode: SandboxMode) -> SandboxCommand {
    #[cfg(windows)]
    let job_available = crate::win_sandbox::is_job_object_available();
    #[cfg(not(windows))]
    let job_available = true;

    build_windows_sandbox_with_availability(command, cwd, mode, job_available)
}

#[cfg(any(windows, test))]
fn build_windows_sandbox_with_availability(
    command: &str,
    cwd: &Path,
    mode: SandboxMode,
    job_available: bool,
) -> SandboxCommand {
    let script = windows_command_script(command, mode);
    let mut cmd = Command::new("powershell");
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Restricted",
        "-Command",
        &script,
    ])
    .current_dir(cwd)
    .env("PERTURN_SANDBOX_MODE", mode.as_str())
    .env("PERTURN_SANDBOX_CWD", windows_display_path(cwd))
    .kill_on_drop(true);

    let (backend, fallback_reason) = if job_available {
        let note = match mode {
            SandboxMode::Off => None,
            SandboxMode::ReadOnly => Some(
                "Windows Win32 Job Object sandbox enforces process-tree containment, active-process cap (16), UI/clipboard isolation, Restricted PowerShell policy, sets initial workspace cwd, and scrubs secret env vars (kernel read-only filesystem and network isolation require AppContainer/WSL)"
                    .to_string(),
            ),
            SandboxMode::WorkspaceWrite => Some(
                "Windows Win32 Job Object sandbox enforces process-tree containment, active-process cap (128), UI/clipboard isolation, Restricted PowerShell policy, sets initial workspace cwd, and scrubs secret env vars (kernel filesystem write isolation requires AppContainer/WSL)"
                    .to_string(),
            ),
            SandboxMode::WorkspaceOffline => Some(
                "Windows Win32 Job Object sandbox enforces process-tree containment, active-process cap (128), UI/clipboard isolation, Restricted PowerShell policy, sets initial workspace cwd, and scrubs secret env vars (kernel filesystem write and network isolation require AppContainer/WSL)"
                    .to_string(),
            ),
        };
        (SandboxBackend::WindowsJobObject, note)
    } else {
        let note = match mode {
            SandboxMode::Off => None,
            SandboxMode::ReadOnly => Some(
                "Win32 Job Object is unavailable; falling back to unwrapped shell (scrubs secret env vars, enforces Restricted execution policy, and sets initial workspace cwd; kernel read-only filesystem and network isolation require AppContainer/WSL)"
                    .to_string(),
            ),
            SandboxMode::WorkspaceWrite => Some(
                "Win32 Job Object is unavailable; falling back to unwrapped shell (scrubs secret env vars, enforces Restricted execution policy, and sets initial workspace cwd; kernel write isolation requires AppContainer/WSL)"
                    .to_string(),
            ),
            SandboxMode::WorkspaceOffline => Some(
                "Win32 Job Object is unavailable; falling back to unwrapped shell (scrubs secret env vars, enforces Restricted execution policy, and sets initial workspace cwd; kernel write and network isolation require AppContainer/WSL)"
                    .to_string(),
            ),
        };
        (SandboxBackend::FallbackUnwrapped, note)
    };

    SandboxCommand {
        command: cmd,
        backend,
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
    fn sandbox_mode_round_trip_aliases_labels_and_cycling() {
        assert_eq!(SandboxMode::default(), SandboxMode::Off);
        assert_eq!(SandboxMode::Off.as_str(), "off");
        assert_eq!(SandboxMode::ReadOnly.as_str(), "read-only");
        assert_eq!(SandboxMode::WorkspaceWrite.as_str(), "workspace-write");
        assert_eq!(SandboxMode::WorkspaceOffline.as_str(), "workspace-offline");

        assert_eq!(SandboxMode::Off.label(), "off");
        assert_eq!(SandboxMode::ReadOnly.label(), "ro");
        assert_eq!(SandboxMode::WorkspaceWrite.label(), "ws");
        assert_eq!(SandboxMode::WorkspaceOffline.label(), "offline");

        assert_eq!(SandboxMode::Off.to_string(), "off");
        assert_eq!(SandboxMode::ReadOnly.to_string(), "read-only");
        assert_eq!(SandboxMode::WorkspaceWrite.to_string(), "workspace-write");
        assert_eq!(
            SandboxMode::WorkspaceOffline.to_string(),
            "workspace-offline"
        );

        // Full cycle Off -> ReadOnly -> WorkspaceWrite -> WorkspaceOffline -> Off.
        assert_eq!(SandboxMode::Off.next(), SandboxMode::ReadOnly);
        assert_eq!(SandboxMode::ReadOnly.next(), SandboxMode::WorkspaceWrite);
        assert_eq!(
            SandboxMode::WorkspaceWrite.next(),
            SandboxMode::WorkspaceOffline
        );
        assert_eq!(SandboxMode::WorkspaceOffline.next(), SandboxMode::Off);

        // FromStr canonical names and accepted aliases.
        assert_eq!("off".parse::<SandboxMode>(), Ok(SandboxMode::Off));
        assert_eq!(
            "read-only".parse::<SandboxMode>(),
            Ok(SandboxMode::ReadOnly)
        );
        assert_eq!("readonly".parse::<SandboxMode>(), Ok(SandboxMode::ReadOnly));
        assert_eq!(
            "workspace-write".parse::<SandboxMode>(),
            Ok(SandboxMode::WorkspaceWrite)
        );
        assert_eq!(
            WORKSPACE_ONLY_ALIAS.parse::<SandboxMode>(),
            Ok(SandboxMode::WorkspaceWrite)
        );
        assert_eq!(
            "workspace".parse::<SandboxMode>(),
            Ok(SandboxMode::WorkspaceWrite)
        );
        assert_eq!(
            "workspace-offline".parse::<SandboxMode>(),
            Ok(SandboxMode::WorkspaceOffline)
        );
        assert_eq!(
            "offline".parse::<SandboxMode>(),
            Ok(SandboxMode::WorkspaceOffline)
        );
        assert_eq!(
            "  WORKSPACE-ONLY ".parse::<SandboxMode>(),
            Ok(SandboxMode::WorkspaceWrite)
        );
        assert!("bogus".parse::<SandboxMode>().is_err());

        // Serde compatibility including legacy "workspace-only" alias.
        assert_eq!(
            serde_json::from_str::<SandboxMode>("\"workspace-only\"").expect("alias"),
            SandboxMode::WorkspaceWrite
        );
        assert_eq!(
            serde_json::to_string(&SandboxMode::WorkspaceWrite).expect("serialize"),
            "\"workspace-write\""
        );
        assert_eq!(
            serde_json::to_string(&SandboxMode::ReadOnly).expect("serialize"),
            "\"read-only\""
        );
    }

    #[test]
    fn sensitive_env_name_matches_explicit_list_and_suffixes() {
        for secret in SCRUBBED_SECRET_ENV_VARS {
            assert!(
                is_sensitive_env_name(secret),
                "explicit secret {secret} must match"
            );
            assert!(
                is_sensitive_env_name(&secret.to_ascii_lowercase()),
                "lowercase {secret} must match"
            );
        }
        for sample in [
            "CUSTOM_API_KEY",
            "acme_secret_key",
            "OAUTH_ACCESS_TOKEN",
            "SERVICE_AUTH_TOKEN",
            "SSH_PRIVATE_KEY",
            "POSTGRES_PASSWORD",
            "DB_PASSWD",
            "MY_SERVICE_TOKEN",
            "CLOUD_API_TOKEN",
            "INTERNAL_BEARER_TOKEN",
            "WEBHOOK_SECRET",
            "STORAGE_ACCESS_KEY",
            "SERVICE_CREDENTIAL",
            "GCP_CREDENTIALS",
            "APP_DSN",
            "SQL_CONNECTION_STRING",
            "AWS_ACCESS_KEY_ID",
            "HF_TOKEN",
            "GITLAB_TOKEN",
            "GL_TOKEN",
            "VAULT_TOKEN",
            "PYPI_TOKEN",
            "VERCEL_TOKEN",
            "CLOUDFLARE_API_TOKEN",
            "FLY_API_TOKEN",
            "AZURE_CLIENT_SECRET",
            "JWT_SECRET",
            "STRIPE_WEBHOOK_SECRET",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "KUBECONFIG",
            "DOCKER_AUTH_CONFIG",
            "REDIS_URL",
            "MONGODB_URI",
            "SSH_AUTH_SOCK",
            "SENTRY_DSN",
            "GOOGLE_API_KEY",
        ] {
            assert!(
                is_sensitive_env_name(sample),
                "{sample} should be sensitive"
            );
        }
        for safe in ["PATH", "HOME", "CARGO_HOME", "RUST_LOG", "TERM", "USER"] {
            assert!(
                !is_sensitive_env_name(safe),
                "{safe} should not be sensitive"
            );
        }
    }

    #[test]
    fn sandbox_scrubs_secret_env_vars_for_all_active_modes() {
        let dir = tempdir().expect("tempdir");

        let off_cmd = build_sandboxed_command_detailed("echo ok", dir.path(), SandboxMode::Off);
        assert_eq!(off_cmd.backend, SandboxBackend::None);
        assert!(off_cmd.fallback_reason.is_none());
        let off_removed: Vec<&OsStr> = off_cmd
            .command
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| v.is_none().then_some(k))
            .collect();
        assert_eq!(off_removed.len(), 0);

        for mode in [
            SandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite,
            SandboxMode::WorkspaceOffline,
        ] {
            let built = build_sandboxed_command_detailed("echo ok", dir.path(), mode);
            assert_eq!(built.backend, detect_sandbox_backend(mode));
            let removed: Vec<&OsStr> = built
                .command
                .as_std()
                .get_envs()
                .filter_map(|(k, v)| v.is_none().then_some(k))
                .collect();
            for secret in SCRUBBED_SECRET_ENV_VARS {
                assert!(
                    removed.contains(&OsStr::new(secret)),
                    "expected {secret} to be scrubbed in mode {mode}"
                );
            }
            assert_eq!(built.command.as_std().get_current_dir(), Some(dir.path()));
        }
    }

    #[test]
    fn detect_sandbox_backend_matches_off_and_active_modes() {
        assert_eq!(
            detect_sandbox_backend(SandboxMode::Off),
            SandboxBackend::None
        );
        assert_eq!(
            SandboxBackend::WindowsJobObject.as_str(),
            "windows-job-object"
        );
        assert_eq!(
            SandboxBackend::WindowsRestrictedEnv.as_str(),
            "windows-restricted-env"
        );
        for mode in [
            SandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite,
            SandboxMode::WorkspaceOffline,
        ] {
            let backend = detect_sandbox_backend(mode);
            assert_ne!(backend, SandboxBackend::None);
            #[cfg(windows)]
            assert_eq!(backend, SandboxBackend::WindowsJobObject);
        }
    }

    #[test]
    fn bwrap_args_enforce_read_only_workspace_write_and_offline_modes() {
        let cwd = Path::new("/workspace/demo");

        let ro = bwrap_args_with_home(cwd, "ls -la", SandboxMode::ReadOnly, None);
        assert!(ro.contains(&"--ro-bind".to_string()));
        assert!(!ro.contains(&"--bind".to_string()));
        assert!(ro.contains(&"--unshare-pid".to_string()));
        assert!(ro.contains(&"--die-with-parent".to_string()));
        assert!(ro.contains(&"--new-session".to_string()));
        assert!(ro.contains(&"--dev".to_string()));
        assert!(ro.contains(&"--proc".to_string()));
        assert!(ro.contains(&"--tmpfs".to_string()));
        assert!(ro.contains(&"--unshare-net".to_string()));
        assert!(ro.contains(&"--chdir".to_string()));
        assert_eq!(ro.last().map(String::as_str), Some("ls -la"));

        let ws = bwrap_args_with_home(cwd, "cargo test", SandboxMode::WorkspaceWrite, None);
        assert!(ws.contains(&"--ro-bind".to_string()));
        assert!(ws.contains(&"--bind".to_string()));
        assert!(ws.contains(&"--unshare-pid".to_string()));
        assert!(ws.contains(&"--die-with-parent".to_string()));
        assert!(ws.contains(&"--new-session".to_string()));
        assert!(!ws.contains(&"--unshare-net".to_string()));

        let offline = bwrap_args_with_home(cwd, "cargo test", SandboxMode::WorkspaceOffline, None);
        assert!(offline.contains(&"--ro-bind".to_string()));
        assert!(offline.contains(&"--bind".to_string()));
        assert!(offline.contains(&"--unshare-pid".to_string()));
        assert!(offline.contains(&"--die-with-parent".to_string()));
        assert!(offline.contains(&"--new-session".to_string()));
        assert!(offline.contains(&"--unshare-net".to_string()));
        assert_eq!(offline.last().map(String::as_str), Some("cargo test"));
    }

    #[test]
    fn bwrap_args_masks_existing_sensitive_home_dirs_except_cwd_ancestors() {
        let home = tempdir().expect("fake home");
        let ssh = home.path().join(".ssh");
        let aws = home.path().join(".aws");
        let perturn = home.path().join(".perturn");
        let kube = home.path().join(".kube");
        let gnupg = home.path().join(".gnupg");
        let docker = home.path().join(".docker");
        for dir in [&ssh, &aws, &perturn, &kube, &gnupg] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        // Leave `.docker` absent to verify non-existent directories are not mounted.

        let project = home.path().join("project");
        std::fs::create_dir_all(&project).expect("mkdir project");

        let args = bwrap_args_with_home(
            &project,
            "env",
            SandboxMode::WorkspaceWrite,
            Some(home.path()),
        );
        for masked in [&ssh, &aws, &perturn, &kube, &gnupg] {
            let masked_str = masked.to_string_lossy().into_owned();
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "--tmpfs" && pair[1] == masked_str),
                "expected --tmpfs {masked_str} in {args:?}"
            );
        }
        let docker_str = docker.to_string_lossy().into_owned();
        assert!(
            !args.contains(&docker_str),
            "non-existent .docker should not be mounted: {args:?}"
        );

        // When cwd is inside `.ssh`, `.ssh` must NOT be masked with tmpfs, while `.aws` still is.
        let inside_ssh = ssh.join("sub");
        std::fs::create_dir_all(&inside_ssh).expect("mkdir inside ssh");
        let args_in_ssh = bwrap_args_with_home(
            &inside_ssh,
            "ls",
            SandboxMode::WorkspaceWrite,
            Some(home.path()),
        );
        let ssh_str = ssh.to_string_lossy().into_owned();
        let aws_str = aws.to_string_lossy().into_owned();
        assert!(
            !args_in_ssh
                .windows(2)
                .any(|pair| pair[0] == "--tmpfs" && pair[1] == ssh_str),
            "ancestor .ssh must not be masked: {args_in_ssh:?}"
        );
        assert!(
            args_in_ssh
                .windows(2)
                .any(|pair| pair[0] == "--tmpfs" && pair[1] == aws_str),
            "non-ancestor .aws must still be masked: {args_in_ssh:?}"
        );
    }

    #[test]
    fn seatbelt_profile_enforces_all_three_active_modes() {
        let cwd = Path::new("/Users/dev/project");
        let home = Path::new("/Users/dev");

        let ro = seatbelt_profile_with_home(cwd, SandboxMode::ReadOnly, Some(home));
        assert!(!ro.contains("(allow mach*)"));
        assert!(ro.contains("(allow mach-lookup (global-name \"com.apple.system.logger\") (global-name \"com.apple.system.notification_center\") (global-name \"com.apple.SystemConfiguration.configd\"))"));
        assert!(!ro.contains("securityd"));
        assert!(!ro.contains("(subpath \"/Users/dev/project\")"));
        assert!(ro.contains("(subpath \"/tmp\")"));
        assert!(ro.contains("(subpath \"/private/tmp\")"));
        assert!(ro.contains("(literal \"/dev/null\")"));
        assert!(ro.contains("(deny network*)"));
        for rel in SENSITIVE_HOME_DIRS {
            assert!(
                ro.contains(&format!("(deny file-read* (subpath \"/Users/dev/{rel}\"))")),
                "expected deny rule for {rel} in:\n{ro}"
            );
        }

        let ws = seatbelt_profile_with_home(cwd, SandboxMode::WorkspaceWrite, Some(home));
        assert!(!ws.contains("(allow mach*)"));
        assert!(ws.contains("(subpath \"/Users/dev/project\")"));
        assert!(ws.contains("(subpath \"/tmp\")"));
        assert!(ws.contains("(allow network*)"));

        let offline = seatbelt_profile_with_home(cwd, SandboxMode::WorkspaceOffline, Some(home));
        assert!(offline.contains("(subpath \"/Users/dev/project\")"));
        assert!(offline.contains("(deny network*)"));

        // When cwd is inside `$HOME/.ssh`, do not deny reads of `$HOME/.ssh`.
        let ssh_cwd = Path::new("/Users/dev/.ssh/work");
        let in_ssh = seatbelt_profile_with_home(ssh_cwd, SandboxMode::WorkspaceWrite, Some(home));
        assert!(!in_ssh.contains("(deny file-read* (subpath \"/Users/dev/.ssh\"))"));
        assert!(in_ssh.contains("(deny file-read* (subpath \"/Users/dev/.aws\"))"));
    }

    #[test]
    fn windows_sandbox_sets_restricted_policy_mode_env_and_read_only_guard() {
        let cwd = Path::new(r"\\?\C:\workspace\demo");
        assert_eq!(windows_display_path(cwd), r"C:\workspace\demo");

        for mode in [
            SandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite,
            SandboxMode::WorkspaceOffline,
        ] {
            let built = build_windows_sandbox("echo ok", cwd, mode);
            assert_eq!(built.backend, SandboxBackend::WindowsJobObject);
            assert!(built.fallback_reason.as_deref().is_some_and(|reason| {
                reason.contains("Win32 Job Object")
                    && reason.contains("sets initial workspace cwd")
                    && !reason.contains("pins workspace cwd")
                    && reason.contains("AppContainer/WSL")
            }));

            let unavailable = build_windows_sandbox_with_availability("echo ok", cwd, mode, false);
            assert_eq!(unavailable.backend, SandboxBackend::FallbackUnwrapped);
            assert!(
                unavailable
                    .fallback_reason
                    .as_deref()
                    .is_some_and(|reason| {
                        reason.contains("Win32 Job Object is unavailable")
                            && reason.contains("sets initial workspace cwd")
                            && !reason.contains("pins workspace cwd")
                    })
            );

            let std_cmd = built.command.as_std();
            assert_eq!(std_cmd.get_program(), OsStr::new("powershell"));
            let args: Vec<&OsStr> = std_cmd.get_args().collect();
            assert!(args.contains(&OsStr::new("-ExecutionPolicy")));
            assert!(args.contains(&OsStr::new("Restricted")));
            assert!(args.contains(&OsStr::new("-NoProfile")));
            assert!(args.contains(&OsStr::new("-NonInteractive")));

            let script = args
                .last()
                .copied()
                .and_then(OsStr::to_str)
                .expect("command arg");
            if mode == SandboxMode::ReadOnly {
                assert!(script.contains("$ErrorActionPreference='Stop'"));
                assert!(script.contains("Set-Location -LiteralPath $env:PERTURN_SANDBOX_CWD"));
                assert!(script.ends_with("echo ok"));
            } else {
                assert_eq!(script, "echo ok");
            }

            let envs: Vec<(&OsStr, Option<&OsStr>)> = std_cmd.get_envs().collect();
            assert!(envs.contains(&(
                OsStr::new("PERTURN_SANDBOX_MODE"),
                Some(OsStr::new(mode.as_str()))
            )));
            assert!(envs.contains(&(
                OsStr::new("PERTURN_SANDBOX_CWD"),
                Some(OsStr::new(r"C:\workspace\demo"))
            )));
        }
    }

    #[tokio::test]
    async fn sandbox_process_guard_attaches_and_terminates_child() {
        use std::process::Stdio;
        use std::time::Duration;

        let dir = tempdir().expect("tempdir");
        let sleep_cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        };

        // SandboxMode::Off produces a no-op guard cleanly.
        let off_guard =
            SandboxProcessGuard::prepare(SandboxMode::Off).expect("prepare off sandbox guard");
        let mut off_cmd = build_sandboxed_command(sleep_cmd, dir.path(), SandboxMode::Off);
        off_cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut off_child = off_cmd.spawn().expect("spawn off child");
        off_guard
            .attach(&mut off_child)
            .expect("attach off sandbox guard");
        assert!(!off_guard.is_process_contained(&off_child));
        off_guard.terminate();
        let _ = off_child.kill().await;
        let _ = off_child.wait().await;

        // Active sandbox mode pre-creates the OS guard, attaches it, and terminates cleanly.
        let mut built =
            build_sandboxed_command_detailed(sleep_cmd, dir.path(), SandboxMode::WorkspaceWrite);
        if built.backend == SandboxBackend::FallbackUnwrapped {
            return;
        }
        let guard = SandboxProcessGuard::prepare(SandboxMode::WorkspaceWrite)
            .expect("prepare active sandbox guard");
        built
            .command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = built.command.spawn().expect("spawn sandboxed sleeper");
        guard
            .attach(&mut child)
            .expect("attach active sandbox guard");
        #[cfg(windows)]
        assert!(guard.is_process_contained(&child));
        guard.terminate();

        #[cfg(windows)]
        {
            let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .expect("sandboxed child should exit promptly after guard.terminate()")
                .expect("wait sandboxed child");
            assert!(!status.success());
        }

        #[cfg(not(windows))]
        {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        }
        drop(guard);
    }
}
