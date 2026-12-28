//! Turn checkpoints and `/rewind` file restoration with content-addressed deduplicated blobs.
//!
//! Snapshots are persisted under `<home_dir>/checkpoints/<session_id>/`:
//! - `checkpoints.json`: ordered list of [`CheckpointRecord`] metadata written atomically with
//!   owner-only permissions via [`perturn_auth::write_private_atomic`].
//! - `blobs/<sha256>`: deduplicated raw file snapshots keyed by lowercase hex SHA-256 digest.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use chrono::Utc;
use perturn_auth::{ensure_private_dir, write_private_atomic};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Snapshot metadata for a single workspace file captured before mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshot {
    pub rel_path: String,
    pub existed: bool,
    pub blob_sha256: Option<String>,
}

/// One recorded checkpoint prior to file mutation(s) during a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub id: String,
    pub turn_index: usize,
    pub label: String,
    pub created_at_ms: i64,
    pub message_count: usize,
    pub files: Vec<FileSnapshot>,
}

/// Summary of filesystem changes performed by [`CheckpointManager::rewind_files`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindReport {
    pub checkpoint_id: String,
    pub turn_index: usize,
    pub message_count: usize,
    pub restored_files: Vec<String>,
    pub removed_files: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CheckpointManifest {
    #[serde(default)]
    checkpoints: Vec<CheckpointRecord>,
}

/// Manages file snapshots and `/rewind` restoration for a single agent session.
#[derive(Debug, Clone)]
pub struct CheckpointManager {
    session_dir: PathBuf,
    blobs_dir: PathBuf,
}

impl CheckpointManager {
    /// Creates a manager rooted at `<home_dir>/checkpoints/<session_id>/`.
    pub fn new(home_dir: &Path, session_id: &str) -> Self {
        let safe_id = sanitize_session_id(session_id);
        let session_dir = home_dir.join("checkpoints").join(safe_id);
        let blobs_dir = session_dir.join("blobs");
        Self {
            session_dir,
            blobs_dir,
        }
    }

    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    pub fn blobs_dir(&self) -> &Path {
        &self.blobs_dir
    }

    fn manifest_path(&self) -> PathBuf {
        self.session_dir.join("checkpoints.json")
    }

    /// Captures the exact pre-edit state of `paths` inside `workspace` and persists a new
    /// [`CheckpointRecord`]. Every path is validated to stay within `workspace`.
    pub fn record_before_edit<P: AsRef<Path>>(
        &self,
        turn_index: usize,
        label: impl Into<String>,
        message_count: usize,
        workspace: &Path,
        paths: &[P],
    ) -> Result<CheckpointRecord, String> {
        let canonical_ws = workspace
            .canonicalize()
            .map_err(|e| format!("canonicalize workspace {}: {e}", workspace.display()))?;
        ensure_private_dir(&self.blobs_dir)?;

        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for raw_path in paths {
            let (abs, rel) = resolve_inside_workspace(&canonical_ws, raw_path.as_ref())?;
            if !seen.insert(rel.clone()) {
                continue;
            }
            if abs.is_file() {
                let bytes = fs::read(&abs)
                    .map_err(|e| format!("read {} for checkpoint: {e}", abs.display()))?;
                let digest = sha256_hex(&bytes);
                self.store_blob(&digest, &bytes)?;
                files.push(FileSnapshot {
                    rel_path: rel,
                    existed: true,
                    blob_sha256: Some(digest),
                });
            } else {
                files.push(FileSnapshot {
                    rel_path: rel,
                    existed: false,
                    blob_sha256: None,
                });
            }
        }

        let short_id = Uuid::new_v4().simple().to_string();
        let record = CheckpointRecord {
            id: format!("cp-{turn_index}-{}", &short_id[..8]),
            turn_index,
            label: label.into(),
            created_at_ms: Utc::now().timestamp_millis(),
            message_count,
            files,
        };

        let mut manifest = self.load_manifest();
        manifest.checkpoints.push(record.clone());
        self.save_manifest(&manifest)?;
        Ok(record)
    }

    /// Lists all recorded checkpoints for this session in chronological order.
    pub fn list_checkpoints(&self) -> Vec<CheckpointRecord> {
        self.load_manifest().checkpoints
    }

