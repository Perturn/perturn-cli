//! Lightweight, customizable client-side secret redactor using standard public token
//! prefixes, database URL credential detection, user-configured custom patterns, and allowlists.

use globset::{GlobBuilder, GlobMatcher};
use perturn_auth::config::{CustomRedactRule, LocalDlpConfig};
use perturn_protocol::ToolResultContent;

/// One redacted match discovered in an input string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactionHit {
    /// Name of the built-in or user-configured rule that matched.
    pub rule: String,
    /// Original byte span `(start, end)` in the unredacted string.
    pub original_span: (usize, usize),
}

/// Output produced by [`SecretRedactor::redact_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactOutcome {
    pub text: String,
    pub hits: Vec<RedactionHit>,
}

#[derive(Debug, Clone)]
enum CustomMatcher {
    Literal(String),
    Glob {
        matcher: GlobMatcher,
        split_on_equals: bool,
    },
}

#[derive(Debug, Clone)]
struct CompiledCustomRule {
    name: String,
    matcher: CustomMatcher,
}

#[derive(Debug, Clone)]
struct AllowlistEntry {
    raw: String,
    glob: Option<GlobMatcher>,
}

impl AllowlistEntry {
    fn new(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let glob = if has_glob_meta(trimmed) {
            GlobBuilder::new(trimmed)
                .literal_separator(false)
                .build()
                .ok()
                .map(|g| g.compile_matcher())
        } else {
            None
        };
        Some(Self {
            raw: trimmed.to_string(),
            glob,
        })
    }

    fn matches(&self, value: &str) -> bool {
        if value.contains(&self.raw) {
            return true;
        }
        self.glob.as_ref().is_some_and(|g| g.is_match(value))
    }
}

#[derive(Debug, Clone)]
struct CandidateSpan {
    start: usize,
    end: usize,
    rule: String,
    /// Optional wider context (such as the full DB URL) also checked against the allowlist.
    allowlist_context: Option<(usize, usize)>,
}

/// Lightweight, zero-regex-dependency client-side secret redactor.
#[derive(Debug, Clone)]
pub struct SecretRedactor {
    enabled: bool,
    custom_rules: Vec<CompiledCustomRule>,
    allowlist: Vec<AllowlistEntry>,
}

impl SecretRedactor {
    /// Constructs a redactor from [`LocalDlpConfig`].
    pub fn new(config: &LocalDlpConfig) -> Self {
        let custom_rules = config
            .custom_patterns
            .iter()
            .filter_map(compile_custom_rule)
            .collect();
        let allowlist = config
            .allowlist
            .iter()
            .filter_map(|entry| AllowlistEntry::new(entry))
            .collect();
        Self {
            enabled: config.enabled,
            custom_rules,
            allowlist,
        }
    }

    /// Alias for [`Self::new`].
    pub fn from_config(config: &LocalDlpConfig) -> Self {
        Self::new(config)
    }

    /// Constructs a redactor honoring `config.disable_on_perturn` for the active provider.
    pub fn for_provider(config: &LocalDlpConfig, is_perturn_provider: bool) -> Self {
        if !config.is_active_for_provider(is_perturn_provider) {
            return Self::disabled();
        }
        Self::new(config)
    }

