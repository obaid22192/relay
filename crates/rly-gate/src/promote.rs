use std::collections::{BTreeMap, HashSet, VecDeque};

use rly_core::{
    ConflictDetail, GitPlumbing, MergeTreeOutcome, PromoteRequest, PromoteResult, RelayConfig,
    Result, RlyError, StateNode, StateStore, SHADOW_MAIN_REF,
};

use crate::{ancestry, reverify};

/// Store metadata key tracking all StateNode IDs that have already been promoted to Git.
pub const PROMOTED_STATE_IDS_META_KEY: &str = "promoted_state_ids";

/// Store metadata key: JSON map of short branch name to the last commit Relay promoted onto it.
const PROMOTED_BRANCHES_META_KEY: &str = "promoted_branches";

/// Store metadata key: the tree shadow-main was built on, i.e. its last idle sync plus every
/// workspace delta selectively promoted since.
pub(crate) const SHADOW_BASE_META_KEY: &str = "shadow_base_tree";

/// What a promote of `workspace_id` (everything when `None`) onto `target_branch` would commit.
pub(crate) struct PromotePlan {
    /// Unpromoted integrated states to promote, oldest first; never empty.
    pub(crate) candidates: Vec<StateNode>,
    promoted_set: HashSet<String>,
    /// Every unpromoted integrated state is included.
    pub(crate) full: bool,
    /// Current tip of the target branch; `None` when the branch does not exist yet.
    branch_tip: Option<String>,
    /// Parent of the new commit: the tip, or `HEAD` for a new branch.
    pub(crate) parent_commit: String,
    pub(crate) target_tree: String,
    /// The target no longer holds the tree the work was verified on.
    moved: bool,
    /// The tree to commit, or why the work does not apply to the target.
    pub(crate) tree: MergeTreeOutcome,
}

pub(crate) fn plan_promote(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    target_branch: &str,
    workspace_id: Option<&str>,
) -> Result<PromotePlan> {
    let promoted_set: HashSet<String> = load_promoted_state_ids(store)?.into_iter().collect();
    let all_unpromoted_integrated: Vec<StateNode> = store
        .list_state_nodes(None)?
        .into_iter()
        .filter(|n| n.verification.is_integrated() && !promoted_set.contains(&n.id))
        .collect();

    let mut candidates: Vec<StateNode> = all_unpromoted_integrated
        .iter()
        .filter(|n| workspace_id.is_none_or(|ws| n.workspace_id == ws))
        .cloned()
        .collect();
    candidates.sort_by(|a, b| {
        a.timestamp_ms
            .cmp(&b.timestamp_ms)
            .then_with(|| a.id.cmp(&b.id))
    });

    if candidates.is_empty() {
        let detail = match workspace_id {
            Some(ws) => {
                format!("no unpromoted VERIFIED_INTEGRATED states found for workspace `{ws}`")
            }
            None => "no unpromoted VERIFIED_INTEGRATED states found".to_string(),
        };
        return Err(RlyError::NothingToPromote(detail));
    }

    let full = candidates.len() == all_unpromoted_integrated.len();
    let branch_tip = git.resolve_ref(&format!("refs/heads/{target_branch}"))?;
    let parent_commit = match &branch_tip {
        Some(sha) => sha.clone(),
        None => git.head_commit_sha()?,
    };
    // Read from the very commit that becomes the parent, so the two cannot disagree.
    let target_tree = match ancestry::commit_tree_sha(git.repo_root(), &parent_commit)? {
        Some(tree) => tree,
        None => git.head_tree_sha()?,
    };
    let shadow_base = shadow_base_tree(store, &candidates)?;
    let moved = shadow_base
        .as_ref()
        .is_some_and(|base| *base != target_tree);

    let tree = resolve_promote_tree(
        store,
        git,
        &candidates,
        &all_unpromoted_integrated,
        &promoted_set,
        &target_tree,
        shadow_base.as_deref(),
        full,
    )?;

    Ok(PromotePlan {
        candidates,
        promoted_set,
        full,
        branch_tip,
        parent_commit,
        target_tree,
        moved,
        tree,
    })
}

/// `true` when a verification run passed on exactly `tree_sha`.
pub(crate) fn is_verified_tree(store: &dyn StateStore, tree_sha: &str) -> Result<bool> {
    Ok(store
        .list_verification_runs(None)?
        .iter()
        .any(|run| run.report.exit_code == 0 && run.merged_tree_sha.as_deref() == Some(tree_sha)))
}

