//! Read-only Git queries that `GitPlumbing` does not expose.
//!
//! For commit ancestry, any non-zero git exit is reported as "no" / `None`, so a pruned or
//! unknown commit never wedges the gate. The queries that guard a checkout fail instead.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rly_core::{Result, RlyError};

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

/// `true` when branch names that differ only in case name the same ref file (`core.ignorecase`,
/// which Git sets on Windows and on macOS by default).
pub(crate) fn ignores_case(repo_root: &Path) -> Result<bool> {
    let output = run(
        repo_root,
        &["config", "--type=bool", "--get", "core.ignorecase"],
    )?;
    Ok(first_line(&output).as_deref() == Some("true"))
}

/// Whether two short branch names are the same branch.
pub(crate) fn same_branch(a: &str, b: &str, ignore_case: bool) -> bool {
    a == b || (ignore_case && a.to_lowercase() == b.to_lowercase())
}

/// The name under which the branch `name` already exists, or `name` itself for a new one.
pub(crate) fn existing_branch_name(
    repo_root: &Path,
    name: &str,
    ignore_case: bool,
) -> Result<String> {
    if !ignore_case {
        return Ok(name.to_string());
    }
    let output = checked(
        repo_root,
        &["for-each-ref", "--format=%(refname)", "refs/heads"],
    )?;
    let listed = String::from_utf8_lossy(&output.stdout);
    let branches = || {
        listed
            .lines()
            .filter_map(|line| line.strip_prefix("refs/heads/"))
    };
    let found = branches()
        .find(|branch| *branch == name)
        .or_else(|| branches().find(|branch| same_branch(branch, name, true)));
    Ok(found.unwrap_or(name).to_string())
}

/// The path of a worktree other than this one that has `branch` checked out, if there is one.
pub(crate) fn checked_out_elsewhere(
    repo_root: &Path,
    branch: &str,
    ignore_case: bool,
) -> Result<Option<String>> {
    let top = run(repo_root, &["rev-parse", "--show-toplevel"])?;
    if !top.status.success() {
        // Not a working tree at all (a test double), so there is nothing to protect.
        return Ok(None);
    }
    let here = real_path(String::from_utf8_lossy(&top.stdout).trim_end_matches(['\r', '\n']));
    let output = checked(repo_root, &["worktree", "list", "--porcelain", "-z"])?;
    // One NUL-terminated field per line, and an empty field between worktrees.
    let listed = String::from_utf8_lossy(&output.stdout);
    for worktree in listed.split("\0\0") {
        let field = |name: &str| worktree.split('\0').find_map(|f| f.strip_prefix(name));
        let (Some(path), Some(checked_out)) = (field("worktree "), field("branch refs/heads/"))
        else {
            continue;
        };
        // A deleted worktree holds no checkout that a promote could leave behind.
        let gone = worktree.split('\0').any(|f| f.starts_with("prunable"));
        if !gone && same_branch(checked_out, branch, ignore_case) && real_path(path) != here {
            return Ok(Some(path.to_string()));
        }
    }
    Ok(None)
}

fn real_path(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path))
}

/// Like [`run`], for a query whose failure must not read as an empty answer.
fn checked(repo_root: &Path, args: &[&str]) -> Result<Output> {
    let output = run(repo_root, args)?;
    if output.status.success() {
        return Ok(output);
    }
    Err(RlyError::Runtime(format!(
        "`git {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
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
