//! Native `web_fetch` and `web_search` tools with strict SSRF protection, domain policy
//! enforcement, response size/timeout caps, and HTML-to-text cleanup.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;
use perturn_protocol::ToolResultContent;
use reqwest::Client;
use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::{Host, Url};

use crate::sandbox::SandboxMode;
use crate::truncate::{DEFAULT_MAX_OUTPUT_BYTES, bound_output};
use crate::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};

/// Maximum HTTP response payload accepted by `web_fetch` / `web_search` (1 MiB).
pub const MAX_FETCH_BYTES: usize = 1024 * 1024;
/// Per-request HTTP timeout (15 seconds).
pub const FETCH_TIMEOUT_SECS: u64 = 15;
const MAX_REDIRECTS: usize = 5;
const USER_AGENT: &str = "perturn-cli/0.1 (+https://perturn.ai)";

/// Domain allow/deny & offline policy governing native web tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPolicy {
    #[serde(default)]
    pub allow_domains: Vec<String>,
    #[serde(default)]
    pub deny_domains: Vec<String>,
    #[serde(default)]
    pub offline: bool,
}

/// One structured result returned by [`WebSearchTool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// Validates a target URL against scheme restrictions (HTTP/HTTPS only), SSRF IP/hostname
/// blocklists, and [`WebPolicy`] allow/deny rules.
pub fn validate_url(raw_url: &str, policy: &WebPolicy) -> Result<Url, String> {
    if policy.offline {
        return Err("web access is disabled by offline policy".to_string());
    }

    let parsed = Url::parse(raw_url.trim()).map_err(|e| format!("invalid URL: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "unsupported URL scheme '{other}' (only http and https are allowed)"
            ));
        }
    }

    let host = parsed
        .host()
        .ok_or_else(|| "URL is missing a host".to_string())?;
    let host_text = match host {
        Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if is_blocked_hostname(&lower) {
                return Err(format!("SSRF guard blocked host '{lower}'"));
            }
            if let Ok(ip) = lower.parse::<IpAddr>()
                && is_blocked_ip(ip)
            {
                return Err(format!("SSRF guard blocked IP '{ip}'"));
            }
            lower
        }
        Host::Ipv4(ip) => {
            if is_blocked_ipv4(ip) {
                return Err(format!("SSRF guard blocked private/local IPv4 '{ip}'"));
            }
            ip.to_string()
        }
        Host::Ipv6(ip) => {
            if is_blocked_ipv6(ip) {
                return Err(format!("SSRF guard blocked private/local IPv6 '{ip}'"));
            }
            ip.to_string()
        }
    };

    check_domain_policy(&host_text, policy)?;
    Ok(parsed)
}

fn check_domain_policy(host: &str, policy: &WebPolicy) -> Result<(), String> {
    if policy
        .deny_domains
        .iter()
        .any(|pat| domain_matches(host, pat))
    {
        return Err(format!("domain '{host}' is blocked by deny_domains policy"));
    }
    if !policy.allow_domains.is_empty()
        && !policy
            .allow_domains
            .iter()
            .any(|pat| domain_matches(host, pat))
    {
        return Err(format!(
            "domain '{host}' is not listed in allow_domains policy"
        ));
    }
    Ok(())
}

fn domain_matches(host: &str, pattern: &str) -> bool {
    let clean_host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let clean_pat = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    if clean_pat.is_empty() {
        return false;
    }
    if clean_pat == "*" {
        return true;
    }
    if let Some(suffix) = clean_pat.strip_prefix("*.") {
        return clean_host == suffix || clean_host.ends_with(&format!(".{suffix}"));
    }
    if let Some(suffix) = clean_pat.strip_prefix('.') {
        return clean_host == suffix || clean_host.ends_with(&format!(".{suffix}"));
    }
    clean_host == clean_pat || clean_host.ends_with(&format!(".{clean_pat}"))
}

