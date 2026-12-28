//! Self-updater (`perturn update`) with GitHub Releases discovery and strict SHA-256 verification.
//!
//! Downloads release archives and `SHA256SUMS.txt` into a private temporary directory and verifies
//! the SHA-256 digest using `ring::digest::SHA256` before touching the current executable.

use std::cmp::Ordering;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use ring::digest::{SHA256, digest};
use serde_json::Value;
use uuid::Uuid;

/// Default GitHub `<owner>/<repo>` slug checked for Perturn CLI releases.
pub const DEFAULT_REPO_SLUG: &str = "perturn/perturn-cli";
/// Release checksum manifest filename expected alongside binary archives.
pub const CHECKSUMS_FILENAME: &str = "SHA256SUMS.txt";
/// Maximum permitted size for `SHA256SUMS.txt` checksum manifests (256 KiB).
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
/// Maximum permitted size for downloaded release archives (256 MiB).
const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;

/// Supported prebuilt release targets for `perturn-cli`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReleaseTarget {
    X86_64WindowsMsvc,
    Aarch64AppleDarwin,
    X86_64AppleDarwin,
    X86_64LinuxGnu,
    Aarch64LinuxGnu,
}

impl ReleaseTarget {
    /// Detects the [`ReleaseTarget`] matching the compiled binary's OS and CPU architecture.
    pub fn current() -> Result<Self, String> {
        Self::from_os_arch(std::env::consts::OS, std::env::consts::ARCH)
    }

    /// Maps a Rust `OS` and `ARCH` pair (e.g. `"windows"`, `"x86_64"`) to a [`ReleaseTarget`].
    pub fn from_os_arch(os: &str, arch: &str) -> Result<Self, String> {
        match (os, arch) {
            ("windows", "x86_64") => Ok(Self::X86_64WindowsMsvc),
            ("macos", "aarch64") => Ok(Self::Aarch64AppleDarwin),
            ("macos", "x86_64") => Ok(Self::X86_64AppleDarwin),
            ("linux", "x86_64") => Ok(Self::X86_64LinuxGnu),
            ("linux", "aarch64") => Ok(Self::Aarch64LinuxGnu),
            _ => Err(format!(
                "unsupported platform for self-update: os={os}, arch={arch}"
            )),
        }
    }

    /// Returns the Rust target triple for this release target.
    #[allow(dead_code)]
    pub const fn triple(self) -> &'static str {
        match self {
            Self::X86_64WindowsMsvc => "x86_64-pc-windows-msvc",
            Self::Aarch64AppleDarwin => "aarch64-apple-darwin",
            Self::X86_64AppleDarwin => "x86_64-apple-darwin",
            Self::X86_64LinuxGnu => "x86_64-unknown-linux-gnu",
            Self::Aarch64LinuxGnu => "aarch64-unknown-linux-gnu",
        }
    }

    /// Returns the expected release archive filename (`perturn-<target>.zip` / `.tar.gz`).
    pub const fn archive_filename(self) -> &'static str {
        match self {
            Self::X86_64WindowsMsvc => "perturn-x86_64-pc-windows-msvc.zip",
            Self::Aarch64AppleDarwin => "perturn-aarch64-apple-darwin.tar.gz",
            Self::X86_64AppleDarwin => "perturn-x86_64-apple-darwin.tar.gz",
            Self::X86_64LinuxGnu => "perturn-x86_64-unknown-linux-gnu.tar.gz",
            Self::Aarch64LinuxGnu => "perturn-aarch64-unknown-linux-gnu.tar.gz",
        }
    }

    /// Returns `true` when the release archive uses ZIP format rather than `.tar.gz`.
    #[allow(dead_code)]
    pub const fn is_zip(self) -> bool {
        matches!(self, Self::X86_64WindowsMsvc)
    }
}

/// Result of querying GitHub Releases for a newer `perturn-cli` version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub asset_url: Option<String>,
    pub checksums_url: Option<String>,
}

/// Checks GitHub Releases (`https://api.github.com/repos/<repo_slug>/releases/latest`) for a
/// newer version matching the current platform's [`ReleaseTarget`].
pub async fn check_for_update(
    http: &reqwest::Client,
    repo_slug: Option<&str>,
) -> Result<UpdateCheckResult, String> {
    let target = ReleaseTarget::current()?;
    check_for_update_with_target(http, repo_slug, env!("CARGO_PKG_VERSION"), target).await
}

