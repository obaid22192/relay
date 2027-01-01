mod activity;
mod approvals;
pub mod auth;
pub mod bus;
pub mod dashboard;
pub mod leases;
pub mod lock;
pub mod routes;
pub mod selfheal;
pub mod server;
pub mod state;
mod stopping;
pub mod telemetry;
mod text;
mod tokens;
pub mod watcher;

#[cfg(test)]
mod slice3_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod wave4_tests;
#[cfg(test)]
mod wave5_control_tests;
#[cfg(test)]
mod wave5_tests;
#[cfg(test)]
mod wave6_tests;
#[cfg(test)]
mod wave7_tests;
#[cfg(test)]
mod wave8_tests;
#[cfg(test)]
mod wave8b_tests;
#[cfg(test)]
mod wave8c_tests;
#[cfg(test)]
mod wave8d_tests;
#[cfg(test)]
mod wave8e_tests;

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rly_core::{
    ensure_relay_dirs, ensure_supported_git, load_config, now_ms, DaemonLockInfo, GitCliPlumbing,
    GitPlumbing, Result, RlyError, SqliteStateStore, StateStore, TeamUpRequest,
    DEFAULT_DAEMON_HOST, DEFAULT_DAEMON_PORT,
};
use rly_gate::ShadowGateEngine;
use rly_runtime::RuntimeManager;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::state::{DaemonState, RuntimeBackend};
use crate::stopping::{wait_for, wait_for_task};

pub use lock::{read_live_daemon_lock, reap_stale_lock};

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub repo_root: PathBuf,
    pub host: String,
    pub port: u16,
    pub team: Option<String>,
    /// Folder for the file with the operator token. `None`: [`rly_core::operator_dir`], in the
    /// user's own folder. Tests set a temporary one, since the environment is shared by a process.
    pub operator_dir: Option<PathBuf>,
}

impl DaemonConfig {
    pub fn new(repo_root: impl Into<PathBuf>) -> Self {
        Self {
            repo_root: repo_root.into(),
            host: DEFAULT_DAEMON_HOST.to_string(),
            port: DEFAULT_DAEMON_PORT,
            team: None,
            operator_dir: None,
        }
    }
}

pub struct DaemonHandle {
    lock_info: DaemonLockInfo,
    state: Arc<DaemonState>,
    /// The store in `state`, as what it is, so that [`Self::shutdown`] can close it.
    database: Arc<SqliteStateStore>,
    server_task: Option<JoinHandle<()>>,
    listener_task: Option<JoinHandle<()>>,
    watcher_task: Option<JoinHandle<()>>,
    gate_task: Option<JoinHandle<()>>,
    saver_task: Option<JoinHandle<()>>,
}

impl DaemonHandle {
    /// What `.relay/daemon.json` says: the shared token, and where the operator file is.
    pub fn lock_info(&self) -> &DaemonLockInfo {
        &self.lock_info
    }

    /// What the operator file says: the operator token.
    pub fn operator_lock_info(&self) -> &DaemonLockInfo {
        &self.state.operator_lock
    }

    /// The own token of a running agent, for tests in this process. No route tells it.
    pub fn agent_token(&self, agent_id: &str) -> Option<String> {
        self.state.agent_token(agent_id)
    }

    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.state.shutdown_tx.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> Arc<DaemonState> {
        Arc::clone(&self.state)
    }

