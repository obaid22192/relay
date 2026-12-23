//! Read-only commit-ancestry queries that `GitPlumbing` does not expose.
//!
//! Any non-zero git exit is reported as "no" / `None`, so a pruned or unknown commit never
//! wedges the gate. Only a failure to run `git` at all is an error.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rly_core::Result;

/// `true` when `ancestor` is reachable from (or equal to) `descendant`.
pub(crate) fn is_ancestor(repo_root: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let output = run(
        repo_root,
        &["merge-base", "--is-ancestor", ancestor, descendant],
    )?;
    Ok(output.status.success())
}

/// Tree SHA of `commit`.
pub(crate) fn commit_tree_sha(repo_root: &Path, commit: &str) -> Result<Option<String>> {
    let spec = format!("{commit}^{{tree}}");
    let output = run(repo_root, &["rev-parse", "--verify", "--quiet", &spec])?;
    Ok(first_line(&output))
}

/// Tree produced by merging commits `ours` and `theirs` over their real merge base, or `None`
/// when they conflict.
pub(crate) fn merge_commits(repo_root: &Path, ours: &str, theirs: &str) -> Result<Option<String>> {
    let output = run(repo_root, &["merge-tree", "--write-tree", ours, theirs])?;
    Ok(first_line(&output))
}

fn first_line(output: &Output) -> Option<String> {
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
}

fn run(repo_root: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(var);
    }
    Ok(cmd
        .args(["-c", "core.longpaths=true"])
        .args(args)
        .current_dir(without_verbatim_prefix(repo_root))
        .stdin(Stdio::null())
        .output()?)
}

/// Git rejects `\\?\` paths as a working directory on Windows.
fn without_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}
