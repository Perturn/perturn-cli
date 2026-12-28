//! MCP server authentication: OS-keychain Bearer tokens, OAuth 2.1 PKCE S256
//! (RFC 9728 Protected Resource Metadata + RFC 8414 Auth Server Metadata + RFC 7591 Dynamic
//! Client Registration + RFC 8707 resource binding), and Perturn Team MCP Proxy resolution.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::Utc;
use perturn_auth::{
    CredentialStoreKind, OsSecretStore, PerturnPaths, RemoteRouter, SecretSlot, SecretStore as _,
    build_http_client, ensure_private_dir, open_browser, resolve_valid_credential, scrub_secrets,
};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom as _, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use url::Url;

use crate::McpError;

const OAUTH_TIMEOUT: Duration = Duration::from_secs(180);
const TOKEN_REFRESH_MARGIN_MS: i64 = 120_000;

/// Authentication mode configured for a Streamable HTTP MCP server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum McpServerAuth {
    #[default]
    None,
    /// Static bearer token stored encrypted in the OS credential store (`mcp-bearer:<server>`).
    Bearer,
    /// OAuth 2.1 PKCE S256 authorization stored encrypted in the OS credential store (`mcp-oauth:<server>`).
    OAuth {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
    },
}

/// Persisted OAuth token bundle stored encrypted inside `perturn-auth`'s OS credential store.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredOAuthToken {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub resource: String,
}

/// Resolved Perturn Team MCP Proxy target (`<team_url>/mcp`) backed by `remote.json` + OS store.
#[derive(Debug, Clone)]
pub struct PerturnProxyTarget {
    pub team_url: String,
    pub mcp_url: String,
    pub portal_machines_url: String,
    pub bearer_token: String,
    pub user_label: String,
}

/// Result of authenticating an MCP server.
#[derive(Debug, Clone)]
pub struct McpAuthOutcome {
    pub message: String,
    pub opened_url: Option<String>,
}

fn mcp_secret_dir(home_dir: &Path, server_name: &str) -> PathBuf {
    let safe: String = server_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    home_dir.join("mcp-secrets").join(safe)
}

fn bearer_account(server_name: &str) -> String {
    format!("mcp-bearer:{server_name}")
}

fn oauth_account(server_name: &str) -> String {
    format!("mcp-oauth:{server_name}")
}

/// Saves a static bearer token for `server_name` into the native OS credential store.
pub fn save_mcp_bearer(home_dir: &Path, server_name: &str, token: &str) -> Result<(), McpError> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err(McpError::Protocol(
            "bearer token cannot be empty".to_string(),
        ));
    }
    let store = OsSecretStore;
    let dir = mcp_secret_dir(home_dir, server_name);
    ensure_private_dir(&dir)
        .map_err(|e| McpError::Transport(scrub_secrets(&format!("create mcp secret dir: {e}"))))?;
    store
        .save(
            &dir,
            &bearer_account(server_name),
            trimmed,
            store.pick_kind(),
            SecretSlot::Refresh,
        )
        .map_err(|e| {
            McpError::Transport(scrub_secrets(&format!(
                "save bearer token in OS store: {e}"
            )))
        })?;
    Ok(())
}

/// Loads a saved bearer token for `server_name` from the native OS credential store.
pub fn load_mcp_bearer(home_dir: &Path, server_name: &str) -> Option<String> {
    let store = OsSecretStore;
    let dir = mcp_secret_dir(home_dir, server_name);
    let acct = bearer_account(server_name);
    for kind in [store.pick_kind(), CredentialStoreKind::File] {
        if let Some(val) = store.load(&dir, &acct, kind, SecretSlot::Refresh)
            && !val.trim().is_empty()
        {
            return Some(val);
        }
    }
    None
}

