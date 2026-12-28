//! OS credential store for Perturn CLI secrets.
//!
//! Stores long-lived secrets (refresh tokens, 1-year `amrctx_` context tokens, forge tokens)
//! outside `remote.json`:
//! - Windows: native in-process CurrentUser DPAPI (`<router_home>/<slot>.dpapi`)
//! - macOS: login Keychain via `security -i` (stdin mode, never passing secrets on argv)
//! - Linux: Secret Service via `secret-tool` (stdin mode)
//! - Fallback: owner-only `<router_home>/<slot>.token` (`0600` on Unix)

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use crate::remote::CredentialStoreKind;

/// Service identifier shared with Perturn / `auto-model-router`.
pub const SERVICE_NAME: &str = "auto-model-router";

/// Named secret slot stored in the OS credential store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretSlot {
    Refresh,
    Context,
    ForgeGithub,
    ForgeGitlab,
    DepsRegistries,
}

impl SecretSlot {
    pub const fn file_stem(self) -> &'static str {
        match self {
            Self::Refresh => "refresh",
            Self::Context => "context",
            Self::ForgeGithub => "forge-github",
            Self::ForgeGitlab => "forge-gitlab",
            Self::DepsRegistries => "deps-registries",
        }
    }

    /// Derives the OS store account name from the base `<userId>@<host>` refresh account.
    pub fn account_for(self, refresh_account: &str) -> String {
        match self {
            Self::Refresh => refresh_account.to_string(),
            Self::Context => format!("{refresh_account}#context"),
            Self::ForgeGithub => format!("{refresh_account}#forge:github"),
            Self::ForgeGitlab => format!("{refresh_account}#forge:gitlab"),
            Self::DepsRegistries => format!("{refresh_account}#deps:registries"),
        }
    }
}

/// Abstract credential store backend so unit tests can use [`MemorySecretStore`].
pub trait SecretStore: Send + Sync {
    /// Picks the preferred store kind for the current platform.
    fn pick_kind(&self) -> CredentialStoreKind;

    /// Saves a secret and returns the store kind that actually accepted it (falls back to `File`
    /// if the OS store is unavailable).
    fn save(
        &self,
        router_home: &Path,
        account: &str,
        secret: &str,
        preferred: CredentialStoreKind,
        slot: SecretSlot,
    ) -> Result<CredentialStoreKind, String>;

    /// Loads a secret from the store recorded in `remote.json`, or `None` if absent.
    fn load(
        &self,
        router_home: &Path,
        account: &str,
        kind: CredentialStoreKind,
        slot: SecretSlot,
    ) -> Option<String>;

    /// Removes a secret from all locations it may exist in for this slot/account.
    fn remove(&self, router_home: &Path, account: &str, slot: SecretSlot);
}

/// Production OS credential store.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsSecretStore;

impl OsSecretStore {
    fn token_path(router_home: &Path, slot: SecretSlot) -> PathBuf {
        router_home.join(format!("{}.token", slot.file_stem()))
    }

    fn dpapi_path(router_home: &Path, slot: SecretSlot) -> PathBuf {
        router_home.join(format!("{}.dpapi", slot.file_stem()))
    }

    fn save_to_kind(
        router_home: &Path,
        account: &str,
        secret: &str,
        kind: CredentialStoreKind,
        slot: SecretSlot,
    ) -> Result<CredentialStoreKind, String> {
        match kind {
            CredentialStoreKind::Dpapi => {
                #[cfg(windows)]
                {
                    let protected = crate::dpapi::win::protect(secret)?;
                    write_private_atomic(
                        &Self::dpapi_path(router_home, slot),
                        &format!("{protected}\n"),
                    )?;
                    let _ = fs::remove_file(Self::token_path(router_home, slot));
                    Ok(CredentialStoreKind::Dpapi)
                }
                #[cfg(not(windows))]
                {
                    let _ = (router_home, account, secret, slot);
                    Err("DPAPI is only available on Windows".to_string())
                }
            }
            CredentialStoreKind::Keychain => {
                save_macos_keychain(account, secret)?;
                let _ = fs::remove_file(Self::token_path(router_home, slot));
                Ok(CredentialStoreKind::Keychain)
            }
            CredentialStoreKind::SecretService => {
                save_linux_secret_tool(account, secret)?;
                let _ = fs::remove_file(Self::token_path(router_home, slot));
                Ok(CredentialStoreKind::SecretService)
            }
            CredentialStoreKind::File => {
                write_private_atomic(&Self::token_path(router_home, slot), &format!("{secret}\n"))?;
                Ok(CredentialStoreKind::File)
            }
        }
    }
}

