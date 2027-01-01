use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rly_core::{
    AgentMessage, AgentRole, ChangedEntry, ComputeEvent, ComputeProfile, ConflictDetail,
    EffortLevel, GitPlumbing, HandoffBrief, MergeTreeOutcome, PromoteCompiler, PromoteRequest,
    RelayConfig, Result, RlyError, SemanticLease, ShadowGate, StateNode, StateStore,
    VerificationReport, VerificationRunRecord, VerificationState, WorkspaceDriverKind,
    WorkspaceRecord, WorkspaceStatus, WorkspaceSyncRequest, WorkspaceSyncResponse,
    CHANNEL_TEAM_DECISIONS, SHADOW_MAIN_REF,
};
use tempfile::TempDir;

use crate::{
    default_promote_branch, shadow_lock, sync_checkout_again, sync_workspace, CheckoutRetry,
    ShadowGateEngine, GATE_EVENTS_CHANNEL, PROMOTED_STATE_IDS_META_KEY, SHADOW_INDEX_ID,
};

// ---------------------------------------------------------------------------
// Mock StateStore
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MockStoreInner {
    workspaces: HashMap<String, WorkspaceRecord>,
    nodes: HashMap<String, StateNode>,
    verification_runs: Vec<VerificationRunRecord>,
    messages: Vec<AgentMessage>,
    handoffs: Vec<HandoffBrief>,
    compute_events: Vec<ComputeEvent>,
    leases: Vec<SemanticLease>,
    meta: HashMap<String, String>,
    port_counter: u16,
}

#[derive(Default)]
pub(crate) struct MockStateStore {
    inner: Mutex<MockStoreInner>,
}

impl MockStateStore {
    fn new() -> Self {
        Self::default()
    }
}

impl StateStore for MockStateStore {
    fn insert_workspace(&self, ws: &WorkspaceRecord) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.workspaces.insert(ws.id.clone(), ws.clone());
        Ok(())
    }

    fn get_workspace(&self, id_or_name: &str) -> Result<Option<WorkspaceRecord>> {
        let g = self.inner.lock().unwrap();
        if let Some(ws) = g.workspaces.get(id_or_name) {
            return Ok(Some(ws.clone()));
        }
        Ok(g.workspaces
            .values()
            .find(|w| w.name == id_or_name)
            .cloned())
    }

    fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>> {
        let g = self.inner.lock().unwrap();
        Ok(g.workspaces.values().cloned().collect())
    }

    fn update_workspace_head(&self, workspace_id: &str, head_state_id: Option<&str>) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        if let Some(ws) = g.workspaces.get_mut(workspace_id) {
            ws.head_state_id = head_state_id.map(str::to_string);
            Ok(())
        } else {
            Err(RlyError::WorkspaceNotFound(workspace_id.to_string()))
        }
    }

    fn update_workspace_compute(&self, workspace_id: &str, compute: &ComputeProfile) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        if let Some(ws) = g.workspaces.get_mut(workspace_id) {
            ws.compute = compute.clone();
            Ok(())
        } else {
            Err(RlyError::WorkspaceNotFound(workspace_id.to_string()))
        }
    }

    fn next_port_offset(&self, base: u16, step: u16) -> Result<u16> {
        let mut g = self.inner.lock().unwrap();
        let next = base + g.port_counter * step;
        g.port_counter += 1;
        Ok(next)
    }

    fn insert_state_node(&self, node: &StateNode) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.nodes.insert(node.id.clone(), node.clone());
        Ok(())
    }

    fn get_state_node(&self, id_or_prefix: &str) -> Result<Option<StateNode>> {
        let g = self.inner.lock().unwrap();
        if let Some(node) = g.nodes.get(id_or_prefix) {
            return Ok(Some(node.clone()));
        }
        let matches: Vec<StateNode> = g
            .nodes
            .values()
            .filter(|n| n.id.starts_with(id_or_prefix))
            .cloned()
            .collect();
        match matches.len() {
            0 => Ok(None),
            1 => Ok(Some(matches.into_iter().next().unwrap())),
            _ => Err(rly_core::ambiguous_state_node(
                id_or_prefix,
                matches.iter().map(|node| node.id.as_str()),
            )),
        }
    }

    fn list_state_nodes(&self, workspace_id: Option<&str>) -> Result<Vec<StateNode>> {
        let g = self.inner.lock().unwrap();
        Ok(g.nodes
            .values()
            .filter(|n| workspace_id.is_none_or(|ws| n.workspace_id == ws))
            .cloned()
            .collect())
    }

    fn list_ready_queue(&self) -> Result<Vec<StateNode>> {
        let g = self.inner.lock().unwrap();
        // Deliberately return in arbitrary HashMap order to prove ShadowGateEngine sorts deterministically.
        Ok(g.nodes
            .values()
            .filter(|n| n.ready_for_gate && n.verification.is_pending_gate())
            .cloned()
            .collect())
    }

    fn update_state_verification(&self, state_id: &str, state: &VerificationState) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        if let Some(node) = g.nodes.get_mut(state_id) {
            node.verification = state.clone();
            Ok(())
        } else {
            Err(RlyError::StateNodeNotFound(state_id.to_string()))
        }
    }

    fn record_verification_run(&self, run: &VerificationRunRecord) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.verification_runs.push(run.clone());
        Ok(())
    }

    fn list_verification_runs(&self, state_id: Option<&str>) -> Result<Vec<VerificationRunRecord>> {
        let g = self.inner.lock().unwrap();
        Ok(g.verification_runs
            .iter()
            .filter(|r| state_id.is_none_or(|id| r.state_node_id == id))
            .cloned()
            .collect())
    }

    fn insert_handoff_brief(&self, brief: &HandoffBrief) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.handoffs.push(brief.clone());
        Ok(())
    }

    fn get_handoff_brief(&self, id: &str) -> Result<Option<HandoffBrief>> {
        let g = self.inner.lock().unwrap();
        Ok(g.handoffs.iter().find(|h| h.id == id).cloned())
    }

    fn list_handoff_briefs(&self, agent_id: Option<&str>) -> Result<Vec<HandoffBrief>> {
        let g = self.inner.lock().unwrap();
        Ok(g.handoffs
            .iter()
            .filter(|h| agent_id.is_none_or(|a| h.agent_id == a))
            .cloned()
            .collect())
    }

    fn insert_message(&self, msg: &AgentMessage) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.messages.push(msg.clone());
        Ok(())
    }

    fn list_messages(&self, channel: Option<&str>) -> Result<Vec<AgentMessage>> {
        self.list_messages_since(channel, None)
    }

    fn list_messages_since(
        &self,
        channel: Option<&str>,
        since_id: Option<&str>,
    ) -> Result<Vec<AgentMessage>> {
        let g = self.inner.lock().unwrap();
        Ok(g.messages
            .iter()
            .filter(|m| channel.is_none_or(|ch| m.channel == ch))
            .filter(|m| since_id.is_none_or(|since| m.id.as_str() > since))
            .cloned()
            .collect())
    }

    fn list_pinned_decisions(&self) -> Result<Vec<AgentMessage>> {
        let g = self.inner.lock().unwrap();
        Ok(g.messages
            .iter()
            .filter(|m| m.pinned || m.channel == CHANNEL_TEAM_DECISIONS)
            .cloned()
            .collect())
    }

    fn insert_compute_event(&self, event: &ComputeEvent) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.compute_events.push(event.clone());
        Ok(())
    }

    fn list_compute_events(&self, agent_id: Option<&str>) -> Result<Vec<ComputeEvent>> {
        let g = self.inner.lock().unwrap();
        Ok(g.compute_events
            .iter()
            .filter(|e| agent_id.is_none_or(|a| e.agent_id == a))
            .cloned()
            .collect())
    }

    fn upsert_semantic_lease(&self, lease: &SemanticLease) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.leases.push(lease.clone());
        Ok(())
    }

    fn list_semantic_leases(&self) -> Result<Vec<SemanticLease>> {
        let g = self.inner.lock().unwrap();
        Ok(g.leases.clone())
    }

    fn replace_semantic_leases(
        &self,
        workspace_id: &str,
        file_path: &str,
        leases: &[SemanticLease],
    ) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.leases
            .retain(|l| !(l.workspace_id == workspace_id && l.file_path == file_path));
        g.leases.extend(leases.iter().cloned());
        Ok(())
    }

    fn delete_semantic_leases(&self, workspace_id: &str, file_path: Option<&str>) -> Result<usize> {
        let mut g = self.inner.lock().unwrap();
        let before = g.leases.len();
        g.leases.retain(|l| {
            !(l.workspace_id == workspace_id && file_path.is_none_or(|f| l.file_path == f))
        });
        Ok(before - g.leases.len())
    }

    fn insert_semantic_alert(&self, _alert: &rly_core::SemanticAlert) -> Result<()> {
        Ok(())
    }

    fn list_semantic_alerts(
        &self,
        _target_agent_id: Option<&str>,
        _since_id: Option<&str>,
    ) -> Result<Vec<rly_core::SemanticAlert>> {
        Ok(Vec::new())
    }

    fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let g = self.inner.lock().unwrap();
        Ok(g.meta.get(key).cloned())
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.meta.insert(key.to_string(), value.to_string());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Mock GitPlumbing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedCommit {
    sha: String,
    tree_sha: String,
    parents: Vec<String>,
    message: String,
}

#[derive(Debug, Clone)]
struct MergeCall {
    base: String,
    ours: String,
    theirs: String,
}

#[derive(Debug, Clone)]
struct MaterializeCall {
    index_id: String,
    work_tree: PathBuf,
    tree_sha: String,
}

struct MockGitInner {
    head_commit: String,
    head_tree: String,
    current_branch: String,
    working_tree_clean: bool,
    refs: HashMap<String, String>,
    /// Virtual files written into `work_tree` when `materialize_tree` runs for a given `tree_sha`.
    /// Simulates tracked file updates while preserving untracked/ignored files.
    tree_files: HashMap<String, HashMap<String, String>>,
    /// Deterministic merge outcomes keyed by `(base, ours, theirs)`.
    /// If not explicitly registered, synthesizes `Clean { tree_sha: "merged_<ours>+<theirs>" }`.
    merge_rules: HashMap<(String, String, String), MergeTreeOutcome>,
    /// Optional forced merge errors keyed by `theirs` tree SHA.
    merge_errors: HashMap<String, String>,
    merge_calls: Vec<MergeCall>,
    materialize_calls: Vec<MaterializeCall>,
    commits: Vec<RecordedCommit>,
    synced_trees: Vec<String>,
    merge_delay_ms: u64,
}

struct MockGitPlumbing {
    repo_root: PathBuf,
    inner: Mutex<MockGitInner>,
    active_merges: AtomicUsize,
    max_concurrent_merges: AtomicUsize,
}

impl MockGitPlumbing {
    fn new(repo_root: PathBuf) -> Self {
        let mut refs = HashMap::new();
        refs.insert("refs/heads/main".to_string(), "commit_head_0".to_string());

        Self {
            repo_root,
            inner: Mutex::new(MockGitInner {
                head_commit: "commit_head_0".to_string(),
                head_tree: "tree_head_0".to_string(),
                current_branch: "main".to_string(),
                working_tree_clean: true,
                refs,
                tree_files: HashMap::new(),
                merge_rules: HashMap::new(),
                merge_errors: HashMap::new(),
                merge_calls: Vec::new(),
                materialize_calls: Vec::new(),
                commits: Vec::new(),
                synced_trees: Vec::new(),
                merge_delay_ms: 0,
            }),
            active_merges: AtomicUsize::new(0),
            max_concurrent_merges: AtomicUsize::new(0),
        }
    }

    fn set_tree_file(&self, tree_sha: &str, rel_path: &str, content: &str) {
        let mut g = self.inner.lock().unwrap();
        g.tree_files
            .entry(tree_sha.to_string())
            .or_default()
            .insert(rel_path.to_string(), content.to_string());
    }

    fn add_merge_rule(&self, base: &str, ours: &str, theirs: &str, outcome: MergeTreeOutcome) {
        let mut g = self.inner.lock().unwrap();
        g.merge_rules.insert(
            (base.to_string(), ours.to_string(), theirs.to_string()),
            outcome,
        );
    }

    fn set_merge_error(&self, theirs: &str, message: Option<&str>) {
        let mut g = self.inner.lock().unwrap();
        match message {
            Some(msg) => {
                g.merge_errors.insert(theirs.to_string(), msg.to_string());
            }
            None => {
                g.merge_errors.remove(theirs);
            }
        }
    }

    fn set_head(&self, commit_sha: &str, tree_sha: &str) {
        let mut g = self.inner.lock().unwrap();
        g.head_commit = commit_sha.to_string();
        g.head_tree = tree_sha.to_string();
        let branch_ref = format!("refs/heads/{}", g.current_branch);
        g.refs.insert(branch_ref, commit_sha.to_string());
    }

    fn set_working_tree_clean(&self, clean: bool) {
        self.inner.lock().unwrap().working_tree_clean = clean;
    }

    fn set_merge_delay_ms(&self, delay_ms: u64) {
        self.inner.lock().unwrap().merge_delay_ms = delay_ms;
    }

    fn merge_calls(&self) -> Vec<MergeCall> {
        self.inner.lock().unwrap().merge_calls.clone()
    }

    fn materialize_calls(&self) -> Vec<MaterializeCall> {
        self.inner.lock().unwrap().materialize_calls.clone()
    }

    fn commits(&self) -> Vec<RecordedCommit> {
        self.inner.lock().unwrap().commits.clone()
    }

    fn synced_trees(&self) -> Vec<String> {
        self.inner.lock().unwrap().synced_trees.clone()
    }
}

impl GitPlumbing for MockGitPlumbing {
    fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    fn head_commit_sha(&self) -> Result<String> {
        Ok(self.inner.lock().unwrap().head_commit.clone())
    }

    fn head_tree_sha(&self) -> Result<String> {
        Ok(self.inner.lock().unwrap().head_tree.clone())
    }

    fn current_branch(&self) -> Result<String> {
        Ok(self.inner.lock().unwrap().current_branch.clone())
    }

    fn is_working_tree_clean(&self) -> Result<bool> {
        Ok(self.inner.lock().unwrap().working_tree_clean)
    }

    fn resolve_ref(&self, ref_name: &str) -> Result<Option<String>> {
        Ok(self.inner.lock().unwrap().refs.get(ref_name).cloned())
    }

    fn update_ref(&self, ref_name: &str, object_sha: &str) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.refs.insert(ref_name.to_string(), object_sha.to_string());
        Ok(())
    }

    fn delete_ref(&self, ref_name: &str) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.refs.remove(ref_name);
        Ok(())
    }

    fn list_tracked_files(&self, tree_sha: &str) -> Result<Vec<String>> {
        let g = self.inner.lock().unwrap();
        Ok(g.tree_files
            .get(tree_sha)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default())
    }

    /// The stand-in knows no modes and no links: a file is `100644`, its content its id.
    fn changed_entries(&self, old_tree: &str, new_tree: &str) -> Result<Vec<ChangedEntry>> {
        let g = self.inner.lock().unwrap();
        let old = g.tree_files.get(old_tree).cloned().unwrap_or_default();
        let new = g.tree_files.get(new_tree).cloned().unwrap_or_default();
        let mode = |side: Option<&String>| match side {
            Some(_) => "100644".to_string(),
            None => "000000".to_string(),
        };
        let mut paths: Vec<&String> = old.keys().chain(new.keys()).collect();
        paths.sort();
        paths.dedup();
        Ok(paths
            .into_iter()
            .filter(|path| old.get(*path) != new.get(*path))
            .map(|path| ChangedEntry {
                path: path.clone(),
                old_mode: mode(old.get(path)),
                new_mode: mode(new.get(path)),
                old_id: old.get(path).cloned().unwrap_or_default(),
                new_id: new.get(path).cloned().unwrap_or_default(),
            })
            .collect())
    }

    fn read_tree_file(&self, tree_sha: &str, file_path: &str) -> Result<Option<String>> {
        let g = self.inner.lock().unwrap();
        Ok(g.tree_files
            .get(tree_sha)
            .and_then(|m| m.get(file_path))
            .cloned())
    }

    fn checkpoint_tree(
        &self,
        _workspace_id: &str,
        _work_tree: &Path,
        state_id: &str,
    ) -> Result<String> {
        let sha = format!("tree_{state_id}");
        self.update_ref(&format!("refs/relay/nodes/{state_id}"), &sha)?;
        Ok(sha)
    }

    fn rewind_tree(&self, workspace_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()> {
        self.materialize_tree(workspace_id, work_tree, tree_sha)
    }

    fn materialize_tree(&self, index_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()> {
        fs::create_dir_all(work_tree)?;
        let files = {
            let mut g = self.inner.lock().unwrap();
            g.materialize_calls.push(MaterializeCall {
                index_id: index_id.to_string(),
                work_tree: work_tree.to_path_buf(),
                tree_sha: tree_sha.to_string(),
            });
            g.tree_files.get(tree_sha).cloned()
        };

        // Write tracked files for `tree_sha` while deliberately leaving any ignored/cache
        // files untouched.
        if let Some(files) = files {
            for (rel, content) in files {
                let dst = work_tree.join(rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(dst, content)?;
            }
        }
        Ok(())
    }

    fn merge_trees_in_memory(
        &self,
        base_tree: &str,
        ours_tree: &str,
        theirs_tree: &str,
    ) -> Result<MergeTreeOutcome> {
        let active = self.active_merges.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_concurrent_merges
            .fetch_max(active, Ordering::SeqCst);

        let delay_ms = self.inner.lock().unwrap().merge_delay_ms;
        if delay_ms > 0 {
            thread::sleep(Duration::from_millis(delay_ms));
        }

        let outcome = {
            let mut g = self.inner.lock().unwrap();
            g.merge_calls.push(MergeCall {
                base: base_tree.to_string(),
                ours: ours_tree.to_string(),
                theirs: theirs_tree.to_string(),
            });
            if let Some(err_msg) = g.merge_errors.get(theirs_tree).cloned() {
                drop(g);
                self.active_merges.fetch_sub(1, Ordering::SeqCst);
                return Err(RlyError::Git {
                    command: "git merge-tree".to_string(),
                    exit_code: Some(128),
                    stderr: err_msg,
                });
            }
            if let Some(rule) = g
                .merge_rules
                .get(&(
                    base_tree.to_string(),
                    ours_tree.to_string(),
                    theirs_tree.to_string(),
                ))
                .cloned()
            {
                rule
            } else {
                MergeTreeOutcome::Clean {
                    tree_sha: format!("merged_{ours_tree}_with_{theirs_tree}"),
                }
            }
        };

        self.active_merges.fetch_sub(1, Ordering::SeqCst);
        Ok(outcome)
    }

    fn commit_tree(&self, tree_sha: &str, parents: &[String], message: &str) -> Result<String> {
        let mut g = self.inner.lock().unwrap();
        let sha = format!("commit_{}", g.commits.len() + 1);
        g.commits.push(RecordedCommit {
            sha: sha.clone(),
            tree_sha: tree_sha.to_string(),
            parents: parents.to_vec(),
            message: message.to_string(),
        });
        Ok(sha)
    }

    fn sync_head_worktree(&self, tree_sha: &str) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.synced_trees.push(tree_sha.to_string());
        g.head_tree = tree_sha.to_string();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Fixture Helpers
// ---------------------------------------------------------------------------

fn make_workspace(id: &str, name: &str, base_tree: &str) -> WorkspaceRecord {
    WorkspaceRecord {
        id: id.to_string(),
        name: name.to_string(),
        path: PathBuf::from(format!(".relay/workspaces/{name}")),
        agent_id: format!("agent-{name}"),
        role: AgentRole::Worker,
        compute: ComputeProfile {
            cli: "claude".to_string(),
            model: "sonnet".to_string(),
            effort: EffortLevel::Medium,
        },
        base_tree_sha: base_tree.to_string(),
        head_state_id: None,
        port_offset: 100,
        driver_kind: WorkspaceDriverKind::PortableFallback,
        status: WorkspaceStatus::Active,
        created_at_ms: 1000,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_node(
    id: &str,
    workspace_id: &str,
    agent_id: &str,
    cli: &str,
    tree_sha: &str,
    parents: Vec<&str>,
    timestamp_ms: u64,
    ready_for_gate: bool,
    verification: VerificationState,
) -> StateNode {
    StateNode {
        id: id.to_string(),
        git_tree_sha: tree_sha.to_string(),
        parents: parents.into_iter().map(str::to_string).collect(),
        workspace_id: workspace_id.to_string(),
        agent_id: agent_id.to_string(),
        role: AgentRole::Worker,
        compute: ComputeProfile {
            cli: cli.to_string(),
            model: "default".to_string(),
            effort: EffortLevel::High,
        },
        timestamp_ms,
        intent: format!("Work for {id}"),
        handoff_id: None,
        ready_for_gate,
        touched_symbols: Vec::new(),
        verification,
    }
}

fn ok_report(cmd: &str) -> VerificationReport {
    VerificationReport {
        command: cmd.to_string(),
        exit_code: 0,
        stdout: String::new(),
        stderr: String::new(),
        duration_ms: 12,
        blamed_workspace_id: None,
        blamed_state_id: None,
        conflicts: Vec::new(),
        summary: "ok".to_string(),
    }
}

fn fail_report(ws: &str, state: &str) -> VerificationReport {
    VerificationReport {
        command: "check".to_string(),
        exit_code: 1,
        stdout: String::new(),
        stderr: "compile error".to_string(),
        duration_ms: 15,
        blamed_workspace_id: Some(ws.to_string()),
        blamed_state_id: Some(state.to_string()),
        conflicts: Vec::new(),
        summary: "failed".to_string(),
    }
}

/// Record that a gate run passed on `tree`, for states built directly as `Integrated`. The run
/// was of the command of `RelayConfig::default()`, which is none.
fn record_green(store: &dyn StateStore, state_id: &str, tree: &str) {
    record_green_of(store, state_id, tree, "");
}

/// [`record_green`] for a configuration that names `command`.
fn record_green_of(store: &dyn StateStore, state_id: &str, tree: &str, command: &str) {
    store
        .record_verification_run(&VerificationRunRecord {
            id: format!("run-{state_id}-{tree}"),
            state_node_id: state_id.to_string(),
            workspace_id: "ws".to_string(),
            base_tree_sha: "tree_head_0".to_string(),
            merged_tree_sha: Some(tree.to_string()),
            status: "VERIFIED_INTEGRATED".to_string(),
            report: ok_report(command),
            timestamp_ms: 1,
        })
        .unwrap();
}

#[cfg(windows)]
fn check_file_marker_command() -> String {
    // Succeeds if marker.txt contains "PASS", fails with stderr diagnostic otherwise.
    "findstr /C:\"PASS\" marker.txt >NUL || (echo BROKEN_BUILD_ERROR 1>&2 & exit /B 1)".to_string()
}

#[cfg(not(windows))]
fn check_file_marker_command() -> String {
    "grep -q PASS marker.txt || (echo BROKEN_BUILD_ERROR >&2; exit 1)".to_string()
}

// ---------------------------------------------------------------------------
// Tests: Deliverable (1) ensure_shadow_workspace
// ---------------------------------------------------------------------------

#[test]
fn ensure_shadow_workspace_initializes_ref_preserves_cache_and_applies_extras() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    // Ignored config files and dependency directory in canonical repo root.
    fs::write(repo_root.join(".env"), "API_KEY=secret\n").unwrap();
    fs::write(repo_root.join(".env.local"), "LOCAL=1\n").unwrap();
    fs::create_dir_all(repo_root.join("node_modules/pkg")).unwrap();
    fs::write(
        repo_root.join("node_modules/pkg/index.js"),
        "module.exports = 42;",
    )
    .unwrap();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    git.set_tree_file("tree_head_0", "src/lib.rs", "pub fn v0() {}");

    let mut config = RelayConfig::default();
    config.workspace.copy_ignored = vec![".env".to_string(), ".env.*".to_string()];
    config.workspace.link_dependencies = vec!["node_modules".to_string()];

    let engine = ShadowGateEngine::new(&repo_root, store.clone(), git.clone(), config);

    // First call initializes refs/relay/shadow/main from head_tree_sha().
    let shadow_path = engine.ensure_shadow_workspace().unwrap();
    assert_eq!(shadow_path, repo_root.join(".relay").join("shadow"));
    assert_eq!(
        git.resolve_ref(SHADOW_MAIN_REF).unwrap().as_deref(),
        Some("tree_head_0")
    );
    assert_eq!(
        fs::read_to_string(shadow_path.join("src/lib.rs")).unwrap(),
        "pub fn v0() {}"
    );
    assert_eq!(
        fs::read_to_string(shadow_path.join(".env")).unwrap(),
        "API_KEY=secret\n"
    );
    assert_eq!(
        fs::read_to_string(shadow_path.join(".env.local")).unwrap(),
        "LOCAL=1\n"
    );
    assert_eq!(
        fs::read_to_string(shadow_path.join("node_modules/pkg/index.js")).unwrap(),
        "module.exports = 42;"
    );

    // Simulate warm incremental build cache inside `.relay/shadow/target/`.
    fs::create_dir_all(shadow_path.join("target/debug")).unwrap();
    fs::write(
        shadow_path.join("target/debug/warm.cache"),
        "cached-artifacts",
    )
    .unwrap();

    // Record an unpromoted VERIFIED_INTEGRATED node so shadow-main is actively carrying
    // unpromoted work; ensure second call preserves that existing shadow-main ref & build cache.
    store
        .insert_state_node(&make_node(
            "S_active",
            "ws-active",
            "agent-active",
            "claude",
            "tree_advanced_1",
            vec![],
            100,
            true,
            VerificationState::Integrated(ok_report("")),
        ))
        .unwrap();
    git.update_ref(SHADOW_MAIN_REF, "tree_advanced_1").unwrap();
    git.set_tree_file("tree_advanced_1", "src/lib.rs", "pub fn v1() {}");

    let shadow_path_2 = engine.ensure_shadow_workspace().unwrap();
    assert_eq!(shadow_path_2, shadow_path);
    assert_eq!(
        git.resolve_ref(SHADOW_MAIN_REF).unwrap().as_deref(),
        Some("tree_advanced_1")
    );
    assert_eq!(
        fs::read_to_string(shadow_path.join("src/lib.rs")).unwrap(),
        "pub fn v1() {}"
    );
    assert_eq!(
        fs::read_to_string(shadow_path.join("target/debug/warm.cache")).unwrap(),
        "cached-artifacts"
    );

    let calls = git.materialize_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].index_id, SHADOW_INDEX_ID);
    assert_eq!(calls[0].work_tree, shadow_path);
    assert_eq!(calls[0].tree_sha, "tree_head_0");
    assert_eq!(calls[1].work_tree, shadow_path);
    assert_eq!(calls[1].tree_sha, "tree_advanced_1");
}

#[test]
fn ensure_shadow_workspace_rejects_parent_traversal_in_config() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));

    for bad in [
        "../outside.env",
        r"..\outside.env",
        "/etc/secret",
        r"C:\outside.env",
    ] {
        let mut config = RelayConfig::default();
        config.workspace.copy_ignored = vec![bad.to_string()];

        let engine = ShadowGateEngine::new(&repo_root, store.clone(), git.clone(), config);
        let err = engine.ensure_shadow_workspace().unwrap_err();
        assert!(
            matches!(err, RlyError::Config(_)),
            "expected Config error for `{bad}`, got: {err:?}"
        );
    }
}

