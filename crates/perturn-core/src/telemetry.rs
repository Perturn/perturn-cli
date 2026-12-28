//! OpenTelemetry (OTLP/HTTP JSON) trace exporter and deterministic eval replay harness.
//!
//! - [`OtlpTracer`] reads `OTEL_EXPORTER_OTLP_ENDPOINT` and becomes a zero-overhead no-op when
//!   unset. When enabled, it records spans for turns, LLM steps, tool calls, and subagents,
//!   serializing standard OTLP/HTTP JSON (`resourceSpans -> scopeSpans -> spans`) and flushing
//!   asynchronously to `<endpoint>/v1/traces` on a best-effort basis without ever failing a turn.
//! - [`EvalSpec`], [`EvalCase`], [`EvalTranscript`], [`evaluate_transcript`], [`EvalReport`],
//!   and [`format_eval_report`] provide deterministic JSON/TOML replay evaluation of agent outputs.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// Standard OpenTelemetry environment variable for the OTLP collector base URL.
pub const OTEL_ENDPOINT_ENV: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
/// Standard OpenTelemetry environment variable for overriding the reported service name.
pub const OTEL_SERVICE_NAME_ENV: &str = "OTEL_SERVICE_NAME";
/// Default service name embedded in OTLP resource attributes.
pub const DEFAULT_SERVICE_NAME: &str = "perturn-cli";

const OTLP_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
const SPAN_KIND_INTERNAL: u8 = 1;
const STATUS_CODE_OK: u8 = 1;
const STATUS_CODE_ERROR: u8 = 2;

/// Structured trace span representing a turn, LLM step, tool call, or subagent execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanRecord {
    pub trace_id: String,
    pub span_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub name: String,
    pub start_time_unix_nano: u64,
    pub end_time_unix_nano: u64,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    pub status_ok: bool,
}

impl SpanRecord {
    /// Creates a new completed span record with explicit timestamps.
    pub fn new(
        trace_id: impl Into<String>,
        span_id: impl Into<String>,
        parent_span_id: Option<String>,
        name: impl Into<String>,
        start_time_unix_nano: u64,
        end_time_unix_nano: u64,
    ) -> Self {
        Self {
            trace_id: trace_id.into(),
            span_id: span_id.into(),
            parent_span_id,
            name: name.into(),
            start_time_unix_nano,
            end_time_unix_nano,
            attributes: BTreeMap::new(),
            status_ok: true,
        }
    }

    /// Attaches a string attribute to this span.
    #[must_use]
    pub fn with_attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    /// Sets whether the span completed without error.
    #[must_use]
    pub const fn with_status_ok(mut self, ok: bool) -> Self {
        self.status_ok = ok;
        self
    }
}

/// In-flight span builder returned by [`OtlpTracer::start_span`] when tracing is enabled.
#[derive(Debug, Clone)]
pub struct ActiveSpan {
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    name: String,
    start_time_unix_nano: u64,
    attributes: BTreeMap<String, String>,
    status_ok: bool,
}

impl ActiveSpan {
    /// Returns this span's trace ID (32 lowercase hex characters).
    pub fn trace_id(&self) -> &str {
        &self.trace_id
    }

    /// Returns this span's span ID (16 lowercase hex characters).
    pub fn span_id(&self) -> &str {
        &self.span_id
    }

    /// Inserts or updates a string attribute on the active span.
    pub fn set_attribute(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.attributes.insert(key.into(), value.into());
    }

    /// Marks the active span as failed (`status_ok = false`) and optionally records an error note.
    pub fn mark_error(&mut self, detail: Option<&str>) {
        self.status_ok = false;
        if let Some(msg) = detail {
            self.attributes
                .insert("error.message".to_string(), msg.to_string());
        }
    }

    /// Completes the span using the current wall-clock timestamp.
    pub fn finish(self) -> SpanRecord {
        let end_time_unix_nano = unix_time_nanos().max(self.start_time_unix_nano);
        SpanRecord {
            trace_id: self.trace_id,
            span_id: self.span_id,
            parent_span_id: self.parent_span_id,
            name: self.name,
            start_time_unix_nano: self.start_time_unix_nano,
            end_time_unix_nano,
            attributes: self.attributes,
            status_ok: self.status_ok,
        }
    }
}

#[derive(Debug)]
struct OtlpInner {
    traces_url: String,
    service_name: String,
    http: reqwest::Client,
    pending: Mutex<Vec<SpanRecord>>,
}

