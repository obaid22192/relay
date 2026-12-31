pub mod fallback;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use rayon::prelude::*;
use walkdir::WalkDir;

use crate::error::{Result, RlyError};
use crate::traits::{GitPlumbing, WorkspaceDriver};
use crate::types::{RelayConfig, WorkspaceEnv, WorkspaceRecord};

#[cfg(windows)]
const WINDOWS_EXTENDED_PATH_THRESHOLD: usize = 240;

/// Select the best available cross-platform `WorkspaceDriver` for `repo_root`.
pub fn default_workspace_driver(repo_root: &Path) -> Box<dyn WorkspaceDriver> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsWorkspaceDriver::detect(repo_root))
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacOsWorkspaceDriver::detect(repo_root))
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxWorkspaceDriver::detect(repo_root))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = repo_root;
        Box::new(fallback::FallbackWorkspaceDriver::new())
    }
}

/// Normalize a Windows path string into a Win32 verbatim extended-length path (`\\?\...`)
/// with forward slashes converted to backslashes and `.`/`..` components resolved lexically.
///
/// Pure string transform so it can be unit-tested across all platforms.
pub fn normalize_windows_extended_path(raw: &str) -> String {
    let replaced = raw.replace('/', "\\");
    if replaced.starts_with(r"\\?\") || replaced.starts_with(r"\\.\") {
        return replaced;
    }

    if let Some(unc_rest) = replaced.strip_prefix(r"\\") {
        let mut parts = unc_rest.split('\\').filter(|s| !s.is_empty());
        let Some(server) = parts.next() else {
            return replaced;
        };
        let Some(share) = parts.next() else {
            return replaced;
        };
        let normalized_tail = normalize_segments(parts);
        return if normalized_tail.is_empty() {
            format!(r"\\?\UNC\{server}\{share}")
        } else {
            format!(r"\\?\UNC\{server}\{share}\{}", normalized_tail.join("\\"))
        };
    }

    let bytes = replaced.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = &replaced[..2];
        let tail = replaced[2..].trim_start_matches('\\');
        let normalized_tail = normalize_segments(tail.split('\\').filter(|s| !s.is_empty()));
        return if normalized_tail.is_empty() {
            format!(r"\\?\{drive}\")
        } else {
            format!(r"\\?\{drive}\{}", normalized_tail.join("\\"))
        };
    }

    let normalized = normalize_segments(replaced.split('\\').filter(|s| !s.is_empty()));
    normalized.join("\\")
}

/// Strip Win32 verbatim prefix (`\\?\` or `\\?\UNC\`) for tools that reject verbatim paths.
pub fn strip_windows_extended_prefix(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

fn normalize_segments<'a>(segments: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut stack: Vec<&'a str> = Vec::new();
    for seg in segments {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    stack
}

/// Convert a path to an extended-length path on Windows when approaching/exceeding MAX_PATH.
pub fn to_fs_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if raw.starts_with(r"\\?\") || raw.starts_with(r"\\.\") {
            return PathBuf::from(raw.replace('/', "\\"));
        }
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else if let Ok(cwd) = std::env::current_dir() {
            cwd.join(path)
        } else {
            path.to_path_buf()
        };
        let abs_str = abs.to_string_lossy();
        if abs_str.len() >= WINDOWS_EXTENDED_PATH_THRESHOLD {
            PathBuf::from(normalize_windows_extended_path(&abs_str))
        } else {
            path.to_path_buf()
        }
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// Validate a configured relative subpath (for `copy_ignored` or `link_dependencies`).
pub(crate) fn validate_relative_subpath(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RlyError::InvalidArgument(
            "configured relative path cannot be empty".to_string(),
        ));
    }
    let normalized = trimmed.replace('\\', "/");
    let candidate = Path::new(&normalized);
    if candidate.is_absolute()
        || normalized.starts_with('/')
        || (normalized.len() >= 2
            && normalized.as_bytes()[0].is_ascii_alphabetic()
            && normalized.as_bytes()[1] == b':')
    {
        return Err(RlyError::InvalidArgument(format!(
            "configured path `{raw}` must be relative to repository root"
        )));
    }
    for comp in candidate.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::Prefix(_) | Component::RootDir
        ) {
            return Err(RlyError::InvalidArgument(format!(
                "configured path `{raw}` must not traverse outside repository root"
            )));
        }
    }
    Ok(PathBuf::from(normalized))
}

