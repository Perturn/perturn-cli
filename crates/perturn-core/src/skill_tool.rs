//! Built-in read-only `load_skill` tool that returns full `SKILL.md` instructions
//! and the owning skill directory path from [`RulesAndSkills`].

use std::sync::Arc;

use async_trait::async_trait;
use perturn_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};
use serde_json::{Value, json};

use crate::rules::RulesAndSkills;

/// Read-only tool (`load_skill`) exposing full `SKILL.md` instructions on demand.
pub struct LoadSkillTool {
    rules: Arc<RulesAndSkills>,
}

impl LoadSkillTool {
    pub fn new(rules: Arc<RulesAndSkills>) -> Self {
        Self { rules }
    }

    /// Always returns `true`; loading a skill never mutates the workspace.
    pub const fn is_read_only(&self) -> bool {
        true
    }
}

#[async_trait]
impl Tool for LoadSkillTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "load_skill".to_string(),
            description: "Load the full SKILL.md instructions and skill directory path for a discovered skill by name.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the skill from the Available Skills index"
                    }
                },
                "required": ["name"]
            }),
            read_only: self.is_read_only(),
        }
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidInput("missing required string field 'name'".to_string())
            })?;

        let Some(skill) = self.rules.find_skill(name) else {
            let available: Vec<&str> = self.rules.skills.iter().map(|s| s.name.as_str()).collect();
            let msg = if available.is_empty() {
                format!("Unknown skill '{name}'. No skills are currently available.")
            } else {
                format!(
                    "Unknown skill '{name}'. Available skills: {}",
                    available.join(", ")
                )
            };
            return Ok(ToolOutput::error(msg));
        };

        let body = match self.rules.load_skill_body(&skill.name) {
            Ok(body) => body,
            Err(err) => return Ok(ToolOutput::error(err)),
        };

        let skill_dir = skill.path.parent().unwrap_or(&skill.path);
        Ok(ToolOutput::text(format!(
            "# Skill: {}\nSkill file: {}\nSkill directory: {}\n\n{}",
            skill.name,
            skill.path.display(),
            skill_dir.display(),
            body
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use perturn_protocol::{ToolResultContent, TurnMode};
    use tempfile::tempdir;

    use super::*;
    use crate::rules::MAX_SKILL_FILE_BYTES;

    fn extract_text(output: &ToolOutput) -> String {
        output
            .content
            .iter()
            .filter_map(|c| match c {
                ToolResultContent::Text { text } => Some(text.as_str()),
                ToolResultContent::Image { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn spec_is_read_only_and_named_load_skill() {
        let rules = Arc::new(RulesAndSkills::default());
        let tool = LoadSkillTool::new(rules);
        assert!(tool.is_read_only());
        let spec = tool.spec();
        assert_eq!(spec.name, "load_skill");
        assert!(spec.read_only);
    }

    #[tokio::test]
    async fn loads_skill_instructions_and_directory_path() {
        let ws = tempdir().expect("tempdir");
        let skill_dir = ws.path().join(".agents").join("skills").join("deploy-docs");
        fs::create_dir_all(&skill_dir).expect("mkdir");
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: deploy-docs\ndescription: Deploy documentation site\n---\n# Steps\n1. Run build\n2. Publish\n",
        )
        .expect("write skill");

        let rules = Arc::new(RulesAndSkills::discover(ws.path(), None));
        let tool = LoadSkillTool::new(rules);
        let ctx = ToolContext::new(ws.path().to_path_buf(), TurnMode::Ask);

        let res = tool
            .execute(json!({ "name": "DEPLOY-DOCS" }), &ctx)
            .await
            .expect("execute load_skill");
        assert!(!res.is_error);
        let text = extract_text(&res);
        assert!(text.contains("# Skill: deploy-docs"));
        assert!(text.contains(&skill_dir.display().to_string()));
        assert!(text.contains("1. Run build"));
    }

    #[tokio::test]
    async fn returns_error_output_for_unknown_skill_and_lists_available() {
        let ws = tempdir().expect("tempdir");
        let skill_dir = ws.path().join(".perturn").join("skills").join("alpha");
        fs::create_dir_all(&skill_dir).expect("mkdir");
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: alpha\ndescription: Alpha skill\n---\nAlpha body\n",
        )
        .expect("write");

        let rules = Arc::new(RulesAndSkills::discover(ws.path(), None));
        let tool = LoadSkillTool::new(rules);
        let ctx = ToolContext::new(ws.path().to_path_buf(), TurnMode::Agent);

        let res = tool
            .execute(json!({ "name": "missing" }), &ctx)
            .await
            .expect("execute missing");
        assert!(res.is_error);
        let text = extract_text(&res);
        assert!(text.contains("Unknown skill 'missing'"));
        assert!(text.contains("alpha"));
    }

    #[tokio::test]
    async fn rejects_missing_or_blank_name() {
        let ws = tempdir().expect("tempdir");
        let tool = LoadSkillTool::new(Arc::new(RulesAndSkills::default()));
        let ctx = ToolContext::new(ws.path().to_path_buf(), TurnMode::Agent);

        let missing = tool.execute(json!({}), &ctx).await;
        assert!(matches!(missing, Err(ToolError::InvalidInput(_))));

        let blank = tool.execute(json!({ "name": "   " }), &ctx).await;
        assert!(matches!(blank, Err(ToolError::InvalidInput(_))));
    }

    #[tokio::test]
    async fn bounds_large_skill_files_to_64_kib() {
        let ws = tempdir().expect("tempdir");
        let skill_dir = ws.path().join(".claude").join("skills").join("huge");
        fs::create_dir_all(&skill_dir).expect("mkdir");
        let content = format!(
            "---\nname: huge\ndescription: Huge skill\n---\n{}\n",
            "Z".repeat(MAX_SKILL_FILE_BYTES + 2048)
        );
        fs::write(skill_dir.join("SKILL.md"), content).expect("write");

        let rules = Arc::new(RulesAndSkills::discover(ws.path(), None));
        let tool = LoadSkillTool::new(rules);
        let ctx = ToolContext::new(ws.path().to_path_buf(), TurnMode::Ask);

        let res = tool
            .execute(json!({ "name": "huge" }), &ctx)
            .await
            .expect("execute huge");
        assert!(!res.is_error);
        let text = extract_text(&res);
        assert!(text.contains("truncated at 64 KiB"));
    }
}