fn is_blocked_hostname(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host.strip_suffix(".local").is_some()
        || host.ends_with(".internal")
        || host == "metadata"
        || host == "metadata.google.internal"
        || host == "ip6-localhost"
        || host == "ip6-loopback"
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    let is_this_network = a == 0; // 0.0.0.0/8 ("this host on this network")
    let is_cgnat = a == 100 && (b & 0b1100_0000) == 64; // 100.64.0.0/10
    let is_benchmark = a == 198 && (b == 18 || b == 19); // 198.18.0.0/15
    let is_reserved = a >= 240; // 240.0.0.0/4
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || is_this_network
        || is_cgnat
        || is_benchmark
        || is_reserved
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(v4);
    }
    let segs = ip.segments();
    // Deprecated IPv4-compatible IPv6 addresses (`::a.b.c.d`).
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
        let [a, b] = segs[6].to_be_bytes();
        let [c, d] = segs[7].to_be_bytes();
        return is_blocked_ipv4(Ipv4Addr::new(a, b, c, d));
    }
    // NAT64 well-known prefix (`64:ff9b::/96`) and local-use prefix (`64:ff9b:1::/48`).
    let is_nat64_well_known = segs[0] == 0x0064
        && segs[1] == 0xff9b
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0;
    let is_nat64_local = segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001;
    let first_seg = segs[0];
    let is_unique_local = (first_seg & 0xfe00) == 0xfc00; // fc00::/7
    let is_link_local = (first_seg & 0xffc0) == 0xfe80; // fe80::/10
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_nat64_well_known
        || is_nat64_local
        || is_unique_local
        || is_link_local
}

async fn verify_dns_not_private(url: &Url) -> Result<Vec<SocketAddr>, ToolError> {
    let port = url.port_or_known_default().unwrap_or(80);
    let Some(host) = url.host() else {
        return Err(ToolError::InvalidInput("URL missing host".to_string()));
    };
    match host {
        Host::Ipv4(ip) => {
            if is_blocked_ipv4(ip) {
                return Err(ToolError::Execution(format!(
                    "SSRF guard blocked private/local IPv4 {ip}"
                )));
            }
            Ok(vec![SocketAddr::new(IpAddr::V4(ip), port)])
        }
        Host::Ipv6(ip) => {
            if is_blocked_ipv6(ip) {
                return Err(ToolError::Execution(format!(
                    "SSRF guard blocked private/local IPv6 {ip}"
                )));
            }
            Ok(vec![SocketAddr::new(IpAddr::V6(ip), port)])
        }
        Host::Domain(domain) => {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((domain, port))
                .await
                .map_err(|e| {
                    ToolError::Execution(format!("DNS resolution failed for '{domain}': {e}"))
                })?
                .collect();
            if addrs.is_empty() {
                return Err(ToolError::Execution(format!(
                    "DNS resolution returned no addresses for '{domain}'"
                )));
            }
            for addr in &addrs {
                if is_blocked_ip(addr.ip()) {
                    return Err(ToolError::Execution(format!(
                        "SSRF guard blocked DNS resolution of '{domain}' to private/local IP {}",
                        addr.ip()
                    )));
                }
            }
            Ok(addrs)
        }
    }
}

fn build_client_for_hop(url: &Url, validated_addrs: &[SocketAddr]) -> Result<Client, String> {
    let mut builder = Client::builder()
        .timeout(Duration::from_secs(FETCH_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(USER_AGENT);
    if let Some(Host::Domain(domain)) = url.host() {
        builder = builder.resolve_to_addrs(domain, validated_addrs);
    }
    builder
        .build()
        .map_err(|e| format!("build HTTP client: {e}"))
}

async fn fetch_guarded_bytes(
    initial_url: Url,
    policy: &WebPolicy,
) -> Result<(Url, String, Vec<u8>), String> {
    let mut current = initial_url;

    for hop in 0..=MAX_REDIRECTS {
        let validated_addrs = verify_dns_not_private(&current)
            .await
            .map_err(|e| e.to_string())?;
        let client = build_client_for_hop(&current, &validated_addrs)?;
        let mut resp = client
            .get(current.clone())
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {e}"))?;

        if resp.status().is_redirection() {
            if hop == MAX_REDIRECTS {
                return Err("too many HTTP redirects".to_string());
            }
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "redirect response missing Location header".to_string())?;
            let next_raw = current
                .join(location)
                .map_err(|e| format!("invalid redirect Location '{location}': {e}"))?;
            current = validate_url(next_raw.as_str(), policy)?;
            continue;
        }

        if !resp.status().is_success() {
            return Err(format!(
                "HTTP {} for {}",
                resp.status().as_u16(),
                current.as_str()
            ));
        }

        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("read HTTP body: {e}"))?
        {
            let remaining = MAX_FETCH_BYTES.saturating_sub(buf.len());
            if remaining == 0 {
                break;
            }
            let take = chunk.len().min(remaining);
            buf.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                break;
            }
        }
        return Ok((current, content_type, buf));
    }

    Err("redirect loop exceeded maximum hops".to_string())
}

