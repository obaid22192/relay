mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{
    read_file_utf8, resolve_workspace_path, run_rly_ok, write_file_utf8, FixtureOptions, TestRepo,
};
use reqwest::StatusCode;
use rly_core::{
    daemon_lock_path, relay_db_path, save_team_blueprint, AgentRole, ApiComputeRequest,
    BusSendRequest, ContextPolicy, EffortLevel, GovernanceMode, HandoffOutcome,
    ResolveApprovalRequest, ResolveApprovalResponse, SqliteStateStore, StateStore, TeamAgentSpec,
    TeamBlueprint, TeamMeta, TeamUpRequest, TeamUpResponse, TelemetryIngestRequest,
    TelemetryIngestResponse, TokenUsage, CHANNEL_HANDOFFS, CHANNEL_TEAM_DECISIONS,
    MAX_HANDOFF_BRIEF_TOKENS, ROUTE_BUS_MESSAGES, ROUTE_BUS_SEND, ROUTE_TEAMS_UP,
};
use rly_daemon::{start_daemon, DaemonConfig};
use rly_runtime::is_pid_alive;
use tempfile::TempDir;

fn create_mock_cli_script(dir: &Path, cli: &str, log_file: &Path) -> PathBuf {
    let log_str = log_file.to_string_lossy();
    #[cfg(windows)]
    {
        let script_path = dir.join(format!("mock_{cli}.cmd"));
        let session_id = if cli == "claude" {
            "sess_mock_claude_01"
        } else {
            "conv_mock_agy_01"
        };
        let model = if cli == "claude" {
            "sonnet"
        } else {
            "gemini-4-neon-high"
        };
        let content = format!(
            "@echo off\r\n\
             echo INVOCATION ARGS: %* >> \"{log_str}\"\r\n\
             echo {{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{session_id}\",\"model\":\"{model}\"}}\r\n\
             echo {{\"type\":\"assistant\",\"text\":\"Mock {cli} turn started\"}}\r\n\
             echo {{\"type\":\"result\",\"session_id\":\"{session_id}\",\"result\":\"Mock {cli} turn complete\",\"is_error\":false,\"total_cost_usd\":0.01,\"usage\":{{\"input_tokens\":500,\"output_tokens\":100}}}}\r\n\
             ping -n 30 127.0.0.1 > nul\r\n"
        );
        fs::write(&script_path, content).expect("write Windows mock .cmd script");
        script_path
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let script_path = dir.join(format!("mock_{cli}.sh"));
        let session_id = if cli == "claude" {
            "sess_mock_claude_01"
        } else {
            "conv_mock_agy_01"
        };
        let model = if cli == "claude" {
            "sonnet"
        } else {
            "gemini-4-neon-high"
        };
        let content = format!(
            "#!/usr/bin/env sh\n\
             printf 'INVOCATION ARGS: %s\\n' \"$*\" >> \"{log_str}\"\n\
             echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{session_id}\",\"model\":\"{model}\"}}'\n\
             echo '{{\"type\":\"assistant\",\"text\":\"Mock {cli} turn started\"}}'\n\
             echo '{{\"type\":\"result\",\"session_id\":\"{session_id}\",\"result\":\"Mock {cli} turn complete\",\"is_error\":false,\"total_cost_usd\":0.01,\"usage\":{{\"input_tokens\":500,\"output_tokens\":100}}}}'\n\
             sleep 30\n"
        );
        fs::write(&script_path, content).expect("write Unix mock .sh script");
        let mut perms = fs::metadata(&script_path).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod +x");
        script_path
    }
}

fn build_cross_vendor_blueprint(name: &str, mode: GovernanceMode) -> TeamBlueprint {
    TeamBlueprint {
        team: TeamMeta {
            name: name.to_string(),
            description: "Slice 2 E2E cross-vendor claude + agy squad".to_string(),
            mode,
        },
        agents: vec![
            TeamAgentSpec {
                name: "lead-architect".to_string(),
                role: AgentRole::Lead,
                cli: "agy".to_string(),
                default_model: "gemini-4-neon-high".to_string(),
                default_effort: EffortLevel::High,
                can_spawn: true,
                can_adjust_compute: true,
                persistent: true,
                context_policy: Some(ContextPolicy {
                    warn_at: 0.70,
                    compact_at: 0.85,
                    strategy: "auto_handoff_respawn".to_string(),
                }),
            },
            TeamAgentSpec {
                name: "worker-backend".to_string(),
                role: AgentRole::Worker,
                cli: "claude".to_string(),
                default_model: "sonnet".to_string(),
                default_effort: EffortLevel::Medium,
                can_spawn: false,
                can_adjust_compute: true,
                persistent: false,
                context_policy: Some(ContextPolicy {
                    warn_at: 0.70,
                    compact_at: 0.85,
                    strategy: "auto_handoff_respawn".to_string(),
                }),
            },
        ],
    }
}

