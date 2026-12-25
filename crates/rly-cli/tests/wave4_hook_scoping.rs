mod common;

use common::start_daemon;
use common::{
    resolve_workspace_path, run_rly_ok, run_rly_with_stdin_and_env, write_file_utf8, TestRepo,
};
use reqwest::StatusCode;
use rly_core::{
    daemon_lock_path, format_semantic_alert, BusSendRequest, GateAutomationConfig,
    HookPreEditRequest, HookPreEditResponse, LeaseCollisionKind, LeaseTouchRequest, RelayConfig,
    SemanticConfig, CHANNEL_TEAM_DECISIONS, ROUTE_BUS_SEND, ROUTE_HOOK_PRE_EDIT,
    ROUTE_LEASES_TOUCH,
};
use rly_daemon::DaemonConfig;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_edit_scopes_alerts_to_target_file_suppressing_stale_alerts_on_unrelated_files() {
    let config = RelayConfig {
        semantic: SemanticConfig {
            enabled: true,
            watch_debounce_ms: 100,
            block_on_collision: false,
        },
        gate: GateAutomationConfig {
            auto_run: false,
            self_heal: false,
            max_self_heal_attempts: 3,
        },
        ..Default::default()
    };

    let repo = TestRepo::new_ts_auth_checkout_fixture(config);
    run_rly_ok(&repo.root, &["init"]);
    run_rly_ok(
        &repo.root,
        &[
            "ws",
            "create",
            "ws-auth",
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
            "ws-checkout",
            "--agent",
            "worker-checkout",
            "--cli",
            "claude",
        ],
    );

    let ws_auth_path = resolve_workspace_path(&repo.root, "ws-auth");
    let ws_checkout_path = resolve_workspace_path(&repo.root, "ws-checkout");

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let operator = common::operator_lock(&lock);
    let base = lock.base_url();
    let client = reqwest::Client::new();

    // 1. worker-auth edits UserSession in src/auth/session.ts and acquires a soft lease.
    write_file_utf8(
        &ws_auth_path.join("src/auth/session.ts"),
        r#"export interface UserSession {
  userId: string;
  token: string;
  scope: string;
}

export function createSession(userId: string, token: string): UserSession {
  return { userId, token, scope: "full" };
}
"#,
    );
    let touch_resp = client
        .post(format!("{base}{ROUTE_LEASES_TOUCH}"))
        .bearer_auth(&operator.token)
        .json(&LeaseTouchRequest {
            workspace: "ws-auth".to_string(),
            file_path: "src/auth/session.ts".to_string(),
        })
        .send()
        .await
        .expect("touch session.ts");
    assert_eq!(touch_resp.status(), StatusCode::OK);

    let expected_alert = format_semantic_alert("worker-auth", "UserSession", "src/auth/session.ts");

    // 2. worker-checkout triggers pre-edit on the COUPLED file (src/checkout.ts), which records
    //    an active `#ast-alerts` message for worker-checkout on `src/checkout.ts`.
    let coupled_resp: HookPreEditResponse = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-checkout".to_string(),
            file_path: Some("src/checkout.ts".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-checkout".to_string()),
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("pre-edit coupled file")
        .json()
        .await
        .expect("parse coupled HookPreEditResponse");
    assert!(coupled_resp.allow);
    assert!(
        coupled_resp
            .collisions
            .iter()
            .any(|c| c.kind == LeaseCollisionKind::ImportCoupled
                && c.lease.symbol_name == "UserSession"),
        "coupled file must report ImportCoupled collision: {:?}",
        coupled_resp.collisions
    );
    assert!(
        coupled_resp
            .alerts
            .iter()
            .any(|a| a.body.contains(&expected_alert)),
        "coupled file `alerts` must include the active alert for src/checkout.ts: {:?}",
        coupled_resp.alerts
    );
    assert!(
        coupled_resp.injected_context.contains(&expected_alert),
        "coupled file `injected_context` must include SEMANTIC ALERT:\n{}",
        coupled_resp.injected_context
    );

    // 3. While worker-auth's lease is STILL ACTIVE, worker-checkout edits an UNRELATED file
    //    (`src/unrelated.ts`). Neither `alerts` nor `injected_context` may carry the stale alert!
    let unrelated_resp: HookPreEditResponse = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-checkout".to_string(),
            file_path: Some("src/unrelated.ts".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-checkout".to_string()),
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("pre-edit unrelated file")
        .json()
        .await
        .expect("parse unrelated HookPreEditResponse");
    assert!(unrelated_resp.allow);
    assert!(
        unrelated_resp.collisions.is_empty(),
        "unrelated file must have zero collisions: {:?}",
        unrelated_resp.collisions
    );
    assert!(
        unrelated_resp.alerts.is_empty(),
        "unrelated file must NOT return stale `#ast-alerts` from another file: {:?}",
        unrelated_resp.alerts
    );
    assert!(
        !unrelated_resp.injected_context.contains("SEMANTIC ALERT")
            && !unrelated_resp.injected_context.contains("UserSession"),
        "unrelated file `injected_context` must contain no stale alert noise:\n{}",
        unrelated_resp.injected_context
    );

    // CLI `--format claude` on unrelated file must also remain silent (no stale alert injected).
    let unrelated_stdin = json!({
        "tool_name": "Edit",
        "tool_input": {
            "file_path": ws_checkout_path.join("src/unrelated.ts").to_string_lossy()
        }
    })
    .to_string();
    let cli_unrelated = run_rly_with_stdin_and_env(
        &repo.root,
        &[
            "hook",
            "pre-edit",
            "--agent",
            "worker-checkout",
            "--workspace",
            "ws-checkout",
            "--format",
            "claude",
        ],
        &unrelated_stdin,
        &[],
    );
    assert!(cli_unrelated.status.success());
    assert!(
        cli_unrelated.stdout.trim().is_empty(),
        "`rly hook pre-edit --format claude` on unrelated file must emit nothing, got:\n{}",
        cli_unrelated.stdout
    );

    // 4. Editing the coupled file AGAIN still receives the collision, alert, and injected context.
    let coupled_again: HookPreEditResponse = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-checkout".to_string(),
            file_path: Some(
                ws_checkout_path
                    .join("src/checkout.ts")
                    .to_string_lossy()
                    .into_owned(),
            ),
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-checkout".to_string()),
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("pre-edit coupled file again")
        .json()
        .await
        .expect("parse coupled_again");
    assert!(!coupled_again.collisions.is_empty());
    assert!(coupled_again
        .alerts
        .iter()
        .any(|a| a.body.contains(&expected_alert)));
    assert!(coupled_again.injected_context.contains(&expected_alert));

    // The warning reaches the vendors without granting anything: Claude gets only
    // `additionalContext`, `agy` gets nothing before the edit and the alert after it.
    let coupled_path = ws_checkout_path.join("src/checkout.ts");
    let hook = |format: &str, stdin: serde_json::Value| {
        let out = run_rly_with_stdin_and_env(
            &repo.root,
            &[
                "hook",
                "pre-edit",
                "--agent",
                "worker-checkout",
                "--workspace",
                "ws-checkout",
                "--format",
                format,
            ],
            &stdin.to_string(),
            &[],
        );
        assert!(out.status.success(), "{}", out.stderr);
        out.stdout
    };
    let claude: serde_json::Value = serde_json::from_str(&hook(
        "claude",
        json!({ "tool_name": "Edit", "tool_input": { "file_path": coupled_path } }),
    ))
    .expect("claude hook JSON");
    let output = &claude["hookSpecificOutput"];
    assert!(output.get("permissionDecision").is_none(), "{claude}");
    assert!(output["additionalContext"]
        .as_str()
        .is_some_and(|text| text.contains(&expected_alert)));

    let agy_call = json!({ "name": "replace_file_content", "args": { "Path": coupled_path } });
    let before = hook(
        "agy",
        json!({ "hookEventName": "PreToolUse", "toolCall": agy_call }),
    );
    assert!(
        before.trim().is_empty(),
        "a warn-mode agy PreToolUse must not send a decision: {before}"
    );
    let after: serde_json::Value = serde_json::from_str(&hook(
        "agy",
        json!({ "hookEventName": "PostToolUse", "result": "Edited.", "toolCall": agy_call }),
    ))
    .expect("agy PostToolUse hook JSON");
    assert!(after.get("decision").is_none(), "{after}");
    assert!(after["overwriteResult"]
        .as_str()
        .is_some_and(|text| text.starts_with("Edited.") && text.contains(&expected_alert)));

    // 5. Requests WITHOUT `file_path` keep legacy behaviour (still return active `#ast-alerts`).
    let no_file_resp: HookPreEditResponse = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-checkout".to_string(),
            file_path: None,
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-checkout".to_string()),
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("pre-edit without file_path")
        .json()
        .await
        .expect("parse no_file_resp");
    assert!(no_file_resp.allow);
    assert!(
        no_file_resp
            .alerts
            .iter()
            .any(|a| a.body.contains(&expected_alert)),
        "pre-edit without file_path must preserve legacy behaviour and return active `#ast-alerts`: {:?}",
        no_file_resp.alerts
    );

    // 6. Pinned `#team-decisions` STILL reach unrelated files even when stale `#ast-alerts` are filtered out.
    let invariant = "DECISION-W4: Keep unrelated modules decoupled from auth session";
    let pin_resp = client
        .post(format!("{base}{ROUTE_BUS_SEND}"))
        .bearer_auth(&operator.token)
        .json(&BusSendRequest {
            channel: CHANNEL_TEAM_DECISIONS.to_string(),
            body: invariant.to_string(),
            from_agent: Some("lead-architect".to_string()),
            state_node_id: None,
            pinned: true,
        })
        .send()
        .await
        .expect("pin decision");
    assert_eq!(pin_resp.status(), StatusCode::OK);

    let unrelated_with_decision: HookPreEditResponse = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-checkout".to_string(),
            file_path: Some("src/unrelated.ts".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-checkout".to_string()),
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("pre-edit unrelated with decision")
        .json()
        .await
        .expect("parse unrelated_with_decision");
    assert!(
        unrelated_with_decision.alerts.is_empty(),
        "stale alerts must still be excluded on unrelated file: {:?}",
        unrelated_with_decision.alerts
    );
    assert!(
        unrelated_with_decision
            .team_decisions
            .iter()
            .any(|d| d.body.contains(invariant)),
        "pinned #team-decisions must still be returned for unrelated file"
    );
    assert!(
        unrelated_with_decision.injected_context.contains(invariant)
            && !unrelated_with_decision
                .injected_context
                .contains("SEMANTIC ALERT"),
        "injected_context on unrelated file should include pinned decision without stale alert:\n{}",
        unrelated_with_decision.injected_context
    );

    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());
}

/// Found by `scripts/live-two-agent.ps1` (assertion S1.5c). `worker-checkout` edits against a
/// symbol `worker-auth` holds, so both are alerted. `worker-auth` has no collision of its own when
/// it next edits the leased file, and the alert addressed to it about that file must still reach
/// its model (PLAN-WAVE4.md 3.1 item 5: `alerts` and `injected_context`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lease_holder_is_told_about_the_coupled_edit_with_its_next_edit() {
    let config = RelayConfig {
        semantic: SemanticConfig {
            enabled: true,
            watch_debounce_ms: 100,
            block_on_collision: false,
        },
        gate: GateAutomationConfig {
            auto_run: false,
            self_heal: false,
            max_self_heal_attempts: 3,
        },
        ..Default::default()
    };
    let repo = TestRepo::new_ts_auth_checkout_fixture(config);
    run_rly_ok(&repo.root, &["init"]);
    for (workspace, agent) in [
        ("ws-auth", "worker-auth"),
        ("ws-checkout", "worker-checkout"),
    ] {
        run_rly_ok(
            &repo.root,
            &[
                "ws", "create", workspace, "--agent", agent, "--cli", "claude",
            ],
        );
    }
    let ws_auth_path = resolve_workspace_path(&repo.root, "ws-auth");
    let ws_checkout_path = resolve_workspace_path(&repo.root, "ws-checkout");

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let operator = common::operator_lock(&lock);
    let base = lock.base_url();
    let client = reqwest::Client::new();

    // The holder changes `UserSession`, then the peer changes a file that imports it.
    write_file_utf8(
        &ws_auth_path.join("src/auth/session.ts"),
        "export interface UserSession {\n  userId: string;\n  token: string;\n  scope: string;\n}\n\n\
         export function createSession(userId: string, token: string): UserSession {\n  \
         return { userId, token, scope: \"full\" };\n}\n",
    );
    write_file_utf8(
        &ws_checkout_path.join("src/checkout.ts"),
        "import { UserSession, createSession } from \"./auth/session\";\n\n\
         export function runCheckout(session: UserSession): boolean {\n  \
         return Boolean(session.userId);\n}\n\n\
         export function guestCheckout(): UserSession {\n  \
         return createSession(\"guest\", \"tok_guest\");\n}\n",
    );
    for (workspace, file) in [
        ("ws-auth", "src/auth/session.ts"),
        ("ws-checkout", "src/checkout.ts"),
    ] {
        let touched = client
            .post(format!("{base}{ROUTE_LEASES_TOUCH}"))
            .bearer_auth(&operator.token)
            .json(&LeaseTouchRequest {
                workspace: workspace.to_string(),
                file_path: file.to_string(),
            })
            .send()
            .await
            .expect("touch lease");
        assert_eq!(touched.status(), StatusCode::OK);
    }

    let resp: HookPreEditResponse = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-auth".to_string(),
            file_path: Some("src/auth/session.ts".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-auth".to_string()),
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("holder pre-edit")
        .json()
        .await
        .expect("parse holder HookPreEditResponse");
    handle.shutdown().await.expect("shutdown daemon");

    let warning = "'worker-checkout' holds an active lease on";
    assert!(
        resp.alerts.iter().any(|a| a.body.contains(warning)),
        "the holder's alert must be recorded: {resp:#?}"
    );
    assert!(
        resp.injected_context.contains(warning),
        "the holder's alert about the edited file must be injected into its model; \
         injected_context:\n{}",
        resp.injected_context
    );
}
