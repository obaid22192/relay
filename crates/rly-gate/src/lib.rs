pub mod indexer;
pub mod lease;
mod promote;
mod runner;
mod workspace;

#[cfg(test)]
mod tests;

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rly_core::{
    new_ulid, now_ms, shadow_dir, AgentMessage, ConflictDetail, GateCandidateResult,
    GateRunOutcome, GateStatus, GitPlumbing, MergeTreeOutcome, PromoteCompiler, PromoteRequest,
    PromoteResult, RelayConfig, Result, ShadowGate, StateNode, StateStore, VerificationReport,
    VerificationRunRecord, VerificationState, SHADOW_MAIN_REF,
};

pub use indexer::TreeSitterIndexer;
pub use lease::SoftLeaseEngine;
pub use promote::PROMOTED_STATE_IDS_META_KEY;

/// Bus channel where Shadow Gate publishes integration, conflict, and failure diagnostics.
pub const GATE_EVENTS_CHANNEL: &str = "#gate-events";
/// Sender agent identifier for Shadow Gate bus messages.
pub const SHADOW_GATE_AGENT: &str = "shadow-gate";
/// Private Git index identifier for `.relay/shadow/`.
pub const SHADOW_INDEX_ID: &str = "shadow";

const MAX_DIAGNOSTIC_EXCERPT_CHARS: usize = 4096;

/// Sequential Speculative Shadow Merge Queue & Git Projection Compiler.
pub struct ShadowGateEngine {
    repo_root: PathBuf,
    store: Arc<dyn StateStore>,
    git: Arc<dyn GitPlumbing>,
    config: RelayConfig,
    /// Enforces `max_parallel_verifiers = 1` across queue runs, workspace materialization,
    /// and promotion.
    verifier_lock: Mutex<()>,
}

impl ShadowGateEngine {
    pub fn new(
        repo_root: impl Into<PathBuf>,
        store: Arc<dyn StateStore>,
        git: Arc<dyn GitPlumbing>,
        config: RelayConfig,
    ) -> Self {
        Self {
            repo_root: repo_root.into(),
            store,
            git,
            config,
            verifier_lock: Mutex::new(()),
        }
    }

    /// Returns `true` when at least one `VerificationState::Integrated` node has not yet
    /// been recorded in `promoted_state_ids`.
    fn has_unpromoted_integrated_nodes(&self) -> Result<bool> {
        let promoted_ids: HashSet<String> = promote::load_promoted_state_ids(self.store.as_ref())?
            .into_iter()
            .collect();
        let all_nodes = self.store.list_state_nodes(None)?;
        Ok(all_nodes
            .iter()
            .any(|node| node.verification.is_integrated() && !promoted_ids.contains(&node.id)))
    }

    /// Initialize (if missing) or fast-sync (when idle with no unpromoted integrated nodes)
    /// `refs/relay/shadow/main` to `git.head_tree_sha()`, materialize the shadow-main tree
    /// into `.relay/shadow/` while preserving ignored build caches, and apply configured
    /// `copy_ignored` / `link_dependencies`.
    fn ensure_shadow_workspace_inner(&self) -> Result<(PathBuf, String)> {
        let shadow_path = shadow_dir(&self.repo_root);
        fs::create_dir_all(&shadow_path)?;

        let has_unpromoted_integrated = self.has_unpromoted_integrated_nodes()?;
        let shadow_tree = match self.git.resolve_ref(SHADOW_MAIN_REF)? {
            Some(existing) if has_unpromoted_integrated => existing,
            Some(existing) => {
                let head_tree = self.git.head_tree_sha()?;
                if existing != head_tree {
                    self.git.update_ref(SHADOW_MAIN_REF, &head_tree)?;
                }
                head_tree
            }
            None => {
                let head_tree = self.git.head_tree_sha()?;
                self.git.update_ref(SHADOW_MAIN_REF, &head_tree)?;
                head_tree
            }
        };

        self.git
            .materialize_tree(SHADOW_INDEX_ID, &shadow_path, &shadow_tree)?;
        workspace::apply_workspace_extras(&self.repo_root, &shadow_path, &self.config)?;

        Ok((shadow_path, shadow_tree))
    }

