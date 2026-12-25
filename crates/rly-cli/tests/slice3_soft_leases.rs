mod common;

use std::time::{Duration, Instant};

use common::start_daemon;
use common::{
    resolve_workspace_path, run_rly_json, run_rly_ok, run_rly_with_stdin_and_env, write_file_utf8,
    TestRepo,
};
use futures_util::StreamExt;
use reqwest::StatusCode;
use rly_core::{
    daemon_lock_path, format_semantic_alert, AgentMessage, DaemonEvent, GateAutomationConfig,
    HookPreEditRequest, HookPreEditResponse, JsonRpcRequest, JsonRpcResponse, LeaseCollisionKind,
    LeaseReleaseRequest, LeaseReleaseResponse, LeaseTouchRequest, LeaseTouchResponse,
    LeasesResponse, RelayConfig, SemanticAlert, SemanticConfig, CHANNEL_AST_ALERTS, ROUTE_ALERTS,
    ROUTE_BUS_MESSAGES, ROUTE_HOOK_PRE_EDIT, ROUTE_LEASES, ROUTE_LEASES_RELEASE,
    ROUTE_LEASES_TOUCH, ROUTE_RPC, RPC_ALERTS_LIST, RPC_LEASES_LIST,
};
use rly_daemon::DaemonConfig;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header::AUTHORIZATION, HeaderValue};
use tokio_tungstenite::tungstenite::Message;

