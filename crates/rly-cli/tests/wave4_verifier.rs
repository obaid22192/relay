mod common;

use std::time::{Duration, Instant};

use common::{resolve_workspace_path, run_rly_json, run_rly_ok, write_file_utf8, TestRepo};
use rly_core::{GateStatus, RelayConfig, VerificationConfig};

/// The verification shell exits 0 at once but leaves a child that holds its output pipes for a
/// minute. `rly gate run` must not wait for that child: the timeout is 5 s.
#[test]
fn gate_run_does_not_wait_for_a_background_child_of_the_verifier() {
    let command = if cfg!(windows) {
        "start /b ping -n 60 127.0.0.1 & exit /b 0"
    } else {
        "sleep 60 & exit 0"
    };
    let config = RelayConfig {
        verification: VerificationConfig {
            command: command.to_string(),
            timeout_secs: 5,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
        },
        ..Default::default()
    };
    let repo = TestRepo::new_rust_session_fixture(config);
    run_rly_ok(&repo.root, &["init"]);
    run_rly_ok(
        &repo.root,
        &[
            "ws",
            "create",
            "ws-bg",
            "--agent",
            "worker-bg",
            "--cli",
            "claude",
        ],
    );
    write_file_utf8(
        &resolve_workspace_path(&repo.root, "ws-bg").join("src/unrelated.rs"),
        "pub const VERSION: &str = \"0.2.0\";\n",
    );
    let checkpoint = run_rly_json(
        &repo.root,
        &[
            "checkpoint",
            "ws-bg",
            "-m",
            "bg child",
            "--ready",
            "--agent",
            "worker-bg",
            "--json",
        ],
    );
    let id = checkpoint["id"]
        .as_str()
        .expect("checkpoint id")
        .to_string();

    let started = Instant::now();
    run_rly_ok(&repo.root, &["gate", "run"]);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(20),
        "`rly gate run` waited {elapsed:?} for a background child (timeout_secs = 5)"
    );

    let status: GateStatus =
        serde_json::from_value(run_rly_json(&repo.root, &["gate", "status", "--json"]))
            .expect("parse GateStatus");
    assert!(
        status.integrated_nodes.iter().any(|n| n.id == id),
        "the shell exited 0, so the candidate must be integrated: {status:#?}"
    );
}