/// The tree shadow-main was built on. Stores written before it was recorded fall back to the
/// base of the oldest state's own green run.
fn shadow_base_tree(store: &dyn StateStore, candidates: &[StateNode]) -> Result<Option<String>> {
    if let Some(base) = store.get_meta(SHADOW_BASE_META_KEY)? {
        return Ok(Some(base));
    }
    let Some(oldest) = candidates.first() else {
        return Ok(None);
    };
    Ok(store
        .list_verification_runs(Some(&oldest.id))?
        .into_iter()
        .find(|run| run.report.exit_code == 0)
        .map(|run| run.base_tree_sha))
}

/// Compile verified, unpromoted `StateNode`s into a clean canonical Git commit with
/// all 5 provenance trailers.
///
/// Only a tree the Shadow Gate verified as a whole is ever committed. Otherwise nothing is
/// changed, the next gate run is asked to verify that tree, and [`RlyError::PromoteConflict`]
/// says what to do.
pub fn execute_promote(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    config: &RelayConfig,
    req: &PromoteRequest,
) -> Result<PromoteResult> {
    let workspace_id = resolve_workspace_filter(store, req.workspace_id.as_deref())?;
    let current_branch = git.current_branch()?;
    let target_branch = determine_target_branch(req, config, &current_branch);
    let is_current_branch = target_branch == current_branch;

    let plan = plan_promote(store, git, &target_branch, workspace_id.as_deref())?;

    if is_current_branch && !git.is_working_tree_clean()? {
        return Err(RlyError::DirtyWorkingTree(format!(
            "cannot promote onto checked-out branch `{target_branch}` while canonical working tree has uncommitted changes"
        )));
    }

    let tree_sha = match &plan.tree {
        MergeTreeOutcome::Clean { tree_sha } if is_verified_tree(store, tree_sha)? => {
            tree_sha.clone()
        }
        refused => {
            reverify::request(store, &target_branch, workspace_id.as_deref())?;
            return Err(RlyError::PromoteConflict(match refused {
                MergeTreeOutcome::Clean { .. } => {
                    unverified_message(&plan, &target_branch, workspace_id.as_deref())
                }
                MergeTreeOutcome::Conflict {
                    conflicts,
                    raw_output,
                } => conflict_message(
                    &plan,
                    &target_branch,
                    &current_branch,
                    conflicts,
                    raw_output,
                ),
            }));
        }
    };

    let trailers = build_provenance_trailers(&plan.candidates, req, config);
    let commit_message = format_commit_message(&plan.candidates, req, &trailers);
    let commit_sha = git.commit_tree(
        &tree_sha,
        std::slice::from_ref(&plan.parent_commit),
        &commit_message,
    )?;

    // A commit that reached the branch since it was read must not be dropped from it.
    let branch_ref = format!("refs/heads/{target_branch}");
    if git.resolve_ref(&branch_ref)? != plan.branch_tip {
        return Err(RlyError::PromoteConflict(format!(
            "target branch `{target_branch}` moved while promoting. Nothing was changed; run the same `rly promote` command again"
        )));
    }
    git.update_ref(&branch_ref, &commit_sha)?;

    if is_current_branch {
        git.sync_head_worktree(&tree_sha)?;
    }

    // A selective promote takes its delta out of what a later full promote still has to carry.
    if !plan.full {
        advance_shadow_base(store, git, &plan.candidates, &plan.promoted_set)?;
    }

    let newly_promoted_ids: Vec<String> = plan.candidates.iter().map(|n| n.id.clone()).collect();
    let mut promoted_history = load_promoted_state_ids(store)?;
    promoted_history.extend(newly_promoted_ids.iter().cloned());
    save_promoted_state_ids(store, &promoted_history)?;

    let mut promoted_branches = load_promoted_branches(store)?;
    promoted_branches.insert(target_branch.clone(), commit_sha.clone());
    store.set_meta(
        PROMOTED_BRANCHES_META_KEY,
        &serde_json::to_string(&promoted_branches)?,
    )?;
    reverify::clear(store)?;

    Ok(PromoteResult {
        commit_sha,
        branch: target_branch,
        tree_sha,
        promoted_state_ids: newly_promoted_ids,
        trailers,
    })
}

