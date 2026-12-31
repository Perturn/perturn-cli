//! Git worktree isolation for safe parallel subagent edits, diff inspection, clean merge-back,
//! and guaranteed cleanup without disturbing the user's primary checkout.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Handle to an isolated temporary git worktree checked out on a dedicated `perturn/wt-*` branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeHandle {
    pub path: PathBuf,
    pub branch: String,
    pub repo_root: PathBuf,
}

/// Creates an isolated git worktree at a temporary directory on branch
/// `perturn/wt-<label>-<short>` branched from `HEAD`.
pub fn create_isolated_worktree(repo_root: &Path, label: &str) -> Result<WorktreeHandle, String> {
    let top_level = run_git(repo_root, &["rev-parse", "--show-toplevel"])?;
    let resolved_root = strip_verbatim_prefix(Path::new(top_level.trim()));

    let slug = sanitize_label(label);
    let short = &Uuid::new_v4().simple().to_string()[..8];
    let branch = format!("perturn/wt-{slug}-{short}");

    let parent_dir = strip_verbatim_prefix(&std::env::temp_dir()).join("perturn-worktrees");
    fs::create_dir_all(&parent_dir)
        .map_err(|e| format!("create worktree root {}: {e}", parent_dir.display()))?;
    let wt_path = parent_dir.join(format!("wt-{slug}-{short}"));

    let wt_str = wt_path.to_string_lossy().into_owned();
    run_git(
        &resolved_root,
        &["worktree", "add", "-b", &branch, &wt_str, "HEAD"],
    )?;

    Ok(WorktreeHandle {
        path: wt_path,
        branch,
        repo_root: resolved_root,
    })
}

/// Returns the unified `git diff HEAD` inside the isolated worktree (tracked files only).
pub fn diff_worktree(handle: &WorktreeHandle) -> Result<String, String> {
    run_git(&handle.path, &["diff", "HEAD"])
}

/// Lists changed and untracked relative file paths inside `handle.path` using `git status --porcelain`.
pub fn worktree_changed_files(handle: &WorktreeHandle) -> Result<Vec<String>, String> {
    let output = run_git(
        &handle.path,
        &["status", "--porcelain", "--untracked-files=all"],
    )?;
    let mut files = Vec::new();
    for line in output.lines() {
        let trimmed_end = line.trim_end_matches('\r');
        // Porcelain v1 lines begin with two status characters and a space (`XY path`).
        // Use `char_indices` instead of byte slicing so short or multibyte lines cannot panic.
        let Some((byte_idx, _)) = trimmed_end.char_indices().nth(3) else {
            continue;
        };
        let path_part = trimmed_end[byte_idx..].trim();
        if path_part.is_empty() {
            continue;
        }
        let resolved = path_part
            .rsplit_once(" -> ")
            .map_or(path_part, |(_, dest)| dest)
            .trim()
            .trim_matches('"');
        if !resolved.is_empty() {
            files.push(resolved.to_string());
        }
    }
    Ok(files)
}

/// Returns `git diff --stat HEAD` inside the isolated worktree, including newly created untracked
/// files (via best-effort `git add -N .`).
pub fn worktree_diff_stat(handle: &WorktreeHandle) -> Result<String, String> {
    let _ = run_git(&handle.path, &["add", "-N", "."]);
    run_git(&handle.path, &["diff", "--stat", "HEAD"])
}

/// Returns the full unified `git diff HEAD` inside the isolated worktree, including newly created
/// untracked files (via best-effort `git add -N .`).
pub fn diff_worktree_full(handle: &WorktreeHandle) -> Result<String, String> {
    let _ = run_git(&handle.path, &["add", "-N", "."]);
    run_git(&handle.path, &["diff", "HEAD"])
}

