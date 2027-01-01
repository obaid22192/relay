use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::runtime::ComputeEvent;
use crate::semantic::SemanticAlert;
use crate::types::{
    AgentMessage, ChangedEntry, ComputeProfile, GateRunOutcome, GateStatus, HandoffBrief,
    MergeTreeOutcome, PromoteRequest, PromoteResult, RelayConfig, SemanticLease, StateNode,
    VerificationRunRecord, VerificationState, WorkspaceDriverKind, WorkspaceEnv, WorkspaceRecord,
};

pub const RELAY_DIR: &str = ".relay";
pub const RELAY_DB_FILE: &str = "relay.db";
pub const RELAY_CONFIG_FILE: &str = "relay.toml";
pub const DAEMON_LOCK_FILE: &str = "daemon.json";
/// The log of a `rlyd` that `rly up` started in the background, in `.relay/`.
pub const DAEMON_LOG_FILE: &str = "rlyd.log";
pub const WORKSPACES_SUBDIR: &str = "workspaces";
pub const SHADOW_SUBDIR: &str = "shadow";
pub const INDEXES_SUBDIR: &str = "indexes";
pub const TEAMS_SUBDIR: &str = "teams";
pub const RUNTIME_SUBDIR: &str = "runtime";
pub const SHADOW_MAIN_REF: &str = "refs/relay/shadow/main";
/// `daemon_state` namespace: key = workspace id (an agent may have several workspaces in
/// self-heal at once), value = `SelfHealStatus` JSON.
pub const DAEMON_NS_SELF_HEAL: &str = "self_heal";
/// `daemon_state` namespace: key = workspace id, value = the open self-heal prompt record.
pub const DAEMON_NS_OPEN_PROMPTS: &str = "open_prompts";
/// `daemon_state` namespace: key = `<workspace_id>\n<file_path>`, value = release marker.
pub const DAEMON_NS_RELEASED_FILES: &str = "released_files";
/// `daemon_state` namespace: key = agent id, value = the persisted `AgentTelemetry` JSON
/// (billing totals, cost and counters that continue across a daemon restart).
pub const DAEMON_NS_TELEMETRY: &str = "agent_telemetry";
/// `daemon_state` namespace: the journal of the gate run in progress (ids of the states
/// queued before the run), so verdicts not yet acted on are picked up at the next start.
pub const DAEMON_NS_GATE_RUN: &str = "gate_run";
pub const NODES_REF_PREFIX: &str = "refs/relay/nodes/";

/// Transactional SQLite WAL metadata & DAG store (`.relay/relay.db`).
pub trait StateStore: Send + Sync {
    fn insert_workspace(&self, ws: &WorkspaceRecord) -> Result<()>;
    fn get_workspace(&self, id_or_name: &str) -> Result<Option<WorkspaceRecord>>;
    fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>>;
    fn update_workspace_head(&self, workspace_id: &str, head_state_id: Option<&str>) -> Result<()>;
    fn update_workspace_compute(&self, workspace_id: &str, compute: &ComputeProfile) -> Result<()>;
    /// Set the tree a workspace's work is measured against (`WorkspaceRecord::base_tree_sha`),
    /// after `rly ws sync` brought a branch's commits in. The default is an error, for the
    /// stand-ins in tests that never ask.
    fn update_workspace_base(&self, workspace_id: &str, _base_tree_sha: &str) -> Result<()> {
        Err(crate::error::RlyError::InvalidArgument(format!(
            "update_workspace_base is not implemented for this store (workspace {workspace_id})"
        )))
    }
    fn next_port_offset(&self, base: u16, step: u16) -> Result<u16>;

