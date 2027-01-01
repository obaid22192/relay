//! `rly ws sync`: bring the commits of a branch into a workspace (`KNOWN-LIMITS.md` 2.5), and
//! what that makes of the tree a later state's work is measured against.
//!
//! The workspace's base moves with a sync, but not every state of the workspace has the synced
//! commits: a rewind can go back to before the sync. So each sync is recorded under the state it
//! made, and the base of a state is found by walking its own history ([`lineage`]).

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::Path;

use rly_core::{
    new_ulid, now_ms, AgentMessage, ChangedEntry, GitPlumbing, MergeTreeOutcome, RelayConfig,
    Result, RlyError, StateNode, StateStore, VerificationState, WorkspaceRecord,
    WorkspaceSyncRequest, WorkspaceSyncResponse, NODES_REF_PREFIX,
};
use serde::{Deserialize, Serialize};

use crate::{ancestry, promote, GATE_EVENTS_CHANNEL, SHADOW_GATE_AGENT};

/// Store metadata, followed by the id of the state a sync made: its [`SyncRecord`].
const SYNC_META_PREFIX: &str = "workspace_sync:";

/// Store metadata, followed by a workspace id: the base it had before its first sync.
const FIRST_BASE_META_PREFIX: &str = "workspace_sync_first_base:";

#[derive(Serialize, Deserialize)]
struct SyncRecord {
    /// The tree the workspace's work was measured against until this sync.
    before: String,
    /// The tree of the branch that was brought in.
    onto: String,
    /// The workspace's tree before and after.
    head: String,
    merged: String,
    /// The files that got conflict markers, or kept one side.
    conflicts: Vec<String>,
}

/// The syncs in a stretch of a state's history.
pub(crate) struct Synced {
    /// The base before the oldest of them.
    pub(crate) before: String,
    /// The branch tree of the newest.
    pub(crate) onto: String,
}

impl Synced {
    /// `tree` has what these syncs brought in: bringing it in again changes nothing.
    pub(crate) fn is_in(&self, git: &dyn GitPlumbing, tree: &str) -> Result<bool> {
        already_has(git, &self.before, tree, &self.onto)
    }

    /// `tree`, a state from before these syncs, with what they brought in. Where the two
    /// conflict, the branch's tree: the resolution is part of the work that came after.
    pub(crate) fn brought_up(&self, git: &dyn GitPlumbing, tree: &str) -> Result<String> {
        Ok(
            match git.merge_trees_in_memory(&self.before, tree, &self.onto)? {
                MergeTreeOutcome::Clean { tree_sha } => tree_sha,
                MergeTreeOutcome::Conflict { .. } => self.onto.clone(),
            },
        )
    }
}

/// `tree` has the change from `base` to `theirs` already: merging it in leaves `tree` as it is.
pub(crate) fn already_has(
    git: &dyn GitPlumbing,
    base: &str,
    tree: &str,
    theirs: &str,
) -> Result<bool> {
    Ok(matches!(
        git.merge_trees_in_memory(base, tree, theirs)?,
        MergeTreeOutcome::Clean { tree_sha } if tree_sha == tree
    ))
}

/// Walk from `latest` back through the states of its workspace, as far as the first ones that
/// `is_base` accepts. Returns the newest of those, and the syncs that `latest` has since then.
pub(crate) fn lineage(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    latest: &StateNode,
    is_base: impl Fn(&StateNode) -> bool,
) -> Result<(Option<StateNode>, Option<Synced>)> {
    let mut visited = HashSet::from([latest.id.clone()]);
    let mut queue = VecDeque::from([latest.clone()]);
    let mut best: Option<StateNode> = None;
    let mut synced: Option<Synced> = None;
    // Nearest first, so the first sync met is the newest.
    while let Some(node) = queue.pop_front() {
        if let Some(record) = record_of(store, &node.id)? {
            if has_sync(git, &record, &latest.git_tree_sha)? {
                match &mut synced {
                    Some(synced) => synced.before = record.before,
                    None => {
                        synced = Some(Synced {
                            before: record.before,
                            onto: record.onto,
                        });
                    }
                }
            }
        }
        for parent_id in &node.parents {
            if !visited.insert(parent_id.clone()) {
                continue;
            }
            let Some(parent) = store.get_state_node(parent_id)? else {
                continue;
            };
            if parent.workspace_id != latest.workspace_id {
                continue;
            }
            if !is_base(&parent) {
                queue.push_back(parent);
                continue;
            }
            let newer = best.as_ref().is_none_or(|best| {
                (parent.timestamp_ms, &parent.id) > (best.timestamp_ms, &best.id)
            });
            if newer {
                best = Some(parent);
            }
        }
    }
    Ok((best, synced))
}