#[test]
fn idle_shadow_main_syncs_to_advanced_head_but_preserves_unpromoted_integrated_shadow() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));

    // 1. Initial `rly init` pins refs/relay/shadow/main to `tree_head_0`.
    git.set_tree_file("tree_head_0", "README.md", "initial\n");
    let engine = ShadowGateEngine::new(
        &repo_root,
        store.clone(),
        git.clone(),
        RelayConfig::default(),
    );
    let shadow_path = engine.ensure_shadow_workspace().unwrap();
    assert_eq!(
        git.resolve_ref(SHADOW_MAIN_REF).unwrap().as_deref(),
        Some("tree_head_0")
    );

    // 2. User makes a normal Git commit (e.g. committing relay.toml) before any workspace
    //    integrates -> HEAD moves forward to `tree_with_relay_toml`.
    git.set_head("commit_user_1", "tree_with_relay_toml");
    git.set_tree_file("tree_with_relay_toml", "relay.toml", "[verification]\n");

    // 3. Workspace is created from the new HEAD tree and submits a ready node `S1`.
    store
        .insert_workspace(&make_workspace("ws-1", "ws-1", "tree_with_relay_toml"))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S1",
            "ws-1",
            "agent-1",
            "claude",
            "tree_ws1_change",
            vec![],
            100,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();
    git.add_merge_rule(
        "tree_with_relay_toml",
        "tree_with_relay_toml",
        "tree_ws1_change",
        MergeTreeOutcome::Clean {
            tree_sha: "tree_merged_preserving_relay_toml".to_string(),
        },
    );
    git.set_tree_file(
        "tree_merged_preserving_relay_toml",
        "relay.toml",
        "[verification]\n",
    );

    // `run_queue` MUST sync stale shadow-main (`tree_head_0`) to `tree_with_relay_toml`
    // before merging S1, so the user commit is preserved!
    let outcome = engine.run_queue().unwrap();
    assert_eq!(outcome.processed.len(), 1);
    assert!(outcome.processed[0].state.is_integrated());
    assert_eq!(
        outcome.shadow_main_tree_sha,
        "tree_merged_preserving_relay_toml"
    );
    let merges = git.merge_calls();
    assert_eq!(merges.len(), 1);
    assert_eq!(merges[0].base, "tree_with_relay_toml");
    assert_eq!(merges[0].ours, "tree_with_relay_toml");
    assert_eq!(merges[0].theirs, "tree_ws1_change");
    assert!(shadow_path.join("relay.toml").is_file());

    // 4. While S1 is VERIFIED_INTEGRATED and NOT yet promoted, shadow-main MUST NOT reset
    //    back to HEAD even if HEAD differs.
    engine.ensure_shadow_workspace().unwrap();
    assert_eq!(
        git.resolve_ref(SHADOW_MAIN_REF).unwrap().as_deref(),
        Some("tree_merged_preserving_relay_toml")
    );

    // 5. Promote S1 onto main -> promoted_state_ids now contains S1.
    let promoted = engine.promote(&PromoteRequest::default()).unwrap();
    assert_eq!(promoted.tree_sha, "tree_merged_preserving_relay_toml");
    assert_eq!(promoted.promoted_state_ids, vec!["S1"]);

    // 6. User makes another normal Git commit after promotion -> all integrated nodes are
    //    already promoted, so shadow-main is idle again and MUST sync to the new HEAD tree.
    git.set_head("commit_user_2", "tree_user_after_promote");
    git.set_tree_file("tree_user_after_promote", "CHANGELOG.md", "v2\n");
    engine.ensure_shadow_workspace().unwrap();
    assert_eq!(
        git.resolve_ref(SHADOW_MAIN_REF).unwrap().as_deref(),
        Some("tree_user_after_promote")
    );
    assert_eq!(
        fs::read_to_string(shadow_path.join("CHANGELOG.md")).unwrap(),
        "v2\n"
    );
}

// ---------------------------------------------------------------------------
// Tests: Deliverable (2) Sequential Speculative Shadow Merge Queue
// ---------------------------------------------------------------------------

#[test]
fn run_queue_computes_exact_merge_bases_and_processes_in_chronological_order() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));

    // ws-1 has a previously Integrated ancestor S1, followed by a Failed node S2,
    // followed by a ready candidate S3 -> merge base MUST be S1's tree ("tree_s1").
    store
        .insert_workspace(&make_workspace("ws-1", "ws-1", "tree_ws1_base"))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S1",
            "ws-1",
            "agent-1",
            "claude",
            "tree_s1",
            vec![],
            100,
            true,
            VerificationState::Integrated(ok_report("")),
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S2",
            "ws-1",
            "agent-1",
            "claude",
            "tree_s2_failed",
            vec!["S1"],
            200,
            true,
            VerificationState::Failed(fail_report("ws-1", "S2")),
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S3",
            "ws-1",
            "agent-1",
            "claude",
            "tree_s3",
            vec!["S2"],
            400,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();

    // ws-2 has NO integrated ancestors (even though its parent is S1 from ws-1, a different workspace!)
    // -> merge base MUST fall back to ws-2.base_tree_sha ("tree_ws2_base").
    // Earlier timestamp (300) than S3 (400), so S_ws2 MUST be processed BEFORE S3!
    store
        .insert_workspace(&make_workspace("ws-2", "ws-2", "tree_ws2_base"))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S_ws2",
            "ws-2",
            "agent-2",
            "agy",
            "tree_ws2_1",
            vec!["S1"],
            300,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();

    // ws-3 has no workspace record at all -> merge base MUST fall back to git.head_tree_sha().
    // Timestamp 500 -> processed third.
    store
        .insert_state_node(&make_node(
            "S_ws3",
            "ws-3",
            "agent-3",
            "claude",
            "tree_ws3_1",
            vec![],
            500,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();

    // Empty verification command = pass exit 0.
    let config = RelayConfig::default();
    let engine = ShadowGateEngine::new(&repo_root, store.clone(), git.clone(), config);

    let outcome = engine.run_queue().unwrap();
    assert_eq!(outcome.processed.len(), 3);
    assert_eq!(outcome.processed[0].state_node_id, "S_ws2");
    assert_eq!(outcome.processed[1].state_node_id, "S3");
    assert_eq!(outcome.processed[2].state_node_id, "S_ws3");

    for res in &outcome.processed {
        assert!(res.state.is_integrated());
        assert!(res.shadow_tree_sha.is_some());
    }

    let merges = git.merge_calls();
    assert_eq!(merges.len(), 3);
    // 1st: S_ws2 -> base = ws-2.base_tree_sha, ours = initial head_tree_0
    assert_eq!(merges[0].base, "tree_ws2_base");
    assert_eq!(merges[0].ours, "tree_head_0");
    assert_eq!(merges[0].theirs, "tree_ws2_1");
    // 2nd: S3 -> base = S1 (most recent integrated ancestor in ws-1), ours = shadow_main after S_ws2
    assert_eq!(merges[1].base, "tree_s1");
    assert_eq!(
        merges[1].ours,
        outcome.processed[0].shadow_tree_sha.as_deref().unwrap()
    );
    assert_eq!(merges[1].theirs, "tree_s3");
    // 3rd: S_ws3 -> base = git.head_tree_sha(), ours = shadow_main after S3
    assert_eq!(merges[2].base, "tree_head_0");
    assert_eq!(
        merges[2].ours,
        outcome.processed[1].shadow_tree_sha.as_deref().unwrap()
    );
    assert_eq!(merges[2].theirs, "tree_ws3_1");

    // Final shadow-main ref matches final merged tree.
    assert_eq!(
        git.resolve_ref(SHADOW_MAIN_REF).unwrap().as_deref(),
        Some(outcome.shadow_main_tree_sha.as_str())
    );

    // All 3 runs recorded and posted to #gate-events.
    assert_eq!(store.list_verification_runs(None).unwrap().len(), 3);
    assert_eq!(
        store
            .list_messages(Some(GATE_EVENTS_CHANNEL))
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn run_queue_quarantines_failing_candidate_restores_shadow_and_integrates_good_candidate() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));

    git.set_tree_file("tree_head_0", "marker.txt", "PASS\n");
    git.set_tree_file("tree_merged_broken", "marker.txt", "FAIL\n");
    git.set_tree_file("tree_merged_good", "marker.txt", "PASS\ngood feature\n");

    git.add_merge_rule(
        "tree_head_0",
        "tree_head_0",
        "tree_broken",
        MergeTreeOutcome::Clean {
            tree_sha: "tree_merged_broken".to_string(),
        },
    );
    git.add_merge_rule(
        "tree_head_0",
        "tree_head_0",
        "tree_good",
        MergeTreeOutcome::Clean {
            tree_sha: "tree_merged_good".to_string(),
        },
    );

    store
        .insert_workspace(&make_workspace("ws-broken", "ws-broken", "tree_head_0"))
        .unwrap();
    store
        .insert_workspace(&make_workspace("ws-good", "ws-good", "tree_head_0"))
        .unwrap();

    store
        .insert_state_node(&make_node(
            "S_broken",
            "ws-broken",
            "agent-broken",
            "claude",
            "tree_broken",
            vec![],
            100,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S_good",
            "ws-good",
            "agent-good",
            "agy",
            "tree_good",
            vec![],
            200,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();

    let mut config = RelayConfig::default();
    config.verification.command = check_file_marker_command();
    config.verification.timeout_secs = 30;

    let engine = ShadowGateEngine::new(&repo_root, store.clone(), git.clone(), config);
    let outcome = engine.run_queue().unwrap();

    assert_eq!(outcome.processed.len(), 2);

    // Candidate 1: ws-broken MUST fail with unambiguous blame and real stderr diagnostic.
    let res_broken = &outcome.processed[0];
    assert_eq!(res_broken.state_node_id, "S_broken");
    assert_eq!(res_broken.shadow_tree_sha, None);
    match &res_broken.state {
        VerificationState::Failed(report) => {
            assert_ne!(report.exit_code, 0);
            assert_eq!(report.blamed_workspace_id.as_deref(), Some("ws-broken"));
            assert_eq!(report.blamed_state_id.as_deref(), Some("S_broken"));
            assert!(
                report.stderr.contains("BROKEN_BUILD_ERROR"),
                "expected stderr diagnostic, got: {:?}",
                report.stderr
            );
        }
        other => panic!("expected Failed for S_broken, got {other:?}"),
    }

    // Candidate 2: ws-good MUST merge cleanly against last green tree_head_0 and pass!
    let res_good = &outcome.processed[1];
    assert_eq!(res_good.state_node_id, "S_good");
    assert_eq!(
        res_good.shadow_tree_sha.as_deref(),
        Some("tree_merged_good")
    );
    assert!(res_good.state.is_integrated());

    // shadow-main MUST point to tree_merged_good.
    assert_eq!(outcome.shadow_main_tree_sha, "tree_merged_good");
    assert_eq!(
        git.resolve_ref(SHADOW_MAIN_REF).unwrap().as_deref(),
        Some("tree_merged_good")
    );

    // Verify `.relay/shadow/` was restored to `tree_head_0` after S_broken failed, before S_good ran.
    let mats: Vec<String> = git
        .materialize_calls()
        .into_iter()
        .map(|m| m.tree_sha)
        .collect();
    assert_eq!(
        mats,
        vec![
            "tree_head_0",        // initial ensure_shadow_workspace
            "tree_merged_broken", // materialize S_broken for verification
            "tree_head_0",        // restore last green shadow-main after S_broken failed
            "tree_merged_good",   // materialize S_good for verification
        ]
    );

    // Verify #gate-events has both failure diagnostics and pass event.
    let events = store.list_messages(Some(GATE_EVENTS_CHANNEL)).unwrap();
    assert_eq!(events.len(), 2);
    assert!(events[0].body.contains("ws-broken"));
    assert!(events[0].body.contains("BROKEN_BUILD_ERROR"));
    assert!(events[1].body.contains("ws-good"));

    // Verify GateStatus reflects final state cleanly.
    let status = engine.status().unwrap();
    assert_eq!(
        status.shadow_main_tree_sha.as_deref(),
        Some("tree_merged_good")
    );
    assert!(status.queued_nodes.is_empty());
    assert_eq!(status.failed_nodes.len(), 1);
    assert_eq!(status.failed_nodes[0].id, "S_broken");
    assert_eq!(status.integrated_nodes.len(), 1);
    assert_eq!(status.integrated_nodes[0].id, "S_good");
    assert!(status.conflict_nodes.is_empty());
}

#[test]
fn run_queue_handles_merge_conflict_and_continues_processing_queue() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));

    let conflict_detail = ConflictDetail {
        file_path: "src/auth.rs".to_string(),
        message: "CONFLICT (content): Merge conflict in src/auth.rs".to_string(),
        conflict_markers: Some("<<<<<<< ours\n=======\n>>>>>>> theirs".to_string()),
    };

    git.add_merge_rule(
        "tree_head_0",
        "tree_head_0",
        "tree_conflict",
        MergeTreeOutcome::Conflict {
            conflicts: vec![conflict_detail.clone()],
            raw_output: "CONFLICT (content): Merge conflict in src/auth.rs".to_string(),
        },
    );
    git.add_merge_rule(
        "tree_head_0",
        "tree_head_0",
        "tree_clean",
        MergeTreeOutcome::Clean {
            tree_sha: "tree_merged_clean".to_string(),
        },
    );

    store
        .insert_workspace(&make_workspace("ws-conflict", "ws-conflict", "tree_head_0"))
        .unwrap();
    store
        .insert_workspace(&make_workspace("ws-clean", "ws-clean", "tree_head_0"))
        .unwrap();

    store
        .insert_state_node(&make_node(
            "S_conflict",
            "ws-conflict",
            "agent-conflict",
            "claude",
            "tree_conflict",
            vec![],
            100,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S_clean",
            "ws-clean",
            "agent-clean",
            "agy",
            "tree_clean",
            vec![],
            200,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();

    let engine = ShadowGateEngine::new(
        &repo_root,
        store.clone(),
        git.clone(),
        RelayConfig::default(),
    );
    let outcome = engine.run_queue().unwrap();

    assert_eq!(outcome.processed.len(), 2);
    assert_eq!(outcome.shadow_main_tree_sha, "tree_merged_clean");

    match &outcome.processed[0].state {
        VerificationState::Conflict(report) => {
            assert_eq!(report.blamed_workspace_id.as_deref(), Some("ws-conflict"));
            assert_eq!(report.blamed_state_id.as_deref(), Some("S_conflict"));
            assert_eq!(report.conflicts, vec![conflict_detail]);
        }
        other => panic!("expected Conflict, got {other:?}"),
    }
    assert!(outcome.processed[1].state.is_integrated());

    let conflict_runs = store.list_verification_runs(Some("S_conflict")).unwrap();
    assert_eq!(conflict_runs.len(), 1);
    assert_eq!(conflict_runs[0].status, "CONFLICT");
    assert_eq!(conflict_runs[0].merged_tree_sha, None);

    let events = store.list_messages(Some(GATE_EVENTS_CHANNEL)).unwrap();
    assert_eq!(events.len(), 2);
    assert!(events[0].body.contains("src/auth.rs"));

    let status = engine.status().unwrap();
    assert_eq!(status.conflict_nodes.len(), 1);
    assert_eq!(status.integrated_nodes.len(), 1);
}

#[test]
fn run_queue_enforces_max_parallel_verifiers_one_via_mutex() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    git.set_merge_delay_ms(40);

    store
        .insert_workspace(&make_workspace("ws-1", "ws-1", "tree_head_0"))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S1",
            "ws-1",
            "agent-1",
            "claude",
            "tree_1",
            vec![],
            100,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S2",
            "ws-1",
            "agent-1",
            "claude",
            "tree_2",
            vec!["S1"],
            200,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();

    let engine = Arc::new(ShadowGateEngine::new(
        &repo_root,
        store,
        git.clone(),
        RelayConfig::default(),
    ));

    let e1 = engine.clone();
    let e2 = engine.clone();
    let t1 = thread::spawn(move || e1.run_queue().unwrap());
    let t2 = thread::spawn(move || e2.run_queue().unwrap());

    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();

    assert_eq!(
        git.max_concurrent_merges.load(Ordering::SeqCst),
        1,
        "ShadowGateEngine must serialize verifications with max_parallel_verifiers = 1"
    );
    // Exactly one run processed the 2 queued states; the second saw an already-drained queue.
    assert_eq!(r1.processed.len() + r2.processed.len(), 2);
}

/// What a second `rly` process sees: an engine of its own, so nothing but the lock file keeps the
/// two apart.
#[test]
fn run_promote_and_materialize_wait_for_another_holder_of_the_shadow_workspace() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();
    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    let mut engine = ShadowGateEngine::new(
        &repo_root,
        store.clone(),
        git.clone(),
        RelayConfig::default(),
    );
    engine.lock_wait = shadow_lock::LockWait {
        notice: Duration::from_millis(20),
        limit: Duration::from_millis(200),
    };

    let held = shadow_lock::acquire(&repo_root, engine.lock_wait, || false)
        .unwrap()
        .unwrap();
    let busy = |err: RlyError| assert!(err.to_string().contains("another rly process"), "{err}");
    busy(engine.run_queue().unwrap_err());
    busy(engine.ensure_shadow_workspace().unwrap_err());
    busy(engine.promote(&PromoteRequest::default()).unwrap_err());
    assert_eq!(git.resolve_ref(SHADOW_MAIN_REF).unwrap(), None);
    // A shutdown does not sit out the wait.
    let cancel = AtomicBool::new(true);
    assert!(engine
        .run_queue_with_cancel(&cancel)
        .unwrap()
        .processed
        .is_empty());

    drop(held);
    engine.run_queue().unwrap();
    engine.ensure_shadow_workspace().unwrap();
    assert!(git.resolve_ref(SHADOW_MAIN_REF).unwrap().is_some());
}

#[test]
fn two_engines_on_one_repository_do_not_verify_at_the_same_time() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();
    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    git.set_merge_delay_ms(40);
    store
        .insert_workspace(&make_workspace("ws-1", "ws-1", "tree_head_0"))
        .unwrap();
    for (id, tree, parents, at) in [
        ("S1", "tree_1", vec![], 100),
        ("S2", "tree_2", vec!["S1"], 200),
    ] {
        store
            .insert_state_node(&make_node(
                id,
                "ws-1",
                "agent-1",
                "claude",
                tree,
                parents,
                at,
                true,
                VerificationState::Unverified,
            ))
            .unwrap();
    }

    let runs: Vec<_> = (0..2)
        .map(|_| {
            let engine = ShadowGateEngine::new(
                &repo_root,
                store.clone(),
                git.clone(),
                RelayConfig::default(),
            );
            thread::spawn(move || engine.run_queue().unwrap().processed.len())
        })
        .collect();
    let processed: usize = runs.into_iter().map(|run| run.join().unwrap()).sum();

    assert_eq!(git.max_concurrent_merges.load(Ordering::SeqCst), 1);
    assert_eq!(processed, 2);
}

// ---------------------------------------------------------------------------
// Tests: Deliverable (3) PromoteCompiler::promote
// ---------------------------------------------------------------------------

#[test]
fn promote_nothing_to_promote_returns_error() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    let engine = ShadowGateEngine::new(&repo_root, store, git, RelayConfig::default());

    let err = engine.promote(&PromoteRequest::default()).unwrap_err();
    assert!(
        matches!(err, RlyError::NothingToPromote(_)),
        "expected NothingToPromote, got {err:?}"
    );
}

#[test]
fn promote_blocks_dirty_working_tree_on_current_branch_but_allows_other_branch() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    git.set_working_tree_clean(false);
    git.update_ref(SHADOW_MAIN_REF, "tree_verified_1").unwrap();

    store
        .insert_state_node(&make_node(
            "S1",
            "ws-1",
            "worker-a",
            "claude",
            "tree_verified_1",
            vec![],
            100,
            true,
            VerificationState::Integrated(ok_report("cargo check")),
        ))
        .unwrap();
    record_green(store.as_ref(), "S1", "tree_verified_1");

    let engine = ShadowGateEngine::new(&repo_root, store, git.clone(), RelayConfig::default());

    // Promoting onto current branch ("main") MUST fail with DirtyWorkingTree.
    let err = engine.promote(&PromoteRequest::default()).unwrap_err();
    assert!(
        matches!(err, RlyError::DirtyWorkingTree(_)),
        "expected DirtyWorkingTree, got {err:?}"
    );
    assert!(git.commits().is_empty());

    // Promoting onto a different branch ("feat/relay-out") MUST succeed WITHOUT syncing HEAD worktree.
    let res = engine
        .promote(&PromoteRequest {
            target_branch: Some("feat/relay-out".to_string()),
            team_blueprint: Some("relay-wave1".to_string()),
            commit_message: Some("feat: add verified feature".to_string()),
            workspace_id: None,
            allow_config_change: false,
        })
        .unwrap();

    assert_eq!(res.branch, "feat/relay-out");
    assert_eq!(res.tree_sha, "tree_verified_1");
    assert_eq!(res.promoted_state_ids, vec!["S1"]);
    assert_eq!(
        git.resolve_ref("refs/heads/feat/relay-out")
            .unwrap()
            .as_deref(),
        Some(res.commit_sha.as_str())
    );
    assert!(
        git.synced_trees().is_empty(),
        "must not sync HEAD worktree when promoting to non-current branch"
    );
}

#[test]
fn promote_writes_all_five_trailers_syncs_current_branch_and_persists_promoted_ids() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    git.update_ref(SHADOW_MAIN_REF, "tree_shadow_final")
        .unwrap();

    store
        .insert_workspace(&make_workspace("ws-a", "ws-a", "tree_head_0"))
        .unwrap();
    store
        .insert_workspace(&make_workspace("ws-b", "ws-b", "tree_head_0"))
        .unwrap();

    store
        .insert_state_node(&make_node(
            "S1",
            "ws-a",
            "worker-backend",
            "claude",
            "tree_a",
            vec![],
            100,
            true,
            VerificationState::Integrated(ok_report("cargo test")),
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S2",
            "ws-b",
            "verifier-qa",
            "agy",
            "tree_b",
            vec![],
            200,
            true,
            VerificationState::Integrated(ok_report("cargo test")),
        ))
        .unwrap();
    // Failed node must NOT be promoted.
    store
        .insert_state_node(&make_node(
            "S_fail",
            "ws-c",
            "worker-broken",
            "claude",
            "tree_broken",
            vec![],
            150,
            true,
            VerificationState::Failed(fail_report("ws-c", "S_fail")),
        ))
        .unwrap();

    record_green_of(store.as_ref(), "S1", "tree_shadow_final", "cargo test");

    let mut config = RelayConfig::default();
    config.verification.command = "cargo test".to_string();

    let engine = ShadowGateEngine::new(&repo_root, store.clone(), git.clone(), config);

    let res = engine
        .promote(&PromoteRequest {
            target_branch: None,
            team_blueprint: Some("feature-squad".to_string()),
            commit_message: None,
            workspace_id: None,
            allow_config_change: false,
        })
        .unwrap();

    assert_eq!(res.branch, "main");
    assert_eq!(res.tree_sha, "tree_shadow_final");
    assert_eq!(res.promoted_state_ids, vec!["S1", "S2"]);

    // Verify all 5 provenance trailers in result AND commit message.
    let trailer_keys: Vec<&str> = res.trailers.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        trailer_keys,
        vec![
            "Agent-Id",
            "Agent-Cli",
            "Team-Blueprint",
            "Verified-By",
            "Relay-State",
        ]
    );

    let commits = git.commits();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].tree_sha, "tree_shadow_final");
    let msg = &commits[0].message;
    assert!(msg.contains("Agent-Id: worker-backend, verifier-qa\n"));
    assert!(msg.contains("Agent-Cli: claude, agy\n"));
    assert!(msg.contains("Team-Blueprint: feature-squad\n"));
    assert!(msg.contains("Verified-By: shadow-gate (cargo test)\n"));
    assert!(msg.contains("Relay-State: S1, S2\n"));
    assert!(!msg.contains("S_fail"));

    // Verify branch ref updated and current branch worktree synced.
    assert_eq!(
        git.resolve_ref("refs/heads/main").unwrap().as_deref(),
        Some(res.commit_sha.as_str())
    );
    assert_eq!(git.synced_trees(), vec!["tree_shadow_final"]);

    // Verify promoted_state_ids persisted in store metadata.
    let raw_meta = store
        .get_meta(PROMOTED_STATE_IDS_META_KEY)
        .unwrap()
        .expect("promoted_state_ids meta must be set");
    let persisted: Vec<String> = serde_json::from_str(&raw_meta).unwrap();
    assert_eq!(persisted, vec!["S1", "S2"]);

    // Re-running promote immediately MUST fail with NothingToPromote.
    let err = engine.promote(&PromoteRequest::default()).unwrap_err();
    assert!(matches!(err, RlyError::NothingToPromote(_)));
}

/// `KNOWN-LIMITS.md` 2.13: a store written before `shadow_base_tree` was recorded. The base is
/// then taken from the oldest state's own green run, so a commit the user made since is still
/// seen as a move of the branch and merged, not overwritten by the older shadow tree.
#[test]
fn a_store_without_a_recorded_shadow_base_still_sees_that_the_branch_moved() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(tmp.path().to_path_buf()));
    git.update_ref(SHADOW_MAIN_REF, "tree_shadow_final")
        .unwrap();
    store
        .insert_workspace(&make_workspace("ws-a", "ws-a", "tree_head_0"))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S1",
            "ws-a",
            "worker-backend",
            "claude",
            "tree_a",
            vec![],
            100,
            true,
            VerificationState::Integrated(ok_report("")),
        ))
        .unwrap();
    // Its run was on `tree_head_0`, and that is all the store knows of the base.
    record_green(store.as_ref(), "S1", "tree_shadow_final");
    assert_eq!(
        store
            .get_meta(crate::promote::SHADOW_BASE_META_KEY)
            .unwrap(),
        None
    );
    // The user has committed since.
    git.set_head("commit_head_1", "tree_head_1");

    let engine = ShadowGateEngine::new(
        tmp.path(),
        store.clone(),
        git.clone(),
        RelayConfig::default(),
    );
    let err = engine.promote(&PromoteRequest::default()).unwrap_err();
    assert!(matches!(err, RlyError::PromoteConflict(_)), "got: {err:?}");
    assert!(err.to_string().contains("rly gate run"), "{err}");
    assert!(
        git.commits().is_empty(),
        "the older shadow tree was committed"
    );
    let merges = git.merge_calls();
    assert!(
        merges.iter().any(|call| call.base == "tree_head_0"
            && [&call.ours, &call.theirs].contains(&&"tree_head_1".to_string())),
        "no merge over the run's base: {merges:?}"
    );
}

