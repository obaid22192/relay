use std::collections::{BTreeMap, HashSet, VecDeque};

use rly_core::{
    GitPlumbing, MergeTreeOutcome, PromoteRequest, PromoteResult, RelayConfig, Result, RlyError,
    StateNode, StateStore, SHADOW_MAIN_REF,
};

use crate::ancestry;

/// Store metadata key tracking all StateNode IDs that have already been promoted to Git.
pub const PROMOTED_STATE_IDS_META_KEY: &str = "promoted_state_ids";

/// Store metadata key: JSON map of short branch name to the last commit Relay promoted onto it.
const PROMOTED_BRANCHES_META_KEY: &str = "promoted_branches";

/// Store metadata key: the tree shadow-main was built on, i.e. its last idle sync plus every
/// workspace delta selectively promoted since.
pub(crate) const SHADOW_BASE_META_KEY: &str = "shadow_base_tree";

/// Compile verified, unpromoted `StateNode`s into a clean canonical Git commit with
/// all 5 provenance trailers.
pub fn execute_promote(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    config: &RelayConfig,
    req: &PromoteRequest,
) -> Result<PromoteResult> {
    let mut promoted_history = load_promoted_state_ids(store)?;
    let promoted_set: HashSet<String> = promoted_history.iter().cloned().collect();
    let mut promoted_branches = load_promoted_branches(store)?;

    let all_nodes = store.list_state_nodes(None)?;
    let all_unpromoted_integrated: Vec<StateNode> = all_nodes
        .into_iter()
        .filter(|n| n.verification.is_integrated() && !promoted_set.contains(&n.id))
        .collect();

    let resolved_workspace_filter = resolve_workspace_filter(store, req.workspace_id.as_deref())?;

    let mut candidates: Vec<StateNode> = match &resolved_workspace_filter {
        Some(ws_id) => all_unpromoted_integrated
            .iter()
            .filter(|n| n.workspace_id == *ws_id)
            .cloned()
            .collect(),
        None => all_unpromoted_integrated.clone(),
    };

    candidates.sort_by(|a, b| {
        a.timestamp_ms
            .cmp(&b.timestamp_ms)
            .then_with(|| a.id.cmp(&b.id))
    });

    if candidates.is_empty() {
        let detail = match &req.workspace_id {
            Some(ws) => {
                format!("no unpromoted VERIFIED_INTEGRATED states found for workspace `{ws}`")
            }
            None => "no unpromoted VERIFIED_INTEGRATED states found".to_string(),
        };
        return Err(RlyError::NothingToPromote(detail));
    }

    let current_branch = git.current_branch()?;
    let target_branch = determine_target_branch(req, config, &current_branch);
    let is_current_branch = target_branch == current_branch;

    if is_current_branch && !git.is_working_tree_clean()? {
        return Err(RlyError::DirtyWorkingTree(format!(
            "cannot promote onto checked-out branch `{target_branch}` while canonical working tree has uncommitted changes"
        )));
    }

    let is_full_shadow_promote = candidates.len() == all_unpromoted_integrated.len();
    let target_base_tree = resolve_target_base_tree(git, &target_branch, is_current_branch)?;
    let tree_sha = resolve_promote_tree(
        store,
        git,
        &candidates,
        &all_unpromoted_integrated,
        &promoted_set,
        &target_base_tree,
        is_full_shadow_promote,
    )?;

    let branch_ref = format!("refs/heads/{target_branch}");
    let parent_commit = match git.resolve_ref(&branch_ref)? {
        Some(sha) => sha,
        None => git.head_commit_sha()?,
    };

    let trailers = build_provenance_trailers(&candidates, req, config);
    let commit_message = format_commit_message(&candidates, req, &trailers);

    let commit_sha = git.commit_tree(&tree_sha, &[parent_commit], &commit_message)?;
    git.update_ref(&branch_ref, &commit_sha)?;

    if is_current_branch {
        git.sync_head_worktree(&tree_sha)?;
    }

    // A selective promote takes its delta out of what a later full promote still has to carry.
    if !is_full_shadow_promote {
        advance_shadow_base(store, git, &candidates, &promoted_set)?;
    }

    let newly_promoted_ids: Vec<String> = candidates.iter().map(|n| n.id.clone()).collect();
    for id in &newly_promoted_ids {
        if !promoted_set.contains(id) {
            promoted_history.push(id.clone());
        }
    }
    save_promoted_state_ids(store, &promoted_history)?;

    promoted_branches.insert(target_branch.clone(), commit_sha.clone());
    store.set_meta(
        PROMOTED_BRANCHES_META_KEY,
        &serde_json::to_string(&promoted_branches)?,
    )?;

    Ok(PromoteResult {
        commit_sha,
        branch: target_branch,
        tree_sha,
        promoted_state_ids: newly_promoted_ids,
        trailers,
    })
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

/// Tree currently at `target_branch`; HEAD's when the branch does not exist yet, because HEAD
/// then becomes the parent of the new commit.
fn resolve_target_base_tree(
    git: &dyn GitPlumbing,
    target_branch: &str,
    is_current_branch: bool,
) -> Result<String> {
    if !is_current_branch {
        if let Some(commit) = git.resolve_ref(&format!("refs/heads/{target_branch}"))? {
            if let Some(tree) = ancestry::commit_tree_sha(git.repo_root(), &commit)? {
                return Ok(tree);
            }
        }
    }
    git.head_tree_sha()
}

fn resolve_promote_tree(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    candidates: &[StateNode],
    all_unpromoted_integrated: &[StateNode],
    promoted_set: &HashSet<String>,
    target_base_tree: &str,
    is_full_shadow_promote: bool,
) -> Result<String> {
    let latest = candidates
        .last()
        .expect("candidates is non-empty when resolving promote tree");

    if is_full_shadow_promote {
        let Some(shadow_tree) = git.resolve_ref(SHADOW_MAIN_REF)? else {
            return Ok(latest.git_tree_sha.clone());
        };
        // When the target is not what shadow-main was built on (work promoted to another
        // branch, or commits made since), committing the shadow tree would carry that other
        // work over or revert those commits, so apply only the verified delta.
        return match store.get_meta(SHADOW_BASE_META_KEY)? {
            Some(shadow_base) if shadow_base != target_base_tree => {
                match git.merge_trees_in_memory(&shadow_base, target_base_tree, &shadow_tree)? {
                    MergeTreeOutcome::Clean { tree_sha } => Ok(tree_sha),
                    MergeTreeOutcome::Conflict {
                        conflicts,
                        raw_output,
                    } => {
                        let files: Vec<&str> =
                            conflicts.iter().map(|c| c.file_path.as_str()).collect();
                        Err(RlyError::PromoteConflict(format!(
                            "the target branch lacks or has changed content these states build on (files: {}): {}",
                            files.join(", "),
                            raw_output.trim()
                        )))
                    }
                }
            }
            _ => Ok(shadow_tree),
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
        return Ok(latest.git_tree_sha.clone());
    }

    match git.merge_trees_in_memory(&ws_base_tree, target_base_tree, &latest.git_tree_sha)? {
        MergeTreeOutcome::Clean { tree_sha } => Ok(tree_sha),
        MergeTreeOutcome::Conflict {
            conflicts,
            raw_output,
        } => {
            let files: Vec<&str> = conflicts.iter().map(|c| c.file_path.as_str()).collect();
            Err(RlyError::PromoteConflict(format!(
                "selective promote for workspace `{}` conflicted with target branch tree (files: {}): {}",
                latest.workspace_id,
                files.join(", "),
                raw_output.trim()
            )))
        }
    }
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