    fn insert_state_node(&self, node: &StateNode) -> Result<()>;
    /// Record `node` as the next state of its workspace, in one step: its parent becomes the
    /// head the workspace has at that moment (whatever `node.parents` says), and the
    /// workspace's head becomes `node`. Returns the node as stored. Use this for every
    /// checkpoint: reading the head, inserting and moving the head as three calls lets a
    /// second checkpoint of the same workspace take the same parent, and the history then
    /// loses one of the two.
    ///
    /// The default does the three calls one after another, for stores in tests; the SQLite
    /// store does them in one transaction.
    fn append_state_node(&self, node: &StateNode) -> Result<StateNode> {
        let workspace = self
            .get_workspace(&node.workspace_id)?
            .ok_or_else(|| crate::error::RlyError::WorkspaceNotFound(node.workspace_id.clone()))?;
        let mut node = node.clone();
        node.parents = workspace.head_state_id.into_iter().collect();
        self.insert_state_node(&node)?;
        self.update_workspace_head(&workspace.id, Some(&node.id))?;
        Ok(node)
    }
    fn get_state_node(&self, id_or_prefix: &str) -> Result<Option<StateNode>>;
    fn list_state_nodes(&self, workspace_id: Option<&str>) -> Result<Vec<StateNode>>;
    fn list_ready_queue(&self) -> Result<Vec<StateNode>>;
    fn update_state_verification(&self, state_id: &str, state: &VerificationState) -> Result<()>;

    fn record_verification_run(&self, run: &VerificationRunRecord) -> Result<()>;
    fn list_verification_runs(&self, state_id: Option<&str>) -> Result<Vec<VerificationRunRecord>>;

    fn insert_handoff_brief(&self, brief: &HandoffBrief) -> Result<()>;
    fn get_handoff_brief(&self, id: &str) -> Result<Option<HandoffBrief>>;
    fn list_handoff_briefs(&self, agent_id: Option<&str>) -> Result<Vec<HandoffBrief>>;

    fn insert_message(&self, msg: &AgentMessage) -> Result<()>;
    fn list_messages(&self, channel: Option<&str>) -> Result<Vec<AgentMessage>>;
    fn list_messages_since(
        &self,
        channel: Option<&str>,
        since_id: Option<&str>,
    ) -> Result<Vec<AgentMessage>>;
    fn list_pinned_decisions(&self) -> Result<Vec<AgentMessage>>;

    fn insert_compute_event(&self, event: &ComputeEvent) -> Result<()>;
    fn list_compute_events(&self, agent_id: Option<&str>) -> Result<Vec<ComputeEvent>>;

    fn upsert_semantic_lease(&self, lease: &SemanticLease) -> Result<()>;
    fn list_semantic_leases(&self) -> Result<Vec<SemanticLease>>;
    /// Atomically replace every lease held by `workspace_id` on `file_path` with `leases`
    /// (an empty slice releases the file).
    fn replace_semantic_leases(
        &self,
        workspace_id: &str,
        file_path: &str,
        leases: &[SemanticLease],
    ) -> Result<()>;
    /// Delete leases held by `workspace_id` (optionally only those on `file_path`).
    /// Returns the number of leases released.
    fn delete_semantic_leases(&self, workspace_id: &str, file_path: Option<&str>) -> Result<usize>;

    fn insert_semantic_alert(&self, alert: &SemanticAlert) -> Result<()>;
    /// List alerts in delivery order, optionally only those delivered to `target_agent_id`
    /// and/or strictly after alert `since_id`.
    fn list_semantic_alerts(
        &self,
        target_agent_id: Option<&str>,
        since_id: Option<&str>,
    ) -> Result<Vec<SemanticAlert>>;

    /// Durable daemon state (schema v4): a namespaced key → JSON value store that `rlyd` uses
    /// for state that must survive a restart (see the `DAEMON_NS_*` constants).
    /// Default implementations are no-ops for in-memory test doubles.
    fn put_daemon_state(&self, _namespace: &str, _key: &str, _value_json: &str) -> Result<()> {
        Ok(())
    }
    fn get_daemon_state(&self, _namespace: &str, _key: &str) -> Result<Option<String>> {
        Ok(None)
    }
    /// All `(key, value_json)` pairs of `namespace`, ordered by key.
    fn list_daemon_state(&self, _namespace: &str) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }
    /// Delete one key, or the whole namespace when `key` is `None`. Returns rows deleted.
    fn delete_daemon_state(&self, _namespace: &str, _key: Option<&str>) -> Result<usize> {
        Ok(0)
    }

    fn get_meta(&self, key: &str) -> Result<Option<String>>;
    fn set_meta(&self, key: &str, value: &str) -> Result<()>;
}

/// Hidden Git plumbing operations over `.git/objects` and `refs/relay/*`.
///
/// Implementations MUST NEVER pollute canonical `git status`, `git branch`, or `git log`
/// prior to `rly promote`.
pub trait GitPlumbing: Send + Sync {
    fn repo_root(&self) -> &Path;
    fn head_commit_sha(&self) -> Result<String>;
    fn head_tree_sha(&self) -> Result<String>;
    fn current_branch(&self) -> Result<String>;
    fn is_working_tree_clean(&self) -> Result<bool>;