/// Best-effort OpenTelemetry OTLP/HTTP JSON trace exporter.
///
/// When `OTEL_EXPORTER_OTLP_ENDPOINT` is unset, `inner` is `None` so every method is a
/// zero-allocation no-op.
#[derive(Debug, Clone, Default)]
pub struct OtlpTracer {
    inner: Option<Arc<OtlpInner>>,
}

impl OtlpTracer {
    /// Constructs a completely disabled no-op tracer with zero overhead.
    pub const fn disabled() -> Self {
        Self { inner: None }
    }

    /// Reads `OTEL_EXPORTER_OTLP_ENDPOINT` (and optionally `OTEL_SERVICE_NAME`) from the process
    /// environment. Returns a no-op tracer when `OTEL_EXPORTER_OTLP_ENDPOINT` is unset or blank.
    pub fn from_env() -> Self {
        let endpoint = std::env::var(OTEL_ENDPOINT_ENV).ok();
        let service_name = std::env::var(OTEL_SERVICE_NAME_ENV)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_string());
        Self::new(endpoint, service_name)
    }

    /// Constructs a tracer targeting `endpoint` (or no-op if `None` / empty).
    pub fn new(endpoint: Option<String>, service_name: impl Into<String>) -> Self {
        let Some(raw_endpoint) = endpoint.and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }) else {
            return Self::disabled();
        };

        let Ok(http) = reqwest::Client::builder()
            .timeout(OTLP_FLUSH_TIMEOUT)
            .build()
        else {
            return Self::disabled();
        };

        let traces_url = normalize_traces_url(&raw_endpoint);
        let svc = service_name.into();
        let service_name = if svc.trim().is_empty() {
            DEFAULT_SERVICE_NAME.to_string()
        } else {
            svc
        };

        Self {
            inner: Some(Arc::new(OtlpInner {
                traces_url,
                service_name,
                http,
                pending: Mutex::new(Vec::new()),
            })),
        }
    }

    /// Returns `true` when an OTLP endpoint is configured.
    pub const fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Returns the resolved OTLP traces endpoint URL (`<endpoint>/v1/traces`) when enabled.
    pub fn traces_url(&self) -> Option<&str> {
        self.inner.as_deref().map(|i| i.traces_url.as_str())
    }

    /// Starts an active span when enabled, or returns `None` immediately when disabled.
    pub fn start_span(
        &self,
        trace_id: impl Into<String>,
        parent_span_id: Option<String>,
        name: impl Into<String>,
    ) -> Option<ActiveSpan> {
        self.inner.as_ref()?;
        Some(ActiveSpan {
            trace_id: trace_id.into(),
            span_id: new_span_id(),
            parent_span_id,
            name: name.into(),
            start_time_unix_nano: unix_time_nanos(),
            attributes: BTreeMap::new(),
            status_ok: true,
        })
    }

    /// Starts a root turn span (`perturn.turn`) when enabled.
    pub fn start_turn_span(&self, turn_id: &str, mode: &str) -> Option<ActiveSpan> {
        let mut span = self.start_span(new_trace_id(), None, "perturn.turn")?;
        span.set_attribute("perturn.kind", "turn");
        span.set_attribute("perturn.turn_id", turn_id);
        span.set_attribute("perturn.turn_mode", mode);
        Some(span)
    }

    /// Starts an LLM step span (`perturn.llm.step`) attached to a parent turn trace.
    pub fn start_llm_step_span(
        &self,
        trace_id: &str,
        parent_span_id: Option<&str>,
        provider: &str,
        model: &str,
    ) -> Option<ActiveSpan> {
        let mut span = self.start_span(
            trace_id,
            parent_span_id.map(str::to_string),
            "perturn.llm.step",
        )?;
        span.set_attribute("perturn.kind", "llm_step");
        span.set_attribute("gen_ai.system", provider);
        span.set_attribute("gen_ai.request.model", model);
        Some(span)
    }

    /// Starts a tool call span (`perturn.tool.<name>`) attached to a parent trace.
    pub fn start_tool_span(
        &self,
        trace_id: &str,
        parent_span_id: Option<&str>,
        tool_name: &str,
        tool_use_id: &str,
    ) -> Option<ActiveSpan> {
        let mut span = self.start_span(
            trace_id,
            parent_span_id.map(str::to_string),
            format!("perturn.tool.{tool_name}"),
        )?;
        span.set_attribute("perturn.kind", "tool_call");
        span.set_attribute("perturn.tool.name", tool_name);
        span.set_attribute("perturn.tool.use_id", tool_use_id);
        Some(span)
    }

    /// Starts a subagent span (`perturn.subagent`) attached to a parent trace.
    pub fn start_subagent_span(
        &self,
        trace_id: &str,
        parent_span_id: Option<&str>,
        subagent_id: &str,
        label: &str,
    ) -> Option<ActiveSpan> {
        let mut span = self.start_span(
            trace_id,
            parent_span_id.map(str::to_string),
            "perturn.subagent",
        )?;
        span.set_attribute("perturn.kind", "subagent");
        span.set_attribute("perturn.subagent.id", subagent_id);
        span.set_attribute("perturn.subagent.label", label);
        Some(span)
    }

    /// Queues a completed span for export. No-op when tracing is disabled.
    pub fn record_span(&self, span: SpanRecord) {
        let Some(inner) = self.inner.as_ref() else {
            return;
        };
        if let Ok(mut guard) = inner.pending.lock() {
            guard.push(span);
        }
    }

    /// Completes an optional [`ActiveSpan`] and queues it for export.
    pub fn finish_span(&self, span: Option<ActiveSpan>) {
        if let Some(active) = span {
            self.record_span(active.finish());
        }
    }

    /// Drains all currently queued spans without sending them over the network.
    pub fn take_pending(&self) -> Vec<SpanRecord> {
        let Some(inner) = self.inner.as_ref() else {
            return Vec::new();
        };
        inner
            .pending
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }

    /// Flushes all queued spans to `<endpoint>/v1/traces` asynchronously.
    ///
    /// Best-effort: transport and HTTP errors are logged at debug level and never propagated.
    pub async fn flush(&self) {
        let Some(inner) = self.inner.as_ref() else {
            return;
        };
        let spans = self.take_pending();
        if spans.is_empty() {
            return;
        }
        let payload = build_otlp_payload(&inner.service_name, &spans);
        let result = inner
            .http
            .post(&inner.traces_url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&payload)
            .send()
            .await;

        match result {
            Ok(resp) if !resp.status().is_success() => {
                tracing::debug!(
                    status = %resp.status(),
                    url = %inner.traces_url,
                    span_count = spans.len(),
                    "OTLP trace export returned non-success status"
                );
            }
            Err(err) => {
                tracing::debug!(
                    error = %err,
                    url = %inner.traces_url,
                    span_count = spans.len(),
                    "OTLP trace export failed (ignored)"
                );
            }
            Ok(_) => {}
        }
    }

    /// Spawns a fire-and-forget Tokio task to flush all queued spans without blocking the turn.
    pub fn flush_background(&self) {
        if self.inner.is_none() {
            return;
        }
        let tracer = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                tracer.flush().await;
            });
        }
    }
}