/// Saves an OAuth token bundle for `server_name` into the native OS credential store.
///
/// The JSON payload is base64-encoded (`STANDARD`) so OS keychains (notably macOS `security -i`)
/// never reject embedded double quotes and never fall back to plaintext files.
pub fn save_mcp_oauth(
    home_dir: &Path,
    server_name: &str,
    token: &StoredOAuthToken,
) -> Result<(), McpError> {
    let body = serde_json::to_string(token)
        .map_err(|e| McpError::Protocol(scrub_secrets(&format!("serialize oauth token: {e}"))))?;
    let encoded = STANDARD.encode(body.as_bytes());
    let store = OsSecretStore;
    let dir = mcp_secret_dir(home_dir, server_name);
    ensure_private_dir(&dir)
        .map_err(|e| McpError::Transport(scrub_secrets(&format!("create mcp secret dir: {e}"))))?;
    store
        .save(
            &dir,
            &oauth_account(server_name),
            &encoded,
            store.pick_kind(),
            SecretSlot::Context,
        )
        .map_err(|e| {
            McpError::Transport(scrub_secrets(&format!("save oauth token in OS store: {e}")))
        })?;
    Ok(())
}

/// Loads a saved OAuth token bundle for `server_name` from the native OS credential store.
/// Accepts both base64-encoded (`STANDARD`) payloads and legacy raw JSON for backward compatibility.
pub fn load_mcp_oauth(home_dir: &Path, server_name: &str) -> Option<StoredOAuthToken> {
    let store = OsSecretStore;
    let dir = mcp_secret_dir(home_dir, server_name);
    let acct = oauth_account(server_name);
    for kind in [store.pick_kind(), CredentialStoreKind::File] {
        if let Some(raw) = store.load(&dir, &acct, kind, SecretSlot::Context) {
            let trimmed = raw.trim();
            if let Ok(decoded) = STANDARD.decode(trimmed)
                && let Ok(parsed) = serde_json::from_slice::<StoredOAuthToken>(&decoded)
            {
                return Some(parsed);
            }
            if let Ok(parsed) = serde_json::from_str::<StoredOAuthToken>(trimmed) {
                return Some(parsed);
            }
        }
    }
    None
}

/// Removes any saved bearer or OAuth credentials for `server_name`.
pub fn remove_mcp_secrets(home_dir: &Path, server_name: &str) {
    let store = OsSecretStore;
    let dir = mcp_secret_dir(home_dir, server_name);
    store.remove(&dir, &bearer_account(server_name), SecretSlot::Refresh);
    store.remove(&dir, &oauth_account(server_name), SecretSlot::Context);
}

/// Resolves Perturn's native MCP Gateway proxy target (`<team_url>/mcp`) when connected to a
/// Perturn Team via `perturn login` / `perturn connect`.
pub async fn resolve_perturn_proxy_target(
    paths: &PerturnPaths,
) -> Result<Option<PerturnProxyTarget>, McpError> {
    let Some(remote) = RemoteRouter::read_from_dir(&paths.router_home_dir) else {
        return Ok(None);
    };
    let team_url = remote.url.trim_end_matches('/').to_string();
    let mcp_url = format!("{team_url}/mcp");
    let portal_machines_url = format!("{team_url}/portal#machines");
    let user_label = if remote.name.is_empty() {
        remote.user_id.clone()
    } else {
        remote.name.clone()
    };

    // Prefer the dedicated context token (`amrctx_`) stored in the OS credential store, falling
    // back to the member's auto-refreshed access key (`amrt_`) which the gateway also accepts.
    let store = OsSecretStore;
    let ctx_token = remote
        .context_account
        .as_deref()
        .zip(remote.context_token_store)
        .and_then(|(acct, kind)| {
            store.load(&paths.router_home_dir, acct, kind, SecretSlot::Context)
        })
        .filter(|s| !s.trim().is_empty());

    let bearer_token = if let Some(tok) = ctx_token {
        tok
    } else {
        let http = build_http_client()
            .map_err(|e| McpError::Transport(scrub_secrets(&format!("http client: {e}"))))?;
        let valid = resolve_valid_credential(&http, &paths.router_home_dir, &store, true)
            .await
            .map_err(|e| {
                McpError::Transport(scrub_secrets(&format!("resolve Perturn credential: {e}")))
            })?;
        valid.key
    };

    Ok(Some(PerturnProxyTarget {
        team_url,
        mcp_url,
        portal_machines_url,
        bearer_token,
        user_label,
    }))
}