/// Build deterministic workspace isolation env vars (`RLY_WORKSPACE_ID`, `RLY_PORT_OFFSET`,
/// and configured `shared_cache_env`).
pub(crate) fn build_env_shared(workspace: &WorkspaceRecord, config: &RelayConfig) -> WorkspaceEnv {
    let mut vars = config.workspace.shared_cache_env.clone();
    vars.insert("RLY_WORKSPACE_ID".to_string(), workspace.id.clone());
    vars.insert("RLY_WORKSPACE_NAME".to_string(), workspace.name.clone());
    vars.insert(
        "RLY_WORKSPACE_PATH".to_string(),
        workspace.path.to_string_lossy().into_owned(),
    );
    vars.insert("RLY_AGENT_ID".to_string(), workspace.agent_id.clone());
    vars.insert(
        "RLY_PORT_OFFSET".to_string(),
        workspace.port_offset.to_string(),
    );

    WorkspaceEnv {
        workspace_id: workspace.id.clone(),
        port_offset: workspace.port_offset,
        vars,
    }
}

/// Copy configured gitignored files/directories/globs from `repo_root` into `workspace_path`.
pub(crate) fn copy_ignored_files_shared(
    repo_root: &Path,
    workspace_path: &Path,
    patterns: &[String],
) -> Result<Vec<PathBuf>> {
    if patterns.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(to_fs_path(workspace_path))?;
    // Ensure `.relay/` runtime dirs inside `repo_root` never pollute canonical `git status`.
    let _ = crate::config::ensure_repo_git_excludes(repo_root);

    let mut copied = BTreeSet::new();

    for pattern in patterns {
        let rel_pat = validate_relative_subpath(pattern)?;
        let pat_str = rel_pat.to_string_lossy().replace('\\', "/");

        if has_glob_meta(&pat_str) {
            for entry in WalkDir::new(to_fs_path(repo_root))
                .into_iter()
                .filter_entry(|e| {
                    if e.depth() == 0 {
                        return true;
                    }
                    let name = e.file_name().to_string_lossy();
                    if name == ".git" || name == ".relay" {
                        return false;
                    }
                    if (name == "target" || name == "node_modules")
                        && !pat_str.starts_with(&format!("{name}/"))
                        && pat_str != name
                    {
                        return false;
                    }
                    true
                })
            {
                let entry = entry.map_err(|e| RlyError::Driver(format!("walkdir error: {e}")))?;
                if !entry.file_type().is_file() {
                    continue;
                }
                let fs_repo = to_fs_path(repo_root);
                let Ok(rel) = entry.path().strip_prefix(&fs_repo) else {
                    continue;
                };
                let rel_slash = rel.to_string_lossy().replace('\\', "/");
                if glob_matches(&pat_str, &rel_slash) {
                    let dst = workspace_path.join(rel);
                    copy_single_file_safe(entry.path(), &dst)?;
                    copied.insert(dst);
                }
            }
        } else {
            let src = repo_root.join(&rel_pat);
            let fs_src = to_fs_path(&src);
            if !fs_src.exists() {
                continue;
            }
            if fs_src.is_file() {
                let dst = workspace_path.join(&rel_pat);
                copy_single_file_safe(&src, &dst)?;
                copied.insert(dst);
            } else if fs_src.is_dir() {
                for entry in WalkDir::new(&fs_src) {
                    let entry =
                        entry.map_err(|e| RlyError::Driver(format!("walkdir error: {e}")))?;
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    let Ok(sub_rel) = entry.path().strip_prefix(&fs_src) else {
                        continue;
                    };
                    let dst = workspace_path.join(&rel_pat).join(sub_rel);
                    copy_single_file_safe(entry.path(), &dst)?;
                    copied.insert(dst);
                }
            }
        }
    }

    Ok(copied.into_iter().collect())
}

/// Make the `link_dependencies` links of the workspace at `workspace_path` that are missing.
/// A rewind removes a link that `.gitignore` does not name, as it removes any file that is not
/// in the tree (`KNOWN-LIMITS.md` 6.14 d).
pub fn relink_dependencies(
    repo_root: &Path,
    workspace_path: &Path,
    config: &RelayConfig,
) -> Result<()> {
    let driver = default_workspace_driver(repo_root);
    let deps = &config.workspace.link_dependencies;
    link_configured_dependencies(driver.as_ref(), repo_root, workspace_path, deps)
}