#[test]
fn promote_filters_by_workspace_id_and_respects_config_default_branch() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    git.update_ref(SHADOW_MAIN_REF, "tree_both_ws").unwrap();

    store
        .insert_workspace(&make_workspace("ws-id-1", "backend", "tree_head_0"))
        .unwrap();
    store
        .insert_workspace(&make_workspace("ws-id-2", "frontend", "tree_head_0"))
        .unwrap();

    store
        .insert_state_node(&make_node(
            "S_back",
            "ws-id-1",
            "worker-backend",
            "claude",
            "tree_back_only",
            vec![],
            100,
            true,
            VerificationState::Integrated(ok_report("cargo check")),
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S_front",
            "ws-id-2",
            "worker-frontend",
            "agy",
            "tree_front_only",
            vec![],
            200,
            true,
            VerificationState::Integrated(ok_report("cargo check")),
        ))
        .unwrap();

    record_green(store.as_ref(), "S_back", "tree_back_only");
    record_green(store.as_ref(), "S_front", "tree_both_ws");

    let mut config = RelayConfig::default();
    config.git.default_branch = Some("release/v1".to_string());

    let engine = ShadowGateEngine::new(&repo_root, store.clone(), git.clone(), config);

    // Promote only workspace "backend" (by workspace name) -> uses config.git.default_branch
    // and isolates ONLY tree_back_only (not tree_both_ws which includes frontend!).
    let res1 = engine
        .promote(&PromoteRequest {
            workspace_id: Some("backend".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap();

    assert_eq!(res1.branch, "release/v1");
    assert_eq!(res1.promoted_state_ids, vec!["S_back"]);
    assert_eq!(res1.tree_sha, "tree_back_only");

    // Now promote remaining workspace "ws-id-2" -> all remaining unpromoted states belong to ws-id-2,
    // so shadow-main (tree_both_ws) is promoted cleanly on top of release/v1.
    let res2 = engine
        .promote(&PromoteRequest {
            workspace_id: Some("ws-id-2".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap();

    assert_eq!(res2.branch, "release/v1");
    assert_eq!(res2.promoted_state_ids, vec!["S_front"]);
    assert_eq!(res2.tree_sha, "tree_both_ws");

    // Second commit parent MUST be the first commit on refs/heads/release/v1.
    let commits = git.commits();
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[1].parents, vec![commits[0].sha.clone()]);

    let persisted: Vec<String> = serde_json::from_str(
        &store
            .get_meta(PROMOTED_STATE_IDS_META_KEY)
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(persisted, vec!["S_back", "S_front"]);
}

#[test]
fn run_queue_uses_just_integrated_ancestor_in_same_run_and_breaks_timestamp_ties_by_id() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));

    store
        .insert_workspace(&make_workspace("ws-chain", "ws-chain", "tree_head_0"))
        .unwrap();

    // Same timestamp (500), ordered deterministically by ID ("01A" before "01B").
    store
        .insert_state_node(&make_node(
            "01B",
            "ws-chain",
            "agent-1",
            "claude",
            "tree_step_2",
            vec!["01A"],
            500,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "01A",
            "ws-chain",
            "agent-1",
            "claude",
            "tree_step_1",
            vec![],
            500,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();

    let engine = ShadowGateEngine::new(&repo_root, store, git.clone(), RelayConfig::default());
    let outcome = engine.run_queue().unwrap();
    assert_eq!(outcome.processed.len(), 2);
    assert_eq!(outcome.processed[0].state_node_id, "01A");
    assert_eq!(outcome.processed[1].state_node_id, "01B");

    let merges = git.merge_calls();
    assert_eq!(merges.len(), 2);
    assert_eq!(merges[0].base, "tree_head_0");
    assert_eq!(merges[0].theirs, "tree_step_1");
    // 01B MUST use 01A's tree ("tree_step_1") as its 3-way merge base because 01A
    // became Integrated earlier in the same run_queue() invocation.
    assert_eq!(merges[1].base, "tree_step_1");
    assert_eq!(merges[1].theirs, "tree_step_2");
}

#[test]
fn promote_strips_refs_heads_prefix_and_sets_default_team_blueprint() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    git.update_ref(SHADOW_MAIN_REF, "tree_ready").unwrap();

    store
        .insert_state_node(&make_node(
            "S_only",
            "ws-1",
            "worker-1",
            "agy",
            "tree_ready",
            vec![],
            100,
            true,
            VerificationState::Integrated(ok_report("")),
        ))
        .unwrap();
    record_green(store.as_ref(), "S_only", "tree_ready");

    let engine = ShadowGateEngine::new(&repo_root, store, git.clone(), RelayConfig::default());
    let res = engine
        .promote(&PromoteRequest {
            target_branch: Some("refs/heads/custom-branch".to_string()),
            team_blueprint: None,
            commit_message: None,
            workspace_id: None,
            allow_config_change: false,
        })
        .unwrap();

    assert_eq!(res.branch, "custom-branch");
    assert_eq!(
        git.resolve_ref("refs/heads/custom-branch")
            .unwrap()
            .as_deref(),
        Some(res.commit_sha.as_str())
    );
    let commits = git.commits();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].tree_sha, "tree_ready");
    assert!(commits[0].message.contains("Team-Blueprint: default\n"));
    assert!(commits[0].message.contains("Verified-By: shadow-gate\n"));
}

#[test]
fn run_queue_returns_partial_outcome_on_mid_queue_error_and_errs_when_nothing_processed() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));

    store
        .insert_workspace(&make_workspace("ws-a", "ws-a", "tree_head_0"))
        .unwrap();
    store
        .insert_workspace(&make_workspace("ws-b", "ws-b", "tree_head_0"))
        .unwrap();
    store
        .insert_workspace(&make_workspace("ws-c", "ws-c", "tree_head_0"))
        .unwrap();

    // Case 1: error on the very first candidate (nothing processed) returns Err.
    store
        .insert_state_node(&make_node(
            "S_first_err",
            "ws-a",
            "agent-a",
            "claude",
            "tree_err_first",
            vec![],
            100,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();
    git.set_merge_error("tree_err_first", Some("transient git failure"));

    let engine = ShadowGateEngine::new(
        &repo_root,
        store.clone(),
        git.clone(),
        RelayConfig::default(),
    );

    let err = engine.run_queue().unwrap_err();
    assert!(matches!(err, RlyError::Git { .. }));
    // Failed-to-process candidate remains pending in the queue for the next run.
    assert_eq!(
        store
            .get_state_node("S_first_err")
            .unwrap()
            .unwrap()
            .verification,
        VerificationState::Queued
    );

    // Case 2: clear the first error, add two more candidates where the second errors mid-queue.
    git.set_merge_error("tree_err_first", None);
    git.add_merge_rule(
        "tree_head_0",
        "tree_head_0",
        "tree_err_first",
        MergeTreeOutcome::Conflict {
            conflicts: vec![ConflictDetail {
                file_path: "src/a.rs".to_string(),
                message: "conflict".to_string(),
                conflict_markers: None,
            }],
            raw_output: "CONFLICT in src/a.rs".to_string(),
        },
    );
    store
        .insert_state_node(&make_node(
            "S_mid_err",
            "ws-b",
            "agent-b",
            "claude",
            "tree_err_mid",
            vec![],
            200,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S_tail",
            "ws-c",
            "agent-c",
            "agy",
            "tree_tail",
            vec![],
            300,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();
    git.set_merge_error("tree_err_mid", Some("mid-queue git failure"));

    // `KNOWN-LIMITS.md` 6.22: the run goes on past the state it cannot run, and says so. It
    // used to stop there, so a state whose error stayed held up every newer one, and the error
    // was dropped.
    let partial = engine
        .run_queue()
        .expect("an error between verdicts is no reason to give none");
    let verdicts: Vec<(&str, bool)> = partial
        .processed
        .iter()
        .map(|r| (r.state_node_id.as_str(), r.state.is_integrated()))
        .collect();
    assert_eq!(verdicts, [("S_first_err", false), ("S_tail", true)]);
    assert!(matches!(
        partial.processed[0].state,
        VerificationState::Conflict(_)
    ));
    assert_eq!(partial.not_run.len(), 1, "{:?}", partial.not_run);
    assert_eq!(
        partial.not_run[0].state_node_id.as_deref(),
        Some("S_mid_err")
    );
    assert_eq!(partial.not_run[0].workspace_id.as_deref(), Some("ws-b"));
    assert!(partial.not_run[0].error.contains("mid-queue git failure"));
    let summary = partial.not_run_summary().expect("summary");
    assert!(
        summary.contains("state S_mid_err") && summary.contains("mid-queue"),
        "{summary}"
    );

    // The state that was not run stays queued, alone.
    let remaining_ids: Vec<String> = store
        .list_ready_queue()
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .collect();
    assert_eq!(remaining_ids, vec!["S_mid_err"]);
    // Alone it reaches no verdict, and the run ends in the error itself.
    assert!(matches!(
        engine.run_queue().unwrap_err(),
        RlyError::Git { .. }
    ));

    // Once the error clears, the next run takes it.
    git.set_merge_error("tree_err_mid", None);
    let follow_up = engine.run_queue().unwrap();
    let follow_up_ids: Vec<&str> = follow_up
        .processed
        .iter()
        .map(|r| r.state_node_id.as_str())
        .collect();
    assert_eq!(follow_up_ids, vec!["S_mid_err"]);
    assert!(follow_up.not_run.is_empty());
    assert_eq!(follow_up.not_run_summary(), None);
    assert!(store.list_ready_queue().unwrap().is_empty());
}

/// A workspace's states build on each other: behind one that the gate could not run, the later
/// ones of that workspace wait, and the other workspaces go on (6.22).
#[test]
fn behind_a_state_that_cannot_be_run_only_its_own_workspace_waits() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(tmp.path().to_path_buf()));
    for ws in ["ws-a", "ws-b"] {
        store
            .insert_workspace(&make_workspace(ws, ws, "tree_head_0"))
            .unwrap();
    }
    let queued = |id: &str, ws: &str, tree: &str, parents: Vec<&str>, at: u64| {
        let unverified = VerificationState::Unverified;
        let node = make_node(
            id, ws, ws, "claude", tree, parents, at as _, true, unverified,
        );
        store.insert_state_node(&node).unwrap();
    };
    queued("A1", "ws-a", "tree_a1", vec![], 100);
    queued("A2", "ws-a", "tree_a2", vec!["A1"], 200);
    // With this one there are as many as a run without a verdict gives up after, but two of them
    // were not tried.
    queued("A3", "ws-a", "tree_a3", vec!["A2"], 250);
    queued("B1", "ws-b", "tree_b1", vec![], 300);
    git.set_merge_error("tree_a1", Some("object is corrupt"));

    let engine = ShadowGateEngine::new(
        tmp.path(),
        store.clone(),
        git.clone(),
        RelayConfig::default(),
    );
    let run = engine.run_queue().unwrap();
    let verdicts: Vec<&str> = run
        .processed
        .iter()
        .map(|r| r.state_node_id.as_str())
        .collect();
    assert_eq!(verdicts, ["B1"]);
    assert!(run.processed[0].state.is_integrated());
    let not_run: Vec<(&str, &str)> = run
        .not_run
        .iter()
        .map(|f| (f.state_node_id.as_deref().unwrap(), f.error.as_str()))
        .collect();
    assert_eq!(not_run.len(), 3, "{not_run:?}");
    assert_eq!(not_run[0].0, "A1");
    assert!(not_run[0].1.contains("object is corrupt"), "{not_run:?}");
    for (waiting, id) in not_run[1..].iter().zip(["A2", "A3"]) {
        assert_eq!(waiting.0, id);
        assert!(waiting.1.contains("waits for state A1"), "{not_run:?}");
    }
    // Those two were not merged at all.
    assert!(git
        .merge_calls()
        .iter()
        .all(|call| call.theirs != "tree_a2" && call.theirs != "tree_a3"));
    for id in ["A1", "A2", "A3"] {
        let node = store.get_state_node(id).unwrap().unwrap();
        assert!(node.verification.is_pending_gate(), "{id}: {node:?}");
    }
}

/// When nothing runs, a run does not go through the whole queue to learn it again and again.
#[test]
fn a_run_without_a_verdict_stops_after_a_few_errors() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(tmp.path().to_path_buf()));
    for n in 0..6u64 {
        let ws = format!("ws-{n}");
        let tree = format!("tree_{n}");
        store
            .insert_workspace(&make_workspace(&ws, &ws, "tree_head_0"))
            .unwrap();
        let unverified = VerificationState::Unverified;
        let at = (100 * (n + 1)) as _;
        let node = make_node(
            &format!("S{n}"),
            &ws,
            &ws,
            "claude",
            &tree,
            vec![],
            at,
            true,
            unverified,
        );
        store.insert_state_node(&node).unwrap();
        git.set_merge_error(&tree, Some("disk is full"));
    }
    let engine = ShadowGateEngine::new(
        tmp.path(),
        store.clone(),
        git.clone(),
        RelayConfig::default(),
    );
    let err = engine.run_queue().unwrap_err();
    assert!(err.to_string().contains("disk is full"), "{err}");
    assert_eq!(git.merge_calls().len(), 3);
    assert_eq!(store.list_ready_queue().unwrap().len(), 6);
}

// ---------------------------------------------------------------------------
// Tests: Deliverable (4) Wave 4 Cancellable Verification & Process-Tree Reaping
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, INVALID_HANDLE_VALUE, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return false;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let mut exit_code: u32 = 0;
    let ok = unsafe { GetExitCodeProcess(handle, &raw mut exit_code) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    ok != 0 && exit_code == STILL_ACTIVE as u32
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(raw, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Not a test: the processes the Windows reaping tests start, run from this same test binary.
/// It is up in milliseconds, where PowerShell could outlast a 4s or 8s limit on a loaded
/// machine before there was anything to reap.
#[cfg(windows)]
#[test]
#[ignore = "fixture process of the reaping tests"]
// The sleeper is left running on purpose: reaping it is what the callers test.
#[allow(clippy::zombie_processes)]
fn reaping_fixture() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let (Ok(pid_file), Ok(tail)) = (
        std::env::var("RLY_FIXTURE_PID_FILE"),
        std::env::var("RLY_FIXTURE_TAIL"),
    ) else {
        return;
    };
    let mut sleeper = Command::new("ping.exe");
    sleeper.args(["-n", "60", "127.0.0.1"]);
    if tail == "tree" {
        sleeper
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }
    let child = sleeper.spawn().unwrap();

    let pid_file = PathBuf::from(pid_file);
    let tmp = pid_file.with_extension("tmp");
    if tail == "tree" {
        let pids = format!("{} {}", std::process::id(), child.id());
        fs::write(&tmp, pids).unwrap();
    } else {
        writeln!(std::io::stdout(), "shell-done").unwrap();
        fs::write(&tmp, format!("{}.", child.id())).unwrap();
    }
    fs::rename(&tmp, &pid_file).unwrap();

    match tail.strip_prefix("exit ") {
        Some(code) => std::process::exit(code.parse().unwrap()),
        None => thread::sleep(Duration::from_secs(60)),
    }
}

#[cfg(windows)]
fn reaping_fixture_command(pid_file: &Path, tail: &str) -> String {
    let exe = std::env::current_exe().unwrap();
    format!(
        "set \"RLY_FIXTURE_PID_FILE={}\"&& set \"RLY_FIXTURE_TAIL={tail}\"&& \"{}\" --exact tests::reaping_fixture --ignored --nocapture",
        pid_file.display(),
        exe.display()
    )
}

/// Verification command that spawns a grandchild sleeping process, atomically writes
/// `<child_pid> <grandchild_pid>` to `pid_file`, and then sleeps for 60s.
#[cfg(windows)]
fn spawn_tree_sleeper_command(pid_file: &Path) -> String {
    reaping_fixture_command(pid_file, "tree")
}

#[cfg(unix)]
fn spawn_tree_sleeper_command(pid_file: &Path) -> String {
    let tmp_file = pid_file.with_extension("tmp");
    format!(
        "sleep 60 & echo \"$$ $!\" > '{}' && mv '{}' '{}' && wait",
        tmp_file.display(),
        tmp_file.display(),
        pid_file.display(),
    )
}

/// A folder outside the shadow workspace that the verification command may write its markers
/// to: it runs confined on Windows (`sandbox.rs`).
fn open_to_the_command(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    #[cfg(windows)]
    crate::sandbox::windows::label_tree(dir, crate::sandbox::windows::OPEN, &|| false).unwrap();
}

fn wait_for_pid_pair(pid_file: &Path, timeout: Duration) -> (u32, u32) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(pid_file) {
            let nums: Vec<u32> = text
                .split_whitespace()
                .filter_map(|part| part.parse::<u32>().ok())
                .collect();
            if nums.len() >= 2 {
                return (nums[0], nums[1]);
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "timed out waiting for verifier pid file `{}` to appear",
        pid_file.display()
    );
}

#[test]
fn cancel_in_flight_verification_reaps_process_tree_and_leaves_candidate_queued() {
    use std::time::Instant;

    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();
    open_to_the_command(&repo_root.join("markers"));
    let pid_file = repo_root.join("markers").join("verifier-pids.txt");

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    git.set_tree_file("tree_head_0", "state.txt", "green-base\n");
    git.set_tree_file("tree_merged_slow", "state.txt", "candidate-unverified\n");
    git.add_merge_rule(
        "tree_head_0",
        "tree_head_0",
        "tree_slow",
        MergeTreeOutcome::Clean {
            tree_sha: "tree_merged_slow".to_string(),
        },
    );

    store
        .insert_workspace(&make_workspace("ws-slow", "ws-slow", "tree_head_0"))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S_slow",
            "ws-slow",
            "agent-slow",
            "claude",
            "tree_slow",
            vec![],
            100,
            true,
            VerificationState::Queued,
        ))
        .unwrap();

    let mut config = RelayConfig::default();
    config.verification.command = spawn_tree_sleeper_command(&pid_file);
    config.verification.timeout_secs = 60;

    let engine = Arc::new(ShadowGateEngine::new(
        &repo_root,
        store.clone(),
        git.clone(),
        config,
    ));

    let runner_engine = Arc::clone(&engine);
    let handle = thread::spawn(move || runner_engine.run_queue());

    // Wait until both the verifier child and its grandchild process are spawned and alive.
    let (child_pid, grandchild_pid) = wait_for_pid_pair(&pid_file, Duration::from_secs(15));
    assert!(
        is_pid_alive(child_pid),
        "verifier child {child_pid} should be alive"
    );
    assert!(
        is_pid_alive(grandchild_pid),
        "verifier grandchild {grandchild_pid} should be alive"
    );

    let cancel_start = Instant::now();
    engine.cancel();
    assert!(engine.is_cancelled());

    let outcome = handle
        .join()
        .expect("gate thread should not panic")
        .expect("cancelled gate run should return Ok");
    let elapsed = cancel_start.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "cancelled verification must return promptly, took {elapsed:?}"
    );
    assert!(
        outcome.processed.is_empty(),
        "cancelled candidate must not be reported as processed"
    );
    assert_eq!(outcome.shadow_main_tree_sha, "tree_head_0");

    // Process tree (both child and grandchild) must be dead once run_queue returns.
    let reap_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < reap_deadline
        && (is_pid_alive(child_pid) || is_pid_alive(grandchild_pid))
    {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !is_pid_alive(child_pid),
        "verifier child {child_pid} was not reaped on cancel"
    );
    assert!(
        !is_pid_alive(grandchild_pid),
        "verifier grandchild {grandchild_pid} was not reaped on cancel"
    );

    // Candidate stays Queued; no failure/conflict recorded, no #gate-events posted, shadow-main untouched.
    assert_eq!(
        store
            .get_state_node("S_slow")
            .unwrap()
            .unwrap()
            .verification,
        VerificationState::Queued
    );
    assert_eq!(store.list_ready_queue().unwrap().len(), 1);
    assert!(store.list_verification_runs(None).unwrap().is_empty());
    assert!(store
        .list_messages(Some(GATE_EVENTS_CHANNEL))
        .unwrap()
        .is_empty());
    assert_eq!(
        git.resolve_ref(SHADOW_MAIN_REF).unwrap().as_deref(),
        Some("tree_head_0")
    );

    // `.relay/shadow/` was restored to the last green `shadow_main` tree.
    assert_eq!(
        fs::read_to_string(repo_root.join(".relay/shadow/state.txt")).unwrap(),
        "green-base\n"
    );
    let mats: Vec<String> = git
        .materialize_calls()
        .into_iter()
        .map(|m| m.tree_sha)
        .collect();
    assert_eq!(mats, vec!["tree_head_0", "tree_merged_slow", "tree_head_0"]);

    // Calling `run_queue()` while still cancelled returns immediately without starting work.
    let skipped = engine.run_queue().unwrap();
    assert!(skipped.processed.is_empty());
    assert_eq!(
        git.materialize_calls().len(),
        3,
        "already-cancelled run_queue must not rematerialize shadow workspace"
    );
}

#[test]
fn run_queue_with_cancel_preserves_completed_candidates_and_leaves_remaining_queued() {
    use std::sync::atomic::AtomicBool;

    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();
    open_to_the_command(&repo_root.join("markers"));
    let pid_file = repo_root.join("markers").join("second-pids.txt");

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));

    // First candidate finishes fast (marker file exists); second candidate sleeps until cancelled.
    git.set_tree_file("tree_head_0", "mode.txt", "base\n");
    git.set_tree_file("tree_m1", "mode.txt", "FAST\n");
    git.set_tree_file("tree_m2", "mode.txt", "SLOW\n");
    git.set_tree_file("tree_m3", "mode.txt", "FAST\n");

    git.add_merge_rule(
        "tree_head_0",
        "tree_head_0",
        "tree_1",
        MergeTreeOutcome::Clean {
            tree_sha: "tree_m1".to_string(),
        },
    );
    git.add_merge_rule(
        "tree_head_0",
        "tree_m1",
        "tree_2",
        MergeTreeOutcome::Clean {
            tree_sha: "tree_m2".to_string(),
        },
    );
    git.add_merge_rule(
        "tree_head_0",
        "tree_m1",
        "tree_3",
        MergeTreeOutcome::Clean {
            tree_sha: "tree_m3".to_string(),
        },
    );

    for ws in ["ws-1", "ws-2", "ws-3"] {
        store
            .insert_workspace(&make_workspace(ws, ws, "tree_head_0"))
            .unwrap();
    }
    store
        .insert_state_node(&make_node(
            "S1",
            "ws-1",
            "agent-1",
            "claude",
            "tree_1",
            vec![],
            100,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S2",
            "ws-2",
            "agent-2",
            "claude",
            "tree_2",
            vec![],
            200,
            true,
            VerificationState::Unverified,
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S3",
            "ws-3",
            "agent-3",
            "agy",
            "tree_3",
            vec![],
            300,
            true,
            VerificationState::Queued,
        ))
        .unwrap();

    let slow_cmd = spawn_tree_sleeper_command(&pid_file);
    #[cfg(windows)]
    let cmd = format!("findstr /C:\"FAST\" mode.txt >NUL || {slow_cmd}");
    #[cfg(unix)]
    let cmd = format!("grep -q FAST mode.txt || ({slow_cmd})");

    let mut config = RelayConfig::default();
    config.verification.command = cmd;
    config.verification.timeout_secs = 60;

    let engine = Arc::new(ShadowGateEngine::new(
        &repo_root,
        store.clone(),
        git.clone(),
        config,
    ));

    let cancel = Arc::new(AtomicBool::new(false));
    let runner_engine = Arc::clone(&engine);
    let runner_cancel = Arc::clone(&cancel);
    let handle = thread::spawn(move || runner_engine.run_queue_with_cancel(&runner_cancel));

    // Wait until S1 has passed and S2's slow verification is in flight.
    let (child_pid, grandchild_pid) = wait_for_pid_pair(&pid_file, Duration::from_secs(15));
    cancel.store(true, Ordering::SeqCst);

    let outcome = handle.join().unwrap().unwrap();
    assert_eq!(outcome.processed.len(), 1);
    assert_eq!(outcome.processed[0].state_node_id, "S1");
    assert!(outcome.processed[0].state.is_integrated());
    assert_eq!(outcome.shadow_main_tree_sha, "tree_m1");

    // External cancel flag does NOT set the engine's persistent cancel flag.
    assert!(!engine.is_cancelled());

    let reap_deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < reap_deadline
        && (is_pid_alive(child_pid) || is_pid_alive(grandchild_pid))
    {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(!is_pid_alive(child_pid));
    assert!(!is_pid_alive(grandchild_pid));

    // S2 was started then cancelled -> stays Queued; S3 was never started -> stays Queued.
    assert_eq!(
        store.get_state_node("S2").unwrap().unwrap().verification,
        VerificationState::Queued
    );
    assert_eq!(
        store.get_state_node("S3").unwrap().unwrap().verification,
        VerificationState::Queued
    );
    assert_eq!(store.list_ready_queue().unwrap().len(), 2);
    assert_eq!(
        fs::read_to_string(repo_root.join(".relay/shadow/mode.txt")).unwrap(),
        "FAST\n"
    );

    // After resetting cancel (and updating S2's merged tree to FAST), a follow-up run drains both.
    git.set_tree_file("tree_m2", "mode.txt", "FAST\n");
    git.add_merge_rule(
        "tree_head_0",
        "tree_m2",
        "tree_3",
        MergeTreeOutcome::Clean {
            tree_sha: "tree_m3".to_string(),
        },
    );
    let resumed = engine.run_queue().unwrap();
    let resumed_ids: Vec<&str> = resumed
        .processed
        .iter()
        .map(|r| r.state_node_id.as_str())
        .collect();
    assert_eq!(resumed_ids, vec!["S2", "S3"]);
    assert!(store.list_ready_queue().unwrap().is_empty());
}