/// Checks GitHub Releases for an explicit `current_version` and [`ReleaseTarget`].
pub async fn check_for_update_with_target(
    http: &reqwest::Client,
    repo_slug: Option<&str>,
    current_version: &str,
    target: ReleaseTarget,
) -> Result<UpdateCheckResult, String> {
    let slug = repo_slug
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_REPO_SLUG);
    validate_repo_slug(slug)?;

    let url = format!("https://api.github.com/repos/{slug}/releases/latest");
    let user_agent = format!("perturn-cli/{}", env!("CARGO_PKG_VERSION"));

    let response = http
        .get(&url)
        .header(reqwest::header::USER_AGENT, user_agent)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|err| format!("failed to query GitHub releases at {url}: {err}"))?;

    if !response.status().is_success() {
        return Err(format!(
            "GitHub releases request failed with HTTP {}",
            response.status()
        ));
    }

    let payload: Value = response
        .json()
        .await
        .map_err(|err| format!("failed to parse GitHub releases JSON: {err}"))?;

    parse_release_payload(&payload, current_version, target)
}

fn parse_release_payload(
    payload: &Value,
    current_version: &str,
    target: ReleaseTarget,
) -> Result<UpdateCheckResult, String> {
    let tag = payload
        .get("tag_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "GitHub release payload missing `tag_name`".to_string())?;

    let latest_version = tag.trim_start_matches(['v', 'V']).to_string();
    let expected_archive = target.archive_filename();

    let mut asset_url = None;
    let mut checksums_url = None;

    if let Some(assets) = payload.get("assets").and_then(Value::as_array) {
        for asset in assets {
            let Some(name) = asset.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(download_url) = asset
                .get("browser_download_url")
                .and_then(Value::as_str)
                .filter(|u| !u.trim().is_empty())
            else {
                continue;
            };
            if name == expected_archive {
                asset_url = Some(download_url.to_string());
            } else if name == CHECKSUMS_FILENAME {
                checksums_url = Some(download_url.to_string());
            }
        }
    }

    let update_available = is_newer_version(current_version, &latest_version);

    Ok(UpdateCheckResult {
        current_version: current_version.trim_start_matches(['v', 'V']).to_string(),
        latest_version,
        update_available,
        asset_url,
        checksums_url,
    })
}

/// Downloads the release archive and `SHA256SUMS.txt` into a private temporary directory and
/// verifies the SHA-256 checksum BEFORE returning the verified archive path.
///
/// Never modifies or replaces the currently running executable.
pub async fn download_and_verify(
    http: &reqwest::Client,
    check: &UpdateCheckResult,
) -> Result<PathBuf, String> {
    let asset_url = check
        .asset_url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
        .ok_or_else(|| "release does not include a matching archive asset URL".to_string())?;
    let checksums_url = check
        .checksums_url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
        .ok_or_else(|| format!("release does not include {CHECKSUMS_FILENAME} URL"))?;

    validate_download_url(asset_url)?;
    validate_download_url(checksums_url)?;

    let archive_filename = filename_from_url(asset_url)
        .map(str::to_string)
        .or_else(|| {
            ReleaseTarget::current()
                .ok()
                .map(|t| t.archive_filename().to_string())
        })
        .ok_or_else(|| "unable to determine release archive filename".to_string())?;

    let staging_dir = create_private_temp_dir()?;
    let user_agent = format!("perturn-cli/{}", env!("CARGO_PKG_VERSION"));

    let download_result: Result<PathBuf, String> = async {
        let manifest_resp = http
            .get(checksums_url)
            .header(reqwest::header::USER_AGENT, &user_agent)
            .send()
            .await
            .map_err(|err| format!("failed to download {CHECKSUMS_FILENAME}: {err}"))?;
        if !manifest_resp.status().is_success() {
            return Err(format!(
                "downloading {CHECKSUMS_FILENAME} failed with HTTP {}",
                manifest_resp.status()
            ));
        }
        let manifest_bytes =
            read_bounded_response(manifest_resp, MAX_MANIFEST_BYTES, CHECKSUMS_FILENAME).await?;
        let manifest_text = String::from_utf8(manifest_bytes)
            .map_err(|err| format!("failed to decode {CHECKSUMS_FILENAME} as UTF-8: {err}"))?;

        let expected_hex =
            parse_sha256sums(&manifest_text, &archive_filename).ok_or_else(|| {
                format!("checksum entry for `{archive_filename}` not found in {CHECKSUMS_FILENAME}")
            })?;

        let asset_resp = http
            .get(asset_url)
            .header(reqwest::header::USER_AGENT, &user_agent)
            .send()
            .await
            .map_err(|err| format!("failed to download release archive: {err}"))?;
        if !asset_resp.status().is_success() {
            return Err(format!(
                "downloading release archive failed with HTTP {}",
                asset_resp.status()
            ));
        }
        let archive_bytes =
            read_bounded_response(asset_resp, MAX_ARCHIVE_BYTES, "release archive").await?;

        verify_sha256(&archive_bytes, &expected_hex)?;

        let archive_path = staging_dir.join(&archive_filename);
        fs::write(&archive_path, &archive_bytes)
            .map_err(|err| format!("failed to write verified archive: {err}"))?;
        Ok(archive_path)
    }
    .await;

    if download_result.is_err() {
        let _ = fs::remove_dir_all(&staging_dir);
    }

    download_result
}

/// Verifies `bytes` against `expected_hex` using `ring::digest::SHA256` and constant-time byte
/// comparison.
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), String> {
    let expected_bytes = decode_sha256_hex(expected_hex)?;
    let actual_digest = digest(&SHA256, bytes);

    if constant_time_eq(actual_digest.as_ref(), &expected_bytes) {
        Ok(())
    } else {
        let actual_hex = encode_hex(actual_digest.as_ref());
        Err(format!(
            "SHA-256 checksum mismatch: expected {}, got {actual_hex}",
            expected_hex.trim().to_ascii_lowercase()
        ))
    }
}

