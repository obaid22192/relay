//! Tier-1 soft-lease service: turns workspace file changes (REST/RPC touches, `rly hook
//! post-edit`, and the `notify` watcher) into `SemanticLease`s and pushes de-duplicated
//! `SEMANTIC ALERT`s to every agent whose in-flight work is coupled to the change.
//!
//! Everything in this module is synchronous (SQLite, `git cat-file`, Tree-sitter); async callers
//! go through [`DaemonState::blocking`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use rly_core::workspace::to_fs_path;
use rly_core::{
    new_ulid, normalize_rel_path, now_ms, rel_path_under, AgentMessage, AlertsQuery, DaemonEvent,
    HookPreEditRequest, LeaseCollision, LeaseReleaseRequest, LeaseReleaseResponse,
    LeaseTouchRequest, LeaseTouchResponse, LeasesQuery, LeasesResponse, Result, RlyError,
    SemanticAlert, SemanticLease, WorkspaceRecord, WorkspaceStatus, CHANNEL_AST_ALERTS,
    DAEMON_NS_RELEASED_FILES, SOFT_LEASE_AGENT,
};
use tracing::{debug, warn};

use crate::bus;
use crate::state::DaemonState;

/// Path components that never carry leases (VCS/Relay internals, build output, dependencies).
const IGNORED_COMPONENTS: &[&str] = &[
    ".git",
    ".relay",
    "target",
    "node_modules",
    ".venv",
    "__pycache__",
];

/// Files above this size are generated artifacts, not hand-edited source.
const MAX_LEASED_FILE_BYTES: u64 = 4 * 1024 * 1024;

const READ_ATTEMPTS: u32 = 4;
const READ_RETRY_DELAY: Duration = Duration::from_millis(25);

/// NTFS stamps files with the coarse system clock (~16ms behind `now_ms()`).
pub(crate) const FILE_CLOCK_SLACK_MS: u64 = 50;

/// `(lease_id, target_agent_id, target_file)`: an alert is delivered once per key.
type AlertKey = (String, String, String);

#[derive(Default)]
struct AlertLog {
    loaded: bool,
    by_key: HashMap<AlertKey, SemanticAlert>,
}

/// Revision of a file, `None` when it does not exist.
type Revision = Option<u64>;

/// Revision each file had when its lease was explicitly released, by `(workspace id, file)`.
/// Watcher passes over that same revision (still queued in the debounce window, or the startup
/// scan of a restarted daemon) must not re-acquire the lease. Mirrored in the store.
type ReleasedFiles = HashMap<(String, String), Revision>;

/// In-memory bookkeeping of the soft-lease service (owned by `DaemonState`).
#[derive(Default)]
pub struct LeaseTracker {
    /// Serializes read-file → compare → replace-leases cycles, so concurrent watcher and REST
    /// touches of one file can neither record stale content nor mint two ids for one lease.
    /// Holds the release marks, so that no release can slip in between checking them and
    /// refreshing the file.
    pub(crate) refresh: Mutex<ReleasedFiles>,
    alerts: Mutex<AlertLog>,
    /// By agent: its process, and the warnings that it has been given before its edits.
    warned: Mutex<HashMap<String, (u32, HashSet<String>)>>,
}

impl LeaseTracker {
    /// Whether the process `pid` of `agent_id` gets `warning` for the first time. A later process
    /// of the agent has read nothing of what this one was told.
    pub(crate) fn is_news(&self, agent_id: &str, pid: u32, warning: String) -> bool {
        let mut warned = lock(&self.warned);
        let (process, warnings) = warned.entry(agent_id.to_string()).or_default();
        if *process != pid {
            (*process, *warnings) = (pid, HashSet::new());
        }
        warnings.insert(warning)
    }
}

/// What makes `collision` another warning than the last one: another lease, or another file.
pub(crate) fn warning_key(collision: &LeaseCollision) -> String {
    format!("{}\n{}", collision.lease.id, collision.target_file)
}