fn unverified_message(plan: &PromotePlan, target: &str, workspace_id: Option<&str>) -> String {
    let only = workspace_id.map_or(String::new(), |ws| format!(" --ws {ws}"));
    let why = if plan.moved && plan.branch_tip.is_none() {
        format!(
            "new branch `{target}` would start at `HEAD`, which is not what the Shadow Gate verified this work on"
        )
    } else if plan.moved {
        format!(
            "target branch `{target}` moved since verification, or lacks work the gate verified this on top of: the Shadow Gate has not verified this work on what `{target}` holds now"
        )
    } else if let Some(ws) = workspace_id {
        format!(
            "the Shadow Gate has not verified workspace `{ws}` on its own on `{target}`, only together with other unpromoted work"
        )
    } else {
        format!(
            "the Shadow Gate has no green verification of the tree this would commit on `{target}`"
        )
    };
    format!(
        "{why}. Nothing was changed. Next: run `rly gate run` to re-verify against `{target}`, then `rly promote --branch {target}{only}` again"
    )
}

fn conflict_message(
    plan: &PromotePlan,
    target: &str,
    current_branch: &str,
    conflicts: &[ConflictDetail],
    raw_output: &str,
) -> String {
    let files: Vec<&str> = conflicts.iter().map(|c| c.file_path.as_str()).collect();
    let files = files.join(", ");
    // The verified version of a file: from shadow-main, or from the workspace being promoted.
    let source = match plan.candidates.last() {
        Some(latest) if !plan.full => latest.git_tree_sha.as_str(),
        _ => SHADOW_MAIN_REF,
    };
    // A branch that does not exist yet would start at `HEAD`, so that is where to resolve.
    let fix_on = match plan.branch_tip {
        Some(_) => target,
        None => current_branch,
    };
    let switch = if fix_on == current_branch {
        String::new()
    } else {
        format!("`git switch {fix_on}`, ")
    };
    format!(
        "target branch `{target}` moved since verification and conflicts with the work in: {files}. Nothing was changed. \
         Next: make those files on `{fix_on}` agree with one side and commit: either undo the change made there, or take the verified version with \
         {switch}`git checkout {source} -- <files>` (`git rm` a file the work deleted). Then run `rly gate run` and the same `rly promote` command again; \
         re-apply anything you replaced as a new change afterwards. Details: {}",
        raw_output.trim()
    )
}

pub fn load_promoted_state_ids(store: &dyn StateStore) -> Result<Vec<String>> {
    match store.get_meta(PROMOTED_STATE_IDS_META_KEY)? {
        Some(raw) if !raw.trim().is_empty() => Ok(serde_json::from_str::<Vec<String>>(&raw)?),
        _ => Ok(Vec::new()),
    }
}

fn save_promoted_state_ids(store: &dyn StateStore, ids: &[String]) -> Result<()> {
    let json = serde_json::to_string(ids)?;
    store.set_meta(PROMOTED_STATE_IDS_META_KEY, &json)
}

pub(crate) fn load_promoted_branches(store: &dyn StateStore) -> Result<BTreeMap<String, String>> {
    match store.get_meta(PROMOTED_BRANCHES_META_KEY)? {
        Some(raw) if !raw.trim().is_empty() => Ok(serde_json::from_str(&raw)?),
        _ => Ok(BTreeMap::new()),
    }
}

fn advance_shadow_base(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    candidates: &[StateNode],
    promoted_set: &HashSet<String>,
) -> Result<()> {
    let (Some(latest), Some(shadow_base)) =
        (candidates.last(), store.get_meta(SHADOW_BASE_META_KEY)?)
    else {
        return Ok(());
    };
    let ws_base_tree = find_workspace_promoted_base(store, git, latest, promoted_set)?;
    if let MergeTreeOutcome::Clean { tree_sha } =
        git.merge_trees_in_memory(&ws_base_tree, &shadow_base, &latest.git_tree_sha)?
    {
        store.set_meta(SHADOW_BASE_META_KEY, &tree_sha)?;
    }
    Ok(())
}

fn resolve_workspace_filter(
    store: &dyn StateStore,
    workspace_filter: Option<&str>,
) -> Result<Option<String>> {
    let Some(raw) = workspace_filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if let Some(ws) = store.get_workspace(raw)? {
        return Ok(Some(ws.id));
    }
    Ok(Some(raw.to_string()))
}