impl SecretStore for OsSecretStore {
    fn pick_kind(&self) -> CredentialStoreKind {
        #[cfg(windows)]
        {
            CredentialStoreKind::Dpapi
        }
        #[cfg(target_os = "macos")]
        {
            if command_exists("security") {
                CredentialStoreKind::Keychain
            } else {
                CredentialStoreKind::File
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            if command_exists("secret-tool") {
                CredentialStoreKind::SecretService
            } else {
                CredentialStoreKind::File
            }
        }
    }

    fn save(
        &self,
        router_home: &Path,
        account: &str,
        secret: &str,
        preferred: CredentialStoreKind,
        slot: SecretSlot,
    ) -> Result<CredentialStoreKind, String> {
        fs::create_dir_all(router_home).map_err(|e| format!("create router home: {e}"))?;
        if preferred != CredentialStoreKind::File
            && let Ok(used) = Self::save_to_kind(router_home, account, secret, preferred, slot)
        {
            return Ok(used);
        }
        Self::save_to_kind(
            router_home,
            account,
            secret,
            CredentialStoreKind::File,
            slot,
        )
    }

    fn load(
        &self,
        router_home: &Path,
        account: &str,
        kind: CredentialStoreKind,
        slot: SecretSlot,
    ) -> Option<String> {
        match kind {
            CredentialStoreKind::Dpapi => {
                #[cfg(windows)]
                {
                    let blob = fs::read_to_string(Self::dpapi_path(router_home, slot)).ok()?;
                    crate::dpapi::win::unprotect(blob.trim()).ok()
                }
                #[cfg(not(windows))]
                {
                    let _ = (router_home, account, slot);
                    None
                }
            }
            CredentialStoreKind::Keychain => load_macos_keychain(account),
            CredentialStoreKind::SecretService => load_linux_secret_tool(account),
            CredentialStoreKind::File => fs::read_to_string(Self::token_path(router_home, slot))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        }
    }

    fn remove(&self, router_home: &Path, account: &str, slot: SecretSlot) {
        let _ = fs::remove_file(Self::token_path(router_home, slot));
        let _ = fs::remove_file(Self::dpapi_path(router_home, slot));
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("security")
                .args(["delete-generic-password", "-a", account, "-s", SERVICE_NAME])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = Command::new("secret-tool")
                .args(["clear", "service", SERVICE_NAME, "account", account])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(windows)]
        {
            let _ = account;
        }
    }
}

/// Ensures `dir` exists with owner-only (`0700` on Unix) permissions.
pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create dir {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Writes `content` atomically via a sibling `.tmp` file with `0600` permissions on Unix
/// and owner-only (`0700`) parent directory permissions.
pub fn write_private_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp.{}",
        path.extension().and_then(|e| e.to_str()).unwrap_or("tmp"),
        std::process::id()
    ));
    write_private_file(&tmp, content)?;
    if let Err(err) = fs::rename(&tmp, path) {
        // On Windows, `rename` can fail if the target exists and is locked/read-only; retry once.
        #[cfg(windows)]
        {
            if path.exists() && fs::remove_file(path).is_ok() && fs::rename(&tmp, path).is_ok() {
                return Ok(());
            }
        }
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "rename {} -> {}: {err}",
            tmp.display(),
            path.display()
        ));
    }
    Ok(())
}

fn write_private_file(path: &Path, content: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("write {}: {e}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("write {}: {e}", path.display()))
    }
}

