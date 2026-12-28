//! Perturn Team authentication, browser sign-in, setup-token exchange, fail-closed
//! provider policy (`GET /me/harness`), and single-use key rotation (`POST /auth/refresh`).

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use url::Url;

use crate::lock::FileLockGuard;
use crate::remote::RemoteRouter;
use crate::store::{SecretSlot, SecretStore};

/// Default Perturn cloud URL when signing in without `--url` and no existing `remote.json`.
pub const DEFAULT_TEAM_URL: &str = "https://app.perturn.ai";

/// Renew the 1-year `amrctx_` context token when within 30 days of expiry.
pub const CONTEXT_TOKEN_RENEW_AHEAD_MS: i64 = 30 * 24 * 3_600_000;

/// Maximum consecutive transient network/5xx errors while polling browser authorization.
pub const POLL_MAX_FAILURES: usize = 6;

/// Maximum total wait for browser authorization regardless of clock skew.
pub const SIGN_IN_MAX_MS: i64 = 30 * 60_000;

/// Stale threshold for `<router home>/refresh.lock`.
pub const REFRESH_LOCK_STALE: Duration = Duration::from_secs(120);

/// Default maximum wait for another process holding `refresh.lock`.
pub const REFRESH_LOCK_WAIT: Duration = Duration::from_secs(15);

#[derive(Debug, Error)]
pub enum AuthError {
    #[error(
        "this machine is not connected to a Perturn team; run `perturn login` or `perturn connect`"
    )]
    NotConnected,
    #[error(
        "no refresh token available in remote.json or OS credential store; run `perturn login`"
    )]
    NoRefreshToken,
    #[error("another process is refreshing the key and did not finish in time; try again")]
    RefreshBusy,
    #[error(
        "refresh token was already used (possible theft); every credential for this device was revoked — run `perturn login`"
    )]
    RefreshReused,
    #[error("refresh token expired; run `perturn login`")]
    RefreshExpired,
    #[error("device credentials were revoked or invalid ({code}): {message}")]
    RefreshRefused { code: String, message: String },
    #[error("this user account is disabled: {0}")]
    UserDisabled(String),
    #[error("setup token was refused (expired or already used); mint a new one in the portal")]
    SetupTokenRefused,
    #[error("the sign-in was refused in the portal")]
    AccessDenied,
    #[error("the sign-in expired before approval; run `perturn login` again")]
    SignInExpired,
    #[error(
        "this team does not offer browser sign-in; use `perturn connect --url <team> --setup-token <token>`"
    )]
    BrowserSignInUnsupported,
    #[error("network error contacting team: {0}")]
    Network(String),
    #[error("team server answered HTTP {status}: {message}")]
    Http { status: u16, message: String },
    #[error("malformed response from team server: {0}")]
    Protocol(String),
    #[error("credential storage error: {0}")]
    Storage(String),
}

impl AuthError {
    /// Machine-readable error code for `--json` NDJSON output.
    pub const fn json_code(&self) -> &'static str {
        match self {
            Self::AccessDenied => "denied",
            Self::SignInExpired => "expired",
            Self::BrowserSignInUnsupported => "unsupported",
            Self::Network(_) => "network",
            _ => "failed",
        }
    }

    /// True when the error is transient (network hiccup or 5xx/429) rather than a permanent refusal.
    pub const fn is_transient(&self) -> bool {
        match self {
            Self::Network(_) | Self::RefreshBusy => true,
            Self::Http { status, .. } => *status >= 500 || *status == 429,
            _ => false,
        }
    }
}

/// Credential bundle returned by `/setup/exchange` and `/setup/authorize/token` on success.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuedCredential {
    pub key: String,
    #[serde(default)]
    pub refresh_token: String,
    pub key_expires_at_ms: Option<i64>,
    pub refresh_expires_at_ms: Option<i64>,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub name: String,
    pub context_token: Option<String>,
    pub context_token_expires_at_ms: Option<i64>,
    pub context_token_id: Option<String>,
}

/// Response of `POST /setup/authorize`.
/// `device_code` MUST remain in memory only — never print, log, or persist it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceAuthorization {
    pub device_code: String,
    pub user_code: String,
    pub verification_url: String,
    pub expires_at_ms: i64,
    pub interval_ms: u64,
    pub clock_skew_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpAuthKind {
    ContextToken,
    MemberKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupInfo {
    pub mcp: bool,
    pub mcp_auth: McpAuthKind,
}

/// Fail-closed direct provider policy parsed from `GET /me/harness`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectProvidersPolicy {
    /// Whether providers other than `perturn` may be used.
    pub allowed: bool,
    /// `None` means any provider (only when `allowed == true`); `Some(list)` is an allowlist.
    pub providers: Option<Vec<String>>,
    /// Source reason for clear refusal messages.
    pub source: PolicySource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicySource {
    Team,
    Unreachable,
    OlderTeam,
    Unreadable,
}

impl DirectProvidersPolicy {
    pub const fn team_only(source: PolicySource) -> Self {
        Self {
            allowed: false,
            providers: None,
            source,
        }
    }

    pub fn is_provider_allowed(&self, provider: &str) -> bool {
        if provider.eq_ignore_ascii_case("perturn") {
            return true;
        }
        if !self.allowed {
            return false;
        }
        match &self.providers {
            None => true,
            Some(list) => list.iter().any(|p| p.eq_ignore_ascii_case(provider)),
        }
    }
}

/// Result of a locked credential refresh (`refresh_credential_locked`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshedCredential {
    pub remote: RemoteRouter,
    /// True when another process completed the trade while we waited for `refresh.lock`.
    pub reused: bool,
}