/// Converts an HTML document into clean, readable plain text by removing `<script>`, `<style>`,
/// `<noscript>`, comments, and markup tags while decoding common HTML entities.
pub fn html_to_text(html: &str) -> String {
    let stripped = strip_html_blocks(html);
    let mut raw_text = String::with_capacity(stripped.len());
    let mut chars = stripped.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '<' {
            let mut tag = String::new();
            for tc in chars.by_ref() {
                if tc == '>' {
                    break;
                }
                tag.push(tc);
            }
            if is_block_break_tag(&tag) {
                raw_text.push('\n');
            }
        } else {
            raw_text.push(ch);
        }
    }

    let decoded = decode_html_entities(&raw_text);
    collapse_whitespace(&decoded)
}

fn strip_html_blocks(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let rest_lower = &lower[i..];
        if rest_lower.starts_with("<!--") {
            if let Some(end) = rest_lower.find("-->") {
                i += end + 3;
                continue;
            }
            break;
        }
        if let Some(close_tag) = hidden_block_close_tag(rest_lower) {
            if let Some(end) = rest_lower.find(close_tag) {
                i += end + close_tag.len();
                continue;
            }
            break;
        }
        let ch = html[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn hidden_block_close_tag(rest_lower: &str) -> Option<&'static str> {
    for (open, close) in [
        ("<script", "</script>"),
        ("<style", "</style>"),
        ("<noscript", "</noscript>"),
    ] {
        if let Some(after) = rest_lower.strip_prefix(open)
            && after
                .bytes()
                .next()
                .is_some_and(|b| b == b'>' || b.is_ascii_whitespace() || b == b'/')
        {
            return Some(close);
        }
    }
    None
}

fn is_block_break_tag(raw_tag: &str) -> bool {
    let trimmed = raw_tag.trim().trim_start_matches('/');
    let name = trimmed
        .split(|c: char| c.is_ascii_whitespace() || c == '/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "p" | "div"
            | "br"
            | "hr"
            | "li"
            | "ul"
            | "ol"
            | "tr"
            | "table"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "blockquote"
            | "pre"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
    )
}

fn decode_html_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        if let Some(semi) = rest.find(';')
            && semi <= 12
        {
            let entity = &rest[1..semi];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push_str(&decoded);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".to_string()),
        "lt" => Some("<".to_string()),
        "gt" => Some(">".to_string()),
        "quot" => Some("\"".to_string()),
        "apos" | "#39" | "#x27" => Some("'".to_string()),
        "nbsp" => Some(" ".to_string()),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            let code = u32::from_str_radix(&entity[2..], 16).ok()?;
            char::from_u32(code).map(|c| c.to_string())
        }
        _ if entity.starts_with('#') => {
            let code = entity[1..].parse::<u32>().ok()?;
            char::from_u32(code).map(|c| c.to_string())
        }
        _ => None,
    }
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::new();
    let mut blank_run = 0usize;
    for line in text.lines() {
        let collapsed: Vec<&str> = line.split_whitespace().collect();
        if collapsed.is_empty() {
            blank_run += 1;
            if blank_run == 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&collapsed.join(" "));
        }
    }
    out.trim().to_string()
}