    /// Rewinds workspace files back to the state recorded at `checkpoint_id`.
    ///
    /// Applies the earliest snapshot for every file touched at or after `checkpoint_id`:
    /// files that existed at that point are restored from content-addressed blobs, and files
    /// that did not exist at that point are removed. Every path is validated to stay inside
    /// `workspace`.
    pub fn rewind_files(
        &self,
        checkpoint_id: &str,
        workspace: &Path,
    ) -> Result<RewindReport, String> {
        let canonical_ws = workspace
            .canonicalize()
            .map_err(|e| format!("canonicalize workspace {}: {e}", workspace.display()))?;
        let manifest = self.load_manifest();
        let Some(target_idx) = manifest
            .checkpoints
            .iter()
            .position(|cp| cp.id == checkpoint_id)
        else {
            return Err(format!("checkpoint '{checkpoint_id}' not found"));
        };
        let target = &manifest.checkpoints[target_idx];

        // Collect the earliest snapshot per path from `target_idx` onward so files created
        // or modified in subsequent checkpoints are also rolled back cleanly.
        let mut earliest_by_path: BTreeMap<String, &FileSnapshot> = BTreeMap::new();
        for cp in &manifest.checkpoints[target_idx..] {
            for snap in &cp.files {
                earliest_by_path
                    .entry(snap.rel_path.clone())
                    .or_insert(snap);
            }
        }

        let mut restored_files = Vec::new();
        let mut removed_files = Vec::new();

        for (rel_path, snap) in earliest_by_path {
            let (abs, clean_rel) = resolve_relative_inside_workspace(&canonical_ws, &rel_path)?;
            if snap.existed {
                let sha = snap.blob_sha256.as_deref().ok_or_else(|| {
                    format!("checkpoint '{checkpoint_id}' missing blob hash for '{clean_rel}'")
                })?;
                let bytes = self.load_blob(sha)?;
                if let Some(parent) = abs.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("create parent dir for {}: {e}", abs.display()))?;
                }
                fs::write(&abs, &bytes).map_err(|e| format!("restore {}: {e}", abs.display()))?;
                restored_files.push(clean_rel);
            } else if abs.exists() {
                if abs.is_file() {
                    fs::remove_file(&abs).map_err(|e| format!("remove {}: {e}", abs.display()))?;
                    removed_files.push(clean_rel);
                } else {
                    return Err(format!(
                        "refusing to remove non-file path during rewind: '{clean_rel}'"
                    ));
                }
            }
        }

        Ok(RewindReport {
            checkpoint_id: target.id.clone(),
            turn_index: target.turn_index,
            message_count: target.message_count,
            restored_files,
            removed_files,
        })
    }

    fn load_manifest(&self) -> CheckpointManifest {
        let Ok(raw) = fs::read_to_string(self.manifest_path()) else {
            return CheckpointManifest::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn save_manifest(&self, manifest: &CheckpointManifest) -> Result<(), String> {
        let body = serde_json::to_string_pretty(manifest)
            .map_err(|e| format!("serialize checkpoints manifest: {e}"))?;
        write_private_atomic(&self.manifest_path(), &format!("{body}\n"))
    }

    fn store_blob(&self, sha256: &str, bytes: &[u8]) -> Result<(), String> {
        validate_sha256_hex(sha256)?;
        let path = self.blobs_dir.join(sha256);
        if path.is_file() {
            return Ok(());
        }
        write_private_bytes_atomic(&path, bytes)
    }

    fn load_blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        validate_sha256_hex(sha256)?;
        let path = self.blobs_dir.join(sha256);
        fs::read(&path).map_err(|e| format!("read checkpoint blob {sha256}: {e}"))
    }
}

fn sanitize_session_id(session_id: &str) -> String {
    let cleaned: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "default".to_string()
    } else {
        cleaned
    }
}

fn validate_sha256_hex(digest: &str) -> Result<(), String> {
    if digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!("invalid SHA-256 blob digest '{digest}'"))
    }
}

fn resolve_inside_workspace(canonical_ws: &Path, raw: &Path) -> Result<(PathBuf, String), String> {
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        canonical_ws.join(raw)
    };
    let normalized = normalize_lexically(&joined);
    let resolved = canonicalize_with_missing_tail(&normalized)?;
    if !resolved.starts_with(canonical_ws) {
        return Err(format!(
            "path '{}' escapes workspace '{}'",
            raw.display(),
            canonical_ws.display()
        ));
    }
    let rel = resolved
        .strip_prefix(canonical_ws)
        .map_err(|_| format!("path '{}' is not relative to workspace", raw.display()))?
        .to_string_lossy()
        .replace('\\', "/");
    if rel.is_empty() {
        return Err("checkpoint file path must not be workspace root".to_string());
    }
    Ok((resolved, rel))
}

fn resolve_relative_inside_workspace(
    canonical_ws: &Path,
    rel_path: &str,
) -> Result<(PathBuf, String), String> {
    let p = Path::new(rel_path);
    if p.is_absolute() {
        return Err(format!(
            "checkpoint path '{rel_path}' must be relative to workspace"
        ));
    }
    for comp in p.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(format!(
                "checkpoint path '{rel_path}' contains disallowed path traversal"
            ));
        }
    }
    resolve_inside_workspace(canonical_ws, p)
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_with_missing_tail(path: &Path) -> Result<PathBuf, String> {
    if path.exists() {
        return path
            .canonicalize()
            .map_err(|e| format!("canonicalize {}: {e}", path.display()));
    }
    let mut ancestor = path;
    let mut suffix = Vec::new();
    while !ancestor.exists() {
        let Some(name) = ancestor.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            break;
        };
        ancestor = parent;
    }
    let mut base = ancestor
        .canonicalize()
        .unwrap_or_else(|_| ancestor.to_path_buf());
    for part in suffix.into_iter().rev() {
        base.push(part);
    }
    Ok(base)
}

