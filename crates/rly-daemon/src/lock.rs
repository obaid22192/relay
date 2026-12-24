use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use rand::rngs::OsRng;
use rand::RngCore;
use rly_core::{
    daemon_lock_path, operator_lock_file_name, relay_dir, DaemonLockInfo, Result, RlyError,
    ENV_OPERATOR_DIR,
};
use tracing::warn;

/// Generate a cryptographically random 32-byte bearer token encoded as 64 lowercase hex characters.
pub fn generate_bearer_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Check whether a daemon PID is alive.
///
/// Treats the current process ID as always alive (even if the runtime helper is stubbed)
/// and delegates all other PIDs to `rly_runtime::is_pid_alive`.
pub fn is_daemon_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    rly_runtime::is_pid_alive(pid)
}

/// Atomically write `.relay/daemon.json` with user-only permissions.
///
/// On Unix, the temporary file is created with mode `0600` prior to atomic rename.
/// On Windows, the file is written to a sibling temporary file, moved into place, and
/// best-effort restricted to the current user without requiring Administrator privileges.
pub fn write_lock_file(repo_root: &Path, info: &DaemonLockInfo) -> Result<PathBuf> {
    let dir = relay_dir(repo_root);
    fs::create_dir_all(&dir)?;

    let final_path = daemon_lock_path(repo_root);
    let payload = serde_json::to_vec_pretty(info)?;

    let mut suffix_bytes = [0u8; 8];
    OsRng.fill_bytes(&mut suffix_bytes);
    let mut suffix = String::with_capacity(16);
    for b in suffix_bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut suffix, "{b:02x}");
    }
    let tmp_path = dir.join(format!("daemon.json.tmp.{}.{suffix}", std::process::id()));

    write_temp_file_restricted(&tmp_path, &payload)?;

    #[cfg(unix)]
    {
        fs::rename(&tmp_path, &final_path)?;
    }

    #[cfg(windows)]
    {
        // On Windows `fs::rename` fails if the destination already exists, so remove any
        // existing stale file first before renaming the temp file into place.
        if final_path.exists() {
            let _ = fs::remove_file(&final_path);
        }
        if let Err(err) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(RlyError::Io(err));
        }
        best_effort_windows_owner_only(&final_path);
    }

    #[cfg(not(any(unix, windows)))]
    {
        fs::rename(&tmp_path, &final_path)?;
    }

    Ok(final_path)
}

fn write_temp_file_restricted(tmp_path: &Path, payload: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(tmp_path)?;
        file.write_all(payload)?;
        file.sync_all()?;
        let _ = fs::set_permissions(tmp_path, fs::Permissions::from_mode(0o600));
        Ok(())
    }

    #[cfg(not(unix))]
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(tmp_path)?;
        file.write_all(payload)?;
        file.sync_all()?;
        Ok(())
    }
}

/// The absolute form of `dir`, the folder for operator files, which is created when it is missing.
/// It must not be in the repository at `repo_root`, where agents can read.
///
/// Only a folder created here is restricted to the user. One that is there already may hold other
/// things; the operator file in it is restricted on its own.
pub fn prepare_operator_dir(dir: &Path, repo_root: &Path) -> Result<PathBuf> {
    let create = || -> std::io::Result<PathBuf> {
        let dir = std::path::absolute(dir)?;
        if is_inside(&dir, repo_root) {
            return Err(std::io::Error::other(
                "it is inside the repository, where agents can read it",
            ));
        }
        if !dir.is_dir() {
            create_private_dir(&dir)?;
        }
        Ok(dir)
    };
    create().map_err(|err| operator_file_error(dir, &err))
}

/// Whether `dir`, which need not exist, is in `root` once links and short names are resolved.
fn is_inside(dir: &Path, root: &Path) -> bool {
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    let mut existing = dir.ancestors().filter_map(|dir| dir.canonicalize().ok());
    existing.next().is_some_and(|dir| dir.starts_with(root))
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    #[cfg(windows)]
    windows_owner_only(dir, "(OI)(CI)F");
    Ok(())
}

fn operator_file_error(dir: &Path, err: &dyn std::fmt::Display) -> RlyError {
    RlyError::Daemon(format!(
        "cannot keep the operator token in {}: {err}. Set {ENV_OPERATOR_DIR} to a folder outside \
         the repository that you can write to",
        dir.display()
    ))
}