async fn recv_matching_ws_event<F>(
    ws_stream: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    timeout: Duration,
    mut predicate: F,
) -> Option<DaemonEvent>
where
    F: FnMut(&DaemonEvent) -> bool,
{
    tokio::time::timeout(timeout, async {
        while let Some(frame) = ws_stream.next().await {
            let Ok(Message::Text(text)) = frame else {
                continue;
            };
            if let Ok(ev) = serde_json::from_str::<DaemonEvent>(&text) {
                if predicate(&ev) {
                    return Some(ev);
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn soft_leases_ts_touch_watcher_pre_edit_alerts_ws_and_cli() {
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

    // Connect WebSocket listener before triggering lease/alert events
    let mut ws_req = lock.ws_url().into_client_request().expect("ws request");
    ws_req.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", operator.token)).expect("auth header"),
    );
    let (mut ws_stream, ws_resp) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect /ws");
    assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    let original_session_ts = std::fs::read_to_string(ws_auth_path.join("src/auth/session.ts"))
        .expect("read original session.ts");

    // 1. worker-auth edits UserSession and calls POST /api/v1/leases/touch
    let edited_session_ts = r#"export interface UserSession {
  userId: string;
  token: string;
  scope: string;
}

export function createSession(userId: string, token: string): UserSession {
  return { userId, token, scope: "default" };
}
"#;
    write_file_utf8(&ws_auth_path.join("src/auth/session.ts"), edited_session_ts);

    let touch_resp = client
        .post(format!("{base}{ROUTE_LEASES_TOUCH}"))
        .bearer_auth(&operator.token)
        .json(&LeaseTouchRequest {
            workspace: "ws-auth".to_string(),
            file_path: "src/auth/session.ts".to_string(),
        })
        .send()
        .await
        .expect("POST /api/v1/leases/touch");
    assert_eq!(touch_resp.status(), StatusCode::OK);
    let touched: LeaseTouchResponse = touch_resp.json().await.expect("parse LeaseTouchResponse");
    assert!(
        touched
            .leases
            .iter()
            .any(|l| l.symbol_name == "UserSession" && l.file_path == "src/auth/session.ts"),
        "expected UserSession lease after touch, got {:?}",
        touched.leases
    );

    // Verify GET /api/v1/leases + query filters + JSON-RPC leases.list
    let leases_resp = client
        .get(format!("{base}{ROUTE_LEASES}"))
        .bearer_auth(&lock.token)
        .query(&[("agent_id", "worker-auth")])
        .send()
        .await
        .expect("GET /api/v1/leases");
    assert_eq!(leases_resp.status(), StatusCode::OK);
    let leases_body: LeasesResponse = leases_resp.json().await.expect("parse LeasesResponse");
    assert!(
        leases_body.leases.iter().any(|l| {
            l.agent_id == "worker-auth"
                && l.file_path == "src/auth/session.ts"
                && l.symbol_name == "UserSession"
        }),
        "GET /api/v1/leases missing UserSession lease: {:?}",
        leases_body.leases
    );

    let rpc_leases = client
        .post(format!("{base}{ROUTE_RPC}"))
        .bearer_auth(&lock.token)
        .json(&JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(101),
            method: RPC_LEASES_LIST.to_string(),
            params: json!({ "workspace": "ws-auth" }),
        })
        .send()
        .await
        .expect("RPC leases.list");
    assert_eq!(rpc_leases.status(), StatusCode::OK);
    let rpc_leases_body: JsonRpcResponse = rpc_leases.json().await.expect("parse rpc leases");
    assert!(
        rpc_leases_body.error.is_none(),
        "RPC leases.list error: {:?}",
        rpc_leases_body.error
    );
    let rpc_leases_str = serde_json::to_string(&rpc_leases_body.result).unwrap();
    assert!(rpc_leases_str.contains("UserSession"));

    // WebSocket must deliver DaemonEvent::LeaseUpdated
    let lease_ev = recv_matching_ws_event(&mut ws_stream, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            DaemonEvent::LeaseUpdated {
                agent_id,
                file_path,
                leases,
                ..
            } if agent_id == "worker-auth"
                && file_path == "src/auth/session.ts"
                && leases.iter().any(|l| l.symbol_name == "UserSession")
        )
    })
    .await;
    assert!(
        lease_ev.is_some(),
        "expected DaemonEvent::LeaseUpdated for UserSession over /ws"
    );

    let expected_alert = format_semantic_alert("worker-auth", "UserSession", "src/auth/session.ts");
    assert_eq!(
        expected_alert,
        "SEMANTIC ALERT: 'worker-auth' holds an active lease on 'UserSession' \
         (modified in src/auth/session.ts). Check rly-bus or coordinate before editing."
    );

    // 2. POST /api/v1/hook/pre-edit for worker-checkout on src/auth/session.ts (SameFile)
    let same_file_resp = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-checkout".to_string(),
            file_path: Some("src/auth/session.ts".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-checkout".to_string()),
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("pre-edit SameFile");
    assert_eq!(same_file_resp.status(), StatusCode::OK);
    let same_file: HookPreEditResponse = same_file_resp
        .json()
        .await
        .expect("parse HookPreEditResponse");
    assert!(
        same_file.allow,
        "soft leases must allow edit when block_on_collision=false"
    );
    assert!(
        same_file.collisions.iter().any(|c| {
            c.kind == LeaseCollisionKind::SameFile
                && c.lease.symbol_name == "UserSession"
                && c.message == expected_alert
        }),
        "expected SameFile collision on UserSession, got {:?}",
        same_file.collisions
    );
    assert!(
        same_file.injected_context.contains(&expected_alert),
        "injected_context must contain exact spec SEMANTIC ALERT:\n{}",
        same_file.injected_context
    );

    // 3. POST /api/v1/hook/pre-edit for worker-checkout on src/auth/session.ts with symbols=["UserSession"] (DirectSymbol)
    let direct_resp = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-checkout".to_string(),
            file_path: Some("src/auth/session.ts".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-checkout".to_string()),
            symbols: vec!["UserSession".to_string()],
        })
        .send()
        .await
        .expect("pre-edit DirectSymbol");
    assert_eq!(direct_resp.status(), StatusCode::OK);
    let direct: HookPreEditResponse = direct_resp.json().await.expect("parse DirectSymbol");
    assert!(
        direct.collisions.iter().any(|c| {
            c.kind == LeaseCollisionKind::DirectSymbol && c.lease.symbol_name == "UserSession"
        }),
        "expected DirectSymbol collision when symbols=[\"UserSession\"], got {:?}",
        direct.collisions
    );

    // 4. POST /api/v1/hook/pre-edit for worker-checkout on src/checkout.ts (ImportCoupled)
    let import_resp = client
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
        .expect("pre-edit ImportCoupled");
    assert_eq!(import_resp.status(), StatusCode::OK);
    let import_body: HookPreEditResponse = import_resp.json().await.expect("parse ImportCoupled");
    assert!(import_body.allow);
    assert!(
        import_body.collisions.iter().any(|c| {
            c.kind == LeaseCollisionKind::ImportCoupled
                && c.lease.symbol_name == "UserSession"
                && c.message == expected_alert
        }),
        "expected ImportCoupled collision on UserSession for src/checkout.ts, got {:?}",
        import_body.collisions
    );
    assert!(
        import_body.injected_context.contains(&expected_alert),
        "ImportCoupled injected_context must contain exact spec SEMANTIC ALERT:\n{}",
        import_body.injected_context
    );

    // 5. Verify WebSocket delivered DaemonEvent::SemanticAlert
    let alert_ev = recv_matching_ws_event(&mut ws_stream, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            DaemonEvent::SemanticAlert { alert }
                if alert.holder_agent_id == "worker-auth"
                    && alert.target_agent_id == "worker-checkout"
                    && alert.symbol_name == "UserSession"
                    && alert.message == expected_alert
        )
    })
    .await;
    assert!(
        alert_ev.is_some(),
        "expected DaemonEvent::SemanticAlert over /ws for worker-checkout"
    );

    // 6. Verify #ast-alerts bus channel and GET /api/v1/alerts + RPC alerts.list
    let bus_resp = client
        .get(format!("{base}{ROUTE_BUS_MESSAGES}"))
        .bearer_auth(&lock.token)
        .query(&[("channel", CHANNEL_AST_ALERTS)])
        .send()
        .await
        .expect("GET #ast-alerts");
    assert_eq!(bus_resp.status(), StatusCode::OK);
    let bus_msgs: Vec<AgentMessage> = bus_resp.json().await.expect("parse bus messages");
    assert!(
        bus_msgs.iter().any(|m| m.body.contains(&expected_alert)),
        "#ast-alerts channel must contain exact SEMANTIC ALERT, got {:?}",
        bus_msgs
    );

    let alerts_resp = client
        .get(format!("{base}{ROUTE_ALERTS}"))
        .bearer_auth(&lock.token)
        .query(&[("agent_id", "worker-checkout")])
        .send()
        .await
        .expect("GET /api/v1/alerts");
    assert_eq!(alerts_resp.status(), StatusCode::OK);
    let alerts: Vec<SemanticAlert> = alerts_resp.json().await.expect("parse Vec<SemanticAlert>");
    assert!(
        alerts
            .iter()
            .any(|a| a.symbol_name == "UserSession" && a.message == expected_alert),
        "GET /api/v1/alerts must include UserSession alert, got {:?}",
        alerts
    );

    let rpc_alerts = client
        .post(format!("{base}{ROUTE_RPC}"))
        .bearer_auth(&lock.token)
        .json(&JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(102),
            method: RPC_ALERTS_LIST.to_string(),
            params: json!({ "agent_id": "worker-checkout" }),
        })
        .send()
        .await
        .expect("RPC alerts.list");
    assert_eq!(rpc_alerts.status(), StatusCode::OK);
    let rpc_alerts_body: JsonRpcResponse = rpc_alerts.json().await.expect("parse rpc alerts");
    assert!(rpc_alerts_body.error.is_none());
    assert!(serde_json::to_string(&rpc_alerts_body.result)
        .unwrap()
        .contains("UserSession"));

    // 7. Holder itself gets NO collision
    let self_resp = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-auth".to_string(),
            file_path: Some("src/auth/session.ts".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-auth".to_string()),
            symbols: vec!["UserSession".to_string()],
        })
        .send()
        .await
        .expect("pre-edit holder self");
    assert_eq!(self_resp.status(), StatusCode::OK);
    let self_body: HookPreEditResponse = self_resp.json().await.expect("parse self pre-edit");
    assert!(
        self_body.collisions.is_empty(),
        "lease holder must never collide with its own lease, got {:?}",
        self_body.collisions
    );

    // 8. Unrelated file gets NO collision
    let unrelated_resp = client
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
        .expect("pre-edit unrelated");
    assert_eq!(unrelated_resp.status(), StatusCode::OK);
    let unrelated_body: HookPreEditResponse = unrelated_resp.json().await.expect("parse unrelated");
    assert!(
        unrelated_body.collisions.is_empty(),
        "unrelated file must have no collisions, got {:?}",
        unrelated_body.collisions
    );

    // 9. CLI: `rly leases --json`, `rly alerts --json`, `rly hook pre-edit --format text|claude`, `rly hook post-edit`
    let cli_leases = run_rly_json(&repo.root, &["leases", "--json"]);
    assert!(
        cli_leases.to_string().contains("UserSession"),
        "`rly leases --json` must list UserSession: {cli_leases}"
    );

    let cli_alerts = run_rly_json(&repo.root, &["alerts", "--json"]);
    assert!(
        cli_alerts.to_string().contains("UserSession"),
        "`rly alerts --json` must list UserSession alert: {cli_alerts}"
    );

    let hook_text = run_rly_ok(
        &repo.root,
        &[
            "hook",
            "pre-edit",
            "--agent",
            "worker-checkout",
            "--workspace",
            "ws-checkout",
            "--file",
            "src/checkout.ts",
            "--format",
            "text",
        ],
    );
    assert!(
        hook_text.stdout.contains(&expected_alert),
        "`rly hook pre-edit --format text` must output SEMANTIC ALERT:\n{}",
        hook_text.stdout
    );

    let checkout_abs = ws_checkout_path.join("src/checkout.ts");
    let claude_stdin = json!({
        "tool_name": "Edit",
        "tool_input": {
            "file_path": checkout_abs.to_string_lossy()
        }
    })
    .to_string();
    let hook_claude = run_rly_with_stdin_and_env(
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
        &claude_stdin,
        &[],
    );
    assert!(
        hook_claude.status.success(),
        "`rly hook pre-edit --format claude` must exit 0, stderr: {}",
        hook_claude.stderr
    );
    let claude_json: Value = serde_json::from_str(hook_claude.stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "expected valid Claude PreToolUse JSON on stdout: {e}\nstdout={}",
            hook_claude.stdout
        )
    });
    assert_eq!(
        claude_json["hookSpecificOutput"]["hookEventName"], "PreToolUse",
        "unexpected Claude hook JSON: {claude_json}"
    );
    assert!(
        claude_json["hookSpecificOutput"]
            .get("permissionDecision")
            .is_none(),
        "warn-mode soft lease must NOT emit permissionDecision (would bypass Claude Code's permission prompt): {claude_json}"
    );
    let additional_ctx = claude_json["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_else(|| {
            panic!("warn-mode Claude hook JSON must deliver additionalContext: {claude_json}")
        });
    assert!(
        additional_ctx.contains(&expected_alert),
        "Claude hook additionalContext must deliver SEMANTIC ALERT to the model: {claude_json}"
    );

    // Env fallback: RLY_AGENT_ID + RLY_WORKSPACE_ID without --agent / --workspace flags
    let hook_env_fallback = run_rly_with_stdin_and_env(
        &repo.root,
        &["hook", "pre-edit", "--format", "claude"],
        &claude_stdin,
        &[
            ("RLY_AGENT_ID", "worker-checkout"),
            ("RLY_WORKSPACE_ID", "ws-checkout"),
        ],
    );
    assert!(hook_env_fallback.status.success());
    assert!(
        hook_env_fallback.stdout.contains(&expected_alert),
        "hook pre-edit must resolve agent/workspace from RLY_AGENT_ID/RLY_WORKSPACE_ID env vars: {}",
        hook_env_fallback.stdout
    );

    // Allowed edit with no collisions and no pinned decisions emits nothing in --format claude
    let unrelated_stdin = json!({
        "tool_name": "Edit",
        "tool_input": {
            "file_path": ws_checkout_path.join("src/unrelated.ts").to_string_lossy()
        }
    })
    .to_string();
    let hook_claude_clean = run_rly_with_stdin_and_env(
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
    assert!(hook_claude_clean.status.success());
    assert!(
        hook_claude_clean.stdout.trim().is_empty(),
        "claude hook must emit nothing when allowed with no context, got: {}",
        hook_claude_clean.stdout
    );

    // `rly hook post-edit` acquires lease immediately (independent of watcher) and is silent / exit 0
    write_file_utf8(
        &ws_checkout_path.join("src/unrelated.ts"),
        "export const APP_VERSION = \"2.0.0\";\n",
    );
    let post_stdin = json!({
        "tool_name": "Edit",
        "tool_input": {
            "file_path": ws_checkout_path.join("src/unrelated.ts").to_string_lossy()
        }
    })
    .to_string();
    // The hook runs in the agent's session, with the agent's token.
    let mocks = tempfile::tempdir().expect("mock dir");
    let own = common::agent::running_agent(
        &operator,
        mocks.path(),
        "worker-checkout",
        rly_core::AgentRole::Worker,
        Some("ws-checkout"),
    )
    .await;
    let post_out = run_rly_with_stdin_and_env(
        &repo.root,
        &[
            "hook",
            "post-edit",
            "--agent",
            "worker-checkout",
            "--workspace",
            "ws-checkout",
        ],
        &post_stdin,
        &[(rly_core::ENV_AGENT_TOKEN, own.as_str())],
    );
    assert!(
        post_out.status.success(),
        "`rly hook post-edit` must exit 0: {}",
        post_out.stderr
    );
    assert!(
        post_out.stdout.trim().is_empty(),
        "`rly hook post-edit` must be silent on stdout, got: {}",
        post_out.stdout
    );

    let checkout_leases: LeasesResponse = client
        .get(format!("{base}{ROUTE_LEASES}"))
        .bearer_auth(&lock.token)
        .query(&[("workspace", "ws-checkout")])
        .send()
        .await
        .expect("GET ws-checkout leases")
        .json()
        .await
        .expect("parse ws-checkout leases");
    assert!(
        checkout_leases
            .leases
            .iter()
            .any(|l| l.file_path == "src/unrelated.ts" && l.symbol_name == "APP_VERSION"),
        "`rly hook post-edit` must acquire APP_VERSION lease, got {:?}",
        checkout_leases.leases
    );

    // 10. Revert src/auth/session.ts -> lease released
    write_file_utf8(
        &ws_auth_path.join("src/auth/session.ts"),
        &original_session_ts,
    );
    let revert_resp: LeaseTouchResponse = client
        .post(format!("{base}{ROUTE_LEASES_TOUCH}"))
        .bearer_auth(&operator.token)
        .json(&LeaseTouchRequest {
            workspace: "ws-auth".to_string(),
            file_path: "src/auth/session.ts".to_string(),
        })
        .send()
        .await
        .expect("touch reverted file")
        .json()
        .await
        .expect("parse revert touch");
    assert!(
        revert_resp.leases.is_empty(),
        "reverting file to base must release all leases on that file, got {:?}",
        revert_resp.leases
    );

    // Explicit release endpoint
    let rel_resp: LeaseReleaseResponse = client
        .post(format!("{base}{ROUTE_LEASES_RELEASE}"))
        .bearer_auth(&operator.token)
        .json(&LeaseReleaseRequest {
            workspace: "ws-checkout".to_string(),
            file_path: None,
        })
        .send()
        .await
        .expect("release ws-checkout leases")
        .json()
        .await
        .expect("parse release response");
    assert!(rel_resp.released >= 1);

    // 11. `notify` watcher path: plain file write (NO touch call) acquires lease within <= 10s
    let watcher_edit = r#"export interface UserSession {
  userId: string;
  token: string;
}