    /// Returns a no-op disabled redactor.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            custom_rules: Vec::new(),
            allowlist: Vec::new(),
        }
    }

    /// Returns `true` if this redactor actively scans and redacts content.
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Scans `input` and replaces matched secrets with `[REDACTED:<rule>]`.
    pub fn redact_text(&self, input: &str) -> RedactOutcome {
        if !self.enabled || input.is_empty() {
            return RedactOutcome {
                text: input.to_string(),
                hits: Vec::new(),
            };
        }

        let mut candidates = Vec::new();
        scan_pem_private_keys(input, &mut candidates);
        scan_aws_access_keys(input, &mut candidates);
        scan_github_tokens(input, &mut candidates);
        scan_stripe_live_keys(input, &mut candidates);
        scan_slack_tokens(input, &mut candidates);
        scan_db_url_passwords(input, &mut candidates);
        for rule in &self.custom_rules {
            scan_custom_rule(input, rule, &mut candidates);
        }

        candidates.retain(|cand| !self.is_allowlisted(input, cand));
        if candidates.is_empty() {
            return RedactOutcome {
                text: input.to_string(),
                hits: Vec::new(),
            };
        }

        // Earliest start first; tie-break by longest span so enclosing matches win.
        candidates.sort_by(|a, b| {
            a.start
                .cmp(&b.start)
                .then_with(|| (b.end - b.start).cmp(&(a.end - a.start)))
        });

        let mut out = String::with_capacity(input.len());
        let mut hits = Vec::new();
        let mut cursor = 0usize;

        for cand in candidates {
            if cand.start < cursor || cand.start >= cand.end {
                continue;
            }
            out.push_str(&input[cursor..cand.start]);
            out.push_str("[REDACTED:");
            out.push_str(&cand.rule);
            out.push(']');
            hits.push(RedactionHit {
                rule: cand.rule,
                original_span: (cand.start, cand.end),
            });
            cursor = cand.end;
        }
        out.push_str(&input[cursor..]);

        RedactOutcome { text: out, hits }
    }

    /// Redacts all text blocks in a tool output payload while preserving image blocks unchanged.
    pub fn redact_tool_output(
        &self,
        content: &[ToolResultContent],
    ) -> (Vec<ToolResultContent>, Vec<RedactionHit>) {
        if !self.enabled {
            return (content.to_vec(), Vec::new());
        }
        let mut redacted = Vec::with_capacity(content.len());
        let mut all_hits = Vec::new();
        for item in content {
            match item {
                ToolResultContent::Text { text } => {
                    let outcome = self.redact_text(text);
                    all_hits.extend(outcome.hits);
                    redacted.push(ToolResultContent::Text { text: outcome.text });
                }
                ToolResultContent::Image { .. } => {
                    redacted.push(item.clone());
                }
            }
        }
        (redacted, all_hits)
    }

    fn is_allowlisted(&self, input: &str, cand: &CandidateSpan) -> bool {
        if self.allowlist.is_empty() {
            return false;
        }
        let matched = &input[cand.start..cand.end];
        let ctx_slice = cand.allowlist_context.map(|(s, e)| &input[s..e]);
        self.allowlist
            .iter()
            .any(|entry| entry.matches(matched) || ctx_slice.is_some_and(|ctx| entry.matches(ctx)))
    }
}

fn compile_custom_rule(rule: &CustomRedactRule) -> Option<CompiledCustomRule> {
    let name = rule.name.trim();
    let pattern = rule.pattern.trim();
    if name.is_empty() || pattern.is_empty() {
        return None;
    }
    let matcher = if has_glob_meta(pattern) {
        if let Ok(glob) = GlobBuilder::new(pattern).literal_separator(false).build() {
            CustomMatcher::Glob {
                matcher: glob.compile_matcher(),
                split_on_equals: !pattern.contains('='),
            }
        } else {
            CustomMatcher::Literal(pattern.to_string())
        }
    } else {
        CustomMatcher::Literal(pattern.to_string())
    };
    Some(CompiledCustomRule {
        name: name.to_string(),
        matcher,
    })
}

fn has_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[') || s.contains('{')
}

fn is_token_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
}

fn is_inside_redacted_marker(input: &str, start: usize, end: usize) -> bool {
    let prefix = &input[..start];
    let Some(open) = prefix.rfind("[REDACTED:") else {
        return false;
    };
    if prefix[open..].contains(']') {
        return false;
    }
    input[end..].contains(']')
}

// ---- Built-in generic public secret scanners ----

fn scan_pem_private_keys(input: &str, out: &mut Vec<CandidateSpan>) {
    const BEGIN_PREFIX: &str = "-----BEGIN ";
    const KEY_SUFFIX: &str = "PRIVATE KEY-----";
    const END_PREFIX: &str = "-----END ";

    let mut search_from = 0usize;
    while let Some(rel_begin) = input[search_from..].find(BEGIN_PREFIX) {
        let start = search_from + rel_begin;
        let after_begin = start + BEGIN_PREFIX.len();
        let line_end = input[after_begin..]
            .find('\n')
            .map_or(input.len(), |i| after_begin + i);
        let header_rest = input[after_begin..line_end].trim_end_matches('\r');

        let Some(suffix_rel) = header_rest.find(KEY_SUFFIX) else {
            search_from = after_begin;
            continue;
        };
        let label_part = &header_rest[..suffix_rel];
        if label_part.len() > 48
            || !label_part
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ' || b == b'-')
        {
            search_from = after_begin;
            continue;
        }

        let header_close = after_begin + suffix_rel + KEY_SUFFIX.len();
        // Find matching END marker; if truncated before END, redact through end of PEM block/input.
        let end = find_pem_end(input, header_close, END_PREFIX, KEY_SUFFIX)
            .unwrap_or_else(|| scan_truncated_pem_end(input, header_close));

        out.push(CandidateSpan {
            start,
            end,
            rule: "pem_private_key".to_string(),
            allowlist_context: None,
        });
        search_from = end;
    }
}

