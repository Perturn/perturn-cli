//! Prompt anatomy context budget accounting (`system`, `rules`, `tools`, `history`, `tool_outputs`)
//! and automatic compaction boundary helpers.

use std::fmt::Write as _;

use perturn_llm::ToolDeclaration;
use perturn_protocol::{ContentBlock, ContextBudget, Message, Role, ToolResultContent};

/// Default context window utilization percentage that triggers automatic compaction.
pub const DEFAULT_AUTO_COMPACT_THRESHOLD_PCT: u8 = 85;

/// Computes exact byte sizes across prompt sections and estimated token utilization.
pub fn compute_context_budget(
    base_system_prompt: &str,
    rules_prompt: &str,
    tools: &[ToolDeclaration],
    history: &[Message],
    window_tokens: u64,
) -> ContextBudget {
    let system_bytes = base_system_prompt.len();
    let rules_bytes = rules_prompt.len();
    let tools_bytes: usize = tools
        .iter()
        .map(|t| t.name.len() + t.description.len() + t.input_schema.to_string().len())
        .sum();

    let mut history_bytes = 0usize;
    let mut tool_outputs_bytes = 0usize;
    for msg in history {
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } | ContentBlock::Thinking { text, .. } => {
                    if msg.role == Role::Tool {
                        tool_outputs_bytes += text.len();
                    } else {
                        history_bytes += text.len();
                    }
                }
                ContentBlock::Image { .. } => {
                    // Approximate token cost (~1000 tokens ≈ 4000 chars) for a resized image.
                    history_bytes += 4_000;
                }
                ContentBlock::ToolUse { name, input, .. } => {
                    history_bytes += name.len() + input.to_string().len();
                }
                ContentBlock::ToolResult { content, .. } => {
                    for c in content {
                        match c {
                            ToolResultContent::Text { text } => tool_outputs_bytes += text.len(),
                            ToolResultContent::Image { .. } => tool_outputs_bytes += 4_000,
                        }
                    }
                }
            }
        }
    }

    let total_bytes = system_bytes + rules_bytes + tools_bytes + history_bytes + tool_outputs_bytes;
    let estimated_tokens = u64::try_from(total_bytes / 4).unwrap_or(u64::MAX);
    let pct = estimated_tokens
        .saturating_mul(100)
        .checked_div(window_tokens)
        .unwrap_or(0)
        .min(100);

    ContextBudget {
        system_bytes,
        rules_bytes,
        tools_bytes,
        history_bytes,
        tool_outputs_bytes,
        estimated_tokens,
        window_tokens,
        utilization_pct: u8::try_from(pct).unwrap_or(100),
    }
}

/// Returns true when automatic summarization compaction should run before the next LLM step.
pub const fn should_auto_compact(
    budget: &ContextBudget,
    threshold_pct: u8,
    history_len: usize,
) -> bool {
    budget.utilization_pct >= threshold_pct && history_len > 6
}

/// Formats a human-readable breakdown of the active prompt context budget.
pub fn format_budget_report(b: &ContextBudget) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Context budget: ~{} / {} tokens ({}%)",
        b.estimated_tokens, b.window_tokens, b.utilization_pct
    );
    let _ = writeln!(s, "  system prompt: {:>8} B", b.system_bytes);
    let _ = writeln!(s, "  rules/skills:  {:>8} B", b.rules_bytes);
    let _ = writeln!(s, "  tool schemas:  {:>8} B", b.tools_bytes);
    let _ = writeln!(s, "  history:       {:>8} B", b.history_bytes);
    let _ = write!(s, "  tool outputs:  {:>8} B", b.tool_outputs_bytes);
    s
}

/// Estimates total serialized bytes of a slice of messages (for computing `bytes_saved`).
pub fn estimate_messages_bytes(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|m| serde_json::to_string(m).map_or(0, |s| s.len()))
        .sum()
}

/// Infers a model's context window size in tokens from its identifier.
pub fn estimate_context_window(model: &str) -> u64 {
    let lower = model.to_ascii_lowercase();
    if lower.contains("gemini") {
        1_000_000
    } else if lower.contains("claude") || lower.contains("auto") {
        200_000
    } else if lower.contains("gpt-4.1") || lower.contains("gpt-5") {
        256_000
    } else {
        128_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn computes_prompt_section_breakdown_and_auto_compact_threshold() {
        let tools = vec![ToolDeclaration {
            name: "read".to_string(),
            description: "Read a file".to_string(),
            input_schema: json!({"type": "object"}),
        }];
        let mut history = Vec::new();
        for _ in 0..8 {
            history.push(Message::user_text("a".repeat(200)));
        }
        let budget = compute_context_budget("sys", "rules", &tools, &history, 500);
        assert_eq!(budget.system_bytes, 3);
        assert_eq!(budget.rules_bytes, 5);
        assert!(budget.tools_bytes > 0);
        assert_eq!(budget.history_bytes, 1600);
        assert!(budget.utilization_pct >= 80);
        assert!(should_auto_compact(&budget, 80, history.len()));
        assert!(!should_auto_compact(&budget, 80, 4));
    }
}