/// Generates a random 128-bit W3C trace ID encoded as 32 lowercase hex characters.
pub fn new_trace_id() -> String {
    Uuid::new_v4().simple().to_string()
}

/// Generates a random 64-bit W3C span ID encoded as 16 lowercase hex characters.
pub fn new_span_id() -> String {
    let bytes = *Uuid::new_v4().as_bytes();
    let mut out = String::with_capacity(16);
    for b in &bytes[..8] {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Returns current Unix timestamp in nanoseconds (saturating at `u64::MAX`).
pub fn unix_time_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Normalizes an OTLP base endpoint URL to its `/v1/traces` HTTP ingestion path.
pub fn normalize_traces_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/traces") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1/traces")
    }
}

/// Builds a standard OTLP/HTTP JSON (`ExportTraceServiceRequest`) payload from `spans`.
pub fn build_otlp_payload(service_name: &str, spans: &[SpanRecord]) -> Value {
    let encoded_spans: Vec<Value> = spans
        .iter()
        .map(|span| {
            let attributes: Vec<Value> = span
                .attributes
                .iter()
                .map(|(key, val)| {
                    json!({
                        "key": key,
                        "value": { "stringValue": val }
                    })
                })
                .collect();

            let mut obj = serde_json::Map::new();
            obj.insert("traceId".to_string(), json!(span.trace_id));
            obj.insert("spanId".to_string(), json!(span.span_id));
            if let Some(parent) = &span.parent_span_id {
                obj.insert("parentSpanId".to_string(), json!(parent));
            }
            obj.insert("name".to_string(), json!(span.name));
            obj.insert("kind".to_string(), json!(SPAN_KIND_INTERNAL));
            obj.insert(
                "startTimeUnixNano".to_string(),
                json!(span.start_time_unix_nano.to_string()),
            );
            obj.insert(
                "endTimeUnixNano".to_string(),
                json!(span.end_time_unix_nano.to_string()),
            );
            obj.insert("attributes".to_string(), Value::Array(attributes));
            obj.insert(
                "status".to_string(),
                json!({
                    "code": if span.status_ok { STATUS_CODE_OK } else { STATUS_CODE_ERROR }
                }),
            );
            Value::Object(obj)
        })
        .collect();

    json!({
        "resourceSpans": [
            {
                "resource": {
                    "attributes": [
                        {
                            "key": "service.name",
                            "value": { "stringValue": service_name }
                        },
                        {
                            "key": "service.version",
                            "value": { "stringValue": env!("CARGO_PKG_VERSION") }
                        }
                    ]
                },
                "scopeSpans": [
                    {
                        "scope": {
                            "name": "perturn-core",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "spans": encoded_spans
                    }
                ]
            }
        ]
    })
}

// ---------------------------------------------------------------------------
// Deterministic Eval Replay Harness
// ---------------------------------------------------------------------------

/// Suite of deterministic evaluation test cases loaded from JSON or TOML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalSpec {
    #[serde(default)]
    pub suite_name: Option<String>,
    #[serde(default)]
    pub cases: Vec<EvalCase>,
}

