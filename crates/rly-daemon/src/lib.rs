pub mod auth;
pub mod bus;
pub mod leases;
pub mod lock;
pub mod routes;
pub mod selfheal;
pub mod server;
pub mod state;
pub mod telemetry;
pub mod watcher;

#[cfg(test)]
mod slice3_tests;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rly_core::{
    ensure_relay_dirs, load_config, now_ms, relay_db_path, DaemonLockInfo, GitCliPlumbing,
    GitPlumbing, Result, RlyError, SqliteStateStore, StateStore, TeamUpRequest,
    DEFAULT_DAEMON_HOST, DEFAULT_DAEMON_PORT,
};
use rly_gate::ShadowGateEngine;
use rly_runtime::RuntimeManager;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::state::{DaemonState, RuntimeBackend};

pub use lock::{read_live_daemon_lock, reap_stale_lock};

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
    state: Arc<DaemonState>,
    server_task: Option<JoinHandle<()>>,
    listener_task: Option<JoinHandle<()>>,
    watcher_task: Option<JoinHandle<()>>,
    gate_task: Option<JoinHandle<()>>,
}

impl DaemonHandle {
    pub fn lock_info(&self) -> &DaemonLockInfo {
        &self.lock_info
    }

    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.state.shutdown_tx.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> Arc<DaemonState> {
        Arc::clone(&self.state)
    }

    /// Gracefully stop all managed agents, shut down the HTTP/WS server, and remove `.relay/daemon.json`.
    pub async fn shutdown(mut self) -> Result<()> {
        self.state.request_shutdown();

        let stop_res = self.state.runtime.stop_all().await;

        if let Some(handle) = self.server_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
        if let Some(handle) = self.listener_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        if let Some(handle) = self.watcher_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        // Let a short verification finish and record its result; a long one is not waited for.
        if let Some(handle) = self.gate_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }

        let lock_res = lock::remove_lock_file(&self.state.repo_root, Some(self.lock_info.pid));

        stop_res?;
        let _ = lock_res?;
        Ok(())
    }
}

/// Start `rlyd` in the background, bind strictly to `127.0.0.1:<port>` (recording the actual
/// bound port when `port == 0`), write `.relay/daemon.json`, and spawn the telemetry listener,
/// workspace watcher, and automatic gate worker.
pub async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle> {
    start_daemon_inner(config, None).await
}

pub(crate) async fn start_daemon_inner(
    config: DaemonConfig,
    runtime_override: Option<RuntimeBackend>,
) -> Result<DaemonHandle> {
    // Reap any crashed daemon's stale lockfile before starting.
    let _ = lock::reap_stale_lock(&config.repo_root)?;

    ensure_relay_dirs(&config.repo_root)?;
    let store: Arc<dyn StateStore> = Arc::new(SqliteStateStore::open(&relay_db_path(
        &config.repo_root,
    ))?);
    let git: Arc<dyn GitPlumbing> = Arc::new(GitCliPlumbing::new(&config.repo_root)?);
    let relay_cfg = load_config(&config.repo_root)?;
    let gate = Arc::new(ShadowGateEngine::new(
        &config.repo_root,
        Arc::clone(&store),
        Arc::clone(&git),
        relay_cfg.clone(),
    ));

    let runtime = runtime_override.unwrap_or_else(|| {
        RuntimeBackend::Real(Arc::new(RuntimeManager::new(
            &config.repo_root,
            Arc::clone(&store),
            Arc::clone(&git),
        )))
    });

    let (listener, local_addr) = server::bind_loopback_listener(&config.host, config.port).await?;

    let lock_info = DaemonLockInfo {
        pid: std::process::id(),
        host: DEFAULT_DAEMON_HOST.to_string(),
        port: local_addr.port(),
        token: lock::generate_bearer_token(),
        repo_root: config.repo_root.clone(),
        started_at_ms: now_ms(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    };

    lock::write_lock_file(&config.repo_root, &lock_info)?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = Arc::new(DaemonState::new(
        config.repo_root.clone(),
        lock_info.clone(),
        store,
        git,
        relay_cfg,
        gate,
        runtime,
        shutdown_tx,
    ));

    let listener_task = telemetry::spawn_stream_listener(Arc::clone(&state));
    let watcher_task = watcher::spawn_workspace_watcher(Arc::clone(&state));
    let gate_task = selfheal::spawn_gate_worker(Arc::clone(&state));
    let router = server::build_router(Arc::clone(&state));
    let server_task = tokio::spawn(async move {
        if let Err(err) = server::serve_until_shutdown(listener, router, shutdown_rx).await {
            warn!(error = %err, "rlyd HTTP server exited with error");
        }
    });

    let handle = DaemonHandle {
        lock_info,
        state,
        server_task: Some(server_task),
        listener_task: Some(listener_task),
        watcher_task,
        gate_task: Some(gate_task),
    };

    if let Some(team_name) = config.team {
        let req = TeamUpRequest {
            team_name,
            initial_objective: None,
            cli_binary_overrides: BTreeMap::new(),
            dry_run: false,
        };
        if let Err(err) = handle.state.team_up(req).await {
            let _ = handle.shutdown().await;
            return Err(err);
        }
    }

    info!(
        host = %handle.lock_info.host,
        port = handle.lock_info.port,
        pid = handle.lock_info.pid,
        "rlyd started"
    );

    Ok(handle)
}

/// Run `rlyd` until Ctrl+C or `POST /api/v1/shutdown`, then perform graceful shutdown.
pub async fn run_daemon_forever(config: DaemonConfig) -> Result<()> {
    let handle = start_daemon(config).await?;
    let mut shutdown_rx = handle.shutdown_receiver();

    tokio::select! {
        ctrl_c = tokio::signal::ctrl_c() => {
            if let Err(err) = ctrl_c {
                let _ = handle.shutdown().await;
                return Err(RlyError::Daemon(format!("failed to listen for Ctrl+C: {err}")));
            }
            info!("received Ctrl+C, shutting down rlyd");
        }
        _ = wait_for_shutdown_signal(&mut shutdown_rx) => {
            info!("received API shutdown request, shutting down rlyd");
        }
    }

    handle.shutdown().await
}

async fn wait_for_shutdown_signal(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            break;
        }
        if rx.changed().await.is_err() {
            break;
        }
    }
}
