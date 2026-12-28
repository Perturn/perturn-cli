//! Multi-file atomic `apply_patch` tool supporting structured `*** Begin Patch` / `*** End Patch`
//! additions, updates, moves, and deletions with full in-memory pre-validation, workspace path
//! boundary guarding, read-before-edit checks, structured diffs, and post-edit LSP diagnostics.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use async_trait::async_trait;
use perturn_protocol::{FileDiff, ToolResultContent};
use serde_json::{Value, json};

use crate::context::{ToolContext, compute_file_diff};
use crate::lsp::collect_post_edit_diagnostics;
use crate::truncate::{DEFAULT_MAX_OUTPUT_BYTES, bound_output};
use crate::{Tool, ToolError, ToolOutput, ToolSpec};

const MAX_COMBINED_DIFF_BYTES: usize = 16 * 1024;

/// A single parsed file operation inside a structured patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchOp {
    AddFile {
        path: String,
        content: String,
    },
    DeleteFile {
        path: String,
    },
    UpdateFile {
        path: String,
        move_to: Option<String>,
        hunks: Vec<PatchHunk>,
    },
}

/// A single `@@` hunk inside an `Update File` operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchHunk {
    pub context_header: Option<String>,
    pub lines: Vec<HunkLine>,
    pub is_eof: bool,
}

/// One line inside a [`PatchHunk`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkLine {
    Context(String),
    Remove(String),
    Add(String),
}

/// Parses a structured multi-file patch delimited by `*** Begin Patch` and `*** End Patch`.
pub fn parse_patch(raw: &str) -> Result<Vec<PatchOp>, ToolError> {
    let normalized = raw.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    let mut idx = 0usize;
    while idx < lines.len() && lines[idx].trim().is_empty() {
        idx += 1;
    }
    if idx >= lines.len() || lines[idx].trim() != "*** Begin Patch" {
        return Err(ToolError::InvalidInput(
            "patch must begin with '*** Begin Patch'".to_string(),
        ));
    }
    idx += 1;

    let mut ops = Vec::new();
    let mut found_end = false;

    while idx < lines.len() {
        let line = lines[idx];
        if line.trim() == "*** End Patch" {
            found_end = true;
            idx += 1;
            break;
        }
        if line.trim().is_empty() {
            idx += 1;
            continue;
        }

        if let Some(rest) = line.strip_prefix("*** Add File:") {
            let path = require_directive_path(rest, "*** Add File:")?;
            idx += 1;
            let content = parse_add_file_body(&lines, &mut idx, path)?;
            ops.push(PatchOp::AddFile {
                path: path.to_string(),
                content,
            });
        } else if let Some(rest) = line.strip_prefix("*** Delete File:") {
            let path = require_directive_path(rest, "*** Delete File:")?;
            idx += 1;
            ops.push(PatchOp::DeleteFile {
                path: path.to_string(),
            });
        } else if let Some(rest) = line.strip_prefix("*** Update File:") {
            let path = require_directive_path(rest, "*** Update File:")?;
            idx += 1;
            let op = parse_update_file_body(&lines, &mut idx, path)?;
            ops.push(op);
        } else {
            return Err(ToolError::InvalidInput(format!(
                "unexpected line {} in patch: '{line}'",
                idx + 1
            )));
        }
    }

    if !found_end {
        return Err(ToolError::InvalidInput(
            "patch must end with '*** End Patch'".to_string(),
        ));
    }
    for trailing in &lines[idx..] {
        if !trailing.trim().is_empty() {
            return Err(ToolError::InvalidInput(format!(
                "unexpected content after '*** End Patch': '{trailing}'"
            )));
        }
    }
    if ops.is_empty() {
        return Err(ToolError::InvalidInput(
            "patch contains no file operations".to_string(),
        ));
    }
    Ok(ops)
}

/// Extracts every file path referenced by a patch (including `Move to` destinations).
pub fn extract_patch_paths(raw: &str) -> Result<Vec<String>, ToolError> {
    let ops = parse_patch(raw)?;
    let mut paths = Vec::new();
    for op in ops {
        match op {
            PatchOp::AddFile { path, .. } | PatchOp::DeleteFile { path } => paths.push(path),
            PatchOp::UpdateFile { path, move_to, .. } => {
                paths.push(path);
                if let Some(dest) = move_to {
                    paths.push(dest);
                }
            }
        }
    }
    Ok(paths)
}