    /// Compute the exact 3-way merge base for `candidate`:
    /// 1. Walk `candidate`'s ancestors in the same workspace for the most recent
    ///    `VerificationState::Integrated` node's `git_tree_sha`.
    /// 2. Fall back to `workspace.base_tree_sha`.
    /// 3. Fall back to `git.head_tree_sha()`.
    fn compute_merge_base(&self, candidate: &StateNode) -> Result<String> {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert(candidate.id.clone());
        for parent_id in &candidate.parents {
            if visited.insert(parent_id.clone()) {
                queue.push_back(parent_id.clone());
            }
        }

        let mut best_integrated: Option<StateNode> = None;

        while let Some(ancestor_id) = queue.pop_front() {
            let Some(node) = self.store.get_state_node(&ancestor_id)? else {
                continue;
            };
            if node.workspace_id != candidate.workspace_id {
                continue;
            }
            if node.verification.is_integrated() {
                let is_newer = match &best_integrated {
                    None => true,
                    Some(best) => (node.timestamp_ms, &node.id) > (best.timestamp_ms, &best.id),
                };
                if is_newer {
                    best_integrated = Some(node);
                }
                continue;
            }
            for parent_id in &node.parents {
                if visited.insert(parent_id.clone()) {
                    queue.push_back(parent_id.clone());
                }
            }
        }

        if let Some(integrated) = best_integrated {
            return Ok(integrated.git_tree_sha);
        }

        if let Some(ws) = self.store.get_workspace(&candidate.workspace_id)? {
            if !ws.base_tree_sha.trim().is_empty() {
                return Ok(ws.base_tree_sha);
            }
        }

        self.git.head_tree_sha()
    }

    fn post_gate_event(&self, state_node_id: &str, body: String) -> Result<()> {
        let msg = AgentMessage {
            id: new_ulid(),
            channel: GATE_EVENTS_CHANNEL.to_string(),
            from_agent: SHADOW_GATE_AGENT.to_string(),
            state_node_id: state_node_id.to_string(),
            pinned: false,
            body,
            timestamp_ms: now_ms(),
        };
        self.store.insert_message(&msg)
    }

