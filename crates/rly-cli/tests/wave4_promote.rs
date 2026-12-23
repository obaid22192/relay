mod common;

use std::time::{Duration, Instant};

use common::{
    fast_rust_verify_cmd, resolve_workspace_path, run_git_ok, run_rly_json, run_rly_ok,
    write_file_utf8, TestRepo,
};
use rly_core::{
    daemon_lock_path, GateAutomationConfig, GateStatus, PromoteResult, RelayConfig, SemanticConfig,
    VerificationConfig, ROUTE_GATE_STATUS,
};
use rly_daemon::{start_daemon, DaemonConfig};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promote_to_non_checked_out_branch_preserves_shadow_main_for_subsequent_edits() {
    let config = RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
        },
        semantic: SemanticConfig {
            enabled: false,
            watch_debounce_ms: 100,
            block_on_collision: false,
        },
        gate: GateAutomationConfig {
            auto_run: true,
            self_heal: true,
            max_self_heal_attempts: 3,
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
            "ws-rel",
            "--agent",
            "worker-rel",
            "--cli",
            "claude",
        ],
    );
    let ws_path = resolve_workspace_path(&repo.root, "ws-rel");
    let main_head_before = run_git_ok(&repo.root, &["rev-parse", "main"])
        .trim()
        .to_string();

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let base = lock.base_url();
    let client = reqwest::Client::new();

    // 1. First edit to src/checkout.rs -> checkpoint ready -> auto-integrated via live daemon.
    write_file_utf8(
        &ws_path.join("src/checkout.rs"),
        r#"use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session) {
        return Err("unauthorized");
    }
    Ok(amount_cents.saturating_add(10))
}
"#,
    );
    let ckpt1_val = run_rly_json(
        &repo.root,
        &[
            "checkpoint",
            "ws-rel",
            "-m",
            "add 10 cent fee",
            "--ready",
            "--agent",
            "worker-rel",
            "--json",
        ],
    );
    let ckpt1_id = ckpt1_val["id"].as_str().expect("ckpt1 id").to_string();

    let deadline1 = Instant::now() + Duration::from_secs(15);
    loop {
        let st: GateStatus = client
            .get(format!("{base}{ROUTE_GATE_STATUS}"))
            .bearer_auth(&lock.token)
            .send()
            .await
            .expect("GET gate/status")
            .json()
            .await
            .expect("parse GateStatus");
        if st
            .integrated_nodes
            .iter()
            .any(|n| n.id == ckpt1_id && n.verification.is_integrated())
        {
            break;
        }
        assert!(
            Instant::now() < deadline1,
            "ckpt1 `{ckpt1_id}` was not integrated: {st:?}"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    // 2. Promote through the live daemon to `release` while `main` remains checked out!
    let promote1: PromoteResult = serde_json::from_value(run_rly_json(
        &repo.root,
        &["promote", "--branch", "release", "--json"],
    ))
    .expect("parse PromoteResult 1");
    assert_eq!(promote1.branch, "release");
    assert!(promote1.promoted_state_ids.contains(&ckpt1_id));
    assert_eq!(
        run_git_ok(&repo.root, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
        "main",
        "main must remain checked out"
    );
    assert_eq!(
        run_git_ok(&repo.root, &["rev-parse", "main"]).trim(),
        main_head_before,
        "main must not have moved when promoting to release"
    );

    // `main` then moves on, outside Relay. That must not drop the promoted work from shadow-main.
    write_file_utf8(&repo.root.join("NOTES.md"), "unrelated work on main\n");
    run_git_ok(&repo.root, &["add", "NOTES.md"]);
    run_git_ok(&repo.root, &["commit", "-m", "docs: unrelated commit on main"]);

    // 3. Edit the SAME line of src/checkout.rs in the same workspace and checkpoint ready.
    //    Regression: previously, after promoting everything to a non-checked-out branch, the
    //    next gate run reset shadow-main to `HEAD` (`main`), causing a false CONFLICT against
    //    the old `main` line!
    write_file_utf8(
        &ws_path.join("src/checkout.rs"),
        r#"use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session) {
        return Err("unauthorized");
    }
    Ok(amount_cents.saturating_add(25))
}
"#,
    );
    let ckpt2_val = run_rly_json(
        &repo.root,
        &[
            "checkpoint",
            "ws-rel",
            "-m",
            "bump fee to 25 cents on same line",
            "--ready",
            "--agent",
            "worker-rel",
            "--json",
        ],
    );
    let ckpt2_id = ckpt2_val["id"].as_str().expect("ckpt2 id").to_string();

    let deadline2 = Instant::now() + Duration::from_secs(15);
    loop {
        let st: GateStatus = client
            .get(format!("{base}{ROUTE_GATE_STATUS}"))
            .bearer_auth(&lock.token)
            .send()
            .await
            .expect("GET gate/status 2")
            .json()
            .await
            .expect("parse GateStatus 2");
        assert!(
            !st.conflict_nodes.iter().any(|n| n.id == ckpt2_id),
            "regression: ckpt2 `{ckpt2_id}` hit CONFLICT after promoting to non-checked-out branch `release`: {:?}",
            st.conflict_nodes
        );
        assert!(
            !st.failed_nodes.iter().any(|n| n.id == ckpt2_id),
            "ckpt2 `{ckpt2_id}` unexpectedly failed: {:?}",
            st.failed_nodes
        );
        if st
            .integrated_nodes
            .iter()
            .any(|n| n.id == ckpt2_id && n.verification.is_integrated())
        {
            break;
        }
        assert!(
            Instant::now() < deadline2,
            "ckpt2 `{ckpt2_id}` was not integrated: {st:?}"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    // 4. Promote the second edit onto `release` as well and verify the resulting file content.
    let promote2: PromoteResult = serde_json::from_value(run_rly_json(
        &repo.root,
        &["promote", "--branch", "release", "--json"],
    ))
    .expect("parse PromoteResult 2");
    assert_eq!(promote2.branch, "release");
    assert!(promote2.promoted_state_ids.contains(&ckpt2_id));
    let release_checkout = run_git_ok(&repo.root, &["show", "release:src/checkout.rs"]);
    assert!(
        release_checkout.contains("saturating_add(25)"),
        "release branch must contain the second promoted edit, got:\n{release_checkout}"
    );

    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());
}