fn require_directive_path<'a>(rest: &'a str, directive: &str) -> Result<&'a str, ToolError> {
    let path = rest.trim();
    if path.is_empty() {
        return Err(ToolError::InvalidInput(format!(
            "missing file path after '{directive}'"
        )));
    }
    Ok(path)
}

fn parse_add_file_body(lines: &[&str], idx: &mut usize, path: &str) -> Result<String, ToolError> {
    let mut added = Vec::new();
    while *idx < lines.len() {
        let line = lines[*idx];
        if line.starts_with("*** ") {
            break;
        }
        if let Some(content_line) = line.strip_prefix('+') {
            added.push(content_line);
            *idx += 1;
        } else if line.is_empty() && next_is_directive(lines, *idx) {
            *idx += 1;
            break;
        } else {
            return Err(ToolError::InvalidInput(format!(
                "Add File '{path}' line {} must start with '+' (got '{line}')",
                *idx + 1
            )));
        }
    }
    if added.is_empty() {
        Ok(String::new())
    } else {
        let mut out = added.join("\n");
        out.push('\n');
        Ok(out)
    }
}

fn parse_update_file_body(
    lines: &[&str],
    idx: &mut usize,
    path: &str,
) -> Result<PatchOp, ToolError> {
    let move_to = if *idx < lines.len()
        && let Some(rest) = lines[*idx].strip_prefix("*** Move to:")
    {
        let dest = require_directive_path(rest, "*** Move to:")?;
        *idx += 1;
        Some(dest.to_string())
    } else {
        None
    };

    let mut hunks = Vec::new();
    while *idx < lines.len() {
        let line = lines[*idx];
        if line.starts_with("*** ") {
            break;
        }
        if line.trim().is_empty() && next_is_directive(lines, *idx) {
            *idx += 1;
            break;
        }
        let Some(after_at) = line.strip_prefix("@@") else {
            return Err(ToolError::InvalidInput(format!(
                "Update File '{path}' expected '@@' hunk header at line {}, got '{line}'",
                *idx + 1
            )));
        };
        let context_header = parse_hunk_header(after_at);
        *idx += 1;

        let mut hunk_lines = Vec::new();
        let mut is_eof = false;
        while *idx < lines.len() {
            let hline = lines[*idx];
            if hline == "*** End of File" {
                is_eof = true;
                *idx += 1;
                break;
            }
            if hline.starts_with("@@") || hline.starts_with("*** ") {
                break;
            }
            if let Some(s) = hline.strip_prefix(' ') {
                hunk_lines.push(HunkLine::Context(s.to_string()));
            } else if let Some(s) = hline.strip_prefix('-') {
                hunk_lines.push(HunkLine::Remove(s.to_string()));
            } else if let Some(s) = hline.strip_prefix('+') {
                hunk_lines.push(HunkLine::Add(s.to_string()));
            } else if hline.is_empty() {
                if next_is_directive(lines, *idx) {
                    *idx += 1;
                    break;
                }
                hunk_lines.push(HunkLine::Context(String::new()));
            } else {
                return Err(ToolError::InvalidInput(format!(
                    "Update File '{path}' invalid hunk line {} (expected ' ', '-', or '+'): '{hline}'",
                    *idx + 1
                )));
            }
            *idx += 1;
        }

        if hunk_lines.is_empty() {
            return Err(ToolError::InvalidInput(format!(
                "Update File '{path}' contains an empty '@@' hunk"
            )));
        }
        hunks.push(PatchHunk {
            context_header,
            lines: hunk_lines,
            is_eof,
        });
    }

    if hunks.is_empty() && move_to.is_none() {
        return Err(ToolError::InvalidInput(format!(
            "Update File '{path}' has no hunks and no '*** Move to:' target"
        )));
    }

    Ok(PatchOp::UpdateFile {
        path: path.to_string(),
        move_to,
        hunks,
    })
}

fn parse_hunk_header(after_at: &str) -> Option<String> {
    let trimmed = after_at.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Strip unified-diff range prefix like `-10,5 +10,6 @@` if present.
    if let Some((_, rest)) = trimmed.split_once("@@") {
        let trailing = rest.trim();
        if trailing.is_empty() {
            None
        } else {
            Some(trailing.to_string())
        }
    } else {
        Some(trimmed.to_string())
    }
}

