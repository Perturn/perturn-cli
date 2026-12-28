//! Live `/diff` workspace git diff collection and `/router` model routing savings dashboard.

use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

/// Maximum number of unified diff lines retained for `/diff` rendering.
pub const MAX_DIFF_LINES: usize = 400;

/// Reference flagship model pricing ($3/M input tokens, $15/M output tokens — Sonnet/Opus class)
/// used to estimate Perturn routing cost savings.
pub const FLAGSHIP_INPUT_USD_PER_M: f64 = 3.0;
pub const FLAGSHIP_OUTPUT_USD_PER_M: f64 = 15.0;

/// Single changed file reported by `git status --short`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFileStat {
    pub status: String,
    pub path: String,
}

/// Bounded summary of staged + unstaged workspace changes for `/diff`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceDiffSummary {
    pub changed_files: Vec<ChangedFileStat>,
    pub diff_lines: Vec<String>,
    pub total_diff_lines: usize,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub truncated: bool,
}

/// Collects `git status --short` and combined staged + unstaged `git diff` in `workspace`,
/// bounding the returned unified diff to [`MAX_DIFF_LINES`] lines.
pub fn collect_workspace_diff(workspace: &Path) -> Result<WorkspaceDiffSummary, String> {
    let status_output = Command::new("git")
        .args(["status", "--short"])
        .current_dir(workspace)
        .output()
        .map_err(|err| format!("failed to run `git status --short`: {err}"))?;

    if !status_output.status.success() {
        let stderr = String::from_utf8_lossy(&status_output.stderr);
        return Err(format!(
            "`git status --short` failed ({}): {}",
            status_output.status,
            stderr.trim()
        ));
    }

    let status_text = String::from_utf8_lossy(&status_output.stdout);
    let changed_files = parse_git_status_short(&status_text);

    // Prefer `git diff HEAD` so both staged and unstaged edits are shown in a single unified diff.
    // On repositories with no commits yet, fall back to combining `--cached` and unstaged diff.
    let head_diff = Command::new("git")
        .args(["diff", "HEAD"])
        .current_dir(workspace)
        .output()
        .map_err(|err| format!("failed to run `git diff HEAD`: {err}"))?;

    let combined_diff = if head_diff.status.success() {
        String::from_utf8_lossy(&head_diff.stdout).into_owned()
    } else {
        let cached = Command::new("git")
            .args(["diff", "--cached"])
            .current_dir(workspace)
            .output()
            .map_err(|err| format!("failed to run `git diff --cached`: {err}"))?;
        let unstaged = Command::new("git")
            .arg("diff")
            .current_dir(workspace)
            .output()
            .map_err(|err| format!("failed to run `git diff`: {err}"))?;

        let mut buf = String::new();
        if cached.status.success() {
            buf.push_str(&String::from_utf8_lossy(&cached.stdout));
        }
        if unstaged.status.success() {
            if !buf.is_empty() && !buf.ends_with('\n') {
                buf.push('\n');
            }
            buf.push_str(&String::from_utf8_lossy(&unstaged.stdout));
        }
        buf
    };

    Ok(summarize_diff_text(
        changed_files,
        &combined_diff,
        MAX_DIFF_LINES,
    ))
}

/// Parses porcelain short status output (`git status --short`) into [`ChangedFileStat`] entries.
pub fn parse_git_status_short(output: &str) -> Vec<ChangedFileStat> {
    let mut files = Vec::new();
    for line in output.lines() {
        let mut chars = line.chars();
        let (Some(x), Some(y), Some(sep)) = (chars.next(), chars.next(), chars.next()) else {
            continue;
        };
        if sep != ' ' {
            continue;
        }
        let path = chars.as_str().trim().to_string();
        if path.is_empty() {
            continue;
        }
        let mut status = String::with_capacity(2);
        if !x.is_whitespace() {
            status.push(x);
        }
        if !y.is_whitespace() {
            status.push(y);
        }
        files.push(ChangedFileStat { status, path });
    }
    files
}

/// Summarizes raw unified diff text, counting total added/removed lines and bounding stored lines
/// to `max_lines`.
pub fn summarize_diff_text(
    changed_files: Vec<ChangedFileStat>,
    raw_diff: &str,
    max_lines: usize,
) -> WorkspaceDiffSummary {
    let mut diff_lines = Vec::new();
    let mut total_diff_lines = 0usize;
    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;

    for line in raw_diff.lines() {
        total_diff_lines += 1;
        if line.starts_with('+') && !line.starts_with("+++") {
            added_lines += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            removed_lines += 1;
        }
        if diff_lines.len() < max_lines {
            diff_lines.push(line.to_string());
        }
    }

    WorkspaceDiffSummary {
        changed_files,
        diff_lines,
        total_diff_lines,
        added_lines,
        removed_lines,
        truncated: total_diff_lines > max_lines,
    }
}