fn determine_target_branch(
    req: &PromoteRequest,
    config: &RelayConfig,
    current_branch: &str,
) -> String {
    let raw = req
        .target_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            config
                .git
                .default_branch
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(current_branch);

    raw.strip_prefix("refs/heads/").unwrap_or(raw).to_string()
}

#[allow(clippy::too_many_arguments)]
fn resolve_promote_tree(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    candidates: &[StateNode],
    all_unpromoted_integrated: &[StateNode],
    promoted_set: &HashSet<String>,
    target_base_tree: &str,
    shadow_base: Option<&str>,
    is_full_shadow_promote: bool,
) -> Result<MergeTreeOutcome> {
    let latest = candidates
        .last()
        .expect("candidates is non-empty when resolving promote tree");
    let clean = |tree_sha: String| Ok(MergeTreeOutcome::Clean { tree_sha });

    if is_full_shadow_promote {
        let Some(shadow_tree) = git.resolve_ref(SHADOW_MAIN_REF)? else {
            return clean(latest.git_tree_sha.clone());
        };
        // When the target is not what shadow-main was built on (work promoted to another
        // branch, or commits made since), committing the shadow tree would carry that other
        // work over or revert those commits, so only the verified delta applies.
        return match shadow_base {
            Some(base) if base != target_base_tree => {
                git.merge_trees_in_memory(base, target_base_tree, &shadow_tree)
            }
            _ => clean(shadow_tree),
        };
    }

    // Selective workspace promote while other workspaces also have unpromoted integrated
    // changes in shadow-main: first ensure `candidates` do not depend on excluded unpromoted
    // states, then isolate only this workspace's delta relative to `target_base_tree`.
    let ws_base_tree = find_workspace_promoted_base(store, git, latest, promoted_set)?;
    validate_selective_dependencies(
        store,
        candidates,
        all_unpromoted_integrated,
        promoted_set,
        &ws_base_tree,
        target_base_tree,
    )?;

    if ws_base_tree == target_base_tree {
        return clean(latest.git_tree_sha.clone());
    }

    git.merge_trees_in_memory(&ws_base_tree, target_base_tree, &latest.git_tree_sha)
}

/// Reject a selective promote when any selected candidate depends on an unpromoted state from
/// another workspace that is excluded from this promote (e.g. a workspace forked from another
/// workspace's unpromoted checkpoint).
fn validate_selective_dependencies(
    store: &dyn StateStore,
    candidates: &[StateNode],
    all_unpromoted_integrated: &[StateNode],
    promoted_set: &HashSet<String>,
    ws_base_tree: &str,
    target_base_tree: &str,
) -> Result<()> {
    let candidate_ids: HashSet<&str> = candidates.iter().map(|n| n.id.as_str()).collect();
    let candidate_workspaces: HashSet<&str> =
        candidates.iter().map(|n| n.workspace_id.as_str()).collect();

    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(&StateNode, String)> = VecDeque::new();
    for cand in candidates {
        visited.insert(cand.id.clone());
        for parent_id in &cand.parents {
            if visited.insert(parent_id.clone()) {
                queue.push_back((cand, parent_id.clone()));
            }
        }
    }

    while let Some((origin, ancestor_id)) = queue.pop_front() {
        if promoted_set.contains(&ancestor_id) {
            continue;
        }
        let Some(anc) = store.get_state_node(&ancestor_id)? else {
            continue;
        };
        if !candidate_ids.contains(anc.id.as_str())
            && !candidate_workspaces.contains(anc.workspace_id.as_str())
        {
            return Err(RlyError::PromoteConflict(format!(
                "selective promote for workspace `{}` (state `{}`) depends on unpromoted state `{}` in workspace `{}` which is not included in this promote",
                origin.workspace_id, origin.id, anc.id, anc.workspace_id
            )));
        }
        for parent_id in &anc.parents {
            if visited.insert(parent_id.clone()) {
                queue.push_back((origin, parent_id.clone()));
            }
        }
    }

    // Also catch a workspace forked from another workspace's unpromoted tree even if `parents`
    // did not link across workspaces.
    if ws_base_tree != target_base_tree {
        let promoted_trees: HashSet<String> = store
            .list_state_nodes(None)?
            .into_iter()
            .filter(|n| promoted_set.contains(&n.id))
            .map(|n| n.git_tree_sha)
            .collect();

        if !promoted_trees.contains(ws_base_tree) {
            if let Some(excluded) = all_unpromoted_integrated.iter().find(|n| {
                !candidate_ids.contains(n.id.as_str())
                    && !candidate_workspaces.contains(n.workspace_id.as_str())
                    && n.git_tree_sha == ws_base_tree
            }) {
                let latest = candidates.last().expect("candidates non-empty");
                return Err(RlyError::PromoteConflict(format!(
                    "selective promote for workspace `{}` (state `{}`) is based on unpromoted state `{}` in workspace `{}` which is not included in this promote",
                    latest.workspace_id, latest.id, excluded.id, excluded.workspace_id
                )));
            }
        }
    }

    Ok(())
}