/// Merges changes from `handle` back into `handle.repo_root` safely without destroying user state.
///
/// - If `handle.branch` has new commits beyond `HEAD`, tries fast-forward merge first and then a
///   clean merge (automatically running `git merge --abort` on conflicts).
/// - If `handle.path` has uncommitted changes or newly created files (`diff_worktree_full`),
///   validates them with `git apply --check` before applying so conflicting patches leave
///   `repo_root` untouched.
pub fn merge_worktree_into_main(handle: &WorktreeHandle) -> Result<String, String> {
    let commit_count = run_git(
        &handle.repo_root,
        &["rev-list", "--count", &format!("HEAD..{}", handle.branch)],
    )?
    .trim()
    .parse::<usize>()
    .unwrap_or(0);

    let patch = diff_worktree_full(handle)?;
    if commit_count == 0 && patch.trim().is_empty() {
        return Ok("No changes in worktree to merge.".to_string());
    }

    let mut summary_parts = Vec::new();

    if commit_count > 0 {
        let main_status = run_git(&handle.repo_root, &["status", "--porcelain"])?;
        if !main_status.trim().is_empty() {
            return Err(
                "primary checkout has uncommitted changes; commit or stash them before merging worktree"
                    .to_string(),
            );
        }

        if run_git(&handle.repo_root, &["merge", "--ff-only", &handle.branch]).is_ok() {
            summary_parts.push(format!(
                "Fast-forwarded {commit_count} commit(s) from '{}'.",
                handle.branch
            ));
        } else {
            match run_git(&handle.repo_root, &["merge", "--no-edit", &handle.branch]) {
                Ok(_) => summary_parts.push(format!(
                    "Merged {commit_count} commit(s) from '{}'.",
                    handle.branch
                )),
                Err(merge_err) => {
                    let _ = run_git(&handle.repo_root, &["merge", "--abort"]);
                    return Err(format!(
                        "merge conflict while merging '{}' (aborted cleanly, primary checkout untouched): {merge_err}",
                        handle.branch
                    ));
                }
            }
        }
    }

    if !patch.trim().is_empty() {
        run_git_with_stdin(&handle.repo_root, &["apply", "--check"], patch.as_bytes()).map_err(
            |e| format!("worktree patch does not apply cleanly (primary checkout untouched): {e}"),
        )?;
        run_git_with_stdin(&handle.repo_root, &["apply"], patch.as_bytes())?;
        summary_parts.push("Applied uncommitted worktree diff cleanly.".to_string());
    }

    Ok(summary_parts.join(" "))
}

/// Removes the isolated worktree (`git worktree remove --force`) and deletes its temporary branch.
pub fn remove_worktree(handle: &WorktreeHandle) -> Result<(), String> {
    let wt_str = handle.path.to_string_lossy().into_owned();
    let remove_res = run_git(
        &handle.repo_root,
        &["worktree", "remove", "--force", &wt_str],
    );
    if remove_res.is_err() {
        if handle.path.exists() {
            let _ = fs::remove_dir_all(&handle.path);
        }
        let _ = run_git(&handle.repo_root, &["worktree", "prune"]);
    }
    let _ = run_git(&handle.repo_root, &["branch", "-D", &handle.branch]);
    if handle.path.exists() {
        return Err(format!(
            "worktree directory still exists after removal: {}",
            handle.path.display()
        ));
    }
    Ok(())
}

/// Summary entry for one active git worktree returned by [`list_worktrees`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub is_main: bool,
    pub is_perturn: bool,
    pub dirty_files: usize,
}

/// Lists all active git worktrees for the repository containing `repo_root`, marking the primary
/// checkout (`is_main`), Perturn-managed `perturn/wt-*` branches (`is_perturn`), and dirty file counts.
pub fn list_worktrees(repo_root: &Path) -> Result<Vec<WorktreeEntry>, String> {
    let top_level = run_git(repo_root, &["rev-parse", "--show-toplevel"])?;
    let resolved_root = strip_verbatim_prefix(Path::new(top_level.trim()));
    let porcelain = run_git(&resolved_root, &["worktree", "list", "--porcelain"])?;

    let mut entries = Vec::new();
    let mut cur_path: Option<PathBuf> = None;
    let mut cur_head = String::new();
    let mut cur_branch: Option<String> = None;

    let flush_entry = |entries: &mut Vec<WorktreeEntry>,
                       path: Option<PathBuf>,
                       head: &mut String,
                       branch: &mut Option<String>| {
        if let Some(p) = path {
            let clean_path = strip_verbatim_prefix(&p);
            let is_main = entries.is_empty();
            let b = branch.take();
            let is_perturn = b
                .as_deref()
                .is_some_and(|name| name.starts_with("perturn/wt-"));
            let dirty_files = if clean_path.is_dir() {
                run_git(&clean_path, &["status", "--porcelain"])
                    .map_or(0, |s| s.lines().filter(|l| !l.trim().is_empty()).count())
            } else {
                0
            };
            entries.push(WorktreeEntry {
                path: clean_path,
                head: std::mem::take(head),
                branch: b,
                is_main,
                is_perturn,
                dirty_files,
            });
        } else {
            head.clear();
            *branch = None;
        }
    };

    for raw_line in porcelain.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            flush_entry(
                &mut entries,
                cur_path.take(),
                &mut cur_head,
                &mut cur_branch,
            );
        } else if let Some(path_str) = line.strip_prefix("worktree ") {
            cur_path = Some(PathBuf::from(path_str.trim()));
        } else if let Some(head_str) = line.strip_prefix("HEAD ") {
            cur_head = head_str.trim().chars().take(12).collect();
        } else if let Some(ref_str) = line.strip_prefix("branch ") {
            let trimmed = ref_str.trim();
            cur_branch = Some(
                trimmed
                    .strip_prefix("refs/heads/")
                    .unwrap_or(trimmed)
                    .to_string(),
            );
        }
    }
    flush_entry(
        &mut entries,
        cur_path.take(),
        &mut cur_head,
        &mut cur_branch,
    );
    Ok(entries)
}