/// Builds a hardened HTTP client for team auth calls.
pub fn build_http_client() -> Result<Client, AuthError> {
    Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(format!("perturn-cli/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| AuthError::Network(e.to_string()))
}

/// Strips credential-like strings (`amr*_...`, `Bearer ...`, 32+ char unbroken tokens) from logs.
pub fn scrub_secrets(text: &str) -> String {
    let mut words = Vec::new();
    let mut redact_next = false;
    for token in text.split_whitespace() {
        if redact_next {
            words.push("[redacted]");
            redact_next = false;
            continue;
        }
        if token.eq_ignore_ascii_case("bearer") {
            words.push("Bearer");
            redact_next = true;
            continue;
        }
        if looks_like_secret(token) {
            words.push("[redacted]");
        } else {
            words.push(token);
        }
    }
    let joined = words.join(" ");
    if joined.chars().count() > 280 {
        let prefix: String = joined.chars().take(277).collect();
        format!("{prefix}...")
    } else {
        joined
    }
}

fn looks_like_secret(token: &str) -> bool {
    let clean = token.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | ']'));
    if clean.starts_with("amr") && clean.contains('_') && clean.len() >= 10 {
        return true;
    }
    clean.len() >= 32
        && clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'/' | b'='))
}

/// Maps current OS to the exact value `POST /setup/authorize` expects.
pub const fn current_signin_os() -> &'static str {
    #[cfg(windows)]
    {
        "windows"
    }
    #[cfg(target_os = "macos")]
    {
        "macos"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "linux"
    }
}

