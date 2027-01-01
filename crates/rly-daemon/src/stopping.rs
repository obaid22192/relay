//! The end of `rlyd`: waits that say what they wait for, and the database that is closed while
//! `.relay/daemon.json` still names this process.
//!
//! The last one to close the store writes its log back into the database and waits for the disk,
//! with the database locked. On a busy disk that takes many seconds.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rly_core::{relay_db_path, Result, RlyError, SqliteStateStore};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::lock;

/// A wait that takes longer says so in the log.
const NOTICE: Duration = Duration::from_secs(2);
/// For what still uses the store when everything that was waited for has ended. Short: it blocks
/// no other process.
const STORE_USERS_LIMIT: Duration = Duration::from_secs(2);
/// For the disk. Long: as long as it takes, no other process can use the database.
const CLOSE_LIMIT: Duration = Duration::from_secs(60);
/// For what runs on threads of the runtime after the shutdown (a Git command, a gate run).
const THREADS_LIMIT: Duration = Duration::from_secs(5);
/// How long a new `rlyd` waits for the one before it to close the database. Each attempt waits
/// for SQLite's own busy timeout of 5 s.
const PREDECESSOR_LIMIT: Duration = Duration::from_secs(20);

/// Wait for `work`, at most `limit`. `None`, and a line in the log, when it took longer.
pub(crate) async fn wait_for<F: Future>(what: &str, limit: Duration, work: F) -> Option<F::Output> {
    tokio::pin!(work);
    let started = Instant::now();
    if let Ok(done) = tokio::time::timeout(NOTICE.min(limit), &mut work).await {
        return Some(done);
    }
    if NOTICE < limit {
        info!(limit_s = limit.as_secs(), "shutdown waits for {what}");
        if let Ok(done) = tokio::time::timeout(limit - NOTICE, &mut work).await {
            let waited_ms = started.elapsed().as_millis() as u64;
            info!(waited_ms, "shutdown waited for {what}");
            return Some(done);
        }
    }
    warn!(
        limit_s = limit.as_secs(),
        "shutdown goes on without waiting any longer for {what}"
    );
    None
}

/// [`wait_for`] a task, which is aborted when it takes longer: it must not keep the store open.
pub(crate) async fn wait_for_task(what: &str, limit: Duration, task: Option<JoinHandle<()>>) {
    let Some(mut task) = task else { return };
    if wait_for(what, limit, &mut task).await.is_none() {
        task.abort();
    }
}

/// Close the store, once nothing else in this process uses it. Returns whether another process
/// can use the database now, which is not so only while the closing itself takes too long.
pub(crate) async fn close_store(store: Arc<SqliteStateStore>) -> bool {
    let mut store = Some(store);
    let last_user = async {
        loop {
            match store.take().map(Arc::try_unwrap) {
                Some(Ok(unused)) => return unused,
                Some(Err(used)) => store = Some(used),
                None => unreachable!("put back after each attempt"),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    // An open database that nobody writes to is in nobody's way.
    let what = "what still uses the database";
    let Some(unused) = wait_for(what, STORE_USERS_LIMIT, last_user).await else {
        return true;
    };
    let close = tokio::task::spawn_blocking(move || drop(unused));
    let what = "SQLite to write .relay/relay.db to the disk and close it";
    wait_for(what, CLOSE_LIMIT, close).await.is_some()
}

/// Open the store of `repo_root`. A daemon that is closing it has stopped to listen, so
/// [`lock::other_daemon`] does not see it, but the database is locked until it is done.
pub(crate) fn open_store(repo_root: &Path) -> Result<SqliteStateStore> {
    let started = Instant::now();
    let mut told = false;
    loop {
        let err = match SqliteStateStore::open(&relay_db_path(repo_root)) {
            Err(err @ RlyError::Sqlite(_)) if err.to_string().contains("locked") => err,
            opened => return opened,
        };
        let other = lock::read_live_daemon_lock(repo_root)?;
        let Some(other) = other.filter(|info| info.pid != std::process::id()) else {
            return Err(err);
        };
        if started.elapsed() >= PREDECESSOR_LIMIT {
            return Err(RlyError::Daemon(format!(
                "the rlyd that ran before this one (pid {}) has stopped serving, but still has \
                 the database locked ({err}). Nothing was started. Next: try again when that \
                 process has ended; .relay/rlyd.log may say what it waits for",
                other.pid
            )));
        }
        if !told {
            told = true;
            info!(
                pid = other.pid,
                "waiting for the previous rlyd to close the database"
            );
        }
    }
}

/// Run `daemon` on a runtime of its own, and end that within a limit.
///
/// The end of `#[tokio::main]` waits for every thread that still runs something, without a limit
/// and without a word. The daemon's threads are not the caller's, so it does not wait for them,
/// and they end with the process.
pub(crate) async fn on_own_runtime<F, T>(daemon: F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("rlyd".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build();
            let result = match runtime {
                Ok(runtime) => {
                    let result = runtime.block_on(daemon);
                    let started = Instant::now();
                    runtime.shutdown_timeout(THREADS_LIMIT);
                    if started.elapsed() >= THREADS_LIMIT {
                        warn!(
                            limit_s = THREADS_LIMIT.as_secs(),
                            "rlyd ends while a thread of it still works (a Git command, a gate \
                             run or the database)"
                        );
                    }
                    result
                }
                Err(err) => Err(err.into()),
            };
            let _ = done_tx.send(result);
        })?;
    done_rx
        .await
        .map_err(|_| RlyError::Daemon("rlyd ended without a result: it panicked".to_string()))?
}