fn next_is_directive(lines: &[&str], current_idx: usize) -> bool {
    let mut look = current_idx + 1;
    while look < lines.len() && lines[look].trim().is_empty() {
        look += 1;
    }
    look >= lines.len() || lines[look].starts_with("*** ")
}

/// Applies all hunks to `before` in memory, returning the updated file content or an error.
fn apply_hunks(before: &str, hunks: &[PatchHunk], display_path: &str) -> Result<String, ToolError> {
    if hunks.is_empty() {
        return Ok(before.to_string());
    }
    let has_crlf = before.contains("\r\n");
    let normalized = before.replace("\r\n", "\n");
    let had_trailing_newline = normalized.ends_with('\n');
    let mut lines: Vec<String> = if normalized.is_empty() {
        Vec::new()
    } else {
        normalized
            .strip_suffix('\n')
            .unwrap_or(&normalized)
            .split('\n')
            .map(String::from)
            .collect()
    };

    let mut cursor = 0usize;
    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        let old_lines: Vec<&str> = hunk
            .lines
            .iter()
            .filter_map(|l| match l {
                HunkLine::Context(s) | HunkLine::Remove(s) => Some(s.as_str()),
                HunkLine::Add(_) => None,
            })
            .collect();
        let new_lines: Vec<String> = hunk
            .lines
            .iter()
            .filter_map(|l| match l {
                HunkLine::Context(s) | HunkLine::Add(s) => Some(s.clone()),
                HunkLine::Remove(_) => None,
            })
            .collect();

        if old_lines.is_empty() {
            if lines.is_empty() {
                lines = new_lines;
                cursor = lines.len();
                continue;
            }
            if hunk.is_eof {
                lines.extend(new_lines);
                cursor = lines.len();
                continue;
            }
            return Err(ToolError::InvalidInput(format!(
                "{display_path}: hunk #{} has no context or removed lines to anchor insertion",
                hunk_idx + 1
            )));
        }

        let pos = locate_hunk(
            &lines,
            &old_lines,
            cursor,
            hunk.context_header.as_deref(),
            hunk.is_eof,
            display_path,
            hunk_idx + 1,
        )?;

        lines.splice(pos..pos + old_lines.len(), new_lines.iter().cloned());
        cursor = pos + new_lines.len();
    }

    if lines.is_empty() {
        return Ok(String::new());
    }
    let mut out = lines.join("\n");
    if had_trailing_newline || before.is_empty() {
        out.push('\n');
    }
    if has_crlf {
        out = out.replace('\n', "\r\n");
    }
    Ok(out)
}

fn locate_hunk(
    lines: &[String],
    old_lines: &[&str],
    cursor: usize,
    context_header: Option<&str>,
    is_eof: bool,
    display_path: &str,
    hunk_num: usize,
) -> Result<usize, ToolError> {
    if old_lines.len() > lines.len() {
        return Err(ToolError::InvalidInput(format!(
            "{display_path}: hunk #{hunk_num} is longer than file contents"
        )));
    }

    // Optional semantic anchor from `@@ <context_header>`.
    if let Some(header) = context_header
        && let Some(anchor_idx) = find_unique_anchor(lines, header, cursor)
        && let Ok(pos) =
            find_unique_match_in_range(lines, old_lines, anchor_idx, is_eof, display_path, hunk_num)
    {
        return Ok(pos);
    }

    match find_unique_match_in_range(lines, old_lines, cursor, is_eof, display_path, hunk_num) {
        Ok(pos) => Ok(pos),
        Err(first_err) if cursor > 0 => {
            // Fall back to a full-file scan only if the hunk didn't match at or after `cursor`.
            find_unique_match_in_range(lines, old_lines, 0, is_eof, display_path, hunk_num)
                .map_err(|_| first_err)
        }
        Err(err) => Err(err),
    }
}

fn find_unique_anchor(lines: &[String], header: &str, start: usize) -> Option<usize> {
    let exact: Vec<usize> = lines
        .iter()
        .enumerate()
        .skip(start)
        .filter(|(_, line)| line.as_str() == header)
        .map(|(i, _)| i)
        .collect();
    if exact.len() == 1 {
        return Some(exact[0]);
    }
    let trimmed_header = header.trim();
    let trimmed: Vec<usize> = lines
        .iter()
        .enumerate()
        .skip(start)
        .filter(|(_, line)| line.trim() == trimmed_header)
        .map(|(i, _)| i)
        .collect();
    if trimmed.len() == 1 {
        return Some(trimmed[0]);
    }
    None
}