/// Renders a [`WorkspaceDiffSummary`] as readable text for the `/diff` view.
pub fn format_workspace_diff(summary: &WorkspaceDiffSummary) -> String {
    if summary.changed_files.is_empty() && summary.diff_lines.is_empty() {
        return "Working tree is clean (no staged, unstaged, or untracked changes).".to_string();
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "Workspace Diff — {} file(s) changed (+{} / -{})",
        summary.changed_files.len(),
        summary.added_lines,
        summary.removed_lines
    );

    if !summary.changed_files.is_empty() {
        for file in &summary.changed_files {
            let _ = writeln!(out, "  {:>2}  {}", file.status, file.path);
        }
    }

    if !summary.diff_lines.is_empty() {
        out.push('\n');
        for line in &summary.diff_lines {
            let _ = writeln!(out, "{line}");
        }
        if summary.truncated {
            let omitted = summary
                .total_diff_lines
                .saturating_sub(summary.diff_lines.len());
            let _ = writeln!(
                out,
                "... ({omitted} more diff line(s) truncated; showing first {})",
                summary.diff_lines.len()
            );
        }
    }

    out
}

// ---------------------------------------------------------------------------
// /router Dashboard
// ---------------------------------------------------------------------------

/// Per-turn routing and usage telemetry captured for the `/router` dashboard.
#[derive(Debug, Clone, PartialEq)]
pub struct RouterTurnMetric {
    pub turn_index: usize,
    pub requested_model: String,
    pub resolved_model: Option<String>,
    pub tier: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
}

/// Aggregated statistics backing [`format_router_dashboard`].
#[derive(Debug, Clone, PartialEq)]
pub struct RouterDashboardStats {
    pub total_turns: usize,
    pub fast_turns: usize,
    pub mid_turns: usize,
    pub max_turns: usize,
    pub other_turns: usize,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_tokens: u64,
    pub actual_cost_usd: f64,
    pub known_cost_turns: usize,
    pub flagship_baseline_cost_usd: f64,
    pub estimated_savings_usd: f64,
    pub estimated_savings_pct: Option<f64>,
}

/// Computes tier distribution, token totals, flagship baseline cost (`$3/M in + $15/M out`), and
/// estimated routing savings across `metrics`.
#[allow(clippy::cast_precision_loss)]
pub fn compute_router_stats(metrics: &[RouterTurnMetric]) -> RouterDashboardStats {
    let mut fast_turns = 0usize;
    let mut mid_turns = 0usize;
    let mut max_turns = 0usize;
    let mut other_turns = 0usize;
    let mut total_input_tokens = 0u64;
    let mut total_output_tokens = 0u64;
    let mut actual_cost_usd = 0.0f64;
    let mut known_cost_turns = 0usize;

    for m in metrics {
        match normalize_tier(m.tier.as_deref()) {
            TierBucket::Fast => fast_turns += 1,
            TierBucket::Mid => mid_turns += 1,
            TierBucket::Max => max_turns += 1,
            TierBucket::Other => other_turns += 1,
        }
        total_input_tokens = total_input_tokens.saturating_add(m.input_tokens);
        total_output_tokens = total_output_tokens.saturating_add(m.output_tokens);
        if let Some(cost) = m.cost_usd {
            actual_cost_usd += cost;
            known_cost_turns += 1;
        }
    }

    let total_tokens = total_input_tokens.saturating_add(total_output_tokens);
    let flagship_baseline_cost_usd = (total_input_tokens as f64 / 1_000_000.0)
        * FLAGSHIP_INPUT_USD_PER_M
        + (total_output_tokens as f64 / 1_000_000.0) * FLAGSHIP_OUTPUT_USD_PER_M;

    let estimated_savings_usd = flagship_baseline_cost_usd - actual_cost_usd;
    let estimated_savings_pct = if known_cost_turns > 0 && flagship_baseline_cost_usd > 0.0 {
        Some((estimated_savings_usd / flagship_baseline_cost_usd) * 100.0)
    } else {
        None
    };

    RouterDashboardStats {
        total_turns: metrics.len(),
        fast_turns,
        mid_turns,
        max_turns,
        other_turns,
        total_input_tokens,
        total_output_tokens,
        total_tokens,
        actual_cost_usd,
        known_cost_turns,
        flagship_baseline_cost_usd,
        estimated_savings_usd,
        estimated_savings_pct,
    }
}