/// The tree that the work of `latest` after the newest state `is_base` accepts is measured
/// against: that state's tree, else the tree the workspace was made from; with a sync since then,
/// that has what the sync brought in.
pub(crate) fn base_of(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    latest: &StateNode,
    is_base: impl Fn(&StateNode) -> bool,
) -> Result<String> {
    let (best, synced) = lineage(store, git, latest, is_base)?;
    match (best, synced) {
        (Some(best), Some(synced)) => synced.brought_up(git, &best.git_tree_sha),
        (Some(best), None) => Ok(best.git_tree_sha),
        (None, Some(synced)) => Ok(synced.onto),
        (None, None) => first_base(store, git, &latest.workspace_id),
    }
}

/// The tree that the un-integrated work of the workspace's head is measured against, syncs
/// included. With an integrated head that is the head's own tree: nothing is waiting.
pub fn pending_base_tree(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    ws: &WorkspaceRecord,
) -> Result<String> {
    let head = match &ws.head_state_id {
        Some(id) => store.get_state_node(id)?,
        None => None,
    };
    match head {
        Some(head) if head.verification.is_integrated() => Ok(head.git_tree_sha),
        Some(head) => base_of(store, git, &head, |node| node.verification.is_integrated()),
        None => first_base(store, git, &ws.id),
    }
}

