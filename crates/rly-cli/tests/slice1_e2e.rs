mod common;

use std::process::Command;

use common::{
    checkpoint_and_get_state, default_rust_fixture_config, git_head_commit_message,
    git_status_porcelain, git_tree_sha_of_ref, list_state_nodes, read_file_utf8,
    resolve_workspace_path, run_rly_json, run_rly_ok, write_file_utf8, FixtureOptions, TestRepo,
};
use rly_core::{GateRunOutcome, PromoteResult, VerificationState, SHADOW_MAIN_REF};

#[test]
fn slice1_exit_criteria_cross_file_break_quarantine_and_promote() {
    let config = default_rust_fixture_config("cargo check");
    assert_eq!(config.verification.command, "cargo check");
    assert_eq!(config.verification.max_parallel_verifiers, 1);

    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(config),
        ..Default::default()
    });

    // Initialize Relay
    run_rly_ok(&repo.root, &["init"]);

    // Spin up 2 parallel workspaces
    run_rly_ok(
        &repo.root,
        &[
            "ws",
            "create",
            "ws-broken",
            "--agent",
            "worker-auth",
            "--cli",
            "claude",
        ],
    );
    run_rly_ok(
        &repo.root,
        &[
            "ws",
            "create",
            "ws-good",
            "--agent",
            "worker-billing",
            "--cli",
            "agy",
        ],
    );

    let ws_broken = resolve_workspace_path(&repo.root, "ws-broken");
    let ws_good = resolve_workspace_path(&repo.root, "ws-good");

    // In ws-broken: introduce a cross-file signature break in src/auth.rs without updating src/checkout.rs
    write_file_utf8(
        &ws_broken.join("src/auth.rs"),
        r#"pub fn verify_token(user_id: &str, token: &str, scope: &str) -> bool {
    !user_id.is_empty() && token.starts_with("tok_") && !scope.is_empty()
}
"#,
    );
    let broken_state = checkpoint_and_get_state(
        &repo.root,
        "ws-broken",
        "add required scope param to verify_token",
        true,
        Some("worker-auth"),
        Some("claude"),
    );
    assert!(broken_state.ready_for_gate);

    // In ws-good: add valid passing src/billing.rs wired into src/lib.rs
    write_file_utf8(
        &ws_good.join("src/billing.rs"),
        r#"pub fn calculate_fee_cents(amount_cents: u64) -> u64 {
    amount_cents / 50
}
"#,
    );
    write_file_utf8(
        &ws_good.join("src/lib.rs"),
        r#"pub mod auth;
pub mod billing;
pub mod checkout;

pub fn health_check() -> bool {
    checkout::process_checkout("u1", "tok_ok", 100).is_ok()
        && billing::calculate_fee_cents(100) == 2
}
"#,
    );
    let good_state = checkpoint_and_get_state(
        &repo.root,
        "ws-good",
        "add billing module and wire into lib",
        true,
        Some("worker-billing"),
        Some("agy"),
    );
    assert!(good_state.ready_for_gate);

    // Run Shadow Gate
    let gate_val = run_rly_json(&repo.root, &["gate", "run", "--json"]);
    let outcome: GateRunOutcome = serde_json::from_value(gate_val.clone())
        .unwrap_or_else(|e| panic!("failed to deserialize GateRunOutcome: {e}\n{gate_val}"));

    let broken_res = outcome
        .processed
        .iter()
        .find(|c| c.state_node_id == broken_state.id)
        .unwrap_or_else(|| {
            panic!(
                "missing ws-broken candidate {} in gate outcome: {outcome:?}",
                broken_state.id
            )
        });
    let good_res = outcome
        .processed
        .iter()
        .find(|c| c.state_node_id == good_state.id)
        .unwrap_or_else(|| {
            panic!(
                "missing ws-good candidate {} in gate outcome: {outcome:?}",
                good_state.id
            )
        });

    // Assert ws-broken is quarantined FAILED with unambiguous blame & real rustc diagnostics
    match &broken_res.state {
        VerificationState::Failed(report) => {
            assert_eq!(broken_res.state.status_label(), "FAILED");
            assert_ne!(report.exit_code, 0);
            assert_eq!(
                report.blamed_workspace_id.as_deref(),
                Some(broken_state.workspace_id.as_str()),
                "blamed_workspace_id must unambiguously blame ws-broken"
            );
            assert_eq!(
                report.blamed_state_id.as_deref(),
                Some(broken_state.id.as_str()),
                "blamed_state_id must unambiguously blame broken_state"
            );
            let combined_diag = format!("{}\n{}", report.stdout, report.stderr);
            assert!(
                combined_diag.contains("error")
                    && (combined_diag.contains("verify_token")
                        || combined_diag.contains("E0061")
                        || combined_diag.contains("argument")),
                "expected real rustc diagnostics for signature mismatch, got:\n{combined_diag}"
            );
        }
        other => panic!("expected ws-broken to be FAILED, got {other:?}"),
    }

    // Assert ws-good is VERIFIED_INTEGRATED advancing refs/relay/shadow/main
    match &good_res.state {
        VerificationState::Integrated(report) => {
            assert_eq!(good_res.state.status_label(), "VERIFIED_INTEGRATED");
            assert_eq!(report.exit_code, 0);
            assert_eq!(
                good_res.shadow_tree_sha.as_deref(),
                Some(outcome.shadow_main_tree_sha.as_str())
            );
        }
        other => panic!("expected ws-good to be VERIFIED_INTEGRATED, got {other:?}"),
    }

    let shadow_tree = git_tree_sha_of_ref(&repo.root, SHADOW_MAIN_REF);
    assert_eq!(
        shadow_tree, outcome.shadow_main_tree_sha,
        "refs/relay/shadow/main must advance to verified shadow_main_tree_sha"
    );

    // Verify `rly log --json` persisted both outcomes
    let nodes = list_state_nodes(&repo.root);
    let logged_broken = nodes.iter().find(|n| n.id == broken_state.id).unwrap();
    let logged_good = nodes.iter().find(|n| n.id == good_state.id).unwrap();
    assert_eq!(logged_broken.verification.status_label(), "FAILED");
    assert_eq!(
        logged_good.verification.status_label(),
        "VERIFIED_INTEGRATED"
    );

    // Promote verified work to canonical branch
    let promote_val = run_rly_json(&repo.root, &["promote", "--team", "relay-wave1", "--json"]);
    let promote_res: PromoteResult = serde_json::from_value(promote_val.clone())
        .unwrap_or_else(|e| panic!("failed to deserialize PromoteResult: {e}\n{promote_val}"));

    assert!(
        promote_res.promoted_state_ids.contains(&good_state.id),
        "promoted_state_ids should include ws-good state"
    );
    assert!(
        !promote_res.promoted_state_ids.contains(&broken_state.id),
        "promoted_state_ids must NOT include quarantined ws-broken state"
    );

    // Assert canonical git status is clean and canonical git log -1 has all 5 trailers
    assert!(
        git_status_porcelain(&repo.root).trim().is_empty(),
        "canonical git status must be clean after promote"
    );

    let commit_msg = git_head_commit_message(&repo.root);
    for required_trailer in [
        "Agent-Id:",
        "Agent-Cli:",
        "Team-Blueprint:",
        "Verified-By:",
        "Relay-State:",
    ] {
        assert!(
            commit_msg.contains(required_trailer),
            "promoted commit missing trailer `{required_trailer}` in:\n{commit_msg}"
        );
    }
    assert!(
        commit_msg.contains("worker-billing"),
        "Agent-Id trailer should reference worker-billing in:\n{commit_msg}"
    );
    assert!(
        commit_msg.contains("agy"),
        "Agent-Cli trailer should reference agy in:\n{commit_msg}"
    );
    assert!(
        commit_msg.contains("relay-wave1"),
        "Team-Blueprint trailer should reference relay-wave1 in:\n{commit_msg}"
    );
    assert!(
        commit_msg.contains(&good_state.id),
        "Relay-State trailer should reference good_state id {} in:\n{commit_msg}",
        good_state.id
    );

    // Assert canonical tree has ws-good's changes and NONE of ws-broken's changes
    assert!(
        repo.root.join("src/billing.rs").exists(),
        "canonical repo must contain ws-good's src/billing.rs"
    );
    let canonical_lib = read_file_utf8(&repo.root.join("src/lib.rs"));
    assert!(
        canonical_lib.contains("pub mod billing;"),
        "canonical src/lib.rs must include ws-good's billing module"
    );
    let canonical_auth = read_file_utf8(&repo.root.join("src/auth.rs"));
    assert!(
        !canonical_auth.contains("scope: &str"),
        "canonical src/auth.rs must contain NONE of ws-broken's changes"
    );

    // Canonical repo should build cleanly
    let check_out = Command::new("cargo")
        .arg("check")
        .current_dir(&repo.root)
        .output()
        .expect("run cargo check on promoted canonical repo");
    assert!(
        check_out.status.success(),
        "promoted canonical repo must pass cargo check:\n{}",
        String::from_utf8_lossy(&check_out.stderr)
    );
}

