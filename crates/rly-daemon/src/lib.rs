use std::path::{Path, PathBuf};

use rly_core::{DaemonLockInfo, Result, RlyError, DEFAULT_DAEMON_HOST, DEFAULT_DAEMON_PORT};

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub repo_root: PathBuf,
    pub host: String,
    pub port: u16,
    pub team: Option<String>,
}

impl DaemonConfig {
    pub fn new(repo_root: impl Into<PathBuf>) -> Self {
        Self {
            repo_root: repo_root.into(),
            host: DEFAULT_DAEMON_HOST.to_string(),
            port: DEFAULT_DAEMON_PORT,
            team: None,
        }
    }
}

pub struct DaemonHandle {
    lock_info: DaemonLockInfo,
}

impl DaemonHandle {
    pub fn lock_info(&self) -> &DaemonLockInfo {
        &self.lock_info
    }

    pub async fn shutdown(self) -> Result<()> {
        Ok(())
    }
}

pub async fn start_daemon(_config: DaemonConfig) -> Result<DaemonHandle> {
    Err(RlyError::Daemon(
        "rly-daemon::start_daemon not yet implemented".to_string(),
    ))
}

pub async fn run_daemon_forever(_config: DaemonConfig) -> Result<()> {
    Err(RlyError::Daemon(
        "rly-daemon::run_daemon_forever not yet implemented".to_string(),
    ))
}

pub fn read_live_daemon_lock(_repo_root: &Path) -> Result<Option<DaemonLockInfo>> {
    Ok(None)
}

pub fn reap_stale_lock(_repo_root: &Path) -> Result<bool> {
    Ok(false)
}