/// Trades a one-time `amrs_` setup token at `POST /setup/exchange`.
pub async fn exchange_setup_token(
    http: &Client,
    team_url: &str,
    token: &str,
    device: &str,
) -> Result<IssuedCredential, AuthError> {
    let base = team_url.trim_end_matches('/');
    let res = http
        .post(format!("{base}/setup/exchange"))
        .json(&json!({ "token": token, "device": device }))
        .send()
        .await
        .map_err(|e| AuthError::Network(scrub_secrets(&e.to_string())))?;

    let status = res.status().as_u16();
    if status == 401 {
        return Err(AuthError::SetupTokenRefused);
    }
    if !res.status().is_success() {
        let msg = extract_error_message(res).await;
        return Err(AuthError::Http {
            status,
            message: msg,
        });
    }
    let issued: IssuedCredential = res
        .json()
        .await
        .map_err(|e| AuthError::Protocol(format!("invalid setup exchange JSON: {e}")))?;
    if issued.key.is_empty() {
        return Err(AuthError::Protocol(
            "setup exchange returned an empty key".to_string(),
        ));
    }
    Ok(issued)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthorizeBody {
    device_code: String,
    user_code: String,
    verification_url: String,
    expires_at_ms: Option<i64>,
    interval_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InfoBody {
    #[serde(default)]
    mcp: bool,
    mcp_auth: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContextMintBody {
    token: String,
    id: Option<String>,
    expires_at_ms: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefreshBody {
    key: String,
    refresh_token: String,
    key_expires_at_ms: Option<i64>,
    refresh_expires_at_ms: Option<i64>,
    device: Option<String>,
}

/// Starts browser device authorization (`POST /setup/authorize`).
pub async fn authorize_device(
    http: &Client,
    team_url: &str,
    device: &str,
    os: &str,
) -> Result<DeviceAuthorization, AuthError> {
    let base = team_url.trim_end_matches('/');
    let res = http
        .post(format!("{base}/setup/authorize"))
        .header("accept", "application/json")
        .json(&json!({ "device": device, "os": os }))
        .send()
        .await
        .map_err(|e| AuthError::Network(scrub_secrets(&e.to_string())))?;

    let status = res.status().as_u16();
    if status == 404 || status == 503 {
        return Err(AuthError::BrowserSignInUnsupported);
    }
    if status == 429 {
        return Err(AuthError::Http {
            status,
            message: "too many sign-ins were started from here; wait a minute and try again"
                .to_string(),
        });
    }
    if !res.status().is_success() {
        let msg = extract_error_message(res).await;
        return Err(AuthError::Http {
            status,
            message: msg,
        });
    }

    let now_ms = Utc::now().timestamp_millis();
    let clock_skew_ms = res
        .headers()
        .get("date")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| DateTime::parse_from_rfc2822(s).ok())
        .map_or(0, |dt| {
            let diff = now_ms - dt.timestamp_millis();
            if diff.abs() > 5_000 { diff } else { 0 }
        });

    let body: AuthorizeBody = res
        .json()
        .await
        .map_err(|e| AuthError::Protocol(format!("invalid authorize response: {e}")))?;
    if body.device_code.is_empty() || body.user_code.is_empty() {
        return Err(AuthError::Protocol(
            "missing deviceCode or userCode".to_string(),
        ));
    }
    let parsed_url = Url::parse(&body.verification_url)
        .map_err(|_| AuthError::Protocol("verificationUrl is not a valid URL".to_string()))?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err(AuthError::Protocol(
            "verificationUrl must be http or https".to_string(),
        ));
    }

    let interval_ms = body.interval_ms.unwrap_or(5_000).clamp(1_000, 30_000);
    let expires_at_ms = body
        .expires_at_ms
        .unwrap_or(now_ms - clock_skew_ms + 10 * 60_000);

    Ok(DeviceAuthorization {
        device_code: body.device_code,
        user_code: body.user_code,
        verification_url: body.verification_url,
        expires_at_ms,
        interval_ms,
        clock_skew_ms,
    })
}

/// Polls `POST /setup/authorize/token` until approved, denied, or expired.
pub async fn poll_authorization(
    http: &Client,
    team_url: &str,
    auth: &DeviceAuthorization,
) -> Result<IssuedCredential, AuthError> {
    let base = team_url.trim_end_matches('/');
    let started_ms = Utc::now().timestamp_millis();
    let local_expiry = auth.expires_at_ms + auth.clock_skew_ms;
    let deadline_ms = if local_expiry <= started_ms {
        started_ms + 10 * 60_000
    } else {
        local_expiry.min(started_ms + SIGN_IN_MAX_MS)
    };

    let mut interval_ms = auth.interval_ms;
    let mut failures = 0usize;

    loop {
        tokio::time::sleep(Duration::from_millis(interval_ms)).await;
        if Utc::now().timestamp_millis() > deadline_ms {
            return Err(AuthError::SignInExpired);
        }

        let res = match http
            .post(format!("{base}/setup/authorize/token"))
            .header("accept", "application/json")
            .json(&json!({ "deviceCode": auth.device_code }))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                failures += 1;
                if failures >= POLL_MAX_FAILURES {
                    return Err(AuthError::Network(scrub_secrets(&e.to_string())));
                }
                continue;
            }
        };

        let status = res.status().as_u16();
        if status == 428 {
            failures = 0;
            continue;
        }
        if status == 429 {
            interval_ms = (interval_ms + 5_000).min(30_000);
            continue;
        }
        if !res.status().is_success() {
            if status >= 500 {
                failures += 1;
                if failures < POLL_MAX_FAILURES {
                    continue;
                }
            }
            let (code, message) = extract_error_code_and_message(res).await;
            return match code.as_deref() {
                Some("access_denied") => Err(AuthError::AccessDenied),
                Some("expired_token") => Err(AuthError::SignInExpired),
                _ => Err(AuthError::Http { status, message }),
            };
        }

        let issued: IssuedCredential = res
            .json()
            .await
            .map_err(|e| AuthError::Protocol(format!("invalid authorize token JSON: {e}")))?;
        if issued.key.is_empty() {
            return Err(AuthError::Protocol(
                "team approved sign-in but returned no key".to_string(),
            ));
        }
        return Ok(issued);
    }
}

/// Returns `Some(url)` ONLY if `verification_url` is `http(s)` AND has the exact same origin
/// as `team_url` (prevents a hostile redirect from opening an arbitrary URL or scheme).
pub fn openable_url(team_url: &str, verification_url: &str) -> Option<String> {
    let team = Url::parse(team_url).ok()?;
    let target = Url::parse(verification_url).ok()?;
    if !matches!(team.scheme(), "http" | "https") || !matches!(target.scheme(), "http" | "https") {
        return None;
    }
    if team.origin() != target.origin() {
        return None;
    }
    Some(target.to_string())
}

