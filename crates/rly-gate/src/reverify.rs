//! Re-verification asked for by a refused promote: the next gate run verifies exactly the tree
//! that promote would commit, so that the promote after it can.

use std::collections::BTreeSet;
use std::path::Path;

use rly_core::{
    now_ms, GateCandidateResult, MergeTreeOutcome, Result, ReverificationNote, RlyError,
    StateStore, VerificationReport, VerificationState, SHADOW_MAIN_REF,
};

use crate::promote::{self, PromotePlan};
use crate::{ancestry, ShadowGateEngine};

/// Store metadata key: a JSON list of [`Request`]s, empty when nothing is asked for.
const REQUEST_META_KEY: &str = "reverify_request";

/// What a refused promote asked to have verified: its target branch, and its workspace or
/// `None` for all of them.
pub(crate) type Request = (String, Option<String>);

/// The pending requests, one per target branch and workspace.
pub(crate) fn pending(store: &dyn StateStore) -> Result<BTreeSet<Request>> {
    let Some(raw) = store
        .get_meta(REQUEST_META_KEY)?
        .filter(|raw| !raw.is_empty())
    else {
        return Ok(BTreeSet::new());
    };
    match serde_json::from_str(&raw) {
        Ok(requests) => Ok(requests),
        // A store from before there was a list holds the one request itself.
        Err(_) => Ok(BTreeSet::from([serde_json::from_str::<Request>(&raw)?])),
    }
}

fn save(store: &dyn StateStore, requests: &BTreeSet<Request>) -> Result<()> {
    let raw = match requests.is_empty() {
        true => String::new(),
        false => serde_json::to_string(requests)?,
    };
    store.set_meta(REQUEST_META_KEY, &raw)
}

/// Ask the next gate run to verify what this promote would commit.
pub(crate) fn request(
    store: &dyn StateStore,
    target_branch: &str,
    workspace_id: Option<&str>,
) -> Result<()> {
    let mut requests = pending(store)?;
    requests.insert((target_branch.to_string(), workspace_id.map(str::to_string)));
    save(store, &requests)
}

/// The request for this target and workspace is answered, or there is nothing left to verify.
pub(crate) fn done(
    store: &dyn StateStore,
    target_branch: &str,
    workspace_id: Option<&str>,
) -> Result<()> {
    let mut requests = pending(store)?;
    if requests.remove(&(target_branch.to_string(), workspace_id.map(str::to_string))) {
        save(store, &requests)?;
    }
    Ok(())
}

/// Forget every re-verification that refused promotes asked for, and return how many there
/// were. For requests that stay because their attempt ends in an error every time, and for
/// work that will not be promoted after all. A new refused promote asks again.
pub fn forget_reverify_requests(store: &dyn StateStore) -> Result<usize> {
    // A list that cannot be read is forgotten too: it would fail every gate run.
    let count = pending(store).map_or(0, |requests| requests.len());
    save(store, &BTreeSet::new())?;
    Ok(count)
}

/// Keep the outcome for `rly gate status`: it is the stored verification of no state, so
/// nothing else there shows it (`KNOWN-LIMITS.md` 2.12).
fn note(
    store: &dyn StateStore,
    target_branch: &str,
    plan: &PromotePlan,
    passed: bool,
    summary: &str,
) -> Result<()> {
    let note = ReverificationNote {
        target_branch: target_branch.to_string(),
        state_ids: plan.candidates.iter().map(|n| n.id.clone()).collect(),
        passed,
        summary: promote::one_line(summary),
        finished_at_ms: now_ms(),
    };
    rly_core::record_reverification(store, note)
}