/// Resolves extra `Authorization` headers for a configured Streamable HTTP server (refreshing
/// expired OAuth tokens automatically when possible).
pub async fn resolve_auth_headers(
    home_dir: &Path,
    server_name: &str,
    auth: &McpServerAuth,
    base_headers: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, McpError> {
    let mut headers = base_headers.clone();
    match auth {
        McpServerAuth::None => Ok(headers),
        McpServerAuth::Bearer => {
            if let Some(tok) = load_mcp_bearer(home_dir, server_name) {
                headers.insert("Authorization".to_string(), format!("Bearer {tok}"));
                Ok(headers)
            } else {
                Err(McpError::AuthRequired {
                    server: server_name.to_string(),
                    hint: format!("run `/mcp auth {server_name} --token <TOKEN>`"),
                })
            }
        }
        McpServerAuth::OAuth { .. } => {
            let Some(mut stored) = load_mcp_oauth(home_dir, server_name) else {
                return Err(McpError::AuthRequired {
                    server: server_name.to_string(),
                    hint: format!("run `/mcp auth {server_name}` to sign in via browser OAuth"),
                });
            };
            let now_ms = Utc::now().timestamp_millis();
            let needs_refresh = stored
                .expires_at_ms
                .is_some_and(|exp| now_ms + TOKEN_REFRESH_MARGIN_MS >= exp);
            if needs_refresh {
                if let Some(refreshed) = try_refresh_oauth(&stored).await {
                    stored = refreshed;
                    let _ = save_mcp_oauth(home_dir, server_name, &stored);
                } else {
                    return Err(McpError::AuthRequired {
                        server: server_name.to_string(),
                        hint: format!(
                            "OAuth token expired; run `/mcp auth {server_name}` to reconnect"
                        ),
                    });
                }
            }
            headers.insert(
                "Authorization".to_string(),
                format!("Bearer {}", stored.access_token),
            );
            Ok(headers)
        }
    }
}

/// Enforces that `raw_url` uses `https://`, permitting `http://` only for loopback hosts
/// (`127.0.0.1`, `localhost`, `[::1]`).
pub fn enforce_https_or_loopback(raw_url: &str) -> Result<(), McpError> {
    let parsed = Url::parse(raw_url)
        .map_err(|e| McpError::Protocol(scrub_secrets(&format!("invalid URL '{raw_url}': {e}"))))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let host = parsed.host_str().unwrap_or("");
            if matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
                Ok(())
            } else {
                Err(McpError::Protocol(scrub_secrets(&format!(
                    "refusing insecure non-HTTPS URL '{raw_url}': HTTPS is required for non-loopback MCP/OAuth endpoints"
                ))))
            }
        }
        other => Err(McpError::Protocol(scrub_secrets(&format!(
            "unsupported URL scheme '{other}' in '{raw_url}': HTTPS is required"
        )))),
    }
}