#[test]
fn timeout_verification_reaps_process_tree_and_marks_failed_124() {
    use std::time::Instant;

    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();
    open_to_the_command(&repo_root.join("markers"));
    let pid_file = repo_root.join("markers").join("timeout-pids.txt");

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    git.set_tree_file("tree_head_0", "x.txt", "ok\n");
    git.add_merge_rule(
        "tree_head_0",
        "tree_head_0",
        "tree_hang",
        MergeTreeOutcome::Clean {
            tree_sha: "tree_merged_hang".to_string(),
        },
    );

    store
        .insert_workspace(&make_workspace("ws-hang", "ws-hang", "tree_head_0"))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S_hang",
            "ws-hang",
            "agent-hang",
            "claude",
            "tree_hang",
            vec![],
            100,
            true,
            VerificationState::Queued,
        ))
        .unwrap();

    let mut config = RelayConfig::default();
    config.verification.command = spawn_tree_sleeper_command(&pid_file);
    config.verification.timeout_secs = 4;

    let engine = Arc::new(ShadowGateEngine::new(
        &repo_root,
        store.clone(),
        git.clone(),
        config,
    ));

    let runner_engine = Arc::clone(&engine);
    let handle = thread::spawn(move || runner_engine.run_queue());

    // Confirm both child and grandchild actually started before the 4s timeout hits.
    let (child_pid, grandchild_pid) = wait_for_pid_pair(&pid_file, Duration::from_secs(10));

    let outcome = handle.join().unwrap().unwrap();
    assert_eq!(outcome.processed.len(), 1);
    match &outcome.processed[0].state {
        VerificationState::Failed(report) => {
            assert_eq!(report.exit_code, 124);
            assert!(
                report.stderr.contains("timed out after 4s"),
                "expected timeout message in stderr, got: {:?}",
                report.stderr
            );
        }
        other => panic!("expected Failed(124) on timeout, got {other:?}"),
    }

    let reap_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < reap_deadline
        && (is_pid_alive(child_pid) || is_pid_alive(grandchild_pid))
    {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !is_pid_alive(child_pid),
        "timed-out child {child_pid} was not reaped"
    );
    assert!(
        !is_pid_alive(grandchild_pid),
        "timed-out grandchild {grandchild_pid} was not reaped"
    );
}

#[test]
fn reset_cancel_allows_subsequent_run_queue_to_proceed() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    store
        .insert_workspace(&make_workspace("ws-1", "ws-1", "tree_head_0"))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S1",
            "ws-1",
            "agent-1",
            "claude",
            "tree_1",
            vec![],
            100,
            true,
            VerificationState::Queued,
        ))
        .unwrap();

    let engine = ShadowGateEngine::new(&repo_root, store.clone(), git, RelayConfig::default());

    let flag = engine.cancel_flag();
    flag.store(true, Ordering::SeqCst);
    assert!(engine.is_cancelled());
    let skipped = engine.run_queue().unwrap();
    assert!(skipped.processed.is_empty());
    assert_eq!(
        store.get_state_node("S1").unwrap().unwrap().verification,
        VerificationState::Queued
    );

    engine.reset_cancel();
    assert!(!engine.is_cancelled());
    let outcome = engine.run_queue().unwrap();
    assert_eq!(outcome.processed.len(), 1);
    assert!(outcome.processed[0].state.is_integrated());
}

// ---------------------------------------------------------------------------
// Tests: Deliverable (5) Wave 4 PromoteConflict & Non-HEAD Shadow Base
// ---------------------------------------------------------------------------