/// Computes the lowercase hex SHA-256 digest of `bytes` using `ring::digest::SHA256`.
#[allow(dead_code)]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let computed = digest(&SHA256, bytes);
    encode_hex(computed.as_ref())
}

/// Extracts the 64-character lowercase SHA-256 hex digest for `filename` from a `SHA256SUMS.txt`
/// manifest (`<hash>  <filename>` or `<hash> *<filename>`).
pub fn parse_sha256sums(manifest: &str, filename: &str) -> Option<String> {
    let target_name = Path::new(filename)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);

    for raw_line in manifest.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let hash = parts.next()?.trim();
        let rest = parts.next()?.trim();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let entry_path = rest.trim_start_matches('*').trim();
        let entry_name = Path::new(entry_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(entry_path);

        if entry_path == filename || entry_name == target_name {
            return Some(hash.to_ascii_lowercase());
        }
    }

    None
}

/// Compares two SemVer strings (with optional leading `v`/`V`), returning `true` iff `latest` is
/// strictly newer than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let (Some(cur), Some(lat)) = (SemVer::parse(current), SemVer::parse(latest)) else {
        return false;
    };
    lat > cur
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<String>,
}

impl SemVer {
    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().trim_start_matches(['v', 'V']);
        let without_build = trimmed.split('+').next()?;
        let (core, pre_part) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };

        let mut nums = core.split('.');
        let major = nums.next()?.parse::<u64>().ok()?;
        let minor = nums.next()?.parse::<u64>().ok()?;
        let patch = nums.next()?.parse::<u64>().ok()?;
        if nums.next().is_some() {
            return None;
        }

        let pre = match pre_part {
            Some(p) if !p.is_empty() => {
                let parts: Vec<String> = p.split('.').map(str::to_string).collect();
                if parts.iter().any(String::is_empty) {
                    return None;
                }
                parts
            }
            Some(_) => return None,
            None => Vec::new(),
        };

        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // Stable release is newer than a pre-release with the same major.minor.patch.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => compare_prerelease(&self.pre, &other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(a: &[String], b: &[String]) -> Ordering {
    for (left, right) in a.iter().zip(b.iter()) {
        let ord = match (left.parse::<u64>(), right.parse::<u64>()) {
            (Ok(l_num), Ok(r_num)) => l_num.cmp(&r_num),
            // Per SemVer 2.0.0: numeric identifiers always have lower precedence than non-numeric.
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => left.cmp(right),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn validate_repo_slug(slug: &str) -> Result<(), String> {
    let mut parts = slug.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!(
            "invalid GitHub repository slug `{slug}` (expected `owner/repo`)"
        ));
    };
    let valid_part = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if valid_part(owner) && valid_part(repo) {
        Ok(())
    } else {
        Err(format!("invalid GitHub repository slug `{slug}`"))
    }
}

fn validate_download_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|err| format!("invalid release download URL `{url}`: {err}"))?;
    match parsed.scheme() {
        "https" if parsed.host_str().is_some() => Ok(()),
        "http" => {
            let is_loopback = match parsed.host_str() {
                Some("localhost") => true,
                Some(host) => host
                    .parse::<std::net::Ipv4Addr>()
                    .is_ok_and(|ip| ip == std::net::Ipv4Addr::LOCALHOST),
                None => false,
            };
            if is_loopback {
                Ok(())
            } else {
                Err(format!("refusing non-HTTPS release download URL: {url}"))
            }
        }
        _ => Err(format!("refusing non-HTTPS release download URL: {url}")),
    }
}