/// Result of checking one prospective edit against other agents' leases.
pub struct EditCheck {
    pub target_agent_id: String,
    /// The edited file, relative to its workspace.
    pub file_path: String,
    pub collisions: Vec<LeaseCollision>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Whether any component of the workspace-relative path `rel` is excluded from leasing.
pub fn is_ignored_path(rel: &str) -> bool {
    rel.split('/').any(|part| {
        IGNORED_COMPONENTS.iter().any(|ignored| {
            if cfg!(windows) {
                part.eq_ignore_ascii_case(ignored)
            } else {
                part == *ignored
            }
        })
    })
}

/// Absolute directory of `ws`.
pub fn workspace_root(state: &DaemonState, ws: &WorkspaceRecord) -> PathBuf {
    if ws.path.is_absolute() {
        ws.path.clone()
    } else {
        state.repo_root.join(&ws.path)
    }
}

/// Canonical lease path of `raw` (absolute or workspace-relative) inside `root`, or `None` when
/// it points outside the workspace.
pub fn workspace_relative(root: &Path, raw: &str) -> Option<String> {
    let path = Path::new(raw.trim());
    let rel = rel_path_under(root, path).or_else(|| {
        // Same directory spelled differently (8.3 short names, symlinked temp dirs, ...).
        let canonical_root = fs::canonicalize(root).ok()?;
        rel_path_under(&canonical_root, path)
            .or_else(|| rel_path_under(&canonical_root, &canonicalize_existing(path)))
    })?;
    clean_relative(&rel)
}

/// Canonicalize the longest existing prefix of `path`, keeping the not-yet-existing tail.
fn canonicalize_existing(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => canonicalize_existing(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// Resolve `.`/`..` lexically; `None` for empty, rooted, or escaping paths.
fn clean_relative(rel: &str) -> Option<String> {
    if rel.starts_with('/') || (cfg!(windows) && rel.contains(':')) {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn require_workspace(state: &DaemonState, id_or_name: &str) -> Result<WorkspaceRecord> {
    let id = id_or_name.trim();
    state
        .store
        .get_workspace(id)?
        .ok_or_else(|| RlyError::WorkspaceNotFound(id.to_string()))
}

fn require_relative(root: &Path, raw: &str) -> Result<String> {
    workspace_relative(root, raw).ok_or_else(|| {
        RlyError::InvalidArgument(format!(
            "file path `{}` is not a file inside workspace `{}`",
            raw.trim(),
            root.display()
        ))
    })
}

fn leases_held(
    state: &DaemonState,
    workspace_id: &str,
    rel: Option<&str>,
) -> Result<Vec<SemanticLease>> {
    let mut leases = state.soft_leases.list_leases()?;
    leases.retain(|l| l.workspace_id == workspace_id && rel.is_none_or(|r| l.file_path == r));
    Ok(leases)
}

/// `GET /api/v1/leases`
pub fn list(state: &DaemonState, query: &LeasesQuery) -> Result<LeasesResponse> {
    let mut leases = state.soft_leases.list_leases()?;

    let workspace = match non_blank(query.workspace.as_deref()) {
        Some(name) => {
            let record = state.store.get_workspace(name)?;
            let id = record
                .as_ref()
                .map_or(name, |ws| ws.id.as_str())
                .to_string();
            leases.retain(|l| l.workspace_id == id);
            record
        }
        None => None,
    };
    if let Some(agent) = non_blank(query.agent_id.as_deref()) {
        leases.retain(|l| l.agent_id == agent);
    }
    if let Some(file) = non_blank(query.file_path.as_deref()) {
        let rel = workspace
            .and_then(|ws| workspace_relative(&workspace_root(state, &ws), file))
            .unwrap_or_else(|| normalize_rel_path(file));
        leases.retain(|l| l.file_path == rel);
    }
    Ok(LeasesResponse { leases })
}

/// `GET /api/v1/alerts`
pub fn alerts(state: &DaemonState, query: &AlertsQuery) -> Result<Vec<SemanticAlert>> {
    state.store.list_semantic_alerts(
        non_blank(query.agent_id.as_deref()),
        non_blank(query.since_id.as_deref()),
    )
}

/// `POST /api/v1/leases/touch`: synchronously refresh the leases of one workspace file.
pub fn touch(state: &DaemonState, req: &LeaseTouchRequest) -> Result<LeaseTouchResponse> {
    let ws = require_workspace(state, &req.workspace)?;
    let rel = require_relative(&workspace_root(state, &ws), &req.file_path)?;
    touch_file(state, &ws, &rel)
}

/// `POST /api/v1/leases/release`
pub fn release(state: &DaemonState, req: &LeaseReleaseRequest) -> Result<LeaseReleaseResponse> {
    let ws = require_workspace(state, &req.workspace)?;
    let root = workspace_root(state, &ws);
    let rel = match non_blank(req.file_path.as_deref()) {
        Some(raw) => Some(require_relative(&root, raw)?),
        None => None,
    };

    let mut marks = lock(&state.lease_tracker.refresh);
    let released = release_locked(state, &mut marks, &ws, rel.as_deref())?;
    Ok(LeaseReleaseResponse { released })
}

pub(crate) fn release_locked(
    state: &DaemonState,
    marks: &mut ReleasedFiles,
    ws: &WorkspaceRecord,
    rel: Option<&str>,
) -> Result<usize> {
    let root = workspace_root(state, ws);
    let held = leases_held(state, &ws.id, rel)?;
    let released = match rel {
        Some(rel) => state.store.delete_semantic_leases(&ws.id, Some(rel))?,
        None => state.soft_leases.release_workspace(&ws.id)?,
    };
    for file in lease_files(&held).into_keys() {
        let revision = revision(&root.join(&file));
        save_mark(state, &ws.id, &file, revision);
        marks.insert((ws.id.clone(), file), revision);
    }
    broadcast_released(state, &ws.id, &held);
    Ok(released)
}

/// Release `workspace_id`'s leases after one of its checkpoints was `VERIFIED_INTEGRATED`.
///
/// Files the agent kept editing after that checkpoint are immediately leased again, now measured
/// against the integrated tree.
pub fn release_integrated(state: &DaemonState, workspace_id: &str) -> Result<usize> {
    let _refresh = lock(&state.lease_tracker.refresh);
    let held = leases_held(state, workspace_id, None)?;
    let released = state.soft_leases.release_workspace(workspace_id)?;
    broadcast_released(state, workspace_id, &held);

    if state.config.semantic.enabled {
        for file in lease_files(&held).into_keys() {
            if let Err(err) = refresh_file_leases(state, workspace_id, &file) {
                debug!(workspace_id, file, error = %err, "post-integration lease refresh skipped");
            }
        }
    }
    Ok(released)
}

/// Run `work`, which moves the tree that `workspace` is measured against and writes its files
/// (`rly ws sync`, a rewind). No file is looked at in between: what the branch brings in would pass for the
/// work of the agent, and alert others. Afterwards the leases it holds are measured anew.
pub(crate) fn while_base_moves<T>(
    state: &DaemonState,
    workspace: &str,
    work: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _refresh = lock(&state.lease_tracker.refresh);
    let done = work()?;
    if state.config.semantic.enabled {
        let measured = require_workspace(state, workspace).and_then(|ws| {
            for file in leased_files(state, &ws)? {
                refresh_file_leases(state, &ws.id, &file)?;
            }
            Ok(())
        });
        if let Err(err) = measured {
            warn!(workspace, error = %err, "cannot measure the leases of a synced workspace");
        }
    }
    Ok(done)
}

/// Distinct leased files mapped to the holding agent.
fn lease_files(leases: &[SemanticLease]) -> BTreeMap<String, String> {
    leases
        .iter()
        .map(|l| (l.file_path.clone(), l.agent_id.clone()))
        .collect()
}

fn broadcast_released(state: &DaemonState, workspace_id: &str, held: &[SemanticLease]) {
    for (file_path, agent_id) in lease_files(held) {
        state.broadcast(DaemonEvent::LeaseUpdated {
            workspace_id: workspace_id.to_string(),
            agent_id,
            file_path,
            leases: Vec::new(),
        });
    }
}

/// Single code path behind every lease refresh: recompute the leases `ws` holds on `rel` and push
/// alerts for coupled in-flight work.
///
/// `alerts` in the response covers every collision this change currently causes, including those
/// the watcher already delivered; each is only ever persisted and broadcast once.
pub fn touch_file(
    state: &DaemonState,
    ws: &WorkspaceRecord,
    rel: &str,
) -> Result<LeaseTouchResponse> {
    refresh_and_alert(state, ws, rel, false)
}

fn refresh_and_alert(
    state: &DaemonState,
    ws: &WorkspaceRecord,
    rel: &str,
    keep_released: bool,
) -> Result<LeaseTouchResponse> {
    if !state.config.semantic.enabled || is_ignored_path(rel) {
        return Ok(LeaseTouchResponse {
            leases: Vec::new(),
            alerts: Vec::new(),
        });
    }

    let leases = {
        let mut marks = lock(&state.lease_tracker.refresh);
        let key = (ws.id.clone(), rel.to_string());
        let released = marks.get(&key).copied();
        let current = || revision(&workspace_root(state, ws).join(rel));
        if keep_released && released.is_some_and(|released| released == current()) {
            Vec::new()
        } else {
            let leases = refresh_file_leases(state, &ws.id, rel)?;
            if released.is_some() {
                marks.remove(&key);
                delete_mark(state, &mark_key(&ws.id, rel));
            }
            leases
        }
    };
    let alerts = if leases.is_empty() {
        Vec::new()
    } else {
        push_change_alerts(state, ws, rel, &leases)
    };
    Ok(LeaseTouchResponse { leases, alerts })
}

/// Watcher entry point: `touch_file`, minus directories and files that did not change since their
/// lease was explicitly released.
pub fn touch_observed(state: &DaemonState, ws: &WorkspaceRecord, rel: &str) -> Result<()> {
    if to_fs_path(&workspace_root(state, ws).join(rel)).is_dir() {
        return Ok(());
    }
    refresh_and_alert(state, ws, rel, true).map(|_| ())
}

fn mark_key(workspace_id: &str, rel: &str) -> String {
    format!("{workspace_id}\n{rel}")
}

/// Losing a mark only means that the file may be leased again after a restart.
fn save_mark(state: &DaemonState, workspace_id: &str, rel: &str, revision: Revision) {
    let saved = serde_json::to_string(&revision)
        .map_err(RlyError::from)
        .and_then(|json| {
            let key = mark_key(workspace_id, rel);
            state
                .store
                .put_daemon_state(DAEMON_NS_RELEASED_FILES, &key, &json)
        });
    if let Err(err) = saved {
        warn!(workspace_id, rel, error = %err, "failed to save lease release");
    }
}

fn delete_mark(state: &DaemonState, key: &str) {
    if let Err(err) = state
        .store
        .delete_daemon_state(DAEMON_NS_RELEASED_FILES, Some(key))
    {
        warn!(key, error = %err, "failed to delete lease release");
    }
}

/// Load the explicit releases recorded by previous daemons, dropping those that no longer matter:
/// the workspace is gone, or the file changed since. Must run before the watcher's startup scan.
pub fn restore_released(state: &DaemonState) -> Result<()> {
    let workspaces: HashMap<String, WorkspaceRecord> = state
        .store
        .list_workspaces()?
        .into_iter()
        .filter(|ws| ws.status != WorkspaceStatus::Archived)
        .map(|ws| (ws.id.clone(), ws))
        .collect();

    let mut marks = lock(&state.lease_tracker.refresh);
    for (key, json) in state.store.list_daemon_state(DAEMON_NS_RELEASED_FILES)? {
        let mark = key.split_once('\n').and_then(|(workspace_id, rel)| {
            let ws = workspaces.get(workspace_id)?;
            let released: Revision = serde_json::from_str(&json).ok()?;
            (released == revision(&workspace_root(state, ws).join(rel)))
                .then(|| ((ws.id.clone(), rel.to_string()), released))
        });
        match mark {
            Some((file, released)) => {
                marks.insert(file, released);
            }
            None => delete_mark(state, &key),
        }
    }
    Ok(())
}

/// The file's modification time in nanoseconds, the full precision of NTFS and ext4.
fn revision(path: &Path) -> Revision {
    let modified = modified_at(path)?;
    let since_epoch = modified.duration_since(SystemTime::UNIX_EPOCH);
    Some(since_epoch.map_or(0, |d| d.as_nanos() as u64))
}

pub(crate) fn modified_at(path: &Path) -> Option<SystemTime> {
    fs::metadata(to_fs_path(path)).ok()?.modified().ok()
}

pub(crate) fn epoch_ms(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Must be called with `LeaseTracker::refresh` held.
fn refresh_file_leases(
    state: &DaemonState,
    workspace_id: &str,
    rel: &str,
) -> Result<Vec<SemanticLease>> {
    // Reload: a checkpoint may have moved the workspace head since the caller resolved it.
    let ws = require_workspace(state, workspace_id)?;
    let root = workspace_root(state, &ws);
    if !to_fs_path(&root).is_dir() {
        return Err(RlyError::WorkspaceNotFound(format!(
            "{workspace_id} (directory `{}` is missing)",
            root.display()
        )));
    }

    let before = leases_held(state, &ws.id, Some(rel))?;
    let current = match read_source(&root.join(rel))? {
        SourceText::Text(text) => Some(text),
        SourceText::Absent => None,
        SourceText::TooLarge => {
            debug!(workspace_id, rel, "file too large for soft leases");
            return Ok(before);
        }
    };
    let base = base_source(state, &ws, rel)?;

    let after =
        state
            .soft_leases
            .record_file_change(&ws, rel, base.as_deref(), current.as_deref())?;
    if before != after {
        state.broadcast(DaemonEvent::LeaseUpdated {
            workspace_id: ws.id.clone(),
            agent_id: ws.agent_id.clone(),
            file_path: rel.to_string(),
            leases: after.clone(),
        });
    }
    Ok(after)
}

enum SourceText {
    Text(String),
    Absent,
    TooLarge,
}

fn read_source(path: &Path) -> Result<SourceText> {
    let fs_path = to_fs_path(path);
    let mut attempt = 1;
    loop {
        let read = fs::metadata(&fs_path).and_then(|meta| {
            if meta.is_dir() {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("`{}` is a directory", path.display()),
                ))
            } else if meta.len() > MAX_LEASED_FILE_BYTES {
                Ok(SourceText::TooLarge)
            } else {
                fs::read(&fs_path)
                    .map(|b| SourceText::Text(String::from_utf8_lossy(&b).into_owned()))
            }
        });
        match read {
            Ok(text) => return Ok(text),
            Err(err) => match err.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
                    return Ok(SourceText::Absent)
                }
                io::ErrorKind::InvalidInput => {
                    return Err(RlyError::InvalidArgument(err.to_string()))
                }
                // Windows sharing violation: the editor still holds the file open.
                _ if attempt < READ_ATTEMPTS => {
                    attempt += 1;
                    std::thread::sleep(READ_RETRY_DELAY);
                }
                _ => return Err(err.into()),
            },
        }
    }
}

/// Text of `rel` that `ws`'s un-integrated changes are measured against.
fn base_source(state: &DaemonState, ws: &WorkspaceRecord, rel: &str) -> Result<Option<String>> {
    let tree = pending_base_tree(state, ws)?;
    if let Some(text) = state.git.read_tree_file(&tree, rel)? {
        return Ok(Some(text));
    }
    // `[workspace] copy_ignored` files (e.g. `.env`) are copied from the canonical checkout, not
    // from a tree: an untouched copy is not a change.
    if !state.config.workspace.copy_ignored.is_empty() {
        if let Ok(SourceText::Text(text)) = read_source(&state.repo_root.join(rel)) {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

/// The tree that the un-integrated work of the workspace's head is measured against, by the rule of
/// the Shadow Gate. Without it, the first edit after an integration would lease every symbol that
/// already landed on shadow-main, and a sync or a rewind across one would lease what the branch
/// brought in.
fn pending_base_tree(state: &DaemonState, ws: &WorkspaceRecord) -> Result<String> {
    rly_gate::pending_base_tree(state.store.as_ref(), state.git.as_ref(), ws)
}

/// Files `ws`'s un-integrated changes are measured against.
pub(crate) fn base_files(state: &DaemonState, ws: &WorkspaceRecord) -> Result<BTreeSet<String>> {
    let tree = pending_base_tree(state, ws)?;
    Ok(state.git.list_tracked_files(&tree)?.into_iter().collect())
}

/// Files `ws` currently holds leases on.
pub(crate) fn leased_files(state: &DaemonState, ws: &WorkspaceRecord) -> Result<BTreeSet<String>> {
    let held = leases_held(state, &ws.id, None)?;
    Ok(held.into_iter().map(|l| l.file_path).collect())
}

/// Alert both sides of every collision caused by `ws`'s change to `rel`: agents with coupled
/// in-flight edits, and `ws`'s own agent when it is editing against somebody else's lease.
fn push_change_alerts(
    state: &DaemonState,
    ws: &WorkspaceRecord,
    rel: &str,
    leases: &[SemanticLease],
) -> Vec<SemanticAlert> {
    let mut hits: Vec<(String, LeaseCollision)> = Vec::new();

    let coupled = peers_with_leases(state, ws).and_then(|peers| {
        if peers.is_empty() {
            Ok(Vec::new())
        } else {
            state.soft_leases.coupled_workspaces(ws, rel, &peers)
        }
    });
    match coupled {
        Ok(found) => hits.extend(found.into_iter().map(|(peer, c)| (peer.agent_id, c))),
        Err(err) => warn!(workspace = %ws.id, rel, error = %err, "coupled workspace check failed"),
    }

    let symbols: Vec<String> = leases.iter().map(|l| l.symbol_name.clone()).collect();
    match check_edit(state, ws, &ws.agent_id, rel, &symbols) {
        Ok(found) => hits.extend(found.into_iter().map(|c| (ws.agent_id.clone(), c))),
        Err(err) => warn!(workspace = %ws.id, rel, error = %err, "lease collision check failed"),
    }

    deliver_alerts(state, hits.iter().map(|(target, c)| (target.as_str(), c)))
}

/// Other agents' live workspaces that currently hold at least one lease.
fn peers_with_leases(
    state: &DaemonState,
    ws: &WorkspaceRecord,
) -> Result<Vec<(WorkspaceRecord, PathBuf)>> {
    let holders: BTreeSet<String> = state
        .soft_leases
        .list_leases()?
        .into_iter()
        .map(|l| l.workspace_id)
        .filter(|id| *id != ws.id)
        .collect();
    if holders.is_empty() {
        return Ok(Vec::new());
    }
    Ok(state
        .store
        .list_workspaces()?
        .into_iter()
        .filter(|peer| {
            holders.contains(&peer.id)
                && peer.agent_id != ws.agent_id
                && peer.status != WorkspaceStatus::Archived
        })
        .map(|peer| {
            let root = workspace_root(state, &peer);
            (peer, root)
        })
        .filter(|(_, root)| to_fs_path(root).is_dir())
        .collect())
}

fn check_edit(
    state: &DaemonState,
    ws: &WorkspaceRecord,
    editor_agent_id: &str,
    rel: &str,
    symbols: &[String],
) -> Result<Vec<LeaseCollision>> {
    let root = workspace_root(state, ws);
    let mut collisions = state
        .soft_leases
        .check_edit(editor_agent_id, &root, rel, symbols)?;
    // Leases are recorded under the workspace's registered agent, which can differ from the id
    // the hook reports; a workspace never collides with itself.
    collisions.retain(|c| c.lease.workspace_id != ws.id);
    Ok(collisions)
}

/// Persist + announce each collision once, returning the alert record of every one of them.
fn deliver_alerts<'a>(
    state: &DaemonState,
    hits: impl Iterator<Item = (&'a str, &'a LeaseCollision)>,
) -> Vec<SemanticAlert> {
    hits.filter_map(|(target, collision)| {
        deliver_alert(state, target, collision)
            .inspect_err(|err| warn!(target, error = %err, "failed to record semantic alert"))
            .ok()
    })
    .collect()
}

fn deliver_alert(
    state: &DaemonState,
    target_agent_id: &str,
    collision: &LeaseCollision,
) -> Result<SemanticAlert> {
    let lease = &collision.lease;
    let key = alert_key(&lease.id, target_agent_id, &collision.target_file);

    let alert = {
        let mut log = loaded_alert_log(state)?;
        if let Some(existing) = log.by_key.get(&key) {
            return Ok(existing.clone());
        }
        let alert = SemanticAlert {
            id: new_ulid(),
            kind: collision.kind,
            lease_id: lease.id.clone(),
            holder_agent_id: lease.agent_id.clone(),
            holder_workspace_id: lease.workspace_id.clone(),
            target_agent_id: target_agent_id.to_string(),
            target_file: collision.target_file.clone(),
            lease_file_path: lease.file_path.clone(),
            symbol_name: lease.symbol_name.clone(),
            message: collision.message.clone(),
            timestamp_ms: now_ms(),
        };
        state.store.insert_semantic_alert(&alert)?;
        log.by_key.insert(key, alert.clone());
        alert
    };

    // The bus message shares the alert's id, which is what ties it back to its target agent.
    bus::publish(
        state,
        AgentMessage {
            id: alert.id.clone(),
            channel: CHANNEL_AST_ALERTS.to_string(),
            from_agent: SOFT_LEASE_AGENT.to_string(),
            state_node_id: String::new(),
            pinned: false,
            body: alert.message.clone(),
            timestamp_ms: alert.timestamp_ms,
        },
    )?;
    state.broadcast(DaemonEvent::SemanticAlert {
        alert: alert.clone(),
    });
    Ok(alert)
}

fn alert_key(lease_id: &str, target_agent_id: &str, target_file: &str) -> AlertKey {
    (
        lease_id.to_string(),
        target_agent_id.to_string(),
        target_file.to_string(),
    )
}

/// The alert log, seeded from the store on first use so restarts do not repeat old alerts.
fn loaded_alert_log(state: &DaemonState) -> Result<MutexGuard<'_, AlertLog>> {
    let mut log = lock(&state.lease_tracker.alerts);
    if !log.loaded {
        for alert in state.store.list_semantic_alerts(None, None)? {
            let key = alert_key(&alert.lease_id, &alert.target_agent_id, &alert.target_file);
            log.by_key.insert(key, alert);
        }
        log.loaded = true;
    }
    Ok(log)
}

/// The newest `limit` alerts, oldest first.
pub fn recent_alerts(state: &DaemonState, limit: usize) -> Result<Vec<SemanticAlert>> {
    let log = loaded_alert_log(state)?;
    let mut alerts: Vec<&SemanticAlert> = log.by_key.values().collect();
    alerts.sort_by(|a, b| (a.timestamp_ms, &a.id).cmp(&(b.timestamp_ms, &b.id)));
    let older = alerts.len().saturating_sub(limit);
    Ok(alerts.split_off(older).into_iter().cloned().collect())
}

/// Ids of `#ast-alerts` messages generated by this service.
pub struct AlertMessageIds {
    /// Every generated alert, whoever it was for.
    pub generated: HashSet<String>,
    /// Those delivered to the editing agent about the edited file whose lease is still held.
    pub active_for_edit: HashSet<String>,
}

/// Sort the generated alerts by whether they matter for `agent_id` editing `file_path`: it is
/// either the coupled file or the leased one.
pub fn alert_message_ids(
    state: &DaemonState,
    agent_id: &str,
    file_path: &str,
) -> Result<AlertMessageIds> {
    let held: HashSet<String> = state
        .soft_leases
        .list_leases()?
        .into_iter()
        .map(|l| l.id)
        .collect();
    let log = loaded_alert_log(state)?;
    let mut ids = AlertMessageIds {
        generated: HashSet::with_capacity(log.by_key.len()),
        active_for_edit: HashSet::new(),
    };
    for alert in log.by_key.values() {
        ids.generated.insert(alert.id.clone());
        let about_file = alert.target_file == file_path || alert.lease_file_path == file_path;
        if alert.target_agent_id == agent_id && about_file && held.contains(&alert.lease_id) {
            ids.active_for_edit.insert(alert.id.clone());
        }
    }
    Ok(ids)
}

/// Check a prospective edit reported by `rly hook pre-edit`, delivering an alert per new
/// collision. `None` when the request names no file or no resolvable workspace.
///
/// `workspace_hint` is the workspace the live runtime has on record for the agent.
pub fn check_prospective_edit(
    state: &DaemonState,
    req: &HookPreEditRequest,
    workspace_hint: Option<&str>,
) -> Result<Option<EditCheck>> {
    if !state.config.semantic.enabled {
        return Ok(None);
    }
    let Some(file) = non_blank(req.file_path.as_deref()) else {
        return Ok(None);
    };
    let Some((ws, rel)) = resolve_edit_target(state, req, workspace_hint, file)? else {
        return Ok(None);
    };
    let target_agent_id = non_blank(Some(&req.agent_id))
        .unwrap_or(&ws.agent_id)
        .to_string();

    let collisions = if is_ignored_path(&rel) {
        Vec::new()
    } else {
        check_edit(state, &ws, &target_agent_id, &rel, &req.symbols)?
    };
    deliver_alerts(
        state,
        collisions.iter().map(|c| (target_agent_id.as_str(), c)),
    );
    Ok(Some(EditCheck {
        target_agent_id,
        file_path: rel,
        collisions,
    }))
}

/// Workspace and workspace-relative path of the edit: explicit workspace, then the runtime's
/// record, then the agent's own workspaces (newest first).
fn resolve_edit_target(
    state: &DaemonState,
    req: &HookPreEditRequest,
    workspace_hint: Option<&str>,
    file: &str,
) -> Result<Option<(WorkspaceRecord, String)>> {
    let mut candidates = Vec::new();
    for name in [
        non_blank(req.workspace.as_deref()),
        non_blank(workspace_hint),
    ]
    .into_iter()
    .flatten()
    {
        candidates.extend(state.store.get_workspace(name)?);
    }
    if let Some(agent) = non_blank(Some(&req.agent_id)) {
        let mut owned = state.store.list_workspaces()?;
        owned.retain(|ws| ws.agent_id == agent && ws.status != WorkspaceStatus::Archived);
        owned.sort_by_key(|ws| std::cmp::Reverse(ws.created_at_ms));
        candidates.extend(owned);
    }
    Ok(candidates.into_iter().find_map(|ws| {
        let rel = workspace_relative(&workspace_root(state, &ws), file)?;
        Some((ws, rel))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignored_components_match_whole_segments_only() {
        for ignored in [
            ".git/HEAD",
            "node_modules/x/index.js",
            "crates/a/target/debug/x.rs",
            ".relay/relay.db",
            "pkg/__pycache__/m.pyc",
        ] {
            assert!(is_ignored_path(ignored), "{ignored}");
        }
        for kept in [
            "src/target.rs",
            "src/targets/x.rs",
            ".github/ci.yml",
            "src/a.ts",
        ] {
            assert!(!is_ignored_path(kept), "{kept}");
        }
    }

    #[test]
    fn workspace_relative_rejects_escapes_and_foreign_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("ws-a");
        fs::create_dir_all(root.join("src")).expect("create ws");

        let abs = root.join("src").join("new_file.ts");
        assert_eq!(
            workspace_relative(&root, &abs.to_string_lossy()).as_deref(),
            Some("src/new_file.ts")
        );
        assert_eq!(
            workspace_relative(&root, "./src/../src/a.ts").as_deref(),
            Some("src/a.ts")
        );
        assert_eq!(workspace_relative(&root, "../ws-b/src/a.ts"), None);
        assert_eq!(workspace_relative(&root, "src/../../secret"), None);
        assert_eq!(workspace_relative(&root, ""), None);
        assert_eq!(workspace_relative(&root, "/etc/passwd"), None);
        let foreign = dir.path().join("ws-b").join("a.ts");
        assert_eq!(workspace_relative(&root, &foreign.to_string_lossy()), None);
        let escaping = root.join("..").join("ws-b").join("a.ts");
        assert_eq!(workspace_relative(&root, &escaping.to_string_lossy()), None);
        if cfg!(windows) {
            assert_eq!(workspace_relative(&root, "src/a.ts:stream"), None);
            assert_eq!(
                workspace_relative(&root, "src\\auth\\a.ts").as_deref(),
                Some("src/auth/a.ts")
            );
        }
    }
}