/// Resolves a Perturn-managed git worktree (`perturn/wt-*`) by exact branch name, `perturn/wt-`
/// suffix, or directory path. Refuses to target the primary checkout or any non-Perturn worktree
/// so destructive actions can never touch user-managed branches or checkouts.
pub fn resolve_worktree_target(repo_root: &Path, target: &str) -> Result<WorktreeHandle, String> {
    let needle = target.trim();
    if needle.is_empty() {
        return Err("worktree target must not be empty".to_string());
    }
    let entries = list_worktrees(repo_root)?;
    let main_root = entries
        .first()
        .map(|e| e.path.clone())
        .ok_or_else(|| "no git worktrees found".to_string())?;
    let needle_lower = needle.to_ascii_lowercase();

    for entry in &entries {
        let branch_matches = entry.branch.as_deref().is_some_and(|b| {
            b == needle
                || b.eq_ignore_ascii_case(needle)
                || b.strip_prefix("perturn/wt-")
                    .is_some_and(|s| s.eq_ignore_ascii_case(needle))
        });
        let path_matches = entry
            .path
            .to_string_lossy()
            .eq_ignore_ascii_case(&needle_lower)
            || entry
                .path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(&needle_lower));
        if branch_matches || path_matches {
            if entry.is_main {
                return Err(format!(
                    "refusing to target primary checkout '{}' as a temporary worktree",
                    entry.path.display()
                ));
            }
            if !entry.is_perturn {
                return Err(format!(
                    "refusing to target non-Perturn worktree '{}' (only perturn/wt-* worktrees may be managed)",
                    entry.path.display()
                ));
            }
            let branch = entry.branch.clone().ok_or_else(|| {
                format!(
                    "worktree '{}' is detached (no branch)",
                    entry.path.display()
                )
            })?;
            return Ok(WorktreeHandle {
                path: entry.path.clone(),
                branch,
                repo_root: main_root,
            });
        }
    }
    Err(format!(
        "no worktree matching '{needle}' (run `perturn worktree list` to inspect active worktrees)"
    ))
}

/// Removes finished `perturn/wt-*` worktrees (clean ones only unless `include_dirty` is true)
/// and runs `git worktree prune`. Returns the list of removed branch names.
pub fn prune_perturn_worktrees(
    repo_root: &Path,
    include_dirty: bool,
) -> Result<Vec<String>, String> {
    let entries = list_worktrees(repo_root)?;
    let Some(main_entry) = entries.first() else {
        return Ok(Vec::new());
    };
    let main_root = main_entry.path.clone();
    let mut removed = Vec::new();

    for entry in entries.iter().skip(1) {
        if !entry.is_perturn {
            continue;
        }
        if entry.dirty_files > 0 && !include_dirty {
            continue;
        }
        let Some(branch) = entry.branch.clone() else {
            continue;
        };
        let handle = WorktreeHandle {
            path: entry.path.clone(),
            branch: branch.clone(),
            repo_root: main_root.clone(),
        };
        if remove_worktree(&handle).is_ok() {
            removed.push(branch);
        }
    }
    let _ = run_git(&main_root, &["worktree", "prune"]);
    Ok(removed)
}

fn sanitize_label(label: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in label.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "task".to_string()
    } else if trimmed.len() > 32 {
        trimmed[..32].trim_end_matches('-').to_string()
    } else {
        trimmed.to_string()
    }
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str()
            && let Some(stripped) = s.strip_prefix(r"\\?\")
        {
            return PathBuf::from(stripped);
        }
    }
    path.to_path_buf()
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("spawn git {}: {e}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        Err(format!("git {} failed: {detail}", args.join(" ")))
    }
}