/// Runs the MCP 2025-06-18 OAuth 2.1 PKCE S256 browser authorization flow against `server_url`
/// and stores the resulting token bundle in the native OS credential store.
#[allow(clippy::too_many_lines)]
pub async fn authenticate_mcp_oauth(
    home_dir: &Path,
    server_name: &str,
    server_url: &str,
    configured_client_id: Option<&str>,
    configured_scope: Option<&str>,
    launch_browser: bool,
) -> Result<McpAuthOutcome, McpError> {
    enforce_https_or_loopback(server_url)?;
    let http = build_http_client()
        .map_err(|e| McpError::Transport(scrub_secrets(&format!("http client: {e}"))))?;
    let resource = canonical_resource(server_url)?;
    let (auth_issuer, prm_scopes) =
        discover_protected_resource(&http, server_url, &resource).await?;
    enforce_https_or_loopback(&auth_issuer)?;
    let meta = discover_auth_server(&http, &auth_issuer).await?;
    enforce_https_or_loopback(&meta.authorization_endpoint)?;
    enforce_https_or_loopback(&meta.token_endpoint)?;
    if let Some(reg_url) = meta.registration_endpoint.as_deref() {
        enforce_https_or_loopback(reg_url)?;
    }

    // Bind ephemeral localhost callback listener.
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
        McpError::Transport(scrub_secrets(&format!("bind OAuth callback listener: {e}")))
    })?;
    let port = listener
        .local_addr()
        .map_err(|e| McpError::Transport(scrub_secrets(&format!("callback addr: {e}"))))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    // Use configured client_id or perform RFC 7591 Dynamic Client Registration.
    let (client_id, client_secret) = if let Some(cid) =
        configured_client_id.filter(|s| !s.trim().is_empty())
    {
        (cid.to_string(), None)
    } else if let Some(reg_url) = meta.registration_endpoint.as_deref() {
        register_oauth_client(&http, reg_url, &redirect_uri, configured_scope).await?
    } else {
        return Err(McpError::Protocol(
            "OAuth server does not advertise registration_endpoint; pass `--client-id` when adding the server".to_string(),
        ));
    };

    let (verifier, challenge) = generate_pkce_s256()?;
    let state = random_urlsafe(24)?;
    let scope = configured_scope
        .map(ToString::to_string)
        .or_else(|| (!prm_scopes.is_empty()).then(|| prm_scopes.join(" ")));

    let mut auth_url = Url::parse(&meta.authorization_endpoint).map_err(|e| {
        McpError::Protocol(scrub_secrets(&format!(
            "invalid authorization_endpoint: {e}"
        )))
    })?;
    {
        let mut qp = auth_url.query_pairs_mut();
        qp.append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", &resource);
        if let Some(sc) = &scope {
            qp.append_pair("scope", sc);
        }
    }

    let url_str = auth_url.to_string();
    let opened = launch_browser && open_browser(&auth_issuer, &url_str);

    let code = wait_for_oauth_callback(listener, &state).await?;

    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id.clone()),
        ("code_verifier", verifier),
        ("resource", resource.clone()),
    ];
    if let Some(secret) = &client_secret {
        form.push(("client_secret", secret.clone()));
    }

    let resp = http
        .post(&meta.token_endpoint)
        .form(&form)
        .send()
        .await
        .map_err(|e| McpError::Transport(scrub_secrets(&format!("token exchange failed: {e}"))))?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .map_err(|e| McpError::Protocol(scrub_secrets(&format!("parse token response: {e}"))))?;
    if !status.is_success() {
        let err_code = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("token_error");
        let desc = body
            .get("error_description")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Err(McpError::Protocol(scrub_secrets(&format!(
            "OAuth token exchange failed ({status} {err_code}): {desc}"
        ))));
    }

    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| McpError::Protocol("token response missing access_token".to_string()))?
        .to_string();
    let refresh_token = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let expires_at_ms = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .map(|sec| Utc::now().timestamp_millis() + sec.saturating_mul(1000));

    let stored = StoredOAuthToken {
        access_token,
        refresh_token,
        expires_at_ms,
        token_endpoint: meta.token_endpoint,
        client_id,
        client_secret,
        resource,
    };
    save_mcp_oauth(home_dir, server_name, &stored)?;

    Ok(McpAuthOutcome {
        message: format!(
            "✓ Authenticated MCP server '{server_name}' via OAuth 2.1 (saved in OS credential store)."
        ),
        opened_url: opened.then_some(url_str),
    })
}