fn wait_for_log_contains(log_path: &Path, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(contents) = fs::read_to_string(log_path) {
            if contents.contains(needle) {
                return contents;
            }
        }
        if Instant::now() >= deadline {
            let current = fs::read_to_string(log_path).unwrap_or_default();
            panic!(
                "timed out waiting for `{needle}` in {}; current contents:\n{current}",
                log_path.display()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice2_exit_criteria_autonomous_handoff_and_cross_vendor_escalation() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);

    let blueprint = build_cross_vendor_blueprint("slice2-e2e", GovernanceMode::Autonomous);
    save_team_blueprint(&repo.root, "slice2-e2e", &blueprint).expect("save team blueprint");

    let mock_dir = TempDir::new().expect("mock scripts dir");
    let claude_log = mock_dir.path().join("claude_invocations.log");
    let agy_log = mock_dir.path().join("agy_invocations.log");
    let mock_claude = create_mock_cli_script(mock_dir.path(), "claude", &claude_log);
    let mock_agy = create_mock_cli_script(mock_dir.path(), "agy", &agy_log);

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    cfg.team = Some("slice2-e2e".to_string());
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let base = lock.base_url();
    let client = reqwest::Client::new();

    // 1. Boot the cross-vendor squad via POST /api/v1/teams/up with cli_binary_overrides
    let mut overrides = BTreeMap::new();
    overrides.insert("claude".to_string(), mock_claude.clone());
    overrides.insert("agy".to_string(), mock_agy.clone());

    let up_resp = client
        .post(format!("{base}{ROUTE_TEAMS_UP}"))
        .bearer_auth(&lock.token)
        .json(&TeamUpRequest {
            team_name: "slice2-e2e".to_string(),
            initial_objective: Some("Implement OAuth2 PKCE and pass Shadow Gate".to_string()),
            cli_binary_overrides: overrides,
            dry_run: false,
        })
        .send()
        .await
        .expect("POST /api/v1/teams/up");
    assert_eq!(up_resp.status(), StatusCode::OK);
    let team_up: TeamUpResponse = up_resp.json().await.expect("parse TeamUpResponse");
    assert_eq!(team_up.agents.len(), 2);

    let worker_info = team_up
        .agents
        .iter()
        .find(|a| a.agent_id == "worker-backend")
        .expect("worker-backend must be spawned");
    let initial_worker_pid = worker_info.pid.expect("worker-backend must have OS PID");
    let mut spawned_pids = vec![initial_worker_pid];
    for a in &team_up.agents {
        if let Some(pid) = a.pid {
            spawned_pids.push(pid);
        }
    }

    // 2. Pin architectural invariant to #team-decisions
    let invariant = "DECISION-01: All auth tokens must use constant-time comparison";
    let bus_resp = client
        .post(format!("{base}{ROUTE_BUS_SEND}"))
        .bearer_auth(&lock.token)
        .json(&BusSendRequest {
            channel: CHANNEL_TEAM_DECISIONS.to_string(),
            body: invariant.to_string(),
            from_agent: Some("lead-architect".to_string()),
            state_node_id: None,
            pinned: true,
        })
        .send()
        .await
        .expect("pin #team-decisions");
    assert_eq!(bus_resp.status(), StatusCode::OK);

    // 3. Write real file edits in worker-backend's workspace
    let worker_ws_path = resolve_workspace_path(&repo.root, &worker_info.workspace_id);
    let edited_auth_content = r#"pub fn verify_token(user_id: &str, token: &str) -> bool {
    // DECISION-01: constant-time check placeholder
    !user_id.is_empty() && token.len() >= 8 && token.starts_with("tok_")
}
"#;
    write_file_utf8(&worker_ws_path.join("src/auth.rs"), edited_auth_content);

    // 4. Trigger autonomous context-threshold handoff (utilization 0.90 >= compact_at 0.85)
    let telemetry_resp = client
        .post(format!("{base}/api/v1/agents/worker-backend/telemetry"))
        .bearer_auth(&lock.token)
        .json(&TelemetryIngestRequest {
            usage: Some(TokenUsage {
                input_tokens: 170_000,
                output_tokens: 10_000,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                context_window: 200_000,
                cost_usd: 0.45,
            }),
            gate_failed: None,
            summary: Some("Context pressure reached 90% during OAuth2 implementation".to_string()),
        })
        .send()
        .await
        .expect("POST telemetry");
    assert_eq!(telemetry_resp.status(), StatusCode::OK);
    let telemetry: TelemetryIngestResponse =
        telemetry_resp.json().await.expect("parse TelemetryIngestResponse");
    assert!(
        telemetry.handoff.is_some(),
        "autonomous mode must trigger immediate HandoffOutcome on compact_at"
    );
    assert!(
        telemetry.telemetry.handoff_count >= 1,
        "handoff_count must be incremented after autonomous handoff, got {}",
        telemetry.telemetry.handoff_count
    );
    assert!(
        telemetry.telemetry.utilization < 0.01,
        "respawned agent telemetry must reset utilization to fresh context window, got {}",
        telemetry.telemetry.utilization
    );
    let auto_handoff = telemetry
        .handoff
        .expect("autonomous mode must trigger immediate HandoffOutcome on compact_at");
    if let Some(pid) = auto_handoff.respawned_pid {
        spawned_pids.push(pid);
    }

    assert!(
        auto_handoff.brief.token_count <= MAX_HANDOFF_BRIEF_TOKENS,
        "HandoffBrief must be <= {MAX_HANDOFF_BRIEF_TOKENS} tokens, got {}",
        auto_handoff.brief.token_count
    );
    assert!(
        auto_handoff
            .brief
            .pinned_decisions
            .iter()
            .any(|d| d.contains(invariant)),
        "HandoffBrief must preserve pinned #team-decisions: {:?}",
        auto_handoff.brief.pinned_decisions
    );
    // Zero lost edits in workspace
    assert_eq!(
        read_file_utf8(&worker_ws_path.join("src/auth.rs")),
        edited_auth_content
    );

    // 5. Trigger cross-vendor escalation (claude -> agy, higher model/effort)
    let escalate_resp = client
        .post(format!("{base}/api/v1/agents/worker-backend/compute"))
        .bearer_auth(&lock.token)
        .json(&ApiComputeRequest {
            cli: "agy".to_string(),
            model: "gemini-4-neon-high".to_string(),
            effort: Some(EffortLevel::High),
            summary: Some("Escalate worker-backend from claude/sonnet to agy/gemini-4-neon-high".to_string()),
            ruled_out_paths: vec!["Fork S2a: in-memory HashMap token cache rejected".to_string()],
            next_actions: vec!["Run cargo check and mark checkpoint ready_for_gate=true".to_string()],
            cli_binary_override: Some(mock_agy.clone()),
            force: true,
        })
        .send()
        .await
        .expect("POST /api/v1/agents/worker-backend/compute");
    assert_eq!(escalate_resp.status(), StatusCode::OK);
    let escalation: HandoffOutcome = escalate_resp.json().await.expect("parse HandoffOutcome");
    if let Some(pid) = escalation.respawned_pid {
        spawned_pids.push(pid);
    }

    assert_eq!(escalation.previous_compute.cli, "claude");
    assert_eq!(escalation.new_compute.cli, "agy");
    assert_eq!(escalation.new_compute.model, "gemini-4-neon-high");
    assert_eq!(escalation.new_compute.effort, EffortLevel::High);

    // Verify zero lost edits after cross-vendor respawn
    assert_eq!(
        read_file_utf8(&worker_ws_path.join("src/auth.rs")),
        edited_auth_content
    );

    // Verify compiled HandoffBrief is < 4000 tokens, stored in SQLite + #handoffs, and preserves fields
    assert!(escalation.brief.token_count <= MAX_HANDOFF_BRIEF_TOKENS);
    assert!(
        escalation
            .brief
            .pinned_decisions
            .iter()
            .any(|d| d.contains(invariant)),
        "escalated HandoffBrief must preserve #team-decisions"
    );
    assert!(
        escalation
            .brief
            .ruled_out_paths
            .iter()
            .any(|r| r.contains("in-memory HashMap")),
        "escalated HandoffBrief must preserve ruled_out_paths"
    );
    assert!(
        escalation
            .brief
            .next_actions
            .iter()
            .any(|a| a.contains("ready_for_gate=true")),
        "escalated HandoffBrief must preserve next_actions"
    );

    let store = SqliteStateStore::open(&relay_db_path(&repo.root)).expect("open relay.db");
    let stored_brief = store
        .get_handoff_brief(&escalation.brief.id)
        .expect("get_handoff_brief")
        .expect("HandoffBrief must be persisted in SQLite");
    assert_eq!(stored_brief.anchored_state_id, escalation.anchored_state_node.id);

    let handoffs_resp = client
        .get(format!("{base}{ROUTE_BUS_MESSAGES}"))
        .bearer_auth(&lock.token)
        .query(&[("channel", CHANNEL_HANDOFFS)])
        .send()
        .await
        .expect("GET #handoffs messages");
    assert_eq!(handoffs_resp.status(), StatusCode::OK);
    let handoffs_body = handoffs_resp.text().await.expect("handoffs text");
    assert!(
        handoffs_body.contains(&escalation.brief.id),
        "#handoffs channel must record HandoffBrief id {}: {handoffs_body}",
        escalation.brief.id
    );

    // Verify respawned agy process received HandoffBrief + #team-decisions in its fresh context
    let agy_args_log = wait_for_log_contains(&agy_log, "RELAY HANDOFF BRIEF", Duration::from_secs(5));
    assert!(
        agy_args_log.contains(invariant) || agy_args_log.contains("DECISION-01"),
        "respawned agy process must receive #team-decisions in its context:\n{agy_args_log}"
    );

    // 6. Clean daemon shutdown reaps all spawned processes and removes .relay/daemon.json
    let lock_path = daemon_lock_path(&repo.root);
    handle.shutdown().await.expect("shutdown daemon");
    assert!(
        !lock_path.exists(),
        ".relay/daemon.json must be removed on shutdown"
    );

    let reap_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let any_alive = spawned_pids.iter().any(|&pid| is_pid_alive(pid));
        if !any_alive {
            break;
        }
        assert!(
            Instant::now() < reap_deadline,
            "some spawned processes were not reaped on shutdown: {:?}",
            spawned_pids
                .iter()
                .filter(|&&p| is_pid_alive(p))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice2_supervised_mode_gates_handoff_until_approved() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);

    let blueprint = build_cross_vendor_blueprint("slice2-supervised", GovernanceMode::Supervised);
    save_team_blueprint(&repo.root, "slice2-supervised", &blueprint).expect("save blueprint");

    let mock_dir = TempDir::new().expect("mock scripts dir");
    let claude_log = mock_dir.path().join("claude_sup.log");
    let agy_log = mock_dir.path().join("agy_sup.log");
    let mock_claude = create_mock_cli_script(mock_dir.path(), "claude", &claude_log);
    let mock_agy = create_mock_cli_script(mock_dir.path(), "agy", &agy_log);

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    cfg.team = Some("slice2-supervised".to_string());
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let base = lock.base_url();
    let client = reqwest::Client::new();

    let mut overrides = BTreeMap::new();
    overrides.insert("claude".to_string(), mock_claude);
    overrides.insert("agy".to_string(), mock_agy);

    let up_resp = client
        .post(format!("{base}{ROUTE_TEAMS_UP}"))
        .bearer_auth(&lock.token)
        .json(&TeamUpRequest {
            team_name: "slice2-supervised".to_string(),
            initial_objective: Some("Supervised handoff test".to_string()),
            cli_binary_overrides: overrides,
            dry_run: false,
        })
        .send()
        .await
        .expect("teams/up");
    assert_eq!(up_resp.status(), StatusCode::OK);

    // High-utilization telemetry in supervised mode must pause with PendingApproval instead of auto-respawning
    let telemetry_resp = client
        .post(format!("{base}/api/v1/agents/worker-backend/telemetry"))
        .bearer_auth(&lock.token)
        .json(&TelemetryIngestRequest {
            usage: Some(TokenUsage {
                input_tokens: 180_000,
                output_tokens: 5_000,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                context_window: 200_000,
                cost_usd: 0.50,
            }),
            gate_failed: None,
            summary: Some("Context threshold reached in supervised mode".to_string()),
        })
        .send()
        .await
        .expect("POST telemetry");
    assert_eq!(telemetry_resp.status(), StatusCode::OK);
    let telemetry: TelemetryIngestResponse =
        telemetry_resp.json().await.expect("parse TelemetryIngestResponse");
    assert!(
        telemetry.handoff.is_none(),
        "supervised mode must NOT execute handoff without approval"
    );
    let approval = telemetry
        .pending_approval
        .expect("supervised mode must create PendingApproval");
    assert!(!approval.resolved);

    // Approve via POST /api/v1/approvals/{id}/resolve
    let resolve_resp = client
        .post(format!("{base}/api/v1/approvals/{}/resolve", approval.id))
        .bearer_auth(&lock.token)
        .json(&ResolveApprovalRequest { approve: true })
        .send()
        .await
        .expect("resolve approval");
    assert_eq!(resolve_resp.status(), StatusCode::OK);
    let resolved: ResolveApprovalResponse =
        resolve_resp.json().await.expect("parse ResolveApprovalResponse");
    assert!(resolved.approval.resolved);
    assert_eq!(resolved.approval.approved, Some(true));
    assert!(
        resolved.handoff.is_some(),
        "approving pending handoff must execute Checkpoint -> HandoffBrief -> Respawn"
    );

    handle.shutdown().await.expect("shutdown supervised daemon");
}
