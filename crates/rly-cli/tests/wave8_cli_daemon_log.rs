//! The test support itself: a test that fails with a daemon running says what the daemon logged.

mod common;

use std::process::Command;

use common::daemon::Daemon;
use common::{run_rly_ok, FixtureOptions, TestRepo};

/// Set only by the test below. Without it the other one has nothing to do.
const FAIL: &str = "RLY_TEST_FAIL_WITH_A_DAEMON";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fails_when_it_is_told_to() {
    if std::env::var_os(FAIL).is_none() {
        return;
    }
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);
    let _daemon = Daemon::start(&repo.root).await;
    panic!("as told");
}

#[test]
fn a_failed_test_prints_the_log_of_its_daemon() {
    let output = Command::new(std::env::current_exe().expect("this test program"))
        .args(["--exact", "fails_when_it_is_told_to"])
        .env(FAIL, "1")
        .output()
        .expect("run this test program again");
    assert!(!output.status.success(), "it was told to fail");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let (_, log) = said
        .split_once("--- rlyd.log, the last ")
        .unwrap_or_else(|| panic!("no log in:\n{said}"));
    assert!(log.contains("rlyd started"), "{said}");
}