fn find_pem_end(input: &str, from: usize, end_prefix: &str, key_suffix: &str) -> Option<usize> {
    let mut pos = from;
    while let Some(rel) = input[pos..].find(end_prefix) {
        let marker_start = pos + rel;
        let after_end = marker_start + end_prefix.len();
        let line_end = input[after_end..]
            .find('\n')
            .map_or(input.len(), |i| after_end + i);
        let rest = input[after_end..line_end].trim_end_matches('\r');
        if let Some(suf_rel) = rest.find(key_suffix) {
            return Some(after_end + suf_rel + key_suffix.len());
        }
        pos = after_end;
    }
    None
}

fn scan_truncated_pem_end(input: &str, from: usize) -> usize {
    let mut end = from;
    let mut pos = from;
    while pos < input.len() {
        let next_nl = input[pos..].find('\n').map_or(input.len(), |i| pos + i);
        let line = input[pos..next_nl].trim();
        let advance = if next_nl < input.len() {
            next_nl + 1
        } else {
            input.len()
        };
        if line.is_empty() {
            if pos > from {
                break;
            }
            pos = advance;
            continue;
        }
        let is_pem_line = line
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b':'))
            || line.starts_with("Proc-Type:")
            || line.starts_with("DEK-Info:");
        if !is_pem_line {
            break;
        }
        end = next_nl;
        pos = advance;
    }
    end
}

fn scan_aws_access_keys(input: &str, out: &mut Vec<CandidateSpan>) {
    const PREFIX: &str = "AKIA";
    const TOTAL_LEN: usize = 20;

    let bytes = input.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = input[search_from..].find(PREFIX) {
        let start = search_from + rel;
        search_from = start + PREFIX.len();
        if !is_token_boundary_before(bytes, start) {
            continue;
        }
        let end = start + TOTAL_LEN;
        if end > bytes.len() {
            continue;
        }
        if !bytes[start + PREFIX.len()..end]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            continue;
        }
        if end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
            continue;
        }
        out.push(CandidateSpan {
            start,
            end,
            rule: "aws_access_key".to_string(),
            allowlist_context: None,
        });
        search_from = end;
    }
}

fn scan_github_tokens(input: &str, out: &mut Vec<CandidateSpan>) {
    const PAT_PREFIX: &str = "github_pat_";
    let bytes = input.as_bytes();

    // 1. Classic prefixes: gh[pousr]_[A-Za-z0-9]{20,}
    for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        let mut search_from = 0usize;
        while let Some(rel) = input[search_from..].find(prefix) {
            let start = search_from + rel;
            search_from = start + prefix.len();
            if !is_token_boundary_before(bytes, start) {
                continue;
            }
            let body_start = start + prefix.len();
            let mut end = body_start;
            while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
                end += 1;
            }
            if end - body_start >= 20 {
                out.push(CandidateSpan {
                    start,
                    end,
                    rule: "github_token".to_string(),
                    allowlist_context: None,
                });
                search_from = end;
            }
        }
    }

    // 2. Fine-grained PAT: github_pat_[A-Za-z0-9_]{20,}
    let mut search_from = 0usize;
    while let Some(rel) = input[search_from..].find(PAT_PREFIX) {
        let start = search_from + rel;
        search_from = start + PAT_PREFIX.len();
        if !is_token_boundary_before(bytes, start) {
            continue;
        }
        let body_start = start + PAT_PREFIX.len();
        let mut end = body_start;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        if end - body_start >= 20 {
            out.push(CandidateSpan {
                start,
                end,
                rule: "github_token".to_string(),
                allowlist_context: None,
            });
            search_from = end;
        }
    }
}

fn scan_stripe_live_keys(input: &str, out: &mut Vec<CandidateSpan>) {
    const PREFIX: &str = "sk_live_";
    let bytes = input.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = input[search_from..].find(PREFIX) {
        let start = search_from + rel;
        search_from = start + PREFIX.len();
        if !is_token_boundary_before(bytes, start) {
            continue;
        }
        let body_start = start + PREFIX.len();
        let mut end = body_start;
        while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
            end += 1;
        }
        if end - body_start >= 16 {
            out.push(CandidateSpan {
                start,
                end,
                rule: "stripe_live_key".to_string(),
                allowlist_context: None,
            });
            search_from = end;
        }
    }
}

