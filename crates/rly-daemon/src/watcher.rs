//! Debounced `notify` watcher over `.relay/workspaces/`: every edit an agent makes, with or
//! without Relay hooks, ends up in the same lease refresh as `POST /api/v1/leases/touch`.
//!
//! The OS callback only filters and forwards; debouncing, Git, SQLite, and Tree-sitter work
//! happens on a background task that logs failures and carries on.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use rly_core::workspace::to_fs_path;
use rly_core::{now_ms, workspaces_dir, Result, RlyError, WorkspaceRecord, WorkspaceStatus};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::leases;
use crate::state::DaemonState;

/// A file written continuously is still refreshed once per this many debounce windows.
const MAX_DEBOUNCE_WINDOWS: u32 = 8;

/// `ReadDirectoryChangesW` drops events silently once its 16 KiB buffer (~100 records) is full,
/// and `notify` does not report it. A burst of this size within `BURST_WINDOW` triggers a scan.
const BURST_EVENTS: u32 = 100;
const BURST_WINDOW: Duration = Duration::from_millis(250);
/// Scans wait for a burst to calm down, but not forever.
const SCAN_QUIET: Duration = Duration::from_millis(750);
const SCAN_MAX_WAIT: Duration = Duration::from_secs(5);

/// `(workspace directory name, workspace-relative path)`
type FileKey = (String, String);

/// Modification time and size of every file (by workspace-relative path) at one point in time.
type Listing = HashMap<String, (Option<SystemTime>, u64)>;
/// Last listing of every workspace scanned so far, by `(workspace id, created_at_ms)`.
type Scanned = HashMap<(String, u64), Listing>;

enum Signal {
    Changed {
        file: FileKey,
        /// When the OS reported the change.
        seen_ms: u64,
        /// The path was created or renamed: if it is (or was) a directory, the files inside it
        /// may not have produced events of their own.
        relocated: bool,
    },
    /// Events were (possibly) lost.
    Rescan,
}

struct Pending {
    due: Instant,
    latest: Instant,
    seen_ms: u64,
    relocated: bool,
}

struct PendingScan {
    due: Instant,
    latest: Instant,
    /// Skip workspaces that were scanned before.
    only_new: bool,
}

struct DueFile {
    file: FileKey,
    seen_ms: u64,
    relocated: bool,
}

/// Start watching before returning, so no edit made after `start_daemon` can be missed.
/// `None` when soft leases are disabled or the OS watcher is unavailable.
pub fn spawn_workspace_watcher(state: Arc<DaemonState>) -> Option<JoinHandle<()>> {
    if !state.config.semantic.enabled {
        return None;
    }
    let root = absolute(workspaces_dir(&state.repo_root));
    let (signal_tx, signal_rx) = unbounded_channel();

    let started = fs::create_dir_all(to_fs_path(&root))
        .map_err(notify::Error::io)
        .and_then(|()| {
            let mut filter = EventFilter::new(&root, signal_tx);
            let mut watcher = notify::recommended_watcher(move |event| filter.handle(event))?;
            watcher.watch(&root, RecursiveMode::Recursive)?;
            Ok(watcher)
        });
    match started {
        Ok(watcher) => Some(tokio::spawn(run(state, watcher, signal_rx))),
        Err(err) => {
            warn!(
                root = %root.display(),
                error = %err,
                "workspace watcher unavailable; soft leases rely on hooks and explicit touches"
            );
            None
        }
    }
}

fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

/// Runs on `notify`'s own thread: must stay cheap, or the OS buffer overflows.
struct EventFilter {
    /// Spellings of the watched root that event paths may start with (FSEvents reports
    /// canonical paths).
    roots: Vec<PathBuf>,
    signals: UnboundedSender<Signal>,
    window_started: std::time::Instant,
    window_events: u32,
}

impl EventFilter {
    fn new(root: &Path, signals: UnboundedSender<Signal>) -> Self {
        let mut roots = vec![root.to_path_buf()];
        roots.extend(fs::canonicalize(root).ok().filter(|c| c != root));
        Self {
            roots,
            signals,
            window_started: std::time::Instant::now(),
            window_events: 0,
        }
    }

