//! Unified HTTP streaming LLM client with provider policy enforcement, dynamic header
//! middleware, OpenRouter attribution, and retry/backoff on transient upstream errors.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::StreamExt as _;
use perturn_protocol::WireProtocol;
use reqwest::Client;
use tokio::sync::mpsc;

use crate::anthropic::{ANTHROPIC_VERSION, AnthropicStreamDecoder};
use crate::gemini::GeminiStreamDecoder;
use crate::openai_chat::OpenAiChatStreamDecoder;
use crate::openai_responses::OpenAiResponsesStreamDecoder;
use crate::sse::{SseEvent, SseParser};
use crate::{LlmError, LlmProvider, LlmRequest, ProviderPolicy, StreamEvent};

/// How authentication is sent on the wire for an endpoint.
#[derive(Clone, PartialEq, Eq)]
pub enum AuthScheme {
    Bearer(String),
    AnthropicApiKey(String),
    GoogleApiKey(String),
    None,
}

impl std::fmt::Debug for AuthScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => f.debug_tuple("Bearer").field(&"[REDACTED]").finish(),
            Self::AnthropicApiKey(_) => f
                .debug_tuple("AnthropicApiKey")
                .field(&"[REDACTED]")
                .finish(),
            Self::GoogleApiKey(_) => f.debug_tuple("GoogleApiKey").field(&"[REDACTED]").finish(),
            Self::None => f.write_str("None"),
        }
    }
}

/// Resolved provider target for one LLM call.
#[derive(Debug, Clone)]
pub struct ProviderEndpoint {
    pub base_url: String,
    pub auth: AuthScheme,
}

/// Production HTTP streaming client implementing [`LlmProvider`].
#[derive(Debug, Clone)]
pub struct HttpLlmClient {
    http: Client,
    endpoint: ProviderEndpoint,
    policy: ProviderPolicy,
    max_retries: usize,
}

impl HttpLlmClient {
    pub fn new(http: Client, endpoint: ProviderEndpoint, policy: ProviderPolicy) -> Self {
        Self {
            http,
            endpoint,
            policy,
            max_retries: 3,
        }
    }

    #[must_use]
    pub fn with_max_retries(mut self, max_retries: usize) -> Self {
        self.max_retries = max_retries;
        self
    }

    fn target_url(&self, req: &LlmRequest) -> Result<String, LlmError> {
        let base = self.endpoint.base_url.trim_end_matches('/');
        match req.wire {
            WireProtocol::OpenAiChat => Ok(format!("{base}/chat/completions")),
            WireProtocol::AnthropicMessages => {
                if base.ends_with("/v1") {
                    Ok(format!("{base}/messages"))
                } else {
                    Ok(format!("{base}/v1/messages"))
                }
            }
            WireProtocol::OpenAiResponses => Ok(format!("{base}/responses")),
            WireProtocol::GeminiNative => {
                validate_gemini_model(&req.model)?;
                Ok(format!(
                    "{base}/v1beta/models/{}:streamGenerateContent?alt=sse",
                    req.model
                ))
            }
        }
    }

    fn request_body(req: &LlmRequest) -> serde_json::Value {
        match req.wire {
            WireProtocol::OpenAiChat => crate::openai_chat::build_request_body(req),
            WireProtocol::AnthropicMessages => crate::anthropic::build_request_body(req),
            WireProtocol::OpenAiResponses => crate::openai_responses::build_request_body(req),
            WireProtocol::GeminiNative => crate::gemini::build_request_body(req),
        }
    }

    async fn send_with_retries(&self, req: &LlmRequest) -> Result<reqwest::Response, LlmError> {
        let url = self.target_url(req)?;
        let body = Self::request_body(req);

        for attempt in 0..=self.max_retries {
            let mut builder = self
                .http
                .post(&url)
                .header("accept", "text/event-stream")
                .header("content-type", "application/json")
                .json(&body);

            builder = match &self.endpoint.auth {
                AuthScheme::Bearer(key) => builder.bearer_auth(key),
                AuthScheme::AnthropicApiKey(key) => builder.header("x-api-key", key),
                AuthScheme::GoogleApiKey(key) => builder.header("x-goog-api-key", key),
                AuthScheme::None => builder,
            };

            if req.wire == WireProtocol::AnthropicMessages {
                builder = builder.header("anthropic-version", ANTHROPIC_VERSION);
            }

            // Single canonical Perturn attribution when calling OpenRouter directly.
            if self.endpoint.base_url.contains("openrouter.ai") {
                builder = builder
                    .header("HTTP-Referer", "https://perturn.ai")
                    .header("X-Title", "Perturn");
            }

            for (k, v) in &req.extra_headers {
                builder = builder.header(k.as_str(), v.as_str());
            }

            match builder.send().await {
                Ok(res) if res.status().is_success() => return Ok(res),
                Ok(res) => {
                    let status = res.status().as_u16();
                    let retryable = matches!(status, 429 | 500 | 502 | 503 | 504 | 529);
                    if retryable && attempt < self.max_retries {
                        let retry_after_ms = res
                            .headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|v| v.to_str().ok())
                            .and_then(parse_retry_after_ms);
                        drop(res);
                        let delay_ms = compute_retry_delay_ms(attempt, retry_after_ms);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        continue;
                    }
                    let msg = res.text().await.unwrap_or_default();
                    let scrubbed = scrub_error_secrets(msg.trim());
                    let summary = if scrubbed.chars().count() > 300 {
                        let prefix: String = scrubbed.chars().take(297).collect();
                        format!("{prefix}...")
                    } else if scrubbed.is_empty() {
                        format!("HTTP {status}")
                    } else {
                        scrubbed
                    };
                    return Err(LlmError::HttpStatus {
                        status,
                        message: summary,
                        retryable,
                    });
                }
                Err(err) => {
                    if attempt < self.max_retries {
                        let delay_ms = compute_retry_delay_ms(attempt, None);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        continue;
                    }
                    return Err(LlmError::Transport(scrub_error_secrets(&err.to_string())));
                }
            }
        }