fn scan_slack_tokens(input: &str, out: &mut Vec<CandidateSpan>) {
    let bytes = input.as_bytes();
    for prefix in ["xoxb-", "xoxa-", "xoxp-", "xoxr-", "xoxs-"] {
        let mut search_from = 0usize;
        while let Some(rel) = input[search_from..].find(prefix) {
            let start = search_from + rel;
            search_from = start + prefix.len();
            if !is_token_boundary_before(bytes, start) {
                continue;
            }
            let body_start = start + prefix.len();
            let mut end = body_start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-') {
                end += 1;
            }
            // Trim trailing hyphens that belong to punctuation rather than the token.
            while end > body_start && bytes[end - 1] == b'-' {
                end -= 1;
            }
            let body = &bytes[body_start..end];
            if body.len() >= 10 && body.iter().any(u8::is_ascii_alphanumeric) {
                out.push(CandidateSpan {
                    start,
                    end,
                    rule: "slack_token".to_string(),
                    allowlist_context: None,
                });
                search_from = end;
            }
        }
    }
}

fn scan_db_url_passwords(input: &str, out: &mut Vec<CandidateSpan>) {
    const SCHEMES: &[&str] = &[
        "postgres",
        "postgresql",
        "mysql",
        "mongodb",
        "mongodb+srv",
        "redis",
        "rediss",
        "amqp",
        "amqps",
    ];

    let bytes = input.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = input[search_from..].find("://") {
        let sep_idx = search_from + rel;
        search_from = sep_idx + 3;

        // Walk backwards to capture scheme name.
        let mut scheme_start = sep_idx;
        while scheme_start > 0 {
            let b = bytes[scheme_start - 1];
            if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
                scheme_start -= 1;
            } else {
                break;
            }
        }
        let scheme = &input[scheme_start..sep_idx];
        if !SCHEMES.iter().any(|s| scheme.eq_ignore_ascii_case(s)) {
            continue;
        }

        let auth_start = sep_idx + 3;
        // Scan URL extent for allowlist context, and authority extent (up to `/`, `?`, `#`).
        let mut url_end = auth_start;
        let mut authority_end = None;
        for (off, ch) in input[auth_start..].char_indices() {
            if ch.is_whitespace()
                || matches!(ch, '"' | '\'' | '`' | '<' | '>' | ')' | ']' | ',' | ';')
            {
                break;
            }
            if authority_end.is_none() && matches!(ch, '/' | '?' | '#') {
                authority_end = Some(auth_start + off);
            }
            url_end = auth_start + off + ch.len_utf8();
        }
        let auth_end = authority_end.unwrap_or(url_end);
        let authority = &input[auth_start..auth_end];

        let Some(at_rel) = authority.rfind('@') else {
            continue;
        };
        let userinfo = &authority[..at_rel];
        let Some(colon_rel) = userinfo.find(':') else {
            continue;
        };
        let user = &userinfo[..colon_rel];
        let pass_start = auth_start + colon_rel + 1;
        let pass_end = auth_start + at_rel;
        if user.is_empty() || pass_start >= pass_end {
            continue;
        }
        let password = &input[pass_start..pass_end];
        if password.starts_with("[REDACTED:") {
            continue;
        }

        out.push(CandidateSpan {
            start: pass_start,
            end: pass_end,
            rule: "db_url_password".to_string(),
            allowlist_context: Some((scheme_start, url_end)),
        });
    }
}

fn scan_custom_rule(input: &str, rule: &CompiledCustomRule, out: &mut Vec<CandidateSpan>) {
    match &rule.matcher {
        CustomMatcher::Literal(needle) => {
            for (start, matched) in input.match_indices(needle) {
                let end = start + matched.len();
                if !is_inside_redacted_marker(input, start, end) {
                    out.push(CandidateSpan {
                        start,
                        end,
                        rule: rule.name.clone(),
                        allowlist_context: None,
                    });
                }
            }
        }
        CustomMatcher::Glob {
            matcher,
            split_on_equals,
        } => {
            let mut tok_start: Option<usize> = None;
            for (idx, ch) in input.char_indices() {
                let is_sep = ch.is_whitespace()
                    || matches!(
                        ch,
                        '"' | '\''
                            | '`'
                            | '('
                            | ')'
                            | '['
                            | ']'
                            | '{'
                            | '}'
                            | '<'
                            | '>'
                            | ','
                            | ';'
                    )
                    || (*split_on_equals && ch == '=');
                if is_sep {
                    if let Some(start) = tok_start.take() {
                        push_glob_token(input, start, idx, &rule.name, matcher, out);
                    }
                } else if tok_start.is_none() {
                    tok_start = Some(idx);
                }
            }
            if let Some(start) = tok_start {
                push_glob_token(input, start, input.len(), &rule.name, matcher, out);
            }
        }
    }
}

