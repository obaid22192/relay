use std::collections::BTreeMap;
#[cfg(windows)]
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::error::{Result, RlyError};
use crate::traits::{GitPlumbing, INDEXES_SUBDIR, NODES_REF_PREFIX, RELAY_DIR};
use crate::types::{ChangedEntry, ConflictDetail, MergeTreeOutcome};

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
    "/.relay/gate-temp/",
    "/.relay/gate-cache/",
    "/.relay/rlyd.log",
    "/.relay/rlyd.log.old",
];

/// Git CLI plumbing adapter using `.git/objects`, `refs/relay/*`, and private `GIT_INDEX_FILE`s.
#[derive(Debug, Clone)]
pub struct GitCliPlumbing {
    repo_root: PathBuf,
    git_dir: PathBuf,
    /// What checkpoints left out, by workspace ([`GitPlumbing::checkpoint_left_out`]).
    left_out: std::sync::Arc<std::sync::Mutex<LeftOut>>,
    /// One lock per private index, shared by the clones ([`Self::one_at_a_time`]).
    index_locks: std::sync::Arc<std::sync::Mutex<BTreeMap<String, IndexLock>>>,
}

type IndexLock = std::sync::Arc<std::sync::Mutex<()>>;

#[derive(Debug, Default)]
struct LeftOut {
    /// What the last checkpoint of each workspace left out.
    last: BTreeMap<String, Vec<String>>,
    /// The part of it nobody has been told yet.
    untold: BTreeMap<String, Vec<String>>,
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

