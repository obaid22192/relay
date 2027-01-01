//! Wave 8, `KNOWN-LIMITS.md` 2.11: `rly gate run --forget-reverify` forgets what refused promotes
//! asked for, with and without a daemon, and runs nothing.

mod common;

use common::daemon::Daemon;
use common::{
    checkpoint_and_get_state, default_rust_fixture_config, fast_rust_verify_cmd,
    resolve_workspace_path, run_git_ok, run_rly, run_rly_json, run_rly_ok, write_file_utf8,
    FixtureOptions, TestRepo,
};
use rly_core::GateRunOutcome;
use serde_json::json;

/// A repository where a promote was refused because `main` moved, which asks for a re-verification.
fn refused_promote() -> TestRepo {
    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(default_rust_fixture_config(fast_rust_verify_cmd())),
        ..Default::default()
    });
    run_rly_ok(&repo.root, &["init"]);
    run_rly_ok(&repo.root, &["ws", "create", "ws-a"]);
    let workspace = resolve_workspace_path(&repo.root, "ws-a");
    write_file_utf8(&workspace.join("FEATURE.md"), "from the worker\n");
    checkpoint_and_get_state(&repo.root, "ws-a", "add feature", true, None, None);
    run_rly_ok(&repo.root, &["gate", "run"]);

    write_file_utf8(&repo.root.join("NOTES.md"), "after the gate run\n");
    run_git_ok(&repo.root, &["add", "NOTES.md"]);
    run_git_ok(&repo.root, &["commit", "-m", "docs: notes"]);
    refuse_promote(&repo);
    repo
}

fn refuse_promote(repo: &TestRepo) {
    let refused = run_rly(&repo.root, &["promote"]);
    let said = format!("{}{}", refused.stdout, refused.stderr);
    assert!(!refused.status.success(), "{said}");
    assert!(said.contains("Promote conflict"), "{said}");
}

/// What a gate run verifies with nothing queued: the re-verifications that are asked for.
fn run_gate(repo: &TestRepo) -> usize {
    let outcome = run_rly_json(&repo.root, &["gate", "run", "--json"]);
    let outcome: GateRunOutcome = serde_json::from_value(outcome).expect("GateRunOutcome");
    outcome.processed.len()
}

fn forget(repo: &TestRepo) -> String {
    run_rly_ok(&repo.root, &["gate", "run", "--forget-reverify"]).stdout
}

#[test]
fn a_forgotten_request_is_not_verified_and_a_refused_promote_asks_again() {
    let repo = refused_promote();
    let said = forget(&repo);
    assert!(said.contains("Forgot 1 requested"), "{said}");
    assert_eq!(run_gate(&repo), 0);
    let said = forget(&repo);
    assert!(said.contains("nothing to forget"), "{said}");

    refuse_promote(&repo);
    let counted = run_rly_json(&repo.root, &["gate", "run", "--forget-reverify", "--json"]);
    assert_eq!(counted, json!({ "forgotten": 1 }));

    // Without it the request is served.
    refuse_promote(&repo);
    assert_eq!(run_gate(&repo), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_daemon_forgets_them_too() {
    let repo = refused_promote();
    let daemon = Daemon::start(&repo.root).await;
    let said = forget(&repo);
    assert!(said.contains("Forgot 1 requested"), "{said}");
    assert_eq!(run_gate(&repo), 0);
    daemon.stop();
}
