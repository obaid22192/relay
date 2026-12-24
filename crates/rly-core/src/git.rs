use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::error::{Result, RlyError};
use crate::traits::{GitPlumbing, INDEXES_SUBDIR, NODES_REF_PREFIX, RELAY_DIR};
use crate::types::{ConflictDetail, MergeTreeOutcome};

const MAX_CONFLICT_MARKER_BYTES: usize = 16 * 1024;

const FALLBACK_AUTHOR_NAME: &str = "Relay";
const FALLBACK_AUTHOR_EMAIL: &str = "relay@local";
const EPHEMERAL_COMMIT_DATE: &str = "1700000000 +0000";

pub(crate) const RELAY_GIT_EXCLUDE_PATTERNS: &[&str] = &[
    "/.relay/workspaces/",
    "/.relay/shadow/",
    "/.relay/indexes/",
    "/.relay/relay.db",
    "/.relay/relay.db-wal",
    "/.relay/relay.db-shm",
    "/.relay/daemon.json",
    "/.relay/runtime/",
];

/// Git CLI plumbing adapter using `.git/objects`, `refs/relay/*`, and private `GIT_INDEX_FILE`s.
#[derive(Debug, Clone)]
pub struct GitCliPlumbing {
    repo_root: PathBuf,
    git_dir: PathBuf,
}

impl GitCliPlumbing {
    pub fn new(repo_root: impl Into<PathBuf>) -> Result<Self> {
        let repo_root = repo_root.into();
        let safe_root = strip_windows_verbatim(&repo_root);
        let output = base_git_command()
            .current_dir(&safe_root)
            .args(["rev-parse", "--absolute-git-dir"])
            .output();

        let output = match output {
            Ok(out) => out,
            Err(_) => return Err(RlyError::NotAGitRepo(repo_root)),
        };

        if !output.status.success() {
            return Err(RlyError::NotAGitRepo(repo_root));
        }

        let git_dir_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if git_dir_str.is_empty() {
            return Err(RlyError::NotAGitRepo(repo_root));
        }
        let git_dir = strip_windows_verbatim(Path::new(&git_dir_str));

        Ok(Self { repo_root, git_dir })
    }

    fn safe_repo_root(&self) -> PathBuf {
        strip_windows_verbatim(&self.repo_root)
    }

    fn safe_git_dir(&self) -> PathBuf {
        strip_windows_verbatim(&self.git_dir)
    }

    fn index_file_path(&self, index_id: &str) -> Result<PathBuf> {
        let indexes_dir = self.repo_root.join(RELAY_DIR).join(INDEXES_SUBDIR);
        fs::create_dir_all(to_fs_path(&indexes_dir))?;
        // Ensure .relay runtime paths never pollute canonical `git status`.
        let _ = ensure_git_info_excludes(&self.git_dir);
        let sanitized = sanitize_index_id(index_id);
        Ok(strip_windows_verbatim(&indexes_dir.join(sanitized)))
    }

    fn run_repo_raw(&self, args: &[&str]) -> Result<Output> {
        let output = base_git_command()
            .current_dir(self.safe_repo_root())
            .env("GIT_DIR", self.safe_git_dir())
            .env("GIT_WORK_TREE", self.safe_repo_root())
            .args(args)
            .output()?;
        Ok(output)
    }

    fn run_repo_checked(&self, args: &[&str]) -> Result<String> {
        let output = self.run_repo_raw(args)?;
        check_git_output(args, output)
    }

    fn run_worktree_checked(
        &self,
        index_id: &str,
        work_tree: &Path,
        args: &[&str],
    ) -> Result<String> {
        let index_file = self.index_file_path(index_id)?;
        let safe_work_tree = strip_windows_verbatim(work_tree);

        // Keep `current_dir` at `repo_root` when `work_tree` itself is very long so Windows
        // `CreateProcessW` never rejects `lpCurrentDirectory` for exceeding MAX_PATH.
        let cwd = if safe_work_tree.as_os_str().len() < 240 && safe_work_tree.is_dir() {
            safe_work_tree.clone()
        } else {
            self.safe_repo_root()
        };

        let output = base_git_command()
            .current_dir(cwd)
            .env("GIT_DIR", self.safe_git_dir())
            .env("GIT_WORK_TREE", &safe_work_tree)
            .env("GIT_INDEX_FILE", &index_file)
            .args(args)
            .output()?;
        check_git_output(args, output)
    }

    fn git_config_get(&self, key: &str) -> Option<String> {
        let output = base_git_command()
            .current_dir(self.safe_repo_root())
            .env("GIT_DIR", self.safe_git_dir())
            .args(["config", "--get", key])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let val = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if val.is_empty() {
            None
        } else {
            Some(val)
        }
    }

