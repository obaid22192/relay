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
/// On Windows, the file is written to a sibling temporary file that is left to the current user
/// alone while it is still empty (best effort: the token in it only reads), then moved into place.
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
        // The repository can be on a volume without access lists; the daemon still starts there.
        if let Err(error) = rly_core::restrict_to_owner(tmp_path) {
            warn!(path = %tmp_path.display(), %error, "cannot restrict daemon.json to the user");
        }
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
    // Whatever the folder above passes on, and whatever the account gives a new folder.
    #[cfg(windows)]
    rly_core::restrict_to_owner(dir)?;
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

/// Create `path`, readable by the user only before it has any content. A file that cannot be
/// restricted is not written: it would hold the operator token.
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
    let restricted = rly_core::restrict_to_owner(path);
    #[cfg(not(windows))]
    let restricted = Ok(());
    let written = restricted
        .and_then(|()| file.write_all(payload))
        .and_then(|()| file.sync_all());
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

/// The daemon that serves `repo_root` already, if there is one: `.relay/daemon.json` names a
/// process that is alive and a port that somebody listens on. A second `rlyd` would write its
/// own `daemon.json` over that one, and the two would share the store, the gate and the agents'
/// workspaces without knowing of each other (`KNOWN-LIMITS.md` 6.18).
///
/// The port is asked too because a process id comes back: after a crash, the id in the file can
/// belong to any program. `rlyd` has its port before it writes the file, so one that is still
/// starting is seen.
pub fn other_daemon(repo_root: &Path) -> Result<Option<DaemonLockInfo>> {
    let Some(info) = read_live_daemon_lock(repo_root)? else {
        return Ok(None);
    };
    let Ok(ip) = info.host.parse::<std::net::IpAddr>() else {
        return Ok(None);
    };
    let addr = std::net::SocketAddr::new(ip, info.port);
    let listens =
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(2)).is_ok();
    Ok(listens.then_some(info))
}

/// Why a second `rlyd` does not start, for the user.
pub fn other_daemon_error(info: &DaemonLockInfo) -> RlyError {
    RlyError::Daemon(format!(
        "rlyd already runs for this repository (pid {}, port {}), and two would share one \
         store without knowing of each other. Nothing was started. Next: use the one that \
         runs (`rly daemon status`), or stop it first (`rly daemon stop`)",
        info.pid, info.port
    ))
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

#[cfg(all(test, windows))]
mod access_tests {
    use super::*;

    /// The entries of the access list of `path`, as `icacls` prints them, in lower case.
    fn entries(path: &Path) -> Vec<String> {
        let output = std::process::Command::new("icacls")
            .arg(path)
            .output()
            .expect("icacls");
        let listed = String::from_utf8_lossy(&output.stdout).to_lowercase();
        listed
            .lines()
            .take_while(|line| !line.trim().is_empty())
            .filter_map(|line| line.rfind(' ').map(|at| line[at + 1..].to_string()))
            .filter(|entry| entry.contains(":("))
            .collect()
    }

    /// A folder that passes nothing on, like the one a CI runner's files start in: what is made
    /// in it gets the account's default list, with entries for more than the user. Here they are
    /// the file's own; CI's runner (Windows Server) lists them as taken from the folder.
    fn folder_that_passes_nothing_on(parent: &Path, name: &str) -> PathBuf {
        let folder = parent.join(name);
        fs::create_dir_all(&folder).expect("folder");
        let user = std::env::var("USERNAME").expect("USERNAME");
        let done = std::process::Command::new("icacls")
            .arg(&folder)
            .args(["/inheritance:r", "/grant:r", &format!("{user}:F")])
            .output()
            .expect("icacls");
        assert!(done.status.success(), "{done:?}");
        let probe = folder.join("probe");
        fs::write(&probe, "").expect("probe");
        let started_with = entries(&probe);
        assert!(
            started_with.len() > 1,
            "the test needs a file that starts with more than one entry: {started_with:?}"
        );
        fs::remove_file(&probe).expect("remove probe");
        folder
    }

    fn assert_user_alone(path: &Path, rights: &str) {
        let user = std::env::var("USERNAME").expect("USERNAME").to_lowercase();
        let left = entries(path);
        assert_eq!(left.len(), 1, "{}: {left:?}", path.display());
        assert!(
            left[0].ends_with(&format!("{user}:{rights}")),
            "{}: {left:?}",
            path.display()
        );
    }

    fn info(repo_root: &Path) -> DaemonLockInfo {
        DaemonLockInfo {
            pid: std::process::id(),
            host: "127.0.0.1".to_string(),
            port: 1,
            token: "token".to_string(),
            repo_root: repo_root.to_path_buf(),
            started_at_ms: 1,
            version: "test".to_string(),
            operator_lock: None,
        }
    }

    #[test]
    fn daemon_json_keeps_no_entry_it_started_with() {
        let repo = tempfile::tempdir().expect("tempdir");
        folder_that_passes_nothing_on(repo.path(), ".relay");

        let path = write_lock_file(repo.path(), &info(repo.path())).expect("write");

        assert_user_alone(&path, "(f)");
        // Still the daemon's to read and remove.
        assert!(read_live_daemon_lock(repo.path()).expect("read").is_some());
        assert!(remove_lock_file(repo.path(), None).expect("remove"));
    }

    #[test]
    fn the_operator_file_keeps_no_entry_it_started_with() {
        let scratch = tempfile::tempdir().expect("tempdir");
        let folder = folder_that_passes_nothing_on(scratch.path(), "operator");

        let path = create_operator_lock(&folder, &mut info(scratch.path())).expect("create");

        assert_user_alone(&path, "(f)");
        assert!(fs::read_to_string(&path).expect("read").contains("token"));
        remove_operator_lock(&path).expect("remove");
    }

    #[test]
    fn a_new_operator_folder_keeps_no_entry_it_started_with() {
        let scratch = tempfile::tempdir().expect("tempdir");
        let repo = tempfile::tempdir().expect("tempdir");
        let parent = folder_that_passes_nothing_on(scratch.path(), "state");

        let folder = prepare_operator_dir(&parent.join("operator"), repo.path()).expect("prepare");

        assert_user_alone(&folder, "(oi)(ci)(f)");
        let path = create_operator_lock(&folder, &mut info(repo.path())).expect("create");
        assert_user_alone(&path, "(f)");
    }
}