fn record_of(store: &dyn StateStore, state_id: &str) -> Result<Option<SyncRecord>> {
    let raw = store.get_meta(&format!("{SYNC_META_PREFIX}{state_id}"))?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

/// Whether `tree`, of a state recorded after the sync, really builds on it. A checkpoint that
/// was being taken while the sync ran is recorded after it and holds the files from before:
/// everywhere the sync wrote, it has what was there. Measured against the synced base, such a
/// state would take the branch's commits back out.
///
/// A conflicting file says nothing here: having it as it was is also how "keep mine" looks.
/// Where the sync wrote no other file, every state counts as built on it.
fn has_sync(git: &dyn GitPlumbing, record: &SyncRecord, tree: &str) -> Result<bool> {
    if tree == record.merged {
        return Ok(true);
    }
    let written: HashSet<String> = git
        .changed_entries(&record.head, &record.merged)?
        .into_iter()
        .map(|entry| entry.path)
        .filter(|path| !record.conflicts.contains(path))
        .collect();
    if written.is_empty() {
        return Ok(true);
    }
    Ok(git
        .changed_entries(&record.head, tree)?
        .iter()
        .any(|entry| written.contains(&entry.path)))
}

/// The base of a state of `workspace_id` that no state and no sync of its history gives one:
/// the tree the workspace was made from.
pub(crate) fn first_base(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    workspace_id: &str,
) -> Result<String> {
    if let Some(base) = store.get_meta(&format!("{FIRST_BASE_META_PREFIX}{workspace_id}"))? {
        return Ok(base);
    }
    match store.get_workspace(workspace_id)? {
        Some(ws) if !ws.base_tree_sha.trim().is_empty() => Ok(ws.base_tree_sha),
        _ => git.head_tree_sha(),
    }
}

/// Bring the commits of a branch into a workspace: a three-way merge of the workspace's base,
/// the branch and the workspace's head state, written into the workspace and recorded as a new
/// checkpoint that is **not** queued for the gate. Conflicting files get conflict markers and are
/// named in the response.
///
/// Refused, with the workspace untouched, while it has edits that no checkpoint holds. The
/// caller holds whatever lock keeps other checkpoints and rewinds of the workspace out.
///
/// Nothing keeps an editor out. A file that is edited after the look for edits and before the
/// write of it is overwritten; what differs from the written tree afterwards is in the
/// checkpoint, and is said (`#gate-events`, the agent, the state's intent).
pub fn sync_workspace(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    config: &RelayConfig,
    req: &WorkspaceSyncRequest,
) -> Result<WorkspaceSyncResponse> {
    let ws = store
        .get_workspace(&req.workspace)?
        .ok_or_else(|| RlyError::WorkspaceNotFound(req.workspace.clone()))?;
    let (onto_branch, onto_commit, onto_tree) = onto(git, config, req.onto.as_deref())?;

    let head = match &ws.head_state_id {
        Some(id) => Some(
            store
                .get_state_node(id)?
                .ok_or_else(|| RlyError::StateNodeNotFound(id.clone()))?,
        ),
        None => None,
    };
    let head_tree = match &head {
        Some(node) => node.git_tree_sha.clone(),
        None => first_base(store, git, &ws.id)?,
    };
    let (before, base) = merge_base_for(store, git, &ws, head.as_ref(), &onto_tree)?;
    let (merged, conflict_files) = git.merge_trees_with_markers(&base, &head_tree, &onto_tree)?;

    let mut response = WorkspaceSyncResponse {
        workspace_id: ws.id.clone(),
        workspace_name: ws.name.clone(),
        onto_branch,
        onto_commit,
        up_to_date: merged == head_tree && conflict_files.is_empty(),
        state_id: None,
        conflict_files,
    };
    if response.up_to_date {
        return Ok(response);
    }

    refuse_what_no_checkpoint_holds(git, &ws, &head_tree, &merged)?;
    let head_now = store.get_workspace(&ws.id)?.and_then(|ws| ws.head_state_id);
    if head_now != ws.head_state_id {
        return Err(RlyError::InvalidArgument(format!(
            "a checkpoint of workspace `{}` was recorded while syncing. Nothing was changed. \
             Next: run the sync again",
            ws.name
        )));
    }

    git.rewind_tree(&ws.id, &ws.path, &merged)?;
    let state_id = new_ulid();
    let tree = git.checkpoint_tree(&ws.id, &ws.path, &state_id)?;
    // Edited while it ran, or no longer ignored since the branch's `.gitignore` came in.
    let unwritten = match tree == merged {
        true => None,
        false => names_of(git.changed_entries(&merged, &tree)?),
    };
    let mut intent = intent(&response);
    if let Some(names) = &unwritten {
        intent.push_str(&format!(
            "; also holds changes that the sync did not write: {names}"
        ));
    }
    // Before the state can be seen, and the first base before the workspace's base is moved.
    let first = format!("{FIRST_BASE_META_PREFIX}{}", ws.id);
    if store.get_meta(&first)?.is_none() {
        store.set_meta(&first, &before)?;
    }
    let record = SyncRecord {
        before,
        onto: onto_tree.clone(),
        head: head_tree,
        merged,
        conflicts: response.conflict_files.clone(),
    };
    store.set_meta(
        &format!("{SYNC_META_PREFIX}{state_id}"),
        &serde_json::to_string(&record)?,
    )?;
    store.update_workspace_base(&ws.id, &onto_tree)?;
    let stored = store.append_state_node(&StateNode {
        id: state_id,
        git_tree_sha: tree,
        parents: Vec::new(),
        workspace_id: ws.id.clone(),
        agent_id: ws.agent_id.clone(),
        role: ws.role,
        compute: ws.compute.clone(),
        timestamp_ms: now_ms(),
        intent,
        handoff_id: None,
        ready_for_gate: false,
        touched_symbols: Vec::new(),
        verification: VerificationState::Unverified,
    })?;

    if let Some(names) = unwritten {
        say_unwritten(store, &ws, &stored.id, &names)?;
    }
    // Only a caller without a lock, or another process, gets here.
    if stored.parents.first() != ws.head_state_id.as_ref() {
        return Err(RlyError::InvalidArgument(format!(
            "workspace `{}` was synced (state {}), but state {} was recorded meanwhile and is not \
             part of it. Next: compare the two (`rly log`), and `rly rewind` if the synced files \
             are not the ones you want",
            ws.name,
            stored.id,
            stored.parents.join(", ")
        )));
    }
    response.state_id = Some(stored.id);
    Ok(response)
}

/// The branch to sync from: its name, its commit and that commit's tree.
fn onto(
    git: &dyn GitPlumbing,
    config: &RelayConfig,
    asked: Option<&str>,
) -> Result<(String, String, String)> {
    let current = git.current_branch()?;
    let requested = match asked.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => name.strip_prefix("refs/heads/").unwrap_or(name).to_string(),
        None => promote::default_promote_branch(config, &current),
    };
    if requested == "HEAD" {
        return Err(RlyError::InvalidArgument(
            "there is no branch to sync from: `HEAD` is detached or was named. Nothing was \
             changed. Next: name one with `--onto <branch>`"
                .to_string(),
        ));
    }
    let root = git.repo_root();
    let branch = ancestry::existing_branch_name(root, &requested, ancestry::ignores_case(root)?)?;
    let unknown = || {
        RlyError::InvalidArgument(format!(
            "there is no branch `{branch}`. Nothing was changed"
        ))
    };
    let commit = git
        .resolve_ref(&format!("refs/heads/{branch}"))?
        .ok_or_else(unknown)?;
    let tree = ancestry::commit_tree_sha(root, &commit)?.ok_or_else(unknown)?;
    Ok((branch, commit, tree))
}