    fn apply_fallback_identity(&self, cmd: &mut Command, deterministic_ephemeral: bool) {
        if deterministic_ephemeral {
            cmd.env("GIT_AUTHOR_NAME", FALLBACK_AUTHOR_NAME)
                .env("GIT_AUTHOR_EMAIL", FALLBACK_AUTHOR_EMAIL)
                .env("GIT_AUTHOR_DATE", EPHEMERAL_COMMIT_DATE)
                .env("GIT_COMMITTER_NAME", FALLBACK_AUTHOR_NAME)
                .env("GIT_COMMITTER_EMAIL", FALLBACK_AUTHOR_EMAIL)
                .env("GIT_COMMITTER_DATE", EPHEMERAL_COMMIT_DATE);
            return;
        }

        let has_config_name = self.git_config_get("user.name").is_some();
        let has_config_email = self.git_config_get("user.email").is_some();

        if !has_config_name && !env_non_empty("GIT_AUTHOR_NAME") {
            cmd.env("GIT_AUTHOR_NAME", FALLBACK_AUTHOR_NAME);
        }
        if !has_config_email && !env_non_empty("GIT_AUTHOR_EMAIL") {
            cmd.env("GIT_AUTHOR_EMAIL", FALLBACK_AUTHOR_EMAIL);
        }
        if !has_config_name && !env_non_empty("GIT_COMMITTER_NAME") {
            cmd.env("GIT_COMMITTER_NAME", FALLBACK_AUTHOR_NAME);
        }
        if !has_config_email && !env_non_empty("GIT_COMMITTER_EMAIL") {
            cmd.env("GIT_COMMITTER_EMAIL", FALLBACK_AUTHOR_EMAIL);
        }
    }

    fn peel_to_tree_sha(&self, sha: &str) -> Result<String> {
        let spec = format!("{sha}^{{tree}}");
        let out = self.run_repo_checked(&["rev-parse", "--verify", &spec])?;
        Ok(out.trim().to_string())
    }

    fn wrap_tree_in_ephemeral_commit(&self, tree_sha: &str, label: &str) -> Result<String> {
        let peeled_tree = self.peel_to_tree_sha(tree_sha)?;
        let mut cmd = base_git_command();
        cmd.current_dir(self.safe_repo_root())
            .env("GIT_DIR", self.safe_git_dir())
            .args(["commit-tree", &peeled_tree, "-m", label]);
        self.apply_fallback_identity(&mut cmd, true);
        let output = cmd.output()?;
        let stdout = check_git_output(&["commit-tree", &peeled_tree], output)?;
        Ok(stdout.trim().to_string())
    }

    fn read_conflict_markers(&self, merged_tree_sha: &str, file_path: &str) -> Option<String> {
        if merged_tree_sha.is_empty() || file_path.is_empty() {
            return None;
        }
        let spec = format!("{merged_tree_sha}:{file_path}");
        let output = base_git_command()
            .current_dir(self.safe_repo_root())
            .env("GIT_DIR", self.safe_git_dir())
            .args(["show", &spec])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        if !text.contains("<<<<<<<") {
            return None;
        }
        if text.len() > MAX_CONFLICT_MARKER_BYTES {
            let mut end = MAX_CONFLICT_MARKER_BYTES;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            Some(format!("{}...\n[truncated]", &text[..end]))
        } else {
            Some(text.into_owned())
        }
    }

    fn sync_worktree_to_tree(
        &self,
        index_id: &str,
        work_tree: &Path,
        tree_sha: &str,
    ) -> Result<()> {
        fs::create_dir_all(to_fs_path(work_tree))?;

        // First stage any current non-ignored disk state into the private index so
        // `read-tree --reset -u` accurately reverts uncheckpointed edits, removes
        // uncheckpointed non-ignored files, and restores deleted files—all without
        // disturbing ignored caches (`target/`, `node_modules/`, `.env`) or touching
        // mtimes of unchanged files.
        self.run_worktree_checked(index_id, work_tree, &["add", "-A"])?;
        self.run_worktree_checked(
            index_id,
            work_tree,
            &["read-tree", "--reset", "-u", tree_sha],
        )?;
        Ok(())
    }
}

impl GitPlumbing for GitCliPlumbing {
    fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    fn head_commit_sha(&self) -> Result<String> {
        let out = self.run_repo_checked(&["rev-parse", "--verify", "HEAD"])?;
        Ok(out.trim().to_string())
    }

    fn head_tree_sha(&self) -> Result<String> {
        let out = self.run_repo_checked(&["rev-parse", "--verify", "HEAD^{tree}"])?;
        Ok(out.trim().to_string())
    }

    fn current_branch(&self) -> Result<String> {
        let sym = self.run_repo_raw(&["symbolic-ref", "--short", "HEAD"])?;
        if sym.status.success() {
            let branch = String::from_utf8_lossy(&sym.stdout).trim().to_string();
            if !branch.is_empty() {
                return Ok(branch);
            }
        }
        let out = self.run_repo_checked(&["rev-parse", "--abbrev-ref", "HEAD"])?;
        Ok(out.trim().to_string())
    }

    fn is_working_tree_clean(&self) -> Result<bool> {
        let out = self.run_repo_checked(&["status", "--porcelain"])?;
        Ok(out.trim().is_empty())
    }