        Err(LlmError::Transport("exhausted retry attempts".to_string()))
    }
}

enum WireDecoder {
    OpenAiChat(OpenAiChatStreamDecoder),
    Anthropic(AnthropicStreamDecoder),
    OpenAiResponses(OpenAiResponsesStreamDecoder),
    Gemini(GeminiStreamDecoder),
}

impl WireDecoder {
    fn new(wire: WireProtocol) -> Self {
        match wire {
            WireProtocol::OpenAiChat => Self::OpenAiChat(OpenAiChatStreamDecoder::default()),
            WireProtocol::AnthropicMessages => Self::Anthropic(AnthropicStreamDecoder::default()),
            WireProtocol::OpenAiResponses => {
                Self::OpenAiResponses(OpenAiResponsesStreamDecoder::default())
            }
            WireProtocol::GeminiNative => Self::Gemini(GeminiStreamDecoder::default()),
        }
    }

    fn decode(&mut self, sse: &SseEvent) -> Result<Vec<StreamEvent>, LlmError> {
        match self {
            Self::OpenAiChat(d) => d.decode(sse),
            Self::Anthropic(d) => d.decode(sse),
            Self::OpenAiResponses(d) => d.decode(sse),
            Self::Gemini(d) => d.decode(sse),
        }
    }

    fn finish(&mut self) -> Vec<StreamEvent> {
        match self {
            Self::OpenAiChat(d) => d.finish(),
            Self::Anthropic(d) => d.finish(),
            Self::OpenAiResponses(d) => d.finish(),
            Self::Gemini(d) => d.finish(),
        }
    }
}