async fn read_bounded_response(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let max_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if let Some(len) = resp.content_length()
        && len > max_u64
    {
        return Err(format!(
            "{label} exceeds maximum allowed size ({len} bytes > {max_bytes} bytes)"
        ));
    }

    let initial_cap = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(max_bytes).min(1024 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| format!("failed to read {label} bytes: {err}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "{label} exceeds maximum allowed size ({max_bytes} bytes)"
            ));
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(buf)
}

fn filename_from_url(url: &str) -> Option<&str> {
    let without_query = url.split(['?', '#']).next()?;
    let segment = without_query.rsplit('/').next()?;
    if segment.is_empty() || segment.contains("..") || segment.contains('\\') {
        return None;
    }
    Some(segment)
}

fn decode_sha256_hex(hex: &str) -> Result<[u8; 32], String> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 {
        return Err(format!(
            "invalid SHA-256 hex digest length: expected 64 hex chars, got {}",
            trimmed.len()
        ));
    }
    let bytes = trimmed.as_bytes();
    let mut out = [0u8; 32];
    for (idx, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_nibble(chunk[0])
            .ok_or_else(|| format!("invalid hex character in SHA-256 digest: {trimmed}"))?;
        let lo = hex_nibble(chunk[1])
            .ok_or_else(|| format!("invalid hex character in SHA-256 digest: {trimmed}"))?;
        out[idx] = (hi << 4) | lo;
    }
    Ok(out)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a
        .iter()
        .zip(b.iter())
        .fold(0u8, |acc, (&left, &right)| acc | (left ^ right));
    diff == 0
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Result of replacing the `perturn` executable in place from a verified release archive.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct AppliedUpdate {
    /// Path to the updated executable.
    pub binary_path: PathBuf,
    /// Optional backup path created during replacement (populated on Windows as `<exe>.old`).
    pub backup_path: Option<PathBuf>,
}

/// Extracts a SHA-256-verified release archive and replaces the currently running executable
/// (`std::env::current_exe()`) in place.
#[allow(dead_code)]
pub fn apply_update(archive_path: &Path) -> Result<AppliedUpdate, String> {
    let current_exe = std::env::current_exe()
        .map_err(|err| format!("failed to locate current executable: {err}"))?;
    apply_verified_archive(archive_path, &current_exe)
}

/// Extracts `perturn` (or `perturn.exe` on Windows) from a verified `.tar.gz` or `.zip` archive
/// into a private sibling temporary directory and safely replaces `current_exe`.
#[allow(dead_code)]
pub fn apply_verified_archive(
    archive_path: &Path,
    current_exe: &Path,
) -> Result<AppliedUpdate, String> {
    if !archive_path.is_file() {
        return Err(format!(
            "verified archive does not exist: {}",
            archive_path.display()
        ));
    }

    let extract_parent = archive_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(std::env::temp_dir, Path::to_path_buf);
    let extract_dir = create_private_dir_in(&extract_parent, "perturn-extract")?;
    let _guard = TempDirCleanup(extract_dir.clone());

    extract_archive(archive_path, &extract_dir)?;

    let binary_name = expected_binary_name();
    let extracted_bin = locate_extracted_binary(&extract_dir, binary_name)?;

    replace_binary_at(&extracted_bin, current_exe)
}

/// Safely replaces `target_exe` with `new_bin` using platform-appropriate swap semantics:
///
/// - **Unix**: copies `new_bin` to a sibling `.perturn-update-new.<uuid>` opened with
///   `create_new(true)` and mode `0755`, and atomically renames it over `target_exe`.
/// - **Windows**: stages `new_bin` alongside `target_exe`, renames an existing `target_exe` to
///   `<exe>.old`, moves the staged binary into `target_exe`, and rolls back `<exe>.old` to
///   `target_exe` if the move fails.
#[allow(dead_code)]
pub fn replace_binary_at(new_bin: &Path, target_exe: &Path) -> Result<AppliedUpdate, String> {
    let meta = fs::symlink_metadata(new_bin).map_err(|err| {
        format!(
            "failed to inspect extracted binary {}: {err}",
            new_bin.display()
        )
    })?;
    if !meta.is_file() {
        return Err(format!(
            "extracted binary path is not a regular file: {}",
            new_bin.display()
        ));
    }
    if meta.len() == 0 {
        return Err(format!("extracted binary is empty: {}", new_bin.display()));
    }

    let target_parent = target_exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            format!(
                "cannot determine parent directory for target executable: {}",
                target_exe.display()
            )
        })?;
    fs::create_dir_all(target_parent).map_err(|err| {
        format!(
            "failed to ensure target directory {}: {err}",
            target_parent.display()
        )
    })?;

    replace_binary_platform(new_bin, target_exe, target_parent)
}

