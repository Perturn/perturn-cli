//! Tool approval engine producing structured `UiRequest::Approval` prompts with
//! real unified file diffs (no out-of-band diff reconstruction needed).

use std::collections::HashSet;
use std::fs;
use std::sync::{Arc, Mutex};

use perturn_auth::ApprovalPolicy;
use perturn_protocol::{ApprovalDecision, ApprovalRisk, FileDiff, UiRequest, UiResponse};
use perturn_tools::{ToolContext, compute_file_diff, summarize_tool_call};
use serde_json::Value;
use uuid::Uuid;

/// Per-tool approval override (used by MCP per-tool approval policies and future permission rules).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolApprovalOverride {
    /// Execute without prompting.
    Allow,
    /// Always prompt before executing (unless approved for session).
    Ask,
    /// Block execution unconditionally.
    Deny,
}

/// Callback resolving dynamic per-tool approval overrides by tool name.
pub type ApprovalOverrideResolver = Arc<dyn Fn(&str) -> Option<ToolApprovalOverride> + Send + Sync>;

/// Outcome of evaluating whether a tool call may proceed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Allowed,
    Denied { reason: String },
}

/// Evaluates approval policy, caches per-session approvals, and builds structured previews.
pub struct ApprovalEngine {
    policy: ApprovalPolicy,
    session_allowed_tools: Mutex<HashSet<String>>,
    override_resolver: Option<ApprovalOverrideResolver>,
}

impl ApprovalEngine {
    pub fn new(policy: ApprovalPolicy) -> Self {
        Self {
            policy,
            session_allowed_tools: Mutex::new(HashSet::new()),
            override_resolver: None,
        }
    }

    #[must_use]
    pub fn with_override_resolver(mut self, resolver: Option<ApprovalOverrideResolver>) -> Self {
        self.override_resolver = resolver;
        self
    }

    /// Clears all cached per-session tool approvals (called on session reset or switch).
    pub fn clear_session_approvals(&self) {
        if let Ok(mut set) = self.session_allowed_tools.lock() {
            set.clear();
        }
    }

    /// Returns `true` if a per-tool override explicitly denies execution of `tool_name`.
    pub fn is_explicitly_denied(&self, tool_name: &str) -> bool {
        self.override_resolver.as_ref().and_then(|r| r(tool_name))
            == Some(ToolApprovalOverride::Deny)
    }

    /// Returns `true` if `tool_name` requires user approval under the active policy and overrides.
    pub fn needs_approval(&self, tool_name: &str, read_only: bool) -> bool {
        if let Some(override_pol) = self.override_resolver.as_ref().and_then(|r| r(tool_name)) {
            return match override_pol {
                ToolApprovalOverride::Allow => false,
                ToolApprovalOverride::Deny => true,
                ToolApprovalOverride::Ask => !self
                    .session_allowed_tools
                    .lock()
                    .is_ok_and(|set| set.contains(tool_name)),
            };
        }
        match self.policy {
            ApprovalPolicy::FullAuto => false,
            ApprovalPolicy::AutoRead if read_only => false,
            ApprovalPolicy::AutoRead | ApprovalPolicy::AskAll => !self
                .session_allowed_tools
                .lock()
                .is_ok_and(|set| set.contains(tool_name)),
        }
    }

    /// Builds a structured [`UiRequest::Approval`] including a live diff preview for `edit`/`write`.
    pub fn build_request(tool_name: &str, input: &Value, ctx: &ToolContext) -> UiRequest {
        let request_id = Uuid::new_v4().to_string();
        let summary = summarize_tool_call(tool_name, input);
        let command = (tool_name == "bash")
            .then(|| {
                input
                    .get("command")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .flatten();
        let diff = preview_diff(tool_name, input, ctx);
        let risk = if crate::permissions::is_high_risk_tool_call(tool_name, input) {
            ApprovalRisk::High
        } else {
            match tool_name {
                "bash" | "run_background" => ApprovalRisk::High,
                "write" | "edit" => ApprovalRisk::Medium,
                _ => ApprovalRisk::Low,
            }
        };
        let title = match tool_name {
            "bash" => "Run shell command".to_string(),
            "edit" => format!(
                "Edit {}",
                input.get("path").and_then(Value::as_str).unwrap_or("file")
            ),
            "write" => format!(
                "Write {}",
                input.get("path").and_then(Value::as_str).unwrap_or("file")
            ),
            _ => format!("Allow {tool_name}"),
        };

        UiRequest::Approval {
            request_id,
            tool_name: tool_name.to_string(),
            title,
            summary,
            risk,
            command,
            diff,
        }
    }

    /// Applies the user's [`UiResponse`] (recording `AllowSession` if chosen).
    pub fn apply_response(&self, tool_name: &str, response: Option<UiResponse>) -> ApprovalOutcome {
        match response {
            Some(UiResponse::Approval {
                decision: ApprovalDecision::AllowOnce,
                ..
            }) => ApprovalOutcome::Allowed,
            Some(UiResponse::Approval {
                decision: ApprovalDecision::AllowSession,
                ..
            }) => {
                if let Ok(mut set) = self.session_allowed_tools.lock() {
                    set.insert(tool_name.to_string());
                }
                ApprovalOutcome::Allowed
            }
            Some(UiResponse::Approval {
                decision: ApprovalDecision::Deny,
                feedback,
                ..
            }) => {
                let reason = feedback.map_or_else(
                    || format!("user denied tool '{tool_name}'"),
                    |f| format!("user denied tool '{tool_name}': {f}"),
                );
                ApprovalOutcome::Denied { reason }
            }
            _ => ApprovalOutcome::Denied {
                reason: format!("no approval granted for tool '{tool_name}'"),
            },
        }
    }
}

fn preview_diff(tool_name: &str, input: &Value, ctx: &ToolContext) -> Option<FileDiff> {
    let path_str = input.get("path").and_then(Value::as_str)?;
    let abs = ctx.resolve_workspace_path(path_str).ok()?;
    let rel = ctx.display_rel(&abs);
    let old = fs::read_to_string(&abs).unwrap_or_default();

    match tool_name {
        "write" => {
            let content = input.get("content").and_then(Value::as_str)?;
            Some(compute_file_diff(&rel, &old, content))
        }
        "edit" => {
            let old_str = input.get("old_string").and_then(Value::as_str)?;
            let new_str = input.get("new_string").and_then(Value::as_str)?;
            let replace_all = input
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let after = if replace_all {
                old.replace(old_str, new_str)
            } else {
                old.replacen(old_str, new_str, 1)
            };
            Some(compute_file_diff(&rel, &old, &after))
        }
        _ => None,
    }
}