#[async_trait]
impl LlmProvider for HttpLlmClient {
    #[allow(clippy::too_many_lines)]
    async fn stream(
        &self,
        req: &LlmRequest,
    ) -> Result<mpsc::Receiver<Result<StreamEvent, LlmError>>, LlmError> {
        if !self.policy.is_allowed(&req.provider) {
            return Err(LlmError::ProviderDisallowed {
                provider: req.provider.clone(),
            });
        }

        let response = self.send_with_retries(req).await?;
        let header_meta = extract_router_headers(response.headers());
        let wire = req.wire;
        let perturn_decision_probe = if req.provider.eq_ignore_ascii_case("perturn") {
            req.extra_headers.get("X-Omp-Session").cloned().map(|sid| {
                (
                    self.http.clone(),
                    self.endpoint.base_url.clone(),
                    self.endpoint.auth.clone(),
                    sid,
                )
            })
        } else {
            None
        };
        let (tx, rx) = mpsc::channel(64);

        tokio::spawn(async move {
            if let Some(meta) = header_meta
                && tx.send(Ok(meta)).await.is_err()
            {
                return;
            }
            let mut parser = SseParser::new();
            let mut decoder = WireDecoder::new(wire);
            let mut bytes_stream = response.bytes_stream();
            let mut pending_done: Option<StreamEvent> = None;

            while let Some(item) = bytes_stream.next().await {
                match item {
                    Ok(chunk) => {
                        for sse in parser.push(&chunk) {
                            match decoder.decode(&sse) {
                                Ok(events) => {
                                    for ev in events {
                                        if matches!(ev, StreamEvent::Done { .. }) {
                                            pending_done = Some(ev);
                                            continue;
                                        }
                                        if tx.send(Ok(ev)).await.is_err() {
                                            return;
                                        }
                                    }
                                }
                                Err(err) => {
                                    let _ = tx.send(Err(err)).await;
                                    return;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        let _ = tx
                            .send(Err(LlmError::Transport(scrub_error_secrets(
                                &err.to_string(),
                            ))))
                            .await;
                        return;
                    }
                }
            }

            for sse in parser.finish() {
                match decoder.decode(&sse) {
                    Ok(events) => {
                        for ev in events {
                            if matches!(ev, StreamEvent::Done { .. }) {
                                pending_done = Some(ev);
                                continue;
                            }
                            if tx.send(Ok(ev)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err)).await;
                        return;
                    }
                }
            }

            if let Some((http, base_url, auth, session_id)) = perturn_decision_probe
                && let Some(meta) =
                    fetch_perturn_router_decision(&http, &base_url, &auth, &session_id).await
                && tx.send(Ok(meta)).await.is_err()
            {
                return;
            }

            if let Some(done) = pending_done {
                let _ = tx.send(Ok(done)).await;
            } else {
                for ev in decoder.finish() {
                    if tx.send(Ok(ev)).await.is_err() {
                        return;
                    }
                }
            }
        });

        Ok(rx)
    }

    async fn list_models(&self) -> Vec<String> {
        let base = self.endpoint.base_url.trim_end_matches('/');
        let is_gemini = base.contains("generativelanguage.googleapis.com");
        let models_url = if is_gemini {
            format!("{base}/v1beta/models")
        } else if base.ends_with("/v1") {
            format!("{base}/models")
        } else {
            format!("{base}/v1/models")
        };

        let catalog_url = if !is_gemini && matches!(self.endpoint.auth, AuthScheme::Bearer(_)) {
            if base.ends_with("/v1") {
                Some(format!("{base}/router/catalog"))
            } else {
                Some(format!("{base}/v1/router/catalog"))
            }
        } else {
            None
        };

        let apply_auth = |req: reqwest::RequestBuilder| -> reqwest::RequestBuilder {
            match &self.endpoint.auth {
                AuthScheme::Bearer(key) => req.bearer_auth(key),
                AuthScheme::AnthropicApiKey(key) => req
                    .header("x-api-key", key)
                    .header("anthropic-version", ANTHROPIC_VERSION),
                AuthScheme::GoogleApiKey(key) => req.header("x-goog-api-key", key),
                AuthScheme::None => req,
            }
        };

        // Include `x-omp-client-version` so Perturn's `/v1/models` returns served models
        // (`perturn/<model>`) alongside router lanes whenever the team gate is open.
        let models_fut = async {
            let req = apply_auth(
                self.http
                    .get(&models_url)
                    .header("x-omp-client-version", env!("CARGO_PKG_VERSION"))
                    .timeout(Duration::from_secs(10)),
            );
            let Ok(resp) = req.send().await else {
                return Vec::new();
            };
            if !resp.status().is_success() {
                return Vec::new();
            }
            let Ok(body) = resp.json::<serde_json::Value>().await else {
                return Vec::new();
            };
            parse_models_endpoint_body(&body)
        };

        // On Perturn, `/v1/router/catalog` returns the full policy-admitted model catalog
        // for the user's subscription (including team upstreams), whereas `/v1/models` only
        // lists routing lanes and served models. Non-Perturn endpoints return 404 and are ignored.
        let catalog_fut = async {
            let Some(url) = catalog_url else {
                return Vec::new();
            };
            let req = apply_auth(self.http.get(&url).timeout(Duration::from_secs(10)));
            let Ok(resp) = req.send().await else {
                return Vec::new();
            };
            if !resp.status().is_success() {
                return Vec::new();
            }
            let Ok(body) = resp.json::<serde_json::Value>().await else {
                return Vec::new();
            };
            parse_router_catalog_body(&body)
        };

        let (from_models, from_catalog) = tokio::join!(models_fut, catalog_fut);
        merge_dedup_models(from_models, from_catalog)
    }
}

fn parse_models_endpoint_body(body: &serde_json::Value) -> Vec<String> {
    let mut models = Vec::new();
    // OpenAI / Perturn / OpenRouter / Anthropic / Ollama format: `{ "data": [{ "id": "..." }] }`
    if let Some(arr) = body.get("data").and_then(serde_json::Value::as_array) {
        for item in arr {
            if let Some(id) = item.get("id").and_then(serde_json::Value::as_str)
                && !id.trim().is_empty()
            {
                models.push(id.trim().to_string());
            }
        }
    }
    // Google Gemini format: `{ "models": [{ "name": "models/gemini-2.5-pro" }] }`
    if let Some(arr) = body.get("models").and_then(serde_json::Value::as_array) {
        for item in arr {
            if let Some(name) = item.get("name").and_then(serde_json::Value::as_str) {
                let clean = name.strip_prefix("models/").unwrap_or(name).trim();
                if !clean.is_empty() {
                    models.push(clean.to_string());
                }
            }
        }
    }
    models
}

fn parse_router_catalog_body(body: &serde_json::Value) -> Vec<String> {
    let Some(arr) = body.get("models").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        // Respect policy admission: skip models explicitly marked `admitted: false`.
        if item.get("admitted").and_then(serde_json::Value::as_bool) == Some(false) {
            continue;
        }
        let slug = item
            .get("slug")
            .or_else(|| item.get("id"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(s) = slug {
            out.push(s.to_string());
        }
    }
    out
}

fn merge_dedup_models(primary: Vec<String>, secondary: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::with_capacity(primary.len() + secondary.len());
    let mut out = Vec::with_capacity(primary.len() + secondary.len());
    for m in primary.into_iter().chain(secondary) {
        if seen.insert(m.clone()) {
            out.push(m);
        }
    }
    out
}

fn extract_router_headers(headers: &reqwest::header::HeaderMap) -> Option<StreamEvent> {
    let get = |names: &[&str]| -> Option<String> {
        for name in names {
            if let Some(val) = headers
                .get(*name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(val.to_string());
            }
        }
        None
    };

    let model = get(&[
        "x-router-model",
        "x-omp-model",
        "x-selected-model",
        "x-served-model",
    ]);
    let tier = get(&["x-router-tier", "x-omp-tier"]);
    let cost_usd = get(&["x-router-cost", "x-omp-cost-usd"]).and_then(|s| s.parse::<f64>().ok());

    if model.is_some() || tier.is_some() || cost_usd.is_some() {
        Some(StreamEvent::ResponseMeta {
            model,
            tier,
            cost_usd,
        })
    } else {
        None
    }
}

/// Best-effort lookup of the latest non-wasted Perturn router ledger entry for `session_id`
/// (`GET /v1/router/decisions?limit=5&session=<id>`) so the footer displays the exact chosen
/// model, tier, and real reported USD cost.
async fn fetch_perturn_router_decision(
    http: &reqwest::Client,
    base_url: &str,
    auth: &AuthScheme,
    session_id: &str,
) -> Option<StreamEvent> {
    let trimmed = base_url.trim_end_matches('/');
    let url = format!("{trimmed}/router/decisions?limit=5&session={session_id}");
    let mut req = http.get(&url).timeout(Duration::from_secs(2));
    if let AuthScheme::Bearer(key) = auth {
        req = req.bearer_auth(key);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    let entries = body.get("entries")?.as_array()?;
    let entry = entries.iter().find(|e| {
        !e.get("wasted")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    })?;

    let model = entry
        .get("servedSlug")
        .or_else(|| entry.get("slug"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let tier = entry
        .get("tier")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let cost_usd = entry.get("reportedUsd").and_then(serde_json::Value::as_f64);

    if model.is_some() || tier.is_some() || cost_usd.is_some() {
        Some(StreamEvent::ResponseMeta {
            model,
            tier,
            cost_usd,
        })
    } else {
        None
    }
}

/// Maximum delay honored from an upstream `Retry-After` header (60 seconds).
const MAX_RETRY_AFTER_MS: u64 = 60_000;
/// Maximum base exponential backoff delay when `Retry-After` is absent (16 seconds).
const MAX_BACKOFF_BASE_MS: u64 = 16_000;

/// Parses an HTTP `Retry-After` header value into milliseconds, clamped to `0..=60_000`.
///
/// Supports both integer delta-seconds (e.g. `Retry-After: 5`) and RFC 7231 IMF-fixdate
/// HTTP-date timestamps (e.g. `Wed, 21 Oct 2015 07:28:00 GMT`).
pub(crate) fn parse_retry_after_ms(raw: &str) -> Option<u64> {
    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    parse_retry_after_ms_at(raw, now_secs)
}

fn parse_retry_after_ms_at(raw: &str, now_unix_secs: u64) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs.saturating_mul(1000).min(MAX_RETRY_AFTER_MS));
    }
    let target_secs = parse_http_date_unix_secs(trimmed)?;
    let delta_secs = target_secs.saturating_sub(now_unix_secs);
    Some(delta_secs.saturating_mul(1000).min(MAX_RETRY_AFTER_MS))
}

/// Parses an RFC 7231 IMF-fixdate (`Day, DD Mon YYYY HH:MM:SS GMT`) into Unix epoch seconds.
fn parse_http_date_unix_secs(raw: &str) -> Option<u64> {
    let mut parts = raw.split_ascii_whitespace();
    let _dow = parts.next()?;
    let day: u32 = parts.next()?.parse().ok()?;
    let mon_str = parts.next()?;
    let year: i64 = parts.next()?.parse().ok()?;
    let hms = parts.next()?;
    let tz = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !tz.eq_ignore_ascii_case("GMT") && !tz.eq_ignore_ascii_case("UTC") {
        return None;
    }
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let month: u32 = match mon_str.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return None,
    };
    if day == 0 || day > max_day {
        return None;
    }

    let mut time_parts = hms.split(':');
    let hour: u64 = time_parts.next()?.parse().ok()?;
    let minute: u64 = time_parts.next()?.parse().ok()?;
    let second: u64 = time_parts.next()?.parse().ok()?;
    if time_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    // Civil date to days since 1970-01-01 (Howard Hinnant algorithm).
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let days_u64 = u64::try_from(days).ok()?;

    days_u64
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)
}

/// Computes the retry delay in milliseconds: honors a clamped `Retry-After` header when present,
/// or falls back to capped exponential backoff (`500ms * 2^attempt.min(5)`, max 16s) plus up to
/// +25% lightweight jitter to prevent thundering herds during parallel `/batch` fan-outs.
pub(crate) fn compute_retry_delay_ms(attempt: usize, retry_after_ms: Option<u64>) -> u64 {
    if let Some(ms) = retry_after_ms {
        return ms.min(MAX_RETRY_AFTER_MS);
    }
    let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
    let base_ms = (500u64 << shift).min(MAX_BACKOFF_BASE_MS);
    let max_jitter_ms = base_ms / 4;
    base_ms.saturating_add(lightweight_jitter_ms(attempt, max_jitter_ms))
}

static JITTER_COUNTER: AtomicU64 = AtomicU64::new(0);

fn lightweight_jitter_ms(attempt: usize, max_jitter_ms: u64) -> u64 {
    if max_jitter_ms == 0 {
        return 0;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u64, |d| u64::from(d.subsec_nanos()));
    let seq = JITTER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut x = nanos
        ^ ((attempt as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
        ^ seq.wrapping_mul(0xD1B5_4A32_D192_ED03);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    x % (max_jitter_ms + 1)
}

fn validate_gemini_model(model: &str) -> Result<(), LlmError> {
    if model.is_empty()
        || model.contains("..")
        || model.contains('?')
        || model.contains('#')
        || model.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(LlmError::Transport(format!(
            "invalid Gemini model identifier: '{}'",
            scrub_error_secrets(model)
        )));
    }
    Ok(())
}

/// Redacts common credential patterns (`Bearer <tok>`, `sk-...`, `amrt_...`, `amrs_...`,
/// `amrr_...`, `amrctx_...`, `key=...`) from upstream HTTP error bodies and transport errors.
pub fn scrub_error_secrets(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;

    while i < raw.len() {
        let rest = &raw[i..];
        let prev_is_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');

        if !prev_is_ident
            && rest.len() > 6
            && rest.as_bytes()[..6].eq_ignore_ascii_case(b"bearer")
            && rest.as_bytes()[6].is_ascii_whitespace()
        {
            let mut ws_end = 6;
            while ws_end < rest.len() && rest.as_bytes()[ws_end].is_ascii_whitespace() {
                ws_end += 1;
            }
            let tok_end = scan_token_end(rest, ws_end, |c| {
                !c.is_whitespace() && !matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | '}' | ']')
            });
            if tok_end > ws_end {
                out.push_str(&rest[..ws_end]);
                out.push_str("[REDACTED]");
                i += tok_end;
                continue;
            }
        }

        if !prev_is_ident
            && let Some(prefix) = ["sk-", "amrt_", "amrs_", "amrr_", "amrctx_"]
                .into_iter()
                .find(|p| rest.starts_with(p))
        {
            let tok_end = scan_token_end(rest, prefix.len(), |c| {
                c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
            });
            if tok_end > prefix.len() {
                out.push_str("[REDACTED]");
                i += tok_end;
                continue;
            }
        }

        if rest.len() > 4
            && rest.as_bytes()[..4].eq_ignore_ascii_case(b"key=")
            && (i == 0 || !bytes[i - 1].is_ascii_alphabetic())
        {
            let val_end = scan_token_end(rest, 4, |c| {
                c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '~' | '%' | '+' | '/')
            });
            if val_end > 4 {
                out.push_str(&rest[..4]);
                out.push_str("[REDACTED]");
                i += val_end;
                continue;
            }
        }

        let Some(ch) = rest.chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn scan_token_end(s: &str, start: usize, pred: impl Fn(char) -> bool) -> usize {
    let mut end = start;
    for ch in s[start..].chars() {
        if pred(ch) {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_protocol::Message;
    use std::collections::BTreeMap;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    async fn serve_sse(expected_path_contains: &'static str, sse_body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock sse");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    req.contains(expected_path_contains),
                    "expected path containing {expected_path_contains}, got:\n{req}"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse_body}",
                    sse_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    fn test_http() -> Client {
        Client::builder().no_proxy().build().expect("http")
    }

    async fn collect_events(
        mut rx: mpsc::Receiver<Result<StreamEvent, LlmError>>,
    ) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev.expect("stream event"));
        }
        events
    }

    #[tokio::test]
    async fn openai_chat_streams_thinking_text_and_tool_call() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"plan\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.rs\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
            "data: [DONE]\n\n"
        );
        let url = serve_sse("/chat/completions", sse).await;
        let client = HttpLlmClient::new(
            test_http(),
            ProviderEndpoint {
                base_url: url,
                auth: AuthScheme::Bearer("k".to_string()),
            },
            ProviderPolicy::AllowAll,
        );
        let req = LlmRequest {
            provider: "perturn".to_string(),
            wire: WireProtocol::OpenAiChat,
            model: "auto".to_string(),
            system_prompt: "sys".to_string(),
            messages: vec![Message::user_text("hi")],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
            extra_headers: BTreeMap::new(),
        };
        let events = collect_events(client.stream(&req).await.expect("stream")).await;
        assert!(events.contains(&StreamEvent::ThinkingDelta("plan".to_string())));
        assert!(events.contains(&StreamEvent::TextDelta("Hello ".to_string())));
        assert!(events.contains(&StreamEvent::ToolCallStart {
            id: "call_1".to_string(),
            name: "read".to_string(),
        }));
        assert!(events.contains(&StreamEvent::ToolCallEnd {
            id: "call_1".to_string(),
        }));
    }