fn write_private_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", Uuid::new_v4().simple()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("open {}: {e}", tmp.display()))?;
        f.write_all(bytes)
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    }
    #[cfg(not(unix))]
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("open {}: {e}", tmp.display()))?;
        f.write_all(bytes)
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    }
    if let Err(err) = fs::rename(&tmp, path) {
        if path.is_file() {
            // Another writer already committed the same content-addressed blob.
            let _ = fs::remove_file(&tmp);
            return Ok(());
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

/// Pure-Rust FIPS 180-4 SHA-256 returning lowercase 64-character hex digest.
#[allow(clippy::many_single_char_names, clippy::too_many_lines)]
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = u64::try_from(data.len())
        .unwrap_or(u64::MAX)
        .wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, &word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for (k, word) in K.into_iter().zip(w) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn checkpoint_create_edit_new_file_and_rewind() {
        let home = tempdir().expect("home");
        let ws = tempdir().expect("workspace");
        let existing = ws.path().join("src/lib.rs");
        fs::create_dir_all(existing.parent().expect("parent")).expect("mkdir");
        fs::write(&existing, "pub fn answer() -> u32 { 42 }\n").expect("seed file");

        let mgr = CheckpointManager::new(home.path(), "sess-001");

        // Turn 1: checkpoint before editing `src/lib.rs`.
        let cp1 = mgr
            .record_before_edit(1, "edit lib.rs", 2, ws.path(), &["src/lib.rs"])
            .expect("cp1");
        assert_eq!(cp1.files.len(), 1);
        assert!(cp1.files[0].existed);
        let blob_hash = cp1.files[0].blob_sha256.clone().expect("blob hash");
        assert!(mgr.blobs_dir().join(&blob_hash).is_file());

        // Apply edit to `src/lib.rs`.
        fs::write(&existing, "pub fn answer() -> u32 { 99 }\n").expect("edit file");

        // Turn 2: checkpoint before creating a new file `src/extra.rs` and editing `src/lib.rs` again.
        let cp2 = mgr
            .record_before_edit(
                2,
                "create extra.rs",
                4,
                ws.path(),
                &["src/extra.rs", "src/lib.rs"],
            )
            .expect("cp2");
        assert_eq!(cp2.files.len(), 2);
        assert!(!cp2.files[0].existed);
        assert!(cp2.files[0].blob_sha256.is_none());

        // Create `src/extra.rs` and mutate `src/lib.rs` again.
        let created = ws.path().join("src/extra.rs");
        fs::write(&created, "// brand new file\n").expect("create extra");
        fs::write(&existing, "pub fn answer() -> u32 { 100 }\n").expect("edit again");

        assert_eq!(mgr.list_checkpoints().len(), 2);

        // Rewind to cp1: must restore original `src/lib.rs` AND remove `src/extra.rs`!
        let report = mgr.rewind_files(&cp1.id, ws.path()).expect("rewind");
        assert_eq!(report.checkpoint_id, cp1.id);
        assert_eq!(report.turn_index, 1);
        assert_eq!(report.message_count, 2);
        assert_eq!(report.restored_files, vec!["src/lib.rs".to_string()]);
        assert_eq!(report.removed_files, vec!["src/extra.rs".to_string()]);
        assert_eq!(
            fs::read_to_string(&existing).expect("read restored"),
            "pub fn answer() -> u32 { 42 }\n"
        );
        assert!(!created.exists());
    }

    #[test]
    fn checkpoint_deduplicates_identical_blobs_and_blocks_escape() {
        let home = tempdir().expect("home");
        let ws = tempdir().expect("workspace");
        fs::write(ws.path().join("a.txt"), "identical content").expect("a");
        fs::write(ws.path().join("b.txt"), "identical content").expect("b");

        let mgr = CheckpointManager::new(home.path(), "sess-dedup");
        let cp = mgr
            .record_before_edit(1, "dedup", 1, ws.path(), &["a.txt", "b.txt"])
            .expect("cp");
        assert_eq!(cp.files[0].blob_sha256, cp.files[1].blob_sha256);

        let blob_count = fs::read_dir(mgr.blobs_dir()).expect("blobs dir").count();
        assert_eq!(blob_count, 1);

        let escape_err = mgr
            .record_before_edit(2, "escape", 2, ws.path(), &["../outside.txt"])
            .expect_err("escape must fail");
        assert!(escape_err.contains("escapes workspace"));
    }
}