#[test]
fn textual_conflict_quarantine_e2e() {
    let config = default_rust_fixture_config("cargo check");
    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(config),
        ..Default::default()
    });

    run_rly_ok(&repo.root, &["init"]);
    run_rly_ok(
        &repo.root,
        &[
            "ws", "create", "ws-first", "--agent", "worker-1", "--cli", "claude",
        ],
    );
    run_rly_ok(
        &repo.root,
        &[
            "ws",
            "create",
            "ws-second",
            "--agent",
            "worker-2",
            "--cli",
            "agy",
        ],
    );

    let ws_first = resolve_workspace_path(&repo.root, "ws-first");
    let ws_second = resolve_workspace_path(&repo.root, "ws-second");

    // Both workspaces edit the exact same lines of src/auth.rs in incompatible ways
    write_file_utf8(
        &ws_first.join("src/auth.rs"),
        r#"pub fn verify_token(user_id: &str, token: &str) -> bool {
    user_id.len() >= 2 && token.starts_with("tok_v1_")
}
"#,
    );
    let first_state = checkpoint_and_get_state(
        &repo.root,
        "ws-first",
        "auth prefix v1",
        true,
        Some("worker-1"),
        Some("claude"),
    );

    write_file_utf8(
        &ws_second.join("src/auth.rs"),
        r#"pub fn verify_token(user_id: &str, token: &str) -> bool {
    user_id.len() >= 3 && token.starts_with("tok_v2_")
}
"#,
    );
    let second_state = checkpoint_and_get_state(
        &repo.root,
        "ws-second",
        "auth prefix v2",
        true,
        Some("worker-2"),
        Some("agy"),
    );

    let gate_val = run_rly_json(&repo.root, &["gate", "run", "--json"]);
    let outcome: GateRunOutcome = serde_json::from_value(gate_val.clone())
        .unwrap_or_else(|e| panic!("failed to deserialize GateRunOutcome: {e}\n{gate_val}"));

    let first_res = outcome
        .processed
        .iter()
        .find(|c| c.state_node_id == first_state.id)
        .expect("ws-first candidate in outcome");
    let second_res = outcome
        .processed
        .iter()
        .find(|c| c.state_node_id == second_state.id)
        .expect("ws-second candidate in outcome");

    assert!(
        matches!(first_res.state, VerificationState::Integrated(_)),
        "first candidate should integrate cleanly, got {:?}",
        first_res.state
    );

    match &second_res.state {
        VerificationState::Conflict(report) => {
            assert_eq!(second_res.state.status_label(), "CONFLICT");
            assert!(
                report
                    .conflicts
                    .iter()
                    .any(|c| c.file_path.contains("auth.rs")),
                "conflict report should identify src/auth.rs, got {:?}",
                report
            );
            if let Some(ref blamed_ws) = report.blamed_workspace_id {
                assert_eq!(blamed_ws, &second_state.workspace_id);
            }
            if let Some(ref blamed_st) = report.blamed_state_id {
                assert_eq!(blamed_st, &second_state.id);
            }
        }
        other => panic!("expected ws-second to be quarantined as CONFLICT, got {other:?}"),
    }

    // Shadow main must remain at ws-first's integrated tree
    let shadow_tree = git_tree_sha_of_ref(&repo.root, SHADOW_MAIN_REF);
    assert_eq!(
        Some(shadow_tree.as_str()),
        first_res.shadow_tree_sha.as_deref()
    );

    // Promote should promote ws-first and exclude conflicted ws-second
    let promote_val = run_rly_json(&repo.root, &["promote", "--team", "relay-wave1", "--json"]);
    let promote_res: PromoteResult = serde_json::from_value(promote_val).expect("PromoteResult");
    assert!(promote_res.promoted_state_ids.contains(&first_state.id));
    assert!(!promote_res.promoted_state_ids.contains(&second_state.id));

    let canonical_auth = read_file_utf8(&repo.root.join("src/auth.rs"));
    assert!(canonical_auth.contains("tok_v1_"));
    assert!(!canonical_auth.contains("tok_v2_"));
    assert!(git_status_porcelain(&repo.root).trim().is_empty());
}