impl EvalSpec {
    /// Parses an [`EvalSpec`] from a JSON string.
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw).map_err(|err| format!("invalid JSON eval suite: {err}"))
    }

    /// Parses an [`EvalSpec`] from a TOML string.
    pub fn from_toml_str(raw: &str) -> Result<Self, String> {
        toml::from_str(raw).map_err(|err| format!("invalid TOML eval suite: {err}"))
    }

    /// Loads an [`EvalSpec`] from disk, selecting JSON or TOML based on file extension (with
    /// content-based fallback when the extension is unrecognized).
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|err| format!("failed to read eval suite {}: {err}", path.display()))?;
        match path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("json") => Self::from_json_str(&raw),
            Some("toml") => Self::from_toml_str(&raw),
            _ => Self::from_json_str(&raw).or_else(|json_err| {
                Self::from_toml_str(&raw).map_err(|toml_err| {
                    format!("failed to parse eval suite as JSON ({json_err}) or TOML ({toml_err})")
                })
            }),
        }
    }
}

/// Single deterministic evaluation test case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCase {
    pub name: String,
    pub prompt: String,
    #[serde(default)]
    pub expected_substrings: Vec<String>,
    #[serde(default)]
    pub forbidden_substrings: Vec<String>,
    #[serde(default)]
    pub expected_tools: Vec<String>,
    #[serde(default)]
    pub max_turns: Option<usize>,
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
}

/// Captured transcript summary produced by running an [`EvalCase`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EvalTranscript {
    pub assistant_text: String,
    #[serde(default)]
    pub called_tools: Vec<String>,
    pub turns: usize,
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

/// Deterministic pass/fail outcome for a single [`EvalCase`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCaseResult {
    pub case_name: String,
    pub passed: bool,
    pub failures: Vec<String>,
    pub turns: usize,
    pub cost_usd: Option<f64>,
    pub called_tools: Vec<String>,
}

/// Aggregated evaluation report across all cases in a suite.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalReport {
    pub suite_name: String,
    pub total_cases: usize,
    pub passed_cases: usize,
    pub failed_cases: usize,
    pub total_turns: usize,
    pub total_cost_usd: f64,
    pub results: Vec<EvalCaseResult>,
}

impl EvalReport {
    /// Aggregates per-case evaluation results into a summary report.
    pub fn from_results(suite_name: impl Into<String>, results: Vec<EvalCaseResult>) -> Self {
        let total_cases = results.len();
        let passed_cases = results.iter().filter(|r| r.passed).count();
        let failed_cases = total_cases.saturating_sub(passed_cases);
        let total_turns = results.iter().map(|r| r.turns).sum();
        let total_cost_usd = results.iter().filter_map(|r| r.cost_usd).sum();
        Self {
            suite_name: suite_name.into(),
            total_cases,
            passed_cases,
            failed_cases,
            total_turns,
            total_cost_usd,
            results,
        }
    }

    /// Returns `true` when every case in the report passed.
    pub const fn all_passed(&self) -> bool {
        self.failed_cases == 0
    }
}

