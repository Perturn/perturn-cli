//! Self-updater (`perturn update`) with GitHub Releases discovery and strict SHA-256 verification.
//!
//! Downloads release archives and `SHA256SUMS.txt` into a private temporary directory and verifies
//! the SHA-256 digest using `ring::digest::SHA256` before touching the current executable.

use std::cmp::Ordering;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use ring::digest::{SHA256, digest};
use serde_json::Value;
use uuid::Uuid;

/// Default GitHub `<owner>/<repo>` slug checked for Perturn CLI releases.
pub const DEFAULT_REPO_SLUG: &str = "perturn/perturn-cli";
/// Release checksum manifest filename expected alongside binary archives.
pub const CHECKSUMS_FILENAME: &str = "SHA256SUMS.txt";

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
        let manifest_text = manifest_resp
            .text()
            .await
            .map_err(|err| format!("failed to read {CHECKSUMS_FILENAME} body: {err}"))?;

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
        let archive_bytes = asset_resp
            .bytes()
            .await
            .map_err(|err| format!("failed to read release archive bytes: {err}"))?;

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
    if url.starts_with("https://")
        || url.starts_with("http://127.0.0.1")
        || url.starts_with("http://localhost")
    {
        Ok(())
    } else {
        Err(format!("refusing non-HTTPS release download URL: {url}"))
    }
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

fn create_private_temp_dir() -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("perturn-update-{}", Uuid::new_v4()));
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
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
}