/// Opens `verification_url` in the system browser if and only if it shares `team_url`'s origin.
pub fn open_browser(team_url: &str, verification_url: &str) -> bool {
    let Some(url) = openable_url(team_url, verification_url) else {
        return false;
    };
    #[cfg(windows)]
    let spawned = Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", &url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    #[cfg(target_os = "macos")]
    let spawned = Command::new("open")
        .arg(&url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawned = Command::new("xdg-open")
        .arg(&url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    spawned.is_ok()
}

/// Queries `GET /setup/info` to learn whether the team mints dedicated `amrctx_` context tokens.
pub async fn fetch_setup_info(http: &Client, team_url: &str) -> SetupInfo {
    let base = team_url.trim_end_matches('/');
    let Ok(res) = http.get(format!("{base}/setup/info")).send().await else {
        return SetupInfo {
            mcp: false,
            mcp_auth: McpAuthKind::MemberKey,
        };
    };
    if !res.status().is_success() {
        return SetupInfo {
            mcp: false,
            mcp_auth: McpAuthKind::MemberKey,
        };
    }
    match res.json::<InfoBody>().await {
        Ok(body) => SetupInfo {
            mcp: body.mcp,
            mcp_auth: if body.mcp_auth.as_deref() == Some("context-token") {
                McpAuthKind::ContextToken
            } else {
                McpAuthKind::MemberKey
            },
        },
        Err(_) => SetupInfo {
            mcp: false,
            mcp_auth: McpAuthKind::MemberKey,
        },
    }
}

/// Mints a 1-year `amrctx_` context token bound to the calling device (`POST /me/context-tokens`).
pub async fn mint_context_token(
    http: &Client,
    team_url: &str,
    access_key: &str,
    device_name: &str,
) -> Option<(String, Option<i64>, Option<String>)> {
    let base = team_url.trim_end_matches('/');
    let res = http
        .post(format!("{base}/me/context-tokens"))
        .bearer_auth(access_key)
        .json(&json!({ "name": device_name }))
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let body: ContextMintBody = res.json().await.ok()?;
    if body.token.is_empty() {
        return None;
    }
    Some((body.token, body.expires_at_ms, body.id))
}

/// Queries `GET /me/harness` and returns the **fail-closed** direct-provider policy.
/// Unreachable team, 404 (older team), or unreadable payload all resolve to `perturn` only.
pub async fn fetch_harness_policy(
    http: &Client,
    team_url: &str,
    access_key: &str,
) -> DirectProvidersPolicy {
    let base = team_url.trim_end_matches('/');
    let Ok(res) = http
        .get(format!("{base}/me/harness"))
        .bearer_auth(access_key)
        .send()
        .await
    else {
        return DirectProvidersPolicy::team_only(PolicySource::Unreachable);
    };
    if res.status().as_u16() == 404 {
        return DirectProvidersPolicy::team_only(PolicySource::OlderTeam);
    }
    if !res.status().is_success() {
        return DirectProvidersPolicy::team_only(PolicySource::Unreachable);
    }
    let Ok(body) = res.json::<serde_json::Value>().await else {
        return DirectProvidersPolicy::team_only(PolicySource::Unreadable);
    };
    parse_harness_policy(&body)
}

/// Pure parser for `GET /me/harness` JSON body.
pub fn parse_harness_policy(body: &serde_json::Value) -> DirectProvidersPolicy {
    let Some(dp) = body
        .get("directProviders")
        .and_then(serde_json::Value::as_object)
    else {
        return DirectProvidersPolicy::team_only(PolicySource::Unreadable);
    };
    if dp.get("allowed").and_then(serde_json::Value::as_bool) != Some(true) {
        return DirectProvidersPolicy::team_only(PolicySource::Team);
    }
    match dp.get("providers") {
        None | Some(serde_json::Value::Null) => DirectProvidersPolicy {
            allowed: true,
            providers: None,
            source: PolicySource::Team,
        },
        Some(serde_json::Value::Array(items)) => {
            let mut list = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return DirectProvidersPolicy::team_only(PolicySource::Unreadable);
                };
                let normalized = s.trim().to_ascii_lowercase();
                if !normalized.is_empty() {
                    list.push(normalized);
                }
            }
            DirectProvidersPolicy {
                allowed: true,
                providers: Some(list),
                source: PolicySource::Team,
            }
        }
        Some(_) => DirectProvidersPolicy::team_only(PolicySource::Unreadable),
    }
}