    fn resolve_ref(&self, ref_name: &str) -> Result<Option<String>> {
        let output = self.run_repo_raw(&["rev-parse", "--verify", "--quiet", ref_name])?;
        if output.status.success() {
            let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if sha.is_empty() {
                Ok(None)
            } else {
                Ok(Some(sha))
            }
        } else if output.status.code() == Some(1) {
            Ok(None)
        } else {
            Err(RlyError::Git {
                command: format!("git rev-parse --verify --quiet {ref_name}"),
                exit_code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            })
        }
    }

    fn update_ref(&self, ref_name: &str, object_sha: &str) -> Result<()> {
        self.run_repo_checked(&["update-ref", ref_name, object_sha])?;
        Ok(())
    }

    fn update_ref_if(
        &self,
        ref_name: &str,
        new_sha: &str,
        expected_old: Option<&str>,
    ) -> Result<bool> {
        // An empty old value tells Git the ref must not exist (in SHA-1 and SHA-256
        // repositories alike).
        let old = expected_old.unwrap_or("");
        let args = ["update-ref", ref_name, new_sha, old];
        let output = self.run_repo_raw(&args)?;
        if output.status.success() {
            return Ok(true);
        }
        // Git refused. A ref that holds another value is a lost race, not an error;
        // anything else (bad object, lock held, I/O) is reported.
        if self.resolve_ref(ref_name)?.as_deref() != expected_old {
            return Ok(false);
        }
        check_git_output(&args, output).map(|_| true)
    }

    fn delete_ref(&self, ref_name: &str) -> Result<()> {
        self.run_repo_checked(&["update-ref", "-d", ref_name])?;
        Ok(())
    }