impl ShadowGateEngine {
    /// Serve one pending request: one attempt, after which only a new refused promote asks
    /// again. A cancelled or errored attempt keeps the request.
    ///
    /// shadow-main and the queue change only when the verification passes. The result is filed
    /// under the newest state being promoted, whose stored verification is left as it is.
    pub(crate) fn reverify_for_promote<F>(
        &self,
        (target, workspace_id): &Request,
        shadow_path: &Path,
        shadow_main: &mut String,
        is_cancelled: &F,
    ) -> Result<Option<GateCandidateResult>>
    where
        F: Fn() -> bool,
    {
        let store = self.store.as_ref();
        let workspace = workspace_id.as_deref();
        let plan = match promote::plan_promote(store, self.git.as_ref(), target, workspace) {
            Ok(plan) => plan,
            // Nothing to verify any more; the next promote says why.
            Err(RlyError::NothingToPromote(_) | RlyError::PromoteConflict(_)) => {
                done(store, target, workspace)?;
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let Some(latest) = plan.candidates.last().cloned() else {
            return Ok(None);
        };
        let scope = workspace.map_or(String::new(), |ws| format!(" of workspace `{ws}`"));

        let (merged_tree_sha, state) = match &plan.tree {
            MergeTreeOutcome::Conflict {
                conflicts,
                raw_output,
            } => {
                let files: Vec<&str> = conflicts.iter().map(|c| c.file_path.as_str()).collect();
                let report = VerificationReport {
                    command: "git merge-tree".to_string(),
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: raw_output.clone(),
                    duration_ms: 0,
                    blamed_workspace_id: None,
                    blamed_state_id: None,
                    conflicts: conflicts.clone(),
                    summary: format!(
                        "REVERIFY CONFLICT: the work{scope} conflicts with `{target}` in: {}. Nothing was changed; `rly promote --branch {target}` says how to resolve it",
                        files.join(", ")
                    ),
                };
                (None, VerificationState::Conflict(report))
            }
            MergeTreeOutcome::Clean { tree_sha } => {
                if promote::is_verified_tree(store, tree_sha, &self.config.verification.command)? {
                    // A pass all the same: an earlier red one for this target is over.
                    let summary = format!(
                        "REVERIFIED: the work{scope} was verified on top of `{target}` already; `rly promote --branch {target}` commits tree {tree_sha}"
                    );
                    note(store, target, &plan, true, &summary)?;
                    done(store, target, workspace)?;
                    return Ok(None);
                }
                let Some(exec) =
                    self.verify_in_shadow(shadow_path, shadow_main, tree_sha, is_cancelled)?
                else {
                    return Ok(None);
                };
                let passed = exec.exit_code == 0;
                let summary = if passed {
                    format!(
                        "REVERIFIED: the work{scope} passes on top of `{target}` ({}ms); `rly promote --branch {target}` commits tree {tree_sha}",
                        exec.duration_ms
                    )
                } else {
                    format!(
                        "REVERIFY FAILED: the work{scope} breaks verification on top of `{target}` (exit {}). Nothing was changed; fix it in a checkpoint or on `{target}`, then run `rly promote --branch {target}` again",
                        exec.exit_code
                    )
                };
                let report = VerificationReport {
                    command: self.config.verification.command.clone(),
                    exit_code: exec.exit_code,
                    stdout: exec.stdout,
                    stderr: exec.stderr,
                    duration_ms: exec.duration_ms,
                    blamed_workspace_id: None,
                    blamed_state_id: None,
                    conflicts: Vec::new(),
                    summary,
                };
                let state = if passed {
                    VerificationState::Integrated(report)
                } else {
                    VerificationState::Failed(report)
                };
                (Some(tree_sha.clone()), state)
            }
        };

        let Some(report) = state.report().cloned() else {
            return Ok(None);
        };
        let summary = report.summary.clone();
        self.record_run(
            &latest,
            &plan.target_tree,
            merged_tree_sha.clone(),
            &state,
            report,
        )?;

        let verified_tree = merged_tree_sha.filter(|_| state.is_integrated());
        if let Some(tree) = &verified_tree {
            if self.holds_all_shadow_work(&plan)? {
                // The ref first: a base without it would let a promote drop the target's commits.
                self.git.update_ref(SHADOW_MAIN_REF, tree)?;
                *shadow_main = tree.clone();
                store.set_meta(promote::SHADOW_BASE_META_KEY, &plan.target_tree)?;
            }
        }
        self.materialize_shadow(shadow_path, shadow_main)?;
        note(store, target, &plan, state.is_integrated(), &summary)?;
        self.post_gate_event(&latest.id, summary)?;
        done(store, target, workspace)?;

        Ok(Some(GateCandidateResult {
            state_node_id: latest.id,
            workspace_id: latest.workspace_id,
            agent_id: latest.agent_id,
            state,
            shadow_tree_sha: verified_tree,
            // The daemon must not blame or release a worker for a re-verification.
            reverify_target: Some(target.clone()),
        }))
    }

    /// Whether the planned tree has everything shadow-main holds, so that it may replace it:
    /// every unpromoted state, `HEAD`, and the work promoted to any branch. Otherwise (selective
    /// promote, or a target lacking some of that) follow-up checkpoints would lose their base.
    fn holds_all_shadow_work(&self, plan: &PromotePlan) -> Result<bool> {
        let root = self.git.repo_root();
        let parent = &plan.parent_commit;
        if !plan.full || !ancestry::is_ancestor(root, &self.git.head_commit_sha()?, parent)? {
            return Ok(false);
        }
        let missing =
            promote::branches_missing_from(self.store.as_ref(), self.git.as_ref(), parent)?;
        Ok(missing.is_empty())
    }
}