/// The base the head state is measured against, and the base to merge from. They differ when
/// the branch has work that was promoted from this history: merged from before it, every line
/// the agent changed again since would conflict with its own earlier version.
fn merge_base_for(
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    ws: &WorkspaceRecord,
    head: Option<&StateNode>,
    onto_tree: &str,
) -> Result<(String, String)> {
    let Some(head) = head else {
        let base = first_base(store, git, &ws.id)?;
        return Ok((base.clone(), base));
    };
    let promoted: HashSet<String> = promote::load_promoted_state_ids(store)?
        .into_iter()
        .collect();
    let is_promoted =
        |node: &StateNode| node.verification.is_integrated() && promoted.contains(&node.id);
    let before = match lineage(store, git, head, |_| false)?.1 {
        Some(synced) => synced.onto,
        None => first_base(store, git, &ws.id)?,
    };
    let last = match is_promoted(head) {
        true => Some(head.clone()),
        false => lineage(store, git, head, is_promoted)?.0,
    };
    let base = match last {
        Some(node) if already_has(git, &before, onto_tree, &node.git_tree_sha)? => {
            node.git_tree_sha
        }
        _ => before.clone(),
    };
    Ok((before, base))
}

/// The workspace is about to be overwritten with `merged`.
fn refuse_what_no_checkpoint_holds(
    git: &dyn GitPlumbing,
    ws: &WorkspaceRecord,
    head_tree: &str,
    merged: &str,
) -> Result<()> {
    // A checkpoint that is only looked at: its ref goes again.
    let probe = new_ulid();
    let now = git.checkpoint_tree(&ws.id, &ws.path, &probe)?;
    git.delete_ref(&format!("{NODES_REF_PREFIX}{probe}"))?;
    let next = format!(
        "Nothing was changed. Next: `rly checkpoint {} -m \"<what changed>\"`, then sync again",
        ws.name
    );
    if now != head_tree {
        return Err(RlyError::DirtyWorkingTree(format!(
            "workspace `{}` has edits that no checkpoint holds. {next}",
            ws.name
        )));
    }
    // A snapshot has no ignored files, and the merge may bring a file where one of them is.
    if let Some(path) = in_the_way(&ws.path, &git.changed_entries(head_tree, merged)?) {
        return Err(RlyError::DirtyWorkingTree(format!(
            "the sync would write over `{path}` in workspace `{}`, which no checkpoint holds (it \
             is ignored or left out). Nothing was changed. Next: move it away, then sync again",
            ws.name
        )));
    }
    Ok(())
}

