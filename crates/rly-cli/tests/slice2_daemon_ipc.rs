mod common;

use std::fs;
use std::time::Duration;

use common::start_daemon;
use common::{run_rly_ok, FixtureOptions, TestRepo};
use futures_util::StreamExt;
use reqwest::StatusCode;
use rly_core::{
    daemon_lock_path, now_ms, BusSendRequest, DaemonEvent, DaemonLockInfo, DaemonStatusResponse,
    HealthResponse, JsonRpcRequest, JsonRpcResponse, CHANNEL_TEAM_DECISIONS, DEFAULT_DAEMON_HOST,
    ROUTE_BUS_MESSAGES, ROUTE_BUS_SEND, ROUTE_HEALTH, ROUTE_RPC, ROUTE_STATUS,
};
use rly_daemon::{read_live_daemon_lock, reap_stale_lock, DaemonConfig};
use serde_json::json;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header::AUTHORIZATION, HeaderValue};
use tokio_tungstenite::tungstenite::Message;

fn init_relay_repo() -> TestRepo {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);
    repo
}

fn dead_pid() -> u32 {
    // Spawn a short-lived process and wait for it to exit so we have a guaranteed-dead OS PID.
    #[cfg(windows)]
    let mut child = std::process::Command::new("cmd")
        .args(["/C", "exit", "0"])
        .spawn()
        .expect("spawn short-lived cmd");
    #[cfg(not(windows))]
    let mut child = std::process::Command::new("sh")
        .args(["-c", "exit 0"])
        .spawn()
        .expect("spawn short-lived sh");

    let pid = child.id();
    let _ = child.wait();
    pid
}

#[tokio::test]
async fn daemon_ipc_auth_rpc_ws_and_clean_shutdown() {
    let repo = init_relay_repo();

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.host = DEFAULT_DAEMON_HOST.to_string();
    cfg.port = 0;

    let handle = start_daemon(cfg).await.expect("start_daemon on port 0");
    let lock = handle.lock_info().clone();
    let operator = common::operator_lock(&lock);

    assert_eq!(lock.host, "127.0.0.1");
    assert!(lock.port > 0, "ephemeral port must be non-zero");
    assert_eq!(lock.pid, std::process::id());
    assert!(
        lock.token.len() >= 32,
        "bearer token must be at least 32 chars, got {}",
        lock.token.len()
    );

    // Verify .relay/daemon.json exists and matches lock_info
    let lock_path = daemon_lock_path(&repo.root);
    assert!(
        lock_path.exists(),
        ".relay/daemon.json must exist while daemon is running"
    );
    let disk_lock: DaemonLockInfo =
        serde_json::from_str(&fs::read_to_string(&lock_path).expect("read daemon.json"))
            .expect("parse daemon.json");
    assert_eq!(disk_lock.port, lock.port);
    assert_eq!(disk_lock.token, lock.token);

    let live_lock = read_live_daemon_lock(&repo.root)
        .expect("read_live_daemon_lock")
        .expect("expected live daemon lock");
    assert_eq!(live_lock.port, lock.port);

    let client = reqwest::Client::new();
    let base = lock.base_url();

    // 1. Unauthenticated and wrong-token requests must return 401
    let unauth_status = client
        .get(format!("{base}{ROUTE_STATUS}"))
        .send()
        .await
        .expect("send unauth status");
    assert_eq!(unauth_status.status(), StatusCode::UNAUTHORIZED);

    let wrong_token_status = client
        .get(format!("{base}{ROUTE_STATUS}"))
        .bearer_auth("wrong-token-0000")
        .send()
        .await
        .expect("send wrong-token status");
    assert_eq!(wrong_token_status.status(), StatusCode::UNAUTHORIZED);

    let unauth_rpc = client
        .post(format!("{base}{ROUTE_RPC}"))
        .json(&JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(1),
            method: "status".to_string(),
            params: json!({}),
        })
        .send()
        .await
        .expect("send unauth rpc");
    assert_eq!(unauth_rpc.status(), StatusCode::UNAUTHORIZED);

    // 2. Valid bearer token returns 200 on /health and /api/v1/status
    let health_resp = client
        .get(format!("{base}{ROUTE_HEALTH}"))
        .bearer_auth(&lock.token)
        .send()
        .await
        .expect("send health");
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health: HealthResponse = health_resp.json().await.expect("parse HealthResponse");
    assert_eq!(health.pid, lock.pid);

    let status_resp = client
        .get(format!("{base}{ROUTE_STATUS}"))
        .bearer_auth(&lock.token)
        .send()
        .await
        .expect("send status");
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status: DaemonStatusResponse = status_resp
        .json()
        .await
        .expect("parse DaemonStatusResponse");
    assert_eq!(status.port, lock.port);

    // 3. JSON-RPC 2.0 POST /rpc
    let rpc_resp = client
        .post(format!("{base}{ROUTE_RPC}"))
        .bearer_auth(&operator.token)
        .json(&JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(42),
            method: "status".to_string(),
            params: json!({}),
        })
        .send()
        .await
        .expect("send authorized rpc");
    assert_eq!(rpc_resp.status(), StatusCode::OK);
    let rpc_body: JsonRpcResponse = rpc_resp.json().await.expect("parse JsonRpcResponse");
    assert_eq!(rpc_body.jsonrpc, "2.0");
    assert_eq!(rpc_body.id, json!(42));
    assert!(
        rpc_body.error.is_none(),
        "unexpected JSON-RPC error: {:?}",
        rpc_body.error
    );
    assert!(rpc_body.result.is_some(), "JSON-RPC result must be present");

    // 4. WebSocket GET /ws streaming of DaemonEvent::BusMessage on #team-decisions
    let mut ws_req = lock
        .ws_url()
        .into_client_request()
        .expect("build ws request");
    ws_req.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", operator.token)).expect("auth header"),
    );
    let (mut ws_stream, ws_http_resp) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect to /ws with bearer token");
    assert_eq!(ws_http_resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    let decision_text = "All API DTOs must remain backwards-compatible";
    let bus_resp = client
        .post(format!("{base}{ROUTE_BUS_SEND}"))
        .bearer_auth(&operator.token)
        .json(&BusSendRequest {
            channel: CHANNEL_TEAM_DECISIONS.to_string(),
            body: decision_text.to_string(),
            from_agent: Some("lead-architect".to_string()),
            state_node_id: None,
            pinned: true,
        })
        .send()
        .await
        .expect("post to #team-decisions");
    assert_eq!(bus_resp.status(), StatusCode::OK);

    // Read WebSocket frames until we observe the BusMessage for #team-decisions
    let received_event = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = ws_stream.next().await {
            let msg = frame.expect("ws frame");
            if let Message::Text(text) = msg {
                if let Ok(DaemonEvent::BusMessage { message }) =
                    serde_json::from_str::<DaemonEvent>(&text)
                {
                    if message.channel == CHANNEL_TEAM_DECISIONS && message.body == decision_text {
                        return Some(message);
                    }
                }
            }
        }
        None
    })
    .await
    .expect("timed out waiting for DaemonEvent::BusMessage over /ws")
    .expect("ws stream ended before BusMessage arrived");

    assert!(
        received_event.pinned,
        "#team-decisions message must be pinned"
    );
    assert_eq!(received_event.from_agent, "lead-architect");

    // Verify GET /api/v1/bus/messages returns the persisted message
    let list_resp = client
        .get(format!("{base}{ROUTE_BUS_MESSAGES}"))
        .bearer_auth(&lock.token)
        .query(&[("channel", CHANNEL_TEAM_DECISIONS)])
        .send()
        .await
        .expect("list bus messages");
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_body = list_resp.text().await.expect("bus messages text");
    assert!(
        list_body.contains(decision_text),
        "persisted bus messages should contain decision text: {list_body}"
    );

    drop(ws_stream);

    // 5. Clean shutdown removes .relay/daemon.json
    handle.shutdown().await.expect("clean daemon shutdown");
    assert!(
        !lock_path.exists(),
        ".relay/daemon.json must be removed on clean shutdown"
    );
}