fn find_unique_match_in_range(
    lines: &[String],
    old_lines: &[&str],
    start: usize,
    is_eof: bool,
    display_path: &str,
    hunk_num: usize,
) -> Result<usize, ToolError> {
    let max_start = lines.len().saturating_sub(old_lines.len());
    if start > max_start {
        return Err(ToolError::InvalidInput(format!(
            "{display_path}: hunk #{hunk_num} failed to match current file contents"
        )));
    }

    if is_eof {
        let eof_pos = max_start;
        if matches_exact(lines, old_lines, eof_pos) || matches_trimmed(lines, old_lines, eof_pos) {
            return Ok(eof_pos);
        }
    }

    let exact_matches: Vec<usize> = (start..=max_start)
        .filter(|&pos| matches_exact(lines, old_lines, pos))
        .collect();
    match exact_matches.len() {
        1 => return Ok(exact_matches[0]),
        n if n > 1 => {
            return Err(ToolError::InvalidInput(format!(
                "{display_path}: hunk #{hunk_num} is ambiguous (matched {n} locations); add more context lines"
            )));
        }
        _ => {}
    }

    // Fallback: match with trailing whitespace trimmed on each line (only if unique).
    let trimmed_matches: Vec<usize> = (start..=max_start)
        .filter(|&pos| matches_trimmed(lines, old_lines, pos))
        .collect();
    match trimmed_matches.len() {
        1 => Ok(trimmed_matches[0]),
        n if n > 1 => Err(ToolError::InvalidInput(format!(
            "{display_path}: hunk #{hunk_num} is ambiguous after trailing-whitespace trim (matched {n} locations); add more context lines"
        ))),
        _ => Err(ToolError::InvalidInput(format!(
            "{display_path}: hunk #{hunk_num} failed to match current file contents"
        ))),
    }
}

fn matches_exact(lines: &[String], old_lines: &[&str], pos: usize) -> bool {
    old_lines
        .iter()
        .enumerate()
        .all(|(k, expected)| lines[pos + k] == *expected)
}

fn matches_trimmed(lines: &[String], old_lines: &[&str], pos: usize) -> bool {
    old_lines
        .iter()
        .enumerate()
        .all(|(k, expected)| lines[pos + k].trim_end() == expected.trim_end())
}

struct VirtualFile {
    original_existed: bool,
    current: Option<String>,
    created_in_patch: bool,
}

enum PlannedSummary {
    Added {
        rel: String,
        diff: FileDiff,
    },
    Updated {
        rel: String,
        diff: FileDiff,
    },
    Moved {
        from_rel: String,
        to_rel: String,
        diff: FileDiff,
    },
    Deleted {
        rel: String,
        diff: FileDiff,
    },
}

struct PatchPlan {
    overlay: BTreeMap<PathBuf, VirtualFile>,
    summaries: Vec<PlannedSummary>,
    modified_paths: Vec<PathBuf>,
}

enum PlanOutcome {
    Ready(PatchPlan),
    RecoverableError(String),
}

fn build_patch_plan(ops: &[PatchOp], ctx: &ToolContext) -> Result<PlanOutcome, ToolError> {
    let mut overlay: BTreeMap<PathBuf, VirtualFile> = BTreeMap::new();
    let mut summaries = Vec::with_capacity(ops.len());
    let mut modified_paths = Vec::new();

    for op in ops {
        match op {
            PatchOp::AddFile { path, content } => {
                let abs = ctx.resolve_workspace_path(path)?;
                ctx.check_write_allowed(&abs)?;
                let entry = load_virtual_entry(&mut overlay, &abs)?;
                if entry.current.is_some() {
                    return Err(ToolError::InvalidInput(format!(
                        "cannot add '{path}': file already exists"
                    )));
                }
                entry.current = Some(content.clone());
                entry.created_in_patch = true;

                let rel = ctx.display_rel(&abs);
                let diff = compute_file_diff(&rel, "", content);
                summaries.push(PlannedSummary::Added { rel, diff });
                modified_paths.push(abs);
            }
            PatchOp::DeleteFile { path } => {
                let abs = ctx.resolve_workspace_path(path)?;
                ctx.check_write_allowed(&abs)?;
                let entry = load_virtual_entry(&mut overlay, &abs)?;
                let Some(before) = entry.current.clone() else {
                    return Err(ToolError::InvalidInput(format!(
                        "cannot delete '{path}': file does not exist"
                    )));
                };
                if !entry.created_in_patch && !ctx.was_read(&abs) {
                    return Ok(PlanOutcome::RecoverableError(format!(
                        "read '{path}' before deleting it so you have its exact current contents"
                    )));
                }
                entry.current = None;

                let rel = ctx.display_rel(&abs);
                let diff = compute_file_diff(&rel, &before, "");
                summaries.push(PlannedSummary::Deleted { rel, diff });
            }
            PatchOp::UpdateFile {
                path,
                move_to,
                hunks,
            } => {
                if let Some(err_msg) = plan_update_file(
                    path,
                    move_to.as_deref(),
                    hunks,
                    ctx,
                    &mut overlay,
                    &mut summaries,
                    &mut modified_paths,
                )? {
                    return Ok(PlanOutcome::RecoverableError(err_msg));
                }
            }
        }
    }

    Ok(PlanOutcome::Ready(PatchPlan {
        overlay,
        summaries,
        modified_paths,
    }))
}

