//! Auto-discovery of `AGENTS.md`, `CLAUDE.md`, `.perturn/rules/*.md` (including path-scoped
//! rules activated lazily on matching file touches), and `SKILL.md` packs.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};

/// Maximum bytes loaded from any single rule file so a huge markdown doc cannot blow the context.
const MAX_RULE_FILE_BYTES: usize = 32 * 1024;

/// Maximum bytes returned when loading a `SKILL.md` file via [`RulesAndSkills::load_skill_body`].
pub const MAX_SKILL_FILE_BYTES: usize = 64 * 1024;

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

/// Session-scoped loader holding always-on rules, lazy path-scoped rules, lazy monorepo
/// subdirectory rules, and skill metadata.
#[derive(Debug, Clone, Default)]
pub struct RulesAndSkills {
    pub always_rules: Vec<LoadedRule>,
    pub path_rules: Vec<PathScopedRule>,
    pub subdir_rules: Vec<LoadedRule>,
    pub skills: Vec<DiscoveredSkill>,
    activated_indices: HashSet<usize>,
    workspace_root: Option<PathBuf>,
    visited_subdirs: HashSet<PathBuf>,
}

impl RulesAndSkills {
    /// Discovers rules and skills from `workspace` and optional `home_dir` (`~/.perturn`).
    ///
    /// Derives the user home directory from `home_dir.and_then(Path::parent)` so isolated test
    /// tempdirs never leak skills from the host user's real `~/.agents/skills` or `~/.claude/skills`.
    pub fn discover(workspace: &Path, home_dir: Option<&Path>) -> Self {
        let user_home = home_dir.and_then(Path::parent);
        Self::discover_with_user_home(workspace, home_dir, user_home)
    }