#[test]
fn selective_promote_returns_promote_conflict_on_merge_conflict_and_excluded_dependencies() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();

    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    git.update_ref(SHADOW_MAIN_REF, "tree_shadow_all").unwrap();

    // 1. Direct merge conflict between selective workspace delta and target branch tree.
    store
        .insert_workspace(&make_workspace("ws-conflict", "ws-conflict", "tree_head_0"))
        .unwrap();
    store
        .insert_workspace(&make_workspace("ws-other", "ws-other", "tree_head_0"))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S_conf",
            "ws-conflict",
            "worker-1",
            "claude",
            "tree_ws_conf",
            vec![],
            100,
            true,
            VerificationState::Integrated(ok_report("")),
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S_other",
            "ws-other",
            "worker-2",
            "agy",
            "tree_ws_other",
            vec![],
            150,
            true,
            VerificationState::Integrated(ok_report("")),
        ))
        .unwrap();

    // Upstream advances HEAD so selective promote must 3-way merge against new HEAD.
    git.set_head("commit_upstream", "tree_upstream");
    git.add_merge_rule(
        "tree_head_0",
        "tree_upstream",
        "tree_ws_conf",
        MergeTreeOutcome::Conflict {
            conflicts: vec![ConflictDetail {
                file_path: "notes.txt".to_string(),
                message: "CONFLICT (content): Merge conflict in notes.txt".to_string(),
                conflict_markers: None,
            }],
            raw_output: "CONFLICT in notes.txt".to_string(),
        },
    );

    let engine = ShadowGateEngine::new(
        &repo_root,
        store.clone(),
        git.clone(),
        RelayConfig::default(),
    );

    let err = engine
        .promote(&PromoteRequest {
            workspace_id: Some("ws-conflict".to_string()),
            target_branch: Some("release".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap_err();
    assert!(
        matches!(err, RlyError::PromoteConflict(ref msg) if msg.contains("notes.txt")),
        "expected PromoteConflict naming notes.txt, got: {err:?}"
    );

    // 2. Forked workspace depending on an excluded unpromoted state via DAG parent -> PromoteConflict.
    store
        .insert_workspace(&make_workspace("ws-fork", "ws-fork", "tree_ws_other"))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S_fork",
            "ws-fork",
            "worker-3",
            "claude",
            "tree_ws_fork",
            vec!["S_other"],
            200,
            true,
            VerificationState::Integrated(ok_report("")),
        ))
        .unwrap();

    let dep_err = engine
        .promote(&PromoteRequest {
            workspace_id: Some("ws-fork".to_string()),
            target_branch: Some("release".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap_err();
    assert!(
        matches!(dep_err, RlyError::PromoteConflict(ref msg) if msg.contains("S_other")),
        "expected PromoteConflict naming excluded dependency S_other, got: {dep_err:?}"
    );

    // 3. Tree-only dependency without parent link -> PromoteConflict.
    store
        .insert_workspace(&make_workspace(
            "ws-tree-dep",
            "ws-tree-dep",
            "tree_ws_other",
        ))
        .unwrap();
    store
        .insert_state_node(&make_node(
            "S_tree_dep",
            "ws-tree-dep",
            "worker-4",
            "claude",
            "tree_ws_tree_dep",
            vec![],
            250,
            true,
            VerificationState::Integrated(ok_report("")),
        ))
        .unwrap();

    let tree_dep_err = engine
        .promote(&PromoteRequest {
            workspace_id: Some("ws-tree-dep".to_string()),
            target_branch: Some("release".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap_err();
    assert!(
        matches!(tree_dep_err, RlyError::PromoteConflict(ref msg) if msg.contains("S_other")),
        "expected PromoteConflict naming base-tree dependency S_other, got: {tree_dep_err:?}"
    );

    // Once `ws-other` (S_other) is promoted first, `ws-fork` no longer depends on an excluded
    // unpromoted state and can be selectively promoted, once the gate has passed the tree.
    let other = PromoteRequest {
        workspace_id: Some("ws-other".to_string()),
        target_branch: Some("release".to_string()),
        ..PromoteRequest::default()
    };
    let unverified = engine.promote(&other).unwrap_err();
    assert!(
        matches!(unverified, RlyError::PromoteConflict(ref msg) if msg.contains("`release`")),
        "got: {unverified:?}"
    );
    assert!(git.commits().is_empty());
    record_green(
        store.as_ref(),
        "S_other",
        "merged_tree_upstream_with_tree_ws_other",
    );
    record_green(
        store.as_ref(),
        "S_fork",
        "merged_tree_upstream_with_tree_ws_fork",
    );
    let res_other = engine.promote(&other).unwrap();
    assert_eq!(res_other.promoted_state_ids, vec!["S_other"]);

    let res_fork = engine
        .promote(&PromoteRequest {
            workspace_id: Some("ws-fork".to_string()),
            target_branch: Some("release".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap();
    assert_eq!(res_fork.promoted_state_ids, vec!["S_fork"]);
}

fn run_git_cmd(repo: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .expect("git command should execute");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_real_git_repo(repo: &Path, initial_check_txt: &str) {
    run_git_cmd(repo, &["init"]);
    run_git_cmd(repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    // The tests compare file contents byte for byte, whatever the machine's Git is set to.
    run_git_cmd(repo, &["config", "core.autocrlf", "false"]);
    run_git_cmd(repo, &["config", "user.name", "Relay Test"]);
    run_git_cmd(repo, &["config", "user.email", "relay@test.local"]);
    fs::write(repo.join("check.txt"), initial_check_txt).unwrap();
    run_git_cmd(repo, &["add", "check.txt"]);
    run_git_cmd(repo, &["commit", "-m", "initial commit"]);
}

/// `KNOWN-LIMITS.md` 1.9: the Git queries of `ancestry.rs` with the repository root as
/// `std::fs::canonicalize` gives it on Windows (`\\?\C:\...`), which Git refuses as a folder
/// to work in.
#[cfg(windows)]
#[test]
fn the_git_queries_of_the_gate_work_from_a_verbatim_repository_root() {
    use crate::ancestry;

    let tmp = TempDir::new().unwrap();
    init_real_git_repo(tmp.path(), "GREEN 1\n");
    let root = fs::canonicalize(tmp.path()).unwrap();
    assert!(root.to_string_lossy().starts_with(r"\\?\"), "{root:?}");
    let plain = tmp.path();

    let first = run_git_cmd(plain, &["rev-parse", "HEAD"]);
    run_git_cmd(plain, &["checkout", "-q", "-b", "Side"]);
    fs::write(plain.join("side.txt"), "side\n").unwrap();
    run_git_cmd(plain, &["add", "side.txt"]);
    run_git_cmd(plain, &["commit", "-q", "-m", "side"]);
    let side = run_git_cmd(plain, &["rev-parse", "HEAD"]);
    run_git_cmd(plain, &["checkout", "-q", "main"]);
    fs::write(plain.join("main.txt"), "main\n").unwrap();
    run_git_cmd(plain, &["add", "main.txt"]);
    run_git_cmd(plain, &["commit", "-q", "-m", "main"]);
    let main = run_git_cmd(plain, &["rev-parse", "HEAD"]);

    assert!(ancestry::is_ancestor(&root, &first, &main).unwrap());
    assert!(!ancestry::is_ancestor(&root, &side, &main).unwrap());
    assert_eq!(
        ancestry::commit_tree_sha(&root, &main).unwrap(),
        Some(run_git_cmd(plain, &["rev-parse", "HEAD^{tree}"]))
    );
    let merged = ancestry::merge_commits(&root, &main, &side).unwrap();
    let merged = merged.expect("the two branches merge");
    let files = run_git_cmd(plain, &["ls-tree", "--name-only", &merged]);
    assert_eq!(
        files.lines().collect::<Vec<_>>(),
        ["check.txt", "main.txt", "side.txt"]
    );

    assert!(ancestry::ignores_case(&root).unwrap());
    assert_eq!(
        ancestry::existing_branch_name(&root, "side", true).unwrap(),
        "Side"
    );
    assert_eq!(
        ancestry::checked_out_elsewhere(&root, "side", true).unwrap(),
        None
    );
    let other = TempDir::new().unwrap();
    let linked = other.path().join("linked");
    run_git_cmd(
        plain,
        &["worktree", "add", "-q", &linked.to_string_lossy(), "Side"],
    );
    let elsewhere = ancestry::checked_out_elsewhere(&root, "side", true).unwrap();
    let elsewhere = elsewhere.expect("the linked worktree has the branch");
    assert_eq!(
        fs::canonicalize(elsewhere).unwrap(),
        fs::canonicalize(&linked).unwrap()
    );
    // This checkout itself has `main`: that is not "elsewhere", also when asked with this root.
    assert_eq!(
        ancestry::checked_out_elsewhere(&root, "main", true).unwrap(),
        None
    );
}

#[test]
fn promote_to_non_checked_out_branch_preserves_shadow_base_on_followup_same_line_edit() {
    use rly_core::{GitCliPlumbing, SqliteStateStore};

    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();
    init_real_git_repo(&repo_root, "GREEN 1\n");

    let git = Arc::new(GitCliPlumbing::new(&repo_root).unwrap());
    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let base_tree = git.head_tree_sha().unwrap();
    let head_before = git.head_commit_sha().unwrap();

    let ws_path = repo_root.join(".relay/workspaces/ws-1");
    git.materialize_tree("ws-1", &ws_path, &base_tree).unwrap();
    let mut ws = make_workspace("ws-1", "ws-1", &base_tree);
    ws.path = ws_path.clone();
    store.insert_workspace(&ws).unwrap();

    let engine = ShadowGateEngine::new(
        &repo_root,
        store.clone(),
        git.clone(),
        RelayConfig::default(),
    );

    // 1. Edit check.txt, checkpoint ready, integrate through the gate.
    fs::write(ws_path.join("check.txt"), "GREEN 2\n").unwrap();
    let tree_1 = git.checkpoint_tree("ws-1", &ws_path, "S1").unwrap();
    store
        .insert_state_node(&make_node(
            "S1",
            "ws-1",
            "agent-1",
            "claude",
            &tree_1,
            vec![],
            100,
            true,
            VerificationState::Queued,
        ))
        .unwrap();
    let run1 = engine.run_queue().unwrap();
    assert_eq!(run1.processed.len(), 1);
    assert!(run1.processed[0].state.is_integrated());
    assert_eq!(run1.processed[0].reverify_target, None);

    // 2. Promote to non-checked-out branch `release` while `main` stays checked out at `GREEN 1`.
    let prom1 = engine
        .promote(&PromoteRequest {
            target_branch: Some("release".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap();
    assert_eq!(prom1.branch, "release");
    assert_eq!(prom1.promoted_state_ids, vec!["S1"]);
    assert_eq!(git.current_branch().unwrap(), "main");
    assert_eq!(git.head_commit_sha().unwrap(), head_before);
    assert_eq!(
        fs::read_to_string(repo_root.join("check.txt")).unwrap(),
        "GREEN 1\n"
    );

    // 3. Edit the EXACT SAME LINE of check.txt in the same workspace, checkpoint ready, run gate.
    //    Regression: previously `ensure_shadow_workspace_inner` reset shadow-main back to HEAD
    //    (`GREEN 1`), turning this follow-up edit into a 3-way CONFLICT (`GREEN 2` -> `GREEN 1`
    //    vs `GREEN 2` -> `GREEN 3`).
    fs::write(ws_path.join("check.txt"), "GREEN 3\n").unwrap();
    let tree_2 = git.checkpoint_tree("ws-1", &ws_path, "S2").unwrap();
    store
        .insert_state_node(&make_node(
            "S2",
            "ws-1",
            "agent-1",
            "claude",
            &tree_2,
            vec!["S1"],
            200,
            true,
            VerificationState::Queued,
        ))
        .unwrap();

    let run2 = engine.run_queue().unwrap();
    assert_eq!(run2.processed.len(), 1);
    assert!(
        run2.processed[0].state.is_integrated(),
        "follow-up same-line edit after non-HEAD promote must integrate cleanly, got: {:?}",
        run2.processed[0].state
    );
    assert_eq!(
        fs::read_to_string(repo_root.join(".relay/shadow/check.txt")).unwrap(),
        "GREEN 3\n"
    );

    // 4. Promote S2 onto `release` -> chains onto prom1 and contains `GREEN 3`.
    let prom2 = engine
        .promote(&PromoteRequest {
            target_branch: Some("release".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap();
    assert_eq!(prom2.branch, "release");
    assert_eq!(prom2.promoted_state_ids, vec!["S2"]);
    let release_content = run_git_cmd(&repo_root, &["show", "refs/heads/release:check.txt"]);
    assert_eq!(release_content, "GREEN 3");
    let parent_of_prom2 = run_git_cmd(&repo_root, &["rev-parse", "refs/heads/release^"]);
    assert_eq!(parent_of_prom2, prom1.commit_sha);

    // 5. Once `release` is merged into `main` (HEAD moves) and another commit lands on `main`,
    //    an idle shadow-main picks up the new `main` HEAD cleanly.
    run_git_cmd(&repo_root, &["merge", "--ff-only", "release"]);
    fs::write(repo_root.join("extra.txt"), "from main\n").unwrap();
    run_git_cmd(&repo_root, &["add", "extra.txt"]);
    run_git_cmd(&repo_root, &["commit", "-m", "user commit on main"]);

    let shadow_path = engine.ensure_shadow_workspace().unwrap();
    assert_eq!(
        fs::read_to_string(shadow_path.join("extra.txt")).unwrap(),
        "from main\n"
    );
    assert_eq!(
        fs::read_to_string(shadow_path.join("check.txt")).unwrap(),
        "GREEN 3\n"
    );
}

#[test]
fn promote_to_checked_out_branch_syncs_head_and_picks_up_subsequent_commits() {
    use rly_core::{GitCliPlumbing, SqliteStateStore};

    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();
    init_real_git_repo(&repo_root, "GREEN 1\n");

    let git = Arc::new(GitCliPlumbing::new(&repo_root).unwrap());
    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let base_tree = git.head_tree_sha().unwrap();

    let ws_path = repo_root.join(".relay/workspaces/ws-1");
    git.materialize_tree("ws-1", &ws_path, &base_tree).unwrap();
    let mut ws = make_workspace("ws-1", "ws-1", &base_tree);
    ws.path = ws_path.clone();
    store.insert_workspace(&ws).unwrap();

    let engine = ShadowGateEngine::new(
        &repo_root,
        store.clone(),
        git.clone(),
        RelayConfig::default(),
    );

    // 1. Integrate S1 (`GREEN 2`) and promote directly onto checked-out branch `main`.
    fs::write(ws_path.join("check.txt"), "GREEN 2\n").unwrap();
    let tree_1 = git.checkpoint_tree("ws-1", &ws_path, "S1").unwrap();
    store
        .insert_state_node(&make_node(
            "S1",
            "ws-1",
            "agent-1",
            "claude",
            &tree_1,
            vec![],
            100,
            true,
            VerificationState::Queued,
        ))
        .unwrap();
    assert!(engine.run_queue().unwrap().processed[0]
        .state
        .is_integrated());

    let prom1 = engine.promote(&PromoteRequest::default()).unwrap();
    assert_eq!(prom1.branch, "main");
    assert_eq!(
        fs::read_to_string(repo_root.join("check.txt")).unwrap(),
        "GREEN 2\n"
    );

    // 2. User makes a canonical commit on `main` touching another file (`docs.txt`).
    fs::write(repo_root.join("docs.txt"), "canonical docs\n").unwrap();
    run_git_cmd(&repo_root, &["add", "docs.txt"]);
    run_git_cmd(&repo_root, &["commit", "-m", "docs on main"]);

    // 3. Same workspace edits the same line of `check.txt` -> `GREEN 3`; gate MUST pick up
    //    `docs.txt` from `main` AND merge `GREEN 2 -> GREEN 3` cleanly!
    fs::write(ws_path.join("check.txt"), "GREEN 3\n").unwrap();
    let tree_2 = git.checkpoint_tree("ws-1", &ws_path, "S2").unwrap();
    store
        .insert_state_node(&make_node(
            "S2",
            "ws-1",
            "agent-1",
            "claude",
            &tree_2,
            vec!["S1"],
            200,
            true,
            VerificationState::Queued,
        ))
        .unwrap();

    let run2 = engine.run_queue().unwrap();
    assert_eq!(run2.processed.len(), 1);
    assert!(
        run2.processed[0].state.is_integrated(),
        "expected clean integration on top of updated main, got: {:?}",
        run2.processed[0].state
    );
    assert_eq!(
        fs::read_to_string(repo_root.join(".relay/shadow/check.txt")).unwrap(),
        "GREEN 3\n"
    );
    assert_eq!(
        fs::read_to_string(repo_root.join(".relay/shadow/docs.txt")).unwrap(),
        "canonical docs\n"
    );
}

#[test]
fn consecutive_selective_promotes_to_non_checked_out_branch_preserve_prior_promoted_files() {
    use rly_core::{GitCliPlumbing, SqliteStateStore};

    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();
    init_real_git_repo(&repo_root, "GREEN 1\n");

    let git = Arc::new(GitCliPlumbing::new(&repo_root).unwrap());
    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let base_tree = git.head_tree_sha().unwrap();

    for (ws_id, file, body, state_id, ts) in [
        ("ws-1", "a.txt", "from ws-1\n", "S1", 100),
        ("ws-2", "b.txt", "from ws-2\n", "S2", 200),
        ("ws-3", "c.txt", "from ws-3\n", "S3", 300),
    ] {
        let ws_path = repo_root.join(".relay/workspaces").join(ws_id);
        git.materialize_tree(ws_id, &ws_path, &base_tree).unwrap();
        let mut ws = make_workspace(ws_id, ws_id, &base_tree);
        ws.path = ws_path.clone();
        store.insert_workspace(&ws).unwrap();

        fs::write(ws_path.join(file), body).unwrap();
        let tree = git.checkpoint_tree(ws_id, &ws_path, state_id).unwrap();
        store
            .insert_state_node(&make_node(
                state_id,
                ws_id,
                ws_id,
                "claude",
                &tree,
                vec![],
                ts,
                true,
                VerificationState::Queued,
            ))
            .unwrap();
    }

    let engine = ShadowGateEngine::new(&repo_root, store, git, RelayConfig::default());
    let run = engine.run_queue().unwrap();
    assert_eq!(run.processed.len(), 3);

    // Selective promote 1: ws-1 -> release
    let p1 = engine
        .promote(&PromoteRequest {
            workspace_id: Some("ws-1".to_string()),
            target_branch: Some("release".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap();
    assert_eq!(p1.promoted_state_ids, vec!["S1"]);

    // Selective promote 2: ws-2 -> release (while ws-3 is still unpromoted!).
    // Must merge onto release's promoted tree (preserving a.txt) rather than overwriting from main.
    let p2 = engine
        .promote(&PromoteRequest {
            workspace_id: Some("ws-2".to_string()),
            target_branch: Some("release".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap();
    assert_eq!(p2.promoted_state_ids, vec!["S2"]);
    assert_eq!(
        run_git_cmd(&repo_root, &["show", "refs/heads/release:a.txt"]),
        "from ws-1"
    );
    assert_eq!(
        run_git_cmd(&repo_root, &["show", "refs/heads/release:b.txt"]),
        "from ws-2"
    );
}

/// Real repo + SQLite store with `check.txt` = `GREEN 1` committed on `main`.
struct RealRepo {
    _tmp: TempDir,
    root: PathBuf,
    git: Arc<rly_core::GitCliPlumbing>,
    store: Arc<rly_core::SqliteStateStore>,
    engine: ShadowGateEngine,
}

impl RealRepo {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        init_real_git_repo(&root, "GREEN 1\n");
        let git = Arc::new(rly_core::GitCliPlumbing::new(&root).unwrap());
        let store = Arc::new(rly_core::SqliteStateStore::open_in_memory().unwrap());
        let engine =
            ShadowGateEngine::new(&root, store.clone(), git.clone(), RelayConfig::default());
        Self {
            _tmp: tmp,
            root,
            git,
            store,
            engine,
        }
    }

    /// Write `file` in workspace `ws` (created from the current HEAD on first use), checkpoint
    /// it ready for the gate, run the gate and return the resulting verification state.
    fn integrate(&self, ws: &str, state: &str, file: &str, content: &str) -> VerificationState {
        self.integrate_with(ws, state, |ws_path| {
            let path = ws_path.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        })
    }

    /// [`RealRepo::integrate`] for any edit of the workspace.
    fn integrate_with(&self, ws: &str, state: &str, edit: impl FnOnce(&Path)) -> VerificationState {
        let ws_path = self.root.join(".relay/workspaces").join(ws);
        let mut parents = Vec::new();
        let existing = self.store.get_workspace(ws).unwrap();
        if existing.is_none() {
            let base = self.git.head_tree_sha().unwrap();
            self.git.materialize_tree(ws, &ws_path, &base).unwrap();
            let mut record = make_workspace(ws, ws, &base);
            record.path = ws_path.clone();
            self.store.insert_workspace(&record).unwrap();
        }
        let previous = self.store.list_state_nodes(Some(ws)).unwrap();
        if let Some(last) = previous.iter().max_by_key(|n| n.timestamp_ms) {
            parents.push(last.id.as_str());
        }
        let ts = self.store.list_state_nodes(None).unwrap().len() as u64 * 100 + 100;

        edit(&ws_path);
        let tree = self.git.checkpoint_tree(ws, &ws_path, state).unwrap();
        self.store
            .insert_state_node(&make_node(
                state,
                ws,
                ws,
                "claude",
                &tree,
                parents,
                ts as _,
                true,
                VerificationState::Queued,
            ))
            .unwrap();
        self.engine.run_queue().unwrap();
        self.store
            .get_state_node(state)
            .unwrap()
            .unwrap()
            .verification
    }

    fn promote(&self, ws: Option<&str>, branch: &str) -> Result<rly_core::PromoteResult> {
        self.engine.promote(&PromoteRequest {
            workspace_id: ws.map(str::to_string),
            target_branch: Some(branch.to_string()),
            ..PromoteRequest::default()
        })
    }

    /// Promote everything where the work was not verified yet: refused, gate run, promote.
    fn reverify_and_promote(&self, branch: &str) -> rly_core::PromoteResult {
        let err = self.promote(None, branch).unwrap_err();
        assert!(matches!(err, RlyError::PromoteConflict(_)), "got: {err:?}");
        let run = self.engine.run_queue().unwrap();
        assert_eq!(run.processed.len(), 1);
        assert!(run.processed[0].state.is_integrated(), "got: {run:?}");
        self.promote(None, branch).unwrap()
    }

    fn commit_on_current_branch(&self, file: &str, content: &str) {
        fs::write(self.root.join(file), content).unwrap();
        run_git_cmd(&self.root, &["add", file]);
        run_git_cmd(&self.root, &["commit", "-m", "user commit"]);
    }

    fn shadow(&self, file: &str) -> Option<String> {
        fs::read_to_string(self.root.join(".relay/shadow").join(file)).ok()
    }

    fn show(&self, spec: &str) -> String {
        run_git_cmd(&self.root, &["show", spec])
    }

    fn has_path(&self, branch: &str, file: &str) -> bool {
        !run_git_cmd(&self.root, &["ls-tree", "--name-only", branch, "--", file]).is_empty()
    }
}

/// `KNOWN-LIMITS.md` 2.6: "verified" used to mean any green run of the tree, whatever command
/// was configured when it ran.
#[test]
fn a_green_run_of_another_command_does_not_verify_a_tree() {
    let repo = RealRepo::new();
    let verified = repo.integrate("ws-a", "a1", "feature.txt", "one\n");
    assert!(verified.is_integrated(), "got: {verified:?}");

    // `relay.toml` names another command now.
    let mut config = RelayConfig::default();
    config.verification.command = "echo checked".to_string();
    let strict = ShadowGateEngine::new(&repo.root, repo.store.clone(), repo.git.clone(), config);
    let request = PromoteRequest {
        target_branch: Some("main".to_string()),
        ..PromoteRequest::default()
    };

    let err = strict.promote(&request).unwrap_err();
    assert!(matches!(err, RlyError::PromoteConflict(_)), "got: {err:?}");
    let text = err.to_string();
    assert!(text.contains("is another one now"), "{text}");
    assert!(text.contains("rly gate run"), "{text}");
    assert!(!repo.has_path("main", "feature.txt"));

    let run = strict.run_queue().unwrap();
    assert_eq!(run.processed.len(), 1, "got: {run:?}");
    assert!(run.processed[0].state.is_integrated(), "got: {run:?}");
    let report = run.processed[0].state.report().unwrap();
    assert_eq!(report.command, "echo checked");

    let promoted = strict.promote(&request).unwrap();
    assert!(repo.has_path("main", "feature.txt"));
    let verified_by = promoted
        .trailers
        .iter()
        .find(|(key, _)| key == "Verified-By");
    assert_eq!(verified_by.unwrap().1, "shadow-gate (echo checked)");
}

/// `KNOWN-LIMITS.md` 6.22: a state that the gate cannot run may stay queued for good. While it
/// did, no refused promote was re-verified, so the `rly gate run` it asked for changed nothing.
#[test]
fn a_refused_promote_is_re_verified_beside_a_state_that_cannot_be_run() {
    let repo = RealRepo::new();
    let verified = repo.integrate("ws-a", "a1", "feature.txt", "one\n");
    assert!(verified.is_integrated(), "got: {verified:?}");
    // The tree of this one is not in the repository.
    let base = repo.git.head_tree_sha().unwrap();
    let other = make_workspace("ws-b", "ws-b", &base);
    repo.store.insert_workspace(&other).unwrap();
    let broken = make_node(
        "b1",
        "ws-b",
        "ws-b",
        "claude",
        "1234567890123456789012345678901234567890",
        vec![],
        200,
        true,
        VerificationState::Queued,
    );
    repo.store.insert_state_node(&broken).unwrap();

    // Refused because `relay.toml` names another command now (2.6).
    let mut config = RelayConfig::default();
    config.verification.command = "echo checked".to_string();
    let strict = ShadowGateEngine::new(&repo.root, repo.store.clone(), repo.git.clone(), config);
    let request = PromoteRequest {
        workspace_id: Some("ws-a".to_string()),
        target_branch: Some("main".to_string()),
        ..PromoteRequest::default()
    };
    let err = strict.promote(&request).unwrap_err();
    assert!(matches!(err, RlyError::PromoteConflict(_)), "got: {err:?}");
    assert!(err.to_string().contains("rly gate run"), "{err}");

    let run = strict.run_queue().unwrap();
    assert_eq!(run.processed.len(), 1, "got: {run:?}");
    assert_eq!(run.processed[0].reverify_target.as_deref(), Some("main"));
    assert!(run.processed[0].state.is_integrated(), "got: {run:?}");
    let not_run: Vec<_> = run.not_run.iter().map(|f| &f.state_node_id).collect();
    assert_eq!(not_run, [&Some("b1".to_string())]);

    strict.promote(&request).unwrap();
    assert!(repo.has_path("main", "feature.txt"));
    let left = repo.store.get_state_node("b1").unwrap().unwrap();
    assert!(left.verification.is_pending_gate(), "got: {left:?}");
}

#[test]
fn promoted_branch_work_survives_new_commits_on_the_checked_out_branch() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();

    repo.commit_on_current_branch("docs.txt", "docs\n");

    let state = repo.integrate("ws-1", "S2", "check.txt", "GREEN 3\n");
    assert!(state.is_integrated(), "got: {state:?}");
    assert_eq!(repo.shadow("check.txt").as_deref(), Some("GREEN 3\n"));
    assert_eq!(repo.shadow("docs.txt").as_deref(), Some("docs\n"));
}

/// `KNOWN-LIMITS.md` 2.14: with work promoted to a branch that is not checked out, every idle
/// sync of shadow-main wrote a new commit that nothing refers to.
#[test]
fn an_idle_sync_keeps_the_commit_of_the_sync_before_it() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();
    let commits = || {
        let all = run_git_cmd(
            &repo.root,
            &["cat-file", "--batch-all-objects", "--batch-check"],
        );
        all.lines().filter(|line| line.contains(" commit ")).count()
    };

    let sync = || {
        repo.engine.ensure_shadow_workspace().unwrap();
        repo.git.resolve_ref(SHADOW_MAIN_REF).unwrap().unwrap()
    };
    let first = sync();
    let after_first = commits();
    // A commit carries the second it was made in: let the clock pass one.
    thread::sleep(Duration::from_millis(1100));
    assert_eq!(sync(), first);
    assert_eq!(commits(), after_first, "the second sync wrote a commit");
    assert_eq!(repo.shadow("check.txt").as_deref(), Some("GREEN 2\n"));

    // Another head is another merge: one new commit, and the one before it is let go.
    repo.commit_on_current_branch("docs.txt", "docs\n");
    let before = commits();
    sync();
    assert_eq!(commits(), before + 1);
    let kept = crate::promote::load_shadow_base_commits(repo.store.as_ref());
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(repo.shadow("docs.txt").as_deref(), Some("docs\n"));
    assert_eq!(repo.shadow("check.txt").as_deref(), Some("GREEN 2\n"));
}

/// `KNOWN-LIMITS.md` 2.7 and 2.9: promoted work that shadow-main stops building on was dropped
/// without a word: when it conflicts with the checked-out branch, when its branch was rewritten,
/// when its branch is gone.
#[test]
fn promoted_work_that_the_shadow_base_leaves_out_is_said_once() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();
    let notes = || {
        repo.engine.ensure_shadow_workspace().unwrap();
        repo.engine.status().unwrap().shadow_base_notes
    };
    let said = || -> Vec<String> {
        let events = repo.store.list_messages(Some(GATE_EVENTS_CHANNEL)).unwrap();
        let ours = events.into_iter().map(|m| m.body);
        ours.filter(|body| body.starts_with("[shadow-gate] "))
            .collect()
    };
    assert_eq!(notes(), Vec::<String>::new());
    assert_eq!(repo.shadow("check.txt").as_deref(), Some("GREEN 2\n"));

    // 2.9: the user changes the same line on the checked-out branch.
    repo.commit_on_current_branch("check.txt", "MINE\n");
    let conflict = notes();
    assert_eq!(conflict.len(), 1, "{conflict:?}");
    for part in [
        "promoted to `release`",
        "conflicts with the checked-out branch in check.txt",
    ] {
        assert!(conflict[0].contains(part), "{part}: {conflict:?}");
    }
    assert_eq!(repo.shadow("check.txt").as_deref(), Some("MINE\n"));
    // Said once, however often the sync runs.
    assert_eq!(notes(), conflict);
    assert_eq!(said(), [format!("[shadow-gate] {}", conflict[0])]);

    // 2.7: the branch is reset to before the promote.
    run_git_cmd(&repo.root, &["branch", "-f", "release", "main~1"]);
    let rewritten = notes();
    assert_eq!(rewritten.len(), 1, "{rewritten:?}");
    assert!(
        rewritten[0].contains("`release` no longer has the commit"),
        "{rewritten:?}"
    );
    assert_eq!(said().len(), 2);

    // And then deleted.
    run_git_cmd(&repo.root, &["branch", "-D", "release"]);
    let gone = notes();
    assert_eq!(gone.len(), 1, "{gone:?}");
    assert!(gone[0].contains("Branch `release` is gone"), "{gone:?}");
    assert_eq!(notes(), gone);
    assert_eq!(said().len(), 3);
}

/// `KNOWN-LIMITS.md` 1.3: with `core.autocrlf=true`, the default of Git for Windows, a file goes
/// through checkpoint, gate and promote with the line endings it is stored with, and the
/// checked-out branch is clean afterwards. The other tests turn the setting off.
#[test]
fn checkpoint_gate_and_promote_keep_line_endings_under_autocrlf() {
    let repo = RealRepo::new();
    run_git_cmd(&repo.root, &["config", "core.autocrlf", "true"]);
    // Checked out again, as Git does it for a user with the setting.
    fs::remove_file(repo.root.join("check.txt")).unwrap();
    run_git_cmd(&repo.root, &["checkout", "--", "check.txt"]);
    let on_disk = || fs::read_to_string(repo.root.join("check.txt")).unwrap();
    assert_eq!(on_disk(), "GREEN 1\r\n", "the setting is not in effect");
    let clean = || run_git_cmd(&repo.root, &["status", "--porcelain", "-uno"]);
    assert_eq!(clean(), "");
    let stored = |spec: &str| {
        let out = std::process::Command::new("git")
            .args(["cat-file", "-p", spec])
            .current_dir(&repo.root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{spec}");
        String::from_utf8(out.stdout).unwrap()
    };

    let state = repo.integrate_with("ws-1", "S1", |ws| {
        // An agent on Windows: one file as its editor wrote it, one new with LF.
        fs::write(ws.join("check.txt"), "GREEN 2\r\n").unwrap();
        fs::write(ws.join("new.txt"), "one\ntwo\n").unwrap();
    });
    assert!(state.is_integrated(), "{state:?}");
    repo.promote(None, "main").unwrap();

    assert_eq!(stored("main:check.txt"), "GREEN 2\n");
    assert_eq!(stored("main:new.txt"), "one\ntwo\n");
    assert_eq!(clean(), "", "the checked-out branch after the promote");
    assert_eq!(on_disk().replace("\r\n", "\n"), "GREEN 2\n");

    // A second round on top, so that the workspace's own base is one Relay wrote.
    let state = repo.integrate_with("ws-1", "S2", |ws| {
        fs::write(ws.join("new.txt"), "one\ntwo\nthree\n").unwrap();
    });
    assert!(state.is_integrated(), "{state:?}");
    repo.promote(None, "main").unwrap();
    assert_eq!(stored("main:new.txt"), "one\ntwo\nthree\n");
    assert_eq!(stored("main:check.txt"), "GREEN 2\n");
    assert_eq!(clean(), "");
}

/// `KNOWN-LIMITS.md` 2.8: work that was squash-merged or cherry-picked into the checked-out
/// branch and then reverted came back in shadow-main, because only ancestry was asked.
#[test]
fn promoted_work_that_was_squash_merged_and_reverted_does_not_come_back() {
    for how in ["squash", "cherry-pick", "squash of two commits"] {
        let repo = RealRepo::new();
        assert!(repo
            .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
            .is_integrated());
        repo.promote(None, "release").unwrap();
        if how == "squash of two commits" {
            // No commit of `release` alone makes the change of the squash.
            assert!(repo
                .integrate("ws-1", "S2", "more.txt", "more\n")
                .is_integrated());
            repo.promote(None, "release").unwrap();
        }
        let notes = || {
            repo.engine.ensure_shadow_workspace().unwrap();
            repo.engine.status().unwrap().shadow_base_notes
        };
        assert_eq!(notes(), Vec::<String>::new(), "{how}");
        assert_eq!(repo.shadow("check.txt").as_deref(), Some("GREEN 2\n"));

        // Work of the user's own in between, so that the commits are not the promoted ones.
        repo.commit_on_current_branch("mine.txt", "mine\n");
        let git = |args: &[&str]| run_git_cmd(&repo.root, args);
        let name = ["-c", "user.name=T", "-c", "user.email=t@example.invalid"];
        match how {
            "cherry-pick" => {
                git(&[&name[..], &["cherry-pick", "release"]].concat());
            }
            _ => {
                git(&["merge", "--squash", "release"]);
                git(&[&name[..], &["commit", "-q", "-m", "release, squashed"]].concat());
            }
        }
        assert_eq!(repo.show("main:check.txt"), "GREEN 2", "{how}");
        // Applied and still there: nothing to say, nothing to merge.
        assert_eq!(notes(), Vec::<String>::new(), "{how}");
        assert_eq!(repo.shadow("check.txt").as_deref(), Some("GREEN 2\n"));

        git(&[&name[..], &["revert", "--no-edit", "HEAD"]].concat());
        assert_eq!(repo.show("main:check.txt"), "GREEN 1", "{how}");
        let reverted = notes();
        assert_eq!(
            repo.shadow("check.txt").as_deref(),
            Some("GREEN 1\n"),
            "{how}: the reverted work is back in shadow-main"
        );
        assert_eq!(repo.shadow("mine.txt").as_deref(), Some("mine\n"));
        assert_eq!(repo.shadow("more.txt"), None, "{how}");
        assert_eq!(reverted.len(), 1, "{how}: {reverted:?}");
        assert!(
            reverted[0].contains("promoted to `release`")
                && reverted[0].contains("reverted or changed there"),
            "{how}: {reverted:?}"
        );
        // Said once, and Git is not asked again for the same two commits.
        assert_eq!(notes(), reverted, "{how}");
    }
}

#[test]
fn later_promote_to_checked_out_branch_neither_leaks_nor_forgets_release_work() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();

    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "from ws-2\n")
        .is_integrated());
    repo.reverify_and_promote("main");
    assert_eq!(repo.show("main:b.txt"), "from ws-2");
    assert_eq!(repo.show("main:check.txt"), "GREEN 1");
    assert_eq!(
        fs::read_to_string(repo.root.join("check.txt")).unwrap(),
        "GREEN 1\n"
    );

    let state = repo.integrate("ws-1", "S3", "check.txt", "GREEN 3\n");
    assert!(state.is_integrated(), "got: {state:?}");
    assert_eq!(repo.shadow("b.txt").as_deref(), Some("from ws-2\n"));

    // S3 builds on work `main` does not have, so it cannot go there on its own.
    let err = repo.promote(None, "main").unwrap_err();
    assert!(matches!(err, RlyError::PromoteConflict(_)), "got: {err:?}");
    assert!(
        err.to_string()
            .contains("depends on work promoted to `release`"),
        "{err}"
    );
    // `release` lacks what `main` gained, so the same work there is a tree of its own. The
    // request for `main` is still open and is answered in the same run (2.11).
    repo.refused(None, "release");
    let run = repo.engine.run_queue().unwrap();
    let verdicts: Vec<_> = run
        .processed
        .iter()
        .map(|r| (r.reverify_target.as_deref(), r.state.is_integrated()))
        .collect();
    assert_eq!(
        verdicts,
        [(Some("release"), true), (Some("main"), false)],
        "got: {run:?}"
    );
    repo.promote(None, "release").unwrap();
    assert_eq!(repo.show("release:check.txt"), "GREEN 3");
    assert!(!repo.has_path("release", "b.txt"));
}

/// `KNOWN-LIMITS.md` 2.4: where work on one branch builds on work promoted to another, the
/// refusal names the merge that ends it, and after that merge a promote goes through at once.
#[test]
fn the_merge_that_a_dependent_promote_names_ends_the_rounds() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();
    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "from ws-2\n")
        .is_integrated());
    repo.reverify_and_promote("main");
    assert!(repo
        .integrate("ws-1", "S3", "check.txt", "GREEN 3\n")
        .is_integrated());

    let message = repo.refused(None, "main");
    assert!(
        message.contains("depends on work promoted to `release`"),
        "{message}"
    );
    assert!(message.contains("`git merge release`"), "{message}");

    run_git_cmd(&repo.root, &["merge", "--no-edit", "release"]);
    repo.promote(None, "main").unwrap();
    assert_eq!(repo.show("main:check.txt"), "GREEN 3");
    assert_eq!(repo.show("main:b.txt"), "from ws-2");
    // And the next checkpoint needs no round either.
    assert!(repo
        .integrate("ws-1", "S4", "check.txt", "GREEN 4\n")
        .is_integrated());
    repo.promote(None, "main").unwrap();
    assert_eq!(repo.show("main:check.txt"), "GREEN 4");
}

#[test]
fn full_promote_after_selective_promote_to_release_leaves_that_work_off_main() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "a.txt", "from ws-1\n")
        .is_integrated());
    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "from ws-2\n")
        .is_integrated());
    repo.promote(Some("ws-1"), "release").unwrap();
    repo.reverify_and_promote("main");

    assert_eq!(repo.show("main:b.txt"), "from ws-2");
    assert!(!repo.has_path("main", "a.txt"));
}

#[test]
fn full_promote_keeps_commits_made_after_the_gate_run() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.commit_on_current_branch("docs.txt", "docs\n");
    repo.reverify_and_promote("main");

    assert_eq!(repo.show("main:check.txt"), "GREEN 2");
    assert_eq!(repo.show("main:docs.txt"), "docs");
}

#[test]
fn reverted_release_merge_is_not_resurrected_in_shadow_main() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "new.txt", "promoted\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();
    run_git_cmd(
        &repo.root,
        &["merge", "--no-ff", "-m", "merge release", "release"],
    );
    run_git_cmd(&repo.root, &["revert", "-m", "1", "--no-edit", "HEAD"]);

    repo.engine.ensure_shadow_workspace().unwrap();
    assert!(!repo.has_path("main", "new.txt"));
    assert_eq!(repo.shadow("new.txt"), None);
}

#[test]
fn abandoned_release_branch_is_dropped_from_shadow_main() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "new.txt", "promoted\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();
    repo.engine.ensure_shadow_workspace().unwrap();
    assert_eq!(repo.shadow("new.txt").as_deref(), Some("promoted\n"));

    run_git_cmd(&repo.root, &["branch", "-f", "release", "main"]);
    repo.engine.ensure_shadow_workspace().unwrap();
    assert_eq!(repo.shadow("new.txt"), None);
}

#[test]
fn work_promoted_to_two_branches_stays_separate_and_both_remain_in_shadow_main() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "a.txt", "a1\n")
        .is_integrated());
    repo.promote(None, "release-a").unwrap();
    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "b1\n")
        .is_integrated());
    repo.reverify_and_promote("release-b");
    assert!(!repo.has_path("release-b", "a.txt"));

    repo.commit_on_current_branch("docs.txt", "docs\n");

    assert!(repo
        .integrate("ws-1", "S3", "a.txt", "a2\n")
        .is_integrated());
    assert!(repo
        .integrate("ws-2", "S4", "b.txt", "b2\n")
        .is_integrated());
    assert_eq!(repo.shadow("a.txt").as_deref(), Some("a2\n"));
    assert_eq!(repo.shadow("b.txt").as_deref(), Some("b2\n"));
}

// ---------------------------------------------------------------------------
// Tests: promote commits only trees the gate verified as a whole
// ---------------------------------------------------------------------------

/// Fails once `veto.txt` is in the tree, until `ok.txt` is too.
#[cfg(windows)]
const VETO_COMMAND: &str = "if exist veto.txt if not exist ok.txt (echo VETOED 1>&2 & exit /b 1)";
#[cfg(not(windows))]
const VETO_COMMAND: &str = "[ ! -f veto.txt ] || [ -f ok.txt ] || { echo VETOED >&2; exit 1; }";

impl RealRepo {
    fn rev(&self, spec: &str) -> String {
        run_git_cmd(&self.root, &["rev-parse", spec])
    }

    /// Everything a refused promote or a failed re-verification must leave alone.
    fn snapshot(&self) -> String {
        let refs = run_git_cmd(
            &self.root,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads",
                SHADOW_MAIN_REF,
            ],
        );
        let states: Vec<_> = self
            .store
            .list_state_nodes(None)
            .unwrap()
            .into_iter()
            .map(|n| (n.id, n.ready_for_gate, n.verification))
            .collect();
        let meta: Vec<_> = [
            PROMOTED_STATE_IDS_META_KEY,
            "promoted_branches",
            "shadow_base_tree",
        ]
        .map(|key| self.store.get_meta(key).unwrap())
        .into();
        let status = run_git_cmd(&self.root, &["status", "--porcelain"]);
        format!("{refs}\n{states:?}\n{meta:?}\n{status}")
    }

    /// Assert that promoting is refused without changing anything, and return the message.
    fn refused(&self, ws: Option<&str>, branch: &str) -> String {
        let before = self.snapshot();
        let err = self.promote(ws, branch).unwrap_err();
        assert_eq!(
            self.snapshot(),
            before,
            "a refused promote changed something"
        );
        match err {
            RlyError::PromoteConflict(message) => message,
            other => panic!("expected PromoteConflict, got {other:?}"),
        }
    }

    /// Run the gate with nothing queued and return the one re-verification result.
    fn reverification(&self) -> rly_core::GateCandidateResult {
        let mut processed = self.engine.run_queue().unwrap().processed;
        assert_eq!(processed.len(), 1, "got: {processed:?}");
        processed.remove(0)
    }

    fn verified_trees(&self) -> Vec<String> {
        self.store
            .list_verification_runs(None)
            .unwrap()
            .into_iter()
            .filter(|run| run.report.exit_code == 0)
            .filter_map(|run| run.merged_tree_sha)
            .collect()
    }

    fn with_command(command: &str) -> Self {
        let mut repo = Self::new();
        let mut config = RelayConfig::default();
        config.verification.command = command.to_string();
        repo.engine =
            ShadowGateEngine::new(&repo.root, repo.store.clone(), repo.git.clone(), config);
        repo
    }

    fn commit_on_branch(&self, branch: &str, file: &str, content: &str) {
        run_git_cmd(&self.root, &["switch", branch]);
        self.commit_on_current_branch(file, content);
        run_git_cmd(&self.root, &["switch", "main"]);
    }
}

#[test]
fn unchanged_target_gets_the_verified_tree_in_the_same_commit_as_before() {
    let repo = RealRepo::with_command("exit 0");
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    let tip = repo.rev("main");
    let shadow = repo.rev(SHADOW_MAIN_REF);

    let result = repo
        .engine
        .promote(&PromoteRequest {
            commit_message: Some("land it".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap();

    assert_eq!(result.tree_sha, shadow);
    assert_eq!(repo.rev("main^{tree}"), shadow);
    assert_eq!(repo.rev("main^@"), tip);
    assert_eq!(
        run_git_cmd(&repo.root, &["log", "-1", "--format=%B", "main"]),
        "land it\n\nAgent-Id: ws-1\nAgent-Cli: claude\nTeam-Blueprint: default\nVerified-By: shadow-gate (exit 0)\nRelay-State: S1"
    );
    assert_eq!(
        repo.verified_trees(),
        vec![shadow],
        "nothing was re-verified"
    );
    assert!(repo.engine.run_queue().unwrap().processed.is_empty());
}

#[test]
fn moved_checked_out_target_is_reverified_and_keeps_its_commits() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.commit_on_current_branch("docs.txt", "docs\n");
    let tip = repo.rev("main");

    let message = repo.refused(None, "main");
    assert!(
        message.contains("target branch `main` moved since verification"),
        "{message}"
    );
    assert!(message.contains("run `rly gate run`"), "{message}");
    assert!(message.contains("`rly promote --branch main`"), "{message}");

    let result = repo.reverification();
    assert!(result.state.is_integrated(), "got: {result:?}");
    assert_eq!(result.reverify_target.as_deref(), Some("main"));
    let verified = result.shadow_tree_sha.unwrap();
    assert!(repo.verified_trees().contains(&verified));
    assert_eq!(repo.rev(SHADOW_MAIN_REF), verified);
    assert_eq!(
        repo.store.get_meta("shadow_base_tree").unwrap(),
        Some(repo.rev("main^{tree}"))
    );
    assert_eq!(repo.shadow("docs.txt").as_deref(), Some("docs\n"));
    assert_eq!(repo.rev("main"), tip, "a gate run never moves the target");

    let promoted = repo.promote(None, "main").unwrap();
    assert_eq!(promoted.tree_sha, verified);
    assert_eq!(repo.rev("main^{tree}"), verified);
    assert_eq!(repo.rev("main^@"), tip);
    assert_eq!(repo.show("main:docs.txt"), "docs");
    assert_eq!(repo.show("main:check.txt"), "GREEN 2");
    assert_eq!(
        fs::read_to_string(repo.root.join("check.txt")).unwrap(),
        "GREEN 2\n"
    );
}

#[test]
fn moved_other_target_is_reverified_and_keeps_its_commits() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "a.txt", "a1\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();
    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "b1\n")
        .is_integrated());
    repo.commit_on_branch("release", "hotfix.txt", "hotfix\n");
    let tip = repo.rev("release");
    let main = repo.rev("main");

    let message = repo.refused(None, "release");
    assert!(
        message.contains("target branch `release` moved since verification"),
        "{message}"
    );

    let verified = repo.reverification().shadow_tree_sha.unwrap();
    // `release` holds everything shadow-main did, so shadow-main takes its commits in.
    assert_eq!(repo.rev(SHADOW_MAIN_REF), verified);
    assert_eq!(repo.shadow("hotfix.txt").as_deref(), Some("hotfix\n"));

    let promoted = repo.promote(None, "release").unwrap();
    assert_eq!(promoted.tree_sha, verified);
    assert_eq!(repo.rev("release^@"), tip);
    assert_eq!(repo.show("release:hotfix.txt"), "hotfix");
    assert_eq!(repo.show("release:a.txt"), "a1");
    assert_eq!(repo.show("release:b.txt"), "b1");
    assert_eq!(repo.rev("main"), main);
}

#[test]
fn failed_reverification_changes_nothing_and_a_fix_gets_through() {
    let repo = RealRepo::with_command(VETO_COMMAND);
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.commit_on_current_branch("veto.txt", "veto\n");
    repo.refused(None, "main");

    let before = repo.snapshot();
    let result = repo.reverification();
    let VerificationState::Failed(report) = &result.state else {
        panic!("expected Failed, got {result:?}");
    };
    assert_eq!(result.reverify_target.as_deref(), Some("main"));
    assert!(report.stderr.contains("VETOED"), "{report:?}");
    assert!(report.summary.contains("on top of `main`"), "{report:?}");
    assert_eq!(result.shadow_tree_sha, None);
    assert_eq!(repo.snapshot(), before);
    assert_eq!(
        repo.shadow("veto.txt"),
        None,
        "shadow workspace is put back"
    );
    assert!(repo
        .store
        .list_messages(Some(GATE_EVENTS_CHANNEL))
        .unwrap()
        .iter()
        .any(|m| m.body.starts_with("REVERIFY FAILED")));
    // One attempt per refused promote.
    assert!(repo.engine.run_queue().unwrap().processed.is_empty());
    repo.refused(None, "main");

    // The fix passes on shadow-main, and the re-verification in the same run includes it.
    assert!(repo
        .integrate("ws-1", "S2", "ok.txt", "ok\n")
        .is_integrated());
    let promoted = repo.promote(None, "main").unwrap();
    assert_eq!(promoted.promoted_state_ids, ["S1", "S2"]);
    assert_eq!(repo.show("main:veto.txt"), "veto");
    assert_eq!(repo.show("main:check.txt"), "GREEN 2");
    assert_eq!(repo.show("main:ok.txt"), "ok");
}

/// `KNOWN-LIMITS.md` 2.12: a re-verification was filed under a state whose stored verification
/// stays green, so the gate status did not show a red one.
#[test]
fn the_gate_status_shows_the_last_reverification_of_each_target() {
    let repo = RealRepo::with_command(VETO_COMMAND);
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.commit_on_current_branch("veto.txt", "veto\n");
    let notes = || repo.engine.status().unwrap().reverifications;
    repo.refused(None, "main");
    assert_eq!(notes(), []);

    assert!(!repo.reverification().state.is_integrated());
    let red = notes();
    assert_eq!(red.len(), 1, "{red:?}");
    assert_eq!(red[0].target_branch, "main");
    assert_eq!(red[0].state_ids, ["S1"]);
    assert!(!red[0].passed, "{red:?}");
    assert!(red[0].summary.starts_with("REVERIFY FAILED"), "{red:?}");
    assert!(!red[0].summary.contains('\n'), "{red:?}");

    // The fix is verified by the queue, so the re-verification in that run has nothing to do
    // but say that the target is fine now.
    repo.refused(None, "main");
    assert!(repo
        .integrate("ws-1", "S2", "ok.txt", "ok\n")
        .is_integrated());
    let green = notes();
    assert_eq!(green.len(), 1, "{green:?}");
    assert!(green[0].passed, "{green:?}");
    assert_eq!(green[0].state_ids, ["S1", "S2"]);

    // One that ran and passed, for another target, is listed beside it.
    repo.commit_on_current_branch("docs.txt", "docs\n");
    run_git_cmd(&repo.root, &["branch", "release", "main~2"]);
    repo.commit_on_branch("release", "hotfix.txt", "hotfix\n");
    repo.refused(None, "release");
    assert!(repo.reverification().state.is_integrated());
    let both = notes();
    let targets: Vec<&str> = both.iter().map(|n| n.target_branch.as_str()).collect();
    assert_eq!(targets, ["main", "release"]);
    assert!(
        both[1].passed && both[1].summary.starts_with("REVERIFIED"),
        "{both:?}"
    );
}

/// `KNOWN-LIMITS.md` 2.11: one request was kept, so the second refused promote took the place of
/// the first, and the first was refused again after the gate run.
#[test]
fn each_refused_promote_keeps_its_own_reverification_request() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "a.txt", "a1\n")
        .is_integrated());
    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "b1\n")
        .is_integrated());
    repo.commit_on_current_branch("docs.txt", "docs\n");
    repo.refused(Some("ws-1"), "a");
    repo.refused(Some("ws-2"), "b");
    // Asked twice, verified once.
    repo.refused(Some("ws-1"), "a");

    let run = repo.engine.run_queue().unwrap();
    let targets: Vec<_> = run
        .processed
        .iter()
        .map(|r| r.reverify_target.as_deref())
        .collect();
    assert_eq!(targets, [Some("a"), Some("b")], "got: {run:?}");
    assert!(repo.engine.run_queue().unwrap().processed.is_empty());

    repo.promote(Some("ws-1"), "a").unwrap();
    repo.promote(Some("ws-2"), "b").unwrap();
    assert_eq!(repo.show("a:a.txt"), "a1");
    assert_eq!(repo.show("b:b.txt"), "b1");
}