    fn resolve_ref(&self, ref_name: &str) -> Result<Option<String>>;
    fn update_ref(&self, ref_name: &str, object_sha: &str) -> Result<()>;
    /// Compare-and-swap ref update: point `ref_name` at `new_sha` only if it currently
    /// resolves to `expected_old` (`None` = the ref must not exist yet). Returns `Ok(false)`
    /// and changes nothing when the ref holds another value.
    ///
    /// The default implementation is a non-atomic check-then-write for in-memory test
    /// doubles; `GitCliPlumbing` lets Git do the comparison under its ref lock.
    fn update_ref_if(
        &self,
        ref_name: &str,
        new_sha: &str,
        expected_old: Option<&str>,
    ) -> Result<bool> {
        if self.resolve_ref(ref_name)?.as_deref() != expected_old {
            return Ok(false);
        }
        self.update_ref(ref_name, new_sha)?;
        Ok(true)
    }
    fn delete_ref(&self, ref_name: &str) -> Result<()>;
    fn list_tracked_files(&self, tree_sha: &str) -> Result<Vec<String>>;

    /// Every path that differs between two trees, with its mode and object id on both sides
    /// (`git diff-tree -r --raw`, renames not followed). A change of mode alone is listed: a
    /// regular file turned into a link with the same bytes has the same id and another mode.
    /// The default is an error, for the stand-ins in tests that never ask.
    fn changed_entries(&self, _old_tree: &str, _new_tree: &str) -> Result<Vec<ChangedEntry>> {
        Err(crate::error::RlyError::InvalidArgument(
            "changed_entries is not implemented for this Git stand-in".to_string(),
        ))
    }