fn run_git_with_stdin(cwd: &Path, args: &[&str], stdin_bytes: &[u8]) -> Result<String, String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn git {}: {e}", args.join(" ")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(stdin_bytes)
            .map_err(|e| format!("write git stdin: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("wait git {}: {e}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(format!("git {} failed: {stderr}", args.join(" ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn isolated_worktree_edit_diff_merge_and_remove() {
        let repo = tempdir().expect("temp repo");
        run_git(repo.path(), &["init"]).expect("git init");
        run_git(repo.path(), &["config", "user.email", "test@perturn.ai"]).expect("email");
        run_git(repo.path(), &["config", "user.name", "Perturn Test"]).expect("name");

        let main_file = repo.path().join("hello.txt");
        fs::write(&main_file, "line one\n").expect("seed file");
        run_git(repo.path(), &["add", "hello.txt"]).expect("git add");
        run_git(repo.path(), &["commit", "-m", "initial"]).expect("git commit");

        let handle = create_isolated_worktree(repo.path(), "Refactor Core").expect("create wt");
        assert!(handle.path.is_dir());
        assert!(handle.branch.starts_with("perturn/wt-refactor-core-"));

        // Mutate file inside isolated worktree.
        fs::write(handle.path.join("hello.txt"), "line one\nline two\n").expect("edit wt file");

        // Parent checkout must remain completely untouched.
        assert_eq!(
            fs::read_to_string(&main_file).expect("read main"),
            "line one\n"
        );

        // Diff inside worktree shows the added line.
        let diff = diff_worktree(&handle).expect("diff");
        assert!(diff.contains("+line two"));

        // Merge diff back into main cleanly.
        let merged = merge_worktree_into_main(&handle).expect("merge");
        assert!(merged.contains("Applied uncommitted worktree diff cleanly"));
        assert_eq!(
            fs::read_to_string(&main_file)
                .expect("read merged")
                .replace("\r\n", "\n"),
            "line one\nline two\n"
        );

        // Clean removal deletes worktree directory and branch.
        remove_worktree(&handle).expect("remove wt");
        assert!(!handle.path.exists());
    }

    #[test]
    fn lists_resolves_and_prunes_perturn_worktrees_safely() {
        let repo = tempdir().expect("temp repo");
        run_git(repo.path(), &["init"]).expect("git init");
        run_git(repo.path(), &["config", "user.email", "test@perturn.ai"]).expect("email");
        run_git(repo.path(), &["config", "user.name", "Perturn Test"]).expect("name");
        fs::write(repo.path().join("seed.txt"), "seed\n").expect("seed");
        run_git(repo.path(), &["add", "seed.txt"]).expect("add");
        run_git(repo.path(), &["commit", "-m", "init"]).expect("commit");

        let clean_wt = create_isolated_worktree(repo.path(), "clean-job").expect("clean wt");
        let dirty_wt = create_isolated_worktree(repo.path(), "dirty-job").expect("dirty wt");
        fs::write(dirty_wt.path.join("seed.txt"), "modified\n").expect("modify dirty wt");

        let listed = list_worktrees(repo.path()).expect("list");
        assert_eq!(listed.len(), 3);
        assert!(listed[0].is_main);
        assert!(
            listed
                .iter()
                .any(|e| e.branch.as_deref() == Some(clean_wt.branch.as_str())
                    && e.is_perturn
                    && e.dirty_files == 0)
        );
        assert!(
            listed
                .iter()
                .any(|e| e.branch.as_deref() == Some(dirty_wt.branch.as_str())
                    && e.is_perturn
                    && e.dirty_files == 1)
        );

        // Resolving by full branch name works; resolving primary checkout is refused.
        let resolved = resolve_worktree_target(repo.path(), &dirty_wt.branch).expect("resolve");
        assert_eq!(resolved.branch, dirty_wt.branch);
        let main_branch = listed[0]
            .branch
            .clone()
            .unwrap_or_else(|| "master".to_string());
        assert!(resolve_worktree_target(repo.path(), &main_branch).is_err());

        // Prune without include_dirty removes ONLY the clean worktree and keeps the dirty one.
        let pruned = prune_perturn_worktrees(repo.path(), false).expect("prune clean");
        assert_eq!(pruned, vec![clean_wt.branch.clone()]);
        assert!(!clean_wt.path.exists());
        assert!(dirty_wt.path.exists());

        // Prune with include_dirty removes the remaining dirty worktree cleanly.
        let pruned_all = prune_perturn_worktrees(repo.path(), true).expect("prune all");
        assert_eq!(pruned_all, vec![dirty_wt.branch.clone()]);
        assert!(!dirty_wt.path.exists());
    }

    #[test]
    fn untracked_file_detected_diffed_and_merged() {
        let repo = tempdir().expect("temp repo");
        run_git(repo.path(), &["init"]).expect("git init");
        run_git(repo.path(), &["config", "user.email", "test@perturn.ai"]).expect("email");
        run_git(repo.path(), &["config", "user.name", "Perturn Test"]).expect("name");

        let seed = repo.path().join("README.md");
        fs::write(&seed, "# Repo\n").expect("seed readme");
        run_git(repo.path(), &["add", "README.md"]).expect("git add");
        run_git(repo.path(), &["commit", "-m", "initial"]).expect("git commit");

        let handle = create_isolated_worktree(repo.path(), "Add New File").expect("create wt");

        let nested_dir = handle.path.join("notes");
        fs::create_dir_all(&nested_dir).expect("mkdir notes");
        fs::write(nested_dir.join("created.txt"), "brand new content\n").expect("write new file");

        let changed = worktree_changed_files(&handle).expect("changed files");
        assert!(
            changed.iter().any(|p| p == "notes/created.txt"),
            "expected notes/created.txt in {changed:?}"
        );

        let stat = worktree_diff_stat(&handle).expect("diff stat");
        assert!(
            stat.contains("notes/created.txt"),
            "expected notes/created.txt in diff stat: {stat}"
        );

        let full_diff = diff_worktree_full(&handle).expect("full diff");
        assert!(
            full_diff.contains("new file mode"),
            "expected new file header in diff: {full_diff}"
        );
        assert!(
            full_diff.contains("+brand new content"),
            "expected added line in diff: {full_diff}"
        );

        let target_in_main = repo.path().join("notes").join("created.txt");
        assert!(
            !target_in_main.exists(),
            "new file must not appear in main before merge"
        );

        let merged = merge_worktree_into_main(&handle).expect("merge new file");
        assert!(merged.contains("Applied uncommitted worktree diff cleanly"));
        assert_eq!(
            fs::read_to_string(&target_in_main)
                .expect("read merged new file")
                .replace("\r\n", "\n"),
            "brand new content\n"
        );

        remove_worktree(&handle).expect("remove wt");
        assert!(!handle.path.exists());
    }

    #[test]
    fn resolve_worktree_target_rejects_non_perturn_worktrees() {
        let repo = tempdir().expect("temp repo");
        run_git(repo.path(), &["init"]).expect("git init");
        run_git(repo.path(), &["config", "user.email", "test@perturn.ai"]).expect("email");
        run_git(repo.path(), &["config", "user.name", "Perturn Test"]).expect("name");
        fs::write(repo.path().join("seed.txt"), "seed\n").expect("seed");
        run_git(repo.path(), &["add", "seed.txt"]).expect("add");
        run_git(repo.path(), &["commit", "-m", "init"]).expect("commit");

        let user_wt_parent = tempdir().expect("user wt parent");
        let user_wt_path = user_wt_parent.path().join("user-feature-wt");
        let user_wt_str = user_wt_path.to_string_lossy().into_owned();
        run_git(
            repo.path(),
            &[
                "worktree",
                "add",
                "-b",
                "feature/user-work",
                &user_wt_str,
                "HEAD",
            ],
        )
        .expect("create non-perturn worktree");

        let err_by_branch = resolve_worktree_target(repo.path(), "feature/user-work")
            .expect_err("non-perturn branch must be rejected");
        assert!(
            err_by_branch.contains("non-Perturn"),
            "unexpected error: {err_by_branch}"
        );

        let err_by_dir = resolve_worktree_target(repo.path(), "user-feature-wt")
            .expect_err("non-perturn directory name must be rejected");
        assert!(
            err_by_dir.contains("non-Perturn"),
            "unexpected error: {err_by_dir}"
        );

        // Clean up user worktree
        let _ = run_git(
            repo.path(),
            &["worktree", "remove", "--force", &user_wt_str],
        );
    }
}