#[cfg(unix)]
fn replace_binary_platform(
    new_bin: &Path,
    target_exe: &Path,
    target_parent: &Path,
) -> Result<AppliedUpdate, String> {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let staged_path = target_parent.join(format!(".perturn-update-new.{}", Uuid::new_v4()));
    let mut src = File::open(new_bin).map_err(|err| {
        format!(
            "failed to open extracted binary {}: {err}",
            new_bin.display()
        )
    })?;
    let mut dst = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(&staged_path)
        .map_err(|err| {
            format!(
                "failed to create staged binary at {}: {err}",
                staged_path.display()
            )
        })?;

    if let Err(err) = io::copy(&mut src, &mut dst) {
        drop(dst);
        let _ = fs::remove_file(&staged_path);
        return Err(format!(
            "failed to stage updated binary at {}: {err}",
            staged_path.display()
        ));
    }

    if let Err(err) = dst.set_permissions(fs::Permissions::from_mode(0o755)) {
        drop(dst);
        let _ = fs::remove_file(&staged_path);
        return Err(format!(
            "failed to mark updated binary executable at {}: {err}",
            staged_path.display()
        ));
    }
    drop(dst);

    if let Err(err) = fs::rename(&staged_path, target_exe) {
        let _ = fs::remove_file(&staged_path);
        return Err(format!(
            "failed to atomically replace {}: {err}",
            target_exe.display()
        ));
    }

    Ok(AppliedUpdate {
        binary_path: target_exe.to_path_buf(),
        backup_path: None,
    })
}

#[cfg(windows)]
fn replace_binary_platform(
    new_bin: &Path,
    target_exe: &Path,
    target_parent: &Path,
) -> Result<AppliedUpdate, String> {
    let staged_path = target_parent.join(format!(
        ".perturn-update-new.{}.{}.exe",
        std::process::id(),
        Uuid::new_v4()
    ));
    fs::copy(new_bin, &staged_path).map_err(|err| {
        format!(
            "failed to stage updated binary at {}: {err}",
            staged_path.display()
        )
    })?;

    let backup_path = if target_exe.exists() {
        let backup = backup_path_for(target_exe);
        if backup.exists() {
            let _ = fs::remove_file(&backup);
        }
        if let Err(err) = fs::rename(target_exe, &backup) {
            let _ = fs::remove_file(&staged_path);
            return Err(format!(
                "failed to back up current executable {} to {}: {err}",
                target_exe.display(),
                backup.display()
            ));
        }
        Some(backup)
    } else {
        None
    };

    if let Err(err) = fs::rename(&staged_path, target_exe) {
        let _ = fs::remove_file(&staged_path);
        if let Some(ref backup) = backup_path {
            let _ = fs::rename(backup, target_exe);
        }
        return Err(format!(
            "failed to move updated binary into {}: {err}",
            target_exe.display()
        ));
    }

    Ok(AppliedUpdate {
        binary_path: target_exe.to_path_buf(),
        backup_path,
    })
}

#[cfg(not(any(unix, windows)))]
fn replace_binary_platform(
    _new_bin: &Path,
    _target_exe: &Path,
    _target_parent: &Path,
) -> Result<AppliedUpdate, String> {
    Err("in-place binary replacement is not supported on this platform".to_string())
}

#[allow(dead_code)]
fn backup_path_for(target_exe: &Path) -> PathBuf {
    let mut os = OsString::from(target_exe.as_os_str());
    os.push(".old");
    PathBuf::from(os)
}

const fn expected_binary_name() -> &'static str {
    if cfg!(windows) {
        "perturn.exe"
    } else {
        "perturn"
    }
}

fn extract_archive(archive_path: &Path, extract_dir: &Path) -> Result<(), String> {
    let is_zip = archive_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));
    let is_tgz = archive_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tgz"));
    let is_tar_gz = archive_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gz"))
        && archive_path
            .file_stem()
            .and_then(|stem| Path::new(stem).extension())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tar"));

    if is_zip {
        extract_zip(archive_path, extract_dir)
    } else if is_tar_gz || is_tgz {
        extract_tar_gz(archive_path, extract_dir)
    } else {
        Err(format!(
            "unsupported release archive format: {}",
            archive_path.display()
        ))
    }
}