    /// Read the UTF-8 (lossy) content of `file_path` (forward slashes, tree-relative) as
    /// stored in `tree_sha`. Returns `Ok(None)` when the path does not exist in the tree.
    /// Blob content is returned verbatim (typically LF line endings).
    fn read_tree_file(&self, _tree_sha: &str, _file_path: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// Snapshot `work_tree` using a private `GIT_INDEX_FILE` under `.relay/indexes/<workspace_id>`,
    /// write the tree object, pin `refs/relay/nodes/<state_id>`, and return the tree SHA.
    fn checkpoint_tree(
        &self,
        workspace_id: &str,
        work_tree: &Path,
        state_id: &str,
    ) -> Result<String>;

    /// What the last [`Self::checkpoint_tree`] of `workspace_id` left out of the snapshot, one
    /// sentence each, if that is not what the checkpoint before it had left out already
    /// (`KNOWN-LIMITS.md` 6.14). Asking takes them: the next call has none.
    fn checkpoint_left_out(&self, _workspace_id: &str) -> Vec<String> {
        Vec::new()
    }

    /// Restore tracked files in `work_tree` to `tree_sha` using a private index without
    /// disturbing ignored dependency or build caches.
    fn rewind_tree(&self, workspace_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()>;

    /// Materialize `tree_sha` into `work_tree` using a private index keyed by `index_id`.
    fn materialize_tree(&self, index_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()>;

    /// Fill the private index `index_id` with `tree_sha` for a `work_tree` whose files were
    /// put there by copying, not by Git. Without it the first checkpoint has nothing to
    /// compare with, and with `core.autocrlf=true` it stores a file that was committed with
    /// CRLF as LF although nobody edited it (`KNOWN-LIMITS.md` 1.3).
    fn load_index(&self, _index_id: &str, _work_tree: &Path, _tree_sha: &str) -> Result<()> {
        Ok(())
    }

    /// Compute an in-memory 3-way merge of `ours_tree` and `theirs_tree` relative to `base_tree`.
    /// Note: Git 2.44's `git merge-tree --write-tree --merge-base=<base>` requires commit SHAs,
    /// so implementations wrap raw tree SHAs in ephemeral commits via `git commit-tree`.
    fn merge_trees_in_memory(
        &self,
        base_tree: &str,
        ours_tree: &str,
        theirs_tree: &str,
    ) -> Result<MergeTreeOutcome>;

    /// The same merge, for writing into a workspace (`rly ws sync`): the merged tree also when
    /// the two sides conflict, and the files that conflict. In that tree a conflicting text
    /// file holds both versions between conflict markers, and a file Git cannot merge by lines
    /// is the `ours` version.
    fn merge_trees_with_markers(
        &self,
        base_tree: &str,
        ours_tree: &str,
        theirs_tree: &str,
    ) -> Result<(String, Vec<String>)> {
        match self.merge_trees_in_memory(base_tree, ours_tree, theirs_tree)? {
            MergeTreeOutcome::Clean { tree_sha } => Ok((tree_sha, Vec::new())),
            MergeTreeOutcome::Conflict {
                conflicts,
                raw_output,
            } => {
                // `git merge-tree --write-tree` prints the tree it wrote first.
                let tree = raw_output.lines().next().unwrap_or_default().trim();
                let is_object_id =
                    matches!(tree.len(), 40 | 64) && tree.chars().all(|c| c.is_ascii_hexdigit());
                if !is_object_id {
                    return Err(crate::error::RlyError::InvalidArgument(format!(
                        "the merge did not name the tree it wrote: {tree}"
                    )));
                }
                let mut files: Vec<String> = conflicts.into_iter().map(|c| c.file_path).collect();
                files.sort();
                files.dedup();
                Ok((tree.to_string(), files))
            }
        }
    }

    /// Create a canonical Git commit object pointing at `tree_sha` with the given `parents` and `message`.
    fn commit_tree(&self, tree_sha: &str, parents: &[String], message: &str) -> Result<String>;

    /// Sync the canonical repository index & working tree to `tree_sha` after promoting
    /// onto the currently checked-out branch.
    fn sync_head_worktree(&self, tree_sha: &str) -> Result<()>;

    /// Move the canonical index and working tree from `old_tree` (what the checked-out branch
    /// held before a promote) to `new_tree`, like a fast-forward: files that do not differ
    /// between the two trees are left alone, local edits included. If a file that does differ
    /// was changed in the working tree or the index in the meantime, this fails and changes
    /// nothing, instead of overwriting the edit as [`GitPlumbing::sync_head_worktree`] would.
    ///
    /// The default implementation falls back to `sync_head_worktree` for test doubles.
    fn sync_head_worktree_from(&self, _old_tree: &str, new_tree: &str) -> Result<()> {
        self.sync_head_worktree(new_tree)
    }
}

/// Cross-platform workspace materializer & isolation guard driver.
pub trait WorkspaceDriver: Send + Sync {
    fn kind(&self) -> WorkspaceDriverKind;

    /// Materialize tracked files for `tree_sha` into `workspace_path`, copy configured
    /// ignored files (`copy_ignored`), and create configured dependency links.
    fn materialize(
        &self,
        repo_root: &Path,
        workspace_path: &Path,
        tree_sha: &str,
        git: &dyn GitPlumbing,
        config: &RelayConfig,
    ) -> Result<()>;

    /// Link a dependency directory (e.g., `node_modules`, `.venv`) using non-Admin NTFS
    /// Directory Junctions on Windows and symlinks on Unix.
    fn link_dependency(&self, source_dir: &Path, target_dir: &Path) -> Result<()>;

    /// Copy configured gitignored files (e.g., `.env`, `.env.local`) into `workspace_path`.
    fn copy_ignored_files(
        &self,
        repo_root: &Path,
        workspace_path: &Path,
        patterns: &[String],
    ) -> Result<Vec<PathBuf>>;

    /// Build deterministic workspace isolation env vars (`RLY_WORKSPACE_ID`, `RLY_PORT_OFFSET`,
    /// and shared cache env vars).
    fn build_env(&self, workspace: &WorkspaceRecord, config: &RelayConfig) -> WorkspaceEnv;
}

/// Sequential Speculative Shadow Merge Queue ("The Gate").
pub trait ShadowGate: Send + Sync {
    fn ensure_shadow_workspace(&self) -> Result<PathBuf>;
    fn status(&self) -> Result<GateStatus>;
    fn run_queue(&self) -> Result<GateRunOutcome>;
}

/// Git Projection Compiler (`rly promote`) with provenance trailers.
pub trait PromoteCompiler: Send + Sync {
    fn promote(&self, req: &PromoteRequest) -> Result<PromoteResult>;
}
