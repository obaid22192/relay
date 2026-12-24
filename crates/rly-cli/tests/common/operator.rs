//! The two credentials of a daemon (`rly_core::auth`, Wave 6): `.relay/daemon.json` holds the
//! agent token and names the file, outside the repository, that holds the operator token.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rly_core::{DaemonLockInfo, Result};
use rly_daemon::{DaemonConfig, DaemonHandle};

/// The operator's copy of `agent`, from the file its `operator_lock` names.
pub fn try_operator_lock(agent: &DaemonLockInfo) -> Option<DaemonLockInfo> {
    let raw = fs::read_to_string(agent.operator_lock.as_ref()?).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn operator_lock(agent: &DaemonLockInfo) -> DaemonLockInfo {
    try_operator_lock(agent).unwrap_or_else(|| {
        panic!(
            "no readable operator lock; the daemon's lock names {:?}",
            agent.operator_lock
        )
    })
}

/// A folder for one daemon's operator file, away from the user's own folder and from the
/// repository. The daemon creates it, with the access rights it wants.
fn fresh_operator_dir() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let parent = Path::new(env!("CARGO_TARGET_TMPDIR")).join("operator");
    fs::create_dir_all(&parent).expect("operator parent dir");
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    parent.join(format!("{}-{n}", std::process::id()))
}

/// [`rly_daemon::start_daemon`] with its operator file kept out of the user's folder.
pub async fn start_daemon(mut config: DaemonConfig) -> Result<DaemonHandle> {
    config.operator_dir.get_or_insert_with(fresh_operator_dir);
    rly_daemon::start_daemon(config).await
}