#[cfg(unix)]
fn command_exists(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Uses `security -i` interactive stdin batch mode on macOS so secrets never appear on argv (`ps`).
fn save_macos_keychain(account: &str, secret: &str) -> Result<(), String> {
    // Reject quotes/newlines that could split the interactive `security -i` command line.
    if account.contains(['"', '\n', '\r']) || secret.contains(['"', '\n', '\r']) {
        return Err("keychain input contains unsupported control/quote characters".to_string());
    }
    let mut child = Command::new("security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn security: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let cmd = format!(
            "add-generic-password -U -a \"{account}\" -s \"{SERVICE_NAME}\" -w \"{secret}\"\n"
        );
        stdin
            .write_all(cmd.as_bytes())
            .map_err(|e| format!("write security stdin: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait security: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn load_macos_keychain(account: &str) -> Option<String> {
    let out = Command::new("security")
        .args([
            "find-generic-password",
            "-a",
            account,
            "-s",
            SERVICE_NAME,
            "-w",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    (!s.is_empty()).then_some(s)
}

fn save_linux_secret_tool(account: &str, secret: &str) -> Result<(), String> {
    let mut child = Command::new("secret-tool")
        .args([
            "store",
            &format!("--label={SERVICE_NAME} {account}"),
            "service",
            SERVICE_NAME,
            "account",
            account,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn secret-tool: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(secret.as_bytes())
            .map_err(|e| format!("write secret-tool stdin: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait secret-tool: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn load_linux_secret_tool(account: &str) -> Option<String> {
    let out = Command::new("secret-tool")
        .args(["lookup", "service", SERVICE_NAME, "account", account])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    (!s.is_empty()).then_some(s)
}

/// In-memory [`SecretStore`] for deterministic tests.
#[derive(Debug)]
pub struct MemorySecretStore {
    kind: CredentialStoreKind,
    entries: Mutex<HashMap<(String, SecretSlot), String>>,
}

impl MemorySecretStore {
    pub fn new(kind: CredentialStoreKind) -> Self {
        Self {
            kind,
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl SecretStore for MemorySecretStore {
    fn pick_kind(&self) -> CredentialStoreKind {
        self.kind
    }

    fn save(
        &self,
        _router_home: &Path,
        account: &str,
        secret: &str,
        preferred: CredentialStoreKind,
        slot: SecretSlot,
    ) -> Result<CredentialStoreKind, String> {
        self.entries
            .lock()
            .expect("memory store lock")
            .insert((account.to_string(), slot), secret.to_string());
        Ok(preferred)
    }

    fn load(
        &self,
        _router_home: &Path,
        account: &str,
        _kind: CredentialStoreKind,
        slot: SecretSlot,
    ) -> Option<String> {
        self.entries
            .lock()
            .expect("memory store lock")
            .get(&(account.to_string(), slot))
            .cloned()
    }

    fn remove(&self, _router_home: &Path, account: &str, slot: SecretSlot) {
        self.entries
            .lock()
            .expect("memory store lock")
            .remove(&(account.to_string(), slot));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn slot_accounts_match_perturn_convention() {
        let base = "ada@team.perturn.ai";
        assert_eq!(SecretSlot::Refresh.account_for(base), "ada@team.perturn.ai");
        assert_eq!(
            SecretSlot::Context.account_for(base),
            "ada@team.perturn.ai#context"
        );
        assert_eq!(
            SecretSlot::ForgeGithub.account_for(base),
            "ada@team.perturn.ai#forge:github"
        );
    }

    #[test]
    fn os_store_saves_loads_and_removes_secret() {
        let dir = tempdir().expect("tempdir");
        let store = OsSecretStore;
        let preferred = store.pick_kind();
        let fixture = format!("{}_{}", "amrr", "store_fixture_12345");
        let used = store
            .save(
                dir.path(),
                "ada@team.perturn.ai",
                &fixture,
                preferred,
                SecretSlot::Refresh,
            )
            .expect("save secret");
        let loaded = store.load(dir.path(), "ada@team.perturn.ai", used, SecretSlot::Refresh);
        assert_eq!(loaded.as_deref(), Some(fixture.as_str()));
        store.remove(dir.path(), "ada@team.perturn.ai", SecretSlot::Refresh);
        assert_eq!(
            store.load(dir.path(), "ada@team.perturn.ai", used, SecretSlot::Refresh),
            None
        );
    }
}