fn extract_tar_gz(archive_path: &Path, extract_dir: &Path) -> Result<(), String> {
    let output = Command::new("tar")
        .arg("-xzf")
        .arg(archive_path)
        .arg("-C")
        .arg(extract_dir)
        .output()
        .map_err(|err| format!("failed to invoke `tar` to extract update archive: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`tar -xzf` failed with status {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn extract_zip(archive_path: &Path, extract_dir: &Path) -> Result<(), String> {
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$ErrorActionPreference = 'Stop'; Add-Type -AssemblyName System.IO.Compression.FileSystem; [System.IO.Compression.ZipFile]::ExtractToDirectory($env:PERTURN_ARCHIVE_PATH, $env:PERTURN_EXTRACT_DIR)",
        ])
        .env_remove("PSModulePath")
        .env("PERTURN_ARCHIVE_PATH", archive_path)
        .env("PERTURN_EXTRACT_DIR", extract_dir)
        .output()
        .map_err(|err| format!("failed to invoke PowerShell ZipFile extraction: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "PowerShell ZipFile extraction failed with status {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn extract_zip(archive_path: &Path, extract_dir: &Path) -> Result<(), String> {
    let output = Command::new("unzip")
        .arg("-q")
        .arg("-o")
        .arg(archive_path)
        .arg("-d")
        .arg(extract_dir)
        .output()
        .map_err(|err| format!("failed to invoke `unzip` to extract update archive: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`unzip` failed with status {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

fn locate_extracted_binary(extract_dir: &Path, binary_name: &str) -> Result<PathBuf, String> {
    let direct = extract_dir.join(binary_name);
    if is_non_empty_regular_file(&direct) {
        return Ok(direct);
    }

    if let Ok(entries) = fs::read_dir(extract_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_dir()) {
                let nested = path.join(binary_name);
                if is_non_empty_regular_file(&nested) {
                    return Ok(nested);
                }
            }
        }
    }

    Err(format!(
        "extracted archive did not contain a non-empty `{binary_name}` binary"
    ))
}

fn is_non_empty_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

struct TempDirCleanup(PathBuf);

impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_private_temp_dir() -> Result<PathBuf, String> {
    create_private_dir_in(&std::env::temp_dir(), "perturn-update")
}

fn create_private_dir_in(parent: &Path, prefix: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(parent).map_err(|err| {
        format!(
            "failed to ensure staging parent directory {}: {err}",
            parent.display()
        )
    })?;
    let dir = parent.join(format!(".{prefix}-{}", Uuid::new_v4()));
    let mut builder = fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(&dir).map_err(|err| {
        format!(
            "failed to create staging directory {}: {err}",
            dir.display()
        )
    })?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_download_url_rejects_spoofed_localhost_and_non_https() {
        assert!(
            validate_download_url(
                "https://github.com/perturn/perturn-cli/releases/download/v0.3.0/perturn.tar.gz"
            )
            .is_ok()
        );
        assert!(validate_download_url("http://127.0.0.1:8080/x").is_ok());
        assert!(validate_download_url("http://localhost:8080/x").is_ok());

        for bad in [
            "http://localhost.attacker.com/x",
            "http://127.0.0.1.evil.com/x",
            "http://localhost@attacker.com/x",
            "http://127.0.0.1@attacker.com/x",
            "http://example.com/perturn.tar.gz",
            "ftp://github.com/perturn.tar.gz",
            "file:///tmp/perturn.tar.gz",
            "not-a-url",
        ] {
            assert!(
                validate_download_url(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn semver_comparison_handles_prefixes_and_prereleases() {
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("v0.1.0", "0.1.1"));
        assert!(is_newer_version("0.9.9", "1.0.0"));
        assert!(is_newer_version("0.2.0-rc.1", "0.2.0"));
        assert!(is_newer_version("0.2.0-rc.2", "0.2.0-rc.10"));

        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("v0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.2.0", "0.2.0-rc.1"));
        assert!(!is_newer_version("not-a-semver", "0.2.0"));
        assert!(!is_newer_version("0.1.0", "bad"));
    }

    #[test]
    fn maps_all_supported_release_targets() {
        assert_eq!(
            ReleaseTarget::from_os_arch("windows", "x86_64")
                .expect("win")
                .archive_filename(),
            "perturn-x86_64-pc-windows-msvc.zip"
        );
        assert_eq!(
            ReleaseTarget::from_os_arch("macos", "aarch64")
                .expect("mac arm")
                .archive_filename(),
            "perturn-aarch64-apple-darwin.tar.gz"
        );
        assert_eq!(
            ReleaseTarget::from_os_arch("macos", "x86_64")
                .expect("mac x64")
                .archive_filename(),
            "perturn-x86_64-apple-darwin.tar.gz"
        );
        assert_eq!(
            ReleaseTarget::from_os_arch("linux", "x86_64")
                .expect("linux x64")
                .archive_filename(),
            "perturn-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(
            ReleaseTarget::from_os_arch("linux", "aarch64")
                .expect("linux arm")
                .archive_filename(),
            "perturn-aarch64-unknown-linux-gnu.tar.gz"
        );
        assert!(ReleaseTarget::from_os_arch("freebsd", "x86_64").is_err());
    }

    #[test]
    fn parses_sha256sums_manifest_formats() {
        let win_hash = "a".repeat(64);
        let mac_hash = "B".repeat(64);
        let linux_hash = "0123456789abcdef".repeat(4);
        let manifest = format!(
            "# Perturn release checksums\n\
             {win_hash}  perturn-x86_64-pc-windows-msvc.zip\n\
             {mac_hash} *perturn-aarch64-apple-darwin.tar.gz\n\
             {linux_hash}  dist/perturn-x86_64-unknown-linux-gnu.tar.gz\n\
             not_a_hash  ignored.tar.gz\n"
        );

        assert_eq!(
            parse_sha256sums(&manifest, "perturn-x86_64-pc-windows-msvc.zip").as_deref(),
            Some(win_hash.as_str())
        );
        assert_eq!(
            parse_sha256sums(&manifest, "perturn-aarch64-apple-darwin.tar.gz").as_deref(),
            Some("b".repeat(64).as_str())
        );
        assert_eq!(
            parse_sha256sums(&manifest, "perturn-x86_64-unknown-linux-gnu.tar.gz").as_deref(),
            Some(linux_hash.as_str())
        );
        assert!(parse_sha256sums(&manifest, "missing.tar.gz").is_none());
    }

    #[test]
    fn verifies_valid_and_rejects_tampered_sha256_bytes() {
        // Known NIST SHA-256 vector for empty input.
        let empty_expected = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert!(verify_sha256(b"", empty_expected).is_ok());
        assert!(verify_sha256(b"", &empty_expected.to_uppercase()).is_ok());

        let payload = b"perturn-release-binary-bytes";
        let expected = sha256_hex(payload);
        assert!(verify_sha256(payload, &expected).is_ok());

        let mut tampered = payload.to_vec();
        tampered[0] ^= 0x01;
        let err = verify_sha256(&tampered, &expected).expect_err("tampered bytes must fail");
        assert!(err.contains("mismatch"));

        assert!(verify_sha256(payload, "short-hex").is_err());
        assert!(verify_sha256(payload, &"z".repeat(64)).is_err());
    }

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("perturn-test-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).expect("create test tempdir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn replace_binary_at_swaps_existing_executable_safely() {
        let dir = TestTempDir::new("replace-existing");
        let bin_name = expected_binary_name();
        let target_exe = dir.path().join("bin").join(bin_name);
        fs::create_dir_all(target_exe.parent().expect("parent")).expect("mkdir bin");
        fs::write(&target_exe, b"old-perturn-binary-v0.1.0").expect("write old binary");

        let staged_new = dir.path().join("extracted").join(bin_name);
        fs::create_dir_all(staged_new.parent().expect("parent")).expect("mkdir extracted");
        fs::write(&staged_new, b"new-perturn-binary-v0.2.0").expect("write new binary");

        let applied = replace_binary_at(&staged_new, &target_exe).expect("replace binary");
        assert_eq!(applied.binary_path, target_exe);
        assert_eq!(
            fs::read(&target_exe).expect("read updated binary"),
            b"new-perturn-binary-v0.2.0"
        );

        #[cfg(windows)]
        {
            let expected_backup = backup_path_for(&target_exe);
            assert_eq!(
                applied.backup_path.as_deref(),
                Some(expected_backup.as_path())
            );
            assert_eq!(
                fs::read(&expected_backup).expect("read backup binary"),
                b"old-perturn-binary-v0.1.0"
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert!(applied.backup_path.is_none());
            let mode = fs::metadata(&target_exe)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    #[test]
    fn replace_binary_at_installs_fresh_when_target_absent() {
        let dir = TestTempDir::new("replace-fresh");
        let bin_name = expected_binary_name();
        let target_exe = dir.path().join("fresh-bin").join(bin_name);
        let staged_new = dir.path().join(bin_name);
        fs::write(&staged_new, b"fresh-perturn-binary").expect("write new binary");

        let applied = replace_binary_at(&staged_new, &target_exe).expect("install fresh binary");
        assert_eq!(applied.binary_path, target_exe);
        assert!(applied.backup_path.is_none());
        assert_eq!(
            fs::read(&target_exe).expect("read installed binary"),
            b"fresh-perturn-binary"
        );
    }

    #[test]
    fn replace_binary_at_rejects_empty_or_missing_source() {
        let dir = TestTempDir::new("replace-invalid");
        let bin_name = expected_binary_name();
        let target_exe = dir.path().join(bin_name);
        fs::write(&target_exe, b"original-binary").expect("write original");

        let empty_src = dir.path().join("empty.bin");
        fs::write(&empty_src, b"").expect("write empty");
        let err = replace_binary_at(&empty_src, &target_exe).expect_err("empty must fail");
        assert!(err.contains("empty"));
        assert_eq!(
            fs::read(&target_exe).expect("original intact"),
            b"original-binary"
        );

        let missing_src = dir.path().join("does-not-exist.bin");
        assert!(replace_binary_at(&missing_src, &target_exe).is_err());
        assert_eq!(
            fs::read(&target_exe).expect("original still intact"),
            b"original-binary"
        );
    }

    #[test]
    fn apply_verified_archive_extracts_and_replaces_binary() {
        let dir = TestTempDir::new("apply-archive");
        let bin_name = expected_binary_name();
        let payload_dir = dir.path().join("payload");
        fs::create_dir_all(&payload_dir).expect("mkdir payload");
        fs::write(payload_dir.join(bin_name), b"archived-perturn-v0.2.0").expect("write payload");

        let target_exe = dir.path().join("install").join(bin_name);
        fs::create_dir_all(target_exe.parent().expect("parent")).expect("mkdir install");
        fs::write(&target_exe, b"previous-perturn-v0.1.0").expect("write target");

        let archive_path = create_test_archive(&payload_dir, dir.path());

        let applied =
            apply_verified_archive(&archive_path, &target_exe).expect("apply verified archive");
        assert_eq!(applied.binary_path, target_exe);
        assert_eq!(
            fs::read(&target_exe).expect("read replaced exe"),
            b"archived-perturn-v0.2.0"
        );

        // Verify temporary sibling extraction directory was cleaned up.
        let leftover_extract_dirs: Vec<_> = fs::read_dir(dir.path())
            .expect("read_dir")
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".perturn-extract-")
            })
            .collect();
        assert!(
            leftover_extract_dirs.is_empty(),
            "temporary extraction directory was not cleaned up"
        );
    }

    #[test]
    fn apply_verified_archive_rejects_archive_missing_binary() {
        let dir = TestTempDir::new("apply-missing-bin");
        let payload_dir = dir.path().join("payload");
        fs::create_dir_all(&payload_dir).expect("mkdir payload");
        fs::write(payload_dir.join("README.md"), b"not a binary").expect("write readme");

        let bin_name = expected_binary_name();
        let target_exe = dir.path().join("install").join(bin_name);
        fs::create_dir_all(target_exe.parent().expect("parent")).expect("mkdir install");
        fs::write(&target_exe, b"keep-existing-binary").expect("write target");

        let archive_path = create_test_archive(&payload_dir, dir.path());

        let err = apply_verified_archive(&archive_path, &target_exe)
            .expect_err("archive without binary must fail");
        assert!(err.contains(bin_name));
        assert_eq!(
            fs::read(&target_exe).expect("target must remain untouched"),
            b"keep-existing-binary"
        );
    }

    #[cfg(windows)]
    fn create_test_archive(payload_dir: &Path, out_dir: &Path) -> PathBuf {
        let archive_path = out_dir.join("perturn-x86_64-pc-windows-msvc.zip");
        let output = Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$ErrorActionPreference = 'Stop'; Add-Type -AssemblyName System.IO.Compression.FileSystem; [System.IO.Compression.ZipFile]::CreateFromDirectory($env:PERTURN_TEST_SRC, $env:PERTURN_TEST_DST)",
            ])
            .env_remove("PSModulePath")
            .env("PERTURN_TEST_SRC", payload_dir)
            .env("PERTURN_TEST_DST", &archive_path)
            .output()
            .expect("invoke ZipFile::CreateFromDirectory");
        assert!(
            output.status.success(),
            "ZipFile::CreateFromDirectory failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        archive_path
    }

    #[cfg(not(windows))]
    fn create_test_archive(payload_dir: &Path, out_dir: &Path) -> PathBuf {
        let archive_path = out_dir.join("perturn-x86_64-unknown-linux-gnu.tar.gz");
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&archive_path)
            .arg("-C")
            .arg(payload_dir)
            .arg(".")
            .status()
            .expect("invoke tar");
        assert!(status.success(), "tar -czf failed");
        archive_path
    }
}
