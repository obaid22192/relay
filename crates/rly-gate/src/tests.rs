use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rly_core::{
    AgentMessage, AgentRole, ComputeEvent, ComputeProfile, ConflictDetail, EffortLevel,
    GitPlumbing, HandoffBrief, MergeTreeOutcome, PromoteCompiler, PromoteRequest, RelayConfig,
    Result, RlyError, SemanticLease, ShadowGate, StateNode, StateStore, VerificationReport,
    VerificationRunRecord, VerificationState, WorkspaceDriverKind, WorkspaceRecord,
    WorkspaceStatus, CHANNEL_TEAM_DECISIONS, SHADOW_MAIN_REF,
};
use tempfile::TempDir;

use crate::{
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
struct MockStateStore {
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
            _ => Err(RlyError::AmbiguousStateNode(id_or_prefix.to_string())),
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
    fs::write(repo_root.join("node_modules/pkg/index.js"), "module.exports = 42;").unwrap();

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
    fs::write(shadow_path.join("target/debug/warm.cache"), "cached-artifacts").unwrap();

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

    let mut config = RelayConfig::default();
    config.workspace.copy_ignored = vec!["../outside.env".to_string()];

    let engine = ShadowGateEngine::new(&repo_root, store, git, config);
    let err = engine.ensure_shadow_workspace().unwrap_err();
    assert!(matches!(err, RlyError::Config(_)), "unexpected error: {err:?}");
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
        store.list_messages(Some(GATE_EVENTS_CHANNEL)).unwrap().len(),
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
    git.update_ref(SHADOW_MAIN_REF, "tree_shadow_final").unwrap();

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

    let mut config = RelayConfig::default();
    config.verification.command = "cargo test".to_string();

    let engine = ShadowGateEngine::new(&repo_root, store.clone(), git.clone(), config);

    let res = engine
        .promote(&PromoteRequest {
            target_branch: None,
            team_blueprint: Some("feature-squad".to_string()),
            commit_message: None,
            workspace_id: None,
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

    let engine = ShadowGateEngine::new(
        &repo_root,
        store,
        git.clone(),
        RelayConfig::default(),
    );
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

    let engine = ShadowGateEngine::new(&repo_root, store, git.clone(), RelayConfig::default());
    let res = engine
        .promote(&PromoteRequest {
            target_branch: Some("refs/heads/custom-branch".to_string()),
            team_blueprint: None,
            commit_message: None,
            workspace_id: None,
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
        store.get_state_node("S_first_err").unwrap().unwrap().verification,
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

    let partial = engine
        .run_queue()
        .expect("mid-queue error after processing >=1 candidate must return Ok partial outcome");
    assert_eq!(partial.processed.len(), 1);
    assert_eq!(partial.processed[0].state_node_id, "S_first_err");
    assert!(matches!(
        partial.processed[0].state,
        VerificationState::Conflict(_)
    ));

    // Unprocessed candidates stay pending in the queue for the next run.
    // (The mock store returns the queue in arbitrary HashMap order, so sort before comparing.)
    let mut remaining_ids: Vec<String> = store
        .list_ready_queue()
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .collect();
    remaining_ids.sort();
    assert_eq!(remaining_ids, vec!["S_mid_err", "S_tail"]);

    // Next run once the transient error clears processes both remaining candidates cleanly.
    git.set_merge_error("tree_err_mid", None);
    let follow_up = engine.run_queue().unwrap();
    let follow_up_ids: Vec<&str> = follow_up
        .processed
        .iter()
        .map(|r| r.state_node_id.as_str())
        .collect();
    assert_eq!(follow_up_ids, vec!["S_mid_err", "S_tail"]);
    assert!(store.list_ready_queue().unwrap().is_empty());
}