fn plan_update_file(
    path: &str,
    move_to: Option<&str>,
    hunks: &[PatchHunk],
    ctx: &ToolContext,
    overlay: &mut BTreeMap<PathBuf, VirtualFile>,
    summaries: &mut Vec<PlannedSummary>,
    modified_paths: &mut Vec<PathBuf>,
) -> Result<Option<String>, ToolError> {
    let abs = ctx.resolve_workspace_path(path)?;
    ctx.check_write_allowed(&abs)?;
    let dest_abs = match move_to {
        Some(dest) => {
            let resolved = ctx.resolve_workspace_path(dest)?;
            ctx.check_write_allowed(&resolved)?;
            Some(resolved)
        }
        None => None,
    };

    let (before, created_in_patch) = {
        let entry = load_virtual_entry(overlay, &abs)?;
        let Some(content) = entry.current.clone() else {
            return Err(ToolError::InvalidInput(format!(
                "cannot update '{path}': file does not exist"
            )));
        };
        (content, entry.created_in_patch)
    };
    if !created_in_patch && !ctx.was_read(&abs) {
        return Ok(Some(format!(
            "read '{path}' before editing it so you have its exact current contents"
        )));
    }

    let rel = ctx.display_rel(&abs);
    let after = apply_hunks(&before, hunks, &rel)?;

    if let Some(target_abs) = dest_abs
        && target_abs != abs
    {
        let target_entry = load_virtual_entry(overlay, &target_abs)?;
        if target_entry.current.is_some() {
            return Err(ToolError::InvalidInput(format!(
                "cannot move '{path}' to '{}': destination already exists",
                move_to.unwrap_or_default()
            )));
        }
        target_entry.current = Some(after.clone());
        target_entry.created_in_patch = true;
        if let Some(src_entry) = overlay.get_mut(&abs) {
            src_entry.current = None;
        }
        let to_rel = ctx.display_rel(&target_abs);
        let diff = compute_file_diff(&to_rel, &before, &after);
        summaries.push(PlannedSummary::Moved {
            from_rel: rel,
            to_rel,
            diff,
        });
        modified_paths.push(target_abs);
    } else {
        if let Some(src_entry) = overlay.get_mut(&abs) {
            src_entry.current = Some(after.clone());
        }
        let diff = compute_file_diff(&rel, &before, &after);
        summaries.push(PlannedSummary::Updated { rel, diff });
        modified_paths.push(abs);
    }
    Ok(None)
}

fn load_virtual_entry<'a>(
    overlay: &'a mut BTreeMap<PathBuf, VirtualFile>,
    abs: &PathBuf,
) -> Result<&'a mut VirtualFile, ToolError> {
    if !overlay.contains_key(abs) {
        if abs.is_dir() {
            return Err(ToolError::InvalidInput(format!(
                "'{}' is a directory, not a file",
                abs.display()
            )));
        }
        let (original_existed, current) = if abs.exists() {
            let text = fs::read_to_string(abs)
                .map_err(|e| ToolError::Execution(format!("read {}: {e}", abs.display())))?;
            (true, Some(text))
        } else {
            (false, None)
        };
        overlay.insert(
            abs.clone(),
            VirtualFile {
                original_existed,
                current,
                created_in_patch: false,
            },
        );
    }
    overlay
        .get_mut(abs)
        .ok_or_else(|| ToolError::Execution("virtual patch overlay entry missing".to_string()))
}