    /// Discovers rules and skills using explicit `perturn_home` (`~/.perturn`) and `user_home` (`~`).
    pub fn discover_with_user_home(
        workspace: &Path,
        perturn_home: Option<&Path>,
        user_home: Option<&Path>,
    ) -> Self {
        let mut out = Self {
            workspace_root: Some(workspace.to_path_buf()),
            ..Self::default()
        };

        // 1. Workspace root instruction files (`AGENTS.md`, `CLAUDE.md`).
        for root_file in ["AGENTS.md", "CLAUDE.md"] {
            let path = workspace.join(root_file);
            if path.is_file() {
                out.ingest_rule_file(&path, workspace);
            }
        }

        // 2. Global `~/.perturn/rules/*.md` and workspace `.perturn/rules/*.md` + `.claude/rules/*.md`.
        if let Some(home) = perturn_home {
            out.ingest_rules_dir(&home.join("rules"), workspace);
        }
        out.ingest_rules_dir(&workspace.join(".perturn").join("rules"), workspace);
        out.ingest_rules_dir(&workspace.join(".claude").join("rules"), workspace);

        // 3. Skills in precedence order (lowest -> highest; later workspace skills override global):
        //    - `~/.claude/skills/*/SKILL.md`
        //    - `~/.agents/skills/*/SKILL.md`
        //    - `~/.perturn/skills/*/SKILL.md`
        //    - `<ws>/.claude/skills/*/SKILL.md`
        //    - `<ws>/.agents/skills/*/SKILL.md`
        //    - `<ws>/.perturn/skills/*/SKILL.md`
        if let Some(u_home) = user_home {
            out.ingest_skills_dir(&u_home.join(".claude").join("skills"));
            out.ingest_skills_dir(&u_home.join(".agents").join("skills"));
        }
        if let Some(p_home) = perturn_home {
            out.ingest_skills_dir(&p_home.join("skills"));
        }
        out.ingest_skills_dir(&workspace.join(".claude").join("skills"));
        out.ingest_skills_dir(&workspace.join(".agents").join("skills"));
        out.ingest_skills_dir(&workspace.join(".perturn").join("skills"));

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
        let Ok(canonical_root) = fs::canonicalize(dir) else {
            return;
        };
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
            let Ok(verified_md) =
                verify_skill_path_containment(&canonical_root, &skill_dir, &skill_md)
            else {
                continue;
            };
            let Ok(raw) = fs::read_to_string(&verified_md) else {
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

            // Later/more-specific workspace skill overrides global skill of the same lowercase name.
            if let Some(existing) = self
                .skills
                .iter_mut()
                .find(|s| s.name.eq_ignore_ascii_case(&name))
            {
                existing.name = name;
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

    /// Finds a discovered skill by name (case-insensitive).
    pub fn find_skill(&self, name: &str) -> Option<&DiscoveredSkill> {
        let target = name.trim();
        if target.is_empty() {
            return None;
        }
        self.skills
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(target))
    }

    /// Reads the `SKILL.md` contents for `name`, bounded to [`MAX_SKILL_FILE_BYTES`] (64 KiB).
    pub fn load_skill_body(&self, name: &str) -> Result<String, String> {
        let Some(skill) = self.find_skill(name) else {
            return Err(format!("unknown skill '{name}'"));
        };
        let skill_dir = skill.path.parent().ok_or_else(|| {
            format!(
                "invalid skill path for '{}': {}",
                skill.name,
                skill.path.display()
            )
        })?;
        let skills_root = skill_dir.parent().ok_or_else(|| {
            format!(
                "invalid skills root for '{}': {}",
                skill.name,
                skill.path.display()
            )
        })?;
        let canonical_root = fs::canonicalize(skills_root)
            .map_err(|e| format!("failed to resolve skills root for '{}': {e}", skill.name))?;
        let verified_path = verify_skill_path_containment(&canonical_root, skill_dir, &skill.path)?;
        let raw = fs::read_to_string(&verified_path).map_err(|e| {
            format!(
                "failed to read skill '{}' at {}: {e}",
                skill.name,
                skill.path.display()
            )
        })?;
        if raw.len() <= MAX_SKILL_FILE_BYTES {
            return Ok(raw);
        }
        let trailer = "\n\n... (SKILL.md truncated at 64 KiB)";
        let budget = MAX_SKILL_FILE_BYTES.saturating_sub(trailer.len());
        Ok(format!("{}{trailer}", truncate_utf8(&raw, budget)))
    }

    /// Activates any path-scoped rules matching `rel_path` (normalized with `/`) and lazily
    /// discovers monorepo subdirectory `AGENTS.md` / `CLAUDE.md` files along parent directories
    /// between the workspace root (exclusive) and the touched file's directory (inclusive).
    ///
    /// Returns the labels of newly activated rules (already-active rules are not re-triggered).
    pub fn activate_for_path(&mut self, rel_path: &str) -> Vec<String> {
        let trimmed = rel_path.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let norm = if let Some(ws) = &self.workspace_root
            && Path::new(trimmed).is_absolute()
        {
            let Ok(stripped) = Path::new(trimmed).strip_prefix(ws) else {
                return Vec::new();
            };
            stripped.to_string_lossy().replace('\\', "/")
        } else {
            trimmed.trim_start_matches("./").replace('\\', "/")
        };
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

        self.discover_subdir_rules(&norm, &mut newly_activated);
        newly_activated
    }

    fn discover_subdir_rules(&mut self, norm_rel: &str, newly_activated: &mut Vec<String>) {
        let Some(workspace) = self.workspace_root.clone() else {
            return;
        };

        // Collect strictly safe relative normal components so we never escape workspace_root.
        let mut parts: Vec<PathBuf> = Vec::new();
        for comp in Path::new(norm_rel).components() {
            match comp {
                Component::Normal(seg) => parts.push(PathBuf::from(seg)),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => return,
            }
        }
        if parts.is_empty() {
            return;
        }

        let candidate_full = parts.iter().fold(workspace.clone(), |acc, p| acc.join(p));
        let dir_depth = if candidate_full.is_dir() {
            parts.len()
        } else {
            parts.len().saturating_sub(1)
        };
        if dir_depth == 0 {
            return;
        }

        let mut rel_dir = PathBuf::new();
        for part in &parts[..dir_depth] {
            rel_dir.push(part);
            if !self.visited_subdirs.insert(rel_dir.clone()) {
                continue;
            }
            let abs_dir = workspace.join(&rel_dir);
            for filename in ["AGENTS.md", "CLAUDE.md"] {
                let path = abs_dir.join(filename);
                if !path.is_file() {
                    continue;
                }
                let Ok(raw) = fs::read_to_string(&path) else {
                    continue;
                };
                let bounded = truncate_utf8(&raw, MAX_RULE_FILE_BYTES);
                let (_fm, body) = split_frontmatter(bounded);
                let body = body.trim();
                if body.is_empty() {
                    continue;
                }
                let label = path
                    .strip_prefix(&workspace)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                newly_activated.push(label.clone());
                self.subdir_rules.push(LoadedRule {
                    source: path,
                    label,
                    body: body.to_string(),
                });
            }
        }
    }

    /// Renders all currently active rules (always-on + activated path-scoped + lazy subdir rules)
    /// and the skills index for inclusion in the system prompt.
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
        for rule in &self.subdir_rules {
            let _ = write!(
                out,
                "\n\n## Directory Rules ({} — matched files)\n{}",
                rule.label, rule.body
            );
        }
        if !self.skills.is_empty() {
            out.push_str(
                "\n\n## Available Skills (call load_skill or read the SKILL.md path when relevant)\n",
            );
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
        self.activated_indices.len() + self.subdir_rules.len()
    }

    pub fn active_subdir_rule_count(&self) -> usize {
        self.subdir_rules.len()
    }
}

fn verify_skill_path_containment(
    canonical_skills_root: &Path,
    skill_dir: &Path,
    skill_md: &Path,
) -> Result<PathBuf, String> {
    let canonical_dir = fs::canonicalize(skill_dir).map_err(|e| {
        format!(
            "failed to resolve skill directory {}: {e}",
            skill_dir.display()
        )
    })?;
    if !canonical_dir.starts_with(canonical_skills_root) {
        return Err(format!(
            "refusing to load skill directory '{}' escaping skills root '{}'",
            skill_dir.display(),
            canonical_skills_root.display()
        ));
    }
    let canonical_md = fs::canonicalize(skill_md)
        .map_err(|e| format!("failed to resolve SKILL.md {}: {e}", skill_md.display()))?;
    if !canonical_md.starts_with(canonical_skills_root) || !canonical_md.starts_with(&canonical_dir)
    {
        return Err(format!(
            "refusing to load SKILL.md '{}' escaping skills root '{}'",
            skill_md.display(),
            canonical_skills_root.display()
        ));
    }
    Ok(canonical_md)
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

    #[test]
    fn discovers_user_agents_and_claude_skills_with_workspace_precedence() {
        let user_home = tempdir().expect("user home");
        let perturn_home = user_home.path().join(".perturn");
        let ws = tempdir().expect("workspace");

        // User-global ~/.agents/skills and ~/.claude/skills
        let global_agents = user_home.path().join(".agents").join("skills").join("aws");
        fs::create_dir_all(&global_agents).expect("mkdir");
        fs::write(
            global_agents.join("SKILL.md"),
            "---\nname: aws-helper\ndescription: Global agents skill\n---\n# Global AWS\n",
        )
        .expect("write");

        let global_claude = user_home
            .path()
            .join(".claude")
            .join("skills")
            .join("shared");
        fs::create_dir_all(&global_claude).expect("mkdir");
        fs::write(
            global_claude.join("SKILL.md"),
            "---\nname: Shared-Skill\ndescription: Global claude skill\n---\n# Global Shared\n",
        )
        .expect("write");

        // Workspace .claude/skills overrides global skill case-insensitively
        let ws_claude = ws.path().join(".claude").join("skills").join("shared");
        fs::create_dir_all(&ws_claude).expect("mkdir");
        fs::write(
            ws_claude.join("SKILL.md"),
            "---\nname: shared-skill\ndescription: Workspace claude override\n---\n# WS Shared\n",
        )
        .expect("write");

        // Using discover(ws, Some(&perturn_home)) derives user_home from perturn_home.parent().
        let loaded = RulesAndSkills::discover(ws.path(), Some(&perturn_home));
        assert_eq!(loaded.skills.len(), 2);

        let aws = loaded.find_skill("AWS-HELPER").expect("find aws skill");
        assert_eq!(aws.description, "Global agents skill");

        let shared = loaded.find_skill("shared-skill").expect("find shared");
        assert_eq!(shared.description, "Workspace claude override");
        assert!(shared.path.starts_with(ws.path()));
    }

    #[test]
    fn lazily_discovers_monorepo_subdir_agents_and_claude_md_once() {
        let ws = tempdir().expect("workspace");
        fs::write(ws.path().join("AGENTS.md"), "Root workspace rule.").expect("root agents");

        let crate_dir = ws.path().join("crates").join("foo");
        let src_dir = crate_dir.join("src");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::write(crate_dir.join("AGENTS.md"), "Foo crate AGENTS rule.").expect("foo agents");
        fs::write(src_dir.join("CLAUDE.md"), "Foo src CLAUDE rule.").expect("src claude");
        fs::write(src_dir.join("lib.rs"), "pub fn hi() {}\n").expect("lib.rs");

        let mut loaded = RulesAndSkills::discover(ws.path(), None);
        assert_eq!(loaded.always_rules.len(), 1);
        assert_eq!(loaded.subdir_rules.len(), 0);

        // Touching root file does not re-load root AGENTS.md into subdir_rules.
        assert_eq!(loaded.activate_for_path("README.md"), Vec::<String>::new());
        assert_eq!(loaded.subdir_rules.len(), 0);

        // Touching nested file activates both crates/foo/AGENTS.md and crates/foo/src/CLAUDE.md.
        let first = loaded.activate_for_path("crates/foo/src/lib.rs");
        assert_eq!(
            first,
            vec![
                "crates/foo/AGENTS.md".to_string(),
                "crates/foo/src/CLAUDE.md".to_string()
            ]
        );
        assert_eq!(loaded.active_subdir_rule_count(), 2);
        assert_eq!(loaded.active_path_rule_count(), 2);

        // Second touch in same subdir does not re-activate.
        assert_eq!(
            loaded.activate_for_path("crates/foo/src/other.rs"),
            Vec::<String>::new()
        );

        // Path traversal attempt is safely ignored.
        assert_eq!(
            loaded.activate_for_path("../outside/file.rs"),
            Vec::<String>::new()
        );

        let prompt = loaded.render_prompt_section();
        assert!(prompt.contains("Root workspace rule."));
        assert!(prompt.contains("Foo crate AGENTS rule."));
        assert!(prompt.contains("Foo src CLAUDE rule."));
    }

    #[test]
    fn load_skill_body_reads_full_content_and_bounds_to_64_kib() {
        let ws = tempdir().expect("workspace");
        let small_dir = ws.path().join(".agents").join("skills").join("small");
        let big_dir = ws.path().join(".agents").join("skills").join("big");
        fs::create_dir_all(&small_dir).expect("mkdir small");
        fs::create_dir_all(&big_dir).expect("mkdir big");

        fs::write(
            small_dir.join("SKILL.md"),
            "---\nname: small\ndescription: Small skill\n---\nFollow step 1 and step 2.\n",
        )
        .expect("write small");

        let oversized = format!(
            "---\nname: big\ndescription: Oversized skill\n---\n{}\n",
            "A".repeat(MAX_SKILL_FILE_BYTES + 4096)
        );
        fs::write(big_dir.join("SKILL.md"), oversized).expect("write big");

        let loaded = RulesAndSkills::discover(ws.path(), None);
        let small_body = loaded.load_skill_body("SMALL").expect("load small");
        assert!(small_body.contains("Follow step 1 and step 2."));

        let big_body = loaded.load_skill_body("big").expect("load big");
        assert!(big_body.len() <= MAX_SKILL_FILE_BYTES);
        assert!(big_body.contains("truncated at 64 KiB"));

        let missing = loaded.load_skill_body("does-not-exist");
        assert!(missing.is_err());
    }

    #[test]
    fn skill_containment_rejects_escaping_paths_and_symlinks() {
        let ws = tempdir().expect("workspace");
        let outside = tempdir().expect("outside");
        let skills_root = ws.path().join(".perturn").join("skills");
        let safe_dir = skills_root.join("safe");
        fs::create_dir_all(&safe_dir).expect("mkdir safe");
        let safe_md = safe_dir.join("SKILL.md");
        fs::write(&safe_md, "---\nname: safe\n---\nSafe skill body.\n").expect("write safe");

        let outside_dir = outside.path().join("escaped-skill");
        fs::create_dir_all(&outside_dir).expect("mkdir outside");
        let outside_md = outside_dir.join("SKILL.md");
        fs::write(&outside_md, "---\nname: secret\n---\nTOP SECRET\n").expect("write outside");

        let canonical_root = fs::canonicalize(&skills_root).expect("canon root");
        assert!(verify_skill_path_containment(&canonical_root, &safe_dir, &safe_md).is_ok());
        assert!(verify_skill_path_containment(&canonical_root, &outside_dir, &outside_md).is_err());
        assert!(verify_skill_path_containment(&canonical_root, &safe_dir, &outside_md).is_err());

        // Also test real OS symlink escape when symlink creation is permitted.
        let link_file_dir = skills_root.join("linked-file");
        fs::create_dir_all(&link_file_dir).expect("mkdir linked-file");
        let linked_md = link_file_dir.join("SKILL.md");
        let linked_dir = skills_root.join("linked-dir");

        #[cfg(unix)]
        let file_link_res = std::os::unix::fs::symlink(&outside_md, &linked_md);
        #[cfg(windows)]
        let file_link_res = std::os::windows::fs::symlink_file(&outside_md, &linked_md);

        #[cfg(unix)]
        let dir_link_res = std::os::unix::fs::symlink(&outside_dir, &linked_dir);
        #[cfg(windows)]
        let dir_link_res = std::os::windows::fs::symlink_dir(&outside_dir, &linked_dir);

        if file_link_res.is_ok() || dir_link_res.is_ok() {
            let loaded = RulesAndSkills::discover(ws.path(), None);
            assert!(
                loaded.find_skill("secret").is_none(),
                "escaping symlinked SKILL.md or skill dir must not be discovered"
            );
            assert!(loaded.find_skill("safe").is_some());
        }
    }
}