/// Parses structured search results from a DuckDuckGo HTML/lite response page.
pub fn parse_duckduckgo_results(html: &str, max_results: usize) -> Vec<SearchResult> {
    let mut results = Vec::new();
    let mut cursor = 0usize;

    while results.len() < max_results && cursor < html.len() {
        let Some(rel_pos) = html[cursor..].find("result__a") else {
            break;
        };
        let marker_pos = cursor + rel_pos;
        let Some(tag_start) = html[..marker_pos].rfind('<') else {
            cursor = marker_pos + 9;
            continue;
        };
        let Some(tag_end_rel) = html[tag_start..].find('>') else {
            break;
        };
        let open_tag = &html[tag_start..=(tag_start + tag_end_rel)];
        let after_open = tag_start + tag_end_rel + 1;
        let Some(close_rel) = html[after_open..].find("</a>") else {
            break;
        };
        let title = html_to_text(&html[after_open..after_open + close_rel]);
        let href = extract_attr(open_tag, "href").unwrap_or_default();
        let resolved_url = unwrap_ddg_redirect(&href);

        let search_end = html[after_open + close_rel..]
            .find("result__a")
            .map_or(html.len(), |n| after_open + close_rel + n);
        let snippet = extract_ddg_snippet(&html[after_open + close_rel..search_end]);

        if !title.is_empty() && !resolved_url.is_empty() {
            results.push(SearchResult {
                title,
                url: resolved_url,
                snippet,
            });
        }
        cursor = after_open + close_rel + 4;
    }

    results
}

fn extract_ddg_snippet(slice: &str) -> String {
    let Some(pos) = slice.find("result__snippet") else {
        return String::new();
    };
    let Some(open_end) = slice[pos..].find('>') else {
        return String::new();
    };
    let body_start = pos + open_end + 1;
    let body_end = slice[body_start..]
        .find("</a>")
        .or_else(|| slice[body_start..].find("</div>"))
        .or_else(|| slice[body_start..].find("</td>"))
        .unwrap_or(slice.len() - body_start);
    html_to_text(&slice[body_start..body_start + body_end])
}

fn extract_attr(tag: &str, attr_name: &str) -> Option<String> {
    let needle = format!("{attr_name}=");
    let pos = tag.find(&needle)?;
    let rest = &tag[pos + needle.len()..];
    let quote = rest.chars().next()?;
    if quote == '"' || quote == '\'' {
        let inner = &rest[1..];
        let end = inner.find(quote)?;
        Some(decode_html_entities(&inner[..end]))
    } else {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>')
            .unwrap_or(rest.len());
        Some(decode_html_entities(&rest[..end]))
    }
}

fn unwrap_ddg_redirect(raw_href: &str) -> String {
    let trimmed = raw_href.trim();
    let candidate = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_string()
    };
    if let Ok(parsed) = Url::parse(&candidate)
        && parsed
            .host_str()
            .is_some_and(|h| h.contains("duckduckgo.com"))
    {
        for (k, v) in parsed.query_pairs() {
            if k == "uddg" && !v.is_empty() {
                return v.into_owned();
            }
        }
    }
    candidate
}

// ---- Tools ----

/// Native `web_fetch` tool (`read_only: true`).
#[derive(Debug, Clone, Default)]
pub struct WebFetchTool {
    policy: WebPolicy,
}

impl WebFetchTool {
    pub fn new(policy: WebPolicy) -> Self {
        Self { policy }
    }
}