fn commit_patch_plan(plan: &PatchPlan, ctx: &ToolContext) -> Result<(), ToolError> {
    // Write all created/updated files first, then remove deleted/moved-away sources.
    for (abs, file) in &plan.overlay {
        if let Some(ref content) = file.current {
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    ToolError::Execution(format!("create parent dirs for {}: {e}", abs.display()))
                })?;
            }
            fs::write(abs, content)
                .map_err(|e| ToolError::Execution(format!("write {}: {e}", abs.display())))?;
            ctx.record_read(abs);
        }
    }
    for (abs, file) in &plan.overlay {
        if file.current.is_none() && file.original_existed && abs.exists() {
            fs::remove_file(abs)
                .map_err(|e| ToolError::Execution(format!("delete {}: {e}", abs.display())))?;
        }
    }
    Ok(())
}

fn combine_diffs(summaries: &[PlannedSummary]) -> Option<FileDiff> {
    if summaries.is_empty() {
        return None;
    }
    if summaries.len() == 1 {
        let diff = match &summaries[0] {
            PlannedSummary::Added { diff, .. }
            | PlannedSummary::Updated { diff, .. }
            | PlannedSummary::Moved { diff, .. }
            | PlannedSummary::Deleted { diff, .. } => diff.clone(),
        };
        return Some(diff);
    }

    let mut unified = String::new();
    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;
    let mut truncated = false;

    for summary in summaries {
        let diff = match summary {
            PlannedSummary::Added { diff, .. }
            | PlannedSummary::Updated { diff, .. }
            | PlannedSummary::Moved { diff, .. }
            | PlannedSummary::Deleted { diff, .. } => diff,
        };
        added_lines += diff.added_lines;
        removed_lines += diff.removed_lines;
        truncated |= diff.truncated;
        if !unified.is_empty() && !unified.ends_with('\n') {
            unified.push('\n');
        }
        unified.push_str(&diff.unified_diff);
    }

    if unified.len() > MAX_COMBINED_DIFF_BYTES {
        let mut end = MAX_COMBINED_DIFF_BYTES;
        while end > 0 && !unified.is_char_boundary(end) {
            end -= 1;
        }
        unified.truncate(end);
        unified.push_str("\n... (diff truncated)\n");
        truncated = true;
    }

    Some(FileDiff {
        path: format!("{} files", summaries.len()),
        unified_diff: unified,
        added_lines,
        removed_lines,
        truncated,
    })
}

fn format_patch_summary(summaries: &[PlannedSummary]) -> String {
    let mut out = format!(
        "Applied patch ({} file{}):\n",
        summaries.len(),
        if summaries.len() == 1 { "" } else { "s" }
    );
    for summary in summaries {
        match summary {
            PlannedSummary::Added { rel, diff } => {
                let _ = writeln!(
                    out,
                    "- A {rel} (+{} -{})",
                    diff.added_lines, diff.removed_lines
                );
            }
            PlannedSummary::Updated { rel, diff } => {
                let _ = writeln!(
                    out,
                    "- M {rel} (+{} -{})",
                    diff.added_lines, diff.removed_lines
                );
            }
            PlannedSummary::Moved {
                from_rel,
                to_rel,
                diff,
            } => {
                let _ = writeln!(
                    out,
                    "- R {from_rel} -> {to_rel} (+{} -{})",
                    diff.added_lines, diff.removed_lines
                );
            }
            PlannedSummary::Deleted { rel, diff } => {
                let _ = writeln!(
                    out,
                    "- D {rel} (+{} -{})",
                    diff.added_lines, diff.removed_lines
                );
            }
        }
    }
    out.trim_end().to_string()
}

/// Multi-file atomic `apply_patch` tool (`read_only: false`).
pub struct ApplyPatchTool;

