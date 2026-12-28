//! Auto-discovery of `AGENTS.md`, `CLAUDE.md`, `.perturn/rules/*.md` (including path-scoped
//! rules activated lazily on matching file touches), and `SKILL.md` packs.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};

/// Maximum bytes loaded from any single rule file so a huge markdown doc cannot blow the context.
const MAX_RULE_FILE_BYTES: usize = 32 * 1024;

/// Unscoped instruction rule always included in the system prompt.
#[derive(Debug, Clone)]
pub struct LoadedRule {
    pub source: PathBuf,
    pub label: String,
    pub body: String,
}

/// Path-scoped rule activated lazily when the session touches a matching workspace path.
#[derive(Debug, Clone)]
pub struct PathScopedRule {
    pub source: PathBuf,
    pub label: String,
    pub patterns: Vec<String>,
    pub body: String,
    matcher: GlobSet,
}

/// Discovered `SKILL.md` entry advertised in the system prompt index.
#[derive(Debug, Clone)]
pub struct DiscoveredSkill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

/// Session-scoped loader holding always-on rules, lazy path-scoped rules, and skill metadata.
#[derive(Debug, Clone, Default)]
pub struct RulesAndSkills {
    pub always_rules: Vec<LoadedRule>,
    pub path_rules: Vec<PathScopedRule>,
    pub skills: Vec<DiscoveredSkill>,
    activated_indices: HashSet<usize>,
}

impl RulesAndSkills {
    /// Discovers rules and skills from `workspace` and optional user `home_dir` (`~/.perturn`).
    pub fn discover(workspace: &Path, home_dir: Option<&Path>) -> Self {
        let mut out = Self::default();

        // 1. Workspace root instruction files (`AGENTS.md`, `CLAUDE.md`).
        for root_file in ["AGENTS.md", "CLAUDE.md"] {
            let path = workspace.join(root_file);
            if path.is_file() {
                out.ingest_rule_file(&path, workspace);
            }
        }

        // 2. Global `~/.perturn/rules/*.md` and workspace `.perturn/rules/*.md` + `.claude/rules/*.md`.
        if let Some(home) = home_dir {
            out.ingest_rules_dir(&home.join("rules"), workspace);
        }
        out.ingest_rules_dir(&workspace.join(".perturn").join("rules"), workspace);
        out.ingest_rules_dir(&workspace.join(".claude").join("rules"), workspace);

        // 3. Skills (`~/.perturn/skills/*/SKILL.md`, `<ws>/.perturn/skills/*/SKILL.md`, `<ws>/.agents/skills/*/SKILL.md`).
        if let Some(home) = home_dir {
            out.ingest_skills_dir(&home.join("skills"));
        }
        out.ingest_skills_dir(&workspace.join(".perturn").join("skills"));
        out.ingest_skills_dir(&workspace.join(".agents").join("skills"));

        out
    }

    fn ingest_rules_dir(&mut self, dir: &Path, workspace: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("md"))
            .collect();
        paths.sort();
        for path in paths {
            self.ingest_rule_file(&path, workspace);
        }
    }

    fn ingest_rule_file(&mut self, path: &Path, workspace: &Path) {
        let Ok(raw) = fs::read_to_string(path) else {
            return;
        };
        let bounded = truncate_utf8(&raw, MAX_RULE_FILE_BYTES);
        let (frontmatter, body) = split_frontmatter(bounded);
        let body = body.trim();
        if body.is_empty() {
            return;
        }
        let label = path
            .strip_prefix(workspace)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        let patterns = frontmatter.map(parse_frontmatter_paths).unwrap_or_default();

        if patterns.is_empty() {
            self.always_rules.push(LoadedRule {
                source: path.to_path_buf(),
                label,
                body: body.to_string(),
            });
        } else if let Some(matcher) = build_globset(&patterns) {
            self.path_rules.push(PathScopedRule {
                source: path.to_path_buf(),
                label,
                patterns,
                body: body.to_string(),
                matcher,
            });
        }
    }

    fn ingest_skills_dir(&mut self, dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();

        for skill_dir in dirs {
            let skill_md = skill_dir.join("SKILL.md");
            let Ok(raw) = fs::read_to_string(&skill_md) else {
                continue;
            };
            let (fm, body) = split_frontmatter(&raw);
            let fallback_name = skill_dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("skill")
                .to_string();
            let (name, desc) = fm.map_or((None, None), parse_skill_meta);
            let name = name.unwrap_or(fallback_name);
            let description = desc.unwrap_or_else(|| {
                body.lines()
                    .find(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
                    .unwrap_or("Workspace skill")
                    .trim()
                    .chars()
                    .take(160)
                    .collect()
            });

            // Later/more-specific workspace skill overrides global skill of the same name.
            if let Some(existing) = self.skills.iter_mut().find(|s| s.name == name) {
                existing.description = description;
                existing.path = skill_md;
            } else {
                self.skills.push(DiscoveredSkill {
                    name,
                    description,
                    path: skill_md,
                });
            }
        }
    }

    /// Activates any path-scoped rules matching `rel_path` (normalized with `/`).
    /// Returns the labels of newly activated rules (already-active rules are not re-triggered).
    pub fn activate_for_path(&mut self, rel_path: &str) -> Vec<String> {
        let norm = rel_path.trim().trim_start_matches("./").replace('\\', "/");
        if norm.is_empty() {
            return Vec::new();
        }
        let mut newly_activated = Vec::new();
        for (idx, rule) in self.path_rules.iter().enumerate() {
            if !self.activated_indices.contains(&idx) && rule.matcher.is_match(&norm) {
                self.activated_indices.insert(idx);
                newly_activated.push(rule.label.clone());
            }
        }
        newly_activated
    }

    /// Renders all currently active rules (always-on + activated path-scoped) and the skills index
    /// for inclusion in the system prompt.
    pub fn render_prompt_section(&self) -> String {
        let mut out = String::new();
        for rule in &self.always_rules {
            let _ = write!(out, "\n\n## Project Rules ({})\n{}", rule.label, rule.body);
        }
        let mut active: Vec<usize> = self.activated_indices.iter().copied().collect();
        active.sort_unstable();
        for idx in active {
            if let Some(rule) = self.path_rules.get(idx) {
                let _ = write!(
                    out,
                    "\n\n## Scoped Rules ({} — matched files)\n{}",
                    rule.label, rule.body
                );
            }
        }
        if !self.skills.is_empty() {
            out.push_str("\n\n## Available Skills (read the SKILL.md path when relevant)\n");
            for skill in &self.skills {
                let _ = writeln!(
                    out,
                    "- **{}** ({}): {}",
                    skill.name,
                    skill.path.display(),
                    skill.description
                );
            }
        }
        out
    }

    pub fn active_path_rule_count(&self) -> usize {
        self.activated_indices.len()
    }
}