    fn list_tracked_files(&self, tree_sha: &str) -> Result<Vec<String>> {
        let output = self.run_repo_raw(&["ls-tree", "-r", "-z", "--name-only", tree_sha])?;
        if !output.status.success() {
            return Err(RlyError::Git {
                command: format!("git ls-tree -r -z --name-only {tree_sha}"),
                exit_code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        let files = output
            .stdout
            .split(|&b| b == 0)
            .filter(|slice| !slice.is_empty())
            .map(|slice| String::from_utf8_lossy(slice).into_owned())
            .collect();
        Ok(files)
    }

    fn read_tree_file(&self, tree_sha: &str, file_path: &str) -> Result<Option<String>> {
        let spec = format!("{tree_sha}:{}", file_path.replace('\\', "/"));
        let output = self.run_repo_raw(&["cat-file", "blob", &spec])?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
    }

    fn checkpoint_tree(
        &self,
        workspace_id: &str,
        work_tree: &Path,
        state_id: &str,
    ) -> Result<String> {
        if !to_fs_path(work_tree).exists() {
            return Err(RlyError::WorkspaceNotFound(
                work_tree.to_string_lossy().into_owned(),
            ));
        }

        self.run_worktree_checked(workspace_id, work_tree, &["add", "-A"])?;
        let tree_sha = self
            .run_worktree_checked(workspace_id, work_tree, &["write-tree"])?
            .trim()
            .to_string();

        let ref_name = format!("{NODES_REF_PREFIX}{state_id}");
        self.update_ref(&ref_name, &tree_sha)?;
        Ok(tree_sha)
    }

    fn rewind_tree(&self, workspace_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()> {
        self.sync_worktree_to_tree(workspace_id, work_tree, tree_sha)
    }

    fn materialize_tree(&self, index_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()> {
        self.sync_worktree_to_tree(index_id, work_tree, tree_sha)
    }

    fn merge_trees_in_memory(
        &self,
        base_tree: &str,
        ours_tree: &str,
        theirs_tree: &str,
    ) -> Result<MergeTreeOutcome> {
        // Git 2.44's `git merge-tree --write-tree --merge-base=<base> <ours> <theirs>`
        // requires commit SHAs rather than raw tree SHAs. Wrap each tree in a parentless
        // ephemeral commit via `git commit-tree`.
        let base_commit = self.wrap_tree_in_ephemeral_commit(base_tree, "relay merge-base")?;
        let ours_commit = self.wrap_tree_in_ephemeral_commit(ours_tree, "relay merge-ours")?;
        let theirs_commit =
            self.wrap_tree_in_ephemeral_commit(theirs_tree, "relay merge-theirs")?;

        let merge_base_arg = format!("--merge-base={base_commit}");
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--messages",
            &merge_base_arg,
            &ours_commit,
            &theirs_commit,
        ];
        let output = self.run_repo_raw(&args)?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

        match output.status.code() {
            Some(0) => {
                let tree_sha = stdout
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .map(|l| l.trim().to_string())
                    .ok_or_else(|| RlyError::Git {
                        command: format!("git {}", args.join(" ")),
                        exit_code: Some(0),
                        stderr: "merge-tree succeeded but returned empty tree SHA".to_string(),
                    })?;
                Ok(MergeTreeOutcome::Clean { tree_sha })
            }
            Some(1) => {
                let (merged_tree_sha, mut conflicts) = parse_merge_tree_conflicts(&stdout);
                for conflict in &mut conflicts {
                    if conflict.conflict_markers.is_none() {
                        conflict.conflict_markers =
                            self.read_conflict_markers(&merged_tree_sha, &conflict.file_path);
                    }
                }
                let raw_output = if stderr.trim().is_empty() {
                    stdout
                } else {
                    format!("{stdout}\n{stderr}")
                };
                Ok(MergeTreeOutcome::Conflict {
                    conflicts,
                    raw_output,
                })
            }
            code => Err(RlyError::Git {
                command: format!("git {}", args.join(" ")),
                exit_code: code,
                stderr: if stderr.trim().is_empty() {
                    stdout.trim().to_string()
                } else {
                    stderr.trim().to_string()
                },
            }),
        }
    }

    fn commit_tree(&self, tree_sha: &str, parents: &[String], message: &str) -> Result<String> {
        let mut cmd = base_git_command();
        cmd.current_dir(self.safe_repo_root())
            .env("GIT_DIR", self.safe_git_dir())
            .arg("commit-tree")
            .arg(tree_sha);
        for parent in parents {
            cmd.arg("-p").arg(parent);
        }
        cmd.args(["-F", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        self.apply_fallback_identity(&mut cmd, false);

        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(message.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        let stdout = check_git_output(&["commit-tree", tree_sha], output)?;
        Ok(stdout.trim().to_string())
    }

    fn sync_head_worktree(&self, tree_sha: &str) -> Result<()> {
        self.run_repo_checked(&["read-tree", "--reset", "-u", tree_sha])?;
        Ok(())
    }

    fn sync_head_worktree_from(&self, old_tree: &str, new_tree: &str) -> Result<()> {
        // Stat-only differences (a touched but unchanged file) must not look like edits.
        let _ = self.run_repo_raw(&["update-index", "-q", "--refresh"])?;
        // A two-tree merge is Git's fast-forward: it refuses, before touching anything, when
        // a path that differs between the trees is not at `old_tree` in the index and on disk.
        self.run_repo_checked(&["read-tree", "-m", "-u", old_tree, new_tree])?;
        Ok(())
    }
}

/// Oldest Git that Relay works with: `git merge-tree --write-tree` arrived in 2.38.
pub const MIN_GIT_VERSION: (u32, u32) = (2, 38);

/// Parse the output of `git --version` (`git version 2.44.0.windows.1`) into
/// `(major, minor, patch)`. A missing patch number is read as `0`.
pub fn parse_git_version(text: &str) -> Option<(u32, u32, u32)> {
    let rest = text.trim().strip_prefix("git version")?.trim();
    let mut parts = rest.split('.').map(|part| {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u32>().ok()
    });
    let major = parts.next()??;
    let minor = parts.next()??;
    let patch = parts.next().flatten().unwrap_or(0);
    Some((major, minor, patch))
}

/// The version of the `git` on `PATH`.
pub fn installed_git_version() -> Result<(u32, u32, u32)> {
    let output = base_git_command()
        .arg("--version")
        .output()
        .map_err(|err| {
            RlyError::Config(format!(
                "Relay needs Git {}.{} or newer, but `git` could not be run: {err}",
                MIN_GIT_VERSION.0, MIN_GIT_VERSION.1
            ))
        })?;
    let text = check_git_output(&["--version"], output)?;
    parse_git_version(&text).ok_or_else(|| {
        RlyError::Config(format!(
            "could not read the Git version from `{}`",
            text.trim()
        ))
    })
}

/// `Ok` when `version` is at least [`MIN_GIT_VERSION`], otherwise a `Config` error that
/// names both versions.
pub fn check_git_version(version: (u32, u32, u32)) -> Result<()> {
    if (version.0, version.1) >= MIN_GIT_VERSION {
        return Ok(());
    }
    Err(RlyError::Config(format!(
        "Relay needs Git {}.{} or newer (for `git merge-tree --write-tree`); found Git {}.{}.{}. \
         Install a newer Git and put it first on PATH.",
        MIN_GIT_VERSION.0, MIN_GIT_VERSION.1, version.0, version.1, version.2
    )))
}

/// Fail with a clear message when the installed Git is too old for Relay. Call this from
/// `rly init` and at daemon start.
pub fn ensure_supported_git() -> Result<()> {
    check_git_version(installed_git_version()?)
}

fn base_git_command() -> Command {
    let mut cmd = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_SUPER_PREFIX",
    ] {
        cmd.env_remove(var);
    }
    cmd.args(["-c", "core.longpaths=true", "-c", "core.quotepath=false"]);
    cmd
}

fn check_git_output(args: &[&str], output: Output) -> Result<String> {
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let fallback_msg = if stderr.is_empty() {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        } else {
            stderr
        };
        Err(RlyError::Git {
            command: format!("git {}", args.join(" ")),
            exit_code: output.status.code(),
            stderr: fallback_msg,
        })
    }
}

fn env_non_empty(key: &str) -> bool {
    std::env::var_os(key)
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

fn sanitize_index_id(index_id: &str) -> String {
    let cleaned: String = index_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Strip Windows verbatim prefix (`\\?\` or `\\?\UNC\`) before passing a path to `git.exe`.
pub(crate) fn strip_windows_verbatim(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Convert a path to an extended-length path on Windows when needed so Rust `std::fs`
/// calls work seamlessly on paths exceeding 260 characters.
pub(crate) fn to_fs_path(path: &Path) -> PathBuf {
    crate::workspace::to_fs_path(path)
}

/// Idempotently add Relay runtime paths to `<git_dir>/info/exclude` so canonical `git status`
/// remains clean without modifying `.gitignore`.
pub(crate) fn ensure_git_info_excludes(git_dir: &Path) -> Result<()> {
    let info_dir = git_dir.join("info");
    if !git_dir.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(to_fs_path(&info_dir))?;
    let exclude_path = info_dir.join("exclude");
    let fs_exclude = to_fs_path(&exclude_path);

    let existing = if fs_exclude.exists() {
        fs::read_to_string(&fs_exclude)?
    } else {
        String::new()
    };

    let existing_lines: Vec<&str> = existing.lines().map(str::trim).collect();
    let mut missing: Vec<&str> = Vec::new();
    for &pattern in RELAY_GIT_EXCLUDE_PATTERNS {
        if !existing_lines.contains(&pattern) {
            missing.push(pattern);
        }
    }

    if !missing.is_empty() {
        let mut updated = existing;
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str("# Relay runtime files (managed by rly)\n");
        for pattern in missing {
            updated.push_str(pattern);
            updated.push('\n');
        }
        fs::write(&fs_exclude, updated)?;
    }
    Ok(())
}

fn parse_merge_tree_conflicts(stdout: &str) -> (String, Vec<ConflictDetail>) {
    let lines: Vec<&str> = stdout.lines().collect();
    let Some((first_idx, first_line)) =
        lines.iter().enumerate().find(|(_, l)| !l.trim().is_empty())
    else {
        return (
            String::new(),
            vec![ConflictDetail {
                file_path: String::new(),
                message: "Merge conflict (no details reported by git merge-tree)".to_string(),
                conflict_markers: None,
            }],
        );
    };

    let merged_tree_sha = first_line.trim().to_string();
    let rest = &lines[first_idx + 1..];

    let mut conflicted_files: Vec<String> = Vec::new();
    let mut message_lines: Vec<String> = Vec::new();
    let mut in_messages = false;

    for line in rest {
        if !in_messages {
            if line.trim().is_empty() {
                in_messages = true;
            } else {
                let path = line.trim().to_string();
                if !conflicted_files.contains(&path) {
                    conflicted_files.push(path);
                }
            }
        } else if !line.trim().is_empty() {
            message_lines.push(line.trim().to_string());
        }
    }

    let mut details = Vec::new();
    for file_path in conflicted_files {
        let matched: Vec<&str> = message_lines
            .iter()
            .filter(|m| m.starts_with("CONFLICT") && m.contains(&file_path))
            .map(String::as_str)
            .collect();
        let message = if matched.is_empty() {
            format!("Merge conflict in {file_path}")
        } else {
            matched.join("; ")
        };
        details.push(ConflictDetail {
            file_path,
            message,
            conflict_markers: None,
        });
    }

    if details.is_empty() {
        for msg in &message_lines {
            if msg.starts_with("CONFLICT") {
                details.push(ConflictDetail {
                    file_path: String::new(),
                    message: msg.clone(),
                    conflict_markers: None,
                });
            }
        }
    }

    if details.is_empty() {
        details.push(ConflictDetail {
            file_path: String::new(),
            message: stdout.trim().to_string(),
            conflict_markers: None,
        });
    }

    (merged_tree_sha, details)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::SHADOW_MAIN_REF;
    use tempfile::tempdir;

    fn init_test_repo() -> (tempfile::TempDir, GitCliPlumbing) {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let status = Command::new("git")
            .args(["-c", "init.defaultBranch=main", "init"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(status.status.success(), "{:?}", status);

        fs::write(root.join(".gitignore"), "target/\nnode_modules/\n.env\n").unwrap();
        fs::write(root.join("README.md"), "hello relay\n").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn a() -> i32 { 1 }\npub fn b() -> i32 { 2 }\n",
        )
        .unwrap();

        let add = Command::new("git")
            .args(["add", "-A"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(add.status.success());

        let commit = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@local",
                "commit",
                "-m",
                "initial",
            ])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(commit.status.success(), "{:?}", commit);

        let git = GitCliPlumbing::new(root).unwrap();
        (dir, git)
    }

    #[test]
    fn update_ref_if_swaps_only_on_expected_value() {
        let (_dir, git) = init_test_repo();
        let first = git.head_commit_sha().unwrap();
        let tree = git.head_tree_sha().unwrap();
        let second = git
            .commit_tree(&tree, std::slice::from_ref(&first), "second")
            .unwrap();
        let third = git
            .commit_tree(&tree, std::slice::from_ref(&second), "third")
            .unwrap();
        let name = "refs/heads/cas-test";

        // The ref does not exist: `None` creates it, a stale expectation does not.
        assert!(!git.update_ref_if(name, &second, Some(&first)).unwrap());
        assert_eq!(git.resolve_ref(name).unwrap(), None);
        assert!(git.update_ref_if(name, &first, None).unwrap());
        assert_eq!(git.resolve_ref(name).unwrap(), Some(first.clone()));

        // It exists now, so "must not exist" loses.
        assert!(!git.update_ref_if(name, &second, None).unwrap());
        assert!(git.update_ref_if(name, &second, Some(&first)).unwrap());

        // Someone else moved it: the swap is refused and the ref is left alone.
        assert!(!git.update_ref_if(name, &third, Some(&first)).unwrap());
        assert_eq!(git.resolve_ref(name).unwrap(), Some(second.clone()));

        // A matching expectation with a bad new object is an error, not a lost race.
        assert!(git.update_ref_if(name, "not-a-sha", Some(&second)).is_err());
        assert_eq!(git.resolve_ref(name).unwrap(), Some(second));
    }

    #[test]
    fn sync_head_worktree_from_fast_forwards_and_never_overwrites_an_edit() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root().to_path_buf();
        let old_tree = git.head_tree_sha().unwrap();

        // The promoted tree changes `src/lib.rs` and adds `src/new.rs`.
        let ws = root.join(".relay/workspaces/w");
        git.materialize_tree("w", &ws, &old_tree).unwrap();
        fs::write(ws.join("src/lib.rs"), "pub fn a() -> i32 { 7 }\n").unwrap();
        fs::write(ws.join("src/new.rs"), "pub fn n() {}\n").unwrap();
        let new_tree = git.checkpoint_tree("w", &ws, "01SYNC").unwrap();

        // An edit to a file the promote also changes: refused, nothing touched.
        fs::write(root.join("src/lib.rs"), "my unsaved edit\n").unwrap();
        assert!(git.sync_head_worktree_from(&old_tree, &new_tree).is_err());
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            "my unsaved edit\n"
        );
        assert!(!root.join("src/new.rs").exists());

        // With that file back as it was, an edit to an unrelated file survives the sync.
        fs::write(
            root.join("src/lib.rs"),
            "pub fn a() -> i32 { 1 }\npub fn b() -> i32 { 2 }\n",
        )
        .unwrap();
        fs::write(root.join("README.md"), "my other edit\n").unwrap();
        git.sync_head_worktree_from(&old_tree, &new_tree).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            "pub fn a() -> i32 { 7 }\n"
        );
        assert!(root.join("src/new.rs").exists());
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "my other edit\n"
        );
    }

    #[test]
    fn git_version_is_parsed_and_checked() {
        assert_eq!(
            parse_git_version("git version 2.44.0.windows.1\n"),
            Some((2, 44, 0))
        );
        assert_eq!(parse_git_version("git version 2.25.1"), Some((2, 25, 1)));
        assert_eq!(parse_git_version("git version 2.38"), Some((2, 38, 0)));
        assert_eq!(
            parse_git_version("git version 2.39.5 (Apple Git-154)"),
            Some((2, 39, 5))
        );
        assert_eq!(
            parse_git_version("git version 2.50.0-rc1"),
            Some((2, 50, 0))
        );
        assert_eq!(parse_git_version("hg 6.1"), None);

        assert!(check_git_version((2, 38, 0)).is_ok());
        assert!(check_git_version((3, 0, 0)).is_ok());
        let err = check_git_version((2, 25, 1)).unwrap_err().to_string();
        assert!(err.contains("2.38") && err.contains("2.25.1"), "{err}");

        // The machine running the tests has a supported Git.
        ensure_supported_git().unwrap();
    }

    #[test]
    fn read_tree_file_returns_blob_or_none() {
        let (_dir, git) = init_test_repo();
        let tree = git.head_tree_sha().unwrap();
        let content = git.read_tree_file(&tree, "src/lib.rs").unwrap().unwrap();
        assert!(content.contains("pub fn a() -> i32 { 1 }"));
        assert_eq!(git.read_tree_file(&tree, "src/missing.rs").unwrap(), None);
    }

    #[test]
    fn rejects_non_git_directory() {
        let dir = tempdir().unwrap();
        assert!(matches!(
            GitCliPlumbing::new(dir.path()),
            Err(RlyError::NotAGitRepo(_))
        ));
    }

    #[test]
    fn checkpoint_materialize_rewind_preserve_ignored_and_canonical_purity() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root();
        let head_commit_before = git.head_commit_sha().unwrap();
        let head_tree = git.head_tree_sha().unwrap();
        assert_eq!(git.current_branch().unwrap(), "main");
        assert!(git.is_working_tree_clean().unwrap());

        let files = git.list_tracked_files(&head_tree).unwrap();
        assert_eq!(files, vec![".gitignore", "README.md", "src/lib.rs"]);

        // Materialize into isolated workspace.
        let ws_path = root.join(".relay/workspaces/ws1");
        git.materialize_tree("ws1", &ws_path, &head_tree).unwrap();
        assert!(ws_path.join("src/lib.rs").exists());

        // Create ignored cache artifacts inside workspace.
        fs::create_dir_all(ws_path.join("target/debug")).unwrap();
        fs::write(ws_path.join("target/debug/cache.bin"), b"warm-cache").unwrap();
        fs::write(ws_path.join(".env"), "SECRET=123\n").unwrap();

        // Edit tracked file + create a new tracked file and checkpoint.
        fs::write(
            ws_path.join("src/lib.rs"),
            "pub fn a() -> i32 { 10 }\npub fn b() -> i32 { 2 }\n",
        )
        .unwrap();
        fs::write(ws_path.join("src/extra.rs"), "pub fn extra() {}\n").unwrap();
        let tree_s1 = git.checkpoint_tree("ws1", &ws_path, "S1").unwrap();
        assert_ne!(tree_s1, head_tree);
        assert_eq!(
            git.resolve_ref("refs/relay/nodes/S1").unwrap().as_deref(),
            Some(tree_s1.as_str())
        );

        // Ignored files must NOT be included in checkpointed tree.
        let s1_files = git.list_tracked_files(&tree_s1).unwrap();
        assert!(s1_files.contains(&"src/extra.rs".to_string()));
        assert!(!s1_files
            .iter()
            .any(|f| f.starts_with("target/") || f == ".env"));

        // Make an uncheckpointed edit + extra untracked file, then rewind to base head_tree.
        fs::write(ws_path.join("src/lib.rs"), "dirty uncheckpointed\n").unwrap();
        fs::write(ws_path.join("src/uncheckpointed.rs"), "temp\n").unwrap();
        git.rewind_tree("ws1", &ws_path, &head_tree).unwrap();

        assert_eq!(
            fs::read_to_string(ws_path.join("src/lib.rs")).unwrap(),
            "pub fn a() -> i32 { 1 }\npub fn b() -> i32 { 2 }\n"
        );
        assert!(!ws_path.join("src/extra.rs").exists());
        assert!(!ws_path.join("src/uncheckpointed.rs").exists());
        // Ignored build caches and .env MUST survive rewind undisturbed!
        assert_eq!(
            fs::read(ws_path.join("target/debug/cache.bin")).unwrap(),
            b"warm-cache"
        );
        assert_eq!(
            fs::read_to_string(ws_path.join(".env")).unwrap(),
            "SECRET=123\n"
        );

        // Canonical repo must remain 100% untouched!
        assert_eq!(git.head_commit_sha().unwrap(), head_commit_before);
        assert!(git.is_working_tree_clean().unwrap());

        let branches = Command::new("git")
            .args(["branch", "--list"])
            .current_dir(root)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&branches.stdout).trim(), "* main");

        // Delete hidden ref cleanly.
        git.delete_ref("refs/relay/nodes/S1").unwrap();
        assert_eq!(git.resolve_ref("refs/relay/nodes/S1").unwrap(), None);
    }

    #[test]
    fn merge_trees_in_memory_clean_and_conflict() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root();
        let base_tree = git.head_tree_sha().unwrap();

        // Workspace A edits README.md; Workspace B edits src/lib.rs -> clean 3-way merge.
        let ws_a = root.join(".relay/workspaces/ws-a");
        let ws_b = root.join(".relay/workspaces/ws-b");
        git.materialize_tree("ws-a", &ws_a, &base_tree).unwrap();
        git.materialize_tree("ws-b", &ws_b, &base_tree).unwrap();

        fs::write(ws_a.join("README.md"), "updated by A\n").unwrap();
        let tree_a = git.checkpoint_tree("ws-a", &ws_a, "SA").unwrap();

        fs::write(
            ws_b.join("src/lib.rs"),
            "pub fn a() -> i32 { 1 }\npub fn b() -> i32 { 99 }\n",
        )
        .unwrap();
        let tree_b = git.checkpoint_tree("ws-b", &ws_b, "SB").unwrap();

        let clean = git
            .merge_trees_in_memory(&base_tree, &tree_a, &tree_b)
            .unwrap();
        let merged_tree = match clean {
            MergeTreeOutcome::Clean { tree_sha } => tree_sha,
            MergeTreeOutcome::Conflict { raw_output, .. } => {
                panic!("expected clean merge, got conflict: {raw_output}")
            }
        };

        // Verify merged tree contains both edits.
        let shadow = root.join(".relay/shadow");
        git.materialize_tree("shadow", &shadow, &merged_tree)
            .unwrap();
        assert_eq!(
            fs::read_to_string(shadow.join("README.md")).unwrap(),
            "updated by A\n"
        );
        assert!(fs::read_to_string(shadow.join("src/lib.rs"))
            .unwrap()
            .contains("99"));

        // Pin shadow main ref.
        git.update_ref(SHADOW_MAIN_REF, &merged_tree).unwrap();
        assert_eq!(
            git.resolve_ref(SHADOW_MAIN_REF).unwrap().as_deref(),
            Some(merged_tree.as_str())
        );

        // Now create a genuine textual conflict on README.md.
        fs::write(ws_b.join("README.md"), "conflicting B\n").unwrap();
        let tree_b_conflict = git.checkpoint_tree("ws-b", &ws_b, "SB2").unwrap();

        let conflict = git
            .merge_trees_in_memory(&base_tree, &tree_a, &tree_b_conflict)
            .unwrap();
        match conflict {
            MergeTreeOutcome::Conflict {
                conflicts,
                raw_output,
            } => {
                assert!(!conflicts.is_empty());
                assert_eq!(conflicts[0].file_path, "README.md");
                assert!(raw_output.contains("README.md"));
                let markers = conflicts[0]
                    .conflict_markers
                    .as_deref()
                    .expect("expected conflict markers");
                assert!(markers.contains("<<<<<<<"));
            }
            MergeTreeOutcome::Clean { tree_sha } => {
                panic!("expected conflict, got clean tree {tree_sha}")
            }
        }
    }

    #[test]
    fn commit_tree_and_sync_head_worktree_succeed_without_user_config() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root();
        let base_commit = git.head_commit_sha().unwrap();
        let base_tree = git.head_tree_sha().unwrap();

        // Override any global git user.name/email with empty local values to genuinely
        // exercise the fallback identity path without mutating process environment.
        assert!(Command::new("git")
            .args(["config", "--local", "user.name", ""])
            .current_dir(root)
            .output()
            .unwrap()
            .status
            .success());
        assert!(Command::new("git")
            .args(["config", "--local", "user.email", ""])
            .current_dir(root)
            .output()
            .unwrap()
            .status
            .success());

        let ws = root.join(".relay/workspaces/ws-promote");
        git.materialize_tree("ws-promote", &ws, &base_tree).unwrap();
        fs::write(ws.join("README.md"), "promoted content\n").unwrap();
        let promoted_tree = git.checkpoint_tree("ws-promote", &ws, "SP1").unwrap();

        let msg = "feat: promoted via relay\n\nAgent-Id: worker-1\nRelay-State: SP1\n";
        let commit_sha = git
            .commit_tree(&promoted_tree, &[base_commit], msg)
            .unwrap();
        assert_eq!(commit_sha.len(), 40);

        git.update_ref("refs/heads/main", &commit_sha).unwrap();
        git.sync_head_worktree(&promoted_tree).unwrap();

        assert_eq!(git.head_commit_sha().unwrap(), commit_sha);
        assert_eq!(git.head_tree_sha().unwrap(), promoted_tree);
        assert!(git.is_working_tree_clean().unwrap());
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "promoted content\n"
        );

        // Verify author fallback was used and trailers were preserved verbatim.
        let log_out = Command::new("git")
            .args(["log", "-1", "--format=%an <%ae>%n%B"])
            .current_dir(root)
            .output()
            .unwrap();
        let log_text = String::from_utf8_lossy(&log_out.stdout);
        assert!(log_text.contains("Relay <relay@local>"));
        assert!(log_text.contains("Agent-Id: worker-1"));
        assert!(log_text.contains("Relay-State: SP1"));
    }

    #[test]
    fn checkpoint_and_materialize_handle_windows_long_paths() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root();
        let base_tree = git.head_tree_sha().unwrap();

        let ws1 = root.join(".relay/workspaces/ws-long-1");
        git.materialize_tree("ws-long-1", &ws1, &base_tree).unwrap();

        // Build a nested path well past 260 characters total.
        let deep_rel = PathBuf::from("deep")
            .join("segment_aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .join("segment_bbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .join("segment_cccccccccccccccccccccccccccc")
            .join("segment_dddddddddddddddddddddddddddd")
            .join("segment_eeeeeeeeeeeeeeeeeeeeeeeeeeee")
            .join("segment_ffffffffffffffffffffffffffff")
            .join("long_file_name.txt");
        let deep_full = ws1.join(&deep_rel);
        assert!(deep_full.to_string_lossy().len() > 260);

        let fs_deep = to_fs_path(&deep_full);
        fs::create_dir_all(fs_deep.parent().unwrap()).unwrap();
        fs::write(&fs_deep, "long path ok\n").unwrap();

        let tree_long = git.checkpoint_tree("ws-long-1", &ws1, "SLONG").unwrap();
        let tracked = git.list_tracked_files(&tree_long).unwrap();
        assert!(tracked.iter().any(|p| p.ends_with("long_file_name.txt")));

        let ws2 = root.join(".relay/workspaces/ws-long-2");
        git.materialize_tree("ws-long-2", &ws2, &tree_long).unwrap();
        let restored = to_fs_path(&ws2.join(&deep_rel));
        assert_eq!(fs::read_to_string(restored).unwrap(), "long path ok\n");
    }
}