/// Formats the `/router` dashboard displaying tier distribution, total tokens, actual spend,
/// flagship baseline cost (`$3/M in + $15/M out`), and estimated routing savings percentage.
#[allow(clippy::cast_precision_loss)]
pub fn format_router_dashboard(
    provider: &str,
    active_model: &str,
    metrics: &[RouterTurnMetric],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Router Dashboard");
    let _ = writeln!(out, "  Provider:     {provider}");
    let _ = writeln!(out, "  Active Model: {active_model}");

    if metrics.is_empty() {
        let _ = writeln!(out, "\nNo routed turns recorded yet in this session.");
        return out;
    }

    let stats = compute_router_stats(metrics);
    let pct = |count: usize| -> f64 { (count as f64 / stats.total_turns as f64) * 100.0 };

    let _ = writeln!(out, "\nTier Distribution ({} turns):", stats.total_turns);
    let _ = writeln!(
        out,
        "  fast:  {:>3} ({:>5.1}%)",
        stats.fast_turns,
        pct(stats.fast_turns)
    );
    let _ = writeln!(
        out,
        "  mid:   {:>3} ({:>5.1}%)",
        stats.mid_turns,
        pct(stats.mid_turns)
    );
    let _ = writeln!(
        out,
        "  max:   {:>3} ({:>5.1}%)",
        stats.max_turns,
        pct(stats.max_turns)
    );
    if stats.other_turns > 0 {
        let _ = writeln!(
            out,
            "  other: {:>3} ({:>5.1}%)",
            stats.other_turns,
            pct(stats.other_turns)
        );
    }

    let _ = writeln!(out, "\nUsage & Cost:");
    let _ = writeln!(
        out,
        "  Tokens:            {} total ({} in / {} out)",
        stats.total_tokens, stats.total_input_tokens, stats.total_output_tokens
    );
    if stats.known_cost_turns > 0 {
        let _ = writeln!(out, "  Actual Spend:      ${:.4}", stats.actual_cost_usd);
    } else {
        let _ = writeln!(
            out,
            "  Actual Spend:      n/a (provider did not report cost)"
        );
    }
    let _ = writeln!(
        out,
        "  Flagship Baseline: ${:.4} ($3/M in + $15/M out)",
        stats.flagship_baseline_cost_usd
    );
    if let Some(savings_pct) = stats.estimated_savings_pct {
        let _ = writeln!(
            out,
            "  Routing Savings:   ${:.4} ({savings_pct:.1}%)",
            stats.estimated_savings_usd
        );
    }

    let recent_start = metrics.len().saturating_sub(10);
    let _ = writeln!(out, "\nRecent Turns:");
    for m in &metrics[recent_start..] {
        let model = m
            .resolved_model
            .as_deref()
            .unwrap_or(m.requested_model.as_str());
        let tier = m.tier.as_deref().unwrap_or("other");
        let cost = m
            .cost_usd
            .map_or_else(|| "n/a".to_string(), |c| format!("${c:.4}"));
        let _ = writeln!(
            out,
            "  #{:<3} [{tier:<5}] {model} ({} in / {} out, {cost})",
            m.turn_index, m.input_tokens, m.output_tokens
        );
    }

    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TierBucket {
    Fast,
    Mid,
    Max,
    Other,
}

fn normalize_tier(raw: Option<&str>) -> TierBucket {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("fast") => TierBucket::Fast,
        Some("mid" | "medium") => TierBucket::Mid,
        Some("max") => TierBucket::Max,
        _ => TierBucket::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_router_stats_and_formats_savings_dashboard() {
        let metrics = vec![
            RouterTurnMetric {
                turn_index: 1,
                requested_model: "perturn/auto".to_string(),
                resolved_model: Some("claude-haiku-4-5".to_string()),
                tier: Some("fast".to_string()),
                input_tokens: 500_000,
                output_tokens: 50_000,
                cost_usd: Some(0.40),
            },
            RouterTurnMetric {
                turn_index: 2,
                requested_model: "perturn/auto".to_string(),
                resolved_model: Some("claude-sonnet-4-5".to_string()),
                tier: Some("mid".to_string()),
                input_tokens: 300_000,
                output_tokens: 30_000,
                cost_usd: Some(0.90),
            },
            RouterTurnMetric {
                turn_index: 3,
                requested_model: "perturn/auto".to_string(),
                resolved_model: Some("claude-opus-4-1".to_string()),
                tier: Some("max".to_string()),
                input_tokens: 200_000,
                output_tokens: 20_000,
                cost_usd: Some(0.95),
            },
            RouterTurnMetric {
                turn_index: 4,
                requested_model: "local/qwen".to_string(),
                resolved_model: None,
                tier: None,
                input_tokens: 0,
                output_tokens: 0,
                cost_usd: Some(0.0),
            },
        ];

        // Totals: 1,000,000 in ($3.00) + 100,000 out ($1.50) = $4.50 baseline.
        // Actual spend: $0.40 + $0.90 + $0.95 + $0.00 = $2.25 -> exactly 50.0% savings!
        let stats = compute_router_stats(&metrics);
        assert_eq!(stats.total_turns, 4);
        assert_eq!(stats.fast_turns, 1);
        assert_eq!(stats.mid_turns, 1);
        assert_eq!(stats.max_turns, 1);
        assert_eq!(stats.other_turns, 1);
        assert_eq!(stats.total_input_tokens, 1_000_000);
        assert_eq!(stats.total_output_tokens, 100_000);
        assert_eq!(stats.total_tokens, 1_100_000);
        assert!((stats.flagship_baseline_cost_usd - 4.50).abs() < 1e-9);
        assert!((stats.actual_cost_usd - 2.25).abs() < 1e-9);
        assert!((stats.estimated_savings_usd - 2.25).abs() < 1e-9);
        assert!((stats.estimated_savings_pct.expect("savings pct") - 50.0).abs() < 1e-9);

        let rendered = format_router_dashboard("perturn", "perturn/auto", &metrics);
        assert!(rendered.contains("Provider:     perturn"));
        assert!(rendered.contains("Active Model: perturn/auto"));
        assert!(rendered.contains("fast:    1 ( 25.0%)"));
        assert!(rendered.contains("mid:     1 ( 25.0%)"));
        assert!(rendered.contains("max:     1 ( 25.0%)"));
        assert!(rendered.contains("other:   1 ( 25.0%)"));
        assert!(rendered.contains("Actual Spend:      $2.2500"));
        assert!(rendered.contains("Flagship Baseline: $4.5000"));
        assert!(rendered.contains("Routing Savings:   $2.2500 (50.0%)"));
        assert!(rendered.contains("claude-haiku-4-5"));
    }

    #[test]
    fn formats_empty_router_dashboard_cleanly() {
        let rendered = format_router_dashboard("perturn", "perturn/auto", &[]);
        assert!(rendered.contains("No routed turns recorded yet"));
    }

    #[test]
    fn parses_git_status_and_bounds_diff_lines() {
        let status = " M crates/perturn-tui/src/lib.rs\nA  crates/perturn-tui/src/diff_view.rs\n?? notes.txt\n";
        let files = parse_git_status_short(status);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].status, "M");
        assert_eq!(files[0].path, "crates/perturn-tui/src/lib.rs");
        assert_eq!(files[1].status, "A");
        assert_eq!(files[2].status, "??");

        let mut raw_diff = String::from("--- a/foo.rs\n+++ b/foo.rs\n@@ -1,1 +1,450 @@\n-old\n");
        for i in 0..450 {
            let _ = writeln!(raw_diff, "+line {i}");
        }

        let summary = summarize_diff_text(files, &raw_diff, MAX_DIFF_LINES);
        assert_eq!(summary.added_lines, 450);
        assert_eq!(summary.removed_lines, 1);
        assert_eq!(summary.diff_lines.len(), MAX_DIFF_LINES);
        assert!(summary.truncated);

        let rendered = format_workspace_diff(&summary);
        assert!(rendered.contains("3 file(s) changed (+450 / -1)"));
        assert!(rendered.contains("truncated; showing first 400"));
    }

    #[test]
    fn parse_git_status_short_handles_multibyte_utf8_safely() {
        let output = "日本語\n M src/日本語.rs\n?? café/résumé.md\n";
        let files = parse_git_status_short(output);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].status, "M");
        assert_eq!(files[0].path, "src/日本語.rs");
        assert_eq!(files[1].status, "??");
        assert_eq!(files[1].path, "café/résumé.md");
    }
}
