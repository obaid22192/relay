//! Wave 8, second half, round 3: a daemon is gone when it says so. `daemon.json` goes after the
//! database is closed, and no thread of the daemon holds the process up.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use rly_core::{daemon_lock_path, relay_db_path, Result};

use crate::slice3_tests::{gate_config, no_watcher, Fixture};
use crate::stopping;

/// Closing SQLite waits for the disk with the database locked. It came after `daemon.json` was
/// gone, so the next daemon started, and failed with "database is locked".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_json_stays_until_the_database_is_closed() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let Fixture {
        repo,
        handle,
        state,
        ..
    } = fx;
    let lock_file = daemon_lock_path(repo.path());
    let operator_file = handle.lock_info().operator_lock.clone().expect("path");
    let wal = relay_db_path(repo.path()).with_extension("db-wal");
    assert!(wal.exists(), "{}", wal.display());

    // `state` stands for the disk: the database cannot be closed yet.
    let stop = tokio::spawn(handle.shutdown());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!stop.is_finished());
    assert!(lock_file.exists());
    assert!(operator_file.exists());

    drop(state);
    stop.await.expect("join").expect("shutdown");
    // The last one to close the database removes its log.
    assert!(!wal.exists(), "the database is still open");
    assert!(!lock_file.exists());
    assert!(!operator_file.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_of_the_store_that_does_not_end_holds_the_stop_up_for_a_limited_time() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let Fixture {
        repo,
        handle,
        state,
        ..
    } = fx;
    let started = Instant::now();
    handle.shutdown().await.expect("shutdown");
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(2), "{took:?}");
    assert!(took < Duration::from_secs(12), "{took:?}");
    // Open, but not locked: another daemon can use it.
    assert!(!daemon_lock_path(repo.path()).exists());
    stopping::open_store(repo.path()).expect("open");
    // And no run starts on this one any more.
    assert!(state.gate_run().await.is_err());
}

#[tokio::test]
async fn a_thread_that_hangs_does_not_hold_the_process_up() {
    let (release, hang) = mpsc::channel::<()>();
    let started = Instant::now();
    let daemon = async move {
        tokio::task::spawn_blocking(move || hang.recv());
        Ok("stopped")
    };
    let result = stopping::on_own_runtime(daemon).await;
    assert_eq!(result.expect("result"), "stopped");
    let took = started.elapsed();
    assert!(took < Duration::from_secs(10), "{took:?}");
    drop(release);
}

#[tokio::test]
async fn a_daemon_that_panics_is_an_error() {
    async fn daemon() -> Result<()> {
        panic!("on purpose")
    }
    let err = stopping::on_own_runtime(daemon()).await.expect_err("panic");
    assert!(err.to_string().contains("panicked"), "{err}");
}
