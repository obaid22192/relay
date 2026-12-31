mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use common::start_daemon;
use common::{
    resolve_workspace_path, rly_bin, run_rly_ok, write_file_utf8, FixtureOptions, TestRepo,
};
use reqwest::StatusCode;
use rly_core::{BusSendRequest, CHANNEL_AST_ALERTS, CHANNEL_TEAM_DECISIONS, ROUTE_BUS_SEND};
use rly_daemon::DaemonConfig;
use serde_json::{json, Value};

fn send_mcp_line(stdin: &mut impl Write, payload: &Value) {
    let line = serde_json::to_string(payload).expect("serialize MCP JSON-RPC");
    writeln!(stdin, "{line}").expect("write MCP line to stdin");
    stdin.flush().expect("flush MCP stdin");
}

fn read_mcp_response(reader: &mut BufReader<impl std::io::Read>, expected_id: i64) -> Value {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read MCP stdout line");
        assert!(
            n > 0,
            "MCP server closed stdout unexpectedly before id={expected_id}"
        );
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed)
            .unwrap_or_else(|e| panic!("invalid JSON from MCP stdout: {e}\nline={trimmed}"));
        if val.get("id").and_then(|v| v.as_i64()) == Some(expected_id) {
            return val;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_stdio_tools_and_hook_pre_edit() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);
    run_rly_ok(
        &repo.root,
        &[
            "ws",
            "create",
            "ws-worker",
            "--agent",
            "worker-auth",
            "--cli",
            "claude",
        ],
    );

    let ws_path = resolve_workspace_path(&repo.root, "ws-worker");
    write_file_utf8(
        &ws_path.join("src/auth.rs"),
        "pub fn verify_token(user_id: &str, token: &str) -> bool { !user_id.is_empty() && token.starts_with(\"tok_\") }\n",
    );

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();

    // The agent the bridge speaks for. Its CLI is a mock; the bridge gets its token.
    let mocks = tempfile::tempdir().expect("mock dir");
    let operator = common::operator_lock(&lock);
    let own = common::agent::running_agent(
        &operator,
        mocks.path(),
        "worker-auth",
        rly_core::AgentRole::Worker,
        Some("ws-worker"),
    )
    .await;

    // Drive `rly mcp serve` over real stdin/stdout pipes
    let mut mcp_child = Command::new(rly_bin())
        .args([
            "mcp",
            "serve",
            "--agent",
            "worker-auth",
            "--workspace",
            "ws-worker",
            "--role",
            "worker",
        ])
        .current_dir(&repo.root)
        .env(rly_core::ENV_AGENT_TOKEN, &own)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn `rly mcp serve`");

    let mut stdin = mcp_child.stdin.take().expect("mcp stdin");
    let stdout = mcp_child.stdout.take().expect("mcp stdout");
    let mut reader = BufReader::new(stdout);

    // 1. initialize
    send_mcp_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "relay-qa", "version": "0.1.0" }
            }
        }),
    );
    let init_resp = read_mcp_response(&mut reader, 1);
    assert!(
        init_resp.get("error").is_none(),
        "initialize returned error: {init_resp}"
    );
    assert!(init_resp.get("result").is_some());

    // 2. notifications/initialized
    send_mcp_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );

    // 3. tools/list
    send_mcp_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    );
    let list_resp = read_mcp_response(&mut reader, 2);
    let tools = list_resp["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("expected result.tools array, got: {list_resp}"));
    let tool_names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
        .collect();
    for required in [
        "rly_checkpoint",
        "rly_rewind",
        "rly_fork",
        "rly_bus_post",
        "rly_bus_read",
        "rly_handoff",
        "rly_team_control",
    ] {
        assert!(
            tool_names.contains(&required),
            "tools/list missing `{required}`: {tool_names:?}"
        );
    }

    // 4. tools/call -> rly_bus_post (pinning #team-decisions)
    let decision_msg = "Always validate bearer tokens in constant time";
    send_mcp_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "rly_bus_post",
                "arguments": {
                    "target": CHANNEL_TEAM_DECISIONS,
                    "message": decision_msg,
                    "pin_decision": true
                }
            }
        }),
    );
    let post_resp = read_mcp_response(&mut reader, 3);
    // A Worker's pin waits for the operator (`KNOWN-LIMITS.md` 6.11 c): the tool says so, and
    // the message is pinned when the operator approves.
    let held = serde_json::to_string(&post_resp).unwrap();
    assert!(
        post_resp["result"].get("isError").and_then(|v| v.as_bool()) == Some(true)
            && held.contains("approval_required"),
        "a Worker's pin must wait for the operator: {post_resp}"
    );
    let http = reqwest::Client::new();
    let pending: Vec<rly_core::PendingApproval> = http
        .get(format!("{}{}", lock.base_url(), rly_core::ROUTE_APPROVALS))
        .bearer_auth(&operator.token)
        .send()
        .await
        .expect("GET approvals")
        .json()
        .await
        .expect("approvals");
    assert_eq!(pending.len(), 1, "{pending:?}");
    let resolve = format!(
        "{}{}/{}/resolve",
        lock.base_url(),
        rly_core::ROUTE_APPROVALS,
        pending[0].id
    );
    let approved = http
        .post(resolve)
        .bearer_auth(&operator.token)
        .json(&json!({ "approve": true }))
        .send()
        .await
        .expect("resolve");
    assert!(approved.status().is_success(), "{:?}", approved.status());

    // 5. tools/call -> rly_bus_read (#team-decisions)
    send_mcp_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "rly_bus_read",
                "arguments": {
                    "channel": CHANNEL_TEAM_DECISIONS
                }
            }
        }),
    );
    let read_resp = read_mcp_response(&mut reader, 4);
    let read_str = serde_json::to_string(&read_resp).unwrap();
    assert!(
        read_str.contains(decision_msg),
        "rly_bus_read should return posted #team-decisions message: {read_resp}"
    );

    // 6. tools/call -> rly_checkpoint
    send_mcp_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "rly_checkpoint",
                "arguments": {
                    "summary": "mcp checkpoint verify_token",
                    "ready_for_gate": false
                }
            }
        }),
    );
    let ckpt_resp = read_mcp_response(&mut reader, 5);
    assert!(
        ckpt_resp.get("error").is_none()
            && ckpt_resp["result"].get("isError").and_then(|v| v.as_bool()) != Some(true),
        "rly_checkpoint failed: {ckpt_resp}"
    );

    // 7. tools/call -> rly_team_control must reject non-Lead role
    send_mcp_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "rly_team_control",
                "arguments": {
                    "action": "pause",
                    "target_agent_id": "worker-auth",
                    "reason": "unauthorized worker attempt"
                }
            }
        }),
    );
    let ctrl_resp = read_mcp_response(&mut reader, 6);
    let is_rejected = ctrl_resp.get("error").is_some()
        || ctrl_resp["result"].get("isError").and_then(|v| v.as_bool()) == Some(true);
    assert!(
        is_rejected,
        "rly_team_control must reject non-Lead role, got: {ctrl_resp}"
    );

    drop(stdin);
    let _ = mcp_child.wait();

    // 8. Verify `rly hook pre-edit` returns pinned #team-decisions and active #ast-alerts
    let client = reqwest::Client::new();
    let alert_msg = "Soft-lease alert: src/auth.rs::verify_token is currently active in ws-other";
    let alert_resp = client
        .post(format!("{}{}", lock.base_url(), ROUTE_BUS_SEND))
        .bearer_auth(&operator.token)
        .json(&BusSendRequest {
            channel: CHANNEL_AST_ALERTS.to_string(),
            body: alert_msg.to_string(),
            from_agent: Some("rly-gate".to_string()),
            state_node_id: None,
            pinned: false,
        })
        .send()
        .await
        .expect("post #ast-alerts");
    assert_eq!(alert_resp.status(), StatusCode::OK);

    let hook_out = run_rly_ok(
        &repo.root,
        &[
            "hook",
            "pre-edit",
            "--file",
            "src/auth.rs",
            "--agent",
            "worker-auth",
        ],
    );
    assert!(
        hook_out.stdout.contains(decision_msg),
        "hook pre-edit output must contain pinned #team-decisions:\n{}",
        hook_out.stdout
    );
    assert!(
        hook_out.stdout.contains(alert_msg),
        "hook pre-edit output must contain active #ast-alerts:\n{}",
        hook_out.stdout
    );

    handle.shutdown().await.expect("shutdown daemon");
}