    fn record_run(
        &self,
        candidate: &StateNode,
        base_tree_sha: &str,
        merged_tree_sha: Option<String>,
        state: &VerificationState,
        report: VerificationReport,
    ) -> Result<()> {
        let run = VerificationRunRecord {
            id: new_ulid(),
            state_node_id: candidate.id.clone(),
            workspace_id: candidate.workspace_id.clone(),
            base_tree_sha: base_tree_sha.to_string(),
            merged_tree_sha,
            status: state.status_label().to_string(),
            report,
            timestamp_ms: now_ms(),
        };
        self.store.record_verification_run(&run)
    }
    fn process_queue_candidate(
        &self,
        candidate: StateNode,
        shadow_path: &Path,
        shadow_main: &mut String,
    ) -> Result<GateCandidateResult> {
        if matches!(candidate.verification, VerificationState::Unverified) {
            self.store
                .update_state_verification(&candidate.id, &VerificationState::Queued)?;
        }

        let base_tree = self.compute_merge_base(&candidate)?;
        let merge_start = Instant::now();
        let merge_outcome =
            self.git
                .merge_trees_in_memory(&base_tree, shadow_main, &candidate.git_tree_sha)?;
        let merge_duration_ms = merge_start.elapsed().as_millis() as u64;

        match merge_outcome {
            MergeTreeOutcome::Conflict {
                conflicts,
                raw_output,
            } => {
                let summary = format_conflict_summary(&candidate, &conflicts);
                let report = VerificationReport {
                    command: "git merge-tree".to_string(),
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: raw_output.clone(),
                    duration_ms: merge_duration_ms,
                    blamed_workspace_id: Some(candidate.workspace_id.clone()),
                    blamed_state_id: Some(candidate.id.clone()),
                    conflicts: conflicts.clone(),
                    summary: summary.clone(),
                };
                let state = VerificationState::Conflict(report.clone());
                self.store.update_state_verification(&candidate.id, &state)?;
                self.record_run(&candidate, &base_tree, None, &state, report)?;
                self.post_gate_event(
                    &candidate.id,
                    format_conflict_event(&candidate, &summary, &conflicts, &raw_output),
                )?;

                Ok(GateCandidateResult {
                    state_node_id: candidate.id,
                    workspace_id: candidate.workspace_id,
                    agent_id: candidate.agent_id,
                    state,
                    shadow_tree_sha: None,
                })
            }

            MergeTreeOutcome::Clean {
                tree_sha: merged_tree_sha,
            } => {
                self.git
                    .materialize_tree(SHADOW_INDEX_ID, shadow_path, &merged_tree_sha)?;
                if let Err(err) =
                    workspace::apply_workspace_extras(&self.repo_root, shadow_path, &self.config)
                {
                    let _ =
                        self.git
                            .materialize_tree(SHADOW_INDEX_ID, shadow_path, shadow_main);
                    return Err(err);
                }

                let exec = match runner::run_verification_command(
                    shadow_path,
                    &self.config.verification.command,
                    self.config.verification.timeout_secs,
                    &self.config.workspace.shared_cache_env,
                ) {
                    Ok(res) => res,
                    Err(err) => {
                        let _ =
                            self.git
                                .materialize_tree(SHADOW_INDEX_ID, shadow_path, shadow_main);
                        return Err(err);
                    }
                };

                if exec.exit_code == 0 {
                    self.git.update_ref(SHADOW_MAIN_REF, &merged_tree_sha)?;
                    *shadow_main = merged_tree_sha.clone();

                    let summary = format!(
                        "VERIFIED_INTEGRATED: workspace `{}` (state {}, agent `{}`) passed in {}ms; shadow-main advanced to {}",
                        candidate.workspace_id,
                        candidate.id,
                        candidate.agent_id,
                        exec.duration_ms,
                        merged_tree_sha
                    );
                    let report = VerificationReport {
                        command: self.config.verification.command.clone(),
                        exit_code: exec.exit_code,
                        stdout: exec.stdout,
                        stderr: exec.stderr,
                        duration_ms: exec.duration_ms,
                        blamed_workspace_id: None,
                        blamed_state_id: None,
                        conflicts: Vec::new(),
                        summary: summary.clone(),
                    };
                    let state = VerificationState::Integrated(report.clone());
                    self.store.update_state_verification(&candidate.id, &state)?;
                    self.record_run(
                        &candidate,
                        &base_tree,
                        Some(merged_tree_sha.clone()),
                        &state,
                        report,
                    )?;
                    self.post_gate_event(&candidate.id, summary)?;

                    Ok(GateCandidateResult {
                        state_node_id: candidate.id,
                        workspace_id: candidate.workspace_id,
                        agent_id: candidate.agent_id,
                        state,
                        shadow_tree_sha: Some(merged_tree_sha),
                    })
                } else {
                    let summary = format!(
                        "FAILED: workspace `{}` (state {}, agent `{}`) broke verification (exit {}) in {}ms",
                        candidate.workspace_id,
                        candidate.id,
                        candidate.agent_id,
                        exec.exit_code,
                        exec.duration_ms
                    );
                    let report = VerificationReport {
                        command: self.config.verification.command.clone(),
                        exit_code: exec.exit_code,
                        stdout: exec.stdout.clone(),
                        stderr: exec.stderr.clone(),
                        duration_ms: exec.duration_ms,
                        blamed_workspace_id: Some(candidate.workspace_id.clone()),
                        blamed_state_id: Some(candidate.id.clone()),
                        conflicts: Vec::new(),
                        summary: summary.clone(),
                    };
                    let state = VerificationState::Failed(report.clone());
                    self.store.update_state_verification(&candidate.id, &state)?;
                    self.record_run(
                        &candidate,
                        &base_tree,
                        Some(merged_tree_sha),
                        &state,
                        report,
                    )?;
                    self.post_gate_event(
                        &candidate.id,
                        format_failure_event(
                            &candidate,
                            &summary,
                            &self.config.verification.command,
                            exec.exit_code,
                            &exec.stdout,
                            &exec.stderr,
                        ),
                    )?;

                    // Restore `.relay/shadow/` back to the last green `shadow_main` tree,
                    // leaving `refs/relay/shadow/main` untouched.
                    self.git
                        .materialize_tree(SHADOW_INDEX_ID, shadow_path, shadow_main)?;

                    Ok(GateCandidateResult {
                        state_node_id: candidate.id,
                        workspace_id: candidate.workspace_id,
                        agent_id: candidate.agent_id,
                        state,
                        shadow_tree_sha: None,
                    })
                }
            }
        }
    }
}

impl ShadowGate for ShadowGateEngine {
    fn ensure_shadow_workspace(&self) -> Result<PathBuf> {
        let _guard = self.verifier_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (shadow_path, _shadow_tree) = self.ensure_shadow_workspace_inner()?;
        Ok(shadow_path)
    }

    fn status(&self) -> Result<GateStatus> {
        let shadow_main_tree_sha = self.git.resolve_ref(SHADOW_MAIN_REF)?;
        let shadow_workspace_path = shadow_dir(&self.repo_root);

        let mut queued_nodes = self.store.list_ready_queue()?;
        sort_chronologically(&mut queued_nodes);

        let mut all_nodes = self.store.list_state_nodes(None)?;
        sort_chronologically(&mut all_nodes);

        let mut integrated_nodes = Vec::new();
        let mut failed_nodes = Vec::new();
        let mut conflict_nodes = Vec::new();

        for node in all_nodes {
            match node.verification {
                VerificationState::Integrated(_) => integrated_nodes.push(node),
                VerificationState::Failed(_) => failed_nodes.push(node),
                VerificationState::Conflict(_) => conflict_nodes.push(node),
                VerificationState::Unverified | VerificationState::Queued => {}
            }
        }

        Ok(GateStatus {
            shadow_main_tree_sha,
            shadow_workspace_path,
            queued_nodes,
            integrated_nodes,
            failed_nodes,
            conflict_nodes,
        })
    }