#[async_trait]
impl Tool for WebFetchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_fetch".to_string(),
            description: "Fetch a public HTTP/HTTPS URL, strip HTML into readable plain text, and return bounded content (blocks private/loopback/link-local SSRF targets).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "HTTP or HTTPS URL to fetch" },
                    "max_bytes": { "type": "integer", "minimum": 256, "maximum": 32768, "description": "Optional output byte limit (default 32 KiB)" }
                },
                "required": ["url"]
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if matches!(
            ctx.sandbox_mode,
            SandboxMode::ReadOnly | SandboxMode::WorkspaceOffline
        ) {
            return Ok(ToolOutput::error(format!(
                "web_fetch is disabled under sandbox mode '{}' (no outbound network access)",
                ctx.sandbox_mode
            )));
        }

        let raw_url = input
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ToolError::InvalidInput("missing required string 'url'".into()))?;
        let max_bytes = input
            .get("max_bytes")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .map_or(DEFAULT_MAX_OUTPUT_BYTES, |v| {
                v.clamp(256, DEFAULT_MAX_OUTPUT_BYTES)
            });

        let parsed = match validate_url(raw_url, &self.policy) {
            Ok(u) => u,
            Err(reason) => return Ok(ToolOutput::error(reason)),
        };

        let (final_url, content_type, bytes) = match fetch_guarded_bytes(parsed, &self.policy).await
        {
            Ok(res) => res,
            Err(reason) => return Ok(ToolOutput::error(reason)),
        };

        let raw_text = String::from_utf8_lossy(&bytes);
        let cleaned = if content_type.contains("html") || raw_text.trim_start().starts_with('<') {
            html_to_text(&raw_text)
        } else {
            raw_text.into_owned()
        };

        let formatted = format!("URL: {}\n\n{cleaned}", final_url.as_str());
        let (bounded, overflow_path) = bound_output(&formatted, max_bytes);
        Ok(ToolOutput {
            content: vec![ToolResultContent::Text { text: bounded }],
            is_error: false,
            diff: None,
            overflow_path,
        })
    }
}

/// Native `web_search` tool (`read_only: true`) powered by DuckDuckGo HTML (no API key required).
#[derive(Debug, Clone, Default)]
pub struct WebSearchTool {
    policy: WebPolicy,
}

impl WebSearchTool {
    pub fn new(policy: WebPolicy) -> Self {
        Self { policy }
    }
}

