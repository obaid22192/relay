//! Wave 8: `rly daemon stop` while a verification command hangs. `rlyd` ends, and when its
//! `daemon.json` is gone, the next one can start.

mod common;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use common::daemon::Daemon;
use common::{
    default_rust_fixture_config, resolve_workspace_path, run_rly_ok, FixtureOptions, TestRepo,
};
use rly_core::{
    daemon_lock_path, relay_db_path, shadow_dir, GateAutomationConfig, RelayConfig, SemanticConfig,
};

/// Says in the shadow workspace that it runs, and does not end by itself for ten minutes.
fn hanging_command() -> &'static str {
    if cfg!(windows) {
        "echo x> started.flag & ping -n 600 127.0.0.1 >nul"
    } else {
        "echo x > started.flag; sleep 600 & sleep 600"
    }
}

fn wait_until(what: &str, limit: Duration, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < limit, "{what}: not within {limit:?}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn log_of_the_database(root: &Path) -> bool {
    relay_db_path(root).with_extension("db-wal").exists()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_during_a_hanging_verification_ends_the_daemon_and_frees_the_database() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(RelayConfig {
            semantic: SemanticConfig {
                enabled: false,
                ..Default::default()
            },
            gate: GateAutomationConfig {
                auto_run: true,
                ..Default::default()
            },
            ..default_rust_fixture_config(hanging_command())
        }),
        ..Default::default()
    });
    let root = &repo.root;
    run_rly_ok(root, &["init"]);
    let daemon = Daemon::start(root).await;
    run_rly_ok(root, &["ws", "create", "ws-hang"]);
    fs::write(
        resolve_workspace_path(root, "ws-hang").join("new.txt"),
        "x\n",
    )
    .expect("write");
    run_rly_ok(root, &["checkpoint", "ws-hang", "-m", "hangs", "--ready"]);
    let flag = shadow_dir(root).join("started.flag");
    wait_until("the verification runs", Duration::from_secs(60), || {
        flag.exists()
    });
    assert!(log_of_the_database(root));

    // `rly daemon stop`, then at most 15 s for the process.
    let started = Instant::now();
    let stop = std::thread::spawn(move || daemon.stop());
    wait_until("daemon.json goes", Duration::from_secs(20), || {
        !daemon_lock_path(root).exists()
    });
    // Its last user removes it, after the database itself is written.
    let still_open = log_of_the_database(root);
    stop.join().expect("rlyd ends");
    println!("stopped in {:?}", started.elapsed());
    assert!(
        !still_open,
        "daemon.json was gone before the database was closed"
    );

    Daemon::start(root).await.stop();
}