fn split_frontmatter(input: &str) -> (Option<&str>, &str) {
    let trimmed = input.strip_prefix('\u{feff}').unwrap_or(input);
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return (None, trimmed);
    };
    for marker in ["\n---\n", "\r\n---\r\n", "\n---\r\n", "\r\n---\n"] {
        if let Some(idx) = rest.find(marker) {
            return (Some(&rest[..idx]), &rest[idx + marker.len()..]);
        }
    }
    if let Some(idx) = rest.find("\n---")
        && rest[idx + 4..].trim().is_empty()
    {
        return (Some(&rest[..idx]), "");
    }
    (None, trimmed)
}

fn parse_frontmatter_paths(fm: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_paths = false;
    for raw in fm.lines() {
        let line = raw.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with(' ') && !line.starts_with('\t') {
            if let Some(rest) = trimmed.strip_prefix("paths:") {
                in_paths = true;
                let inline = rest.trim();
                if inline.starts_with('[') && inline.ends_with(']') {
                    for part in inline[1..inline.len() - 1].split(',') {
                        let cleaned = clean_yaml_scalar(part);
                        if !cleaned.is_empty() {
                            out.push(cleaned);
                        }
                    }
                    in_paths = false;
                }
            } else {
                in_paths = false;
            }
            continue;
        }
        if in_paths && let Some(item) = trimmed.strip_prefix('-') {
            let cleaned = clean_yaml_scalar(item);
            if !cleaned.is_empty() {
                out.push(cleaned);
            }
        }
    }
    out
}

fn parse_skill_meta(fm: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut desc = None;
    for raw in fm.lines() {
        let trimmed = raw.trim();
        if let Some(val) = trimmed.strip_prefix("name:") {
            let cleaned = clean_yaml_scalar(val);
            if !cleaned.is_empty() {
                name = Some(cleaned);
            }
        } else if let Some(val) = trimmed.strip_prefix("description:") {
            let cleaned = clean_yaml_scalar(val);
            if !cleaned.is_empty() && cleaned != ">" && cleaned != ">-" && cleaned != "|" {
                desc = Some(cleaned);
            }
        }
    }
    (name, desc)
}

fn clean_yaml_scalar(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string()
}

fn build_globset(patterns: &[String]) -> Option<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    let mut added = 0usize;
    for pat in patterns {
        if let Ok(g) = Glob::new(pat) {
            builder.add(g);
            added += 1;
        }
    }
    if added == 0 {
        return None;
    }
    builder.build().ok()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn discovers_always_rules_path_scoped_rules_and_skills() {
        let dir = tempdir().expect("tempdir");
        fs::write(dir.path().join("AGENTS.md"), "Always run cargo test.").expect("agents");

        let rules_dir = dir.path().join(".perturn").join("rules");
        fs::create_dir_all(&rules_dir).expect("rules dir");
        fs::write(
            rules_dir.join("api.md"),
            "---\npaths:\n  - \"src/api/**\"\n---\nUse strict input validation on API handlers.\n",
        )
        .expect("api rule");

        let skill_dir = dir.path().join(".perturn").join("skills").join("rust-perf");
        fs::create_dir_all(&skill_dir).expect("skill dir");
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: rust-perf\ndescription: Profile Rust hot loops\n---\n# Rust Perf\n",
        )
        .expect("skill md");

        let mut loaded = RulesAndSkills::discover(dir.path(), None);
        assert_eq!(loaded.always_rules.len(), 1);
        assert_eq!(loaded.path_rules.len(), 1);
        assert_eq!(loaded.skills.len(), 1);
        assert_eq!(loaded.skills[0].name, "rust-perf");

        let initial_prompt = loaded.render_prompt_section();
        assert!(initial_prompt.contains("Always run cargo test."));
        assert!(initial_prompt.contains("rust-perf"));
        assert!(!initial_prompt.contains("strict input validation"));

        // Touching unrelated file must not activate api.md.
        assert_eq!(loaded.activate_for_path("README.md"), Vec::<String>::new());

        // Touching matching file activates api.md once.
        let activated = loaded.activate_for_path("src/api/users.rs");
        assert_eq!(activated.len(), 1);
        assert_eq!(
            loaded.activate_for_path("src/api/orders.rs"),
            Vec::<String>::new()
        );

        let updated_prompt = loaded.render_prompt_section();
        assert!(updated_prompt.contains("strict input validation"));
    }
}