#[async_trait]
impl Tool for ApplyPatchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apply_patch".to_string(),
            description: "Atomically apply a structured multi-file patch (`*** Begin Patch` ... `*** End Patch`) supporting `*** Add File:`, `*** Update File:` (with optional `*** Move to:` and `@@` hunks), and `*** Delete File:`. All hunks and paths are validated in memory before any file is written; existing files must be read first.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "patch": {
                        "type": "string",
                        "description": "Structured patch text delimited by `*** Begin Patch` and `*** End Patch`"
                    }
                },
                "required": ["patch"]
            }),
            read_only: false,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let patch_text = input
            .get("patch")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidInput("missing string field 'patch'".to_string()))?;

        let ops = parse_patch(patch_text)?;
        let plan = match build_patch_plan(&ops, ctx)? {
            PlanOutcome::Ready(plan) => plan,
            PlanOutcome::RecoverableError(msg) => return Ok(ToolOutput::error(msg)),
        };

        commit_patch_plan(&plan, ctx)?;

        // Collect LSP diagnostics only for files that currently exist after the patch.
        let live_modified: Vec<PathBuf> = plan
            .modified_paths
            .into_iter()
            .filter(|p| plan.overlay.get(p).is_some_and(|v| v.current.is_some()))
            .collect();

        let mut text = format_patch_summary(&plan.summaries);
        if let Some(diags) =
            collect_post_edit_diagnostics(&ctx.lsp, &ctx.workspace_root, &live_modified).await
        {
            let _ = write!(text, "\n\nLSP diagnostics:\n{diags}");
        }

        let diff = combine_diffs(&plan.summaries);
        let (bounded, overflow_path) = bound_output(&text, DEFAULT_MAX_OUTPUT_BYTES);
        Ok(ToolOutput {
            content: vec![ToolResultContent::Text { text: bounded }],
            is_error: false,
            diff,
            overflow_path,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_protocol::TurnMode;
    use tempfile::tempdir;

    #[tokio::test]
    async fn multi_file_add_update_move_and_delete_patch_succeeds() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        let update_file = root.join("notes.txt");
        let move_src = root.join("old_name.txt");
        let delete_file = root.join("obsolete.txt");
        fs::write(&update_file, "alpha\nbeta\ngamma\n").expect("seed notes");
        fs::write(&move_src, "hello\nworld\n").expect("seed move src");
        fs::write(&delete_file, "remove me\n").expect("seed delete");

        let ctx = ToolContext::new(root.to_path_buf(), TurnMode::Agent);
        // Record reads for existing files that will be updated/moved/deleted.
        for path in [&update_file, &move_src, &delete_file] {
            let abs = ctx
                .resolve_workspace_path(path.file_name().unwrap().to_str().unwrap())
                .expect("resolve");
            ctx.record_read(&abs);
        }

        let patch = r"*** Begin Patch
*** Add File: sub/created.txt
+first line
+second line
*** Update File: notes.txt
@@
 alpha
-beta
+BETA
 gamma
*** Update File: old_name.txt
*** Move to: renamed/new_name.txt
@@
 hello
-world
+perturn
*** Delete File: obsolete.txt
*** End Patch";

        let out = ApplyPatchTool
            .execute(json!({ "patch": patch }), &ctx)
            .await
            .expect("apply_patch succeeds");
        assert!(!out.is_error);

        assert_eq!(
            fs::read_to_string(root.join("sub/created.txt")).expect("read created"),
            "first line\nsecond line\n"
        );
        assert_eq!(
            fs::read_to_string(&update_file).expect("read updated"),
            "alpha\nBETA\ngamma\n"
        );
        assert!(!move_src.exists());
        assert_eq!(
            fs::read_to_string(root.join("renamed/new_name.txt")).expect("read moved"),
            "hello\nperturn\n"
        );
        assert!(!delete_file.exists());

        let diff = out.diff.expect("combined diff");
        assert_eq!(diff.path, "4 files");
        assert_eq!(diff.added_lines, 4);
        assert_eq!(diff.removed_lines, 3);
        assert!(diff.unified_diff.contains("+BETA"));
        assert!(diff.unified_diff.contains("+perturn"));
    }

    #[tokio::test]
    async fn atomic_rollback_leaves_disk_untouched_on_bad_or_ambiguous_hunk() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        let good_file = root.join("good.txt");
        let bad_file = root.join("bad.txt");
        fs::write(&good_file, "one\ntwo\n").expect("seed good");
        fs::write(&bad_file, "dup\nmid\ndup\n").expect("seed bad");

        let ctx = ToolContext::new(root.to_path_buf(), TurnMode::Agent);
        for name in ["good.txt", "bad.txt"] {
            let abs = ctx.resolve_workspace_path(name).expect("resolve");
            ctx.record_read(&abs);
        }

        // First file adds a new file, second updates good.txt, third has a non-matching hunk.
        let bad_hunk_patch = r"*** Begin Patch
*** Add File: should_not_exist.txt
+hello
*** Update File: good.txt
@@
 one
-two
+TWO
*** Update File: bad.txt
@@
-nonexistent
+replacement
*** End Patch";

        let err = ApplyPatchTool
            .execute(json!({ "patch": bad_hunk_patch }), &ctx)
            .await
            .expect_err("bad hunk must fail");
        assert!(matches!(err, ToolError::InvalidInput(_)));
        assert!(!root.join("should_not_exist.txt").exists());
        assert_eq!(fs::read_to_string(&good_file).expect("good"), "one\ntwo\n");
        assert_eq!(
            fs::read_to_string(&bad_file).expect("bad"),
            "dup\nmid\ndup\n"
        );

        // Ambiguous hunk matching 2 locations in bad.txt must also fail atomically.
        let ambiguous_patch = r"*** Begin Patch
*** Add File: still_not_created.txt
+nope
*** Update File: bad.txt
@@
-dup
+DUP
*** End Patch";

        let amb_err = ApplyPatchTool
            .execute(json!({ "patch": ambiguous_patch }), &ctx)
            .await
            .expect_err("ambiguous hunk must fail");
        assert!(matches!(amb_err, ToolError::InvalidInput(_)));
        assert!(!root.join("still_not_created.txt").exists());
        assert_eq!(
            fs::read_to_string(&bad_file).expect("bad"),
            "dup\nmid\ndup\n"
        );
    }

    #[tokio::test]
    async fn rejects_workspace_traversal_and_unread_files() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        fs::write(root.join("existing.txt"), "hello\n").expect("seed");
        let ctx = ToolContext::new(root.to_path_buf(), TurnMode::Agent);

        // Workspace path traversal must be rejected with PathNotAllowed.
        let traversal_patch = r"*** Begin Patch