    fn handle(&mut self, event: notify::Result<notify::Event>) {
        let seen_ms = now_ms();
        let event = match event {
            Ok(event) => event,
            Err(err) => {
                warn!(error = %err, "workspace watcher error");
                self.send(Signal::Rescan);
                return;
            }
        };
        if event.need_rescan() || self.is_burst() {
            self.send(Signal::Rescan);
        }
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        let relocated = matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
        );
        for path in &event.paths {
            if let Some(file) = self.locate(path) {
                self.send(Signal::Changed {
                    file,
                    seen_ms,
                    relocated,
                });
            }
        }
    }

    /// True once per window that exceeds what the Windows event buffer can hold.
    fn is_burst(&mut self) -> bool {
        if !cfg!(windows) {
            return false;
        }
        if self.window_started.elapsed() > BURST_WINDOW {
            self.window_started = std::time::Instant::now();
            self.window_events = 0;
        }
        self.window_events = self.window_events.saturating_add(1);
        self.window_events == BURST_EVENTS
    }

    fn locate(&self, path: &Path) -> Option<FileKey> {
        let inside = self.roots.iter().find_map(|r| path.strip_prefix(r).ok())?;
        let mut parts = Vec::new();
        for component in inside.components() {
            match component {
                Component::Normal(part) => parts.push(part.to_string_lossy()),
                _ => return None,
            }
        }
        // The workspace directory itself appearing/disappearing is not an edit.
        let (workspace, rel) = parts.split_first()?;
        if rel.is_empty() {
            return None;
        }
        let rel = rel.join("/");
        (!leases::is_ignored_path(&rel)).then(|| (dir_key(workspace), rel))
    }

    fn send(&self, signal: Signal) {
        // Fails only while the daemon shuts down.
        let _ = self.signals.send(signal);
    }
}

/// Workspace directory names compare like the filesystem compares them.
fn dir_key(name: &str) -> String {
    if cfg!(windows) {
        name.to_lowercase()
    } else {
        name.to_string()
    }
}

async fn run(
    state: Arc<DaemonState>,
    watcher: RecommendedWatcher,
    mut signals: UnboundedReceiver<Signal>,
) {
    let _watcher = watcher;
    let debounce = Duration::from_millis(state.config.semantic.watch_debounce_ms);
    let mut shutdown_rx = state.shutdown_tx.subscribe();
    let mut pending: HashMap<FileKey, Pending> = HashMap::new();
    let mut scanned = Scanned::new();
    // Catch up on edits made while no daemon was watching.
    let now = Instant::now();
    let mut scan = Some(PendingScan {
        due: now,
        latest: now,
        only_new: false,
    });

    while !state.is_shutting_down() {
        let next_due = pending
            .values()
            .map(|p| p.due)
            .chain(scan.as_ref().map(|s| s.due))
            .min();
        tokio::select! {
            _ = shutdown_rx.changed() => continue,
            signal = signals.recv() => {
                let Some(signal) = signal else { break };
                let now = Instant::now();
                absorb(signal, now, debounce, &mut pending, &mut scan);
                while let Ok(signal) = signals.try_recv() {
                    absorb(signal, now, debounce, &mut pending, &mut scan);
                }
            }
            _ = wait_until(next_due) => {
                let now = Instant::now();
                let due = take_due(&mut pending, now);
                // If a pass fails, everything counts as unscanned and the next scan starts over.
                if !due.is_empty() {
                    let known = std::mem::take(&mut scanned);
                    let pass = move |state: &DaemonState| {
                        let unscanned = refresh_files(state, due, &known)?;
                        Ok((known, unscanned))
                    };
                    let (known, unscanned) = in_background(&state, pass)
                        .await
                        .unwrap_or_else(|| (Scanned::new(), true));
                    scanned = known;
                    if unscanned {
                        request_scan(&mut scan, Instant::now(), true);
                    }
                }
                if let Some(scan) = scan.take_if(|s| s.due <= now) {
                    let known = std::mem::take(&mut scanned);
                    let pass =
                        move |state: &DaemonState| scan_workspaces(state, known, scan.only_new);
                    scanned = in_background(&state, pass).await.unwrap_or_default();
                }
            }
        }
    }
    debug!("workspace watcher shut down");
}

