mod ancestry;
mod checkout;
#[cfg(target_os = "linux")]
mod escaped;
pub mod indexer;
pub mod lease;
mod promote;
mod reverify;
mod runner;
mod sandbox;
#[cfg(all(test, windows))]
mod sandbox_tests;
mod shadow_lock;
mod sync;
mod workspace;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use rly_core::{
    new_ulid, now_ms, shadow_dir, AgentMessage, ConflictDetail, GateCandidateResult,
    GateRunFailure, GateRunOutcome, GateSandbox, GateStatus, GitPlumbing, MergeTreeOutcome,
    PromoteCompiler, PromoteRequest, PromoteResult, RelayConfig, Result, RlyError, ShadowGate,
    StateNode, StateStore, VerificationReport, VerificationRunRecord, VerificationState,
    SHADOW_MAIN_REF,
};

pub use checkout::{sync_checkout_again, CheckoutRetry};
pub use indexer::{TreeSitterIndexer, MAX_INDEXED_FILE_BYTES};
pub use lease::SoftLeaseEngine;
pub use promote::{default_promote_branch, PROMOTED_STATE_IDS_META_KEY};
pub use reverify::forget_reverify_requests;
pub use sandbox::hide_daemon_lock;
use sandbox::SandboxPlan;
pub use sync::{pending_base_tree, sync_workspace};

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
    /// How long to wait for another process that is in the same section (see `shadow_lock`).
    lock_wait: shadow_lock::LockWait,
    /// Cooperative cancellation flag checked before each candidate and throughout
    /// verification command execution.
    cancelled: Arc<AtomicBool>,
}

/// The right to use `.relay/shadow/` and move `refs/relay/shadow/main`: against other threads
/// of this engine and against other processes.
struct ShadowGuard<'a> {
    // Dropped in this order: the other processes are let in before the other threads.
    _process: shadow_lock::ShadowLock,
    _thread: MutexGuard<'a, ()>,
}

enum CandidateOutcome {
    Processed(Box<GateCandidateResult>),
    Cancelled,
}

/// How many queued states a run tries when each one ends in an error and none in a verdict.
const MAX_ERRORS_BEFORE_A_VERDICT: usize = 3;

impl ShadowGateEngine {
    pub fn new(
        repo_root: impl Into<PathBuf>,
        store: Arc<dyn StateStore>,
        git: Arc<dyn GitPlumbing>,
        config: RelayConfig,
    ) -> Self {
        let lock_wait =
            shadow_lock::LockWait::for_verification_timeout(config.verification.timeout_secs);
        Self {
            repo_root: repo_root.into(),
            store,
            git,
            config,
            verifier_lock: Mutex::new(()),
            lock_wait,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Request cancellation of any in-flight or upcoming queue run on this engine.
    ///
    /// Safe to call from any thread (including shutdown handlers) without acquiring
    /// `verifier_lock`. An active verification command has its whole process tree terminated
    /// promptly, `.relay/shadow/` is restored to the last green `shadow-main` tree, and the
    /// unfinished candidate remains `Queued`.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Clear a previous [`Self::cancel`] request so future queue runs on this engine proceed.
    pub fn reset_cancel(&self) {
        self.cancelled.store(false, Ordering::SeqCst);
    }

    /// Returns `true` if [`Self::cancel`] is currently active on this engine.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Returns a shared handle to this engine's cancellation flag.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    /// Run the Shadow Merge Queue with an external cancellation flag in addition to this
    /// engine's own [`Self::cancel`] flag.
    ///
    /// Stops promptly when either `cancel` or [`Self::cancel`] becomes `true`, terminating the
    /// verification process tree, restoring `.relay/shadow/` to the last green `shadow-main`
    /// tree, and leaving the unfinished candidate `Queued` for a future run.
    pub fn run_queue_with_cancel(&self, cancel: &AtomicBool) -> Result<GateRunOutcome> {
        self.run_queue_inner(|| {
            self.cancelled.load(Ordering::Acquire) || cancel.load(Ordering::Acquire)
        })
    }

    /// Wait for the other users of the shadow workspace. `None` when `is_cancelled` turned
    /// true while another process had it.
    fn lock_shadow(&self, is_cancelled: impl Fn() -> bool) -> Result<Option<ShadowGuard<'_>>> {
        let thread = self.verifier_lock.lock().unwrap_or_else(|e| e.into_inner());
        let process = shadow_lock::acquire(&self.repo_root, self.lock_wait, is_cancelled)?;
        Ok(process.map(|process| ShadowGuard {
            _process: process,
            _thread: thread,
        }))
    }

    /// [`Self::lock_shadow`] for what cannot be cancelled.
    fn lock_shadow_to_the_end(&self) -> Result<ShadowGuard<'_>> {
        self.lock_shadow(|| false)?.ok_or_else(|| {
            RlyError::Runtime("the wait for the shadow workspace was cancelled".to_string())
        })
    }

