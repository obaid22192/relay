use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::Path;

use rly_core::{
    is_relay_config_path, ChangedEntry, ConflictDetail, GitPlumbing, MergeTreeOutcome,
    PromoteRequest, PromoteResult, RelayConfig, Result, RlyError, StateNode, StateStore, RELAY_DIR,
    SHADOW_MAIN_REF,
};

use crate::{ancestry, checkout, reverify, sync};

/// Store metadata key tracking all StateNode IDs that have already been promoted to Git.
pub const PROMOTED_STATE_IDS_META_KEY: &str = "promoted_state_ids";

/// Store metadata key: JSON map of short branch name to the last commit Relay promoted onto it.
const PROMOTED_BRANCHES_META_KEY: &str = "promoted_branches";

/// Store metadata key: the tree shadow-main was built on, i.e. its last idle sync plus every
/// workspace delta selectively promoted since.
pub(crate) const SHADOW_BASE_META_KEY: &str = "shadow_base_tree";
pub(crate) const SHADOW_BASE_COMMITS_META_KEY: &str = "shadow_base_commits";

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
    /// The tree shadow-main was built on.
    shadow_base: Option<String>,
    /// The target no longer holds the tree the work was verified on.
    moved: bool,
    /// `(base, work)` trees, when `tree` is that change merged onto the target.
    delta: Option<(String, String)>,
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

    let (tree, delta) = resolve_promote_tree(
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
        shadow_base,
        moved,
        delta,
        tree,
    })
}