async fn wait_until(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

fn absorb(
    signal: Signal,
    now: Instant,
    debounce: Duration,
    pending: &mut HashMap<FileKey, Pending>,
    scan: &mut Option<PendingScan>,
) {
    match signal {
        Signal::Changed {
            file,
            seen_ms,
            relocated,
        } => {
            let entry = pending.entry(file).or_insert_with(|| Pending {
                due: now,
                latest: now + debounce * MAX_DEBOUNCE_WINDOWS,
                seen_ms: 0,
                relocated: false,
            });
            entry.due = (now + debounce).min(entry.latest);
            entry.seen_ms = entry.seen_ms.max(seen_ms);
            entry.relocated |= relocated;
        }
        Signal::Rescan => request_scan(scan, now, false),
    }
}

fn request_scan(scan: &mut Option<PendingScan>, now: Instant, only_new: bool) {
    let entry = scan.get_or_insert_with(|| PendingScan {
        due: now,
        latest: now + SCAN_MAX_WAIT,
        only_new,
    });
    entry.due = (now + SCAN_QUIET).min(entry.latest);
    entry.only_new &= only_new;
}

fn take_due(pending: &mut HashMap<FileKey, Pending>, now: Instant) -> Vec<DueFile> {
    let ready: Vec<FileKey> = pending
        .iter()
        .filter(|(_, p)| p.due <= now)
        .map(|(file, _)| file.clone())
        .collect();
    ready
        .into_iter()
        .filter_map(|file| {
            let entry = pending.remove(&file)?;
            Some(DueFile {
                file,
                seen_ms: entry.seen_ms,
                relocated: entry.relocated,
            })
        })
        .collect()
}

/// Run a pass off the async runtime. Errors and panics are logged, never propagated.
async fn in_background<T, F>(state: &Arc<DaemonState>, pass: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce(&DaemonState) -> Result<T> + Send + 'static,
{
    state
        .blocking(pass)
        .await
        .inspect_err(|err| warn!(error = %err, "workspace lease refresh failed"))
        .ok()
}

fn live_workspaces(state: &DaemonState) -> Result<Vec<WorkspaceRecord>> {
    let mut workspaces = state.store.list_workspaces()?;
    workspaces.retain(|ws| ws.status != WorkspaceStatus::Archived);
    Ok(workspaces)
}

fn scan_key(ws: &WorkspaceRecord) -> (String, u64) {
    (ws.id.clone(), ws.created_at_ms)
}

/// Refresh the files behind a batch of events. Returns whether any of them belongs to a workspace
/// that is new (or still being created) and needs a catch-up scan.
fn refresh_files(state: &DaemonState, due: Vec<DueFile>, scanned: &Scanned) -> Result<bool> {
    let workspaces: HashMap<String, WorkspaceRecord> = live_workspaces(state)?
        .into_iter()
        .filter_map(|ws| Some((dir_key(&ws.path.file_name()?.to_string_lossy()), ws)))
        .collect();

    let mut unscanned = false;
    for item in due {
        let (dir, rel) = item.file;
        let Some(ws) = workspaces.get(&dir) else {
            unscanned = true;
            continue;
        };
        unscanned |= !scanned.contains_key(&scan_key(ws));
        // A workspace is registered once its checkout is complete, so everything reported before
        // that is the checkout itself. File timestamps cannot tell: moves and copies keep them.
        if item.seen_ms < ws.created_at_ms {
            continue;
        }
        let root = leases::workspace_root(state, ws);
        let path = root.join(&rel);
        let files = if !item.relocated {
            vec![rel]
        } else if is_real_dir(&path) {
            files_under(&root, &rel).into_keys().collect()
        } else if to_fs_path(&path).exists() {
            vec![rel]
        } else {
            files_gone_with(state, ws, rel)
        };
        for rel in files {
            if state.is_shutting_down() {
                return Ok(unscanned);
            }
            observe(state, ws, &rel);
        }
    }
    Ok(unscanned)
}

/// `rel` no longer exists: itself plus, in case it was a directory, the files known to have been
/// in it.
fn files_gone_with(state: &DaemonState, ws: &WorkspaceRecord, rel: String) -> Vec<String> {
    let prefix = format!("{rel}/");
    let mut files = BTreeSet::from([rel]);
    for known in [
        leases::base_files(state, ws),
        leases::leased_files(state, ws),
    ] {
        match known {
            Ok(known) => files.extend(known.into_iter().filter(|f| f.starts_with(&prefix))),
            Err(err) => warn!(workspace = %ws.id, error = %err, "cannot list known files"),
        }
    }
    files.into_iter().collect()
}

/// Refresh every file that changed without the watcher noticing: since the previous scan, or
/// since the checkout for workspaces that were never scanned.
fn scan_workspaces(state: &DaemonState, mut scanned: Scanned, only_new: bool) -> Result<Scanned> {
    for ws in live_workspaces(state)? {
        let root = leases::workspace_root(state, &ws);
        let previous = scanned.get(&scan_key(&ws));
        if (only_new && previous.is_some()) || !is_real_dir(&root) {
            continue;
        }
        let current = files_under(&root, "");
        let changed = match previous {
            Some(previous) => changed_between(previous, &current),
            None => match changed_since_checkout(state, &ws, &root, &current) {
                Ok(changed) => changed,
                Err(err) => {
                    warn!(workspace = %ws.id, error = %err, "workspace scan failed");
                    continue;
                }
            },
        };
        for rel in changed {
            if state.is_shutting_down() {
                return Ok(scanned);
            }
            observe(state, &ws, &rel);
        }
        scanned.insert(scan_key(&ws), current);
    }
    Ok(scanned)
}

fn changed_between(previous: &Listing, current: &Listing) -> BTreeSet<String> {
    let modified = current
        .iter()
        .filter(|(rel, stamp)| previous.get(*rel) != Some(*stamp))
        .map(|(rel, _)| rel);
    let gone = previous.keys().filter(|rel| !current.contains_key(*rel));
    modified.chain(gone).cloned().collect()
}

/// Candidates for a workspace without a previous listing: files written since it was created,
/// files its base tree does not have, base files that are missing, and everything leased.
fn changed_since_checkout(
    state: &DaemonState,
    ws: &WorkspaceRecord,
    root: &Path,
    current: &Listing,
) -> Result<BTreeSet<String>> {
    let base = leases::base_files(state, ws)?;
    let checked_out_ms = ws.created_at_ms.saturating_sub(leases::FILE_CLOCK_SLACK_MS);
    let mut changed = leases::leased_files(state, ws)?;
    changed.extend(
        current
            .iter()
            .filter(|(rel, (modified, _))| {
                !base.contains(*rel)
                    || modified.is_none_or(|t| leases::epoch_ms(t) >= checked_out_ms)
            })
            .map(|(rel, _)| rel.clone()),
    );
    // Tracked symlinks are not listed, but they are not missing either.
    changed.extend(base.into_iter().filter(|rel| {
        !current.contains_key(rel) && fs::symlink_metadata(to_fs_path(&root.join(rel))).is_err()
    }));
    Ok(changed)
}

fn observe(state: &DaemonState, ws: &WorkspaceRecord, rel: &str) {
    match leases::touch_observed(state, ws, rel) {
        Ok(()) => {}
        // The whole workspace directory was deleted: its files were not "edited".
        Err(RlyError::WorkspaceNotFound(_)) => debug!(workspace = %ws.id, rel, "workspace is gone"),
        Err(err) => warn!(workspace = %ws.id, rel, error = %err, "failed to refresh soft leases"),
    }
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(to_fs_path(path)).is_ok_and(|meta| meta.is_dir())
}

/// Workspace-relative files below `<root>/<start>`, skipping ignored directories and never
/// following symlinks/junctions (linked dependency directories live outside the workspace).
fn files_under(root: &Path, start: &str) -> Listing {
    let mut files = Listing::new();
    let mut dirs = vec![start.to_string()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(to_fs_path(&root.join(&dir))) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if leases::is_ignored_path(&name) {
                continue;
            }
            let rel = if dir.is_empty() {
                name.into_owned()
            } else {
                format!("{dir}/{name}")
            };
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => dirs.push(rel),
                Ok(kind) if kind.is_file() => {
                    let stamp = entry
                        .metadata()
                        .map_or((None, 0), |meta| (meta.modified().ok(), meta.len()));
                    files.insert(rel, stamp);
                }
                _ => {}
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(root: &Path) -> (EventFilter, UnboundedReceiver<Signal>) {
        let (tx, rx) = unbounded_channel();
        (EventFilter::new(root, tx), rx)
    }

    #[test]
    fn event_paths_map_to_workspace_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("workspaces");
        fs::create_dir_all(&root).expect("create root");
        let (filter, _rx) = filter(&root);

        assert_eq!(
            filter.locate(&root.join("worker-a").join("src").join("a.ts")),
            Some(("worker-a".to_string(), "src/a.ts".to_string()))
        );
        assert_eq!(filter.locate(&root.join("worker-a")), None);
        assert_eq!(filter.locate(&root), None);
        assert_eq!(
            filter.locate(&root.join("worker-a").join("target").join("x.rs")),
            None
        );
        assert_eq!(filter.locate(&dir.path().join("elsewhere.ts")), None);
    }

    #[test]
    fn access_events_are_dropped_and_lost_events_request_a_scan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("ws").join("a.ts");
        let (mut filter, mut rx) = filter(dir.path());

        let event = |kind| notify::Event::new(kind).add_path(file.clone());
        filter.handle(Ok(event(EventKind::Access(notify::event::AccessKind::Any))));
        assert!(rx.try_recv().is_err());

        filter.handle(Ok(event(EventKind::Modify(ModifyKind::Any))));
        assert!(matches!(
            rx.try_recv(),
            Ok(Signal::Changed {
                relocated: false,
                ..
            })
        ));

        filter.handle(Err(notify::Error::generic("lost")));
        assert!(matches!(rx.try_recv(), Ok(Signal::Rescan)));
    }

    #[test]
    fn listings_reveal_changes_that_keep_timestamps() {
        let old = Some(SystemTime::UNIX_EPOCH);
        let listing = |files: &[(&str, u64)]| -> Listing {
            files
                .iter()
                .map(|(rel, len)| (rel.to_string(), (old, *len)))
                .collect()
        };
        let before = listing(&[("same.ts", 1), ("replaced.ts", 1), ("moved.ts", 1)]);
        let after = listing(&[("same.ts", 1), ("replaced.ts", 2), ("dir/moved.ts", 1)]);
        let changed: Vec<String> = changed_between(&before, &after).into_iter().collect();
        assert_eq!(changed, ["dir/moved.ts", "moved.ts", "replaced.ts"]);
    }

    #[test]
    fn bursts_coalesce_per_file_but_never_starve() {
        let debounce = Duration::from_millis(100);
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut pending = HashMap::new();
        let mut scan = None;
        let changed = || Signal::Changed {
            file: ("ws".to_string(), "a.ts".to_string()),
            seen_ms: 0,
            relocated: false,
        };

        absorb(changed(), at(0), debounce, &mut pending, &mut scan);
        absorb(changed(), at(60), debounce, &mut pending, &mut scan);
        assert!(
            take_due(&mut pending, at(120)).is_empty(),
            "a new event must extend the quiet window"
        );
        assert_eq!(take_due(&mut pending, at(160)).len(), 1);
        assert!(pending.is_empty());

        // A file rewritten faster than the quiet window is still flushed eventually.
        let flushed = (0..40).any(|step| {
            let now = at(1_000 + step * 50);
            absorb(changed(), now, debounce, &mut pending, &mut scan);
            !take_due(&mut pending, now).is_empty()
        });
        assert!(flushed, "continuous writes must not starve the refresh");
        assert!(scan.is_none());
    }
}