*** Add File: ../escape.txt
+pwned
*** End Patch";
        let err = ApplyPatchTool
            .execute(json!({ "patch": traversal_patch }), &ctx)
            .await
            .expect_err("traversal must fail");
        assert!(matches!(err, ToolError::PathNotAllowed { .. }));

        // Move destination traversal must also be rejected.
        let abs = ctx.resolve_workspace_path("existing.txt").expect("resolve");
        ctx.record_read(&abs);
        let move_escape = r"*** Begin Patch
*** Update File: existing.txt
*** Move to: ../../outside.txt
@@
-hello
+world
*** End Patch";
        let move_err = ApplyPatchTool
            .execute(json!({ "patch": move_escape }), &ctx)
            .await
            .expect_err("move traversal must fail");
        assert!(matches!(move_err, ToolError::PathNotAllowed { .. }));
        assert!(root.join("existing.txt").exists());

        // Read-before-edit guard rejects unread updates without writing anything.
        let fresh_ctx = ToolContext::new(root.to_path_buf(), TurnMode::Agent);
        let unread_patch = r"*** Begin Patch
*** Add File: atomic_check.txt
+should not exist
*** Update File: existing.txt
@@
-hello
+world
*** End Patch";
        let out = ApplyPatchTool
            .execute(json!({ "patch": unread_patch }), &fresh_ctx)
            .await
            .expect("returns recoverable error");
        assert!(out.is_error);
        assert!(!root.join("atomic_check.txt").exists());
        assert_eq!(
            fs::read_to_string(root.join("existing.txt")).expect("read"),
            "hello\n"
        );
    }

    #[tokio::test]
    async fn trailing_whitespace_trimmed_fuzzy_hunk_match_succeeds_when_unique() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        let file = root.join("spaced.txt");
        // File has trailing spaces on lines; patch omits trailing spaces.
        fs::write(&file, "line one   \nline two  \nline three\t \n").expect("seed");

        let ctx = ToolContext::new(root.to_path_buf(), TurnMode::Agent);
        let abs = ctx.resolve_workspace_path("spaced.txt").expect("resolve");
        ctx.record_read(&abs);

        let patch = r"*** Begin Patch
*** Update File: spaced.txt
@@
 line one
-line two
+line two updated
 line three
*** End Patch";

        let out = ApplyPatchTool
            .execute(json!({ "patch": patch }), &ctx)
            .await
            .expect("trimmed fuzzy match succeeds");
        assert!(!out.is_error);
        assert_eq!(
            fs::read_to_string(&file).expect("read"),
            "line one\nline two updated\nline three\n"
        );
    }
}