/// Create configured dependency links (`node_modules`, `.venv`, etc.) when present in `repo_root`.
pub(crate) fn link_configured_dependencies(
    driver: &dyn WorkspaceDriver,
    repo_root: &Path,
    workspace_path: &Path,
    deps: &[String],
) -> Result<()> {
    for dep in deps {
        let rel = validate_relative_subpath(dep)?;
        let src = repo_root.join(&rel);
        let fs_src = to_fs_path(&src);
        if !fs_src.is_dir() {
            continue;
        }
        let dst = workspace_path.join(&rel);
        let fs_dst = to_fs_path(&dst);
        if fs_dst.exists() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(to_fs_path(parent))?;
        }
        driver.link_dependency(&src, &dst)?;
    }
    Ok(())
}

/// Materialize tracked files for `tree_sha` into `workspace_path`.
///
/// Uses the driver's fast CoW / parallel-copy path when `tree_sha` matches a clean canonical
/// `HEAD^{tree}`, and falls back cleanly to `git.materialize_tree` for historical/forked trees
/// or dirty canonical working trees.
pub(crate) fn materialize_tracked_files_with<F>(
    repo_root: &Path,
    workspace_path: &Path,
    tree_sha: &str,
    git: &dyn GitPlumbing,
    copy_file: F,
) -> Result<()>
where
    F: Fn(&Path, &Path) -> Result<()> + Sync,
{
    fs::create_dir_all(to_fs_path(workspace_path))?;
    // Ensure `.relay/` runtime dirs inside `repo_root` never pollute canonical `git status`.
    let _ = crate::config::ensure_repo_git_excludes(repo_root);
    let index_id = workspace_path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("workspace");

    let can_clone_from_repo = git.head_tree_sha().ok().as_deref() == Some(tree_sha)
        && git.is_working_tree_clean().unwrap_or(false);

    if can_clone_from_repo {
        let tracked_files = git.list_tracked_files(tree_sha)?;
        let all_regular = tracked_files.iter().all(|rel| {
            let fs_src = to_fs_path(&repo_root.join(rel));
            fs::symlink_metadata(&fs_src)
                .map(|m| m.file_type().is_file())
                .unwrap_or(false)
        });

        if all_regular {
            // Pre-create all parent directories deterministically before parallel file cloning.
            let mut parent_dirs = BTreeSet::new();
            for rel in &tracked_files {
                let dst = workspace_path.join(rel);
                if let Some(parent) = dst.parent() {
                    parent_dirs.insert(parent.to_path_buf());
                }
            }
            for dir in parent_dirs {
                fs::create_dir_all(to_fs_path(&dir))?;
            }

            tracked_files.par_iter().try_for_each(|rel| -> Result<()> {
                let src = repo_root.join(rel);
                let dst = workspace_path.join(rel);
                copy_file(&src, &dst)
            })?;
            return git.load_index(index_id, workspace_path, tree_sha);
        }
    }

    git.materialize_tree(index_id, workspace_path, tree_sha)
}

/// Parallel recursive directory copy helper backed by `walkdir` + `rayon`.
#[allow(dead_code)]
pub(crate) fn copy_dir_parallel<F>(src_dir: &Path, dst_dir: &Path, copy_file: F) -> Result<usize>
where
    F: Fn(&Path, &Path) -> Result<()> + Sync,
{
    let fs_src_root = to_fs_path(src_dir);
    let fs_dst_root = to_fs_path(dst_dir);
    fs::create_dir_all(&fs_dst_root)?;

    let mut dirs = BTreeSet::new();
    let mut files: Vec<(PathBuf, PathBuf)> = Vec::new();

    for entry in WalkDir::new(&fs_src_root) {
        let entry = entry.map_err(|e| RlyError::Driver(format!("walkdir error: {e}")))?;
        let Ok(rel) = entry.path().strip_prefix(&fs_src_root) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let dst = dst_dir.join(rel);
        if entry.file_type().is_dir() {
            dirs.insert(dst);
        } else if entry.file_type().is_file() {
            if let Some(parent) = dst.parent() {
                dirs.insert(parent.to_path_buf());
            }
            files.push((entry.path().to_path_buf(), dst));
        }
    }

    for dir in dirs {
        fs::create_dir_all(to_fs_path(&dir))?;
    }

    let count = files.len();
    files
        .par_iter()
        .try_for_each(|(src, dst)| copy_file(src, dst))?;
    Ok(count)
}

pub(crate) fn copy_single_file_safe(src: &Path, dst: &Path) -> Result<()> {
    let fs_src = to_fs_path(src);
    let fs_dst = to_fs_path(dst);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(to_fs_path(parent))?;
    }
    fs::copy(&fs_src, &fs_dst)?;
    Ok(())
}