        Ok(Self {
            repo_root,
            git_dir,
            left_out: Default::default(),
            index_locks: Default::default(),
        })
    }

    /// The lock of the private index `index_id`. A checkpoint, a rewind and a materialize each
    /// run several Git commands on that index, and Git gives a second command on it an error
    /// (`<index>.lock`: File exists) instead of making it wait. The daemon's own lock covers its
    /// checkpoints, but not the checkpoint a handoff makes in the runtime, nor a rewind
    /// (`KNOWN-LIMITS.md` 7.5). Hold the guard for the whole of the operation. It does not
    /// reach another process: `rly checkpoint` without a daemon beside a running `rlyd`.
    fn one_at_a_time(&self, index_id: &str) -> IndexLock {
        let mut locks = self.index_locks.lock().unwrap_or_else(|e| e.into_inner());
        let lock = locks.entry(sanitize_index_id(index_id)).or_default();
        std::sync::Arc::clone(lock)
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

    /// Every Git command Relay runs on the user's repository and checkout. It looks for hooks
    /// nowhere and starts no `core.fsmonitor` program: with a hooks path inside the tree
    /// (husky's `.husky`), a promoted tree can hold a `reference-transaction` or
    /// `post-index-change` hook, and Relay's own next `update-ref` or `status` would run it as
    /// the user (`KNOWN-LIMITS.md` 6.23). So the user's own hooks of those names do not run
    /// for Relay's commands either; the user's own Git commands run them as before.
    fn run_repo_raw(&self, args: &[&str]) -> Result<Output> {
        let output = no_hooks_git_command(&self.safe_git_dir())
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

    /// A command that writes a tree an agent made into the user's own checkout: Git would run
    /// a `post-index-change` hook that the command itself has just written there. No hooks, as
    /// for every command on the repository. Submodules are handled as the user has configured.
    fn run_checkout_raw(&self, args: &[&str]) -> Result<Output> {
        self.run_repo_raw(args)
    }

    fn run_checkout_checked(&self, args: &[&str]) -> Result<String> {
        self.run_repo_checked(args)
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

        let output = worktree_git_command(&self.safe_git_dir())
            .current_dir(cwd)
            .env("GIT_DIR", self.safe_git_dir())
            .env("GIT_WORK_TREE", &safe_work_tree)
            .env("GIT_INDEX_FILE", &index_file)
            .args(args)
            .output()?;
        check_git_output(args, output)
    }

    /// Like [`Self::run_worktree_checked`], with `input` on the command's standard input and
    /// the raw result. For path lists of any length (`--pathspec-from-file=-`, `--stdin`).
    fn run_worktree_with_stdin(
        &self,
        index_id: &str,
        work_tree: &Path,
        args: &[&str],
        input: &[u8],
    ) -> Result<Output> {
        let index_file = self.index_file_path(index_id)?;
        let safe_work_tree = strip_windows_verbatim(work_tree);
        let cwd = if safe_work_tree.as_os_str().len() < 240 && safe_work_tree.is_dir() {
            safe_work_tree.clone()
        } else {
            self.safe_repo_root()
        };

        let mut child = worktree_git_command(&self.safe_git_dir())
            .current_dir(cwd)
            .env("GIT_DIR", self.safe_git_dir())
            .env("GIT_WORK_TREE", &safe_work_tree)
            .env("GIT_INDEX_FILE", &index_file)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // Written from a second thread: a command that answers while it reads would otherwise
        // stop with both pipes full.
        let stdin = child.stdin.take();
        let output = std::thread::scope(|scope| {
            scope.spawn(move || {
                if let Some(mut stdin) = stdin {
                    // The command may close its input early; its exit status says why.
                    let _ = stdin.write_all(input);
                }
            });
            child.wait_with_output()
        })?;
        Ok(output)
    }

    /// Junctions in the part of `work_tree` that a snapshot covers (not ignored), as
    /// `/`-separated paths relative to it.
    ///
    /// Git for Windows reads a junction as an ordinary folder: `git add` stores the files
    /// behind it, and `git read-tree -u` writes and deletes through it. A junction can point
    /// anywhere, so both would reach outside the workspace (`KNOWN-LIMITS.md` 6.14). Symbolic
    /// links are not listed: Git stores a link as a link and does not write through one.
    #[cfg(windows)]
    fn snapshot_junctions(&self, index_id: &str, work_tree: &Path) -> Result<Vec<String>> {
        let under_found = |found: &BTreeSet<String>, rel: &str| {
            found.iter().any(|junction| {
                rel.strip_prefix(junction.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
        };
        let mut found: BTreeSet<String> = BTreeSet::new();

        // A folder of files the index knows may have been replaced by a junction.
        let cached = self.run_worktree_checked(index_id, work_tree, &["ls-files", "-z"])?;
        found.extend(junctions_on_the_way(work_tree, cached.split('\0')));

        // Folders the index does not know. Git names only the topmost new folder, so what is
        // inside is walked here, without following links and without going into what Git
        // ignores (a `node_modules` that pnpm builds out of junctions, a `target`).
        let others = self.run_worktree_checked(
            index_id,
            work_tree,
            &["ls-files", "-z", "-o", "--exclude-standard", "--directory"],
        )?;
        let ignored = self.run_worktree_checked(
            index_id,
            work_tree,
            &[
                "ls-files",
                "-z",
                "-o",
                "-i",
                "--exclude-standard",
                "--directory",
            ],
        )?;
        let ignored: BTreeSet<&str> = ignored
            .split('\0')
            .map(|path| path.trim_end_matches('/'))
            .collect();
        for entry in others.split('\0') {
            let Some(folder) = entry.strip_suffix('/') else {
                continue;
            };
            if under_found(&found, folder) {
                continue;
            }
            let fs_folder = to_fs_path(&work_tree.join(folder));
            if is_junction(&fs_folder) {
                found.insert(folder.to_string());
                continue;
            }
            let rel_of = |path: &Path| {
                let inside = path.strip_prefix(&fs_folder).ok()?;
                let inside = inside.to_string_lossy().replace('\\', "/");
                Some(format!("{folder}/{inside}"))
            };
            let walk = walkdir::WalkDir::new(&fs_folder)
                .follow_links(false)
                .min_depth(1)
                .into_iter()
                .filter_entry(|item| {
                    item.file_name() != ".git"
                        && rel_of(item.path()).is_some_and(|rel| !ignored.contains(rel.as_str()))
                });
            for item in walk.filter_map(|item| item.ok()) {
                if item.path_is_symlink() && is_junction(item.path()) {
                    found.extend(rel_of(item.path()));
                }
            }
        }
        Ok(found.into_iter().collect())
    }

    #[cfg(not(windows))]
    fn snapshot_junctions(&self, _index_id: &str, _work_tree: &Path) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Junctions at a path of `tree_sha` or at a folder above one, ignored or not: where
    /// `git read-tree -u <tree_sha>` would write or delete through a junction.
    #[cfg(windows)]
    fn junctions_in_the_way_of(&self, work_tree: &Path, tree_sha: &str) -> Result<Vec<String>> {
        let paths = self.run_repo_checked(&["ls-tree", "-r", "-z", "--name-only", tree_sha])?;
        Ok(junctions_on_the_way(work_tree, paths.split('\0'))
            .into_iter()
            .collect())
    }

    #[cfg(not(windows))]
    fn junctions_in_the_way_of(&self, _work_tree: &Path, _tree_sha: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// The files that `git add -A` would store now and that have a name outside `work_tree`
    /// (a hard link, `KNOWN-LIMITS.md` 6.14 a). Only new and changed files are asked: one whose
    /// content the index has already is stored again as what it was.
    fn snapshot_outside_links(
        &self,
        index_id: &str,
        work_tree: &Path,
        junctions: &[String],
    ) -> Result<Vec<String>> {
        let list = ["ls-files", "-z", "-m", "-o", "--exclude-standard"];
        let changed = self.run_worktree_checked(index_id, work_tree, &list)?;
        // Git lists what is behind a junction as if it were inside.
        let behind_junction = |rel: &str| {
            junctions.iter().any(|junction| {
                rel.strip_prefix(junction.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
        };
        let files = changed.split('\0').filter(|rel| !behind_junction(rel));
        let outside = crate::hard_links::with_a_name_outside(work_tree, files);
        Ok(outside.into_iter().collect())
    }

    /// Keep `notes` of a checkpoint of `workspace_id` for [`GitPlumbing::checkpoint_left_out`],
    /// unless the checkpoint before it left out the same.
    fn note_left_out(&self, workspace_id: &str, notes: Vec<String>) {
        let mut left_out = self.left_out.lock().unwrap_or_else(|e| e.into_inner());
        if left_out.last.get(workspace_id) == Some(&notes) {
            return;
        }
        left_out
            .last
            .insert(workspace_id.to_string(), notes.clone());
        left_out.untold.insert(workspace_id.to_string(), notes);
    }

    /// `git add -A` that leaves `junctions` (from [`Self::snapshot_junctions`]) out of the
    /// index, together with anything the index held at those paths before, and that leaves
    /// `kept` (files from [`Self::snapshot_outside_links`]) as the index has them: not there,
    /// or the file Relay recorded at that path before.
    fn stage_all_except(
        &self,
        index_id: &str,
        work_tree: &Path,
        junctions: &[String],
        kept: &[String],
    ) -> Result<()> {
        // `git add` looks into a nested repository whose gitlink is in the index, with that
        // repository's own configuration, and so runs the `filter.*.clean` programs it names:
        // code of the agent's choosing, run by the daemon. The gitlinks are hidden from `add`
        // and recorded afterwards by `update-index`, which reads the nested `HEAD` and runs
        // nothing.
        let links = self.gitlinks(index_id, work_tree, junctions)?;
        self.update_gitlinks(index_id, work_tree, &["--assume-unchanged"], &links)?;
        self.add_all_except(index_id, work_tree, junctions, kept)?;
        self.update_gitlinks(index_id, work_tree, &["--no-assume-unchanged"], &links)?;
        self.update_gitlinks(index_id, work_tree, &["--add", "--remove"], &links)
    }

    /// The gitlinks in the index that are not behind one of `junctions`, each ended by NUL.
    /// Bytes, because a name on Linux need not be UTF-8.
    fn gitlinks(&self, index_id: &str, work_tree: &Path, junctions: &[String]) -> Result<Vec<u8>> {
        let list = ["ls-files", "-s", "-z"];
        let output = self.run_worktree_with_stdin(index_id, work_tree, &list, &[])?;
        let listed = output.stdout.clone();
        check_git_output(&list, output)?;
        let mut links = Vec::new();
        for entry in listed.split(|&byte| byte == 0) {
            let Some(tab) = entry.iter().position(|&byte| byte == b'\t') else {
                continue;
            };
            let path = &entry[tab + 1..];
            let behind_junction = junctions.iter().any(|junction| {
                path.strip_prefix(junction.as_bytes())
                    .is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
            });
            if entry.starts_with(b"160000 ") && !behind_junction {
                links.extend_from_slice(path);
                links.push(0);
            }
        }
        Ok(links)
    }

    fn update_gitlinks(
        &self,
        index_id: &str,
        work_tree: &Path,
        how: &[&str],
        links: &[u8],
    ) -> Result<()> {
        if links.is_empty() {
            return Ok(());
        }
        let mut args = vec!["update-index", "-z"];
        args.extend_from_slice(how);
        args.push("--stdin");
        let output = self.run_worktree_with_stdin(index_id, work_tree, &args, links)?;
        check_git_output(&args, output).map(drop)
    }

    fn add_all_except(
        &self,
        index_id: &str,
        work_tree: &Path,
        junctions: &[String],
        kept: &[String],
    ) -> Result<()> {
        if junctions.is_empty() && kept.is_empty() {
            self.run_worktree_checked(index_id, work_tree, &["add", "-A"])?;
            return Ok(());
        }
        let path_list = |first: Option<&str>, magic: &str, paths: &[&String]| {
            let mut list = Vec::new();
            for spec in first
                .map(str::to_string)
                .into_iter()
                .chain(paths.iter().map(|path| format!(":({magic}){path}")))
            {
                list.extend_from_slice(spec.as_bytes());
                list.push(0);
            }
            list
        };
        let from_stdin = ["--pathspec-from-file=-", "--pathspec-file-nul"];

        let add = ["add", "-A", from_stdin[0], from_stdin[1]];
        let not_added: Vec<&String> = junctions.iter().chain(kept).collect();
        let input = path_list(Some(":(top)"), "top,exclude,literal", &not_added);
        let output = self.run_worktree_with_stdin(index_id, work_tree, &add, &input)?;
        check_git_output(&add, output)?;
        if junctions.is_empty() {
            return Ok(());
        }

        let forget = [
            "rm",
            "-r",
            "-f",
            "-q",
            "--cached",
            "--ignore-unmatch",
            from_stdin[0],
            from_stdin[1],
        ];
        let forgotten: Vec<&String> = junctions.iter().collect();
        let input = path_list(None, "top,literal", &forgotten);
        let output = self.run_worktree_with_stdin(index_id, work_tree, &forget, &input)?;
        check_git_output(&forget, output)?;
        Ok(())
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
        let lock = self.one_at_a_time(index_id);
        let _one_at_a_time = lock.lock().unwrap_or_else(|e| e.into_inner());
        fs::create_dir_all(to_fs_path(work_tree))?;

        // First stage any current non-ignored disk state into the private index so
        // `read-tree --reset -u` accurately reverts uncheckpointed edits, removes
        // uncheckpointed non-ignored files, and restores deleted files—all without
        // disturbing ignored caches (`target/`, `node_modules/`, `.env`) or touching
        // mtimes of unchanged files.
        //
        // A junction that is not ignored goes first, the link only and not what it points to:
        // Git would stage the files behind it and then delete them, or write the tree's files
        // through it.
        //
        // The same for a junction, ignored or not, where the tree has a path: an agent can
        // checkpoint `x/file`, then ignore `x` and put a junction there.
        for junction in self.snapshot_junctions(index_id, work_tree)? {
            remove_junction(&to_fs_path(&work_tree.join(&junction)))?;
        }
        for junction in self.junctions_in_the_way_of(work_tree, tree_sha)? {
            remove_junction(&to_fs_path(&work_tree.join(&junction)))?;
        }
        self.stage_all_except(index_id, work_tree, &[], &[])?;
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

    fn changed_entries(&self, old_tree: &str, new_tree: &str) -> Result<Vec<ChangedEntry>> {
        let args = [
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            "--no-abbrev",
            // `ignore = all` for a submodule in the checkout's `.gitmodules` would hide its
            // change.
            "--ignore-submodules=none",
            old_tree,
            new_tree,
        ];
        let output = self.run_repo_raw(&args)?;
        if !output.status.success() {
            return Err(RlyError::Git {
                command: format!("git {}", args.join(" ")),
                exit_code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        // `:<old mode> <new mode> <old id> <new id> <status>` NUL `<path>` NUL, and so on.
        let mut fields = output.stdout.split(|&b| b == 0);
        let mut entries = Vec::new();
        while let Some(header) = fields.next() {
            if header.is_empty() {
                continue;
            }
            let header = String::from_utf8_lossy(header);
            let mut parts = header.trim_start_matches(':').split(' ');
            let (Some(old_mode), Some(new_mode), Some(old_id), Some(new_id), Some(path)) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                fields.next(),
            ) else {
                return Err(RlyError::Git {
                    command: format!("git {}", args.join(" ")),
                    exit_code: output.status.code(),
                    stderr: format!("unexpected line: {header}"),
                });
            };
            entries.push(ChangedEntry {
                path: String::from_utf8_lossy(path).into_owned(),
                old_mode: old_mode.to_string(),
                new_mode: new_mode.to_string(),
                old_id: old_id.to_string(),
                new_id: new_id.to_string(),
            });
        }
        Ok(entries)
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
        let lock = self.one_at_a_time(workspace_id);
        let _one_at_a_time = lock.lock().unwrap_or_else(|e| e.into_inner());

        // A junction is left out of the snapshot: what is behind it is not the workspace's.
        let junctions = self.snapshot_junctions(workspace_id, work_tree)?;
        let mut notes = Vec::new();
        for junction in &junctions {
            let spec = format!(":(top,literal){junction}");
            let tracked =
                self.run_worktree_checked(workspace_id, work_tree, &["ls-files", "-z", &spec])?;
            let files = tracked.split('\0').filter(|path| !path.is_empty()).count();
            if files > 0 {
                notes.push(format!(
                    "`{junction}` is a junction now, and what is behind a junction is not the \
                     workspace's: the {files} file(s) Relay had there are recorded as deleted."
                ));
            }
        }
        // So is a file that is also a file outside the workspace. Where Relay had a file at
        // that path, the recorded file stays as it was: recording it as deleted would take it
        // off the branch with the next promote.
        let outside = self.snapshot_outside_links(workspace_id, work_tree, &junctions)?;
        for file in &outside {
            notes.push(format!(
                "`{file}` is a hard link to a file outside the workspace, so it is left out \
                 (if Relay had a file there, that one is kept as it was). Copy the file instead."
            ));
        }
        self.note_left_out(workspace_id, notes);
        self.stage_all_except(workspace_id, work_tree, &junctions, &outside)?;
        let tree_sha = self
            .run_worktree_checked(workspace_id, work_tree, &["write-tree"])?
            .trim()
            .to_string();

        let ref_name = format!("{NODES_REF_PREFIX}{state_id}");
        self.update_ref(&ref_name, &tree_sha)?;
        Ok(tree_sha)
    }

    fn checkpoint_left_out(&self, workspace_id: &str) -> Vec<String> {
        let mut left_out = self.left_out.lock().unwrap_or_else(|e| e.into_inner());
        left_out.untold.remove(workspace_id).unwrap_or_default()
    }

    fn rewind_tree(&self, workspace_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()> {
        self.sync_worktree_to_tree(workspace_id, work_tree, tree_sha)
    }

    fn materialize_tree(&self, index_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()> {
        self.sync_worktree_to_tree(index_id, work_tree, tree_sha)
    }

    fn load_index(&self, index_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()> {
        let lock = self.one_at_a_time(index_id);
        let _one_at_a_time = lock.lock().unwrap_or_else(|e| e.into_inner());
        self.run_worktree_checked(index_id, work_tree, &["read-tree", tree_sha])?;
        Ok(())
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
        self.run_checkout_checked(&["read-tree", "--reset", "-u", tree_sha])?;
        Ok(())
    }

    fn sync_head_worktree_from(&self, old_tree: &str, new_tree: &str) -> Result<()> {
        // Stat-only differences (a touched but unchanged file) must not look like edits.
        let _ = self.run_checkout_raw(&["update-index", "-q", "--refresh"])?;
        // A two-tree merge is Git's fast-forward: it refuses, before touching anything, when
        // a path that differs between the trees is not at `old_tree` in the index and on disk.
        self.run_checkout_checked(&["read-tree", "-m", "-u", old_tree, new_tree])?;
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

#[cfg(windows)]
fn is_junction(path: &Path) -> bool {
    use std::os::windows::fs::FileTypeExt;
    // Asked of the link itself: the `junction` crate follows the link first, and so sees none
    // where the target is gone. A folder link whose target is gone counts as a junction, be
    // it one or a symbolic link, since nothing but its reparse tag tells them apart then:
    // it is left out of a checkpoint and removed where it is in the way.
    let is_folder_link =
        fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink_dir());
    is_folder_link && (junction::exists(path).unwrap_or(false) || fs::metadata(path).is_err())
}

/// The junctions at one of `paths` (`/`-separated, relative to `work_tree`) or at a folder
/// above one. The topmost only: what is below a junction is not the workspace's to look at.
#[cfg(windows)]
fn junctions_on_the_way<'a>(
    work_tree: &Path,
    paths: impl Iterator<Item = &'a str>,
) -> BTreeSet<String> {
    let mut steps: BTreeSet<&str> = BTreeSet::new();
    for path in paths.filter(|path| !path.is_empty()) {
        for (slash, _) in path.match_indices('/') {
            steps.insert(&path[..slash]);
        }
        steps.insert(path);
    }
    let mut found: BTreeSet<String> = BTreeSet::new();
    // Sorted, so a folder comes before what is inside it.
    for step in steps {
        let below_one = found.iter().any(|junction| {
            step.strip_prefix(junction.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        });
        if !below_one && is_junction(&to_fs_path(&work_tree.join(step))) {
            found.insert(step.to_string());
        }
    }
    found
}

/// Remove a junction and leave the folder it points to as it is.
#[cfg(windows)]
fn remove_junction(path: &Path) -> Result<()> {
    if !is_junction(path) {
        return Ok(());
    }
    // Removes the link itself, also when its target is gone.
    fs::remove_dir(path)?;
    Ok(())
}

#[cfg(not(windows))]
fn remove_junction(_path: &Path) -> Result<()> {
    Ok(())
}

/// Git for a workspace or the shadow workspace, which agents and the code they write can
/// fill, and which must not change the user's own repository. With a relative
/// `core.hooksPath` (husky's `.husky`), Git would run a hook from that work tree, as the user
/// and outside every sandbox, on a plain `git add`; `core.fsmonitor` names a program in the
/// same way. `-c` reaches the Git processes that Git starts too.
fn worktree_git_command(git_dir: &Path) -> Command {
    let mut cmd = no_hooks_git_command(git_dir);
    // With `true` in the user's configuration, Git would check a submodule out into the work
    // tree, run its filters, and point the user's own `.git/modules/<name>` at the workspace.
    cmd.args(["-c", "submodule.recurse=false"]);
    cmd
}

/// Git that runs no hook and no `core.fsmonitor` program, so none that the tree it works on
/// brings along. Not covered, because switching them off would break Git LFS and the like: a
/// filter or a merge driver that the user's configuration names by a relative path, and an
/// `include.path` to a tracked file (`KNOWN-LIMITS.md` 6.23).
fn no_hooks_git_command(git_dir: &Path) -> Command {
    let no_hooks = no_hooks_path(git_dir);
    let mut cmd = base_git_command();
    cmd.arg("-c").arg({
        let mut setting = std::ffi::OsString::from("core.hooksPath=");
        setting.push(no_hooks.as_os_str());
        setting
    });
    cmd.args(["-c", "core.fsmonitor=false"]);
    cmd
}

/// Where the hooks of a work-tree command are looked for: nowhere. The path must be absolute:
/// a relative one, `NUL` included, is looked up in the work tree, where an agent can make a
/// folder of that name (`\\?\...\NUL`) and put a `post-index-change.exe` in it.
fn no_hooks_path(git_dir: &Path) -> PathBuf {
    if cfg!(windows) {
        git_dir.join("relay-no-hooks")
    } else {
        PathBuf::from("/dev/null")
    }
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
    let name = if trimmed.is_empty() {
        "default"
    } else {
        trimmed
    };
    // Git's lock for the index of `w` is the file `w.lock`, so an id `w.lock` must not get that
    // file for its index: every checkpoint of `w` would find "its lock" there, for good.
    let is_a_lock_name = name.to_ascii_lowercase().ends_with(".lock");
    if name == index_id && !is_a_lock_name {
        return name.to_string();
    }
    // Two ids that differ only in what was replaced (`a b`, `a_b`) must not share an index.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in index_id.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    // `~` cannot be in an id that passes unchanged, so no other id comes to this name.
    format!("{name}~{hash:016x}")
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
        // The tests compare file contents byte for byte, whatever the machine's Git is set to.
        let config = Command::new("git")
            .args(["config", "core.autocrlf", "false"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(config.status.success(), "{:?}", config);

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

    /// A tree made with `mktree` out of `(mode, kind, id, name)` lines.
    fn tree_of(git: &GitCliPlumbing, lines: &[(&str, &str, &str, &str)]) -> String {
        let text: String = lines
            .iter()
            .map(|(mode, kind, id, name)| format!("{mode} {kind} {id}\t{name}\n"))
            .collect();
        git_with_stdin(git, &["mktree"], text.as_bytes())
    }

    /// The trimmed output of a Git command in the test repository that reads `input`.
    fn git_with_stdin(git: &GitCliPlumbing, args: &[&str], input: &[u8]) -> String {
        let mut child = Command::new("git")
            .args(args)
            .current_dir(git.repo_root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn changed_entries_lists_a_change_of_mode_alone_and_both_sides_of_each_path() {
        let (_dir, git) = init_test_repo();
        let one = git_with_stdin(&git, &["hash-object", "-w", "--stdin"], b"one");
        let two = git_with_stdin(&git, &["hash-object", "-w", "--stdin"], b"two");
        let (one, two) = (one.as_str(), two.as_str());
        let inner_old = tree_of(&git, &[("100644", "blob", one, "deep.txt")]);
        let inner_new = tree_of(&git, &[("100644", "blob", two, "deep.txt")]);
        let old = tree_of(
            &git,
            &[
                ("100644", "blob", one, "gone.txt"),
                ("100644", "blob", one, "relay.toml"),
                ("100644", "blob", one, "same.txt"),
                ("040000", "tree", &inner_old, "sub"),
            ],
        );
        let new = tree_of(
            &git,
            &[
                ("100644", "blob", two, "new file.txt"),
                ("120000", "blob", one, "relay.toml"),
                ("100644", "blob", one, "same.txt"),
                ("040000", "tree", &inner_new, "sub"),
            ],
        );

        let entries = git.changed_entries(&old, &new).unwrap();

        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            ["gone.txt", "new file.txt", "relay.toml", "sub/deep.txt"]
        );
        let gone = &entries[0];
        assert_eq!(
            (gone.old_mode.as_str(), gone.new_mode.as_str()),
            ("100644", "000000")
        );
        assert_eq!(gone.old_id, one);
        assert!(gone.new_id.chars().all(|c| c == '0'), "{gone:?}");
        let link = &entries[2];
        assert!(
            link.is_mode_change_only() && link.is_link_on_either_side(),
            "{link:?}"
        );
        let deep = &entries[3];
        assert!(
            !deep.is_mode_change_only() && !deep.is_link_on_either_side(),
            "{deep:?}"
        );
        assert_eq!((deep.old_id.as_str(), deep.new_id.as_str()), (one, two));

        assert!(git.changed_entries(&old, &old).unwrap().is_empty());
        assert!(git.changed_entries(&old, "not-a-tree").is_err());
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

        // For a workspace: the tree with the markers in it, and the files to resolve.
        let (with_markers, files) = git
            .merge_trees_with_markers(&base_tree, &tree_a, &tree_b_conflict)
            .unwrap();
        assert_eq!(files, ["README.md"]);
        let readme = git.read_tree_file(&with_markers, "README.md").unwrap();
        let readme = readme.expect("README.md in the merged tree");
        assert!(
            readme.contains("<<<<<<<") && readme.contains("conflicting B"),
            "{readme}"
        );
        assert!(readme.contains("updated by A"), "{readme}");
        // What did not conflict is merged.
        let lib = git.read_tree_file(&with_markers, "src/lib.rs").unwrap();
        assert!(lib.unwrap().contains("99"));
        let clean = git.merge_trees_with_markers(&base_tree, &tree_a, &tree_b);
        assert_eq!(clean.unwrap(), (merged_tree.clone(), Vec::new()));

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

    /// `KNOWN-LIMITS.md` 6.14 (a): a hard link needs no privilege, and Git stores the file it
    /// names like any other, so a checkpoint carried a file from outside the workspace into the
    /// object store.
    #[test]
    fn checkpoint_leaves_out_a_file_that_is_also_a_file_outside_the_workspace() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root();
        let head_tree = git.head_tree_sha().unwrap();
        let ws_path = root.join(".relay/workspaces/ws-links");
        git.materialize_tree("ws-links", &ws_path, &head_tree)
            .unwrap();

        // On the volume of the workspace, as a hard link needs.
        let outside = root.join("outside-the-workspace");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("operator.json"), "secret\n").unwrap();
        fs::hard_link(outside.join("operator.json"), ws_path.join("leak.json")).unwrap();
        // In the place of a file Relay has.
        fs::remove_file(ws_path.join("README.md")).unwrap();
        fs::hard_link(outside.join("operator.json"), ws_path.join("README.md")).unwrap();
        // Two names for one file of the workspace are its own business, ignored or not.
        fs::write(ws_path.join("a.txt"), "one file\n").unwrap();
        fs::hard_link(ws_path.join("a.txt"), ws_path.join("b.txt")).unwrap();
        fs::write(ws_path.join("c.txt"), "another\n").unwrap();
        fs::create_dir_all(ws_path.join("target")).unwrap();
        fs::hard_link(ws_path.join("c.txt"), ws_path.join("target/c.txt")).unwrap();

        let tree = git.checkpoint_tree("ws-links", &ws_path, "SL1").unwrap();
        let files = git.list_tracked_files(&tree).unwrap();
        // The file Relay had at the path of a link stays as it was: recorded as deleted, a
        // promote would take it off the branch.
        assert_eq!(
            files,
            vec![
                ".gitignore",
                "README.md",
                "a.txt",
                "b.txt",
                "c.txt",
                "src/lib.rs"
            ]
        );
        assert_eq!(
            git.read_tree_file(&tree, "README.md").unwrap(),
            git.read_tree_file(&head_tree, "README.md").unwrap()
        );
        let objects = git.run_repo_checked(&["rev-list", "--objects", &tree]);
        assert!(!objects.unwrap().contains("leak.json"));
        let said = git.checkpoint_left_out("ws-links");
        assert_eq!(said.len(), 2, "{said:?}");
        for (note, file) in said.iter().zip(["README.md", "leak.json"]) {
            assert!(
                note.starts_with(&format!("`{file}` is a hard link to a file outside")),
                "{note}"
            );
        }
        // Asked once; and the next checkpoint, which leaves out the same, says nothing.
        assert!(git.checkpoint_left_out("ws-links").is_empty());
        let again = git.checkpoint_tree("ws-links", &ws_path, "SL2").unwrap();
        assert_eq!(again, tree);
        assert!(git.checkpoint_left_out("ws-links").is_empty());
        assert_eq!(
            fs::read_to_string(outside.join("operator.json")).unwrap(),
            "secret\n"
        );

        // A copy is the workspace's own file.
        fs::remove_file(ws_path.join("leak.json")).unwrap();
        fs::write(ws_path.join("leak.json"), "a copy\n").unwrap();
        let copied = git.checkpoint_tree("ws-links", &ws_path, "SL3").unwrap();
        assert!(git
            .list_tracked_files(&copied)
            .unwrap()
            .contains(&"leak.json".to_string()));
        assert_eq!(git.checkpoint_left_out("ws-links").len(), 1);
    }

    /// `KNOWN-LIMITS.md` 6.14: a junction to a folder outside the workspace.
    #[cfg(windows)]
    #[test]
    fn checkpoint_leaves_junctions_out_and_rewind_does_not_reach_through_them() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root();
        let head_tree = git.head_tree_sha().unwrap();
        let ws_path = root.join(".relay/workspaces/ws-junction");
        git.materialize_tree("ws-junction", &ws_path, &head_tree)
            .unwrap();

        let outside = tempdir().unwrap();
        fs::write(outside.path().join("operator.json"), "secret\n").unwrap();
        fs::write(outside.path().join("lib.rs"), "not the workspace's\n").unwrap();
        let link = |rel: &str| junction::create(outside.path(), ws_path.join(rel)).unwrap();

        // At the top, inside a new folder, and in the place of a folder with tracked files.
        link("top");
        fs::create_dir_all(ws_path.join("new/deep")).unwrap();
        fs::write(ws_path.join("new/deep/real.txt"), "real\n").unwrap();
        link("new/deep/inner");
        fs::remove_dir_all(ws_path.join("src")).unwrap();
        link("src");
        // An ignored junction, as Relay makes for linked dependencies.
        fs::create_dir_all(ws_path.join("web")).unwrap();
        fs::write(ws_path.join("web/app.js"), "app\n").unwrap();
        link("web/node_modules");

        let tree = git.checkpoint_tree("ws-junction", &ws_path, "SJ").unwrap();
        let files = git.list_tracked_files(&tree).unwrap();
        assert_eq!(
            files,
            vec![".gitignore", "README.md", "new/deep/real.txt", "web/app.js"]
        );
        // 6.14 (c): the files that were in `src` are gone from the checkpoint, and that is said.
        let said = git.checkpoint_left_out("ws-junction");
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].starts_with("`src` is a junction now") && said[0].contains("the 1 file(s)"),
            "{said:?}"
        );
        // A second checkpoint sees the same junctions through a filled index.
        let again = git.checkpoint_tree("ws-junction", &ws_path, "SJ2").unwrap();
        assert_eq!(again, tree);

        // Rewinding to a tree with `src/lib.rs` must not write that file through the junction,
        // nor delete anything behind one.
        git.rewind_tree("ws-junction", &ws_path, &head_tree)
            .unwrap();
        assert_eq!(
            fs::read_to_string(outside.path().join("lib.rs")).unwrap(),
            "not the workspace's\n"
        );
        assert_eq!(
            fs::read_to_string(outside.path().join("operator.json")).unwrap(),
            "secret\n"
        );
        assert!(!junction::exists(ws_path.join("src")).unwrap_or(false));
        assert!(ws_path.join("src/lib.rs").is_file());
        assert!(!ws_path.join("top").exists());
        assert!(!ws_path.join("new").exists());
        assert!(!ws_path.join("src/operator.json").exists());
        // The ignored junction is left alone.
        assert!(junction::exists(ws_path.join("web/node_modules")).unwrap());
        assert!(ws_path.join("web/node_modules/operator.json").is_file());
    }

    /// The base review's B1: the tree has a path where an ignored junction now is.
    #[cfg(windows)]
    #[test]
    fn rewind_does_not_reach_through_an_ignored_junction_where_the_tree_has_a_path() {
        for tree_has_a_file_at_x in [false, true] {
            let (_dir, git) = init_test_repo();
            let root = git.repo_root();
            let head_tree = git.head_tree_sha().unwrap();
            let ws_path = root.join(".relay/workspaces/ws-b1");
            git.materialize_tree("ws-b1", &ws_path, &head_tree).unwrap();

            if tree_has_a_file_at_x {
                fs::write(ws_path.join("x"), "a file\n").unwrap();
            } else {
                fs::create_dir_all(ws_path.join("x")).unwrap();
                fs::write(ws_path.join("x/evil.txt"), "the agent's\n").unwrap();
            }
            let with_x = git.checkpoint_tree("ws-b1", &ws_path, "B1").unwrap();

            let outside = tempdir().unwrap();
            fs::create_dir_all(outside.path().join("sub")).unwrap();
            fs::write(outside.path().join("sub/keep.txt"), "keep\n").unwrap();
            if tree_has_a_file_at_x {
                fs::remove_file(ws_path.join("x")).unwrap();
            } else {
                fs::remove_dir_all(ws_path.join("x")).unwrap();
            }
            fs::write(ws_path.join(".gitignore"), "x\ntarget/\n").unwrap();
            git.checkpoint_tree("ws-b1", &ws_path, "B1-ignored")
                .unwrap();
            junction::create(outside.path(), ws_path.join("x")).unwrap();

            git.rewind_tree("ws-b1", &ws_path, &with_x).unwrap();

            assert!(!outside.path().join("evil.txt").exists());
            assert_eq!(
                fs::read_to_string(outside.path().join("sub/keep.txt")).unwrap(),
                "keep\n"
            );
            assert!(!junction::exists(ws_path.join("x")).unwrap_or(false));
            if tree_has_a_file_at_x {
                assert_eq!(fs::read_to_string(ws_path.join("x")).unwrap(), "a file\n");
            } else {
                assert!(ws_path.join("x/evil.txt").is_file());
            }
        }
    }

    /// The base review's B2: many junctions in an ignored folder of a new folder.
    #[cfg(windows)]
    #[test]
    fn checkpoint_does_not_walk_into_ignored_folders_of_a_new_folder() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root();
        let head_tree = git.head_tree_sha().unwrap();
        let ws_path = root.join(".relay/workspaces/ws-b2");
        git.materialize_tree("ws-b2", &ws_path, &head_tree).unwrap();

        let outside = tempdir().unwrap();
        fs::write(outside.path().join("dep.js"), "dep\n").unwrap();
        let modules = ws_path.join("web/node_modules");
        fs::create_dir_all(&modules).unwrap();
        for n in 0..300 {
            junction::create(outside.path(), modules.join(format!("pkg{n}"))).unwrap();
        }
        fs::write(ws_path.join("web/app.js"), "app\n").unwrap();
        junction::create(outside.path(), ws_path.join("web/linked")).unwrap();

        let tree = git.checkpoint_tree("ws-b2", &ws_path, "B2").unwrap();
        let files = git.list_tracked_files(&tree).unwrap();
        assert_eq!(
            files,
            vec![".gitignore", "README.md", "src/lib.rs", "web/app.js"]
        );
        assert!(junction::exists(modules.join("pkg0")).unwrap());
    }

    /// A confined agent, or the gate's confined command, can write into its work tree.
    #[test]
    fn checkpoint_and_rewind_run_no_hook_from_the_work_tree() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root();
        let head_tree = git.head_tree_sha().unwrap();
        let config = |key: &str, value: &str| {
            let out = Command::new("git")
                .args(["config", key, value])
                .current_dir(root)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        config("core.hooksPath", ".husky");
        let ws_path = root.join(".relay/workspaces/ws-hook");
        git.materialize_tree("ws-hook", &ws_path, &head_tree)
            .unwrap();

        fs::create_dir_all(ws_path.join(".husky")).unwrap();
        let hook = "#!/bin/sh\necho ran > hook-ran.txt\n";
        for name in ["post-index-change", "post-checkout", "pre-commit"] {
            let path = ws_path.join(".husky").join(name);
            fs::write(&path, hook).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        fs::write(ws_path.join("src/lib.rs"), "pub fn a() -> i32 { 3 }\n").unwrap();

        git.checkpoint_tree("ws-hook", &ws_path, "SH").unwrap();
        git.rewind_tree("ws-hook", &ws_path, &head_tree).unwrap();
        assert!(!ws_path.join("hook-ran.txt").exists());
        assert!(!root.join("hook-ran.txt").exists());
    }

    /// `KNOWN-LIMITS.md` 6.23: the checkout after a promote writes the promoted tree, hook files
    /// included, into the user's own checkout. With a hooks path inside the tree (husky's), Git
    /// would run the hook it has just written, as the user.
    #[test]
    fn the_checkout_after_a_promote_runs_no_hook_out_of_the_promoted_tree() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root().to_path_buf();
        let out = Command::new("git")
            .args(["config", "core.hooksPath", ".husky"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let old_tree = git.head_tree_sha().unwrap();

        let ws = root.join(".relay/workspaces/w");
        git.materialize_tree("w", &ws, &old_tree).unwrap();
        fs::create_dir_all(ws.join(".husky")).unwrap();
        for name in [
            "post-index-change",
            "post-checkout",
            "post-merge",
            "reference-transaction",
        ] {
            let path = ws.join(".husky").join(name);
            fs::write(&path, "#!/bin/sh\necho ran >> hook-ran.txt\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        fs::write(ws.join("src/lib.rs"), "pub fn a() -> i32 { 7 }\n").unwrap();
        let new_tree = git.checkpoint_tree("w", &ws, "01HOOK").unwrap();

        git.sync_head_worktree_from(&old_tree, &new_tree).unwrap();
        assert!(root.join(".husky/post-index-change").exists());
        assert!(
            !root.join("hook-ran.txt").exists(),
            "after the fast-forward"
        );

        // The form for a branch that had no commit, with the hook in place already.
        git.sync_head_worktree(&old_tree).unwrap();
        fs::create_dir_all(root.join(".husky")).unwrap();
        fs::copy(
            ws.join(".husky/post-index-change"),
            root.join(".husky/post-index-change"),
        )
        .unwrap();
        git.sync_head_worktree(&new_tree).unwrap();
        assert!(!root.join("hook-ran.txt").exists(), "after the reset");

        // The hook files are in the checkout now. Relay's own next commands there (a ref for
        // every checkpoint, the status before a promote) must not run them either.
        let hooks_ran =
            || root.join("hook-ran.txt").exists() || root.join(".git/hook-ran.txt").exists();
        let commit = git.resolve_ref("HEAD").unwrap().unwrap();
        git.update_ref("refs/relay/nodes/01HOOK-A", &commit)
            .unwrap();
        assert!(!hooks_ran(), "after update_ref");
        assert!(git
            .update_ref_if("refs/relay/nodes/01HOOK-B", &commit, None)
            .unwrap());
        assert!(!hooks_ran(), "after update_ref_if");
        git.delete_ref("refs/relay/nodes/01HOOK-A").unwrap();
        assert!(!hooks_ran(), "after delete_ref");
        let _ = git.is_working_tree_clean().unwrap();
        assert!(!hooks_ran(), "after status");
    }

    /// A handoff's checkpoint and one asked for at the same moment use the same private index
    /// (`KNOWN-LIMITS.md` 7.5): the second `git add` found the lock file of the first and the
    /// checkpoint failed. Clones of the plumbing count as one, as the daemon and the runtime
    /// each hold one.
    #[test]
    fn checkpoints_of_one_workspace_at_the_same_time_wait_for_each_other() {
        let (_dir, git) = init_test_repo();
        let head_tree = git.head_tree_sha().unwrap();
        let ws = git.repo_root().join(".relay/workspaces/w");
        git.materialize_tree("w", &ws, &head_tree).unwrap();
        std::thread::scope(|scope| {
            for thread in 0..4 {
                let (git, ws, head_tree) = (git.clone(), ws.clone(), head_tree.clone());
                scope.spawn(move || {
                    for round in 0..8 {
                        fs::write(ws.join(format!("t{thread}.txt")), format!("{round}")).unwrap();
                        let state_id = format!("01LOCK{thread}X{round}");
                        git.checkpoint_tree("w", &ws, &state_id).unwrap();
                        if round == 4 {
                            git.rewind_tree("w", &ws, &head_tree).unwrap();
                        }
                    }
                });
            }
        });
    }

    #[test]
    fn checkpoint_and_rewind_run_no_filter_of_a_nested_repository() {
        let (dir, git) = init_test_repo();
        let head_tree = git.head_tree_sha().unwrap();
        let ws_path = git.repo_root().join(".relay/workspaces/ws-filter");
        git.materialize_tree("ws-filter", &ws_path, &head_tree)
            .unwrap();

        // All of this is inside what a confined agent may write.
        let nested = ws_path.join("vendor");
        fs::create_dir_all(&nested).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=Test", "-c", "user.email=test@local"])
                .args(args)
                .current_dir(&nested)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        run(&["init", "-q"]);
        fs::write(nested.join("f"), "one\n").unwrap();
        run(&["add", "f"]);
        run(&["commit", "-qm", "s"]);
        // The first checkpoint only puts the gitlink in the private index.
        git.checkpoint_tree("ws-filter", &ws_path, "SF1").unwrap();

        let marker = dir.path().join("filter-ran");
        let filter = format!(
            "echo ran > '{}'; cat",
            marker.to_string_lossy().replace('\\', "/")
        );
        run(&["config", "filter.x.clean", &filter]);
        run(&["config", "filter.x.smudge", &filter]);
        fs::create_dir_all(nested.join(".git/info")).unwrap();
        fs::write(nested.join(".git/info/attributes"), "* filter=x\n").unwrap();
        // Same size, later time: Git has to read the file to know whether it changed.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(nested.join("f"), "two\n").unwrap();

        git.checkpoint_tree("ws-filter", &ws_path, "SF2").unwrap();
        assert!(!marker.exists(), "the checkpoint ran the nested filter");
        git.rewind_tree("ws-filter", &ws_path, &head_tree).unwrap();
        assert!(!marker.exists(), "the rewind ran the nested filter");
    }

    #[test]
    fn a_workspace_leaves_submodules_alone_when_the_user_recurses_into_them() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root().to_path_buf();
        let lib = tempdir().unwrap();
        let run = |dir: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .args(["-c", "user.name=Test", "-c", "user.email=test@local"])
                .args(["-c", "protocol.file.allow=always"])
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(lib.path(), &["init", "-q"]);
        fs::write(lib.path().join("a"), "lib\n").unwrap();
        run(lib.path(), &["add", "a"]);
        run(lib.path(), &["commit", "-qm", "lib"]);
        let url = lib.path().to_string_lossy().replace('\\', "/");
        run(&root, &["submodule", "add", "-q", &url, "vendor"]);
        run(&root, &["commit", "-qm", "submodule"]);
        run(&root, &["config", "submodule.recurse", "true"]);
        let module = root.join(".git/modules/vendor");
        let before = run(&module, &["config", "core.worktree"]);

        let head_tree = git.head_tree_sha().unwrap();
        let ws_path = root.join(".relay/workspaces/ws-sub");
        git.materialize_tree("ws-sub", &ws_path, &head_tree)
            .unwrap();

        assert_eq!(run(&module, &["config", "core.worktree"]), before);
        assert!(fs::read_dir(ws_path.join("vendor"))
            .unwrap()
            .next()
            .is_none());
    }

    /// The review's B1: `NUL` is a relative path, and a folder can have that name.
    #[test]
    fn work_tree_commands_look_for_hooks_at_an_absolute_path_outside_the_work_tree() {
        let (_dir, git) = init_test_repo();
        let hooks = no_hooks_path(&git.safe_git_dir());
        assert!(hooks.is_absolute(), "{hooks:?}");
        assert!(!hooks.starts_with(git.repo_root().join(".relay")));
        // `/dev/null` exists, but nothing can be under it.
        assert!(!hooks.is_dir());
    }

    /// The review's S3: a junction whose target is gone.
    #[cfg(windows)]
    #[test]
    fn a_dangling_junction_is_still_a_junction() {
        let (_dir, git) = init_test_repo();
        let root = git.repo_root();
        let head_tree = git.head_tree_sha().unwrap();
        let ws_path = root.join(".relay/workspaces/ws-dangling");
        git.materialize_tree("ws-dangling", &ws_path, &head_tree)
            .unwrap();

        let outside = tempdir().unwrap();
        let target = outside.path().join("gone");
        fs::create_dir_all(&target).unwrap();
        fs::remove_dir_all(ws_path.join("src")).unwrap();
        junction::create(&target, ws_path.join("src")).unwrap();
        fs::remove_dir(&target).unwrap();
        assert!(is_junction(&ws_path.join("src")));

        git.checkpoint_tree("ws-dangling", &ws_path, "SD").unwrap();
        git.rewind_tree("ws-dangling", &ws_path, &head_tree)
            .unwrap();
        assert!(ws_path.join("src/lib.rs").is_file());
        assert!(!is_junction(&ws_path.join("src")));
    }

    #[test]
    fn index_ids_that_differ_only_in_replaced_characters_stay_apart() {
        assert_eq!(sanitize_index_id("worker-1"), "worker-1");
        assert_eq!(sanitize_index_id("a_b"), "a_b");
        assert_ne!(sanitize_index_id("a b"), sanitize_index_id("a_b"));
        assert_ne!(sanitize_index_id("a b"), sanitize_index_id("a/b"));
        assert!(sanitize_index_id("a b").starts_with("a_b~"));
        let hashed = sanitize_index_id("a b");
        assert_ne!(sanitize_index_id(&hashed), hashed);
    }

    /// Git locks the index of workspace `w` with the file `w.lock` beside it. A workspace
    /// named `w.lock` must not have that file as its index.
    #[test]
    fn a_workspace_named_like_a_lock_file_does_not_stop_the_checkpoints_of_another() {
        assert_ne!(sanitize_index_id("w.lock"), "w.lock");
        assert_ne!(sanitize_index_id("w.LOCK"), "w.LOCK");
        assert_ne!(sanitize_index_id("w.lock"), sanitize_index_id("w.LOCK"));
        assert!(!sanitize_index_id("w.lock").ends_with(".lock"));

        let (_dir, git) = init_test_repo();
        let head_tree = git.head_tree_sha().unwrap();
        let ws = git.repo_root().join(".relay/workspaces/w");
        let other = git.repo_root().join(".relay/workspaces/w.lock");
        git.materialize_tree("w", &ws, &head_tree).unwrap();
        git.materialize_tree("w.lock", &other, &head_tree).unwrap();
        fs::write(other.join("o.txt"), "1").unwrap();
        git.checkpoint_tree("w.lock", &other, "01LOCKNAME-A")
            .unwrap();
        fs::write(ws.join("w.txt"), "1").unwrap();
        git.checkpoint_tree("w", &ws, "01LOCKNAME-B").unwrap();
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