/// Persists an [`IssuedCredential`] into the OS credential store and `<router_home>/remote.json`.
pub fn persist_issued_credential(
    router_home: &Path,
    store: &dyn SecretStore,
    team_url: &str,
    device: &str,
    issued: &IssuedCredential,
    existing: Option<&RemoteRouter>,
) -> Result<RemoteRouter, AuthError> {
    let url = team_url.trim_end_matches('/').to_string();
    let user_id = if issued.user_id.is_empty() {
        existing.map_or_else(String::new, |r| r.user_id.clone())
    } else {
        issued.user_id.clone()
    };
    let name = if issued.name.is_empty() {
        existing.map_or_else(String::new, |r| r.name.clone())
    } else {
        issued.name.clone()
    };

    let mut remote = RemoteRouter {
        url,
        key: issued.key.clone(),
        user_id,
        name,
        joined_at_ms: existing
            .map(|r| r.joined_at_ms)
            .filter(|&t| t > 0)
            .unwrap_or_else(|| Utc::now().timestamp_millis()),
        refresh_token: None,
        refresh_token_store: existing.and_then(|r| r.refresh_token_store),
        refresh_account: existing.and_then(|r| r.refresh_account.clone()),
        context_token_store: existing.and_then(|r| r.context_token_store),
        context_account: existing.and_then(|r| r.context_account.clone()),
        context_token_expires_at_ms: existing.and_then(|r| r.context_token_expires_at_ms),
        context_token_id: existing.and_then(|r| r.context_token_id.clone()),
        key_expires_at_ms: issued.key_expires_at_ms,
        refresh_expires_at_ms: issued.refresh_expires_at_ms,
        device: (!device.is_empty())
            .then(|| device.to_string())
            .or_else(|| existing.and_then(|r| r.device.clone())),
        executable: existing.and_then(|r| r.executable.clone()),
        context_window: existing.and_then(|r| r.context_window),
        connect: existing.and_then(|r| r.connect.clone()),
    };

    let base_account = remote.effective_refresh_account();
    if !issued.refresh_token.is_empty() {
        let preferred = remote
            .refresh_token_store
            .unwrap_or_else(|| store.pick_kind());
        let used = store
            .save(
                router_home,
                &base_account,
                &issued.refresh_token,
                preferred,
                SecretSlot::Refresh,
            )
            .map_err(AuthError::Storage)?;
        remote.refresh_token_store = Some(used);
        remote.refresh_account = Some(base_account.clone());
    }

    if let Some(ctx_tok) = issued.context_token.as_deref().filter(|s| !s.is_empty()) {
        let ctx_account = SecretSlot::Context.account_for(&base_account);
        let preferred = remote
            .context_token_store
            .or(remote.refresh_token_store)
            .unwrap_or_else(|| store.pick_kind());
        let used = store
            .save(
                router_home,
                &ctx_account,
                ctx_tok,
                preferred,
                SecretSlot::Context,
            )
            .map_err(AuthError::Storage)?;
        remote.context_token_store = Some(used);
        remote.context_account = Some(ctx_account);
        remote.context_token_expires_at_ms = issued.context_token_expires_at_ms;
        remote.context_token_id.clone_from(&issued.context_token_id);
    }

    remote
        .write_to_dir(router_home)
        .map_err(AuthError::Storage)?;
    Ok(remote)
}

/// Resolves the refresh token for `remote`: inline legacy field first, else OS credential store.
pub fn resolve_refresh_token(
    remote: &RemoteRouter,
    router_home: &Path,
    store: &dyn SecretStore,
) -> Option<String> {
    if let Some(inline) = remote.refresh_token.as_deref().filter(|s| !s.is_empty()) {
        return Some(inline.to_string());
    }
    let kind = remote.refresh_token_store?;
    let account = remote.effective_refresh_account();
    store.load(router_home, &account, kind, SecretSlot::Refresh)
}

/// Trades the single-use refresh token under `<router_home>/refresh.lock`.
///
/// If another process rotated the key while this process waited on the lock, re-reads
/// `remote.json` and returns `reused: true` without sending a second `/auth/refresh` request
/// (which could otherwise trigger whole-family `refresh_reused` theft revocation).
pub async fn refresh_credential_locked(
    http: &Client,
    router_home: &Path,
    store: &dyn SecretStore,
    incoming: &RemoteRouter,
    lock_wait: Duration,
) -> Result<RefreshedCredential, AuthError> {
    let lock_path = router_home.join("refresh.lock");
    let guard = acquire_lock_with_wait(&lock_path, lock_wait).await?;

    // Double-check after acquiring the lock: another process may have already rotated!
    if let Some(current) = RemoteRouter::read_from_dir(router_home)
        && current.url == incoming.url
        && current.key != incoming.key
    {
        drop(guard);
        return Ok(RefreshedCredential {
            remote: current,
            reused: true,
        });
    }

    let active = RemoteRouter::read_from_dir(router_home).unwrap_or_else(|| incoming.clone());
    let refresh_token =
        resolve_refresh_token(&active, router_home, store).ok_or(AuthError::NoRefreshToken)?;

    let res = http
        .post(format!("{}/auth/refresh", active.url))
        .json(&json!({ "refreshToken": refresh_token }))
        .send()
        .await
        .map_err(|e| AuthError::Network(scrub_secrets(&e.to_string())))?;

    let status = res.status().as_u16();
    if !res.status().is_success() {
        let (code, message) = extract_error_code_and_message(res).await;
        return match code.as_deref() {
            Some("refresh_reused") => Err(AuthError::RefreshReused),
            Some("refresh_expired") => Err(AuthError::RefreshExpired),
            Some("user_disabled") => Err(AuthError::UserDisabled(message)),
            Some(c) if status == 401 || status == 403 => Err(AuthError::RefreshRefused {
                code: c.to_string(),
                message,
            }),
            _ => Err(AuthError::Http { status, message }),
        };
    }

    let body: RefreshBody = res
        .json()
        .await
        .map_err(|e| AuthError::Protocol(format!("invalid refresh response JSON: {e}")))?;
    if body.key.is_empty() || body.refresh_token.is_empty() {
        return Err(AuthError::Protocol(
            "refresh response missing key or refreshToken".to_string(),
        ));
    }

    let device_name = body
        .device
        .as_deref()
        .or(active.device.as_deref())
        .unwrap_or("");
    let renewed_context = maybe_renew_context_token(http, &active, &body.key, device_name).await;

    let issued = IssuedCredential {
        key: body.key,
        refresh_token: body.refresh_token,
        key_expires_at_ms: body.key_expires_at_ms,
        refresh_expires_at_ms: body.refresh_expires_at_ms,
        user_id: active.user_id.clone(),
        name: active.name.clone(),
        context_token: renewed_context.as_ref().map(|(t, _, _)| t.clone()),
        context_token_expires_at_ms: renewed_context
            .as_ref()
            .and_then(|(_, exp, _)| *exp)
            .or(active.context_token_expires_at_ms),
        context_token_id: renewed_context
            .as_ref()
            .and_then(|(_, _, id)| id.clone())
            .or_else(|| active.context_token_id.clone()),
    };

    let updated = persist_issued_credential(
        router_home,
        store,
        &active.url,
        device_name,
        &issued,
        Some(&active),
    )?;
    drop(guard);

    Ok(RefreshedCredential {
        remote: updated,
        reused: false,
    })
}

