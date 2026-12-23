//! Re-verification asked for by a refused promote: the next gate run verifies exactly the tree
//! that promote would commit, so that the promote after it can.

use std::path::Path;

use rly_core::{
    GateCandidateResult, MergeTreeOutcome, Result, RlyError, StateStore, VerificationReport,
    VerificationState, SHADOW_MAIN_REF,
};

use crate::promote::{self, PromotePlan};
use crate::{ancestry, ShadowGateEngine, SHADOW_INDEX_ID};

/// Store metadata key: `[target_branch, workspace_id | null]`, empty when nothing is asked for.
const REQUEST_META_KEY: &str = "reverify_request";

/// Ask the next gate run to verify what this promote would commit. The last request wins.
pub(crate) fn request(
    store: &dyn StateStore,
    target_branch: &str,
    workspace_id: Option<&str>,
) -> Result<()> {
    let request = serde_json::to_string(&(target_branch, workspace_id))?;
    store.set_meta(REQUEST_META_KEY, &request)
}

pub(crate) fn clear(store: &dyn StateStore) -> Result<()> {
    store.set_meta(REQUEST_META_KEY, "")
}

fn pending(store: &dyn StateStore) -> Result<Option<(String, Option<String>)>> {
    match store.get_meta(REQUEST_META_KEY)? {
        Some(raw) if !raw.is_empty() => Ok(Some(serde_json::from_str(&raw)?)),
        _ => Ok(None),
    }
}

impl ShadowGateEngine {
    /// Serve the pending request, if any: one attempt, after which only a new refused promote
    /// asks again. A cancelled or errored attempt keeps the request.
    ///
    /// shadow-main and the queue change only when the verification passes. The result is filed
    /// under the newest state being promoted, whose stored verification is left as it is.
    pub(crate) fn reverify_for_promote<F>(
        &self,
        shadow_path: &Path,
        shadow_main: &mut String,
        is_cancelled: &F,
    ) -> Result<Option<GateCandidateResult>>
    where
        F: Fn() -> bool,
    {
        let store = self.store.as_ref();
        let Some((target, workspace_id)) = pending(store)? else {
            return Ok(None);
        };
        let plan =
            match promote::plan_promote(store, self.git.as_ref(), &target, workspace_id.as_deref())
            {
                Ok(plan) => plan,
                // Nothing to verify any more; the next promote says why.
                Err(RlyError::NothingToPromote(_) | RlyError::PromoteConflict(_)) => {
                    clear(store)?;
                    return Ok(None);
                }
                Err(err) => return Err(err),
            };
        let Some(latest) = plan.candidates.last().cloned() else {
            return Ok(None);
        };
        let scope = workspace_id.map_or(String::new(), |ws| format!(" of workspace `{ws}`"));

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
                if promote::is_verified_tree(store, tree_sha)? {
                    clear(store)?;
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
        self.git
            .materialize_tree(SHADOW_INDEX_ID, shadow_path, shadow_main)?;
        self.post_gate_event(&latest.id, summary)?;
        clear(store)?;

        Ok(Some(GateCandidateResult {
            state_node_id: latest.id,
            workspace_id: latest.workspace_id,
            agent_id: latest.agent_id,
            state,
            shadow_tree_sha: verified_tree,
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
        for (branch, promoted) in promote::load_promoted_branches(self.store.as_ref())? {
            let Some(tip) = self.git.resolve_ref(&format!("refs/heads/{branch}"))? else {
                continue;
            };
            if ancestry::is_ancestor(root, &promoted, &tip)?
                && !ancestry::is_ancestor(root, &promoted, parent)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