    /// Gracefully stop all managed agents, shut down the HTTP/WS server, close the database, and
    /// then remove `.relay/daemon.json` and the operator file: who sees them gone can start
    /// another daemon. Each wait has a limit, and the log names the ones that take long.
    pub async fn shutdown(self) -> Result<()> {
        let secs = Duration::from_secs;
        let state = self.state;
        state.request_shutdown();

        // An agent that is started after `stop_all` would go on running.
        let started = async {
            while state.is_starting_agents().await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        wait_for("agents that are being started", secs(5), started).await;
        let stop_res = wait_for("agents to stop", secs(15), state.runtime.stop_all()).await;

        wait_for_task("open HTTP requests", secs(5), self.server_task).await;
        wait_for_task("the agent event listener", secs(2), self.listener_task).await;
        wait_for_task("the workspace watcher", secs(2), self.watcher_task).await;
        // The verification itself was cancelled. Wait until results that were already in are
        // recorded and routed, also for runs and promotions requested over the API.
        wait_for_task("the gate worker", secs(5), self.gate_task).await;
        let gate = "the gate run or promote in progress";
        drop(wait_for(gate, secs(5), state.gate_run_lock.lock()).await);
        wait_for_task("the telemetry to be saved", secs(2), self.saver_task).await;
        let save = telemetry::save(&state);
        wait_for("the last telemetry to be saved", secs(5), save).await;

        let repo_root = state.repo_root.clone();
        drop(state);
        if !stopping::close_store(self.database).await {
            // The files stay: they name the process that has the database locked. Once it is
            // dead, the next daemon removes them.
            return stop_res.unwrap_or(Ok(()));
        }

        let lock_res = lock::remove_lock_file(&repo_root, Some(self.lock_info.pid));
        let operator_res = match &self.lock_info.operator_lock {
            Some(path) => lock::remove_operator_lock(path),
            None => Ok(()),
        };
        info!(pid = self.lock_info.pid, "rlyd stopped");

        stop_res.unwrap_or(Ok(()))?;
        let _ = lock_res?;
        operator_res
    }
}

/// Start `rlyd` in the background, bind strictly to `127.0.0.1:<port>` (recording the actual
/// bound port when `port == 0`), write the operator file and `.relay/daemon.json`, and spawn the
/// telemetry listener, workspace watcher, and automatic gate worker.
pub async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle> {
    start_daemon_inner(config, None).await
}

pub(crate) async fn start_daemon_inner(
    config: DaemonConfig,
    runtime_override: Option<RuntimeBackend>,
) -> Result<DaemonHandle> {
    start_daemon_with_git(config, runtime_override, ensure_supported_git).await
}

pub(crate) async fn start_daemon_with_git(
    config: DaemonConfig,
    runtime_override: Option<RuntimeBackend>,
    check_git: fn() -> Result<()>,
) -> Result<DaemonHandle> {
    // First of all: a daemon that cannot work must not leave anything behind.
    check_git()?;

    // Next: nor may it take over the files of a daemon that runs.
    if let Some(other) = lock::other_daemon(&config.repo_root)? {
        return Err(lock::other_daemon_error(&other));
    }

    let operator_dir = match &config.operator_dir {
        Some(dir) => dir.clone(),
        None => rly_core::operator_dir()?,
    };
    let operator_dir = lock::prepare_operator_dir(&operator_dir, &config.repo_root)?;

    // Reap what crashed daemons left before starting.
    lock::reap_operator_locks(&operator_dir);
    let _ = lock::reap_stale_lock(&config.repo_root)?;

    ensure_relay_dirs(&config.repo_root)?;
    let database = {
        let repo_root = config.repo_root.clone();
        let opened = tokio::task::spawn_blocking(move || stopping::open_store(&repo_root)).await;
        Arc::new(opened.map_err(|err| RlyError::Daemon(format!("cannot open the store: {err}")))??)
    };
    let store: Arc<dyn StateStore> = database.clone();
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

    let mut operator_lock = DaemonLockInfo {
        pid: std::process::id(),
        host: DEFAULT_DAEMON_HOST.to_string(),
        port: local_addr.port(),
        token: lock::generate_bearer_token(),
        repo_root: config.repo_root.clone(),
        started_at_ms: now_ms(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        operator_lock: None,
    };
    // Before `.relay/daemon.json`, which points to it.
    let operator_file = lock::create_operator_lock(&operator_dir, &mut operator_lock)?;
    let lock_info = DaemonLockInfo {
        token: lock::generate_bearer_token(),
        operator_lock: Some(operator_file.clone()),
        ..operator_lock.clone()
    };
    if let Err(err) = lock::write_lock_file(&config.repo_root, &lock_info) {
        let _ = lock::remove_operator_lock(&operator_file);
        return Err(err);
    }
    // A gate run of `rly` without a daemon may be going on, and hid only the file that was there.
    if let Err(err) = rly_gate::hide_daemon_lock(&config.repo_root) {
        warn!(error = %err, "the verification command may be able to read .relay/daemon.json");
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = Arc::new(DaemonState::new(
        config.repo_root.clone(),
        lock_info.clone(),
        operator_lock,
        store,
        git,
        relay_cfg,
        gate,
        runtime,
        shutdown_tx,
    ));

    // Lets a loop that is given up during `restore` reach the Lead of the team to be started.
    *state.active_team.write().await = config.team.clone();

    // What previous daemons left behind, before anything can touch it.
    if let Err(err) = telemetry::restore(&state).await {
        warn!(error = %err, "cannot restore telemetry");
    }
    if let Err(err) = state.restore_permission_modes().await {
        warn!(error = %err, "cannot restore permission modes");
    }
    if let Err(err) = selfheal::restore(&state).await {
        warn!(error = %err, "cannot restore self-heal state");
    }
    if let Err(err) = state.blocking(leases::restore_released).await {
        warn!(error = %err, "cannot restore lease releases");
    }

    let listener_task = telemetry::spawn_stream_listener(Arc::clone(&state));
    let watcher_task = watcher::spawn_workspace_watcher(Arc::clone(&state));
    let gate_task = selfheal::spawn_gate_worker(Arc::clone(&state));
    let saver_task = telemetry::spawn_saver(Arc::clone(&state));
    let router = server::build_router(Arc::clone(&state));
    let server_task = tokio::spawn(async move {
        if let Err(err) = server::serve_until_shutdown(listener, router, shutdown_rx).await {
            warn!(error = %err, "rlyd HTTP server exited with error");
        }
    });

    let handle = DaemonHandle {
        lock_info,
        state,
        database,
        server_task: Some(server_task),
        listener_task: Some(listener_task),
        watcher_task,
        gate_task: Some(gate_task),
        saver_task: Some(saver_task),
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

    // Checkpoints queued while no daemon was running. Last, so that a rejected one can be routed to
    // the team that has just been started.
    if handle.state.config.gate.auto_run {
        match handle.state.store.list_ready_queue() {
            Ok(queue) if queue.is_empty() => {}
            Ok(_) => handle.state.gate_trigger.notify_one(),
            Err(err) => warn!(error = %err, "cannot check for leftover checkpoints"),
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

/// Run `rlyd` until Ctrl+C (on Unix also `SIGTERM` or `SIGHUP`) or `POST /api/v1/shutdown`, then
/// perform graceful shutdown.
///
/// If the process has no logging yet (`rly daemon serve`), the daemon's log goes to stderr.
///
/// The daemon runs on threads of its own. When this returns, the process can end: nothing of the
/// daemon holds it up.
pub async fn run_daemon_forever(config: DaemonConfig) -> Result<()> {
    stopping::on_own_runtime(serve_until_stopped(config)).await
}

async fn serve_until_stopped(config: DaemonConfig) -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .try_init();

    let stop_signal = listen_for_stop_signal()
        .map_err(|err| RlyError::Daemon(format!("failed to listen for stop signals: {err}")))?;
    let handle = start_daemon(config).await?;
    let mut shutdown_rx = handle.shutdown_receiver();

    tokio::select! {
        signal = stop_signal => match signal {
            Ok(signal) => info!("received {signal}, shutting down rlyd"),
            Err(err) => {
                let _ = handle.shutdown().await;
                return Err(RlyError::Daemon(format!("failed to listen for Ctrl+C: {err}")));
            }
        },
        _ = wait_for_shutdown_signal(&mut shutdown_rx) => {
            info!("received API shutdown request, shutting down rlyd");
        }
    }

    handle.shutdown().await
}

/// Resolves with the name of the first signal that asks `rlyd` to stop.
///
/// All of them are caught from this call on, so one that arrives while the daemon starts its team
/// is handled afterwards. Uncaught, they would end `rlyd` on the spot and leave its agents, which
/// have process groups of their own, running.
#[cfg(unix)]
fn listen_for_stop_signal(
) -> std::io::Result<impl std::future::Future<Output = std::io::Result<&'static str>>> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => Ok("SIGINT"),
            _ = terminate.recv() => Ok("SIGTERM"),
            _ = hangup.recv() => Ok("SIGHUP"),
        }
    })
}

/// Resolves when the user presses Ctrl+C.
#[cfg(not(unix))]
fn listen_for_stop_signal(
) -> std::io::Result<impl std::future::Future<Output = std::io::Result<&'static str>>> {
    Ok(async { tokio::signal::ctrl_c().await.map(|()| "Ctrl+C") })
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