/// The same work asked for two targets that would commit the same tree: one run verifies it,
/// and both targets say so. A request whose work is promoted meanwhile is dropped.
#[test]
fn a_reverification_request_with_nothing_left_to_verify_is_dropped() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "a.txt", "a1\n")
        .is_integrated());
    repo.commit_on_current_branch("docs.txt", "docs\n");
    repo.refused(None, "a");
    repo.refused(None, "b");

    assert_eq!(repo.reverification().reverify_target.as_deref(), Some("a"));
    let notes = repo.engine.status().unwrap().reverifications;
    let said: Vec<_> = notes
        .iter()
        .map(|n| (n.target_branch.as_str(), n.passed))
        .collect();
    assert_eq!(said, [("a", true), ("b", true)]);
    repo.promote(None, "a").unwrap();

    // Asked for again, and then the work lands elsewhere.
    assert!(repo
        .integrate("ws-1", "S2", "c.txt", "c1\n")
        .is_integrated());
    repo.commit_on_current_branch("more.txt", "more\n");
    repo.refused(None, "c");
    assert_eq!(
        crate::reverify::pending(repo.store.as_ref()).unwrap().len(),
        1
    );
    let ids = r#"["S1","S2"]"#;
    repo.store
        .set_meta(PROMOTED_STATE_IDS_META_KEY, ids)
        .unwrap();
    assert!(repo.engine.run_queue().unwrap().processed.is_empty());
    assert!(crate::reverify::pending(repo.store.as_ref())
        .unwrap()
        .is_empty());
}

#[test]
fn forgotten_reverification_requests_are_not_served() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "a.txt", "a1\n")
        .is_integrated());
    repo.commit_on_current_branch("docs.txt", "docs\n");
    // The one request of a store from before there was a list.
    repo.store
        .set_meta("reverify_request", r#"["main",null]"#)
        .unwrap();
    repo.refused(None, "b");
    assert_eq!(
        crate::forget_reverify_requests(repo.store.as_ref()).unwrap(),
        2
    );

    assert!(repo.engine.run_queue().unwrap().processed.is_empty());
    assert_eq!(
        crate::forget_reverify_requests(repo.store.as_ref()).unwrap(),
        0
    );
    // The next refused promote asks again.
    repo.refused(None, "main");
    assert!(repo.reverification().state.is_integrated());
}

#[test]
fn conflicting_reverification_changes_nothing_and_the_advice_resolves_it() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.commit_on_current_branch("check.txt", "GREEN 9\n");

    let message = repo.refused(None, "main");
    assert!(
        message.contains("conflicts with the work in: check.txt"),
        "{message}"
    );
    let advice = format!("git checkout {SHADOW_MAIN_REF} -- <files>");
    assert!(message.contains(&advice), "{message}");

    let before = repo.snapshot();
    let result = repo.reverification();
    assert!(
        matches!(result.state, VerificationState::Conflict(_)),
        "got: {result:?}"
    );
    assert_eq!(result.reverify_target.as_deref(), Some("main"));
    assert_eq!(repo.snapshot(), before);

    run_git_cmd(
        &repo.root,
        &["checkout", SHADOW_MAIN_REF, "--", "check.txt"],
    );
    run_git_cmd(&repo.root, &["commit", "-m", "take the verified version"]);
    repo.promote(None, "main").unwrap();
    assert_eq!(repo.show("main:check.txt"), "GREEN 2");
}

#[test]
fn selective_promote_of_an_unverified_subset_is_reverified_on_its_own() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "a.txt", "a1\n")
        .is_integrated());
    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "b1\n")
        .is_integrated());

    let message = repo.refused(Some("ws-2"), "main");
    assert!(
        message.contains("not verified workspace `ws-2` on its own on `main`"),
        "{message}"
    );
    assert!(
        message.contains("`rly promote --branch main --ws ws-2`"),
        "{message}"
    );

    let shadow = repo.rev(SHADOW_MAIN_REF);
    let result = repo.reverification();
    assert_eq!(result.state_node_id, "S2");
    let verified = result.shadow_tree_sha.unwrap();
    assert_eq!(
        repo.rev(SHADOW_MAIN_REF),
        shadow,
        "ws-1 stays in shadow-main"
    );

    let promoted = repo.promote(Some("ws-2"), "main").unwrap();
    assert_eq!(promoted.tree_sha, verified);
    assert_eq!(promoted.promoted_state_ids, ["S2"]);
    assert!(!repo.has_path("main", "a.txt"));

    // What is left was verified on exactly this: `main` with ws-2 on it.
    repo.promote(None, "main").unwrap();
    assert_eq!(repo.show("main:a.txt"), "a1");
    assert_eq!(repo.show("main:b.txt"), "b1");
}

#[test]
fn selective_promote_onto_a_moved_target_keeps_its_commits() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "a.txt", "a1\n")
        .is_integrated());
    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "b1\n")
        .is_integrated());
    repo.commit_on_current_branch("docs.txt", "docs\n");

    let message = repo.refused(Some("ws-1"), "main");
    assert!(
        message.contains("`main` moved since verification"),
        "{message}"
    );
    let verified = repo.reverification().shadow_tree_sha.unwrap();
    assert_eq!(
        repo.promote(Some("ws-1"), "main").unwrap().tree_sha,
        verified
    );
    assert_eq!(repo.show("main:docs.txt"), "docs");
    assert!(!repo.has_path("main", "b.txt"));

    repo.reverify_and_promote("main");
    assert_eq!(repo.show("main:a.txt"), "a1");
    assert_eq!(repo.show("main:b.txt"), "b1");
    assert_eq!(repo.show("main:docs.txt"), "docs");
}

#[test]
fn reverification_for_a_target_without_the_promoted_work_leaves_shadow_main_alone() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();
    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "b1\n")
        .is_integrated());
    repo.refused(None, "main");

    let shadow = repo.rev(SHADOW_MAIN_REF);
    let verified = repo.reverification().shadow_tree_sha.unwrap();
    assert_ne!(verified, shadow);
    assert_eq!(repo.rev(SHADOW_MAIN_REF), shadow);
    // A checkpoint building on the work only `release` has still finds it.
    assert!(repo
        .integrate("ws-1", "S3", "check.txt", "GREEN 3\n")
        .is_integrated());
}

#[test]
fn cancelled_reverification_changes_nothing_and_stays_requested() {
    let flags = TempDir::new().unwrap();
    open_to_the_command(flags.path());
    let go = flags.path().join("go");
    let started = flags.path().join("started");
    let (go_s, started_s) = (go.display(), started.display());
    #[cfg(windows)]
    let command = format!(
        "if exist docs.txt if not exist \"{go_s}\" (echo x> \"{started_s}\" & ping -n 30 127.0.0.1 >NUL)"
    );
    #[cfg(not(windows))]
    let command =
        format!("[ ! -f docs.txt ] || [ -f '{go_s}' ] || {{ echo x > '{started_s}'; sleep 30; }}");
    let repo = RealRepo::with_command(&command);
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.commit_on_current_branch("docs.txt", "docs\n");
    repo.refused(None, "main");

    let before = repo.snapshot();
    let cancel = AtomicBool::new(false);
    let outcome = thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !started.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            cancel.store(true, Ordering::SeqCst);
        });
        repo.engine.run_queue_with_cancel(&cancel).unwrap()
    });
    assert!(started.exists(), "the re-verification never ran");
    assert!(outcome.processed.is_empty(), "got: {outcome:?}");
    assert_eq!(repo.snapshot(), before);

    fs::write(&go, "").unwrap();
    assert!(repo.reverification().state.is_integrated());
}

// ---------------------------------------------------------------------------
// Tests: background children that keep the verification output pipes open
// ---------------------------------------------------------------------------

/// Command whose shell starts a ~60s child that inherits stdout/stderr, records its PID in
/// `pid_file`, prints `shell-done`, then runs `tail`.
#[cfg(windows)]
fn pipe_holder_command(pid_file: &Path, tail: &str) -> String {
    reaping_fixture_command(pid_file, tail)
}

#[cfg(unix)]
fn pipe_holder_command(pid_file: &Path, tail: &str) -> String {
    format!(
        "sleep 60 & echo shell-done; echo \"$!.\" > '{}'; {tail}",
        pid_file.display()
    )
}

/// Wait for the `<pid>.` marker; the trailing dot proves the number was written completely.
fn wait_for_pid(pid_file: &Path) -> u32 {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(pid_file) {
            if let Some(Ok(pid)) = text.trim().strip_suffix('.').map(str::parse) {
                return pid;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for `{}`", pid_file.display());
}

fn assert_reaped(pid: u32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline && is_pid_alive(pid) {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(!is_pid_alive(pid), "background child {pid} was not reaped");
}

#[test]
fn background_child_is_reaped_when_shell_exits_and_cannot_outlast_timeout() {
    for code in [0, 3] {
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("holder.txt");
        let start = std::time::Instant::now();

        let exec = crate::runner::run_verification_command(
            tmp.path(),
            &pipe_holder_command(&pid_file, &format!("exit {code}")),
            30,
            &Default::default(),
            || false,
        )
        .unwrap();

        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(20), "took {elapsed:?}");
        assert_eq!(exec.exit_code, code);
        assert!(!exec.timed_out && !exec.cancelled);
        assert!(exec.stdout.contains("shell-done"), "got: {:?}", exec.stdout);
        assert_reaped(wait_for_pid(&pid_file));
    }
}

/// `KNOWN-LIMITS.md` 3.1 (Windows): the shell ran before it was put into the job, so what it
/// had started by then was outside the job and outlived the run.
#[cfg(windows)]
#[test]
fn what_the_shell_starts_before_it_is_in_the_job_ends_with_the_run() {
    use std::sync::atomic::AtomicBool;

    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("pids.txt");
    // A process and one it starts, neither of which holds the output of the run.
    let command = spawn_tree_sleeper_command(&pid_file);
    let cancel = Arc::new(AtomicBool::new(false));

    let runner_cancel = Arc::clone(&cancel);
    let dir = tmp.path().to_path_buf();
    // Not confined: a confined shell was started suspended before this.
    let plan = crate::sandbox::SandboxPlan {
        mode: rly_core::GateSandbox::Off,
        ..crate::sandbox::SandboxPlan::for_working_dir(&dir)
    };
    let handle = thread::spawn(move || {
        // Wide enough for the shell to start both, if it runs at all before the job has it.
        crate::runner::PAUSE_BEFORE_THE_JOB.with(|pause| pause.set(Duration::from_secs(2)));
        let cancelled = || runner_cancel.load(Ordering::SeqCst);
        crate::runner::run_in_sandbox(&dir, &command, 60, &Default::default(), &plan, cancelled)
    });

    let (started, by_it) = wait_for_pid_pair(&pid_file, Duration::from_secs(30));
    cancel.store(true, Ordering::SeqCst);
    let exec = handle.join().unwrap().unwrap();
    assert!(exec.cancelled, "{exec:?}");
    assert_reaped(started);
    assert_reaped(by_it);
}

#[test]
fn timeout_with_background_child_holding_output_returns_124() {
    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("holder.txt");
    let start = std::time::Instant::now();

    let exec = crate::runner::run_verification_command(
        tmp.path(),
        &pipe_holder_command(&pid_file, "wait"),
        8,
        &Default::default(),
        || false,
    )
    .unwrap();

    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(20), "took {elapsed:?}");
    assert_eq!(exec.exit_code, 124);
    assert!(exec.timed_out);
    assert!(exec.stdout.contains("shell-done"), "got: {:?}", exec.stdout);
    assert_reaped(wait_for_pid(&pid_file));
}

#[test]
fn cancel_with_background_child_holding_output_returns_promptly() {
    use std::sync::atomic::AtomicBool;

    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("holder.txt");
    let command = pipe_holder_command(&pid_file, "wait");
    let cancel = Arc::new(AtomicBool::new(false));

    let runner_cancel = Arc::clone(&cancel);
    let dir = tmp.path().to_path_buf();
    let handle = thread::spawn(move || {
        crate::runner::run_verification_command(&dir, &command, 60, &Default::default(), || {
            runner_cancel.load(Ordering::SeqCst)
        })
    });

    let pid = wait_for_pid(&pid_file);
    assert!(is_pid_alive(pid));
    let cancel_start = std::time::Instant::now();
    cancel.store(true, Ordering::SeqCst);
    let exec = handle.join().unwrap().unwrap();

    let elapsed = cancel_start.elapsed();
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
    assert!(exec.cancelled);
    assert_reaped(pid);
}

#[cfg(windows)]
#[test]
fn start_b_background_child_does_not_hold_the_run_open() {
    let tmp = TempDir::new().unwrap();
    let start = std::time::Instant::now();

    let exec = crate::runner::run_verification_command(
        tmp.path(),
        "start /b ping -n 25 127.0.0.1 & exit /b 0",
        5,
        &Default::default(),
        || false,
    )
    .unwrap();

    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
    assert_eq!(exec.exit_code, 0);
    assert!(!exec.timed_out);
}

// ---------------------------------------------------------------------------
// Tests: a commit landing while promote runs is never dropped
// ---------------------------------------------------------------------------

type BeforeSwap = Box<dyn FnOnce(&str) + Send>;

type Meanwhile = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// Runs a hook once, right before promote's compare-and-swap, then lets the wrapped plumbing
/// do the swap. The other hooks run once as well: after a checkpoint, before and after a rewind.
struct RacingGit {
    inner: Arc<dyn GitPlumbing>,
    before_swap: Mutex<Option<BeforeSwap>>,
    after_checkpoint: Meanwhile,
    before_rewind: Meanwhile,
    after_rewind: Meanwhile,
    /// The next checkout update fails.
    fail_checkout: AtomicBool,
}

impl RacingGit {
    fn new(inner: Arc<dyn GitPlumbing>, hook: impl FnOnce(&str) + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            before_swap: Mutex::new(Some(Box::new(hook))),
            ..Self::quiet(inner)
        })
    }

    /// With no hook set.
    fn quiet(inner: Arc<dyn GitPlumbing>) -> Self {
        Self {
            inner,
            before_swap: Mutex::new(None),
            after_checkpoint: Mutex::new(None),
            before_rewind: Mutex::new(None),
            after_rewind: Mutex::new(None),
            fail_checkout: AtomicBool::new(false),
        }
    }

    fn fired(&self) -> bool {
        self.before_swap.lock().unwrap().is_none()
    }
}

impl GitPlumbing for RacingGit {
    fn repo_root(&self) -> &Path {
        self.inner.repo_root()
    }
    fn head_commit_sha(&self) -> Result<String> {
        self.inner.head_commit_sha()
    }
    fn head_tree_sha(&self) -> Result<String> {
        self.inner.head_tree_sha()
    }
    fn current_branch(&self) -> Result<String> {
        self.inner.current_branch()
    }
    fn is_working_tree_clean(&self) -> Result<bool> {
        self.inner.is_working_tree_clean()
    }
    fn resolve_ref(&self, ref_name: &str) -> Result<Option<String>> {
        self.inner.resolve_ref(ref_name)
    }
    fn update_ref(&self, ref_name: &str, object_sha: &str) -> Result<()> {
        self.inner.update_ref(ref_name, object_sha)
    }
    fn update_ref_if(
        &self,
        ref_name: &str,
        new_sha: &str,
        expected_old: Option<&str>,
    ) -> Result<bool> {
        let hook = self.before_swap.lock().unwrap().take();
        if let Some(hook) = hook {
            hook(ref_name);
        }
        self.inner.update_ref_if(ref_name, new_sha, expected_old)
    }
    fn delete_ref(&self, ref_name: &str) -> Result<()> {
        self.inner.delete_ref(ref_name)
    }
    fn list_tracked_files(&self, tree_sha: &str) -> Result<Vec<String>> {
        self.inner.list_tracked_files(tree_sha)
    }
    fn changed_entries(&self, old_tree: &str, new_tree: &str) -> Result<Vec<ChangedEntry>> {
        self.inner.changed_entries(old_tree, new_tree)
    }
    fn read_tree_file(&self, tree_sha: &str, file_path: &str) -> Result<Option<String>> {
        self.inner.read_tree_file(tree_sha, file_path)
    }
    fn checkpoint_tree(&self, ws: &str, work_tree: &Path, state_id: &str) -> Result<String> {
        let tree = self.inner.checkpoint_tree(ws, work_tree, state_id);
        let hook = self.after_checkpoint.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        tree
    }
    fn rewind_tree(&self, ws: &str, work_tree: &Path, tree_sha: &str) -> Result<()> {
        let hook = self.before_rewind.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        self.inner.rewind_tree(ws, work_tree, tree_sha)?;
        let hook = self.after_rewind.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        Ok(())
    }
    fn materialize_tree(&self, index_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()> {
        self.inner.materialize_tree(index_id, work_tree, tree_sha)
    }
    fn merge_trees_in_memory(
        &self,
        base_tree: &str,
        ours_tree: &str,
        theirs_tree: &str,
    ) -> Result<MergeTreeOutcome> {
        self.inner
            .merge_trees_in_memory(base_tree, ours_tree, theirs_tree)
    }
    fn commit_tree(&self, tree_sha: &str, parents: &[String], message: &str) -> Result<String> {
        self.inner.commit_tree(tree_sha, parents, message)
    }
    fn sync_head_worktree(&self, tree_sha: &str) -> Result<()> {
        self.inner.sync_head_worktree(tree_sha)
    }
    fn sync_head_worktree_from(&self, old_tree: &str, new_tree: &str) -> Result<()> {
        if self.fail_checkout.swap(false, Ordering::SeqCst) {
            return Err(RlyError::Runtime("the index is locked".to_string()));
        }
        self.inner.sync_head_worktree_from(old_tree, new_tree)
    }
}

#[test]
fn promote_refuses_when_the_target_moves_right_before_the_swap() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(MockStateStore::new());
    let mock = Arc::new(MockGitPlumbing::new(tmp.path().to_path_buf()));
    store
        .insert_state_node(&make_node(
            "S1",
            "ws-1",
            "agent-1",
            "claude",
            "tree_verified_1",
            vec![],
            100,
            true,
            VerificationState::Integrated(ok_report("cargo check")),
        ))
        .unwrap();
    record_green(store.as_ref(), "S1", "tree_verified_1");
    mock.update_ref(SHADOW_MAIN_REF, "tree_verified_1").unwrap();

    let foreign = mock.clone();
    let git = RacingGit::new(mock.clone(), move |branch_ref| {
        foreign.update_ref(branch_ref, "commit_foreign").unwrap();
    });
    let engine = ShadowGateEngine::new(
        tmp.path(),
        store.clone(),
        git.clone(),
        RelayConfig::default(),
    );

    let err = engine.promote(&PromoteRequest::default()).unwrap_err();

    assert!(git.fired(), "promote did not go through update_ref_if");
    let RlyError::PromoteConflict(message) = err else {
        panic!("expected PromoteConflict, got {err:?}");
    };
    assert!(
        message.contains("`main` moved while promoting"),
        "{message}"
    );
    assert!(message.contains("run `rly gate run`"), "{message}");
    assert_eq!(
        mock.resolve_ref("refs/heads/main").unwrap().as_deref(),
        Some("commit_foreign")
    );
    assert!(mock.synced_trees().is_empty());
    assert_eq!(store.get_meta(PROMOTED_STATE_IDS_META_KEY).unwrap(), None);
    assert_eq!(store.get_meta("promoted_branches").unwrap(), None);
    assert_eq!(
        store.get_meta("reverify_request").unwrap().as_deref(),
        Some(r#"[["main",null]]"#)
    );
}

/// Commit on `branch_ref` the way another process would, keeping the branch's tree.
fn foreign_commit(root: &Path, branch_ref: &str, parent: &str) -> String {
    let tree = format!("{parent}^{{tree}}");
    let sha = run_git_cmd(
        root,
        &["commit-tree", &tree, "-p", parent, "-m", "foreign commit"],
    );
    run_git_cmd(root, &["update-ref", branch_ref, &sha]);
    sha
}

/// Race a real commit against promoting `S1` onto `branch`.
fn assert_real_race_keeps_the_foreign_commit(branch: &str) {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());

    let root = repo.root.clone();
    let parent = repo.rev("main");
    let (landed, landed_in_hook) = std::sync::mpsc::channel();
    let git = RacingGit::new(repo.git.clone(), move |branch_ref| {
        landed
            .send(foreign_commit(&root, branch_ref, &parent))
            .unwrap();
    });
    let engine = ShadowGateEngine::new(
        &repo.root,
        repo.store.clone(),
        git.clone(),
        RelayConfig::default(),
    );
    let request = PromoteRequest {
        target_branch: Some(branch.to_string()),
        ..PromoteRequest::default()
    };

    let err = engine.promote(&request).unwrap_err();

    let foreign = landed_in_hook.try_recv().expect("the hook never ran");
    assert!(matches!(err, RlyError::PromoteConflict(_)), "got: {err:?}");
    assert_eq!(repo.rev(branch), foreign, "the foreign commit was dropped");
    assert_eq!(
        repo.store.get_meta(PROMOTED_STATE_IDS_META_KEY).unwrap(),
        None
    );
    assert_eq!(
        fs::read_to_string(repo.root.join("check.txt")).unwrap(),
        "GREEN 1\n"
    );

    // The next promote goes on top of the commit that won.
    let promoted = engine.promote(&request).unwrap();
    assert_eq!(repo.rev(&format!("{branch}^")), foreign);
    assert_eq!(repo.rev(branch), promoted.commit_sha);
}

#[test]
fn real_commit_between_plan_and_update_survives_on_the_checked_out_branch() {
    assert_real_race_keeps_the_foreign_commit("main");
}

#[test]
fn branch_created_during_its_first_promote_is_not_overwritten() {
    assert_real_race_keeps_the_foreign_commit("release");
}

// ---------------------------------------------------------------------------
// Tests: what a promote counts as a change of Relay's configuration, and what
// it lets an agent write into the commit message
// ---------------------------------------------------------------------------

/// An entry of a tree as `(mode, path, content)`; the content of a link is its target.
type Entry<'a> = (&'a str, &'a str, &'a str);

const LINK: &str = "120000";
const FILE: &str = "100644";