async fn try_refresh_oauth(stored: &StoredOAuthToken) -> Option<StoredOAuthToken> {
    enforce_https_or_loopback(&stored.token_endpoint).ok()?;
    let refresh_token = stored.refresh_token.as_deref()?;
    let http = build_http_client().ok()?;
    let mut form = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh_token.to_string()),
        ("client_id", stored.client_id.clone()),
        ("resource", stored.resource.clone()),
    ];
    if let Some(secret) = &stored.client_secret {
        form.push(("client_secret", secret.clone()));
    }
    let resp = http
        .post(&stored.token_endpoint)
        .form(&form)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)?
        .to_string();
    let new_refresh = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| stored.refresh_token.clone());
    let expires_at_ms = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .map(|sec| Utc::now().timestamp_millis() + sec.saturating_mul(1000));
    Some(StoredOAuthToken {
        access_token,
        refresh_token: new_refresh,
        expires_at_ms,
        token_endpoint: stored.token_endpoint.clone(),
        client_id: stored.client_id.clone(),
        client_secret: stored.client_secret.clone(),
        resource: stored.resource.clone(),
    })
}

#[allow(clippy::struct_field_names)]
struct AuthServerMeta {
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
}

async fn discover_protected_resource(
    http: &reqwest::Client,
    server_url: &str,
    canonical: &str,
) -> Result<(String, Vec<String>), McpError> {
    let parsed = Url::parse(server_url)
        .map_err(|e| McpError::Protocol(scrub_secrets(&format!("invalid MCP server URL: {e}"))))?;
    let origin = parsed.origin().ascii_serialization();
    let suffix = parsed.path().trim_end_matches('/');

    let mut candidates = Vec::new();
    // 1. Check 401 WWW-Authenticate resource_metadata hint if server returns one.
    if let Ok(probe) = http.get(server_url).send().await
        && let Some(www) = probe
            .headers()
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
        && let Some(meta_url) = extract_resource_metadata_url(www)
        && enforce_https_or_loopback(&meta_url).is_ok()
    {
        candidates.push(meta_url);
    }
    if !suffix.is_empty() && suffix != "/" {
        candidates.push(format!(
            "{origin}/.well-known/oauth-protected-resource{suffix}"
        ));
    }
    candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));

    for url in candidates {
        if let Ok(resp) = http.get(&url).send().await
            && resp.status().is_success()
            && let Ok(doc) = resp.json::<Value>().await
        {
            let issuer = doc
                .get("authorization_servers")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .map_or_else(|| origin.clone(), ToString::to_string);
            let scopes = doc
                .get("scopes_supported")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            return Ok((issuer, scopes));
        }
    }
    let _ = canonical;
    Ok((origin, Vec::new()))
}

async fn discover_auth_server(
    http: &reqwest::Client,
    issuer: &str,
) -> Result<AuthServerMeta, McpError> {
    let base = issuer.trim_end_matches('/');
    let candidates = [
        format!("{base}/.well-known/oauth-authorization-server"),
        format!("{base}/.well-known/openid-configuration"),
    ];
    for url in candidates {
        if let Ok(resp) = http.get(&url).send().await
            && resp.status().is_success()
            && let Ok(doc) = resp.json::<Value>().await
            && let (Some(auth_ep), Some(tok_ep)) = (
                doc.get("authorization_endpoint").and_then(Value::as_str),
                doc.get("token_endpoint").and_then(Value::as_str),
            )
        {
            // Enforce S256 PKCE when methods are advertised (MCP 2025-06-18 MUST).
            if let Some(methods) = doc
                .get("code_challenge_methods_supported")
                .and_then(Value::as_array)
                && !methods.is_empty()
                && !methods.iter().any(|m| m.as_str() == Some("S256"))
            {
                return Err(McpError::Protocol(
                    "authorization server does not support PKCE S256".to_string(),
                ));
            }
            return Ok(AuthServerMeta {
                authorization_endpoint: auth_ep.to_string(),
                token_endpoint: tok_ep.to_string(),
                registration_endpoint: doc
                    .get("registration_endpoint")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
            });
        }
    }
    Err(McpError::Protocol(scrub_secrets(&format!(
        "could not discover OAuth authorization metadata for issuer {issuer}"
    ))))
}