/// Evaluates an actual transcript against an [`EvalCase`] deterministically.
pub fn evaluate_transcript(case: &EvalCase, transcript: &EvalTranscript) -> EvalCaseResult {
    let mut failures = Vec::new();

    for expected in &case.expected_substrings {
        if !transcript.assistant_text.contains(expected.as_str()) {
            failures.push(format!("missing expected substring: {expected:?}"));
        }
    }

    for forbidden in &case.forbidden_substrings {
        if transcript.assistant_text.contains(forbidden.as_str()) {
            failures.push(format!("found forbidden substring: {forbidden:?}"));
        }
    }

    for tool in &case.expected_tools {
        if !transcript.called_tools.iter().any(|called| called == tool) {
            failures.push(format!("expected tool was not called: {tool:?}"));
        }
    }

    if let Some(max_turns) = case.max_turns
        && transcript.turns > max_turns
    {
        failures.push(format!(
            "turn count {} exceeded max_turns {}",
            transcript.turns, max_turns
        ));
    }

    if let Some(max_cost_usd) = case.max_cost_usd
        && let Some(actual_cost) = transcript.cost_usd
        && actual_cost > max_cost_usd
    {
        failures.push(format!(
            "cost ${actual_cost:.4} exceeded max_cost_usd ${max_cost_usd:.4}"
        ));
    }

    EvalCaseResult {
        case_name: case.name.clone(),
        passed: failures.is_empty(),
        failures,
        turns: transcript.turns,
        cost_usd: transcript.cost_usd,
        called_tools: transcript.called_tools.clone(),
    }
}