fn has_glob_meta(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?')
}

/// Glob matcher supporting `*` (single segment), `**` (any depth), and `?` (single char).
pub(crate) fn glob_matches(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    glob_match_slice(&pat, &txt)
}

fn glob_match_slice(pat: &[char], txt: &[char]) -> bool {
    if pat.is_empty() {
        return txt.is_empty();
    }
    if pat.len() >= 2 && pat[0] == '*' && pat[1] == '*' {
        // Consume optional trailing `/` after `**` so `**/foo` matches both `foo` and `a/b/foo`.
        let next_pat = if pat.len() >= 3 && pat[2] == '/' {
            &pat[3..]
        } else {
            &pat[2..]
        };
        if glob_match_slice(next_pat, txt) {
            return true;
        }
        if !txt.is_empty() {
            return glob_match_slice(pat, &txt[1..]);
        }
        return false;
    }
    match pat[0] {
        '*' => {
            if glob_match_slice(&pat[1..], txt) {
                return true;
            }
            if !txt.is_empty() && txt[0] != '/' {
                return glob_match_slice(pat, &txt[1..]);
            }
            false
        }
        '?' => !txt.is_empty() && txt[0] != '/' && glob_match_slice(&pat[1..], &txt[1..]),
        c => !txt.is_empty() && txt[0] == c && glob_match_slice(&pat[1..], &txt[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::GitCliPlumbing;
    use crate::types::{AgentRole, ComputeProfile, WorkspaceDriverKind, WorkspaceStatus};
    use std::collections::BTreeMap;
    use std::process::Command;
    use tempfile::tempdir;

    #[test]
    fn windows_extended_path_normalization_and_stripping() {
        assert_eq!(
            normalize_windows_extended_path(r"C:\Users\dev\..\relay\.\src\lib.rs"),
            r"\\?\C:\Users\relay\src\lib.rs"
        );
        assert_eq!(
            normalize_windows_extended_path("C:/Users/dev/relay/file.txt"),
            r"\\?\C:\Users\dev\relay\file.txt"
        );
        assert_eq!(
            normalize_windows_extended_path(r"\\server\share\dir\..\file.txt"),
            r"\\?\UNC\server\share\file.txt"
        );
        assert_eq!(
            normalize_windows_extended_path(r"\\?\C:\already\extended.txt"),
            r"\\?\C:\already\extended.txt"
        );

        assert_eq!(
            strip_windows_extended_prefix(r"\\?\C:\Users\relay"),
            r"C:\Users\relay"
        );
        assert_eq!(
            strip_windows_extended_prefix(r"\\?\UNC\server\share\dir"),
            r"\\server\share\dir"
        );
    }

    #[test]
    fn glob_matching_handles_single_and_recursive_patterns() {
        assert!(glob_matches(".env.*", ".env.local"));
        assert!(glob_matches(".env.*", ".env.development"));
        assert!(!glob_matches(".env.*", "sub/.env.local"));
        assert!(glob_matches("**/*.env", "app.env"));
        assert!(glob_matches("**/*.env", "config/prod/app.env"));
        assert!(glob_matches("cfg/?.toml", "cfg/a.toml"));
        assert!(!glob_matches("cfg/?.toml", "cfg/ab.toml"));
    }

    #[test]
    fn build_env_injects_workspace_id_port_offset_and_shared_caches() {
        let driver = default_workspace_driver(Path::new("."));
        let ws = WorkspaceRecord {
            id: "ws_ulid_1".to_string(),
            name: "backend".to_string(),
            path: PathBuf::from(".relay/workspaces/backend"),
            agent_id: "worker-backend".to_string(),
            role: AgentRole::Worker,
            compute: ComputeProfile::default(),
            base_tree_sha: "abc".to_string(),
            head_state_id: None,
            port_offset: 200,
            driver_kind: driver.kind(),
            status: WorkspaceStatus::Active,
            created_at_ms: 1000,
        };
        let mut cfg = RelayConfig::default();
        let mut caches = BTreeMap::new();
        caches.insert("RUSTC_WRAPPER".to_string(), "sccache".to_string());
        caches.insert("PNPM_STORE_DIR".to_string(), "/cache/pnpm".to_string());
        cfg.workspace.shared_cache_env = caches;

        let env = driver.build_env(&ws, &cfg);
        assert_eq!(env.workspace_id, "ws_ulid_1");
        assert_eq!(env.port_offset, 200);
        assert_eq!(
            env.vars.get("RLY_WORKSPACE_ID").map(String::as_str),
            Some("ws_ulid_1")
        );
        assert_eq!(
            env.vars.get("RLY_PORT_OFFSET").map(String::as_str),
            Some("200")
        );
        assert_eq!(
            env.vars.get("RUSTC_WRAPPER").map(String::as_str),
            Some("sccache")
        );
        assert_eq!(
            env.vars.get("PNPM_STORE_DIR").map(String::as_str),
            Some("/cache/pnpm")
        );
    }

    #[test]
    fn copy_ignored_files_supports_exact_glob_missing_and_rejects_traversal() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        let ws = dir.path().join("ws");
        fs::create_dir_all(repo.join("secrets")).unwrap();
        fs::write(repo.join(".env"), "KEY=1\n").unwrap();
        fs::write(repo.join(".env.local"), "LOCAL=2\n").unwrap();
        fs::write(repo.join("secrets/token.txt"), "tok\n").unwrap();

        let driver = fallback::FallbackWorkspaceDriver::new();
        let copied = driver
            .copy_ignored_files(
                &repo,
                &ws,
                &[
                    ".env".to_string(),
                    ".env.missing".to_string(),
                    ".env.*".to_string(),
                    "secrets".to_string(),
                ],
            )
            .unwrap();
        assert_eq!(copied.len(), 3);
        assert_eq!(fs::read_to_string(ws.join(".env")).unwrap(), "KEY=1\n");
        assert_eq!(
            fs::read_to_string(ws.join(".env.local")).unwrap(),
            "LOCAL=2\n"
        );
        assert_eq!(
            fs::read_to_string(ws.join("secrets/token.txt")).unwrap(),
            "tok\n"
        );

        // Reject traversal patterns.
        assert!(matches!(
            driver.copy_ignored_files(&repo, &ws, &["../escape".to_string()]),
            Err(RlyError::InvalidArgument(_))
        ));
    }

    /// `KNOWN-LIMITS.md` 1.3: a file committed with CRLF, and a user with `core.autocrlf=true`.
    #[test]
    fn a_checkpoint_without_edits_keeps_crlf_blobs_under_autocrlf() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        let git_ok = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=T", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(repo)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git_ok(&["-c", "init.defaultBranch=main", "init"]);
        git_ok(&["config", "core.autocrlf", "false"]);
        fs::write(repo.join("crlf.txt"), "one\r\ntwo\r\n").unwrap();
        fs::write(repo.join("lf.txt"), "one\ntwo\n").unwrap();
        git_ok(&["add", "-A"]);
        git_ok(&["commit", "-m", "init"]);
        git_ok(&["config", "core.autocrlf", "true"]);

        let git = GitCliPlumbing::new(repo).unwrap();
        let head_tree = git.head_tree_sha().unwrap();
        assert!(git.is_working_tree_clean().unwrap());
        let ws_path = repo.join(".relay/workspaces/ws-crlf");
        default_workspace_driver(repo)
            .materialize(repo, &ws_path, &head_tree, &git, &RelayConfig::default())
            .unwrap();

        let untouched = git.checkpoint_tree("ws-crlf", &ws_path, "S_CRLF").unwrap();
        assert_eq!(untouched, head_tree);
    }

    #[test]
    fn materialize_with_default_driver_copies_tracked_ignored_and_links_deps() {
        let dir = tempdir().unwrap();
        let repo = dir.path();

        assert!(Command::new("git")
            .args(["-c", "init.defaultBranch=main", "init"])
            .current_dir(repo)
            .output()
            .unwrap()
            .status
            .success());
        // The tests compare file contents byte for byte, whatever the machine's Git is set to.
        assert!(Command::new("git")
            .args(["config", "core.autocrlf", "false"])
            .current_dir(repo)
            .output()
            .unwrap()
            .status
            .success());

        fs::write(repo.join(".gitignore"), "node_modules/\n.env\n").unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();

        assert!(Command::new("git")
            .args(["add", "-A"])
            .current_dir(repo)
            .output()
            .unwrap()
            .status
            .success());
        assert!(Command::new("git")
            .args([
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@t",
                "commit",
                "-m",
                "init"
            ])
            .current_dir(repo)
            .output()
            .unwrap()
            .status
            .success());

        // Add ignored .env and dependency dir node_modules after commit.
        fs::write(repo.join(".env"), "API_URL=http://localhost\n").unwrap();
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        fs::write(
            repo.join("node_modules/pkg/index.js"),
            "module.exports = 42;\n",
        )
        .unwrap();

        let git = GitCliPlumbing::new(repo).unwrap();
        let head_tree = git.head_tree_sha().unwrap();
        let driver = default_workspace_driver(repo);

        let mut cfg = RelayConfig::default();
        cfg.workspace.copy_ignored = vec![".env".to_string()];
        cfg.workspace.link_dependencies = vec!["node_modules".to_string()];

        let ws_path = repo.join(".relay/workspaces/ws-mat");
        driver
            .materialize(repo, &ws_path, &head_tree, &git, &cfg)
            .unwrap();

        assert_eq!(
            fs::read_to_string(ws_path.join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );
        assert_eq!(
            fs::read_to_string(ws_path.join(".env")).unwrap(),
            "API_URL=http://localhost\n"
        );
        assert_eq!(
            fs::read_to_string(ws_path.join("node_modules/pkg/index.js")).unwrap(),
            "module.exports = 42;\n"
        );

        #[cfg(windows)]
        {
            assert!(junction::exists(ws_path.join("node_modules")).unwrap());
            assert!(matches!(
                driver.kind(),
                WorkspaceDriverKind::WindowsReFs | WorkspaceDriverKind::WindowsNtfsFallback
            ));
        }

        // Canonical repo working tree remains clean.
        assert!(git.is_working_tree_clean().unwrap());

        // Now checkpoint an edit in ws-mat and materialize a forked workspace from that
        // non-HEAD StateNode tree using FallbackWorkspaceDriver to verify non-HEAD materialization.
        fs::write(
            ws_path.join("src/main.rs"),
            "fn main() { println!(\"forked\"); }\n",
        )
        .unwrap();
        let forked_tree = git.checkpoint_tree("ws-mat", &ws_path, "S_FORK").unwrap();
        assert_ne!(forked_tree, head_tree);

        let fallback = fallback::FallbackWorkspaceDriver::new();
        assert_eq!(fallback.kind(), WorkspaceDriverKind::PortableFallback);
        let ws_fork = repo.join(".relay/workspaces/ws-fork");
        fallback
            .materialize(repo, &ws_fork, &forked_tree, &git, &cfg)
            .unwrap();

        assert_eq!(
            fs::read_to_string(ws_fork.join("src/main.rs")).unwrap(),
            "fn main() { println!(\"forked\"); }\n"
        );
        assert_eq!(
            fs::read_to_string(ws_fork.join(".env")).unwrap(),
            "API_URL=http://localhost\n"
        );
        assert_eq!(
            fs::read_to_string(ws_fork.join("node_modules/pkg/index.js")).unwrap(),
            "module.exports = 42;\n"
        );
        assert!(git.is_working_tree_clean().unwrap());
    }

    #[test]
    fn parallel_copy_handles_deep_long_paths() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src_tree");
        let dst = dir.path().join("dst_tree");

        let deep_rel = PathBuf::from("layer1_aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .join("layer2_bbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .join("layer3_cccccccccccccccccccccccccccc")
            .join("layer4_dddddddddddddddddddddddddddd")
            .join("layer5_eeeeeeeeeeeeeeeeeeeeeeeeeeee")
            .join("layer6_ffffffffffffffffffffffffffff")
            .join("payload.txt");
        // Pad with more layers until the path is past the classic Windows MAX_PATH, whatever
        // the length of the temp directory on this platform.
        let mut deep_rel = deep_rel.parent().unwrap().to_path_buf();
        while src.join(&deep_rel).to_string_lossy().len() <= 260 {
            deep_rel.push("layer_pad_gggggggggggggggggggggggggg");
        }
        let deep_rel = deep_rel.join("payload.txt");
        let deep_src = src.join(&deep_rel);
        assert!(deep_src.to_string_lossy().len() > 260);

        let fs_deep_src = to_fs_path(&deep_src);
        fs::create_dir_all(fs_deep_src.parent().unwrap()).unwrap();
        fs::write(&fs_deep_src, "parallel-long-path-content").unwrap();

        let count = copy_dir_parallel(&src, &dst, copy_single_file_safe).unwrap();
        assert_eq!(count, 1);

        let fs_deep_dst = to_fs_path(&dst.join(&deep_rel));
        assert_eq!(
            fs::read_to_string(&fs_deep_dst).unwrap(),
            "parallel-long-path-content"
        );
    }
}