/// A file of the workspace that writing the added entries of `changes` would destroy, although
/// the tree it was read from does not hold it.
fn in_the_way(workspace: &Path, changes: &[ChangedEntry]) -> Option<String> {
    const NONE: &str = "000000";
    const SUBMODULE: &str = "160000";
    // What the merge itself removes is held by the checkpoint.
    let removed: HashSet<String> = changes
        .iter()
        .filter(|entry| entry.new_mode == NONE)
        .map(|entry| folded(&entry.path))
        .collect();
    let is_file = |path: &str| {
        fs::symlink_metadata(workspace.join(path)).is_ok_and(|meta| !meta.is_dir())
            && !removed.contains(&folded(path))
    };
    changes
        .iter()
        // A submodule that becomes a file is written like an added one.
        .filter(|entry| entry.old_mode == NONE || entry.old_mode == SUBMODULE)
        .filter(|entry| entry.new_mode != NONE)
        .find_map(|entry| {
            let mut above = entry.path.match_indices('/').map(|(end, _)| end);
            if let Some(end) = above.find(|&end| is_file(&entry.path[..end])) {
                return Some(entry.path[..end].to_string());
            }
            // A folder is what a submodule is. A file takes its place with all that is in it.
            match entry.new_mode == SUBMODULE {
                true => is_file(&entry.path).then(|| entry.path.clone()),
                false => lost_at(workspace, &entry.path, &removed),
            }
        })
}

/// The file or link at `path`, or one in the folder there, that is not among `removed`.
fn lost_at(workspace: &Path, path: &str, removed: &HashSet<String>) -> Option<String> {
    let full = workspace.join(path);
    let meta = fs::symlink_metadata(&full).ok()?;
    let lost = || (!removed.contains(&folded(path))).then(|| path.to_string());
    if !meta.is_dir() {
        return lost();
    }
    // A folder that cannot be listed may hold anything.
    let Ok(entries) = fs::read_dir(&full) else {
        return lost();
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return lost();
        };
        let below = format!("{path}/{}", entry.file_name().to_string_lossy());
        if let Some(found) = lost_at(workspace, &below, removed) {
            return Some(found);
        }
    }
    None
}

/// `path` as the file system compares it: where case does not count, a rename of `A` to `a`
/// must not take the old file for one that stays.
fn folded(path: &str) -> String {
    match cfg!(any(windows, target_os = "macos")) {
        true => path.to_lowercase(),
        false => path.to_string(),
    }
}

/// The paths of `changes`, as a line names them: `None` for none.
fn names_of(changes: Vec<ChangedEntry>) -> Option<String> {
    const SHOWN: usize = 20;
    let paths: Vec<&str> = changes.iter().map(|entry| entry.path.as_str()).collect();
    let mut names = promote::one_line(&paths[..paths.len().min(SHOWN)].join(", "));
    if paths.len() > SHOWN {
        names.push_str(&format!(" and {} more", paths.len() - SHOWN));
    }
    (!paths.is_empty()).then_some(names)
}

/// Tell the agent and `#gate-events` that somebody was at work in the workspace as it synced.
fn say_unwritten(
    store: &dyn StateStore,
    ws: &WorkspaceRecord,
    state_id: &str,
    names: &str,
) -> Result<()> {
    let body = format!(
        "The sync of workspace `{}` recorded changes that it did not write, in its checkpoint \
         {state_id}: {names}. Files were edited while it ran, or are no longer ignored. An edit \
         made just before the sync wrote the same file is overwritten: check your last changes.",
        ws.name
    );
    let direct = format!("dm:{}", ws.agent_id);
    for channel in [direct.as_str(), GATE_EVENTS_CHANNEL] {
        store.insert_message(&AgentMessage {
            id: new_ulid(),
            channel: channel.to_string(),
            from_agent: SHADOW_GATE_AGENT.to_string(),
            state_node_id: state_id.to_string(),
            pinned: false,
            body: body.clone(),
            timestamp_ms: now_ms(),
        })?;
    }
    Ok(())
}

fn intent(response: &WorkspaceSyncResponse) -> String {
    let commit: String = response.onto_commit.chars().take(10).collect();
    let mut intent = format!("sync: brought in `{}` at {commit}", response.onto_branch);
    if !response.conflict_files.is_empty() {
        intent.push_str(&format!(
            "; conflicts to resolve in {}",
            promote::one_line(&response.conflict_files.join(", "))
        ));
    }
    intent
}