async fn maybe_renew_context_token(
    http: &Client,
    active: &RemoteRouter,
    new_key: &str,
    device_name: &str,
) -> Option<(String, Option<i64>, Option<String>)> {
    let now_ms = Utc::now().timestamp_millis();
    let needs_context = active
        .context_token_expires_at_ms
        .is_some_and(|exp| exp - now_ms <= CONTEXT_TOKEN_RENEW_AHEAD_MS);
    if !needs_context {
        return None;
    }
    let info = fetch_setup_info(http, &active.url).await;
    if info.mcp && info.mcp_auth == McpAuthKind::ContextToken {
        let dev = if device_name.is_empty() {
            "this machine"
        } else {
            device_name
        };
        mint_context_token(http, &active.url, new_key, dev).await
    } else {
        None
    }
}

/// Resolves a currently valid Perturn credential, transparently rotating under `refresh.lock`
/// when within 24 hours of expiry. If a transient network error occurs while the existing key
/// is still valid, returns the current key so work is not interrupted.
pub async fn resolve_valid_credential(
    http: &Client,
    router_home: &Path,
    store: &dyn SecretStore,
    allow_refresh: bool,
) -> Result<RemoteRouter, AuthError> {
    let remote = RemoteRouter::read_from_dir(router_home).ok_or(AuthError::NotConnected)?;
    let now_ms = Utc::now().timestamp_millis();
    if !allow_refresh || !remote.should_refresh(now_ms) {
        return Ok(remote);
    }

    match refresh_credential_locked(http, router_home, store, &remote, REFRESH_LOCK_WAIT).await {
        Ok(refreshed) => Ok(refreshed.remote),
        Err(err) if err.is_transient() && !remote.is_expired(now_ms) => Ok(remote),
        Err(err) => Err(err),
    }
}

/// Removes local Perturn credentials from `remote.json` and the OS credential store.
pub fn logout_local(router_home: &Path, store: &dyn SecretStore) -> bool {
    let Some(remote) = RemoteRouter::read_from_dir(router_home) else {
        return false;
    };
    let base = remote.effective_refresh_account();
    store.remove(router_home, &base, SecretSlot::Refresh);
    let ctx_acc = remote
        .context_account
        .clone()
        .unwrap_or_else(|| SecretSlot::Context.account_for(&base));
    store.remove(router_home, &ctx_acc, SecretSlot::Context);
    RemoteRouter::remove_from_dir(router_home);
    true
}

async fn acquire_lock_with_wait(
    lock_path: &Path,
    max_wait: Duration,
) -> Result<FileLockGuard, AuthError> {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        match FileLockGuard::try_acquire(lock_path, REFRESH_LOCK_STALE) {
            Ok(Some(guard)) => return Ok(guard),
            Ok(None) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(AuthError::RefreshBusy);
                }
                tokio::time::sleep(Duration::from_millis(75)).await;
            }
            Err(e) => return Err(AuthError::Storage(e.to_string())),
        }
    }
}

async fn extract_error_code_and_message(res: reqwest::Response) -> (Option<String>, String) {
    let status = res.status().as_u16();
    let Ok(val) = res.json::<serde_json::Value>().await else {
        return (None, format!("HTTP {status}"));
    };
    let err_obj = val.get("error").and_then(serde_json::Value::as_object);
    let code = err_obj
        .and_then(|o| o.get("code"))
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string);
    let msg = err_obj
        .and_then(|o| o.get("message"))
        .and_then(serde_json::Value::as_str)
        .map(scrub_secrets)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("HTTP {status}"));
    (code, msg)
}