export function createSession(userId: string, token: string): UserSession {
  return { userId: userId.trim(), token: token.trim() };
}
"#;
    write_file_utf8(&ws_auth_path.join("src/auth/session.ts"), watcher_edit);

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut watched_found = false;
    while Instant::now() < deadline {
        let resp: LeasesResponse = client
            .get(format!("{base}{ROUTE_LEASES}"))
            .bearer_auth(&lock.token)
            .query(&[("workspace", "ws-auth")])
            .send()
            .await
            .expect("poll leases")
            .json()
            .await
            .expect("parse poll leases");
        if resp
            .leases
            .iter()
            .any(|l| l.file_path == "src/auth/session.ts" && l.symbol_name == "createSession")
        {
            watched_found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        watched_found,
        "notify watcher did not acquire `createSession` lease within 10s of plain file write"
    );

    drop(ws_stream);
    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());

    // 12. Hooks MUST fail open (exit 0, allow) when no daemon is running
    let no_daemon_text = run_rly_ok(
        &repo.root,
        &[
            "hook",
            "pre-edit",
            "--agent",
            "worker-checkout",
            "--file",
            "src/checkout.ts",
            "--format",
            "text",
        ],
    );
    assert!(no_daemon_text.status.success());

    let no_daemon_claude = run_rly_with_stdin_and_env(
        &repo.root,
        &[
            "hook",
            "pre-edit",
            "--agent",
            "worker-checkout",
            "--format",
            "claude",
        ],
        &claude_stdin,
        &[],
    );
    assert!(
        no_daemon_claude.status.success(),
        "claude pre-edit hook must fail open with exit 0 when daemon is absent"
    );
    assert!(
        !no_daemon_claude.stdout.contains("\"deny\""),
        "fail-open hook must never deny: {}",
        no_daemon_claude.stdout
    );

    let no_daemon_post = run_rly_with_stdin_and_env(
        &repo.root,
        &[
            "hook",
            "post-edit",
            "--agent",
            "worker-checkout",
            "--workspace",
            "ws-checkout",
        ],
        &post_stdin,
        &[],
    );
    assert!(
        no_daemon_post.status.success(),
        "post-edit hook must fail open with exit 0 when daemon is absent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn soft_leases_rust_fixture_import_coupled_and_block_on_collision() {
    let config = RelayConfig {
        semantic: SemanticConfig {
            enabled: true,
            watch_debounce_ms: 100,
            block_on_collision: true,
        },
        gate: GateAutomationConfig {
            auto_run: false,
            self_heal: false,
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

    // worker-auth modifies UserSession in Rust src/auth/session.rs
    write_file_utf8(
        &ws_auth_path.join("src/auth/session.rs"),
        r#"pub struct UserSession {
    pub user_id: String,
    pub token: String,
    pub tenant_id: String,
}

pub fn verify_session(session: &UserSession) -> bool {
    !session.user_id.is_empty() && session.token.starts_with("tok_")
}
"#,
    );

    let touch_resp = client
        .post(format!("{base}{ROUTE_LEASES_TOUCH}"))
        .bearer_auth(&operator.token)
        .json(&LeaseTouchRequest {
            workspace: "ws-auth".to_string(),
            file_path: "src/auth/session.rs".to_string(),
        })
        .send()
        .await
        .expect("touch Rust session.rs");
    assert_eq!(touch_resp.status(), StatusCode::OK);
    let touched: LeaseTouchResponse = touch_resp.json().await.expect("parse touch");
    assert!(
        touched
            .leases
            .iter()
            .any(|l| l.symbol_name == "UserSession"),
        "expected UserSession lease on src/auth/session.rs, got {:?}",
        touched.leases
    );

    let expected_alert = format_semantic_alert("worker-auth", "UserSession", "src/auth/session.rs");

    // worker-checkout pre-edits src/checkout.rs -> ImportCoupled collision AND allow = false
    let resp = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-checkout".to_string(),
            file_path: Some("src/checkout.rs".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-checkout".to_string()),
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("pre-edit checkout.rs");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: HookPreEditResponse = resp.json().await.expect("parse HookPreEditResponse");
    assert!(
        !body.allow,
        "block_on_collision=true must return allow=false on ImportCoupled collision"
    );
    assert!(
        body.collisions.iter().any(|c| {
            c.kind == LeaseCollisionKind::ImportCoupled
                && c.lease.symbol_name == "UserSession"
                && c.message == expected_alert
        }),
        "expected Rust ImportCoupled collision on UserSession, got {:?}",
        body.collisions
    );
    assert!(body.injected_context.contains(&expected_alert));

    // CLI `--format claude` must emit permissionDecision = "deny" when block_on_collision = true
    let claude_stdin = json!({
        "tool_name": "Edit",
        "tool_input": {
            "file_path": ws_checkout_path.join("src/checkout.rs").to_string_lossy()
        }
    })
    .to_string();
    let claude_out = run_rly_with_stdin_and_env(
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
        &claude_stdin,
        &[],
    );
    assert!(claude_out.status.success());
    let claude_json: Value =
        serde_json::from_str(claude_out.stdout.trim()).expect("valid claude JSON");
    assert_eq!(
        claude_json["hookSpecificOutput"]["permissionDecision"], "deny",
        "block_on_collision=true must produce permissionDecision=deny: {claude_json}"
    );

    // Unrelated file is still allowed
    let ok_resp: HookPreEditResponse = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-checkout".to_string(),
            file_path: Some("src/unrelated.rs".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-checkout".to_string()),
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("pre-edit unrelated.rs")
        .json()
        .await
        .expect("parse unrelated.rs");
    assert!(ok_resp.allow);
    assert!(ok_resp.collisions.is_empty());

    // Holder itself is still allowed
    let self_resp: HookPreEditResponse = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-auth".to_string(),
            file_path: Some("src/auth/session.rs".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: Some("ws-auth".to_string()),
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("pre-edit self")
        .json()
        .await
        .expect("parse self");
    assert!(self_resp.allow);
    assert!(self_resp.collisions.is_empty());

    handle.shutdown().await.expect("shutdown daemon");
}