fn find_workspace_promoted_base(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    latest: &StateNode,
    promoted_set: &HashSet<String>,
) -> Result<String> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(latest.id.clone());
    for parent_id in &latest.parents {
        if visited.insert(parent_id.clone()) {
            queue.push_back(parent_id.clone());
        }
    }

    let mut best_promoted: Option<StateNode> = None;
    while let Some(ancestor_id) = queue.pop_front() {
        let Some(node) = store.get_state_node(&ancestor_id)? else {
            continue;
        };
        if node.workspace_id != latest.workspace_id {
            continue;
        }
        if node.verification.is_integrated() && promoted_set.contains(&node.id) {
            let replace = match &best_promoted {
                None => true,
                Some(best) => (node.timestamp_ms, &node.id) > (best.timestamp_ms, &best.id),
            };
            if replace {
                best_promoted = Some(node);
            }
            continue;
        }
        for parent_id in &node.parents {
            if visited.insert(parent_id.clone()) {
                queue.push_back(parent_id.clone());
            }
        }
    }

    if let Some(promoted) = best_promoted {
        return Ok(promoted.git_tree_sha);
    }

    if let Some(ws) = store.get_workspace(&latest.workspace_id)? {
        if !ws.base_tree_sha.trim().is_empty() {
            return Ok(ws.base_tree_sha);
        }
    }

    git.head_tree_sha()
}

fn build_provenance_trailers(
    candidates: &[StateNode],
    req: &PromoteRequest,
    config: &RelayConfig,
) -> Vec<(String, String)> {
    let agent_ids = join_unique(candidates.iter().map(|n| n.agent_id.as_str()));
    let agent_clis = join_unique(candidates.iter().map(|n| n.compute.cli.as_str()));
    let team_blueprint = req
        .team_blueprint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();

    let report_commands = join_unique(
        candidates
            .iter()
            .filter_map(|n| n.verification.report())
            .map(|r| r.command.trim())
            .filter(|cmd| !cmd.is_empty()),
    );
    let verified_by = if !report_commands.is_empty() {
        format!("shadow-gate ({report_commands})")
    } else if !config.verification.command.trim().is_empty() {
        format!("shadow-gate ({})", config.verification.command.trim())
    } else {
        "shadow-gate".to_string()
    };

    let relay_states = candidates
        .iter()
        .map(|n| n.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    vec![
        ("Agent-Id".to_string(), agent_ids),
        ("Agent-Cli".to_string(), agent_clis),
        ("Team-Blueprint".to_string(), team_blueprint),
        ("Verified-By".to_string(), verified_by),
        ("Relay-State".to_string(), relay_states),
    ]
}

fn format_commit_message(
    candidates: &[StateNode],
    req: &PromoteRequest,
    trailers: &[(String, String)],
) -> String {
    let body = if let Some(custom) = req
        .commit_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        custom.to_string()
    } else if candidates.len() == 1 {
        let only = &candidates[0];
        let intent = only.intent.trim();
        if intent.is_empty() {
            format!("relay: promote state {}", only.id)
        } else {
            intent.to_string()
        }
    } else {
        let mut lines = vec![
            format!("relay: promote {} verified states", candidates.len()),
            String::new(),
        ];
        for node in candidates {
            let intent = node.intent.trim();
            let desc = if intent.is_empty() {
                "verified checkpoint"
            } else {
                intent
            };
            lines.push(format!("- [{}] {} ({})", node.workspace_id, desc, node.id));
        }
        lines.join("\n")
    };

    let trailer_block = trailers
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join("\n");

    format!("{body}\n\n{trailer_block}\n")
}

fn join_unique<'a>(items: impl Iterator<Item = &'a str>) -> String {
    let mut seen = HashSet::new();
    let mut ordered = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            ordered.push(trimmed.to_string());
        }
    }
    ordered.join(", ")
}