    fn run_queue(&self) -> Result<GateRunOutcome> {
        let _guard = self.verifier_lock.lock().unwrap_or_else(|e| e.into_inner());

        let (shadow_path, mut shadow_main) = self.ensure_shadow_workspace_inner()?;

        let mut queue: Vec<StateNode> = self
            .store
            .list_ready_queue()?
            .into_iter()
            .filter(|n| n.ready_for_gate && n.verification.is_pending_gate())
            .collect();
        sort_chronologically(&mut queue);

        let mut processed = Vec::with_capacity(queue.len());

        for candidate in queue {
            match self.process_queue_candidate(candidate, &shadow_path, &mut shadow_main) {
                Ok(result) => processed.push(result),
                Err(err) => {
                    if processed.is_empty() {
                        return Err(err);
                    }
                    break;
                }
            }
        }

        Ok(GateRunOutcome {
            processed,
            shadow_main_tree_sha: shadow_main,
        })
    }
}

impl PromoteCompiler for ShadowGateEngine {
    fn promote(&self, req: &PromoteRequest) -> Result<PromoteResult> {
        let _guard = self.verifier_lock.lock().unwrap_or_else(|e| e.into_inner());
        promote::execute_promote(self.store.as_ref(), self.git.as_ref(), &self.config, req)
    }
}

fn sort_chronologically(nodes: &mut [StateNode]) {
    nodes.sort_by(|a, b| {
        a.timestamp_ms
            .cmp(&b.timestamp_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn format_conflict_summary(candidate: &StateNode, conflicts: &[ConflictDetail]) -> String {
    let files: Vec<&str> = conflicts.iter().map(|c| c.file_path.as_str()).collect();
    if files.is_empty() {
        format!(
            "CONFLICT: workspace `{}` (state {}, agent `{}`) conflicted with shadow-main",
            candidate.workspace_id, candidate.id, candidate.agent_id
        )
    } else {
        format!(
            "CONFLICT: workspace `{}` (state {}, agent `{}`) conflicted in {} file(s): {}",
            candidate.workspace_id,
            candidate.id,
            candidate.agent_id,
            files.len(),
            files.join(", ")
        )
    }
}

fn format_conflict_event(
    candidate: &StateNode,
    summary: &str,
    conflicts: &[ConflictDetail],
    raw_output: &str,
) -> String {
    let mut lines = vec![
        summary.to_string(),
        format!(
            "Blame: workspace=`{}` state=`{}` agent=`{}`",
            candidate.workspace_id, candidate.id, candidate.agent_id
        ),
    ];
    for detail in conflicts {
        lines.push(format!("- {}: {}", detail.file_path, detail.message));
    }
    let trimmed_raw = raw_output.trim();
    if !trimmed_raw.is_empty() {
        lines.push(format!(
            "Details:\n{}",
            truncate_excerpt(trimmed_raw, MAX_DIAGNOSTIC_EXCERPT_CHARS)
        ));
    }
    lines.join("\n")
}

fn format_failure_event(
    candidate: &StateNode,
    summary: &str,
    command: &str,
    exit_code: i32,
    stdout: &str,
    stderr: &str,
) -> String {
    let mut lines = vec![
        summary.to_string(),
        format!(
            "Blame: workspace=`{}` state=`{}` agent=`{}`",
            candidate.workspace_id, candidate.id, candidate.agent_id
        ),
        format!("Command: `{command}` (exit {exit_code})"),
    ];
    let err_trimmed = stderr.trim();
    if !err_trimmed.is_empty() {
        lines.push(format!(
            "Stderr:\n{}",
            truncate_excerpt(err_trimmed, MAX_DIAGNOSTIC_EXCERPT_CHARS)
        ));
    }
    let out_trimmed = stdout.trim();
    if !out_trimmed.is_empty() {
        lines.push(format!(
            "Stdout:\n{}",
            truncate_excerpt(out_trimmed, MAX_DIAGNOSTIC_EXCERPT_CHARS)
        ));
    }
    lines.join("\n")
}

fn truncate_excerpt(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let excerpt: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{excerpt}\n... [truncated]")
    } else {
        excerpt
    }
}