    fn run_queue_inner<F>(&self, is_cancelled: F) -> Result<GateRunOutcome>
    where
        F: Fn() -> bool,
    {
        if is_cancelled() {
            let shadow_main = self.git.resolve_ref(SHADOW_MAIN_REF)?.unwrap_or_default();
            return Ok(GateRunOutcome {
                processed: Vec::new(),
                shadow_main_tree_sha: shadow_main,
                not_run: Vec::new(),
            });
        }

        let guard = self.lock_shadow(&is_cancelled)?;

        if guard.is_none() || is_cancelled() {
            let shadow_main = self.git.resolve_ref(SHADOW_MAIN_REF)?.unwrap_or_default();
            return Ok(GateRunOutcome {
                processed: Vec::new(),
                shadow_main_tree_sha: shadow_main,
                not_run: Vec::new(),
            });
        }

        let (shadow_path, mut shadow_main) = self.ensure_shadow_workspace_inner()?;

        let mut queue: Vec<StateNode> = self
            .store
            .list_ready_queue()?
            .into_iter()
            .filter(|n| n.ready_for_gate && n.verification.is_pending_gate())
            .collect();
        sort_chronologically(&mut queue);

        let mut processed = Vec::with_capacity(queue.len());
        // The states the gate itself failed on, each with its error. A later state may run all
        // the same, and then the error is that state's own, not what stops every run: a state
        // whose error does not go away must not hold up every newer one.
        let mut not_run: Vec<(GateRunFailure, RlyError)> = Vec::new();
        // A workspace's states build on each other, so they keep their order: by the state
        // that could not be run, the workspaces whose later states wait for it.
        let mut waits_for: HashMap<String, String> = HashMap::new();

        for candidate in queue {
            if is_cancelled() {
                break;
            }
            // Nothing runs: no use in going through a long queue to learn it again and again. Only
            // states that were tried say so (each has one entry here), not those that wait.
            if processed.is_empty() && waits_for.len() >= MAX_ERRORS_BEFORE_A_VERDICT {
                break;
            }
            let failure = |error: &RlyError| GateRunFailure {
                state_node_id: Some(candidate.id.clone()),
                workspace_id: Some(candidate.workspace_id.clone()),
                error: error.to_string(),
            };
            if let Some(earlier) = waits_for.get(&candidate.workspace_id) {
                let err = RlyError::Runtime(format!(
                    "waits for state {earlier} of the same workspace, which the Shadow Gate \
                     could not run"
                ));
                not_run.push((failure(&err), err));
                continue;
            }
            match self.process_queue_candidate(
                candidate.clone(),
                &shadow_path,
                &mut shadow_main,
                &is_cancelled,
            ) {
                Ok(CandidateOutcome::Processed(result)) => processed.push(*result),
                Ok(CandidateOutcome::Cancelled) => break,
                Err(err) => {
                    not_run.push((failure(&err), err));
                    waits_for.insert(candidate.workspace_id, candidate.id);
                }
            }
        }

        // After the queue, so that fixes in it are part of what gets re-verified. Also when the
        // gate could not run a state of it: that one may stay queued for good, and is no part of
        // what the promote commits.
        let requests = match is_cancelled() {
            true => Ok(Default::default()),
            false => reverify::pending(self.store.as_ref()),
        };
        let mut passed = Vec::new();
        let mut reverify_failed = |err: RlyError| {
            let failure = GateRunFailure {
                state_node_id: None,
                workspace_id: None,
                error: err.to_string(),
            };
            not_run.push((failure, err));
        };
        match requests {
            // Each one once: what it asks for is planned from what the ones before it left.
            Ok(requests) => {
                for request in &requests {
                    if is_cancelled() {
                        break;
                    }
                    match self.reverify_for_promote(
                        request,
                        &shadow_path,
                        &mut shadow_main,
                        &is_cancelled,
                    ) {
                        Ok(Some(result)) if result.state.is_integrated() => passed.push(result),
                        Ok(result) => processed.extend(result),
                        Err(err) => reverify_failed(err),
                    }
                }
            }
            Err(err) => reverify_failed(err),
        }
        // A pass goes first: listed last, it would read as healing a rejection above.
        processed.splice(0..0, passed);

        // No verdict at all: the run ends in the error, as a run that cannot start does.
        if processed.is_empty() {
            if let Some((_, err)) = not_run.into_iter().next() {
                return Err(err);
            }
            not_run = Vec::new();
        }

        Ok(GateRunOutcome {
            processed,
            shadow_main_tree_sha: shadow_main,
            not_run: not_run.into_iter().map(|(failure, _)| failure).collect(),
        })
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

    /// Tree an idle `refs/relay/shadow/main` should hold: `HEAD`, plus the work Relay promoted
    /// to branches that `HEAD` does not contain yet (e.g. `release` while `main` is checked
    /// out), so follow-up checkpoints still find the content they build on.
    ///
    /// A promoted commit no longer on its branch (deleted or rewritten) is dropped, and one
    /// that conflicts with `HEAD` is left out: `HEAD` wins.
    fn desired_idle_shadow_tree(&self) -> Result<String> {
        let mut base_tree = self.git.head_tree_sha()?;
        let branches = promote::load_promoted_branches(self.store.as_ref())?;
        if branches.is_empty() {
            self.note_shadow_base(Vec::new())?;
            return Ok(base_tree);
        }
        // What is left out, and why: said in the gate status and once on the bus, because the
        // next checkpoint that builds on that work is judged without it.
        let mut notes = Vec::new();
        let short = |commit: &str| commit.chars().take(10).collect::<String>();

        let root = self.git.repo_root();
        let head_commit = self.git.head_commit_sha()?;
        let mut base_commit = head_commit.clone();
        let asked = promote::load_shadow_base_applied(self.store.as_ref());
        let mut applied = BTreeMap::new();
        // The commits of the last sync, by the two commits each one merges. A commit carries
        // the time it was made, so without these every sync would leave a new one behind.
        let known = promote::load_shadow_base_commits(self.store.as_ref());
        let mut used = BTreeMap::new();
        for (branch, promoted) in branches {
            // In the checked-out branch already.
            if ancestry::is_ancestor(root, &promoted, &base_commit)? {
                continue;
            }
            let Some(tip) = self.git.resolve_ref(&format!("refs/heads/{branch}"))? else {
                notes.push(format!(
                    "Branch `{branch}` is gone, and the checked-out branch does not have the \
                     work Relay promoted to it (commit {}). New checkpoints are verified \
                     without that work.",
                    short(&promoted)
                ));
                continue;
            };
            if !ancestry::is_ancestor(root, &promoted, &tip)? {
                notes.push(format!(
                    "Branch `{branch}` no longer has the commit Relay promoted to it ({}): it \
                     was rebased, amended or reset. New checkpoints are verified without that \
                     work; promote it again or merge it if it should count.",
                    short(&promoted)
                ));
                continue;
            }
            let merged = ancestry::merge_commits(root, &base_commit, &promoted)?;
            // Cherry-picked or squash-merged there: the checked-out branch has had this work,
            // and what it did with it since stands. Merging it again would bring back what a
            // revert took out (`KNOWN-LIMITS.md` 2.8).
            let pair = format!("{head_commit} {promoted}");
            let there = match asked.get(&pair) {
                Some(answer) => *answer,
                None => {
                    self.is_in_history_as_other_commits(&head_commit, &promoted, &known, &mut used)?
                }
            };
            applied.insert(pair, there);
            if there {
                if merged.as_deref() != Some(base_tree.as_str()) {
                    notes.push(format!(
                        "The checked-out branch got the work Relay promoted to `{branch}` \
                         (commit {}) as commits of its own (cherry-picked or squash-merged) and \
                         does not have all of it now: it was reverted or changed there. New \
                         checkpoints are verified without what is missing.",
                        short(&promoted)
                    ));
                }
                continue;
            }
            if merged.is_none() {
                let files = ancestry::merge_conflict_files(root, &base_commit, &promoted)?;
                let files = match files.is_empty() {
                    true => String::new(),
                    false => format!(" in {}", files.join(", ")),
                };
                notes.push(format!(
                    "The work Relay promoted to `{branch}` (commit {}) conflicts with the \
                     checked-out branch{files}. The checked-out branch wins: new checkpoints \
                     are verified without that work, and an edit of the same lines conflicts \
                     again until the two branches are merged.",
                    short(&promoted)
                ));
            }
            if let Some(tree) = merged {
                let merges = format!("{base_commit} {promoted}");
                let kept = match known.get(&merges) {
                    // `git gc` may have taken it: nothing refers to it.
                    Some(commit)
                        if ancestry::commit_tree_sha(root, commit)?.as_deref()
                            == Some(tree.as_str()) =>
                    {
                        Some(commit.clone())
                    }
                    _ => None,
                };
                // Unreferenced commit, so the next branch merges over a real merge base.
                base_commit = match kept {
                    Some(commit) => commit,
                    None => self.git.commit_tree(
                        &tree,
                        &[base_commit, promoted],
                        "relay: shadow base",
                    )?,
                };
                used.insert(merges, base_commit.clone());
                base_tree = tree;
            }
        }
        if used != known {
            promote::save_shadow_base_commits(self.store.as_ref(), &used)?;
        }
        if applied != asked {
            promote::save_shadow_base_applied(self.store.as_ref(), &applied)?;
        }
        self.note_shadow_base(notes)?;
        Ok(base_tree)
    }

    /// Whether the history of `head` has the change that `promoted` makes since their merge
    /// base, in commits that are not those of `promoted`: each one cherry-picked, or all of
    /// them as one commit (a squash merge). Compared by patch id, so a revert after it, or
    /// other work around it, does not hide it.
    ///
    /// `known` and `used` are the commits of the last sync and of this one, as in
    /// [`Self::desired_idle_shadow_tree`].
    fn is_in_history_as_other_commits(
        &self,
        head: &str,
        promoted: &str,
        known: &BTreeMap<String, String>,
        used: &mut BTreeMap<String, String>,
    ) -> Result<bool> {
        let root = self.git.repo_root();
        let Some((commits, same)) = ancestry::same_changes(root, head, promoted)? else {
            return Ok(false);
        };
        if commits > 0 && same == commits {
            return Ok(true);
        }
        // One commit is its own squash.
        if commits < 2 {
            return Ok(false);
        }
        let (Some(base), Some(tree)) = (
            ancestry::merge_base(root, head, promoted)?,
            ancestry::commit_tree_sha(root, promoted)?,
        ) else {
            return Ok(false);
        };
        // One commit that makes the whole change, as a squash merge does. Nothing refers to it.
        let squash = format!("squash {base} {promoted}");
        let squashed = match known.get(&squash) {
            Some(commit)
                if ancestry::commit_tree_sha(root, commit)?.as_deref() == Some(tree.as_str()) =>
            {
                commit.clone()
            }
            _ => self
                .git
                .commit_tree(&tree, &[base], "relay: a promoted branch as one commit")?,
        };
        used.insert(squash, squashed.clone());
        let same = ancestry::same_changes(root, head, &squashed)?;
        Ok(same == Some((1, 1)))
    }

    /// Keep `notes` for the gate status, and say on `#gate-events` what is new in them.
    fn note_shadow_base(&self, notes: Vec<String>) -> Result<()> {
        let known = rly_core::shadow_base_notes(self.store.as_ref());
        if notes == known {
            return Ok(());
        }
        let json = serde_json::to_string(&notes)?;
        self.store
            .set_meta(rly_core::SHADOW_BASE_NOTES_META_KEY, &json)?;
        for note in notes.into_iter().filter(|note| !known.contains(note)) {
            self.post_gate_event("", format!("[shadow-gate] {note}"))?;
        }
        Ok(())
    }

    /// Initialize (if missing) or fast-sync (when idle with no unpromoted integrated nodes)
    /// `refs/relay/shadow/main` to [`Self::desired_idle_shadow_tree`], materialize the
    /// shadow-main tree into `.relay/shadow/` while preserving ignored build caches, and apply
    /// configured `copy_ignored` / `link_dependencies`.
    fn ensure_shadow_workspace_inner(&self) -> Result<(PathBuf, String)> {
        let shadow_path = shadow_dir(&self.repo_root);
        fs::create_dir_all(&shadow_path)?;

        let has_unpromoted_integrated = self.has_unpromoted_integrated_nodes()?;
        let shadow_tree = match self.git.resolve_ref(SHADOW_MAIN_REF)? {
            Some(existing) if has_unpromoted_integrated => existing,
            existing_opt => {
                let desired = self.desired_idle_shadow_tree()?;
                if existing_opt.as_deref() != Some(desired.as_str()) {
                    self.git.update_ref(SHADOW_MAIN_REF, &desired)?;
                }
                self.store
                    .set_meta(promote::SHADOW_BASE_META_KEY, &desired)?;
                desired
            }
        };

        self.materialize_shadow(&shadow_path, &shadow_tree)?;
        workspace::apply_workspace_extras(&self.repo_root, &shadow_path, &self.config)?;

        Ok((shadow_path, shadow_tree))
    }

    /// Every Git write into `.relay/shadow/` goes through here: it runs as the user, in a
    /// folder that a confined command has written into.
    pub(crate) fn materialize_shadow(&self, shadow_path: &Path, tree_sha: &str) -> Result<()> {
        let Err(first) = self.checkout_shadow(shadow_path, tree_sha) else {
            return Ok(());
        };
        // Something the last command left may be in the way, and it would be in the way of every
        // later run. Start from nothing, once; that costs a cold build.
        if let Err(err) = sandbox::remove_shadow(shadow_path) {
            eprintln!(
                "rly: cannot remove the shadow workspace `{}`: {err}",
                shadow_path.display()
            );
            return Err(first);
        }
        eprintln!("rly: made the shadow workspace again after: {first}");
        self.checkout_shadow(shadow_path, tree_sha)
    }

    fn checkout_shadow(&self, shadow_path: &Path, tree_sha: &str) -> Result<()> {
        if sandbox::mode_of(&self.config) == GateSandbox::Auto {
            sandbox::defuse(shadow_path)?;
        }
        self.git
            .materialize_tree(SHADOW_INDEX_ID, shadow_path, tree_sha)
    }

    /// Compute the exact 3-way merge base for `candidate`:
    /// 1. Walk `candidate`'s ancestors in the same workspace for the most recent
    ///    `VerificationState::Integrated` node's `git_tree_sha`.
    /// 2. Fall back to `workspace.base_tree_sha`, as it was before any sync.
    /// 3. Fall back to `git.head_tree_sha()`.
    ///
    /// With a `rly ws sync` in between, the base has what the sync brought in when shadow-main
    /// has it too. When shadow-main does not, the base stays without it, so that the branch's
    /// commits are part of the change that is merged; the sync is returned, for shadow-main's
    /// base to take them in when the candidate passes.
    fn compute_merge_base(&self, candidate: &StateNode) -> Result<(String, Option<sync::Synced>)> {
        let store = self.store.as_ref();
        let git = self.git.as_ref();
        let (integrated, synced) = sync::lineage(store, git, candidate, |node| {
            node.verification.is_integrated()
        })?;
        let integrated = integrated.map(|node| node.git_tree_sha);

        if let Some(synced) = synced {
            let shadow_base = store.get_meta(promote::SHADOW_BASE_META_KEY)?;
            let has_it = match &shadow_base {
                Some(shadow_base) => synced.is_in(git, shadow_base)?,
                None => false,
            };
            return Ok(match (has_it, integrated) {
                (true, Some(tree)) => (synced.brought_up(git, &tree)?, None),
                (true, None) => (synced.onto, None),
                (false, Some(tree)) => (tree, Some(synced)),
                (false, None) => (synced.before.clone(), Some(synced)),
            });
        }

        let base = match integrated {
            Some(tree) => tree,
            None => sync::first_base(store, git, &candidate.workspace_id)?,
        };
        Ok((base, None))
    }

    /// A candidate that carries synced commits passed: shadow-main has them now, and so has the
    /// tree it was built on, which a promote compares with the target.
    fn take_into_shadow_base(&self, synced: &sync::Synced) -> Result<()> {
        let Some(base) = self.store.get_meta(promote::SHADOW_BASE_META_KEY)? else {
            return Ok(());
        };
        if let MergeTreeOutcome::Clean { tree_sha } =
            self.git
                .merge_trees_in_memory(&synced.before, &base, &synced.onto)?
        {
            self.store
                .set_meta(promote::SHADOW_BASE_META_KEY, &tree_sha)?;
        }
        Ok(())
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

    /// Materialize `tree_sha` into `.relay/shadow/` and run the verification command there.
    /// `None` when cancelled. Cancellation and errors put `shadow_main` back.
    fn verify_in_shadow<F>(
        &self,
        shadow_path: &Path,
        shadow_main: &str,
        tree_sha: &str,
        is_cancelled: &F,
    ) -> Result<Option<runner::CommandExecution>>
    where
        F: Fn() -> bool,
    {
        let restore = || self.materialize_shadow(shadow_path, shadow_main);
        self.materialize_shadow(shadow_path, tree_sha)?;
        if let Err(err) =
            workspace::apply_workspace_extras(&self.repo_root, shadow_path, &self.config)
        {
            let _ = restore();
            return Err(err);
        }

        if is_cancelled() {
            let _ = restore();
            return Ok(None);
        }

        let exec = match runner::run_in_sandbox(
            shadow_path,
            &self.config.verification.command,
            self.config.verification.timeout_secs,
            &self.config.workspace.shared_cache_env,
            &SandboxPlan::for_gate(&self.repo_root, sandbox::mode_of(&self.config)),
            is_cancelled,
        ) {
            Ok(res) => res,
            Err(err) => {
                let _ = restore();
                return Err(err);
            }
        };

        if exec.cancelled {
            let _ = restore();
            return Ok(None);
        }
        Ok(Some(exec))
    }

    fn process_queue_candidate<F>(
        &self,
        candidate: StateNode,
        shadow_path: &Path,
        shadow_main: &mut String,
        is_cancelled: &F,
    ) -> Result<CandidateOutcome>
    where
        F: Fn() -> bool,
    {
        if matches!(candidate.verification, VerificationState::Unverified) {
            self.store
                .update_state_verification(&candidate.id, &VerificationState::Queued)?;
        }

        if is_cancelled() {
            return Ok(CandidateOutcome::Cancelled);
        }

        let (base_tree, synced) = self.compute_merge_base(&candidate)?;
        let merge_start = Instant::now();
        let merge_outcome =
            self.git
                .merge_trees_in_memory(&base_tree, shadow_main, &candidate.git_tree_sha)?;
        let merge_duration_ms = merge_start.elapsed().as_millis() as u64;

        if is_cancelled() {
            return Ok(CandidateOutcome::Cancelled);
        }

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
                self.store
                    .update_state_verification(&candidate.id, &state)?;
                self.record_run(&candidate, &base_tree, None, &state, report)?;
                self.post_gate_event(
                    &candidate.id,
                    format_conflict_event(&candidate, &summary, &conflicts, &raw_output),
                )?;

                Ok(CandidateOutcome::Processed(Box::new(GateCandidateResult {
                    state_node_id: candidate.id,
                    workspace_id: candidate.workspace_id,
                    agent_id: candidate.agent_id,
                    state,
                    shadow_tree_sha: None,
                    reverify_target: None,
                })))
            }

            MergeTreeOutcome::Clean {
                tree_sha: merged_tree_sha,
            } => {
                let Some(exec) = self.verify_in_shadow(
                    shadow_path,
                    shadow_main,
                    &merged_tree_sha,
                    is_cancelled,
                )?
                else {
                    return Ok(CandidateOutcome::Cancelled);
                };

                if exec.exit_code == 0 {
                    self.git.update_ref(SHADOW_MAIN_REF, &merged_tree_sha)?;
                    *shadow_main = merged_tree_sha.clone();
                    if let Some(synced) = &synced {
                        self.take_into_shadow_base(synced)?;
                    }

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
                    self.store
                        .update_state_verification(&candidate.id, &state)?;
                    self.record_run(
                        &candidate,
                        &base_tree,
                        Some(merged_tree_sha.clone()),
                        &state,
                        report,
                    )?;
                    self.post_gate_event(&candidate.id, summary)?;

                    Ok(CandidateOutcome::Processed(Box::new(GateCandidateResult {
                        state_node_id: candidate.id,
                        workspace_id: candidate.workspace_id,
                        agent_id: candidate.agent_id,
                        state,
                        shadow_tree_sha: Some(merged_tree_sha),
                        reverify_target: None,
                    })))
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
                    self.store
                        .update_state_verification(&candidate.id, &state)?;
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
                    self.materialize_shadow(shadow_path, shadow_main)?;

                    Ok(CandidateOutcome::Processed(Box::new(GateCandidateResult {
                        state_node_id: candidate.id,
                        workspace_id: candidate.workspace_id,
                        agent_id: candidate.agent_id,
                        state,
                        shadow_tree_sha: None,
                        reverify_target: None,
                    })))
                }
            }
        }
    }
}

impl ShadowGate for ShadowGateEngine {
    fn ensure_shadow_workspace(&self) -> Result<PathBuf> {
        let _guard = self.lock_shadow_to_the_end()?;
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
            run_error: None,
            shadow_base_notes: rly_core::shadow_base_notes(self.store.as_ref()),
            reverifications: rly_core::reverifications(self.store.as_ref()),
        })
    }

    fn run_queue(&self) -> Result<GateRunOutcome> {
        self.run_queue_inner(|| self.cancelled.load(Ordering::Acquire))
    }
}

impl PromoteCompiler for ShadowGateEngine {
    fn promote(&self, req: &PromoteRequest) -> Result<PromoteResult> {
        let _guard = self.lock_shadow_to_the_end()?;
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