    #[tokio::test]
    async fn anthropic_streams_signed_thinking_and_tool_use() {
        let sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":20,\"cache_read_input_tokens\":15}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_xyz\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"grep\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pattern\\\":\\\"fn\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let url = serve_sse("/v1/messages", sse).await;
        let client = HttpLlmClient::new(
            test_http(),
            ProviderEndpoint {
                base_url: url,
                auth: AuthScheme::AnthropicApiKey("k".to_string()),
            },
            ProviderPolicy::AllowAll,
        );
        let req = LlmRequest {
            provider: "anthropic".to_string(),
            wire: WireProtocol::AnthropicMessages,
            model: "claude-sonnet-4".to_string(),
            system_prompt: "sys".to_string(),
            messages: vec![Message::user_text("hi")],
            tools: vec![],
            max_tokens: Some(1024),
            reasoning_effort: None,
            extra_headers: BTreeMap::new(),
        };
        let events = collect_events(client.stream(&req).await.expect("stream")).await;
        assert!(events.contains(&StreamEvent::ThinkingDelta("hmm".to_string())));
        assert!(events.contains(&StreamEvent::ThinkingSignature("sig_xyz".to_string())));
        assert!(events.contains(&StreamEvent::ToolCallStart {
            id: "tu_1".to_string(),
            name: "grep".to_string(),
        }));
        assert!(events.contains(&StreamEvent::ToolCallEnd {
            id: "tu_1".to_string(),
        }));
    }