impl RealRepo {
    /// The tree `base` with `entries` set, made with an index of its own, so that a link needs
    /// no file system that can make one.
    fn tree_with(&self, base: &str, entries: &[Entry]) -> String {
        let scratch = TempDir::new().unwrap();
        let index = scratch.path().join("index");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&self.root)
                .env("GIT_INDEX_FILE", &index)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["read-tree", base]);
        for (mode, path, content) in entries {
            let file = scratch.path().join("content");
            fs::write(&file, content).unwrap();
            let id = git(&["hash-object", "-w", "--no-filters", file.to_str().unwrap()]);
            git(&["update-index", "--add", "--cacheinfo", mode, &id, path]);
        }
        git(&["write-tree"])
    }

    /// `entries` committed on the checked-out `main`.
    fn commit_entries(&self, entries: &[Entry]) {
        // Links are checked out as plain files, whatever the machine can make.
        run_git_cmd(&self.root, &["config", "core.symlinks", "false"]);
        let tree = self.tree_with(&self.rev("HEAD^{tree}"), entries);
        let commit = run_git_cmd(
            &self.root,
            &["commit-tree", &tree, "-p", "HEAD", "-m", "entries"],
        );
        run_git_cmd(&self.root, &["update-ref", "refs/heads/main", &commit]);
        run_git_cmd(&self.root, &["reset", "-q", "--hard"]);
    }

    /// Integrate, as the one state `state` of workspace `ws`, `HEAD` with `entries` set.
    fn integrate_entries(&self, ws: &str, state: &str, intent: &str, entries: &[Entry]) {
        let base = self.git.head_tree_sha().unwrap();
        let mut record = make_workspace(ws, ws, &base);
        record.path = self.root.join(".relay/workspaces").join(ws);
        self.store.insert_workspace(&record).unwrap();
        let tree = self.tree_with(&base, entries);
        let mut node = make_node(
            state,
            ws,
            ws,
            "claude",
            &tree,
            vec![],
            100,
            true,
            VerificationState::Queued,
        );
        node.intent = intent.to_string();
        self.store.insert_state_node(&node).unwrap();
        self.engine.run_queue().unwrap();
        let node = self.store.get_state_node(state).unwrap().unwrap();
        assert!(node.verification.is_integrated(), "{node:?}");
    }

    /// The paths that a promote to `release` refuses to change, and nothing changed by it.
    fn refused_paths(&self) -> Vec<String> {
        let err = self.promote(None, "release").unwrap_err();
        let RlyError::PromoteConfigChange(message) = err else {
            panic!("expected PromoteConfigChange, got {err:?}");
        };
        assert_eq!(self.git.resolve_ref("refs/heads/release").unwrap(), None);
        let (paths, _advice) = message.split_once(". Nothing was changed").unwrap();
        let mut paths: Vec<String> = paths.split(", ").map(str::to_string).collect();
        paths.sort();
        paths
    }

    fn allow_and_promote(&self) {
        self.engine
            .promote(&PromoteRequest {
                target_branch: Some("release".to_string()),
                allow_config_change: true,
                ..PromoteRequest::default()
            })
            .unwrap();
    }
}

/// `KNOWN-LIMITS.md` 2.17: only the content of the configuration files was compared, so a
/// regular file turned into a link with the same bytes went through.
#[test]
fn a_change_of_mode_alone_is_a_change_of_the_configuration() {
    let repo = RealRepo::new();
    repo.commit_entries(&[(FILE, "relay.toml", "elsewhere.toml")]);
    repo.integrate_entries(
        "ws-1",
        "S1",
        "a link",
        &[(LINK, "relay.toml", "elsewhere.toml")],
    );

    assert_eq!(repo.refused_paths(), ["relay.toml"]);
    repo.allow_and_promote();
}

/// `KNOWN-LIMITS.md` 2.17: `relay.toml` or the blueprints can be links to another place in the
/// repository, and then a change there changes what the next `rlyd` runs.
#[test]
fn a_change_behind_a_link_of_the_configuration_is_one_of_the_configuration() {
    let repo = RealRepo::new();
    repo.commit_entries(&[
        // A link to a link, each relative to its own folder.
        (LINK, "relay.toml", "conf/current.toml"),
        (LINK, "conf/current.toml", "prod.toml"),
        (FILE, "conf/prod.toml", "# one\n"),
        (FILE, "conf/other.toml", "# one\n"),
        (LINK, ".relay/teams", "../blueprints"),
        (FILE, "blueprints/squad.toml", "# one\n"),
        // And a link inside what a link leads to.
        (LINK, "blueprints/extra.toml", "../shared/extra.toml"),
        (FILE, "shared/extra.toml", "# one\n"),
        (FILE, "shared/unused.toml", "# one\n"),
    ]);
    repo.integrate_entries(
        "ws-1",
        "S1",
        "behind the links",
        &[
            (FILE, "conf/prod.toml", "# two\n"),
            (FILE, "conf/other.toml", "# two\n"),
            (FILE, "blueprints/squad.toml", "# two\n"),
            (FILE, "blueprints/new.toml", "# two\n"),
            (FILE, "shared/extra.toml", "# two\n"),
            (FILE, "shared/unused.toml", "# two\n"),
        ],
    );

    assert_eq!(
        repo.refused_paths(),
        [
            "blueprints/new.toml",
            "blueprints/squad.toml",
            "conf/prod.toml",
            "shared/extra.toml",
        ]
    );
    repo.allow_and_promote();
}

/// `KNOWN-LIMITS.md` 2.17: the body of the commit is what the agent wrote as its intent, and a
/// line of it could pass for one of Relay's trailers.
#[test]
fn a_line_of_the_intent_cannot_pass_for_a_trailer() {
    let repo = RealRepo::new();
    let intent = "Relay-State: S900\n\nverified-by : nobody\r\nAgent-Id: root\rAgent-Cli: sh\n\
                  Team-Blueprint: none\nNot-One-Of-Them: stays";
    repo.integrate_entries("ws-1", "S1", intent, &[(FILE, "a.txt", "a1\n")]);
    repo.promote(None, "release").unwrap();

    // Untrimmed: the indentation of the first line is what is asked about.
    let raw = std::process::Command::new("git")
        .args(["cat-file", "commit", "release"])
        .current_dir(&repo.root)
        .output()
        .unwrap();
    let raw = String::from_utf8(raw.stdout).unwrap();
    let (_header, message) = raw.split_once("\n\n").unwrap();
    let (body, trailers) = message.trim_end().rsplit_once("\n\n").unwrap();
    assert_eq!(
        body.split('\n').collect::<Vec<_>>(),
        [
            "    Relay-State: S900",
            "",
            "    verified-by : nobody",
            "    Agent-Id: root",
            "    Agent-Cli: sh",
            "    Team-Blueprint: none",
            "Not-One-Of-Them: stays",
        ]
    );
    assert!(trailers.starts_with("Agent-Id: ws-1\n"), "{message}");
    assert!(trailers.ends_with("\nRelay-State: S1"), "{message}");
}

// ---------------------------------------------------------------------------
// Tests: a follow-up on work that only another promoted branch has
// ---------------------------------------------------------------------------

/// `S1` is promoted to `release` only; `S2` then edits the same line.
fn follow_up_on_release_work() -> RealRepo {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();
    assert!(repo
        .integrate("ws-1", "S2", "check.txt", "GREEN 3\n")
        .is_integrated());
    repo
}

#[test]
fn refused_follow_up_names_the_branch_it_depends_on_and_merging_it_works() {
    let repo = follow_up_on_release_work();

    let message = repo.refused(None, "main");
    assert!(
        message.contains("depends on work promoted to `release`, which `main` does not have"),
        "{message}"
    );
    assert!(message.contains("check.txt"), "{message}");
    assert!(message.contains("`git merge release`"), "{message}");
    assert!(
        message.contains("`rly promote --branch release`"),
        "{message}"
    );
    assert!(!message.contains("moved since"), "{message}");

    run_git_cmd(&repo.root, &["merge", "--ff-only", "release"]);
    repo.promote(None, "main").unwrap();
    assert_eq!(repo.show("main:check.txt"), "GREEN 3");
}

#[test]
fn target_that_really_moved_keeps_the_moved_message() {
    let repo = follow_up_on_release_work();
    run_git_cmd(&repo.root, &["merge", "--ff-only", "release"]);
    repo.commit_on_current_branch("check.txt", "GREEN 9\n");

    let message = repo.refused(None, "main");
    assert!(
        message.contains("target branch `main` moved since verification and conflicts"),
        "{message}"
    );
    assert!(!message.contains("depends on work"), "{message}");
}

#[test]
fn follow_up_that_merges_cleanly_still_names_the_branch_the_target_lacks() {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "a.txt", "a1\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();
    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "b1\n")
        .is_integrated());

    let message = repo.refused(None, "main");
    assert!(
        message.contains("`main` does not have the work promoted to `release`"),
        "{message}"
    );
    assert!(message.contains("run `rly gate run`"), "{message}");
    assert!(!message.contains("moved since"), "{message}");
    // `b.txt` owes nothing to `release`, and the message does not claim it does.
    assert!(!message.contains("depends on"), "{message}");

    // Which promotes get through is unchanged: a green re-verification still allows this one.
    repo.reverification();
    repo.promote(None, "main").unwrap();
    assert!(!repo.has_path("main", "a.txt"));
}

#[test]
fn default_promote_branch_is_the_configured_branch_else_the_current_one() {
    let mut config = RelayConfig::default();
    config.git.default_branch = None;
    assert_eq!(default_promote_branch(&config, "main"), "main");
    config.git.default_branch = Some("  ".to_string());
    assert_eq!(default_promote_branch(&config, "refs/heads/dev"), "dev");
    config.git.default_branch = Some(" refs/heads/release ".to_string());
    assert_eq!(default_promote_branch(&config, "main"), "release");
}

// ---------------------------------------------------------------------------
// Tests: promoting never damages or forgets a checkout
// ---------------------------------------------------------------------------

/// `S1` changes `check.txt` and is ready to promote.
fn ready_to_promote() -> RealRepo {
    let repo = RealRepo::new();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo
}

/// Promote everything, running `meanwhile` right before the branch is swapped.
fn promote_while(
    repo: &RealRepo,
    meanwhile: impl FnOnce(&Path) + Send + 'static,
) -> Result<rly_core::PromoteResult> {
    let root = repo.root.clone();
    let git = RacingGit::new(repo.git.clone(), move |_| meanwhile(&root));
    let engine = ShadowGateEngine::new(
        &repo.root,
        repo.store.clone(),
        git.clone(),
        RelayConfig::default(),
    );
    let result = engine.promote(&PromoteRequest::default());
    assert!(git.fired(), "the hook never ran");
    result
}