fn push_glob_token(
    input: &str,
    start: usize,
    end: usize,
    rule_name: &str,
    matcher: &GlobMatcher,
    out: &mut Vec<CandidateSpan>,
) {
    if start >= end || is_inside_redacted_marker(input, start, end) {
        return;
    }
    let token = &input[start..end];
    if token.starts_with("[REDACTED:") {
        return;
    }
    if matcher.is_match(token) {
        out.push(CandidateSpan {
            start,
            end,
            rule: rule_name.to_string(),
            allowlist_context: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // All test secret tokens are constructed dynamically so no static secret literals exist in source.

    fn make_aws_key(suffix: &str) -> String {
        ["AK", "IA", suffix].join("")
    }

    fn make_gh_classic(kind: char) -> String {
        format!("gh{kind}_{}", "a1B2c3D4e5F6g7H8i9J0k1L2")
    }

    fn make_gh_pat() -> String {
        ["github", "_pat_", "11ABCDEFG0123456789_xyz987654"].join("")
    }

    fn make_stripe_key() -> String {
        ["sk_", "live_", "0123456789abcdefABCDEF"].join("")
    }

    fn make_slack_token() -> String {
        ["xox", "b-", "1234567890-abcdef123456"].join("")
    }

    fn make_pem_block() -> String {
        let head = ["-----BEGIN ", "RSA ", "PRIVATE ", "KEY-----"].join("");
        let tail = ["-----END ", "RSA ", "PRIVATE ", "KEY-----"].join("");
        format!("{head}\nMIIEpAIBAAKCAQEAtestbodyline1\nMIIEpAIBAAKCAQEAtestbodyline2\n{tail}")
    }

    #[test]
    fn redacts_all_builtin_public_secret_formats() {
        let redactor = SecretRedactor::new(&LocalDlpConfig::default());

        let aws = make_aws_key("0123456789ABCDEF");
        let ghp = make_gh_classic('p');
        let gho = make_gh_classic('o');
        let pat = make_gh_pat();
        let stripe = make_stripe_key();
        let slack = make_slack_token();
        let pem = make_pem_block();
        let db_url = [
            "postgres://",
            "admin",
            ":",
            "s3cr3tPass!",
            "@db.internal:5432/prod",
        ]
        .join("");

        let sample = format!(
            "aws={aws}\nghp={ghp}\ngho={gho}\npat={pat}\nstripe={stripe}\nslack={slack}\ndb={db_url}\n{pem}\n"
        );

        let outcome = redactor.redact_text(&sample);
        assert_eq!(outcome.hits.len(), 8);
        assert!(!outcome.text.contains(&aws));
        assert!(!outcome.text.contains(&ghp));
        assert!(!outcome.text.contains(&gho));
        assert!(!outcome.text.contains(&pat));
        assert!(!outcome.text.contains(&stripe));
        assert!(!outcome.text.contains(&slack));
        assert!(!outcome.text.contains("s3cr3tPass!"));
        assert!(!outcome.text.contains("MIIEpAIBAAKCAQEAtestbodyline1"));

        assert!(outcome.text.contains("aws=[REDACTED:aws_access_key]"));
        assert!(outcome.text.contains("ghp=[REDACTED:github_token]"));
        assert!(outcome.text.contains("gho=[REDACTED:github_token]"));
        assert!(outcome.text.contains("pat=[REDACTED:github_token]"));
        assert!(outcome.text.contains("stripe=[REDACTED:stripe_live_key]"));
        assert!(outcome.text.contains("slack=[REDACTED:slack_token]"));
        assert!(
            outcome
                .text
                .contains("db=postgres://admin:[REDACTED:db_url_password]@db.internal:5432/prod")
        );
        assert!(outcome.text.contains("[REDACTED:pem_private_key]"));

        // Running redactor a second time is idempotent.
        let second = redactor.redact_text(&outcome.text);
        assert_eq!(second.text, outcome.text);
        assert_eq!(second.hits, Vec::<RedactionHit>::new());
    }

    #[test]
    fn redacts_mysql_and_mongodb_srv_passwords_only() {
        let redactor = SecretRedactor::new(&LocalDlpConfig::default());
        let mysql = ["mysql://", "root", ":", "myPass99", "@127.0.0.1:3306/app"].join("");
        let mongo = [
            "mongodb+srv://",
            "svc",
            ":",
            "atlasSecret42",
            "@cluster0.example.net/db?retryWrites=true",
        ]
        .join("");
        let input = format!("a={mysql} b={mongo}");
        let outcome = redactor.redact_text(&input);
        assert_eq!(outcome.hits.len(), 2);
        assert_eq!(
            outcome.text,
            "a=mysql://root:[REDACTED:db_url_password]@127.0.0.1:3306/app b=mongodb+srv://svc:[REDACTED:db_url_password]@cluster0.example.net/db?retryWrites=true"
        );
    }

    #[test]
    fn supports_custom_patterns_and_allowlist() {
        let allowed_aws = make_aws_key("EXAMPLE123456789");
        let real_aws = make_aws_key("9999888877776666");
        let corp_secret = ["CORP_", "TOK_", "987654321"].join("");
        let corp_allowed = ["CORP_", "TOK_", "DEVONLY"].join("");
        let literal_secret = ["INTERNAL_", "MARKER_", "42"].join("");

        let cfg = LocalDlpConfig {
            enabled: true,
            disable_on_perturn: true,
            custom_patterns: vec![
                CustomRedactRule {
                    name: "corp_token".to_string(),
                    pattern: "CORP_TOK_*".to_string(),
                },
                CustomRedactRule {
                    name: "literal_marker".to_string(),
                    pattern: literal_secret.clone(),
                },
            ],
            allowlist: vec![
                "EXAMPLE123456789".to_string(),
                "CORP_TOK_DEV*".to_string(),
                "localhost".to_string(),
            ],
        };

        let redactor = SecretRedactor::from_config(&cfg);
        let local_db = ["postgres://", "dev", ":", "devpass", "@localhost:5432/dev"].join("");
        let input = format!(
            "ok={allowed_aws} bad={real_aws} c1={corp_secret} c2={corp_allowed} lit={literal_secret} db={local_db}"
        );
        let outcome = redactor.redact_text(&input);

        assert!(outcome.text.contains(&allowed_aws));
        assert!(outcome.text.contains(&corp_allowed));
        assert!(outcome.text.contains("devpass"));
        assert!(!outcome.text.contains(&real_aws));
        assert!(!outcome.text.contains(&corp_secret));
        assert!(!outcome.text.contains(&literal_secret));
        assert!(outcome.text.contains("bad=[REDACTED:aws_access_key]"));
        assert!(outcome.text.contains("c1=[REDACTED:corp_token]"));
        assert!(outcome.text.contains("lit=[REDACTED:literal_marker]"));
        assert_eq!(outcome.hits.len(), 3);
    }

    #[test]
    fn respects_disabled_and_perturn_provider_deferral() {
        let cfg = LocalDlpConfig::default();
        let perturn_redactor = SecretRedactor::for_provider(&cfg, true);
        assert!(!perturn_redactor.is_enabled());

        let direct_redactor = SecretRedactor::for_provider(&cfg, false);
        assert!(direct_redactor.is_enabled());

        let token = make_stripe_key();
        assert_eq!(perturn_redactor.redact_text(&token).text, token);
        assert_eq!(
            direct_redactor.redact_text(&token).text,
            "[REDACTED:stripe_live_key]"
        );
    }

    #[test]
    fn redacts_tool_output_preserving_images_and_unicode() {
        let redactor = SecretRedactor::new(&LocalDlpConfig::default());
        let token = make_gh_classic('p');
        let content = vec![
            ToolResultContent::Text {
                text: format!("日本語ログ 🔑 key={token} 完了"),
            },
            ToolResultContent::Image {
                media_type: "image/png".to_string(),
                data_base64: "iVBORw0KGgo=".to_string(),
            },
        ];

        let (redacted, hits) = redactor.redact_tool_output(&content);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].rule, "github_token");
        assert_eq!(redacted.len(), 2);
        assert_eq!(
            redacted[0],
            ToolResultContent::Text {
                text: "日本語ログ 🔑 key=[REDACTED:github_token] 完了".to_string()
            }
        );
        assert_eq!(redacted[1], content[1]);
    }
}
