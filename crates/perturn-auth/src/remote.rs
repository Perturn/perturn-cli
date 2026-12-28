//! Interoperability with Perturn's `<router home>/remote.json` credential record.
//!
//! Keeps `perturn-cli` compatible with existing Perturn installations on the same
//! machine without breaking single-use refresh tokens.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Proactive refresh window: 24 hours before `key_expires_at_ms` (`REFRESH_AHEAD_MS`).
pub const REFRESH_AHEAD_MS: i64 = 24 * 3_600_000;

/// OS credential store backend recorded in `remote.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialStoreKind {
    Dpapi,
    Keychain,
    SecretService,
    File,
}

/// Choices recorded by `connect` that a refresh must preserve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteConnectChoices {
    pub harnesses: Vec<String>,
    pub digest_hooks: bool,
    pub scope: Option<String>,
}

/// Parsed `<router home>/remote.json` (or legacy `team.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRouter {
    pub url: String,
    pub key: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub joined_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token_store: Option<CredentialStoreKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_token_store: Option<CredentialStoreKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_token_expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_token_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect: Option<RemoteConnectChoices>,
}

impl RemoteRouter {
    /// Defensively parses `remote.json`, trimming trailing slashes on `url`.
    /// Returns `None` when malformed or missing required `url` / `key` fields.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parsed: Self = serde_json::from_str(text).ok()?;
        let trimmed_url = parsed.url.trim_end_matches('/').to_string();
        if trimmed_url.is_empty() || parsed.key.trim().is_empty() {
            return None;
        }
        parsed.url = trimmed_url;
        Some(parsed)
    }

    /// Reads `<router_home>/remote.json`, falling back to legacy `team.json`.
    pub fn read_from_dir(router_home: &Path) -> Option<Self> {
        for filename in ["remote.json", "team.json"] {
            let candidate = router_home.join(filename);
            if let Ok(text) = fs::read_to_string(&candidate) {
                return Self::parse(&text);
            }
        }
        None
    }

    /// Writes `<router_home>/remote.json` atomically (`0600` on Unix).
    pub fn write_to_dir(&self, router_home: &Path) -> Result<(), String> {
        let mut json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("serialize remote.json: {e}"))?;
        json.push('\n');
        crate::store::write_private_atomic(&router_home.join("remote.json"), &json)
    }

    /// Removes `remote.json` (and legacy `team.json`) from `<router_home>`.
    pub fn remove_from_dir(router_home: &Path) {
        let _ = fs::remove_file(router_home.join("remote.json"));
        let _ = fs::remove_file(router_home.join("team.json"));
    }

    /// Whether this credential can be refreshed (inline legacy token or OS credential store).
    pub fn has_refresh(&self) -> bool {
        self.refresh_token.as_deref().is_some_and(|t| !t.is_empty())
            || self.refresh_token_store.is_some()
    }

    /// True when the access key is within `REFRESH_AHEAD_MS` (24h) of expiry or already expired.
    pub fn should_refresh(&self, now_ms: i64) -> bool {
        if !self.has_refresh() {
            return false;
        }
        self.key_expires_at_ms
            .is_some_and(|exp| exp - now_ms <= REFRESH_AHEAD_MS)
    }

    /// True when the access key is already past its recorded expiry.
    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.key_expires_at_ms.is_some_and(|exp| exp <= now_ms)
    }

    /// Account identifier used in OS credential stores (`<userId>@<host>`).
    pub fn effective_refresh_account(&self) -> String {
        if let Some(acc) = &self.refresh_account
            && !acc.is_empty()
        {
            return acc.clone();
        }
        let host = extract_host(&self.url);
        let user = if self.user_id.is_empty() {
            "member"
        } else {
            &self.user_id
        };
        format!("{user}@{host}")
    }
}

fn extract_host(url: &str) -> &str {
    let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    without_scheme
        .split_once('/')
        .map_or(without_scheme, |(host, _)| host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_remote_json_and_trims_url() {
        let json = serde_json::json!({
            "url": "https://team.perturn.ai///",
            "key": format!("{}_{}", "amrt", "example_fixture"),
            "userId": "ada",
            "name": "Ada",
            "joinedAtMs": 1_700_000_000_000_i64,
            "refreshTokenStore": "dpapi",
            "keyExpiresAtMs": 1_700_100_000_000_i64
        })
        .to_string();
        let remote = RemoteRouter::parse(&json).expect("valid remote.json");
        assert_eq!(remote.url, "https://team.perturn.ai");
        assert!(remote.has_refresh());
        assert_eq!(remote.effective_refresh_account(), "ada@team.perturn.ai");
        assert!(!remote.should_refresh(1_700_000_000_000));
        assert!(remote.should_refresh(1_700_090_000_000));
    }

    #[test]
    fn rejects_empty_key_or_url() {
        let missing_url = serde_json::json!({
            "url": "",
            "key": format!("{}_{}", "amrt", "x")
        })
        .to_string();
        assert!(RemoteRouter::parse(&missing_url).is_none());
        assert!(RemoteRouter::parse(r#"{"url": "https://x", "key": ""}"#).is_none());
    }

    #[test]
    fn reads_legacy_team_json_fallback() {
        let dir = tempdir().expect("tempdir");
        let legacy = serde_json::json!({
            "url": "https://legacy.example",
            "key": format!("{}_{}", "amrt", "test")
        })
        .to_string();
        fs::write(dir.path().join("team.json"), legacy).expect("write team.json");
        let remote = RemoteRouter::read_from_dir(dir.path()).expect("read fallback");
        assert_eq!(remote.url, "https://legacy.example");
    }
}