/// `true` when a run of `command`, the verification command configured now, passed on exactly
/// `tree_sha`. A green run of another command says nothing about this one: the tree may never
/// have been through the check that the configuration promises today.
pub(crate) fn is_verified_tree(
    store: &dyn StateStore,
    tree_sha: &str,
    command: &str,
) -> Result<bool> {
    Ok(store.list_verification_runs(None)?.iter().any(|run| {
        run.report.exit_code == 0
            && run.merged_tree_sha.as_deref() == Some(tree_sha)
            && run.report.command.trim() == command.trim()
    }))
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
///
/// A tree that changes Relay's own configuration on the target branch is refused with
/// [`RlyError::PromoteConfigChange`], nothing changed, unless the request allows it.
pub fn execute_promote(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    config: &RelayConfig,
    req: &PromoteRequest,
) -> Result<PromoteResult> {
    // A checkout that an earlier promote left behind would count as uncommitted changes below.
    // Failing to bring it up is reported there.
    let _ = checkout::sync_checkout_again(store, git);
    let workspace_id = resolve_workspace_filter(store, req.workspace_id.as_deref())?;
    let current_branch = git.current_branch()?;
    let requested = determine_target_branch(req, config, &current_branch);
    // No branch can be called `HEAD`; it is what `current_branch` returns on a detached one.
    if requested == "HEAD" {
        return Err(RlyError::InvalidArgument(
            "there is no branch to promote to: `HEAD` is detached or was named as the target. \
             Nothing was changed. Next: `rly promote --branch <name>`, or set `[git] \
             default_branch` in relay.toml"
                .to_string(),
        ));
    }
    let root = git.repo_root();
    let ignore_case = ancestry::ignores_case(root)?;
    // `--branch Main` with `main` checked out moves `main`, so it needs the same care.
    let target_branch = ancestry::existing_branch_name(root, &requested, ignore_case)?;
    if let Some(path) = ancestry::checked_out_elsewhere(root, &target_branch, ignore_case)? {
        return Err(RlyError::InvalidArgument(format!(
            "branch `{target_branch}` is checked out in another worktree at `{path}`, which a \
             promote would leave behind. Nothing was changed. Next: switch that worktree to another \
             branch, or promote to another one with `--branch`"
        )));
    }
    let is_current_branch = ancestry::same_branch(&target_branch, &current_branch, ignore_case);

    let plan = plan_promote(store, git, &target_branch, workspace_id.as_deref())?;

    if is_current_branch && !git.is_working_tree_clean()? {
        let behind = match checkout::is_pending(store) {
            true => {
                " (an earlier promote could not bring it up to date: `rly sync` says what is in \
                 the way)"
            }
            false => "",
        };
        return Err(RlyError::DirtyWorkingTree(format!(
            "cannot promote onto checked-out branch `{target_branch}` while canonical working tree has uncommitted changes{behind}"
        )));
    }

    let tree_sha = match &plan.tree {
        MergeTreeOutcome::Clean { tree_sha }
            if is_verified_tree(store, tree_sha, &config.verification.command)? =>
        {
            tree_sha.clone()
        }
        refused => {
            reverify::request(store, &target_branch, workspace_id.as_deref())?;
            // Only picks the wording, so a failure to diagnose leaves the general message.
            let elsewhere = missing_dependency(store, git, &plan).unwrap_or_default();
            let refusal = Refusal {
                target: &target_branch,
                current_branch: &current_branch,
                workspace_id: workspace_id.as_deref(),
            };
            return Err(RlyError::PromoteConflict(match refused {
                _ if !elsewhere.is_empty() => refusal.missing_branches_message(&plan, &elsewhere),
                MergeTreeOutcome::Clean { tree_sha } => {
                    let message = unverified_message(
                        &plan,
                        &target_branch,
                        workspace_id.as_deref(),
                        other_command(store, tree_sha, &config.verification.command)?,
                    );
                    // Also only wording.
                    let unmerged = unmerged_in_shadow_base(store, git, &plan).unwrap_or_default();
                    message + &refusal.rounds_come_back(&unmerged)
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

    if !req.allow_config_change {
        let paths = config_changes(git, &plan.target_tree, &tree_sha)?;
        if !paths.is_empty() {
            return Err(RlyError::PromoteConfigChange(config_change_message(
                &paths,
                &plan.target_tree,
                &tree_sha,
                &target_branch,
                workspace_id.as_deref(),
            )));
        }
    }

    let trailers = build_provenance_trailers(&plan.candidates, req, config);
    let commit_message = format_commit_message(&plan.candidates, req, &trailers);
    let commit_sha = git.commit_tree(
        &tree_sha,
        std::slice::from_ref(&plan.parent_commit),
        &commit_message,
    )?;

    // A commit that reached the branch since the plan read it must not be dropped from it, so
    // Git compares and swaps under its own ref lock (`None`: the branch must still not exist).
    let branch_ref = format!("refs/heads/{target_branch}");
    if !git.update_ref_if(&branch_ref, &commit_sha, plan.branch_tip.as_deref())? {
        reverify::request(store, &target_branch, workspace_id.as_deref())?;
        return Err(RlyError::PromoteConflict(raced_message(
            &target_branch,
            workspace_id.as_deref(),
        )));
    }

    // The branch has moved, so everything that says so is saved before the checkout is touched,
    // promoted ids first: a failure from here on must not let the same work be promoted twice.
    let newly_promoted_ids: Vec<String> = plan.candidates.iter().map(|n| n.id.clone()).collect();
    let mut promoted_history = load_promoted_state_ids(store)?;
    promoted_history.extend(newly_promoted_ids.iter().cloned());
    save_promoted_state_ids(store, &promoted_history)?;

    // A selective promote takes its delta out of what a later full promote still has to carry.
    if !plan.full {
        advance_shadow_base(store, git, &plan.candidates, &plan.promoted_set)?;
    }

    let mut promoted_branches = load_promoted_branches(store)?;
    promoted_branches.insert(target_branch.clone(), commit_sha.clone());
    store.set_meta(
        PROMOTED_BRANCHES_META_KEY,
        &serde_json::to_string(&promoted_branches)?,
    )?;
    reverify::done(store, &target_branch, workspace_id.as_deref())?;

    if let Err(cause) = sync_checkout(
        git,
        &plan,
        &tree_sha,
        &target_branch,
        is_current_branch,
        ignore_case,
    ) {
        // For `sync_checkout_again`. Failing to keep it must not hide what happened.
        let old_tree = plan
            .branch_tip
            .is_some()
            .then_some(plan.target_tree.as_str());
        let _ = checkout::keep(store, &target_branch, old_tree, &commit_sha, &tree_sha);
        return Err(RlyError::CheckoutNotSynced(format!(
            "branch `{target_branch}` did move to `{commit_sha}` and the promote is recorded, \
             but the working tree was left as it was, because of local changes made meanwhile \
             or a locked index ({cause}). Do not commit before bringing it in line: `rly sync` \
             does it once the index is free and your own edits of the files the promote changed \
             are out of the way. By hand: run `git status`, then, once local edits are saved, \
             `git restore --staged --worktree <files>` for those files, or `git reset --hard`"
        )));
    }
    if is_current_branch {
        let _ = checkout::synced(store, &target_branch);
    }

    Ok(PromoteResult {
        commit_sha,
        branch: target_branch,
        tree_sha,
        promoted_state_ids: newly_promoted_ids,
        trailers,
    })
}

/// The paths that change Relay's configuration from `old_tree` to `new_tree` (added, changed,
/// deleted or given another mode; a rename is one of each), sorted: the configuration files
/// themselves, and what stands behind them where one of them is a link.
fn config_changes(git: &dyn GitPlumbing, old_tree: &str, new_tree: &str) -> Result<Vec<String>> {
    if old_tree == new_tree {
        return Ok(Vec::new());
    }
    let changed = git.changed_entries(old_tree, new_tree)?;
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let mut behind = behind_config_links(git, old_tree)?;
    behind.extend(behind_config_links(git, new_tree)?);
    let paths: BTreeSet<String> = changed
        .into_iter()
        .map(|entry| entry.path)
        .filter(|path| {
            let lower = path.to_lowercase();
            is_relay_config_path(path) || behind.iter().any(|place| is_at_or_under(&lower, place))
        })
        .collect();
    Ok(paths.into_iter().collect())
}

/// Git's empty tree in the hash of `like`: what differs from it is every entry of a tree.
pub(crate) fn empty_tree(like: &str) -> &'static str {
    match like.len() {
        64 => "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321",
        _ => "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
    }
}

/// `path` is `place` or inside it; `""` is the whole tree. Both in lower case.
fn is_at_or_under(path: &str, place: &str) -> bool {
    place.is_empty()
        || path
            .strip_prefix(place)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// What reading Relay's configuration out of `tree` goes through by way of links, in lower
/// case: where each link among the configuration paths leads, the links met on the way, and the
/// same for every link in one of those places. Without case, because the checkout may be on a
/// file system that has none.
fn behind_config_links(git: &dyn GitPlumbing, tree: &str) -> Result<BTreeSet<String>> {
    // Lower case to the path as the tree has it.
    let links: BTreeMap<String, String> = git
        .changed_entries(empty_tree(tree), tree)?
        .into_iter()
        .filter(|entry| entry.new_mode == ChangedEntry::LINK_MODE)
        .map(|entry| (entry.path.to_lowercase(), entry.path))
        .collect();
    let target_of = |link: &str| -> Result<Option<String>> {
        let Some(path) = links.get(link) else {
            return Ok(None);
        };
        // A target that cannot be read stands for the folder of its link.
        Ok(Some(git.read_tree_file(tree, path)?.unwrap_or_default()))
    };
    let mut queue: Vec<String> = links
        .iter()
        .filter(|(_, path)| is_relay_config_path(path))
        .map(|(link, _)| link.clone())
        .collect();
    let mut followed: HashSet<String> = queue.iter().cloned().collect();
    let mut places = BTreeSet::new();
    while let Some(link) = queue.pop() {
        for place in follow_link(git.repo_root(), &link, &target_of)? {
            for inside in links.keys().filter(|l| is_at_or_under(l, &place)) {
                if followed.insert(inside.clone()) {
                    queue.push(inside.clone());
                }
            }
            places.insert(place);
        }
    }
    Ok(places)
}

/// How many links one path may go through, as a system that resolves it allows.
const MAX_LINK_HOPS: usize = 40;

/// Where the link at `link` leads inside the repository: the place it ends at, and every link
/// passed on the way. `target_of` gives the target of a link of the tree, `None` for any other
/// path. Nothing for the end when it is outside the repository.
fn follow_link(
    repo_root: &Path,
    link: &str,
    target_of: &dyn Fn(&str) -> Result<Option<String>>,
) -> Result<Vec<String>> {
    let root = repo_root.to_string_lossy().replace('\\', "/");
    let root = root
        .trim_start_matches("//?/")
        .trim_end_matches('/')
        .to_lowercase();
    // The parts of a target, and whether they start at the top of the repository. `None` for an
    // absolute target elsewhere.
    let parts = |target: &str| -> Option<(bool, VecDeque<String>)> {
        let target = target.replace('\\', "/").to_lowercase();
        let absolute = target.starts_with('/') || target.get(1..2) == Some(":");
        let rest = match absolute {
            false => target.as_str(),
            true => target
                .strip_prefix(&root)
                .filter(|rest| rest.is_empty() || rest.starts_with('/'))?,
        };
        Some((absolute, rest.split('/').map(str::to_string).collect()))
    };
    // Where the walk stands, and what is still to walk.
    let mut at: Vec<String> = link.split('/').map(str::to_string).collect();
    at.pop(); // A target is relative to the folder of its link.
    let mut passed = Vec::new();
    let Some(target) = target_of(link)? else {
        return Ok(passed);
    };
    let Some((from_top, mut todo)) = parts(&target) else {
        return Ok(passed);
    };
    if from_top {
        at.clear();
    }
    let mut hops = 0;
    while let Some(part) = todo.pop_front() {
        match part.as_str() {
            "" | "." => {}
            ".." => {
                if at.pop().is_none() {
                    return Ok(passed);
                }
            }
            _ => {
                at.push(part);
                let here = at.join("/");
                let Some(target) = target_of(&here)? else {
                    continue;
                };
                passed.push(here);
                hops += 1;
                let Some((from_top, mut next)) = parts(&target) else {
                    return Ok(passed);
                };
                if hops > MAX_LINK_HOPS {
                    return Ok(passed);
                }
                at.pop();
                if from_top {
                    at.clear();
                }
                next.append(&mut todo);
                todo = next;
            }
        }
    }
    passed.push(at.join("/"));
    Ok(passed)
}

/// How many paths a refusal names before it only counts them.
const CONFIG_PATHS_SHOWN: usize = 10;

/// `text` with every line break and other control character made a space. For what an agent
/// chose and Relay prints or commits, where such a character could start a line of its own or
/// write over one.
pub(crate) fn one_line(text: &str) -> String {
    let breaks = |c: char| c.is_control() || c == '\u{2028}' || c == '\u{2029}';
    text.replace(breaks, " ")
}

/// The `git diff` that shows what was refused. It is pasted into a shell, and the file names are
/// the agent's: they are named only when no shell (`cmd` included, hence double quotes) would
/// read anything into them. Otherwise pathspecs cover whatever [`is_relay_config_path`] accepts,
/// in any case of letters, and where a refused path is none of those (behind a link), the whole
/// change is shown.
fn review_command(paths: &[String], target_tree: &str, tree_sha: &str) -> String {
    let plain = |path: &String| {
        path.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-/~".contains(c))
    };
    let specs: Vec<String> = if paths.len() <= CONFIG_PATHS_SHOWN && paths.iter().all(plain) {
        paths.iter().map(|path| format!("\"{path}\"")).collect()
    } else if !paths.iter().all(|path| is_relay_config_path(path)) {
        return format!("git diff {target_tree} {tree_sha}");
    } else {
        // The last two: Windows short names.
        ["relay.toml", RELAY_DIR, "relay~*", ".relay~*"]
            .map(|spec| format!("\":(icase){spec}\""))
            .to_vec()
    };
    format!("git diff {target_tree} {tree_sha} -- {}", specs.join(" "))
}

fn config_change_message(
    paths: &[String],
    target_tree: &str,
    tree_sha: &str,
    target: &str,
    workspace_id: Option<&str>,
) -> String {
    // `relay.toml` first, then its other spellings and short names: the cut must not hide them
    // behind blueprints.
    let mut ordered = paths.to_vec();
    ordered.sort_by_key(|path| {
        (
            path != "relay.toml",
            !path.eq_ignore_ascii_case("relay.toml"),
            path.contains('/'),
        )
    });
    let mut listed = one_line(&ordered[..ordered.len().min(CONFIG_PATHS_SHOWN)].join(", "));
    if paths.len() > CONFIG_PATHS_SHOWN {
        listed.push_str(&format!(" and {} more", paths.len() - CONFIG_PATHS_SHOWN));
    }
    let only = workspace_id.map_or(String::new(), |ws| format!(" --ws {ws}"));
    let review = review_command(paths, target_tree, tree_sha);
    format!(
        "{listed}. Nothing was changed. Next: review the change (`{review}`), then, if you want \
         it, run `rly promote --branch {target}{only} --allow-config-change`"
    )
}

/// Bring the checkout up to the commit just promoted onto `target_branch`, when that branch is
/// what is checked out now. A file edited in the meantime is never overwritten.
fn sync_checkout(
    git: &dyn GitPlumbing,
    plan: &PromotePlan,
    tree_sha: &str,
    target_branch: &str,
    was_checked_out: bool,
    ignore_case: bool,
) -> Result<()> {
    // Read again: after a `git switch` during the promote this is another branch's checkout.
    if !ancestry::same_branch(&git.current_branch()?, target_branch, ignore_case) {
        return Ok(());
    }
    match &plan.branch_tip {
        Some(_) => git.sync_head_worktree_from(&plan.target_tree, tree_sha),
        // An unborn checked-out branch had no tree to move from.
        None if was_checked_out => git.sync_head_worktree(tree_sha),
        None => Err(RlyError::Runtime(
            "the new branch was checked out while promoting".to_string(),
        )),
    }
}

/// Promoted branches holding work that `parent` does not have, as `(branch, promoted commit)`.
/// A promoted commit that is no longer on its branch does not count.
pub(crate) fn branches_missing_from(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    parent: &str,
) -> Result<Vec<(String, String)>> {
    let root = git.repo_root();
    let mut missing = Vec::new();
    for (branch, promoted) in load_promoted_branches(store)? {
        let Some(tip) = git.resolve_ref(&format!("refs/heads/{branch}"))? else {
            continue;
        };
        if ancestry::is_ancestor(root, &promoted, &tip)?
            && !ancestry::is_ancestor(root, &promoted, parent)?
        {
            missing.push((branch, promoted));
        }
    }
    Ok(missing)
}

/// Tree of `parent` with `commits` merged into it, `None` when they conflict.
fn tree_with(git: &dyn GitPlumbing, parent: &str, commits: &[&str]) -> Result<Option<String>> {
    let mut head = parent.to_string();
    let mut tree = None;
    for commit in commits {
        let Some(merged) = ancestry::merge_commits(git.repo_root(), &head, commit)? else {
            return Ok(None);
        };
        // Unreferenced commit, so the next one merges over a real merge base.
        head = git.commit_tree(&merged, &[head, commit.to_string()], "relay: diagnosis")?;
        tree = Some(merged);
    }
    Ok(tree)
}

/// The promoted branches whose absence from the target is why this promote is refused, or empty.
///
/// A conflicting change needs them when it applies cleanly once they are merged in. For a clean
/// one they are the reason when they are all the target lacks of what it was verified on.
fn missing_dependency(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    plan: &PromotePlan,
) -> Result<Vec<String>> {
    if !plan.moved {
        return Ok(Vec::new());
    }
    let missing = branches_missing_from(store, git, &plan.parent_commit)?;
    let supplies_it = |commits: &[&str]| -> Result<bool> {
        let Some(tree) = tree_with(git, &plan.parent_commit, commits)? else {
            return Ok(false);
        };
        match (&plan.tree, &plan.delta) {
            (MergeTreeOutcome::Clean { .. }, _) => Ok(plan.shadow_base.as_ref() == Some(&tree)),
            (MergeTreeOutcome::Conflict { .. }, Some((base, work))) => Ok(matches!(
                git.merge_trees_in_memory(base, &tree, work)?,
                MergeTreeOutcome::Clean { .. }
            )),
            (MergeTreeOutcome::Conflict { .. }, None) => Ok(false),
        }
    };
    // One branch if one is enough, otherwise all of them together.
    for (branch, promoted) in &missing {
        if supplies_it(&[promoted])? {
            return Ok(vec![branch.clone()]);
        }
    }
    let all: Vec<&str> = missing
        .iter()
        .map(|(_, promoted)| promoted.as_str())
        .collect();
    if all.len() > 1 && supplies_it(&all)? {
        return Ok(missing.into_iter().map(|(branch, _)| branch).collect());
    }
    Ok(Vec::new())
}

/// The promoted branches that the target lacks and that shadow-main was built with. While they
/// stay unmerged, new work is verified together with theirs, so that each promote to the target
/// is refused once more (`KNOWN-LIMITS.md` 2.4).
fn unmerged_in_shadow_base(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    plan: &PromotePlan,
) -> Result<Vec<String>> {
    let (true, Some(_), Some(shadow_base)) = (plan.moved, &plan.branch_tip, &plan.shadow_base)
    else {
        return Ok(Vec::new());
    };
    let root = git.repo_root();
    let mut unmerged = Vec::new();
    for (branch, promoted) in branches_missing_from(store, git, &plan.parent_commit)? {
        let Some(from) = ancestry::merge_base(root, &plan.parent_commit, &promoted)? else {
            continue;
        };
        let (Some(from), Some(theirs)) = (
            ancestry::commit_tree_sha(root, &from)?,
            ancestry::commit_tree_sha(root, &promoted)?,
        ) else {
            continue;
        };
        if from != theirs && sync::already_has(git, &from, shadow_base, &theirs)? {
            unmerged.push(branch);
        }
    }
    Ok(unmerged)
}

/// The promote that was refused.
struct Refusal<'a> {
    target: &'a str,
    current_branch: &'a str,
    workspace_id: Option<&'a str>,
}

impl Refusal<'_> {
    /// What to add where the refusal will be back for as long as `branches` are unmerged.
    fn rounds_come_back(&self, branches: &[String]) -> String {
        if branches.is_empty() {
            return String::new();
        }
        let target = self.target;
        let names: Vec<String> = branches.iter().map(|b| format!("`{b}`")).collect();
        let merges: Vec<String> = branches
            .iter()
            .map(|b| format!("`git merge {b}`"))
            .collect();
        let switch = if target == self.current_branch {
            String::new()
        } else {
            format!("`git switch {target}`, ")
        };
        format!(
            ". The work promoted to {} is not in `{target}`, and new checkpoints are verified \
             with it, so this comes back until it is merged: {switch}{} ends it",
            names.join(" and "),
            merges.join(", ")
        )
    }

    /// The target lacks the work of `branches`. A conflict shows that the change needs it; a
    /// clean merge only shows that it was verified together with it.
    fn missing_branches_message(&self, plan: &PromotePlan, branches: &[String]) -> String {
        let target = self.target;
        let only = self
            .workspace_id
            .map_or(String::new(), |ws| format!(" --ws {ws}"));
        // A branch that does not exist yet would start at `HEAD`, so that is where to merge.
        let into = match plan.branch_tip {
            Some(_) => target,
            None => self.current_branch,
        };
        let switch = if into == self.current_branch {
            String::new()
        } else {
            format!("`git switch {into}`, ")
        };
        let names = branches
            .iter()
            .map(|b| format!("`{b}`"))
            .collect::<Vec<_>>()
            .join(" and ");
        let merges = branches
            .iter()
            .map(|b| format!("`git merge {b}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let them = if branches.len() == 1 { "it" } else { "them" };
        let merge = format!("merge {them} into `{into}` first ({switch}{merges})");
        let instead = match branches {
            [branch] => {
                format!(" Or promote to `{branch}` instead: `rly promote --branch {branch}{only}`")
            }
            _ => String::new(),
        };
        match &plan.tree {
            MergeTreeOutcome::Conflict { conflicts, .. } => format!(
                "this work depends on work promoted to {names}, which `{target}` does not have \
                 (without it these conflict: {}). Nothing was changed. Next: {merge}, then run \
                 `rly promote --branch {target}{only}` again (after `rly gate run` if it asks for \
                 one).{instead}",
                conflicting_files(conflicts)
            ),
            MergeTreeOutcome::Clean { .. } => format!(
                "`{target}` does not have the work promoted to {names}, which the Shadow Gate \
                 verified this work on top of, so it has not verified it on what `{target}` holds. \
                 Nothing was changed. {}. If it fails there, it needs that work: {merge}.{instead}",
                next_step(target, self.workspace_id)
            ),
        }
    }
}

fn conflicting_files(conflicts: &[ConflictDetail]) -> String {
    let files: Vec<&str> = conflicts.iter().map(|c| c.file_path.as_str()).collect();
    files.join(", ")
}

/// What to do after a refused promote that a gate run can re-verify.
fn next_step(target: &str, workspace_id: Option<&str>) -> String {
    let only = workspace_id.map_or(String::new(), |ws| format!(" --ws {ws}"));
    format!(
        "Next: run `rly gate run` to re-verify against `{target}`, then `rly promote --branch {target}{only}` again"
    )
}

fn raced_message(target: &str, workspace_id: Option<&str>) -> String {
    format!(
        "target branch `{target}` moved while promoting. Nothing was changed. {}",
        next_step(target, workspace_id)
    )
}

/// The command of a green run on exactly `tree_sha`, when no such run was of `command`: the
/// verification command was changed since.
fn other_command(store: &dyn StateStore, tree_sha: &str, command: &str) -> Result<Option<String>> {
    let runs = store.list_verification_runs(None)?;
    let green = |run: &&rly_core::VerificationRunRecord| {
        run.report.exit_code == 0 && run.merged_tree_sha.as_deref() == Some(tree_sha)
    };
    let mut on_tree = runs.iter().filter(green);
    if on_tree
        .clone()
        .any(|run| run.report.command.trim() == command.trim())
    {
        return Ok(None);
    }
    Ok(on_tree.next_back().map(|run| run.report.command.clone()))
}

fn unverified_message(
    plan: &PromotePlan,
    target: &str,
    workspace_id: Option<&str>,
    verified_with: Option<String>,
) -> String {
    let why = if let Some(old) = verified_with {
        let old = match one_line(&old) {
            old if old.trim().is_empty() => "no verification command".to_string(),
            old => format!("`{old}`"),
        };
        format!(
            "the Shadow Gate verified this tree with {old}, and the verification command in \
             relay.toml is another one now"
        )
    } else if plan.moved && plan.branch_tip.is_none() {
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
        "{why}. Nothing was changed. {}",
        next_step(target, workspace_id)
    )
}

fn conflict_message(
    plan: &PromotePlan,
    target: &str,
    current_branch: &str,
    conflicts: &[ConflictDetail],
    raw_output: &str,
) -> String {
    let files = conflicting_files(conflicts);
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

/// The commits that the last idle sync of shadow-main made or kept, each under the two commits
/// it merges (`"<base> <promoted>"`). Nothing depends on the list: unreadable is empty.
pub(crate) fn load_shadow_base_commits(store: &dyn StateStore) -> BTreeMap<String, String> {
    let raw = store.get_meta(SHADOW_BASE_COMMITS_META_KEY).ok().flatten();
    raw.and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub(crate) fn save_shadow_base_commits(
    store: &dyn StateStore,
    commits: &BTreeMap<String, String>,
) -> Result<()> {
    let json = serde_json::to_string(commits)?;
    store.set_meta(SHADOW_BASE_COMMITS_META_KEY, &json)
}

/// Whether the checked-out branch has the change of a promoted commit as commits of its own, by
/// the two commits asked about (`"<head> <promoted>"`). The answer never changes for a pair, and
/// asking Git reads the history since their merge base. Unreadable is empty.
const SHADOW_BASE_APPLIED_META_KEY: &str = "shadow_base_applied";

pub(crate) fn load_shadow_base_applied(store: &dyn StateStore) -> BTreeMap<String, bool> {
    let raw = store.get_meta(SHADOW_BASE_APPLIED_META_KEY).ok().flatten();
    raw.and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub(crate) fn save_shadow_base_applied(
    store: &dyn StateStore,
    applied: &BTreeMap<String, bool>,
) -> Result<()> {
    let json = serde_json::to_string(applied)?;
    store.set_meta(SHADOW_BASE_APPLIED_META_KEY, &json)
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

/// The branch a promote goes to when the request names none: `[git] default_branch`, else the
/// checked-out branch. Short name, without `refs/heads/`.
pub fn default_promote_branch(config: &RelayConfig, current_branch: &str) -> String {
    let configured = non_blank(config.git.default_branch.as_deref());
    short_branch_name(configured.unwrap_or(current_branch))
}

fn determine_target_branch(
    req: &PromoteRequest,
    config: &RelayConfig,
    current_branch: &str,
) -> String {
    non_blank(req.target_branch.as_deref()).map_or_else(
        || default_promote_branch(config, current_branch),
        short_branch_name,
    )
}

fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn short_branch_name(name: &str) -> String {
    name.strip_prefix("refs/heads/").unwrap_or(name).to_string()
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
) -> Result<(MergeTreeOutcome, Option<(String, String)>)> {
    let latest = candidates
        .last()
        .expect("candidates is non-empty when resolving promote tree");
    let clean = |tree_sha: String| Ok((MergeTreeOutcome::Clean { tree_sha }, None));
    let merged = |base: &str, work: &str| {
        let outcome = git.merge_trees_in_memory(base, target_base_tree, work)?;
        Ok((outcome, Some((base.to_string(), work.to_string()))))
    };

    if is_full_shadow_promote {
        let Some(shadow_tree) = git.resolve_ref(SHADOW_MAIN_REF)? else {
            return clean(latest.git_tree_sha.clone());
        };
        // When the target is not what shadow-main was built on (work promoted to another
        // branch, or commits made since), committing the shadow tree would carry that other
        // work over or revert those commits, so only the verified delta applies.
        return match shadow_base {
            Some(base) if base != target_base_tree => merged(base, &shadow_tree),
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

    merged(&ws_base_tree, &latest.git_tree_sha)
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

/// The tree that a selective promote measures the workspace's work against: its last promoted
/// state, else the tree it was made from. With a `rly ws sync` since then, that has what the
/// sync brought in.
fn find_workspace_promoted_base(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    latest: &StateNode,
    promoted_set: &HashSet<String>,
) -> Result<String> {
    sync::base_of(store, git, latest, |node| {
        node.verification.is_integrated() && promoted_set.contains(&node.id)
    })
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
    // The tree that is committed has a green run of the configured command, or it would not be
    // promoted; the states' own runs can be of an older one.
    let verified_by = if !config.verification.command.trim().is_empty() {
        format!("shadow-gate ({})", config.verification.command.trim())
    } else if !report_commands.is_empty() {
        format!("shadow-gate ({report_commands})")
    } else {
        "shadow-gate".to_string()
    };

    let relay_states = candidates
        .iter()
        .map(|n| n.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    // Agents have a say in these values, and none may start a line, or a trailer, of its own.
    let values = [
        agent_ids,
        agent_clis,
        team_blueprint,
        verified_by,
        relay_states,
    ];
    TRAILER_KEYS
        .iter()
        .zip(values)
        .map(|(key, value)| (key.to_string(), one_line(&value)))
        .collect()
}

/// The trailers of a promote commit, in their order.
const TRAILER_KEYS: [&str; 5] = [
    "Agent-Id",
    "Agent-Cli",
    "Team-Blueprint",
    "Verified-By",
    "Relay-State",
];

/// `body` with every line that starts like one of Relay's trailers indented, so that it cannot
/// pass for one: the body is what an agent wrote as its intent. Anything that a reader may show
/// as the start of a line counts as one.
fn indent_trailer_lines(body: &str) -> String {
    let body = body
        .replace("\r\n", "\n")
        .replace(['\r', '\u{2028}', '\u{2029}'], "\n");
    let is_trailer = |line: &str| {
        TRAILER_KEYS.iter().any(|key| {
            let Some(start) = line.get(..key.len()) else {
                return false;
            };
            start.eq_ignore_ascii_case(key) && line[key.len()..].trim_start().starts_with(':')
        })
    };
    let lines = body.split('\n').map(|line| match is_trailer(line) {
        true => format!("    {line}"),
        false => line.to_string(),
    });
    lines.collect::<Vec<_>>().join("\n")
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

    let body = indent_trailer_lines(&body);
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

#[cfg(test)]
mod config_change_tests {
    use super::*;

    #[test]
    fn a_file_name_a_shell_would_read_is_not_put_in_the_command() {
        let paths = |name: &str| vec![name.to_string()];
        assert_eq!(
            review_command(&paths(".relay/teams/a-1_b.toml"), "old", "new"),
            "git diff old new -- \".relay/teams/a-1_b.toml\""
        );
        for name in ["$(x)", "a b", "a\"b", "a'b", "%X%", "a;b", "a`b", "a\nb"] {
            let path = format!(".relay/teams/{name}.toml");
            let command = review_command(&paths(&path), "old", "new");
            assert!(!command.contains(name), "{command}");
            assert!(command.contains("\":(icase).relay\""), "{command}");
        }
        let message = config_change_message(&paths("relay.toml\r.relay/x"), "o", "n", "main", None);
        assert!(!message.contains(char::is_control), "{message:?}");
    }

    #[test]
    fn a_link_is_followed_only_as_far_as_the_repository_goes() {
        let follow = |root: &str, links: &[(&str, &str)], link: &str| {
            let target_of = |path: &str| -> Result<Option<String>> {
                let found = links.iter().find(|(from, _)| *from == path);
                Ok(found.map(|(_, to)| to.to_string()))
            };
            follow_link(Path::new(root), link, &target_of).unwrap()
        };
        let one = |root: &str, target: &str| follow(root, &[("a/link", target)], "a/link");
        let none: [&str; 0] = [];

        assert_eq!(one("/repo", "../c"), ["c"]);
        assert_eq!(one("/repo", "./d/../e"), ["a/e"]);
        assert_eq!(one("/repo", ".."), [""]);
        assert_eq!(one("/repo", "../../x"), none);
        assert_eq!(one("/repo", "/etc/x"), none);
        assert_eq!(one("/repo", "/repository/x"), none);
        assert_eq!(one("/repo", "/repo/conf/x"), ["conf/x"]);
        assert_eq!(one(r"\\?\C:\Repo", r"c:\repo\Conf"), ["conf"]);

        // A folder on the way that is a link is passed, and counts.
        let through = [("a/link", "../dir/file"), ("dir", "real")];
        assert_eq!(follow("/repo", &through, "a/link"), ["dir", "real/file"]);
        // A loop ends.
        let looped = [("a", "b"), ("b", "a")];
        assert!(follow("/repo", &looped, "a").len() <= MAX_LINK_HOPS + 1);
    }

    #[test]
    fn a_refusal_names_ten_paths_and_counts_the_rest() {
        let paths: Vec<String> = (10..22).map(|n| format!(".relay/teams/{n}.toml")).collect();
        let message = config_change_message(&paths, "old", "new", "main", Some("ws-1"));
        assert!(
            message.starts_with(".relay/teams/10.toml, .relay/teams/11.toml, "),
            "{message}"
        );
        assert!(
            message.contains(".relay/teams/19.toml and 2 more. Nothing was changed."),
            "{message}"
        );
        assert!(!message.contains("20.toml"), "{message}");
        assert!(
            message.contains("`rly promote --branch main --ws ws-1 --allow-config-change`"),
            "{message}"
        );
    }
}