#[async_trait]
impl Tool for WebSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_search".to_string(),
            description: "Search the public web via DuckDuckGo without an API key and return structured top results (title, URL, snippet).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query string" },
                    "max_results": { "type": "integer", "minimum": 1, "maximum": 10, "description": "Maximum number of results to return (default 5)" }
                },
                "required": ["query"]
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if matches!(
            ctx.sandbox_mode,
            SandboxMode::ReadOnly | SandboxMode::WorkspaceOffline
        ) {
            return Ok(ToolOutput::error(format!(
                "web_search is disabled under sandbox mode '{}' (no outbound network access)",
                ctx.sandbox_mode
            )));
        }
        if self.policy.offline {
            return Ok(ToolOutput::error(
                "web_search is disabled by offline policy",
            ));
        }

        let query = input
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidInput("missing required string 'query'".into()))?;
        let max_results = input
            .get("max_results")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .map_or(5, |v| v.clamp(1, 10));

        let mut search_url = Url::parse("https://html.duckduckgo.com/html/")
            .map_err(|e| ToolError::Execution(format!("build search url: {e}")))?;
        search_url.query_pairs_mut().append_pair("q", query);

        // Enforce deny_domains / offline check on the search endpoint itself.
        let endpoint_policy = WebPolicy {
            allow_domains: Vec::new(),
            deny_domains: self.policy.deny_domains.clone(),
            offline: self.policy.offline,
        };
        if let Err(reason) = validate_url(search_url.as_str(), &endpoint_policy) {
            return Ok(ToolOutput::error(reason));
        }

        let (_, _, bytes) = match fetch_guarded_bytes(search_url, &endpoint_policy).await {
            Ok(res) => res,
            Err(reason) => return Ok(ToolOutput::error(reason)),
        };

        let html = String::from_utf8_lossy(&bytes);
        let results = parse_duckduckgo_results(&html, max_results);
        if results.is_empty() {
            return Ok(ToolOutput::text(format!(
                "No web search results found for '{query}'."
            )));
        }

        let mut out = format!("Search results for '{query}':\n");
        for (idx, item) in results.iter().enumerate() {
            let _ = writeln!(out, "{}. {}\n   URL: {}", idx + 1, item.title, item.url);
            if !item.snippet.is_empty() {
                let _ = writeln!(out, "   Snippet: {}", item.snippet);
            }
        }
        let (bounded, overflow_path) = bound_output(&out, DEFAULT_MAX_OUTPUT_BYTES);
        Ok(ToolOutput {
            content: vec![ToolResultContent::Text { text: bounded }],
            is_error: false,
            diff: None,
            overflow_path,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_guard_blocks_loopback_private_link_local_and_non_http() {
        let policy = WebPolicy::default();
        for blocked in [
            "http://127.0.0.1/",
            "http://127.0.0.1:8080/secret",
            "http://0.0.0.1/",
            "http://0.1.2.3/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/admin",
            "http://192.168.1.50/",
            "http://172.16.0.1/",
            "http://100.64.0.1/",
            "http://localhost:3000/",
            "http://sub.localhost/",
            "http://metadata.google.internal/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[64:ff9b::127.0.0.1]/",
            "http://[64:ff9b:1::1]/",
            "http://[fe80::1]/",
            "file:///etc/passwd",
            "ftp://example.com/file",
        ] {
            assert!(
                validate_url(blocked, &policy).is_err(),
                "expected blocked URL: {blocked}"
            );
        }

        assert!(validate_url("https://docs.rs/tokio/latest/tokio/", &policy).is_ok());
    }

    #[test]
    fn web_policy_enforces_offline_allow_and_deny_domains() {
        let offline = WebPolicy {
            offline: true,
            ..WebPolicy::default()
        };
        assert!(validate_url("https://example.com", &offline).is_err());

        let policy = WebPolicy {
            allow_domains: vec!["*.rust-lang.org".to_string(), "docs.rs".to_string()],
            deny_domains: vec!["internal.rust-lang.org".to_string()],
            offline: false,
        };
        assert!(validate_url("https://doc.rust-lang.org/std/", &policy).is_ok());
        assert!(validate_url("https://docs.rs/serde", &policy).is_ok());
        assert!(validate_url("https://internal.rust-lang.org/secret", &policy).is_err());
        assert!(validate_url("https://example.com/", &policy).is_err());
    }

    #[test]
    fn html_to_text_strips_scripts_styles_tags_and_decodes_entities() {
        let html = r#"
            <html>
              <head>
                <style>body { color: red; }</style>
                <script>alert("xss");</script>
              </head>
              <body>
                <!-- hidden comment -->
                <h1>Perturn &amp; Rust</h1>
                <p>Fast &lt;code&gt; intelligence &quot;out of the box&quot;.</p>
              </body>
            </html>
        "#;
        let text = html_to_text(html);
        assert!(!text.contains("alert"));
        assert!(!text.contains("color: red"));
        assert!(!text.contains("hidden comment"));
        assert!(text.contains("Perturn & Rust"));
        assert!(text.contains("Fast <code> intelligence \"out of the box\"."));
    }

    #[test]
    fn duckduckgo_parser_extracts_title_unwrapped_url_and_snippet() {
        let sample = r##"
            <div class="result">
              <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Ftokio">Tokio &mdash; Docs</a>
              <a class="result__snippet" href="#">An async runtime for Rust.</a>
            </div>
        "##;
        let parsed = parse_duckduckgo_results(sample, 5);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].url, "https://docs.rs/tokio");
        assert!(parsed[0].title.contains("Tokio"));
        assert_eq!(parsed[0].snippet, "An async runtime for Rust.");
    }

    #[tokio::test]
    async fn web_tools_refuse_network_under_read_only_and_offline_sandbox() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_ctx =
            ToolContext::new(dir.path().to_path_buf(), perturn_protocol::TurnMode::Agent);

        let fetch = WebFetchTool::new(WebPolicy::default());
        let search = WebSearchTool::new(WebPolicy::default());

        for mode in [SandboxMode::ReadOnly, SandboxMode::WorkspaceOffline] {
            let ctx = base_ctx.with_sandbox_mode(mode);

            let fetch_res = fetch
                .execute(json!({"url": "https://example.com"}), &ctx)
                .await
                .expect("web_fetch result");
            assert!(fetch_res.is_error, "web_fetch must fail in mode {mode}");
            assert!(
                format!("{:?}", fetch_res.content).contains("sandbox mode"),
                "unexpected fetch output: {:?}",
                fetch_res.content
            );

            let search_res = search
                .execute(json!({"query": "rust"}), &ctx)
                .await
                .expect("web_search result");
            assert!(search_res.is_error, "web_search must fail in mode {mode}");
            assert!(
                format!("{:?}", search_res.content).contains("sandbox mode"),
                "unexpected search output: {:?}",
                search_res.content
            );
        }
    }
}
