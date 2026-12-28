//! Workspace Trust Gate (`~/.perturn/trusted-workspaces.json`).
//!
//! Prevents untrusted repositories from silently executing local `.perturn/mcp.json` servers,
//! `.perturn/plugins/`, or `.perturn/hooks.toml` on `cd <repo> && perturn`.
//!
//! Trust is pinned to BOTH:
//! 1. The canonical workspace path, AND
//! 2. The deterministic SHA-256 digest of the workspace's `.perturn/` security-sensitive files
//!    (`mcp.json`, `hooks.toml`, and `plugins/**`).
//!
//! If any of those files change (e.g. after `git pull`), trust is automatically invalidated
//! until the user reviews and re-approves the workspace.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

use crate::store::write_private_atomic;

/// One trusted workspace entry pinned to a specific `.perturn/` configuration digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedWorkspaceRecord {
    pub workspace_path: String,
    pub digest_sha256: String,
    pub trusted_at_ms: i64,
}

/// Evaluation result when checking whether a workspace may load local executable configs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceTrustStatus {
    /// Workspace has no local executable configs (`.perturn/mcp.json`, plugins, or hooks).
    NoLocalConfig,
    /// Workspace is explicitly trusted and its current `.perturn/` SHA-256 matches the pin.
    Trusted,
    /// Workspace has never been trusted yet.
    Untrusted { digest_sha256: String },
    /// Workspace was previously trusted, but local executable files changed since approval.
    Changed {
        pinned_digest: String,
        current_digest: String,
    },
}

/// Persisted workspace trust ledger (`~/.perturn/trusted-workspaces.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceTrustStore {
    #[serde(default)]
    pub workspaces: BTreeMap<String, TrustedWorkspaceRecord>,
}

impl WorkspaceTrustStore {
    pub fn store_path(home_dir: &Path) -> PathBuf {
        home_dir.join("trusted-workspaces.json")
    }

    pub fn load(home_dir: &Path) -> Self {
        let path = Self::store_path(home_dir);
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, home_dir: &Path) -> Result<(), String> {
        let path = Self::store_path(home_dir);
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| format!("serialize trusted-workspaces.json: {e}"))?;
        write_private_atomic(&path, &format!("{body}\n"))
    }

    /// Evaluates whether `workspace` is trusted for its current `.perturn/` executable files.
    pub fn check(&self, workspace: &Path) -> WorkspaceTrustStatus {
        let Some(current_digest) = compute_workspace_config_digest(workspace) else {
            return WorkspaceTrustStatus::NoLocalConfig;
        };
        let key = canonical_workspace_key(workspace);
        match self.workspaces.get(&key) {
            None => WorkspaceTrustStatus::Untrusted {
                digest_sha256: current_digest,
            },
            Some(rec) if rec.digest_sha256 == current_digest => WorkspaceTrustStatus::Trusted,
            Some(rec) => WorkspaceTrustStatus::Changed {
                pinned_digest: rec.digest_sha256.clone(),
                current_digest,
            },
        }
    }

    /// Approves `workspace` at its current `.perturn/` SHA-256 digest and persists immediately.
    pub fn trust_workspace(&mut self, home_dir: &Path, workspace: &Path) -> Result<String, String> {
        let digest =
            compute_workspace_config_digest(workspace).unwrap_or_else(|| "empty".to_string());
        let key = canonical_workspace_key(workspace);
        self.workspaces.insert(
            key.clone(),
            TrustedWorkspaceRecord {
                workspace_path: key,
                digest_sha256: digest.clone(),
                trusted_at_ms: Utc::now().timestamp_millis(),
            },
        );
        self.save(home_dir)?;
        Ok(digest)
    }

    /// Revokes trust for `workspace` and persists immediately.
    pub fn revoke_workspace(&mut self, home_dir: &Path, workspace: &Path) -> Result<bool, String> {
        let key = canonical_workspace_key(workspace);
        let removed = self.workspaces.remove(&key).is_some();
        if removed {
            self.save(home_dir)?;
        }
        Ok(removed)
    }
}

/// Computes a deterministic SHA-256 digest over all security-sensitive local executable files
/// in `<workspace>/.perturn/` (`mcp.json`, `hooks.toml`, and `plugins/**`).
/// Returns `None` when none of those files exist.
pub fn compute_workspace_config_digest(workspace: &Path) -> Option<String> {
    let dot_perturn = workspace.join(".perturn");
    let dot_meta = fs::symlink_metadata(&dot_perturn).ok()?;
    let dot_is_symlink = dot_meta.file_type().is_symlink();
    if !dot_is_symlink && !dot_meta.file_type().is_dir() {
        return None;
    }

    let mut files: Vec<PathBuf> = Vec::new();
    if dot_perturn.is_dir() {
        for name in ["mcp.json", "hooks.toml"] {
            let p = dot_perturn.join(name);
            if let Ok(meta) = fs::symlink_metadata(&p)
                && (meta.file_type().is_symlink() || meta.file_type().is_file())
            {
                files.push(p);
            }
        }
        let plugins_dir = dot_perturn.join("plugins");
        if let Ok(meta) = fs::symlink_metadata(&plugins_dir) {
            if meta.file_type().is_symlink() {
                files.push(plugins_dir);
            } else if meta.file_type().is_dir() {
                collect_files_sorted(&plugins_dir, &mut files, 0);
            }
        }
    }

    if !dot_is_symlink && files.is_empty() {
        return None;
    }
    files.sort();

    let mut ctx = Context::new(&SHA256);
    if dot_is_symlink {
        let target = fs::read_link(&dot_perturn).map_or_else(
            |_| "<unreadable>".to_string(),
            |t| t.to_string_lossy().replace('\\', "/"),
        );
        ctx.update(format!("symlink:.perturn->{target}\0").as_bytes());
        ctx.update(&[0xffu8]);
    }
    for file in files {
        let rel = file
            .strip_prefix(&dot_perturn)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        if let Ok(meta) = fs::symlink_metadata(&file)
            && meta.file_type().is_symlink()
        {
            let target = fs::read_link(&file).map_or_else(
                |_| "<unreadable>".to_string(),
                |t| t.to_string_lossy().replace('\\', "/"),
            );
            ctx.update(format!("symlink:{rel}->{target}\0").as_bytes());
            ctx.update(&[0xffu8]);
            continue;
        }
        ctx.update(rel.as_bytes());
        ctx.update(&[0u8]);
        if let Ok(bytes) = fs::read(&file) {
            ctx.update(&bytes);
        }
        ctx.update(&[0xffu8]);
    }
    let digest = ctx.finish();
    let mut hex = String::with_capacity(digest.as_ref().len() * 2);
    for b in digest.as_ref() {
        let _ = write!(hex, "{b:02x}");
    }
    Some(hex)
}