async fn extract_error_message(res: reqwest::Response) -> String {
    extract_error_code_and_message(res).await.1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::CredentialStoreKind;
    use crate::store::MemorySecretStore;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    fn test_http_client() -> Client {
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("test http client")
    }

    /// Minimal in-process HTTP/1.1 mock server for testing auth & rotation without external network.
    async fn start_mock_server<F>(handler: F) -> String
    where
        F: Fn(&str, &str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut expected_total: Option<usize> = None;
                    while let Ok(n) = stream.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if expected_total.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let headers = String::from_utf8_lossy(&raw[..pos]);
                            let content_len = headers
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            expected_total = Some(pos + 4 + content_len);
                        }
                        if expected_total.is_some_and(|total| raw.len() >= total) {
                            break;
                        }
                    }
                    if raw.is_empty() {
                        return;
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    let body = req.split_once("\r\n\r\n").map_or("", |(_, b)| b);
                    let (status, resp_body) = handler(method, path, body);
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    fn test_tok(prefix: &str, body: &str) -> String {
        format!("{prefix}_{body}")
    }

    #[test]
    fn scrub_secrets_redacts_keys_and_bearers() {
        let key_tok = test_tok("amrt", "fixture1234567890");
        let ref_tok = test_tok("amrr", "fixturevalue999");
        let raw = format!("failed with Bearer {key_tok} and token {ref_tok}");
        let scrubbed = scrub_secrets(&raw);
        assert!(!scrubbed.contains(&key_tok));
        assert!(!scrubbed.contains(&ref_tok));
        assert!(scrubbed.contains("[redacted]"));

        // Multibyte UTF-8 truncation must never slice mid-codepoint.
        let unicode_long = "é".repeat(300);
        let truncated = scrub_secrets(&unicode_long);
        assert!(truncated.ends_with("..."));
        assert_eq!(truncated.chars().count(), 280);
    }

    #[test]
    fn openable_url_enforces_same_origin() {
        assert!(
            openable_url(
                "https://team.perturn.ai",
                "https://team.perturn.ai/portal/device"
            )
            .is_some()
        );
        assert!(openable_url("https://team.perturn.ai", "https://evil.example/portal").is_none());
        assert!(openable_url("https://team.perturn.ai", "javascript:alert(1)").is_none());
    }

    #[test]
    fn harness_policy_fails_closed() {
        let bad = serde_json::json!({ "unexpected": true });
        let p = parse_harness_policy(&bad);
        assert!(!p.allowed);
        assert!(p.is_provider_allowed("perturn"));
        assert!(!p.is_provider_allowed("openai"));

        let allow_some = serde_json::json!({
            "directProviders": { "allowed": true, "providers": ["Anthropic"] }
        });
        let p2 = parse_harness_policy(&allow_some);
        assert!(p2.is_provider_allowed("perturn"));
        assert!(p2.is_provider_allowed("anthropic"));
        assert!(!p2.is_provider_allowed("openai"));
    }

    #[tokio::test]
    async fn setup_exchange_and_key_rotation_roundtrip() {
        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&refresh_calls);
        let now_ms = Utc::now().timestamp_millis();

        let setup_tok = test_tok("amrs", "one_time_fixture");
        let key_gen1 = test_tok("amrt", "key_gen1");
        let ref_gen1 = test_tok("amrr", "ref_gen1");
        let ctx_tok = test_tok("amrctx", "year_fixture_1");
        let key_gen2 = test_tok("amrt", "key_gen2");
        let ref_gen2 = test_tok("amrr", "ref_gen2");

        let setup_tok_srv = setup_tok.clone();
        let key_gen1_srv = key_gen1.clone();
        let ref_gen1_srv = ref_gen1.clone();
        let ctx_tok_srv = ctx_tok.clone();
        let key_gen2_srv = key_gen2.clone();
        let ref_gen2_srv = ref_gen2.clone();

        let base_url = start_mock_server(move |method, path, body| match (method, path) {
            ("POST", "/setup/exchange") => {
                assert!(body.contains(&setup_tok_srv));
                (
                    200,
                    json!({
                        "key": key_gen1_srv,
                        "refreshToken": ref_gen1_srv,
                        "keyExpiresAtMs": now_ms + 3_600_000, // 1h left -> inside 24h refresh window
                        "refreshExpiresAtMs": now_ms + 30 * 86_400_000_i64,
                        "userId": "ada",
                        "name": "Ada",
                        "contextToken": ctx_tok_srv,
                        "contextTokenExpiresAtMs": now_ms + 365 * 86_400_000_i64,
                        "contextTokenId": "ctx_1"
                    })
                    .to_string(),
                )
            }
            ("POST", "/auth/refresh") => {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                assert!(body.contains(&ref_gen1_srv));
                (
                    200,
                    json!({
                        "key": key_gen2_srv,
                        "refreshToken": ref_gen2_srv,
                        "keyExpiresAtMs": now_ms + 72 * 3_600_000,
                        "refreshExpiresAtMs": now_ms + 30 * 86_400_000_i64,
                        "device": "workstation"
                    })
                    .to_string(),
                )
            }
            _ => (404, r#"{"error":{"code":"not_found"}}"#.to_string()),
        })
        .await;

        let dir = tempdir().expect("tempdir");
        let store = MemorySecretStore::new(CredentialStoreKind::Dpapi);
        let http = test_http_client();

        // 1. Exchange setup token and persist
        let issued = exchange_setup_token(&http, &base_url, &setup_tok, "workstation")
            .await
            .expect("setup exchange");
        let saved =
            persist_issued_credential(dir.path(), &store, &base_url, "workstation", &issued, None)
                .expect("persist");

        // Verify refresh & context tokens are NOT written inline into remote.json
        assert!(saved.refresh_token.is_none());
        assert_eq!(saved.refresh_token_store, Some(CredentialStoreKind::Dpapi));
        assert_eq!(saved.context_token_store, Some(CredentialStoreKind::Dpapi));

        // 2. Proactive refresh rotates gen1 -> gen2
        let valid = resolve_valid_credential(&http, dir.path(), &store, true)
            .await
            .expect("proactive refresh");
        assert_eq!(valid.key, key_gen2);
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);

        // 3. Stale caller holding gen1 acquires lock, sees gen2 on disk, and REUSES without calling /auth/refresh!
        let reused =
            refresh_credential_locked(&http, dir.path(), &store, &saved, Duration::from_secs(2))
                .await
                .expect("reused after lock");
        assert!(reused.reused);
        assert_eq!(reused.remote.key, key_gen2);
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn refresh_reused_returns_theft_error() {
        let now_ms = Utc::now().timestamp_millis();
        let base_url = start_mock_server(move |method, path, _| match (method, path) {
            ("POST", "/auth/refresh") => (
                401,
                r#"{"error":{"code":"refresh_reused","message":"already used"}}"#.to_string(),
            ),
            _ => (404, "{}".to_string()),
        })
        .await;

        let dir = tempdir().expect("tempdir");
        let store = MemorySecretStore::new(CredentialStoreKind::File);
        let http = test_http_client();
        let issued = IssuedCredential {
            key: test_tok("amrt", "stale"),
            refresh_token: test_tok("amrr", "spent"),
            key_expires_at_ms: Some(now_ms - 1_000),
            refresh_expires_at_ms: Some(now_ms + 86_400_000),
            user_id: "ada".to_string(),
            name: "Ada".to_string(),
            context_token: None,
            context_token_expires_at_ms: None,
            context_token_id: None,
        };
        let remote = persist_issued_credential(dir.path(), &store, &base_url, "dev", &issued, None)
            .expect("persist");

        let err =
            refresh_credential_locked(&http, dir.path(), &store, &remote, Duration::from_secs(1))
                .await
                .expect_err("must detect reuse");
        assert!(matches!(err, AuthError::RefreshReused));
    }

    #[tokio::test]
    async fn browser_authorize_and_poll_flow() {
        let poll_count = Arc::new(AtomicUsize::new(0));
        let count_ref = Arc::clone(&poll_count);
        let now_ms = Utc::now().timestamp_millis();
        let browser_key = test_tok("amrt", "browser_key");
        let browser_ref = test_tok("amrr", "browser_ref");
        let browser_key_srv = browser_key.clone();
        let browser_ref_srv = browser_ref.clone();

        let base_url = start_mock_server(move |method, path, _| match (method, path) {
            ("POST", "/setup/authorize") => (
                200,
                json!({
                    "deviceCode": "devcode_fixture_in_memory",
                    "userCode": "BCDF-GHJK",
                    "verificationUrl": "http://127.0.0.1/portal/device",
                    "expiresAtMs": now_ms + 600_000,
                    "intervalMs": 1000
                })
                .to_string(),
            ),
            ("POST", "/setup/authorize/token") => {
                let n = count_ref.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    (
                        428,
                        r#"{"error":{"code":"authorization_pending"}}"#.to_string(),
                    )
                } else {
                    (
                        200,
                        json!({
                            "key": browser_key_srv,
                            "refreshToken": browser_ref_srv,
                            "keyExpiresAtMs": now_ms + 72 * 3_600_000,
                            "userId": "ada",
                            "name": "Ada"
                        })
                        .to_string(),
                    )
                }
            }
            _ => (404, "{}".to_string()),
        })
        .await;

        let http = test_http_client();
        let mut auth = authorize_device(&http, &base_url, "laptop", "windows")
            .await
            .expect("authorize");
        assert_eq!(auth.user_code, "BCDF-GHJK");
        // Speed up polling interval for fast test execution.
        auth.interval_ms = 20;

        let issued = poll_authorization(&http, &base_url, &auth)
            .await
            .expect("poll approved");
        assert_eq!(issued.key, browser_key);
        assert_eq!(poll_count.load(Ordering::SeqCst), 2);
    }
}
