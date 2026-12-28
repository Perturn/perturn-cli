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

/// Returns the unified `git diff HEAD` inside the isolated worktree.
pub fn diff_worktree(handle: &WorktreeHandle) -> Result<String, String> {
    run_git(&handle.path, &["diff", "HEAD"])
}

/// Merges changes from `handle` back into `handle.repo_root` safely without destroying user state.
///
/// - If `handle.branch` has new commits beyond `HEAD`, tries fast-forward merge first and then a
///   clean merge (automatically running `git merge --abort` on conflicts).
/// - If `handle.path` has uncommitted changes (`git diff HEAD`), validates them with
///   `git apply --check` before applying so conflicting patches leave `repo_root` untouched.
pub fn merge_worktree_into_main(handle: &WorktreeHandle) -> Result<String, String> {
    let commit_count = run_git(
        &handle.repo_root,
        &["rev-list", "--count", &format!("HEAD..{}", handle.branch)],
    )?
    .trim()
    .parse::<usize>()
    .unwrap_or(0);

    let patch = diff_worktree(handle)?;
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
}