fn collect_files_sorted(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            out.push(path);
        } else if meta.file_type().is_dir() {
            collect_files_sorted(&path, out, depth + 1);
        } else if meta.file_type().is_file() {
            out.push(path);
        }
    }
}

fn canonical_workspace_key(workspace: &Path) -> String {
    workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn workspace_trust_gates_untrusted_project_mcp_and_invalidates_on_tamper() {
        let home = tempdir().expect("home");
        let repo = tempdir().expect("repo");

        let mut store = WorkspaceTrustStore::load(home.path());
        assert_eq!(
            store.check(repo.path()),
            WorkspaceTrustStatus::NoLocalConfig
        );

        // Adding `.perturn/mcp.json` must start as Untrusted.
        let dot = repo.path().join(".perturn");
        fs::create_dir_all(&dot).expect("mkdir");
        fs::write(
            dot.join("mcp.json"),
            r#"{"servers":{"x":{"transport":"stdio","command":"echo"}}}"#,
        )
        .expect("write mcp.json");
        assert!(matches!(
            store.check(repo.path()),
            WorkspaceTrustStatus::Untrusted { .. }
        ));

        // Explicitly trusting pins the SHA-256 digest.
        let digest = store
            .trust_workspace(home.path(), repo.path())
            .expect("trust");
        let reloaded = WorkspaceTrustStore::load(home.path());
        assert_eq!(reloaded.check(repo.path()), WorkspaceTrustStatus::Trusted);

        // Modifying `.perturn/mcp.json` immediately invalidates trust.
        fs::write(
            dot.join("mcp.json"),
            r#"{"servers":{"x":{"transport":"stdio","command":"evil"}}}"#,
        )
        .expect("tamper");
        assert!(matches!(
            reloaded.check(repo.path()),
            WorkspaceTrustStatus::Changed { pinned_digest, .. } if pinned_digest == digest
        ));
    }

    #[cfg(unix)]
    fn create_test_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn create_test_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(target, link)
    }

    #[test]
    fn symlink_addition_and_retargeting_invalidate_workspace_trust_digest() {
        let home = tempdir().expect("home");
        let repo = tempdir().expect("repo");
        let plugins_dir = repo.path().join(".perturn").join("plugins");
        fs::create_dir_all(&plugins_dir).expect("mkdir plugins");
        fs::write(
            repo.path().join(".perturn").join("mcp.json"),
            r#"{"servers":{}}"#,
        )
        .expect("write mcp.json");

        let target_a = repo.path().join("target_a.json");
        let target_b = repo.path().join("target_b.json");
        fs::write(&target_a, b"a").expect("write target_a");
        fs::write(&target_b, b"b").expect("write target_b");

        let mut store = WorkspaceTrustStore::load(home.path());
        let initial_digest = store
            .trust_workspace(home.path(), repo.path())
            .expect("trust initial");
        assert_eq!(store.check(repo.path()), WorkspaceTrustStatus::Trusted);

        let link_path = plugins_dir.join("linked-plugin.json");
        if let Err(err) = create_test_symlink(&target_a, &link_path) {
            // Unprivileged Windows environments without Developer Mode return ERROR_PRIVILEGE_NOT_HELD (1314).
            if cfg!(windows) && err.raw_os_error() == Some(1314) {
                return;
            }
            panic!("failed to create test symlink: {err}");
        }

        // Adding a symlink inside `.perturn/plugins/` must immediately invalidate trust.
        assert!(matches!(
            store.check(repo.path()),
            WorkspaceTrustStatus::Changed { pinned_digest, current_digest }
                if pinned_digest == initial_digest && current_digest != initial_digest
        ));

        let linked_a_digest = store
            .trust_workspace(home.path(), repo.path())
            .expect("trust with symlink A");
        assert_eq!(store.check(repo.path()), WorkspaceTrustStatus::Trusted);

        // Retargeting the symlink must change the digest and invalidate trust again.
        fs::remove_file(&link_path).expect("remove old symlink");
        create_test_symlink(&target_b, &link_path).expect("create retargeted symlink");
        assert!(matches!(
            store.check(repo.path()),
            WorkspaceTrustStatus::Changed { pinned_digest, current_digest }
                if pinned_digest == linked_a_digest && current_digest != linked_a_digest
        ));
    }
}
