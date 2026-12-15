use std::path::Path;

use rly_core::{DaemonLockInfo, Result, RlyError};

/// Thin authenticated HTTP client communicating with `rlyd` over `127.0.0.1:<port>`.
#[derive(Debug, Clone)]
pub struct DaemonHttpClient {
    lock: DaemonLockInfo,
}

impl DaemonHttpClient {
    pub fn from_lock(lock: DaemonLockInfo) -> Self {
        Self { lock }
    }

    pub fn from_repo_root(_repo_root: &Path) -> Result<Self> {
        Err(RlyError::Daemon(
            "DaemonHttpClient::from_repo_root not yet implemented".to_string(),
        ))
    }

    pub fn lock_info(&self) -> &DaemonLockInfo {
        &self.lock
    }
}