/// Write `info`, which holds the operator token, to a new file of its own in `dir`.
///
/// The name is made of the pid and the start time. A process that runs several daemons may have
/// taken it already; `info` then gets the next free start time.
pub fn create_operator_lock(dir: &Path, info: &mut DaemonLockInfo) -> Result<PathBuf> {
    loop {
        let path = dir.join(operator_lock_file_name(info.pid, info.started_at_ms));
        match create_restricted(&path, &serde_json::to_vec_pretty(info)?) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => info.started_at_ms += 1,
            Err(err) => return Err(operator_file_error(dir, &err)),
        }
    }
}

/// Create `path`, readable by the user only before it has any content.
fn create_restricted(path: &Path, payload: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(windows)]
    best_effort_windows_owner_only(path);
    let written = file.write_all(payload).and_then(|()| file.sync_all());
    if written.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    written
}

/// Remove an operator file. One that is gone already is fine.
pub fn remove_operator_lock(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(RlyError::Io(err)),
        _ => Ok(()),
    }
}

/// Remove what crashed daemons, of any repository, left in the folder for operator files.
pub fn reap_operator_locks(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let pid = entry.file_name().to_str().and_then(operator_lock_pid);
        if pid.is_some_and(|pid| !is_daemon_pid_alive(pid)) {
            if let Err(err) = remove_operator_lock(&entry.path()) {
                warn!(path = %entry.path().display(), error = %err, "cannot remove a stale operator file");
            }
        }
    }
}

/// The pid in a name made by `operator_lock_file_name`.
fn operator_lock_pid(file_name: &str) -> Option<u32> {
    let ids = file_name.strip_prefix("rlyd-")?.strip_suffix(".json")?;
    let (pid, started_at_ms) = ids.split_once('-')?;
    started_at_ms.parse::<u64>().ok()?;
    pid.parse().ok()
}

#[cfg(windows)]
fn best_effort_windows_owner_only(path: &Path) {
    windows_owner_only(path, "(R,W)");
}

/// Leave `path` with nothing but `rights` for the current user.
#[cfg(windows)]
fn windows_owner_only(path: &Path, rights: &str) {
    // Best-effort owner-only ACL using built-in `icacls` without requiring Admin.
    // Never fail daemon startup if `USERNAME` or `icacls` is unavailable in a sandbox.
    let Ok(username) = std::env::var("USERNAME") else {
        return;
    };
    if username.trim().is_empty() {
        return;
    }
    let grant_arg = format!("{username}:{rights}");
    let _ = std::process::Command::new("icacls")
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(grant_arg)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Remove `.relay/daemon.json` if it exists.
///
/// When `expected_pid` is `Some(pid)`, the lockfile is only removed if its recorded PID matches
/// `pid` (or if the file is unparseable), preventing an exiting daemon from clobbering a newer
/// live daemon's lockfile.
pub fn remove_lock_file(repo_root: &Path, expected_pid: Option<u32>) -> Result<bool> {
    let path = daemon_lock_path(repo_root);
    if !path.exists() {
        return Ok(false);
    }

    if let Some(expected) = expected_pid {
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(info) = serde_json::from_str::<DaemonLockInfo>(&raw) {
                if info.pid != expected {
                    return Ok(false);
                }
            }
        }
    }

    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(RlyError::Io(err)),
    }
}

/// Read `.relay/daemon.json` if a live daemon owns it.
///
/// Returns `Ok(None)` if no lockfile exists, if the lockfile is corrupt, or if the recorded PID
/// is no longer alive.
pub fn read_live_daemon_lock(repo_root: &Path) -> Result<Option<DaemonLockInfo>> {
    let path = daemon_lock_path(repo_root);
    if !path.exists() {
        return Ok(None);
    }

    let raw = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(RlyError::Io(err)),
    };

    let info: DaemonLockInfo = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(_) => {
            return Ok(None);
        }
    };

    if is_daemon_pid_alive(info.pid) {
        Ok(Some(info))
    } else {
        Ok(None)
    }
}

/// Inspect `.relay/daemon.json` and remove it if it belongs to a dead PID or is unreadable JSON.
///
/// Returns `Ok(true)` if a stale lockfile was reaped, or `Ok(false)` if no lockfile existed
/// or the owning daemon PID is still alive.
pub fn reap_stale_lock(repo_root: &Path) -> Result<bool> {
    let path = daemon_lock_path(repo_root);
    if !path.exists() {
        return Ok(false);
    }

    let raw = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(RlyError::Io(err)),
    };

    let is_live = match serde_json::from_str::<DaemonLockInfo>(&raw) {
        Ok(info) => is_daemon_pid_alive(info.pid),
        Err(_) => false,
    };

    if is_live {
        return Ok(false);
    }

    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(RlyError::Io(err)),
    }
}