/// Formats an [`EvalReport`] into a human-readable summary with pass/fail breakdown and failure
/// reasons.
#[allow(clippy::cast_precision_loss)]
pub fn format_eval_report(report: &EvalReport) -> String {
    let pass_rate = if report.total_cases == 0 {
        100.0
    } else {
        (report.passed_cases as f64 / report.total_cases as f64) * 100.0
    };

    let mut out = String::new();
    let _ = writeln!(out, "Eval Suite: {}", report.suite_name);
    let _ = writeln!(
        out,
        "Summary: {}/{} passed ({pass_rate:.1}%), {} failed | turns: {} | total cost: ${:.4}",
        report.passed_cases,
        report.total_cases,
        report.failed_cases,
        report.total_turns,
        report.total_cost_usd
    );

    for res in &report.results {
        let badge = if res.passed { "PASS" } else { "FAIL" };
        let cost_display = res
            .cost_usd
            .map_or_else(|| "n/a".to_string(), |c| format!("${c:.4}"));
        let _ = writeln!(
            out,
            "  [{badge}] {} (turns: {}, cost: {cost_display})",
            res.case_name, res.turns
        );
        for reason in &res.failures {
            let _ = writeln!(out, "    - {reason}");
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_tracer_is_noop() {
        let tracer = OtlpTracer::disabled();
        assert!(!tracer.is_enabled());
        assert!(tracer.traces_url().is_none());
        assert!(tracer.start_turn_span("t1", "agent").is_none());

        tracer.record_span(SpanRecord::new("a", "b", None, "ignored", 1, 2));
        assert_eq!(tracer.take_pending(), Vec::<SpanRecord>::new());
    }

    #[test]
    fn otlp_payload_matches_standard_structure() {
        let mut root = SpanRecord::new(
            "0123456789abcdef0123456789abcdef",
            "0123456789abcdef",
            None,
            "perturn.turn",
            1_700_000_000_000_000_000,
            1_700_000_000_250_000_000,
        )
        .with_attribute("perturn.turn_mode", "agent");
        root.status_ok = true;

        let child = SpanRecord::new(
            "0123456789abcdef0123456789abcdef",
            "fedcba9876543210",
            Some("0123456789abcdef".to_string()),
            "perturn.tool.bash",
            1_700_000_000_050_000_000,
            1_700_000_000_150_000_000,
        )
        .with_attribute("perturn.tool.name", "bash")
        .with_status_ok(false);

        let payload = build_otlp_payload("perturn-cli", &[root, child]);

        let resource_spans = payload["resourceSpans"]
            .as_array()
            .expect("resourceSpans array");
        assert_eq!(resource_spans.len(), 1);

        let res_attrs = resource_spans[0]["resource"]["attributes"]
            .as_array()
            .expect("resource attributes");
        assert!(
            res_attrs.iter().any(|a| {
                a["key"] == "service.name" && a["value"]["stringValue"] == "perturn-cli"
            })
        );

        let scope_spans = resource_spans[0]["scopeSpans"]
            .as_array()
            .expect("scopeSpans array");
        assert_eq!(scope_spans.len(), 1);
        assert_eq!(scope_spans[0]["scope"]["name"], "perturn-core");

        let spans = scope_spans[0]["spans"].as_array().expect("spans array");
        assert_eq!(spans.len(), 2);

        assert_eq!(spans[0]["traceId"], "0123456789abcdef0123456789abcdef");
        assert_eq!(spans[0]["spanId"], "0123456789abcdef");
        assert!(spans[0].get("parentSpanId").is_none());
        assert_eq!(spans[0]["startTimeUnixNano"], "1700000000000000000");
        assert_eq!(spans[0]["endTimeUnixNano"], "1700000000250000000");
        assert_eq!(spans[0]["status"]["code"], 1);

        assert_eq!(spans[1]["parentSpanId"], "0123456789abcdef");
        assert_eq!(spans[1]["name"], "perturn.tool.bash");
        assert_eq!(spans[1]["status"]["code"], 2);
    }

    #[test]
    fn normalizes_traces_endpoint_url() {
        assert_eq!(
            normalize_traces_url("http://localhost:4318"),
            "http://localhost:4318/v1/traces"
        );
        assert_eq!(
            normalize_traces_url("https://otel.example.com/"),
            "https://otel.example.com/v1/traces"
        );
        assert_eq!(
            normalize_traces_url("https://otel.example.com/v1/traces/"),
            "https://otel.example.com/v1/traces"
        );
    }

    #[test]
    fn eval_loads_json_and_toml_and_asserts_pass_and_fail() {
        let json_suite = r#"{
            "suite_name": "smoke",
            "cases": [
                {
                    "name": "read-readme",
                    "prompt": "Summarize README.md",
                    "expected_substrings": ["Perturn", "Rust"],
                    "forbidden_substrings": ["panic!"],
                    "expected_tools": ["read"],
                    "max_turns": 2,
                    "max_cost_usd": 0.05
                }
            ]
        }"#;
        let parsed_json = EvalSpec::from_json_str(json_suite).expect("parse json");
        assert_eq!(parsed_json.cases.len(), 1);

        let toml_suite = r#"
suite_name = "smoke"

[[cases]]
name = "read-readme"
prompt = "Summarize README.md"
expected_substrings = ["Perturn", "Rust"]
forbidden_substrings = ["panic!"]
expected_tools = ["read"]
max_turns = 2
max_cost_usd = 0.05
"#;
        let parsed_toml = EvalSpec::from_toml_str(toml_suite).expect("parse toml");
        assert_eq!(parsed_toml, parsed_json);

        let case = &parsed_toml.cases[0];

        let passing = EvalTranscript {
            assistant_text: "Perturn is a fast Rust coding agent.".to_string(),
            called_tools: vec!["read".to_string()],
            turns: 1,
            cost_usd: Some(0.012),
        };
        let pass_res = evaluate_transcript(case, &passing);
        assert!(pass_res.passed);
        assert_eq!(pass_res.failures, Vec::<String>::new());

        let failing = EvalTranscript {
            assistant_text: "Perturn hit a panic! during lookup.".to_string(),
            called_tools: vec!["grep".to_string()],
            turns: 4,
            cost_usd: Some(0.12),
        };
        let fail_res = evaluate_transcript(case, &failing);
        assert!(!fail_res.passed);
        assert_eq!(fail_res.failures.len(), 5);
        assert!(fail_res.failures.iter().any(|f| f.contains("Rust")));
        assert!(fail_res.failures.iter().any(|f| f.contains("panic!")));
        assert!(fail_res.failures.iter().any(|f| f.contains("read")));
        assert!(fail_res.failures.iter().any(|f| f.contains("max_turns")));
        assert!(fail_res.failures.iter().any(|f| f.contains("max_cost_usd")));

        let report = EvalReport::from_results("smoke", vec![pass_res, fail_res]);
        assert!(!report.all_passed());
        assert_eq!(report.passed_cases, 1);
        assert_eq!(report.failed_cases, 1);
        assert_eq!(report.total_turns, 5);

        let rendered = format_eval_report(&report);
        assert!(rendered.contains("Eval Suite: smoke"));
        assert!(rendered.contains("1/2 passed (50.0%)"));
        assert!(rendered.contains("[PASS] read-readme"));
        assert!(rendered.contains("[FAIL] read-readme"));
    }
}
