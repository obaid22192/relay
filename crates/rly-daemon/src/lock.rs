use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use rand::rngs::OsRng;
use rand::RngCore;
use rly_core::{daemon_lock_path, relay_dir, DaemonLockInfo, Result, RlyError};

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

#[cfg(windows)]
fn best_effort_windows_owner_only(path: &Path) {
    // Best-effort owner-only ACL using built-in `icacls` without requiring Admin.
    // Never fail daemon startup if `USERNAME` or `icacls` is unavailable in a sandbox.
    let Ok(username) = std::env::var("USERNAME") else {
        return;
    };
    if username.trim().is_empty() {
        return;
    }
    let grant_arg = format!("{username}:(R,W)");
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