#[tokio::test]
async fn stale_daemon_lock_is_detected_and_reaped() {
    let repo = init_relay_repo();
    let lock_path = daemon_lock_path(&repo.root);

    let stale = DaemonLockInfo {
        pid: dead_pid(),
        host: DEFAULT_DAEMON_HOST.to_string(),
        port: 59999,
        token: "stale-dead-token-0123456789abcdef".to_string(),
        repo_root: repo.root.clone(),
        started_at_ms: now_ms().saturating_sub(60_000),
        version: "0.1.0".to_string(),
        operator_lock: None,
    };
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).expect("create .relay dir");
    }
    fs::write(
        &lock_path,
        serde_json::to_string_pretty(&stale).expect("serialize stale lock"),
    )
    .expect("write stale daemon.json");

    assert!(lock_path.exists());
    assert!(
        read_live_daemon_lock(&repo.root)
            .expect("read_live_daemon_lock")
            .is_none(),
        "dead PID lock must not be reported as live"
    );

    let reaped = reap_stale_lock(&repo.root).expect("reap_stale_lock");
    assert!(reaped, "reap_stale_lock should return true for dead PID");
    assert!(
        !lock_path.exists(),
        "stale .relay/daemon.json must be removed after reap_stale_lock"
    );

    // Also verify starting a new daemon succeeds when a stale lock is present
    fs::write(
        &lock_path,
        serde_json::to_string_pretty(&stale).expect("re-write stale lock"),
    )
    .expect("re-write stale daemon.json");

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg)
        .await
        .expect("start_daemon should reap stale lock and start cleanly");
    assert_eq!(handle.lock_info().pid, std::process::id());

    handle.shutdown().await.expect("shutdown after stale reap");
    assert!(!lock_path.exists());
}