    #[tokio::test]
    async fn openai_responses_streams_text_reasoning_and_function_call() {
        let sse = concat!(
            "event: response.reasoning_summary_text.delta\ndata: {\"delta\":\"step1\"}\n\n",
            "event: response.output_text.delta\ndata: {\"delta\":\"Answer\"}\n\n",
            "event: response.output_item.added\ndata: {\"item\":{\"type\":\"function_call\",\"id\":\"fc_item\",\"call_id\":\"call_r1\",\"name\":\"glob\"}}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_item\",\"delta\":\"{\\\"pattern\\\":\\\"*.rs\\\"}\"}\n\n",
            "event: response.output_item.done\ndata: {\"item\":{\"type\":\"function_call\",\"id\":\"fc_item\",\"call_id\":\"call_r1\"}}\n\n",
            "event: response.completed\ndata: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":4}}}\n\n"
        );
        let url = serve_sse("/responses", sse).await;
        let client = HttpLlmClient::new(
            test_http(),
            ProviderEndpoint {
                base_url: url,
                auth: AuthScheme::Bearer("k".to_string()),
            },
            ProviderPolicy::AllowAll,
        );
        let req = LlmRequest {
            provider: "openai".to_string(),
            wire: WireProtocol::OpenAiResponses,
            model: "gpt-5".to_string(),
            system_prompt: "sys".to_string(),
            messages: vec![Message::user_text("hi")],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
            extra_headers: BTreeMap::new(),
        };
        let events = collect_events(client.stream(&req).await.expect("stream")).await;
        assert!(events.contains(&StreamEvent::ThinkingDelta("step1".to_string())));
        assert!(events.contains(&StreamEvent::TextDelta("Answer".to_string())));
        assert!(events.contains(&StreamEvent::ToolCallStart {
            id: "call_r1".to_string(),
            name: "glob".to_string(),
        }));
        assert!(events.contains(&StreamEvent::ToolCallEnd {
            id: "call_r1".to_string(),
        }));
    }

    #[tokio::test]
    async fn gemini_streams_thought_signature_and_function_call() {
        let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"reasoning\",\"thoughtSignature\":\"gsig_1\"},{\"text\":\"Done\"},{\"functionCall\":{\"id\":\"gc_1\",\"name\":\"read\",\"args\":{\"path\":\"Cargo.toml\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":30,\"candidatesTokenCount\":8,\"cachedContentTokenCount\":10}}\n\n";
        let url = serve_sse(
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            sse,
        )
        .await;
        let client = HttpLlmClient::new(
            test_http(),
            ProviderEndpoint {
                base_url: url,
                auth: AuthScheme::GoogleApiKey("k".to_string()),
            },
            ProviderPolicy::AllowAll,
        );
        let req = LlmRequest {
            provider: "gemini".to_string(),
            wire: WireProtocol::GeminiNative,
            model: "gemini-2.5-pro".to_string(),
            system_prompt: "sys".to_string(),
            messages: vec![Message::user_text("hi")],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
            extra_headers: BTreeMap::new(),
        };
        let events = collect_events(client.stream(&req).await.expect("stream")).await;
        assert!(events.contains(&StreamEvent::ThinkingDelta("reasoning".to_string())));
        assert!(events.contains(&StreamEvent::ThinkingSignature("gsig_1".to_string())));
        assert!(events.contains(&StreamEvent::TextDelta("Done".to_string())));
        assert!(events.contains(&StreamEvent::ToolCallStart {
            id: "gc_1".to_string(),
            name: "read".to_string(),
        }));
        assert!(events.contains(&StreamEvent::ToolCallEnd {
            id: "gc_1".to_string(),
        }));
    }

    #[tokio::test]
    async fn fail_closed_policy_blocks_disallowed_provider_before_io() {
        let client = HttpLlmClient::new(
            test_http(),
            ProviderEndpoint {
                base_url: "http://127.0.0.1:1".to_string(),
                auth: AuthScheme::None,
            },
            ProviderPolicy::AllowList(vec!["perturn".to_string()]),
        );
        let req = LlmRequest {
            provider: "openai".to_string(),
            wire: WireProtocol::OpenAiResponses,
            model: "gpt-5".to_string(),
            system_prompt: String::new(),
            messages: vec![],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
            extra_headers: BTreeMap::new(),
        };
        let err = client.stream(&req).await.expect_err("must block");
        assert!(matches!(err, LlmError::ProviderDisallowed { .. }));
    }

    #[test]
    fn router_catalog_merges_admitted_models_and_skips_denied() {
        let from_models = parse_models_endpoint_body(&serde_json::json!({
            "data": [
                { "id": "auto" },
                { "id": "perturn/claude-sonnet-4" }
            ]
        }));
        let from_catalog = parse_router_catalog_body(&serde_json::json!({
            "models": [
                { "slug": "perturn/claude-sonnet-4", "admitted": true },
                { "slug": "anthropic/claude-opus-4", "admitted": true },
                { "slug": "openai/gpt-5.2-codex", "admitted": true },
                { "slug": "blocked/secret-model", "admitted": false }
            ]
        }));
        let merged = merge_dedup_models(from_models, from_catalog);
        assert_eq!(
            merged,
            vec![
                "auto",
                "perturn/claude-sonnet-4",
                "anthropic/claude-opus-4",
                "openai/gpt-5.2-codex",
            ]
        );
    }

    #[test]
    fn auth_scheme_debug_redacts_all_secrets() {
        let cases = [
            (
                AuthScheme::Bearer("sk-super-secret-bearer".to_string()),
                "sk-super-secret-bearer",
            ),
            (
                AuthScheme::AnthropicApiKey("sk-ant-secret-key".to_string()),
                "sk-ant-secret-key",
            ),
            (
                AuthScheme::GoogleApiKey("AIzaSySecretGoogleKey".to_string()),
                "AIzaSySecretGoogleKey",
            ),
        ];
        for (scheme, secret) in cases {
            let formatted = format!("{scheme:?}");
            assert!(
                !formatted.contains(secret),
                "Debug output leaked secret: {formatted}"
            );
            assert!(
                formatted.contains("[REDACTED]"),
                "Debug output missing redaction marker: {formatted}"
            );
        }
        assert_eq!(format!("{:?}", AuthScheme::None), "None");
    }

    #[test]
    fn scrub_error_secrets_redacts_tokens_and_query_keys() {
        let input = "HTTP 401 Authorization: Bearer my_jwt.token.val; invalid sk-proj-abc123_XYZ and amrt_live_999 and amrs_setup_111 at https://api.example/v1?alt=sse&key=AIzaSySecret123 (task-manager ok)";
        let scrubbed = scrub_error_secrets(input);
        assert!(!scrubbed.contains("my_jwt.token.val"));
        assert!(!scrubbed.contains("sk-proj-abc123_XYZ"));
        assert!(!scrubbed.contains("amrt_live_999"));
        assert!(!scrubbed.contains("amrs_setup_111"));
        assert!(!scrubbed.contains("AIzaSySecret123"));
        assert!(scrubbed.contains("Bearer [REDACTED]"));
        assert!(scrubbed.contains("key=[REDACTED]"));
        assert!(scrubbed.contains("task-manager ok"));
    }

    #[tokio::test]
    async fn gemini_rejects_malformed_model_slugs_before_network() {
        let client = HttpLlmClient::new(
            test_http(),
            ProviderEndpoint {
                base_url: "http://127.0.0.1:1".to_string(),
                auth: AuthScheme::GoogleApiKey("AIzaSyTestSecret".to_string()),
            },
            ProviderPolicy::AllowAll,
        );
        for bad_model in [
            "",
            "../admin",
            "gemini-2.5-pro?key=evil",
            "gemini-2.5-pro#frag",
            "gemini 2.5 pro",
            "gemini\n2.5",
        ] {
            let req = LlmRequest {
                provider: "gemini".to_string(),
                wire: WireProtocol::GeminiNative,
                model: bad_model.to_string(),
                system_prompt: String::new(),
                messages: vec![],
                tools: vec![],
                max_tokens: None,
                reasoning_effort: None,
                extra_headers: BTreeMap::new(),
            };
            let err = client
                .stream(&req)
                .await
                .expect_err("malformed Gemini model must be rejected");
            let msg = err.to_string();
            assert!(
                msg.contains("invalid Gemini model identifier"),
                "unexpected error for `{bad_model:?}`: {msg}"
            );
            assert!(!msg.contains("evil"), "error leaked query key: {msg}");
        }
    }

    #[test]
    fn parse_retry_after_ms_handles_delta_seconds_whitespace_clamping_and_http_dates() {
        assert_eq!(parse_retry_after_ms("0"), Some(0));
        assert_eq!(parse_retry_after_ms("5"), Some(5_000));
        assert_eq!(parse_retry_after_ms("  12  "), Some(12_000));
        assert_eq!(parse_retry_after_ms("60"), Some(60_000));
        assert_eq!(parse_retry_after_ms("120"), Some(60_000));
        assert_eq!(parse_retry_after_ms("999999999"), Some(60_000));

        // Invalid headers return None.
        assert_eq!(parse_retry_after_ms(""), None);
        assert_eq!(parse_retry_after_ms("   "), None);
        assert_eq!(parse_retry_after_ms("-5"), None);
        assert_eq!(parse_retry_after_ms("not-a-date"), None);
        assert_eq!(parse_retry_after_ms("Wed, 31 Feb 2026 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after_ms("Wed, 21 Oct 2015 07:28:00 PST"), None);

        // RFC 7231 HTTP-date: Wed, 21 Oct 2015 07:28:00 GMT == 1_445_412_480
        let target_unix = 1_445_412_480u64;
        assert_eq!(
            parse_retry_after_ms_at("Wed, 21 Oct 2015 07:28:00 GMT", target_unix - 15),
            Some(15_000)
        );
        // Past HTTP-date clamps to 0ms.
        assert_eq!(
            parse_retry_after_ms_at("Wed, 21 Oct 2015 07:28:00 GMT", target_unix + 30),
            Some(0)
        );
        // Far-future HTTP-date clamps to 60_000ms.
        assert_eq!(
            parse_retry_after_ms_at("Wed, 21 Oct 2015 07:28:00 GMT", target_unix - 300),
            Some(60_000)
        );
        // Live `parse_retry_after_ms` on a historical HTTP-date returns Some(0).
        assert_eq!(
            parse_retry_after_ms("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(0)
        );
    }

    #[test]
    fn compute_retry_delay_ms_respects_retry_after_and_jittered_backoff_bounds() {
        assert_eq!(compute_retry_delay_ms(0, Some(0)), 0);
        assert_eq!(compute_retry_delay_ms(0, Some(3_500)), 3_500);
        assert_eq!(compute_retry_delay_ms(2, Some(90_000)), 60_000);

        let expected_bases = [
            (0usize, 500u64),
            (1, 1_000),
            (2, 2_000),
            (3, 4_000),
            (4, 8_000),
            (5, 16_000),
            (9, 16_000),
        ];
        for (attempt, base) in expected_bases {
            let max_with_jitter = base + base / 4;
            for _ in 0..8 {
                let delay = compute_retry_delay_ms(attempt, None);
                assert!(
                    (base..=max_with_jitter).contains(&delay),
                    "attempt {attempt}: delay {delay}ms outside [{base}, {max_with_jitter}]"
                );
            }
        }

        // Counter-mixed jitter should vary across rapid consecutive calls even on coarse clocks.
        let samples: std::collections::HashSet<u64> =
            (0..16).map(|_| lightweight_jitter_ms(2, 1_000)).collect();
        assert!(
            samples.len() > 1,
            "expected varied jitter values across rapid calls, got {samples:?}"
        );
    }

    #[tokio::test]
    async fn retries_429_honoring_zero_retry_after_header() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind retry test");
        let port = listener.local_addr().expect("addr").port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        tokio::spawn(async move {
            for i in 0..2 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    if i == 0 {
                        let body = "rate limited";
                        let resp = format!(
                            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                            sse.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                }
            }
        });

        let client = HttpLlmClient::new(
            test_http(),
            ProviderEndpoint {
                base_url: format!("http://127.0.0.1:{port}"),
                auth: AuthScheme::Bearer("k".to_string()),
            },
            ProviderPolicy::AllowAll,
        );
        let req = LlmRequest {
            provider: "openai".to_string(),
            wire: WireProtocol::OpenAiChat,
            model: "gpt-5".to_string(),
            system_prompt: "sys".to_string(),
            messages: vec![Message::user_text("hi")],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
            extra_headers: BTreeMap::new(),
        };
        let events = collect_events(client.stream(&req).await.expect("retry succeeded")).await;
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(events.contains(&StreamEvent::TextDelta("ok".to_string())));
    }
}