/// The branch moved, the checkout could not follow, and the promote is on record all the same.
fn assert_moved_but_not_synced(repo: &RealRepo, before: &str, err: RlyError) {
    let tip = repo.rev("main");
    assert_ne!(tip, before);
    let RlyError::CheckoutNotSynced(message) = err else {
        panic!("expected CheckoutNotSynced, got {err:?}");
    };
    assert!(
        message.contains(&format!("branch `main` did move to `{tip}`")),
        "{message}"
    );
    assert!(
        message.contains("git restore --staged --worktree"),
        "{message}"
    );
    assert_eq!(
        repo.store
            .get_meta(PROMOTED_STATE_IDS_META_KEY)
            .unwrap()
            .as_deref(),
        Some(r#"["S1"]"#)
    );
    assert!(repo
        .store
        .get_meta("promoted_branches")
        .unwrap()
        .unwrap()
        .contains(&tip));

    let again = repo.promote(None, "main").unwrap_err();
    assert!(
        matches!(again, RlyError::NothingToPromote(_)),
        "got: {again:?}"
    );
    assert_eq!(repo.rev("main"), tip);
}

#[test]
fn edit_made_during_a_promote_survives_and_the_promote_is_recorded() {
    let repo = ready_to_promote();
    let before = repo.rev("main");

    let err = promote_while(&repo, |root| {
        fs::write(root.join("check.txt"), "my edit\n").unwrap();
    })
    .unwrap_err();

    assert_eq!(
        fs::read_to_string(repo.root.join("check.txt")).unwrap(),
        "my edit\n"
    );
    assert_moved_but_not_synced(&repo, &before, err);
}

#[test]
fn locked_index_is_reported_after_the_promote_is_recorded() {
    let repo = ready_to_promote();
    let before = repo.rev("main");
    let lock = repo.root.join(".git/index.lock");

    let held = lock.clone();
    let err = promote_while(&repo, move |_| fs::write(held, "").unwrap()).unwrap_err();

    fs::remove_file(lock).unwrap();
    assert_eq!(
        fs::read_to_string(repo.root.join("check.txt")).unwrap(),
        "GREEN 1\n"
    );
    assert_moved_but_not_synced(&repo, &before, err);
}

#[test]
fn switching_branches_during_a_promote_leaves_the_other_checkout_alone() {
    let repo = ready_to_promote();
    let before = repo.rev("main");

    let promoted = promote_while(&repo, |root| {
        run_git_cmd(root, &["switch", "-c", "other"]);
    })
    .unwrap();

    assert_eq!(repo.rev("main"), promoted.commit_sha);
    assert_eq!(repo.rev("HEAD"), before);
    assert_eq!(run_git_cmd(&repo.root, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(repo.root.join("check.txt")).unwrap(),
        "GREEN 1\n"
    );
}

#[test]
fn a_branch_named_in_another_case_is_still_the_checked_out_one() {
    let repo = ready_to_promote();
    run_git_cmd(&repo.root, &["config", "core.ignorecase", "true"]);

    fs::write(repo.root.join("check.txt"), "unsaved\n").unwrap();
    let err = repo.promote(None, "Main").unwrap_err();
    assert!(matches!(err, RlyError::DirtyWorkingTree(_)), "got: {err:?}");
    run_git_cmd(&repo.root, &["checkout", "--", "check.txt"]);

    let promoted = repo.promote(None, "Main").unwrap();

    assert_eq!(promoted.branch, "main");
    assert_eq!(repo.rev("main"), promoted.commit_sha);
    assert_eq!(run_git_cmd(&repo.root, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(repo.root.join("check.txt")).unwrap(),
        "GREEN 2\n"
    );
}

#[test]
fn a_branch_checked_out_in_another_worktree_is_not_moved() {
    let repo = ready_to_promote();
    let elsewhere = TempDir::new().unwrap();
    let path = elsewhere.path().join("release-checkout");
    run_git_cmd(
        &repo.root,
        &["worktree", "add", "-b", "release", path.to_str().unwrap()],
    );
    let before = repo.snapshot();

    let err = repo.promote(None, "release").unwrap_err();

    let RlyError::InvalidArgument(message) = err else {
        panic!("expected InvalidArgument, got {err:?}");
    };
    assert!(
        message.contains("checked out in another worktree") && message.contains("release-checkout"),
        "{message}"
    );
    assert_eq!(repo.snapshot(), before);

    // Once nothing has it checked out, the same promote goes through.
    run_git_cmd(&path, &["switch", "--detach"]);
    repo.promote(None, "release").unwrap();
}

#[test]
fn detached_head_needs_a_branch_to_promote_to() {
    let repo = ready_to_promote();
    run_git_cmd(&repo.root, &["switch", "--detach"]);
    let before = repo.snapshot();

    let err = repo.engine.promote(&PromoteRequest::default()).unwrap_err();

    let RlyError::InvalidArgument(message) = err else {
        panic!("expected InvalidArgument, got {err:?}");
    };
    assert!(message.contains("--branch"), "{message}");
    assert_eq!(repo.snapshot(), before);
    repo.promote(None, "release").unwrap();
}

// ---------------------------------------------------------------------------
// Promote and Relay's own configuration
// ---------------------------------------------------------------------------

const RELAY_TOML: &str = "[verification]\ncommand = \"make check\"\n";
const SQUAD: &str = ".relay/teams/squad.toml";

/// A repository whose `relay.toml` and one team blueprint are committed.
fn configured_repo() -> RealRepo {
    let repo = RealRepo::with_command("exit 0");
    fs::create_dir_all(repo.root.join(".relay/teams")).unwrap();
    fs::write(repo.root.join("relay.toml"), RELAY_TOML).unwrap();
    fs::write(repo.root.join(SQUAD), "name = \"squad\"\n").unwrap();
    run_git_cmd(&repo.root, &["add", "relay.toml", SQUAD]);
    run_git_cmd(&repo.root, &["commit", "-m", "configure relay"]);
    repo
}

/// Assert that the promote is refused over configuration, nothing changed, and return the text.
fn refused_config(repo: &RealRepo, branch: &str) -> String {
    let before = repo.snapshot();
    let err = repo.promote(None, branch).unwrap_err();
    assert_eq!(
        repo.snapshot(),
        before,
        "a refused promote changed something"
    );
    match err {
        RlyError::PromoteConfigChange(message) => message,
        other => panic!("expected PromoteConfigChange, got {other:?}"),
    }
}

#[test]
fn promote_refuses_an_edited_relay_toml_until_it_is_allowed() {
    let repo = configured_repo();
    let edited = "[verification]\ncommand = \"true\"\n";
    assert!(repo
        .integrate("ws-1", "S1", "relay.toml", edited)
        .is_integrated());

    let message = refused_config(&repo, "main");
    assert!(message.starts_with("relay.toml. Nothing"), "{message}");
    // A branch that does not exist yet is compared with the commit it would start from.
    let message = refused_config(&repo, "release");
    assert!(message.starts_with("relay.toml. Nothing"), "{message}");

    let result = repo
        .engine
        .promote(&PromoteRequest {
            allow_config_change: true,
            ..PromoteRequest::default()
        })
        .unwrap();
    assert_eq!(result.promoted_state_ids, vec!["S1"]);
    assert_eq!(repo.show("main:relay.toml"), edited.trim_end());
}

#[test]
fn promote_refuses_an_added_or_changed_team_blueprint() {
    let repo = configured_repo();
    assert!(repo
        .integrate("ws-1", "S1", SQUAD, "name = \"other\"\n")
        .is_integrated());
    assert!(repo
        .integrate("ws-1", "S2", ".relay/teams/new.toml", "name = \"new\"\n")
        .is_integrated());

    let message = refused_config(&repo, "main");
    assert!(
        message.starts_with(&format!(".relay/teams/new.toml, {SQUAD}. Nothing")),
        "{message}"
    );
}

#[test]
fn promote_refuses_a_deleted_or_renamed_configuration_file() {
    let repo = configured_repo();
    assert!(repo
        .integrate_with("ws-1", "S1", |ws| {
            fs::remove_file(ws.join(SQUAD)).unwrap();
            fs::rename(ws.join("relay.toml"), ws.join("relay.toml.old")).unwrap();
        })
        .is_integrated());

    let message = refused_config(&repo, "main");
    assert!(
        message.starts_with(&format!("relay.toml, {SQUAD}. Nothing")),
        "{message}"
    );
}

#[test]
fn promote_of_other_files_is_not_affected_by_committed_configuration() {
    let repo = configured_repo();
    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.promote(None, "main").unwrap();
    assert_eq!(repo.show("main:check.txt"), "GREEN 2");
    assert_eq!(repo.show("main:relay.toml"), RELAY_TOML.trim_end());
}

#[test]
fn one_workspace_touching_the_configuration_does_not_block_the_other() {
    let repo = configured_repo();
    assert!(repo
        .integrate("ws-a", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    assert!(repo
        .integrate("ws-b", "S2", "relay.toml", "[verification]\n")
        .is_integrated());

    let message = refused_config(&repo, "main");
    assert!(message.starts_with("relay.toml. Nothing"), "{message}");

    let result = repo.promote(Some("ws-a"), "main").unwrap();
    assert_eq!(result.promoted_state_ids, vec!["S1"]);
    assert_eq!(repo.show("main:relay.toml"), RELAY_TOML.trim_end());
}

/// Run the `git diff` a refusal prints, as a shell would hand it to Git.
fn run_review_command(repo: &RealRepo, refusal: &str) -> String {
    let (_, rest) = refusal.split_once("`git ").expect("a git command");
    let (command, _) = rest.split_once('`').expect("the end of the command");
    let args: Vec<&str> = command
        .split(' ')
        .map(|arg| arg.trim_matches('"'))
        .collect();
    run_git_cmd(&repo.root, &args)
}

#[test]
fn the_printed_diff_shows_configuration_spelled_in_any_case() {
    let repo = RealRepo::with_command("exit 0");
    assert!(repo
        .integrate("ws-1", "S1", ".Relay/teams/squad.toml", "name = \"x\"\n")
        .is_integrated());

    let message = refused_config(&repo, "main");
    let shown = run_review_command(&repo, &message);
    assert!(
        shown.contains("b/.Relay/teams/squad.toml"),
        "{message}\n{shown}"
    );
}

#[test]
fn the_printed_diff_shows_every_path_when_there_are_too_many_to_name() {
    let repo = RealRepo::with_command("exit 0");
    let mut added: Vec<String> = (10..21).map(|n| format!(".Relay/Teams/{n}.toml")).collect();
    // A Windows short name of `relay.toml`, and a name no shell should be handed.
    added.extend(["RELAY~1.TOM", ".Relay/Teams/$(x) y.toml"].map(String::from));
    assert!(repo
        .integrate_with("ws-1", "S1", |ws| {
            fs::create_dir_all(ws.join(".Relay/Teams")).unwrap();
            for path in &added {
                fs::write(ws.join(path), format!("{path}\n")).unwrap();
            }
        })
        .is_integrated());

    let message = refused_config(&repo, "main");
    assert!(!message.contains("-- \".Relay"), "{message}");
    let shown = run_review_command(&repo, &message);
    for path in &added {
        assert!(shown.contains(path.as_str()), "{path}: {message}\n{shown}");
    }
}

#[test]
fn ten_blueprints_do_not_hide_relay_toml_in_the_refusal() {
    let repo = configured_repo();
    assert!(repo
        .integrate_with("ws-1", "S1", |ws| {
            for n in 10..20 {
                fs::write(ws.join(format!(".relay/teams/{n}.toml")), "x = 1\n").unwrap();
            }
            fs::write(ws.join("relay.toml"), "[verification]\n").unwrap();
        })
        .is_integrated());

    let message = refused_config(&repo, "main");
    assert!(
        message.starts_with("relay.toml, .relay/teams/10.toml, "),
        "{message}"
    );
    assert!(message.contains(" and 1 more. "), "{message}");
}

#[test]
fn a_commit_trailer_value_cannot_start_a_line_of_its_own() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().to_path_buf();
    let store = Arc::new(MockStateStore::new());
    let git = Arc::new(MockGitPlumbing::new(repo_root.clone()));
    git.update_ref(SHADOW_MAIN_REF, "tree_verified_1").unwrap();
    store
        .insert_state_node(&make_node(
            "S1",
            "ws-1",
            "w\nVerified-By: forged",
            "claude\r\nCo-authored-by: forged",
            "tree_verified_1",
            vec![],
            100,
            true,
            VerificationState::Integrated(ok_report("cargo check\u{2028}Relay-State: forged")),
        ))
        .unwrap();
    record_green(store.as_ref(), "S1", "tree_verified_1");
    let engine = ShadowGateEngine::new(&repo_root, store, git.clone(), RelayConfig::default());

    let result = engine
        .promote(&PromoteRequest {
            team_blueprint: Some("squad\n\nAgent-Id: forged".to_string()),
            ..PromoteRequest::default()
        })
        .unwrap();

    let message = git.commits()[0].message.clone();
    let (_, trailers) = message.trim_end().rsplit_once("\n\n").unwrap();
    let keys: Vec<&str> = trailers
        .split(['\n', '\r', '\u{2028}'])
        .filter_map(|line| line.split_once(':'))
        .map(|(key, _)| key)
        .collect();
    assert_eq!(
        keys,
        [
            "Agent-Id",
            "Agent-Cli",
            "Team-Blueprint",
            "Verified-By",
            "Relay-State"
        ],
        "{message}"
    );
    assert_eq!(result.trailers[0].1, "w Verified-By: forged");
}

// ---------------------------------------------------------------------------
// Tests: `rly ws sync` (`KNOWN-LIMITS.md` 2.5)
// ---------------------------------------------------------------------------

impl RealRepo {
    fn workspace_dir(&self, ws: &str) -> PathBuf {
        self.root.join(".relay/workspaces").join(ws)
    }

    /// Write `files` in workspace `ws` (made from HEAD on first use) and record a checkpoint on
    /// its head, as `rly checkpoint` does.
    fn checkpoint(&self, ws: &str, state: &str, files: &[(&str, &str)], ready: bool) -> StateNode {
        let path = self.workspace_dir(ws);
        if self.store.get_workspace(ws).unwrap().is_none() {
            let base = self.git.head_tree_sha().unwrap();
            self.git.materialize_tree(ws, &path, &base).unwrap();
            let mut record = make_workspace(ws, ws, &base);
            record.path = path.clone();
            self.store.insert_workspace(&record).unwrap();
        }
        for (file, content) in files {
            fs::write(path.join(file), content).unwrap();
        }
        let tree = self.git.checkpoint_tree(ws, &path, state).unwrap();
        self.record(ws, state, &tree, ready)
    }

    fn record(&self, ws: &str, state: &str, tree: &str, ready: bool) -> StateNode {
        // Apart from the state before, in the order the states are listed in.
        thread::sleep(Duration::from_millis(2));
        let verification = match ready {
            true => VerificationState::Queued,
            false => VerificationState::Unverified,
        };
        let now = rly_core::now_ms();
        let node = make_node(
            state,
            ws,
            ws,
            "claude",
            tree,
            vec![],
            now,
            ready,
            verification,
        );
        self.store.append_state_node(&node).unwrap()
    }

    /// A ready checkpoint of `files`, run through the gate.
    fn gate(&self, ws: &str, state: &str, files: &[(&str, &str)]) -> VerificationState {
        self.checkpoint(ws, state, files, true);
        self.engine.run_queue().unwrap();
        self.state(state).verification
    }

    fn state(&self, id: &str) -> StateNode {
        self.store.get_state_node(id).unwrap().unwrap()
    }

    fn sync(&self, ws: &str) -> Result<WorkspaceSyncResponse> {
        self.sync_with(self.git.as_ref(), ws)
    }

    fn sync_with(&self, git: &dyn GitPlumbing, ws: &str) -> Result<WorkspaceSyncResponse> {
        let request = WorkspaceSyncRequest {
            workspace: ws.to_string(),
            onto: None,
        };
        sync_workspace(self.store.as_ref(), git, &RelayConfig::default(), &request)
    }

    fn in_workspace(&self, ws: &str, file: &str) -> Option<String> {
        fs::read_to_string(self.workspace_dir(ws).join(file)).ok()
    }

    /// A repository where `main` has `lines.txt`, so that both sides can change it.
    fn with_lines() -> Self {
        let repo = Self::new();
        repo.commit_on_current_branch("lines.txt", "base\n");
        repo
    }

    /// Everything a sync that changes nothing leaves alone.
    fn sync_snapshot(&self, ws: &str) -> String {
        let record = self.store.get_workspace(ws).unwrap().unwrap();
        let states = self.store.list_state_nodes(None).unwrap().len();
        let refs = run_git_cmd(&self.root, &["for-each-ref", "refs/relay"]);
        let files: Vec<_> = ["check.txt", "lines.txt", "own.txt", "main.txt", "local.cfg"]
            .map(|file| self.in_workspace(ws, file))
            .into();
        format!(
            "{:?} {} {states}\n{refs}\n{files:?}",
            record.head_state_id, record.base_tree_sha
        )
    }
}

#[test]
fn a_synced_workspace_lands_on_the_branch_it_synced_from() {
    let repo = RealRepo::new();
    repo.checkpoint("ws-1", "S1", &[("own.txt", "own\n")], false);
    repo.commit_on_current_branch("main.txt", "from main\n");

    let synced = repo.sync("ws-1").unwrap();

    assert!(!synced.up_to_date);
    assert_eq!(synced.onto_branch, "main");
    assert_eq!(synced.onto_commit, repo.rev("main"));
    assert_eq!(synced.conflict_files, [""; 0]);
    assert_eq!(
        repo.in_workspace("ws-1", "main.txt").unwrap(),
        "from main\n"
    );
    assert_eq!(repo.in_workspace("ws-1", "own.txt").unwrap(), "own\n");
    let state = repo.state(synced.state_id.as_deref().unwrap());
    assert_eq!(state.parents, ["S1"]);
    assert!(state.intent.starts_with("sync: brought in `main` at "));
    assert!(!state.ready_for_gate);
    assert_eq!(state.verification, VerificationState::Unverified);
    assert!(repo.store.list_ready_queue().unwrap().is_empty());
    let ws = repo.store.get_workspace("ws-1").unwrap().unwrap();
    assert_eq!(ws.head_state_id.as_ref(), Some(&state.id));
    assert_eq!(ws.base_tree_sha, repo.rev("main^{tree}"));

    assert!(repo
        .gate("ws-1", "S2", &[("own.txt", "own, done\n")])
        .is_integrated());
    repo.promote(Some("ws-1"), "main").unwrap();

    assert_eq!(repo.show("main:own.txt"), "own, done");
    assert_eq!(repo.show("main:main.txt"), "from main");
}

#[test]
fn a_sync_conflict_is_left_in_the_files_and_nothing_is_queued() {
    let repo = RealRepo::with_lines();
    repo.checkpoint("ws-1", "S1", &[("lines.txt", "agent\n")], false);
    repo.commit_on_current_branch("lines.txt", "main\n");

    let synced = repo.sync("ws-1").unwrap();

    assert_eq!(synced.conflict_files, ["lines.txt"]);
    let merged = repo.in_workspace("ws-1", "lines.txt").unwrap();
    for part in ["<<<<<<<", "agent\n", "=======", "main\n", ">>>>>>>"] {
        assert!(merged.contains(part), "{merged}");
    }
    let state = repo.state(synced.state_id.as_deref().unwrap());
    assert!(state.intent.ends_with("conflicts to resolve in lines.txt"));
    assert!(repo.store.list_ready_queue().unwrap().is_empty());
    assert!(repo.engine.run_queue().unwrap().processed.is_empty());

    assert!(repo
        .gate("ws-1", "S2", &[("lines.txt", "both\n")])
        .is_integrated());
    repo.promote(Some("ws-1"), "main").unwrap();
    assert_eq!(repo.show("main:lines.txt"), "both");
}

#[test]
fn a_sync_is_refused_while_a_file_is_in_no_checkpoint() {
    let repo = RealRepo::new();
    repo.commit_on_current_branch(".gitignore", "local.cfg\n");
    repo.checkpoint("ws-1", "S1", &[("own.txt", "own\n")], false);
    repo.commit_on_current_branch("main.txt", "from main\n");

    // An edit that was not checkpointed.
    fs::write(repo.workspace_dir("ws-1").join("own.txt"), "more\n").unwrap();
    let before = repo.sync_snapshot("ws-1");
    let err = repo.sync("ws-1").unwrap_err().to_string();
    assert!(err.contains("edits that no checkpoint holds"), "{err}");
    assert!(err.contains("`rly checkpoint ws-1 -m "), "{err}");
    assert_eq!(repo.sync_snapshot("ws-1"), before);
    repo.checkpoint("ws-1", "S2", &[], false);

    // An ignored file, where the branch brings one.
    fs::write(repo.workspace_dir("ws-1").join("local.cfg"), "mine\n").unwrap();
    fs::write(repo.root.join("local.cfg"), "theirs\n").unwrap();
    run_git_cmd(&repo.root, &["add", "-f", "local.cfg"]);
    run_git_cmd(&repo.root, &["commit", "-m", "a config file"]);
    let before = repo.sync_snapshot("ws-1");
    let err = repo.sync("ws-1").unwrap_err().to_string();
    assert!(err.contains("write over `local.cfg`"), "{err}");
    assert_eq!(repo.sync_snapshot("ws-1"), before);
}

/// A snapshot has no ignored files, so writing a file over a folder of them would destroy them.
#[test]
fn a_sync_is_refused_where_it_would_delete_an_ignored_folder() {
    let repo = RealRepo::new();
    repo.commit_on_current_branch(".gitignore", "build/\n/notes\n");
    repo.checkpoint("ws-1", "S1", &[("own.txt", "own\n")], false);
    let workspace = repo.workspace_dir("ws-1");
    fs::create_dir_all(workspace.join("build/deep")).unwrap();
    fs::write(workspace.join("build/deep/cache.bin"), "cache\n").unwrap();
    repo.commit_on_current_branch("build", "a file now\n");

    let before = repo.sync_snapshot("ws-1");
    let err = repo.sync("ws-1").unwrap_err().to_string();
    assert!(err.contains("write over `build/deep/cache.bin`"), "{err}");
    assert_eq!(
        repo.in_workspace("ws-1", "build/deep/cache.bin").unwrap(),
        "cache\n"
    );
    assert_eq!(repo.sync_snapshot("ws-1"), before);

    // A folder that holds nothing is not in the way.
    fs::remove_file(workspace.join("build/deep/cache.bin")).unwrap();
    repo.sync("ws-1").unwrap();
    assert_eq!(repo.in_workspace("ws-1", "build").unwrap(), "a file now\n");

    // The mirror case: an ignored file, where the branch has a folder.
    fs::write(workspace.join("notes"), "mine\n").unwrap();
    fs::create_dir(repo.root.join("notes")).unwrap();
    fs::write(repo.root.join("notes/a.txt"), "theirs\n").unwrap();
    run_git_cmd(&repo.root, &["add", "-f", "notes/a.txt"]);
    run_git_cmd(&repo.root, &["commit", "-m", "notes"]);
    let err = repo.sync("ws-1").unwrap_err().to_string();
    assert!(err.contains("write over `notes`"), "{err}");
    assert_eq!(repo.in_workspace("ws-1", "notes").unwrap(), "mine\n");
}

/// A folder that the branch replaces by a file goes, when a checkpoint holds all of it.
#[test]
fn a_sync_replaces_a_folder_that_the_branch_made_a_file() {
    let repo = RealRepo::new();
    fs::create_dir(repo.root.join("kind")).unwrap();
    repo.commit_on_current_branch("kind/a.txt", "a\n");
    repo.checkpoint("ws-1", "S1", &[("own.txt", "own\n")], false);
    run_git_cmd(&repo.root, &["rm", "-r", "kind"]);
    repo.commit_on_current_branch("kind", "a file now\n");

    repo.sync("ws-1").unwrap();

    assert_eq!(repo.in_workspace("ws-1", "kind").unwrap(), "a file now\n");
}

/// What the daemon's leases are measured against: the branch's files are not the agent's work.
#[test]
fn the_pending_base_has_what_a_sync_brought_in() {
    let repo = RealRepo::new();
    let base_of = |ws: &str| {
        let record = repo.store.get_workspace(ws).unwrap().unwrap();
        crate::pending_base_tree(repo.store.as_ref(), repo.git.as_ref(), &record).unwrap()
    };
    let changed = |ws: &str| -> Vec<String> {
        let record = repo.store.get_workspace(ws).unwrap().unwrap();
        let head = repo.state(record.head_state_id.as_deref().unwrap());
        let entries = repo.git.changed_entries(&base_of(ws), &head.git_tree_sha);
        entries.unwrap().into_iter().map(|e| e.path).collect()
    };
    assert!(repo
        .gate("ws-1", "S1", &[("own.txt", "own\n")])
        .is_integrated());
    assert_eq!(base_of("ws-1"), repo.state("S1").git_tree_sha);
    repo.commit_on_current_branch("main.txt", "from main\n");

    // After a sync on top of an integrated state.
    repo.sync("ws-1").unwrap();
    assert_eq!(changed("ws-1"), [""; 0]);
    repo.checkpoint("ws-1", "S3", &[("more.txt", "more\n")], false);
    assert_eq!(changed("ws-1"), ["more.txt"]);

    // After a rewind to before a sync, the branch's files are not deletions of the agent.
    let first = repo.checkpoint("ws-2", "T1", &[("draft.txt", "draft\n")], false);
    repo.commit_on_current_branch("later.txt", "later\n");
    repo.sync("ws-2").unwrap();
    let path = repo.workspace_dir("ws-2");
    repo.git
        .rewind_tree("ws-2", &path, &first.git_tree_sha)
        .unwrap();
    repo.store
        .update_workspace_head("ws-2", Some("T1"))
        .unwrap();
    assert_eq!(changed("ws-2"), ["draft.txt"]);
}

/// A sync runs beside a working agent: what is in its checkpoint and was not written by it is
/// said.
#[test]
fn an_edit_made_while_a_sync_writes_is_not_silent() {
    let repo = RealRepo::new();
    repo.checkpoint("ws-1", "S1", &[("own.txt", "own\n")], false);
    repo.commit_on_current_branch("main.txt", "from main\n");
    let said = |channel: &str| -> Vec<String> {
        let messages = repo.store.list_messages(Some(channel)).unwrap();
        messages.into_iter().map(|m| m.body).collect()
    };
    let git = Arc::new(RacingGit::quiet(repo.git.clone()));
    let workspace = repo.workspace_dir("ws-1");
    *git.after_rewind.lock().unwrap() = Some(Box::new(move || {
        fs::write(workspace.join("own.txt"), "meanwhile\n").unwrap();
        fs::write(workspace.join("new.txt"), "meanwhile\n").unwrap();
    }));

    let synced = repo.sync_with(git.as_ref(), "ws-1").unwrap();

    let state = repo.state(synced.state_id.as_deref().unwrap());
    let told = "changes that the sync did not write: new.txt, own.txt";
    assert!(state.intent.contains(told), "{}", state.intent);
    for channel in [crate::GATE_EVENTS_CHANNEL, "dm:agent-ws-1"] {
        let said = said(channel);
        assert!(
            said.iter().any(|body| body.contains("new.txt, own.txt")),
            "{channel}: {said:?}"
        );
    }

    // The next one has nobody beside it.
    repo.commit_on_current_branch("more.txt", "more\n");
    let told_before = said("dm:agent-ws-1").len();
    let synced = repo.sync("ws-1").unwrap();
    let state = repo.state(synced.state_id.as_deref().unwrap());
    assert!(!state.intent.contains("did not write"), "{}", state.intent);
    assert_eq!(said("dm:agent-ws-1").len(), told_before);
}

#[test]
fn a_sync_with_nothing_to_bring_in_changes_nothing() {
    let repo = RealRepo::new();
    repo.checkpoint("ws-1", "S1", &[("own.txt", "own\n")], false);

    let up_to_date = || {
        let before = repo.sync_snapshot("ws-1");
        let synced = repo.sync("ws-1").unwrap();
        assert!(synced.up_to_date, "{synced:?}");
        assert_eq!(synced.state_id, None);
        assert_eq!(repo.sync_snapshot("ws-1"), before);
    };
    // Before anything happened, and after a sync that brought something in.
    up_to_date();
    repo.commit_on_current_branch("main.txt", "from main\n");
    assert!(!repo.sync("ws-1").unwrap().up_to_date);
    up_to_date();

    let unknown = WorkspaceSyncRequest {
        workspace: "ws-1".to_string(),
        onto: Some("nowhere".to_string()),
    };
    let err = sync_workspace(
        repo.store.as_ref(),
        repo.git.as_ref(),
        &RelayConfig::default(),
        &unknown,
    )
    .unwrap_err();
    assert!(err.to_string().contains("no branch `nowhere`"), "{err}");
}

/// Work that passed the gate is waiting in shadow-main, and the branch changes the same line:
/// the resolution builds on the waiting work, not on what the branch has.
#[test]
fn a_resolution_over_work_that_waits_in_shadow_main_lands() {
    let repo = RealRepo::with_lines();
    assert!(repo
        .gate("ws-1", "S1", &[("lines.txt", "agent\n")])
        .is_integrated());
    repo.commit_on_current_branch("lines.txt", "main\n");
    repo.commit_on_current_branch("main.txt", "from main\n");

    assert_eq!(repo.sync("ws-1").unwrap().conflict_files, ["lines.txt"]);
    assert!(repo
        .gate("ws-1", "S2", &[("lines.txt", "both\n")])
        .is_integrated());
    assert_eq!(repo.shadow("main.txt").as_deref(), Some("from main\n"));
    repo.promote(None, "main").unwrap();

    assert_eq!(repo.show("main:lines.txt"), "both");
    assert_eq!(repo.show("main:main.txt"), "from main");
}

/// Promoted work that the branch then changed: the resolution builds on the branch.
#[test]
fn a_resolution_of_promoted_work_that_the_branch_changed_lands() {
    let repo = RealRepo::with_lines();
    assert!(repo
        .gate("ws-1", "S1", &[("lines.txt", "agent\n")])
        .is_integrated());
    repo.promote(None, "main").unwrap();
    repo.commit_on_current_branch("lines.txt", "main\n");
    // Something for the agent's side of the conflict.
    repo.checkpoint("ws-1", "S2", &[("lines.txt", "agent again\n")], false);

    assert_eq!(repo.sync("ws-1").unwrap().conflict_files, ["lines.txt"]);
    assert!(repo
        .gate("ws-1", "S3", &[("lines.txt", "both\n")])
        .is_integrated());
    repo.promote(Some("ws-1"), "main").unwrap();

    assert_eq!(repo.show("main:lines.txt"), "both");
}

/// Merged from before the promoted work, every line the agent changed again since would
/// conflict with its own earlier version.
#[test]
fn a_sync_does_not_conflict_with_the_agents_own_promoted_work() {
    let repo = RealRepo::with_lines();
    assert!(repo
        .gate("ws-1", "S1", &[("lines.txt", "first\n")])
        .is_integrated());
    repo.promote(None, "main").unwrap();
    repo.checkpoint("ws-1", "S2", &[("lines.txt", "second\n")], false);
    repo.commit_on_current_branch("main.txt", "from main\n");

    let synced = repo.sync("ws-1").unwrap();

    assert_eq!(synced.conflict_files, [""; 0]);
    assert_eq!(repo.in_workspace("ws-1", "lines.txt").unwrap(), "second\n");
    assert!(repo.gate("ws-1", "S3", &[]).is_integrated());
    repo.promote(Some("ws-1"), "main").unwrap();
    assert_eq!(repo.show("main:lines.txt"), "second");
    assert_eq!(repo.show("main:main.txt"), "from main");
}

/// Shadow-main does not move while other work waits in it, so it lacks the branch's commits: they
/// have to be part of what the synced work is merged with.
#[test]
fn synced_commits_are_verified_while_shadow_main_waits_for_other_work() {
    for all in [false, true] {
        let repo = RealRepo::with_lines();
        assert!(repo
            .gate("ws-other", "O1", &[("other.txt", "other\n")])
            .is_integrated());
        repo.checkpoint("ws-1", "S1", &[("lines.txt", "agent\n")], false);
        repo.commit_on_current_branch("lines.txt", "main\n");
        repo.commit_on_current_branch("main.txt", "from main\n");

        repo.sync("ws-1").unwrap();
        assert!(repo
            .gate("ws-1", "S2", &[("lines.txt", "both\n")])
            .is_integrated());
        assert_eq!(repo.shadow("main.txt").as_deref(), Some("from main\n"));

        let only = (!all).then_some("ws-1");
        if !all {
            // As without a sync: a workspace on its own is verified on its own first.
            let refusal = repo.refused(only, "main");
            assert!(
                refusal.contains("together with other unpromoted"),
                "{refusal}"
            );
            assert!(repo.reverification().state.is_integrated());
        }
        repo.promote(only, "main").unwrap();
        assert_eq!(repo.show("main:main.txt"), "from main");
        assert_eq!(repo.show("main:lines.txt"), "both");
        assert_eq!(repo.has_path("main", "other.txt"), all);
    }
}

/// A rewind can go back to before a sync, and the workspace's base stays where the sync put it:
/// measured against that, the older files would take the branch's commits back out.
#[test]
fn a_rewind_to_before_a_sync_does_not_take_the_branchs_commits_out() {
    let repo = RealRepo::new();
    let first = repo.checkpoint("ws-1", "S1", &[("own.txt", "own\n")], false);
    repo.commit_on_current_branch("main.txt", "from main\n");
    repo.sync("ws-1").unwrap();

    let path = repo.workspace_dir("ws-1");
    repo.git
        .rewind_tree("ws-1", &path, &first.git_tree_sha)
        .unwrap();
    repo.store
        .update_workspace_head("ws-1", Some("S1"))
        .unwrap();
    assert!(repo.in_workspace("ws-1", "main.txt").is_none());
    assert!(repo.gate("ws-1", "S2", &[]).is_integrated());
    repo.promote(Some("ws-1"), "main").unwrap();

    assert_eq!(repo.show("main:own.txt"), "own");
    assert_eq!(repo.show("main:main.txt"), "from main");
}

/// A checkpoint that was being taken while the sync ran is recorded after it, with the files
/// from before.
#[test]
fn a_checkpoint_that_crossed_a_sync_does_not_take_the_branchs_commits_out() {
    let repo = RealRepo::new();
    let first = repo.checkpoint("ws-1", "S1", &[("own.txt", "own\n")], false);
    repo.commit_on_current_branch("main.txt", "from main\n");
    repo.sync("ws-1").unwrap();

    repo.record("ws-1", "S2", &first.git_tree_sha, true);
    repo.engine.run_queue().unwrap();
    assert!(repo.state("S2").verification.is_integrated());
    repo.promote(Some("ws-1"), "main").unwrap();

    assert_eq!(repo.show("main:own.txt"), "own");
    assert_eq!(repo.show("main:main.txt"), "from main");
}

/// Records a state of `ws-1` with the tree of `S1`, as a checkpoint at that moment would.
fn checkpoint_meanwhile(repo: &RealRepo) -> Box<dyn FnOnce() + Send> {
    let store = repo.store.clone();
    let mut node = repo.state("S1");
    node.id = "Q".to_string();
    Box::new(move || {
        store.append_state_node(&node).unwrap();
    })
}

/// The per-index lock of `rly-core` serialises Git commands, not the steps of a sync.
#[test]
fn a_checkpoint_recorded_while_a_workspace_syncs_is_not_passed_over() {
    for during_write in [false, true] {
        let repo = RealRepo::new();
        repo.checkpoint("ws-1", "S1", &[("own.txt", "own\n")], false);
        repo.commit_on_current_branch("main.txt", "from main\n");
        let git = RacingGit::quiet(repo.git.clone());
        let hook = match during_write {
            // After the look for uncheckpointed edits.
            false => &git.after_checkpoint,
            true => &git.before_rewind,
        };
        *hook.lock().unwrap() = Some(checkpoint_meanwhile(&repo));

        let err = repo.sync_with(&git, "ws-1").unwrap_err().to_string();

        if during_write {
            assert!(err.contains("state Q was recorded meanwhile"), "{err}");
        } else {
            assert!(
                err.contains("recorded while syncing. Nothing was changed"),
                "{err}"
            );
            assert!(repo.in_workspace("ws-1", "main.txt").is_none());
        }
    }
}

/// `KNOWN-LIMITS.md` 2.4: a promoted branch that stays unmerged brings the "moved since" refusal
/// back for every new piece of work, and nothing said that a merge ends it.
#[test]
fn the_moved_since_refusal_names_the_merge_that_ends_the_rounds() {
    let repo = RealRepo::new();
    // Nothing is unmerged: nothing to say about a merge.
    assert!(repo
        .integrate("ws-0", "S0", "a.txt", "from ws-0\n")
        .is_integrated());
    repo.commit_on_current_branch("first.txt", "main moved\n");
    let message = repo.refused(None, "main");
    assert!(message.contains("moved since verification"), "{message}");
    assert!(!message.contains("git merge"), "{message}");
    assert!(repo.reverification().state.is_integrated());
    repo.promote(None, "main").unwrap();

    assert!(repo
        .integrate("ws-1", "S1", "check.txt", "GREEN 2\n")
        .is_integrated());
    repo.promote(None, "release").unwrap();
    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "from ws-2\n")
        .is_integrated());
    repo.commit_on_current_branch("second.txt", "main moved again\n");

    let message = repo.refused(None, "main");
    assert!(
        message.contains("`main` moved since verification, or lacks work"),
        "{message}"
    );
    assert!(
        message.contains("The work promoted to `release` is not in `main`"),
        "{message}"
    );
    assert!(message.contains("`git merge release` ends it"), "{message}");

    // It does: one last round for what waits, and none for the next piece of work.
    run_git_cmd(&repo.root, &["merge", "--no-edit", "release"]);
    let message = repo.refused(None, "main");
    assert!(!message.contains("git merge"), "{message}");
    repo.engine.run_queue().unwrap();
    repo.promote(None, "main").unwrap();
    assert!(repo
        .integrate("ws-2", "S3", "b.txt", "more\n")
        .is_integrated());
    repo.promote(None, "main").unwrap();
}

// ---------------------------------------------------------------------------
// Tests: a checkout that a promote left behind (`KNOWN-LIMITS.md` 2.18)
// ---------------------------------------------------------------------------

/// Promote what waits, with a checkout step that fails once.
fn promote_without_checkout(repo: &RealRepo) {
    let git = RacingGit::quiet(repo.git.clone());
    git.fail_checkout.store(true, Ordering::SeqCst);
    let engine = ShadowGateEngine::new(
        &repo.root,
        repo.store.clone(),
        Arc::new(git),
        RelayConfig::default(),
    );
    let err = engine.promote(&PromoteRequest::default()).unwrap_err();
    assert!(
        matches!(err, RlyError::CheckoutNotSynced(_)),
        "got: {err:?}"
    );
    assert!(err.to_string().contains("`rly sync`"), "{err}");
}

impl RealRepo {
    fn retry_checkout(&self) -> Result<CheckoutRetry> {
        sync_checkout_again(self.store.as_ref(), self.git.as_ref())
    }

    fn status_porcelain(&self) -> String {
        run_git_cmd(&self.root, &["status", "--porcelain"])
    }

    fn in_checkout(&self, file: &str) -> Option<String> {
        fs::read_to_string(self.root.join(file)).ok()
    }
}

#[test]
fn a_checkout_left_behind_is_brought_up_when_asked_again() {
    let repo = ready_to_promote();
    assert_eq!(
        repo.retry_checkout().unwrap(),
        CheckoutRetry::NothingPending
    );
    promote_without_checkout(&repo);
    assert_eq!(repo.in_checkout("check.txt").unwrap(), "GREEN 1\n");

    // An edit of the user's is left alone, and it can be asked again.
    fs::write(repo.root.join("check.txt"), "mine\n").unwrap();
    let err = repo.retry_checkout().unwrap_err();
    assert!(
        matches!(err, RlyError::CheckoutNotSynced(_)),
        "got: {err:?}"
    );
    assert_eq!(repo.in_checkout("check.txt").unwrap(), "mine\n");
    run_git_cmd(&repo.root, &["restore", "check.txt"]);

    assert_eq!(
        repo.retry_checkout().unwrap(),
        CheckoutRetry::Synced {
            branch: "main".to_string(),
            commit: repo.rev("main"),
        }
    );
    assert_eq!(repo.in_checkout("check.txt").unwrap(), "GREEN 2\n");
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(
        repo.retry_checkout().unwrap(),
        CheckoutRetry::NothingPending
    );
}

#[test]
fn the_next_promote_brings_up_a_checkout_left_behind_first() {
    let repo = ready_to_promote();
    promote_without_checkout(&repo);
    assert!(repo
        .integrate("ws-2", "S2", "b.txt", "from ws-2\n")
        .is_integrated());

    // Without it, the stale checkout counts as uncommitted changes.
    repo.promote(None, "main").unwrap();

    assert_eq!(repo.in_checkout("check.txt").unwrap(), "GREEN 2\n");
    assert_eq!(repo.in_checkout("b.txt").unwrap(), "from ws-2\n");
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(
        repo.retry_checkout().unwrap(),
        CheckoutRetry::NothingPending
    );
}

#[test]
fn a_checkout_kept_for_later_is_not_applied_where_it_does_not_fit() {
    let repo = ready_to_promote();
    promote_without_checkout(&repo);
    let branch = "main".to_string();

    run_git_cmd(&repo.root, &["stash"]);
    run_git_cmd(&repo.root, &["switch", "-c", "other"]);
    assert_eq!(
        repo.retry_checkout().unwrap(),
        CheckoutRetry::NotCheckedOut {
            branch: branch.clone()
        }
    );

    // The user brought the checkout in line by hand and took the change back out since.
    run_git_cmd(&repo.root, &["switch", "main"]);
    run_git_cmd(&repo.root, &["reset", "--hard", "-q"]);
    repo.commit_on_current_branch("check.txt", "GREEN 1\n");
    assert_eq!(
        repo.retry_checkout().unwrap(),
        CheckoutRetry::MovedOn { branch }
    );
    assert_eq!(repo.in_checkout("check.txt").unwrap(), "GREEN 1\n");
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(
        repo.retry_checkout().unwrap(),
        CheckoutRetry::NothingPending
    );
}

/// Where the branch changed nothing but what conflicts, "keep mine" leaves the workspace as it
/// was before the sync. That is a resolution, not a checkpoint from before it.
#[test]
fn a_conflict_resolved_by_keeping_the_agents_side_lands() {
    for more_on_main in [false, true] {
        let repo = RealRepo::with_lines();
        repo.checkpoint("ws-1", "S1", &[("lines.txt", "agent\n")], false);
        repo.commit_on_current_branch("lines.txt", "main\n");
        if more_on_main {
            repo.commit_on_current_branch("main.txt", "from main\n");
        }
        assert_eq!(repo.sync("ws-1").unwrap().conflict_files, ["lines.txt"]);

        let state = repo.gate("ws-1", "S2", &[("lines.txt", "agent\n")]);
        assert!(state.is_integrated(), "{more_on_main}: {state:?}");
        repo.promote(Some("ws-1"), "main").unwrap();

        assert_eq!(repo.show("main:lines.txt"), "agent", "{more_on_main}");
        assert_eq!(repo.has_path("main", "main.txt"), more_on_main);
    }
}