async fn register_oauth_client(
    http: &reqwest::Client,
    reg_url: &str,
    redirect_uri: &str,
    scope: Option<&str>,
) -> Result<(String, Option<String>), McpError> {
    let mut payload = json!({
        "client_name": "perturn-cli",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    if let Some(sc) = scope
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("scope".to_string(), Value::String(sc.to_string()));
    }
    let resp = http
        .post(reg_url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| {
            McpError::Transport(scrub_secrets(&format!(
                "OAuth client registration failed: {e}"
            )))
        })?;
    if !resp.status().is_success() {
        return Err(McpError::Protocol(format!(
            "OAuth dynamic client registration failed with HTTP {}",
            resp.status()
        )));
    }
    let doc: Value = resp.json().await.map_err(|e| {
        McpError::Protocol(scrub_secrets(&format!("parse client registration: {e}")))
    })?;
    let client_id = doc
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or_else(|| McpError::Protocol("registration response missing client_id".to_string()))?
        .to_string();
    let client_secret = doc
        .get("client_secret")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    Ok((client_id, client_secret))
}

async fn wait_for_oauth_callback(
    listener: TcpListener,
    expected_state: &str,
) -> Result<String, McpError> {
    let accept = tokio::time::timeout(OAUTH_TIMEOUT, listener.accept())
        .await
        .map_err(|_| {
            McpError::Transport("timed out waiting for OAuth browser callback".to_string())
        })?
        .map_err(|e| McpError::Transport(scrub_secrets(&format!("accept callback: {e}"))))?;
    let (mut sock, _) = accept;

    let mut buf = [0u8; 4096];
    let n = sock
        .read(&mut buf)
        .await
        .map_err(|e| McpError::Transport(scrub_secrets(&format!("read callback: {e}"))))?;
    let req_text = String::from_utf8_lossy(&buf[..n]);
    let target = req_text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/");
    let parsed = Url::parse(&format!("http://127.0.0.1{target}"))
        .map_err(|e| McpError::Protocol(scrub_secrets(&format!("parse callback URL: {e}"))))?;

    let mut code = None;
    let mut state = None;
    let mut err = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => err = Some(v.into_owned()),
            _ => {}
        }
    }

    let (status_line, html) = if let Some(e) = &err {
        (
            "400 Bad Request",
            format!(
                "<html><body><h2>Perturn MCP Sign-In Refused</h2><p>{e}</p><p>You may close this tab.</p></body></html>"
            ),
        )
    } else if state.as_deref() != Some(expected_state) || code.is_none() {
        (
            "400 Bad Request",
            "<html><body><h2>Perturn MCP Sign-In Invalid</h2><p>State mismatch or missing code.</p></body></html>".to_string(),
        )
    } else {
        (
            "200 OK",
            "<html><body><h2>Perturn MCP Connected</h2><p>Authentication complete. Return to your terminal.</p></body></html>".to_string(),
        )
    };

    let http_resp = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    let _ = sock.write_all(http_resp.as_bytes()).await;

    if let Some(e) = err {
        return Err(McpError::Protocol(scrub_secrets(&format!(
            "OAuth provider denied request: {e}"
        ))));
    }
    if state.as_deref() != Some(expected_state) {
        return Err(McpError::Protocol("OAuth state mismatch".to_string()));
    }
    code.ok_or_else(|| McpError::Protocol("OAuth callback missing code".to_string()))
}

pub fn canonical_resource(server_url: &str) -> Result<String, McpError> {
    let mut u = Url::parse(server_url).map_err(|e| {
        McpError::Protocol(scrub_secrets(&format!("invalid URL '{server_url}': {e}")))
    })?;
    u.set_fragment(None);
    let trimmed_path = u.path().trim_end_matches('/').to_string();
    u.set_path(&trimmed_path);
    Ok(u.to_string().trim_end_matches('/').to_string())
}

fn extract_resource_metadata_url(www_auth: &str) -> Option<String> {
    let lower = www_auth.to_ascii_lowercase();
    let idx = lower.find("resource_metadata=")?;
    let rest = www_auth[idx + "resource_metadata=".len()..].trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        Some(quoted[..end].to_string())
    } else {
        let end = rest.find([',', ' ']).unwrap_or(rest.len());
        Some(rest[..end].to_string())
    }
}

fn generate_pkce_s256() -> Result<(String, String), McpError> {
    let verifier = random_urlsafe(32)?;
    let hashed = digest(&SHA256, verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(hashed.as_ref());
    Ok((verifier, challenge))
}

fn random_urlsafe(len: usize) -> Result<String, McpError> {
    let mut bytes = vec![0u8; len];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| McpError::Transport("CSPRNG failure".to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_resource_and_pkce_s256_are_spec_compliant() {
        assert_eq!(
            canonical_resource("https://MCP.Example.com/v1/mcp/#frag").expect("canonical"),
            "https://mcp.example.com/v1/mcp"
        );
        let (verifier, challenge) = generate_pkce_s256().expect("pkce");
        assert!(verifier.len() >= 43);
        assert_eq!(challenge.len(), 43); // 32-byte SHA-256 base64url without padding
        assert_eq!(
            extract_resource_metadata_url(
                r#"Bearer realm="mcp", resource_metadata="https://srv.test/.well-known/oauth-protected-resource""#
            ),
            Some("https://srv.test/.well-known/oauth-protected-resource".to_string())
        );
    }

    #[test]
    fn enforce_https_or_loopback_rejects_remote_http_and_allows_https_and_loopback() {
        assert!(enforce_https_or_loopback("https://mcp.example.com/v1").is_ok());
        assert!(enforce_https_or_loopback("http://127.0.0.1:8080/mcp").is_ok());
        assert!(enforce_https_or_loopback("http://localhost:3000/oauth").is_ok());
        assert!(enforce_https_or_loopback("http://[::1]:9000/token").is_ok());
        assert!(enforce_https_or_loopback("http://evil.example/mcp").is_err());
        assert!(enforce_https_or_loopback("ftp://example.com/mcp").is_err());
    }

    #[test]
    fn oauth_token_round_trips_base64_and_loads_legacy_raw_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tok = StoredOAuthToken {
            access_token: "tok_access_123".to_string(),
            refresh_token: Some("tok_refresh_456".to_string()),
            expires_at_ms: Some(9_999_999_999_000),
            token_endpoint: "https://auth.example.com/token".to_string(),
            client_id: "client_1".to_string(),
            client_secret: None,
            resource: "https://mcp.example.com".to_string(),
        };
        save_mcp_oauth(dir.path(), "srv-b64", &tok).expect("save oauth");
        let loaded = load_mcp_oauth(dir.path(), "srv-b64").expect("load oauth");
        assert_eq!(loaded.access_token, "tok_access_123");
        assert_eq!(loaded.refresh_token.as_deref(), Some("tok_refresh_456"));

        // Verify legacy raw JSON stored in the File fallback still loads cleanly.
        let legacy_dir = mcp_secret_dir(dir.path(), "srv-legacy");
        std::fs::create_dir_all(&legacy_dir).expect("mkdir");
        let raw_json = serde_json::to_string(&tok).expect("json");
        std::fs::write(legacy_dir.join("context.token"), raw_json).expect("write legacy");
        let legacy_loaded = load_mcp_oauth(dir.path(), "srv-legacy").expect("load legacy");
        assert_eq!(legacy_loaded.access_token, "tok_access_123");
    }
}
