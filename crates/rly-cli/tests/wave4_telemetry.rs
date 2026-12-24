mod common;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use common::start_daemon;
use common::{
    create_scripted_usage_mock_cli, run_rly_ok, write_file_utf8, FixtureOptions, MockModelCall,
    MockUsageTurn, TestRepo,
};
use reqwest::StatusCode;
use rly_core::{
    daemon_lock_path, save_team_blueprint, AgentRole, AgentTelemetry, ContextPolicy,
    DaemonStatusResponse, EffortLevel, GovernanceMode, PromptAgentRequest, RelayConfig,
    TeamAgentSpec, TeamBlueprint, TeamMeta, TeamUpRequest, TeamUpResponse, TelemetryConfig,
    TelemetryIngestRequest, TelemetryIngestResponse, TokenUsage, ROUTE_STATUS, ROUTE_TEAMS_UP,
};
use rly_daemon::DaemonConfig;
use rly_runtime::is_pid_alive;
use tempfile::TempDir;

async fn fetch_agent_telemetry(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    agent_id: &str,
) -> Option<AgentTelemetry> {
    let resp = client
        .get(format!("{base}{ROUTE_STATUS}"))
        .bearer_auth(token)
        .send()
        .await
        .expect("GET /api/v1/status");
    assert_eq!(resp.status(), StatusCode::OK);
    let status: DaemonStatusResponse = resp.json().await.expect("parse DaemonStatusResponse");
    status
        .telemetry
        .into_iter()
        .find(|t| t.agent_id == agent_id)
}

async fn poll_telemetry<F>(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    agent_id: &str,
    timeout: Duration,
    mut predicate: F,
) -> AgentTelemetry
where
    F: FnMut(&AgentTelemetry) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut last = None;
    while Instant::now() < deadline {
        if let Some(tel) = fetch_agent_telemetry(client, base, token, agent_id).await {
            if predicate(&tel) {
                return tel;
            }
            last = Some(tel);
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    panic!("timed out waiting for telemetry predicate on `{agent_id}`; last={last:#?}");
}

async fn wait_for_pids_reaped(pids: &[u32]) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if pids.iter().all(|&pid| !is_pid_alive(pid)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "orphan processes still alive after shutdown: {:?}",
        pids.iter()
            .copied()
            .filter(|&p| is_pid_alive(p))
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_call_claude_turn_uses_gauge_not_billing_sum_then_hands_off_and_resets() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);

    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: "w4-tel-claude".to_string(),
            description: "Wave 4 multi-call Claude telemetry test".to_string(),
            mode: GovernanceMode::Autonomous,
        },
        agents: vec![TeamAgentSpec {
            permission_mode: None,
            name: "worker-claude".to_string(),
            role: AgentRole::Worker,
            cli: "claude".to_string(),
            default_model: "claude-sonnet-4".to_string(),
            default_effort: EffortLevel::Medium,
            can_spawn: false,
            can_adjust_compute: false,
            persistent: false,
            context_policy: Some(ContextPolicy {
                warn_at: 0.70,
                compact_at: 0.85,
                strategy: "auto_handoff_respawn".to_string(),
            }),
        }],
    };
    save_team_blueprint(&repo.root, "w4-tel-claude", &blueprint).expect("save blueprint");

    // Turn 1: 5 model calls resending ~42k..46k cached context each.
    // Billed total = 42_000 + 43_000 + 44_000 + 45_000 + 46_000 = 220_000 (> 100% of 200k window!)
    // Actual context occupancy gauge = 46_000 (23% of 200k window) -> MUST NOT trigger handoff!
    let turn1 = MockUsageTurn {
        calls: vec![
            MockModelCall {
                input_tokens: 40_000,
                cache_read_tokens: 0,
                cache_write_tokens: 1_500,
                output_tokens: 500,
                cost_usd: 0.02,
                tool_name: Some("Read".to_string()),
            },
            MockModelCall {
                input_tokens: 500,
                cache_read_tokens: 42_000,
                cache_write_tokens: 0,
                output_tokens: 500,
                cost_usd: 0.01,
                tool_name: Some("Read".to_string()),
            },
            MockModelCall {
                input_tokens: 500,
                cache_read_tokens: 43_000,
                cache_write_tokens: 0,
                output_tokens: 500,
                cost_usd: 0.01,
                tool_name: Some("Edit".to_string()),
            },
            MockModelCall {
                input_tokens: 500,
                cache_read_tokens: 44_000,
                cache_write_tokens: 0,
                output_tokens: 500,
                cost_usd: 0.01,
                tool_name: Some("Edit".to_string()),
            },
            MockModelCall {
                input_tokens: 500,
                cache_read_tokens: 45_000,
                cache_write_tokens: 0,
                output_tokens: 500,
                cost_usd: 0.01,
                tool_name: None,
            },
        ],
        context_window: Some(200_000),
        hold_before_result_file: None,
        hold_after_first_call_file: None,
    };

    // A small second turn in the same process: billing adds up, and Claude's `total_cost_usd` is
    // cumulative for the session (0.06, then 0.07), so adding the two reports would give 0.13.
    let small_turn = MockUsageTurn {
        calls: vec![MockModelCall {
            input_tokens: 500,
            cache_read_tokens: 47_000,
            cache_write_tokens: 0,
            output_tokens: 500,
            cost_usd: 0.01,
            tool_name: None,
        }],
        context_window: Some(200_000),
        hold_before_result_file: None,
        hold_after_first_call_file: None,
    };

    // Turn 3: context window genuinely fills to 176_000 / 200_000 = 88% (>= compact_at 85%).
    let turn2 = MockUsageTurn {
        calls: vec![
            MockModelCall {
                input_tokens: 1_000,
                cache_read_tokens: 170_000,
                cache_write_tokens: 0,
                output_tokens: 1_000,
                cost_usd: 0.03,
                tool_name: Some("Read".to_string()),
            },
            MockModelCall {
                input_tokens: 1_000,
                cache_read_tokens: 174_000,
                cache_write_tokens: 0,
                output_tokens: 1_000,
                cost_usd: 0.03,
                tool_name: None,
            },
        ],
        context_window: Some(200_000),
        hold_before_result_file: None,
        hold_after_first_call_file: None,
    };

    let mock_dir = TempDir::new().expect("mock dir");
    let args_log = mock_dir.path().join("claude_args.log");
    let stdin_log = mock_dir.path().join("claude_stdin.log");
    let mock_claude = create_scripted_usage_mock_cli(
        mock_dir.path(),
        "tel_claude",
        "claude",
        "claude-sonnet-4",
        &args_log,
        &stdin_log,
        &[turn1, small_turn, turn2],
    );

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let operator = common::operator_lock(&lock);
    let base = lock.base_url();
    let client = reqwest::Client::new();

    let mut overrides = BTreeMap::new();
    overrides.insert("claude".to_string(), mock_claude);

    let up_resp = client
        .post(format!("{base}{ROUTE_TEAMS_UP}"))
        .bearer_auth(&operator.token)
        .json(&TeamUpRequest {
            team_name: "w4-tel-claude".to_string(),
            initial_objective: Some("Turn 1 multi-call check".to_string()),
            cli_binary_overrides: overrides,
            dry_run: false,
        })
        .send()
        .await
        .expect("teams/up");
    assert_eq!(up_resp.status(), StatusCode::OK);
    let team_up: TeamUpResponse = up_resp.json().await.expect("parse TeamUpResponse");
    let initial_pid = team_up.agents[0].pid.expect("worker-claude pid");
    let mut tracked_pids = vec![initial_pid];

    // Wait for Turn 1 to finish and report its gauge + billing totals.
    let tel1 = poll_telemetry(
        &client,
        &base,
        &lock.token,
        "worker-claude",
        Duration::from_secs(10),
        |t| t.usage.context_used == 46_000 && t.status == rly_core::AgentStatus::Idle,
    )
    .await;

    assert_eq!(
        tel1.usage.context_used, 46_000,
        "context_used gauge must equal the latest single model call (46k), not the 220k billing sum: {tel1:#?}"
    );
    assert!(
        (tel1.utilization - 0.23).abs() < 0.01,
        "utilization must be 46_000 / 200_000 = 0.23, got {} (usage={:?})",
        tel1.utilization,
        tel1.usage
    );
    assert_eq!(
        tel1.usage.billed_tokens(),
        220_000,
        "billed_tokens must equal the exact sum of all 5 calls (220_000) without double-counting with TurnComplete: {:?}",
        tel1.usage
    );
    assert!(
        (tel1.usage.cost_usd - 0.06).abs() < 1e-9,
        "turn 1 costs 0.06, got {}",
        tel1.usage.cost_usd
    );
    assert_eq!(
        tel1.handoff_count, 0,
        "multi-call turn must not trigger false handoff"
    );
    assert!(
        !tel1.warn_triggered,
        "23% utilization must not set warn_triggered"
    );
    assert!(
        !tel1.compact_triggered,
        "23% utilization must not set compact_triggered"
    );

    let second = client
        .post(format!("{base}/api/v1/agents/worker-claude/prompt"))
        .bearer_auth(&operator.token)
        .json(&PromptAgentRequest {
            prompt: "Proceed with the small turn".to_string(),
        })
        .send()
        .await
        .expect("POST small prompt");
    assert_eq!(second.status(), StatusCode::OK);
    let tel_small = poll_telemetry(
        &client,
        &base,
        &lock.token,
        "worker-claude",
        Duration::from_secs(10),
        |t| t.usage.billed_tokens() >= 268_000 && t.status == rly_core::AgentStatus::Idle,
    )
    .await;
    assert_eq!(tel_small.usage.billed_tokens(), 268_000, "{tel_small:#?}");
    assert_eq!(tel_small.usage.context_used, 48_000);
    assert!((tel_small.utilization - 0.24).abs() < 0.01);
    assert!(
        (tel_small.usage.cost_usd - 0.07).abs() < 1e-9,
        "session-cumulative cost must be counted once, got {}",
        tel_small.usage.cost_usd
    );
    assert_eq!(tel_small.handoff_count, 0);

    // Send Turn 3: gauge reaches 176_000 / 200_000 = 88% (>= compact_at 85%) -> triggers handoff!
    let prompt_resp = client
        .post(format!("{base}/api/v1/agents/worker-claude/prompt"))
        .bearer_auth(&operator.token)
        .json(&PromptAgentRequest {
            prompt: "Proceed with the heavy context turn".to_string(),
        })
        .send()
        .await
        .expect("POST heavy prompt");
    assert_eq!(prompt_resp.status(), StatusCode::OK);

    let tel2 = poll_telemetry(
        &client,
        &base,
        &lock.token,
        "worker-claude",
        Duration::from_secs(15),
        |t| t.handoff_count >= 1 && t.pid.is_some_and(|pid| pid != initial_pid),
    )
    .await;
    tracked_pids.push(tel2.pid.expect("respawned agent has a PID"));
    assert_eq!(
        tel2.handoff_count, 1,
        "exactly one handoff for one full context"
    );

    // Billing and cost accumulate across the respawn; only the gauge restarts. Claude's
    // `total_cost_usd` is cumulative for the session (0.06, 0.07, 0.13). The respawned mock may or
    // may not have billed its own turn (150 tokens, 0.001) yet.
    assert!(
        (616_000..=616_150).contains(&tel2.usage.billed_tokens()),
        "billing must keep all three turns after the respawn: {:?}",
        tel2.usage
    );
    assert!(
        (0.13 - 1e-9..=0.131 + 1e-9).contains(&tel2.usage.cost_usd),
        "cost must keep accumulating across the respawn, got {}",
        tel2.usage.cost_usd
    );

    // After respawn, gauge and utilization MUST reset for the new process (no stale 176k gauge!).
    assert!(
        tel2.usage.context_used < 10_000,
        "context_used gauge must reset after handoff/respawn, got {}",
        tel2.usage.context_used
    );
    assert!(
        tel2.utilization < 0.05,
        "utilization must reset after handoff/respawn, got {}",
        tel2.utilization
    );
    assert!(
        !tel2.warn_triggered && !tel2.compact_triggered,
        "warn/compact flags must reset after handoff/respawn: {tel2:#?}"
    );

    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());
    wait_for_pids_reaped(&tracked_pids).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_call_agy_turn_uses_gauge_and_config_resolved_context_window() {
    let mut context_windows = BTreeMap::new();
    context_windows.insert("gemini-4".to_string(), 1_000_000);
    context_windows.insert("gemini-4-neon".to_string(), 2_000_000);

    let config = RelayConfig {
        telemetry: TelemetryConfig {
            default_context_window: 128_000,
            context_windows,
        },
        ..Default::default()
    };

    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(config),
        ..Default::default()
    });
    run_rly_ok(&repo.root, &["init"]);

    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: "w4-tel-agy".to_string(),
            description: "Wave 4 agy multi-call + config window test".to_string(),
            mode: GovernanceMode::Autonomous,
        },
        agents: vec![TeamAgentSpec {
            permission_mode: None,
            name: "worker-agy".to_string(),
            role: AgentRole::Worker,
            cli: "agy".to_string(),
            default_model: "gemini-4-neon-low".to_string(),
            default_effort: EffortLevel::Low,
            can_spawn: false,
            can_adjust_compute: false,
            persistent: false,
            context_policy: Some(ContextPolicy {
                warn_at: 0.70,
                compact_at: 0.85,
                strategy: "auto_handoff_respawn".to_string(),
            }),
        }],
    };
    save_team_blueprint(&repo.root, "w4-tel-agy", &blueprint).expect("save blueprint");

    // 4 calls inside one turn, CLI reports NO context window (None -> 0).
    // Billed total = 120k + 122k + 124k + 125k = 491k; latest single-call gauge = 125k.
    // Resolved window for "gemini-4-neon-low" = 2_000_000 -> utilization = 0.0625.
    // (Without config resolution, default 128k or legacy 200k would wrongly trigger compact_at!)
    let turn1 = MockUsageTurn {
        calls: vec![
            MockModelCall {
                input_tokens: 119_500,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                output_tokens: 500,
                cost_usd: 0.0,
                tool_name: Some("read_file".to_string()),
            },
            MockModelCall {
                input_tokens: 1_500,
                cache_read_tokens: 120_000,
                cache_write_tokens: 0,
                output_tokens: 500,
                cost_usd: 0.0,
                tool_name: Some("read_file".to_string()),
            },
            MockModelCall {
                input_tokens: 1_500,
                cache_read_tokens: 122_000,
                cache_write_tokens: 0,
                output_tokens: 500,
                cost_usd: 0.0,
                tool_name: Some("edit_file".to_string()),
            },
            MockModelCall {
                input_tokens: 500,
                cache_read_tokens: 124_000,
                cache_write_tokens: 0,
                output_tokens: 500,
                cost_usd: 0.0,
                tool_name: None,
            },
        ],
        context_window: None,
        hold_before_result_file: None,
        hold_after_first_call_file: None,
    };

    let mock_dir = TempDir::new().expect("mock dir");
    let args_log = mock_dir.path().join("agy_args.log");
    let stdin_log = mock_dir.path().join("agy_stdin.log");
    let mock_agy = create_scripted_usage_mock_cli(
        mock_dir.path(),
        "tel_agy",
        "agy",
        "gemini-4-neon-low",
        &args_log,
        &stdin_log,
        &[turn1],
    );

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let operator = common::operator_lock(&lock);
    let base = lock.base_url();
    let client = reqwest::Client::new();

    let mut overrides = BTreeMap::new();
    overrides.insert("agy".to_string(), mock_agy);

    let up_resp = client
        .post(format!("{base}{ROUTE_TEAMS_UP}"))
        .bearer_auth(&operator.token)
        .json(&TeamUpRequest {
            team_name: "w4-tel-agy".to_string(),
            initial_objective: Some("Check agy multi-call gauge and 2M window".to_string()),
            cli_binary_overrides: overrides,
            dry_run: false,
        })
        .send()
        .await
        .expect("teams/up");
    assert_eq!(up_resp.status(), StatusCode::OK);
    let team_up: TeamUpResponse = up_resp.json().await.expect("parse TeamUpResponse");
    let tracked_pids: Vec<u32> = team_up.agents.iter().filter_map(|a| a.pid).collect();

    let tel = poll_telemetry(
        &client,
        &base,
        &lock.token,
        "worker-agy",
        Duration::from_secs(10),
        |t| t.status == rly_core::AgentStatus::Idle && t.usage.billed_tokens() > 0,
    )
    .await;

    assert_eq!(
        tel.usage.context_used, 125_000,
        "agy context_used gauge must reflect the latest step (125_000), not the 491k sum: {tel:#?}"
    );
    assert_eq!(
        tel.usage.billed_tokens(),
        491_000,
        "agy billed_tokens must equal 491_000 without double-counting per-step vs result: {:?}",
        tel.usage
    );
    assert!(
        (tel.utilization - 0.0625).abs() < 0.005,
        "utilization must resolve gemini-4-neon-low to 2_000_000 window (125k/2M = 0.0625), got {}",
        tel.utilization
    );
    assert_eq!(
        tel.handoff_count, 0,
        "6.25% utilization must not trigger handoff"
    );
    assert!(!tel.warn_triggered && !tel.compact_triggered);

    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());
    wait_for_pids_reaped(&tracked_pids).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_turn_usage_never_fires_handoff_from_billing_counters_only() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);

    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: "w4-midturn".to_string(),
            description: "Wave 4 mid-turn non-handoff test".to_string(),
            mode: GovernanceMode::Autonomous,
        },
        agents: vec![TeamAgentSpec {
            permission_mode: None,
            name: "worker-mid".to_string(),
            role: AgentRole::Worker,
            cli: "claude".to_string(),
            default_model: "claude-sonnet-4".to_string(),
            default_effort: EffortLevel::Medium,
            can_spawn: false,
            can_adjust_compute: false,
            persistent: false,
            context_policy: Some(ContextPolicy {
                warn_at: 0.70,
                compact_at: 0.85,
                strategy: "auto_handoff_respawn".to_string(),
            }),
        }],
    };
    save_team_blueprint(&repo.root, "w4-midturn", &blueprint).expect("save blueprint");

    let mock_dir = TempDir::new().expect("mock dir");
    let release_file = mock_dir.path().join("finish_turn.flag");

    // 4 calls inside a single turn, held open BEFORE closing `result`.
    // Each call has gauge 60_000 (30% of 200k), so billed sum is 240_000 (> 100% of 200k!).
    let held_turn = MockUsageTurn {
        calls: (0..4)
            .map(|i| MockModelCall {
                input_tokens: 1_000,
                cache_read_tokens: 58_500,
                cache_write_tokens: 0,
                output_tokens: 500,
                cost_usd: 0.02,
                tool_name: if i < 3 {
                    Some("Read".to_string())
                } else {
                    None
                },
            })
            .collect(),
        context_window: Some(200_000),
        hold_before_result_file: Some(release_file.clone()),
        hold_after_first_call_file: None,
    };

    let args_log = mock_dir.path().join("mid_args.log");
    let stdin_log = mock_dir.path().join("mid_stdin.log");
    let mock_claude = create_scripted_usage_mock_cli(
        mock_dir.path(),
        "mid_claude",
        "claude",
        "claude-sonnet-4",
        &args_log,
        &stdin_log,
        &[held_turn],
    );

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let operator = common::operator_lock(&lock);
    let base = lock.base_url();
    let client = reqwest::Client::new();

    let mut overrides = BTreeMap::new();
    overrides.insert("claude".to_string(), mock_claude);

    let up_resp = client
        .post(format!("{base}{ROUTE_TEAMS_UP}"))
        .bearer_auth(&operator.token)
        .json(&TeamUpRequest {
            team_name: "w4-midturn".to_string(),
            initial_objective: Some("Held mid-turn billing counter check".to_string()),
            cli_binary_overrides: overrides,
            dry_run: false,
        })
        .send()
        .await
        .expect("teams/up");
    assert_eq!(up_resp.status(), StatusCode::OK);
    let team_up: TeamUpResponse = up_resp.json().await.expect("parse TeamUpResponse");
    let initial_pid = team_up.agents[0].pid.expect("initial pid");

    // Wait while turn is STILL open for the mid-turn gauge usage events to be processed.
    let mid_tel = poll_telemetry(
        &client,
        &base,
        &lock.token,
        "worker-mid",
        Duration::from_secs(10),
        |t| t.usage.context_used == 60_000,
    )
    .await;

    assert_eq!(
        mid_tel.handoff_count, 0,
        "mid-turn usage must not trigger handoff"
    );
    assert_eq!(
        mid_tel.pid,
        Some(initial_pid),
        "agent must not be respawned mid-turn"
    );
    assert_eq!(mid_tel.usage.context_used, 60_000);
    assert!((mid_tel.utilization - 0.30).abs() < 0.01);

    // Also post a billing-only delta (context_used == 0) mid-turn: gauge must stay at 60_000
    // and NO handoff may fire!
    let billing_only_resp = client
        .post(format!("{base}/api/v1/agents/worker-mid/telemetry"))
        .bearer_auth(&operator.token)
        .json(&TelemetryIngestRequest {
            usage: Some(TokenUsage {
                input_tokens: 180_000,
                output_tokens: 5_000,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                context_window: 0,
                cost_usd: 0.15,
                context_used: 0,
            }),
            gate_failed: None,
            summary: Some("billing-only mid-turn delta".to_string()),
        })
        .send()
        .await
        .expect("POST billing-only telemetry");
    assert_eq!(billing_only_resp.status(), StatusCode::OK);
    let billing_only: TelemetryIngestResponse = billing_only_resp
        .json()
        .await
        .expect("parse TelemetryIngestResponse");
    assert!(
        billing_only.handoff.is_none(),
        "billing-only delta must never trigger a handoff when gauge is below compact_at: {billing_only:#?}"
    );
    assert_eq!(billing_only.telemetry.usage.context_used, 60_000);
    assert!((billing_only.telemetry.utilization - 0.30).abs() < 0.01);

    // Release turn completion and verify agent finishes cleanly with the same PID and full billing sum.
    write_file_utf8(&release_file, "done\n");
    let end_tel = poll_telemetry(
        &client,
        &base,
        &lock.token,
        "worker-mid",
        Duration::from_secs(10),
        |t| t.status == rly_core::AgentStatus::Idle,
    )
    .await;
    assert_eq!(end_tel.handoff_count, 0);
    assert_eq!(end_tel.pid, Some(initial_pid));
    assert_eq!(end_tel.usage.context_used, 60_000);
    assert!(
        end_tel.usage.billed_tokens() >= 240_000 + 185_000,
        "billed_tokens should include both turn billing and billing-only delta, got {}",
        end_tel.usage.billed_tokens()
    );

    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());
    wait_for_pids_reaped(&[initial_pid]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn high_gauge_mid_turn_waits_for_turn_complete_before_triggering_handoff() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);

    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: "w4-midturn-high".to_string(),
            description: "Wave 4 mid-turn high-gauge deferral test".to_string(),
            mode: GovernanceMode::Autonomous,
        },
        agents: vec![TeamAgentSpec {
            permission_mode: None,
            name: "worker-defer".to_string(),
            role: AgentRole::Worker,
            cli: "claude".to_string(),
            default_model: "claude-sonnet-4".to_string(),
            default_effort: EffortLevel::Medium,
            can_spawn: false,
            can_adjust_compute: false,
            persistent: false,
            context_policy: Some(ContextPolicy {
                warn_at: 0.70,
                compact_at: 0.85,
                strategy: "auto_handoff_respawn".to_string(),
            }),
        }],
    };
    save_team_blueprint(&repo.root, "w4-midturn-high", &blueprint).expect("save blueprint");

    let mock_dir = TempDir::new().expect("mock dir");
    let release_file = mock_dir.path().join("finish_high_turn.flag");

    // Mid-turn call crosses compact_at (180k / 200k = 90%) while turn is held open before `result`.
    let high_held_turn = MockUsageTurn {
        calls: vec![MockModelCall {
            input_tokens: 1_000,
            cache_read_tokens: 178_000,
            cache_write_tokens: 0,
            output_tokens: 1_000,
            cost_usd: 0.04,
            tool_name: Some("Edit".to_string()),
        }],
        context_window: Some(200_000),
        hold_before_result_file: Some(release_file.clone()),
        hold_after_first_call_file: None,
    };

    let mock_claude = create_scripted_usage_mock_cli(
        mock_dir.path(),
        "defer_claude",
        "claude",
        "claude-sonnet-4",
        &mock_dir.path().join("defer_args.log"),
        &mock_dir.path().join("defer_stdin.log"),
        &[high_held_turn],
    );

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let operator = common::operator_lock(&lock);
    let base = lock.base_url();
    let client = reqwest::Client::new();

    let mut overrides = BTreeMap::new();
    overrides.insert("claude".to_string(), mock_claude);

    let team_up: TeamUpResponse = client
        .post(format!("{base}{ROUTE_TEAMS_UP}"))
        .bearer_auth(&operator.token)
        .json(&TeamUpRequest {
            team_name: "w4-midturn-high".to_string(),
            initial_objective: Some("Defer handoff until turn complete".to_string()),
            cli_binary_overrides: overrides,
            dry_run: false,
        })
        .send()
        .await
        .expect("teams/up")
        .json()
        .await
        .expect("parse TeamUpResponse");
    let initial_pid = team_up.agents[0].pid.expect("initial pid");
    let mut tracked_pids = vec![initial_pid];

    // Mid-turn gauge reaches 180k (90% >= compact_at 85%), yet handoff MUST NOT fire mid-turn!
    let mid_tel = poll_telemetry(
        &client,
        &base,
        &lock.token,
        "worker-defer",
        Duration::from_secs(10),
        |t| t.usage.context_used == 180_000,
    )
    .await;
    assert_eq!(mid_tel.handoff_count, 0, "handoff must NOT fire mid-turn");
    assert_eq!(mid_tel.pid, Some(initial_pid));
    tokio::time::sleep(Duration::from_millis(250)).await;
    let still_mid = fetch_agent_telemetry(&client, &base, &lock.token, "worker-defer")
        .await
        .expect("telemetry exists");
    assert_eq!(
        still_mid.handoff_count, 0,
        "handoff still must not fire before TurnComplete"
    );
    assert_eq!(still_mid.pid, Some(initial_pid));

    // Once the turn completes (`result` emitted), handoff fires and resets the gauge.
    write_file_utf8(&release_file, "finish\n");
    let after = poll_telemetry(
        &client,
        &base,
        &lock.token,
        "worker-defer",
        Duration::from_secs(15),
        |t| t.handoff_count >= 1 && t.pid.is_some_and(|pid| pid != initial_pid),
    )
    .await;
    tracked_pids.push(after.pid.expect("respawned agent has a PID"));
    assert_eq!(after.handoff_count, 1);
    assert!(after.usage.context_used < 10_000);
    assert!(after.utilization < 0.05);

    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());
    wait_for_pids_reaped(&tracked_pids).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telemetry_api_resolves_config_windows_legacy_fallback_and_resets_gauge_on_respawn() {
    let mut context_windows = BTreeMap::new();
    context_windows.insert("gemini-4".to_string(), 500_000);
    context_windows.insert("gemini-4-neon".to_string(), 1_000_000);

    let config = RelayConfig {
        telemetry: TelemetryConfig {
            default_context_window: 100_000,
            context_windows,
        },
        ..Default::default()
    };

    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(config),
        ..Default::default()
    });
    run_rly_ok(&repo.root, &["init"]);

    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: "w4-api-tel".to_string(),
            description: "Wave 4 telemetry API config window & legacy fallback".to_string(),
            mode: GovernanceMode::Autonomous,
        },
        agents: vec![
            TeamAgentSpec {
                permission_mode: None,
                name: "worker-configured".to_string(),
                role: AgentRole::Worker,
                cli: "agy".to_string(),
                default_model: "gemini-4-neon-low".to_string(),
                default_effort: EffortLevel::Low,
                can_spawn: false,
                can_adjust_compute: false,
                persistent: false,
                context_policy: Some(ContextPolicy {
                    warn_at: 0.70,
                    compact_at: 0.85,
                    strategy: "auto_handoff_respawn".to_string(),
                }),
            },
            TeamAgentSpec {
                permission_mode: None,
                name: "worker-legacy".to_string(),
                role: AgentRole::Worker,
                cli: "claude".to_string(),
                default_model: "custom-default-window-model".to_string(),
                default_effort: EffortLevel::Low,
                can_spawn: false,
                can_adjust_compute: false,
                persistent: false,
                context_policy: Some(ContextPolicy {
                    warn_at: 0.70,
                    compact_at: 0.85,
                    strategy: "auto_handoff_respawn".to_string(),
                }),
            },
        ],
    };
    save_team_blueprint(&repo.root, "w4-api-tel", &blueprint).expect("save blueprint");

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let operator = common::operator_lock(&lock);
    let base = lock.base_url();
    let client = reqwest::Client::new();

    // Use dry_run: true so no mock process emits startup usage before our deterministic API calls.
    let up_resp = client
        .post(format!("{base}{ROUTE_TEAMS_UP}"))
        .bearer_auth(&operator.token)
        .json(&TeamUpRequest {
            team_name: "w4-api-tel".to_string(),
            initial_objective: Some("Verify telemetry API contracts".to_string()),
            cli_binary_overrides: BTreeMap::new(),
            dry_run: true,
        })
        .send()
        .await
        .expect("teams/up");
    assert_eq!(up_resp.status(), StatusCode::OK);
    let _team_up: TeamUpResponse = up_resp.json().await.expect("parse TeamUpResponse");

    // 1. Config-resolved window: context_window=0 -> resolves "gemini-4-neon-low" to 1_000_000.
    let r1: TelemetryIngestResponse = client
        .post(format!("{base}/api/v1/agents/worker-configured/telemetry"))
        .bearer_auth(&operator.token)
        .json(&TelemetryIngestRequest {
            usage: Some(TokenUsage {
                input_tokens: 200_000,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                context_window: 0,
                cost_usd: 0.05,
                context_used: 200_000,
            }),
            gate_failed: None,
            summary: None,
        })
        .send()
        .await
        .expect("POST worker-configured 200k")
        .json()
        .await
        .expect("parse r1");
    assert!(
        r1.handoff.is_none(),
        "200k / 1M = 20% must not trigger handoff"
    );
    assert!(
        (r1.telemetry.utilization - 0.20).abs() < 1e-6,
        "expected utilization 0.20 against 1M config window, got {}",
        r1.telemetry.utilization
    );

    // 2. Explicitly reported non-zero context_window (200_000) overrides config (1_000_000):
    //    context_used=180_000 / 200_000 = 0.90 >= 0.85 -> triggers handoff!
    let r2: TelemetryIngestResponse = client
        .post(format!("{base}/api/v1/agents/worker-configured/telemetry"))
        .bearer_auth(&operator.token)
        .json(&TelemetryIngestRequest {
            usage: Some(TokenUsage {
                input_tokens: 10_000,
                output_tokens: 1_000,
                cache_read_tokens: 169_000,
                cache_write_tokens: 0,
                context_window: 200_000,
                cost_usd: 0.05,
                context_used: 180_000,
            }),
            gate_failed: None,
            summary: Some("explicitly reported smaller window hit compact_at".to_string()),
        })
        .send()
        .await
        .expect("POST worker-configured reported window")
        .json()
        .await
        .expect("parse r2");
    assert!(
        r2.handoff.is_some(),
        "reported 200k window with 180k gauge (90%) must trigger handoff"
    );
    assert_eq!(r2.telemetry.handoff_count, 1);
    assert!(
        r2.telemetry.utilization < 1e-6,
        "utilization must reset to 0 after respawn, got {}",
        r2.telemetry.utilization
    );
    assert_eq!(
        r2.telemetry.usage.context_used, 0,
        "context_used gauge must reset to 0 after respawn, got {}",
        r2.telemetry.usage.context_used
    );

    // After respawn, posting a small gauge (100_000 on 1M config window) must be 10%, not 90%.
    let r3: TelemetryIngestResponse = client
        .post(format!("{base}/api/v1/agents/worker-configured/telemetry"))
        .bearer_auth(&operator.token)
        .json(&TelemetryIngestRequest {
            usage: Some(TokenUsage {
                input_tokens: 100_000,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                context_window: 0,
                cost_usd: 0.01,
                context_used: 100_000,
            }),
            gate_failed: None,
            summary: None,
        })
        .send()
        .await
        .expect("POST post-respawn gauge")
        .json()
        .await
        .expect("parse r3");
    assert!(r3.handoff.is_none());
    assert!(
        (r3.telemetry.utilization - 0.10).abs() < 1e-6,
        "post-respawn utilization should be 0.10, got {}",
        r3.telemetry.utilization
    );

    // A body that omits `context_window` means "not reported", not a window of 200_000 or 0.
    assert_eq!(TokenUsage::default().context_window, 0);
    let omitted: TelemetryIngestResponse = client
        .post(format!("{base}/api/v1/agents/worker-configured/telemetry"))
        .bearer_auth(&operator.token)
        .json(&serde_json::json!({ "usage": { "input_tokens": 1_000, "context_used": 300_000 } }))
        .send()
        .await
        .expect("POST without context_window")
        .json()
        .await
        .expect("parse omitted-window response");
    assert!(omitted.handoff.is_none());
    assert!(
        (omitted.telemetry.utilization - 0.30).abs() < 1e-6,
        "omitted window must resolve to the configured 1M, got {}",
        omitted.telemetry.utilization
    );

    // Thresholds on the gauge itself (warn_at 0.70, compact_at 0.85, window 1M, both inclusive).
    for (gauge, warned, fires) in [
        (699_999_u64, false, false),
        (700_000, true, false),
        (849_999, true, false),
        (850_000, true, true),
    ] {
        let at: TelemetryIngestResponse = client
            .post(format!("{base}/api/v1/agents/worker-configured/telemetry"))
            .bearer_auth(&operator.token)
            .json(&serde_json::json!({ "usage": { "context_used": gauge } }))
            .send()
            .await
            .expect("POST threshold gauge")
            .json()
            .await
            .expect("parse threshold response");
        assert_eq!(
            at.handoff.is_some(),
            fires,
            "handoff at gauge {gauge}: {at:#?}"
        );
        if fires {
            assert_eq!(at.telemetry.handoff_count, 2);
        } else {
            assert_eq!(
                at.telemetry.warn_triggered, warned,
                "warn flag at gauge {gauge}"
            );
            assert!(
                !at.telemetry.compact_triggered,
                "compact flag at gauge {gauge}"
            );
        }
    }

    // 3. Legacy fallback (no gauge, context_used=0) + default_context_window (100_000):
    // First delta: 55_000 / 100_000 = 0.55 (no handoff).
    let leg1: TelemetryIngestResponse = client
        .post(format!("{base}/api/v1/agents/worker-legacy/telemetry"))
        .bearer_auth(&operator.token)
        .json(&TelemetryIngestRequest {
            usage: Some(TokenUsage {
                input_tokens: 50_000,
                output_tokens: 5_000,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                context_window: 0,
                cost_usd: 0.02,
                context_used: 0,
            }),
            gate_failed: None,
            summary: None,
        })
        .send()
        .await
        .expect("POST legacy 1")
        .json()
        .await
        .expect("parse leg1");
    assert!(leg1.handoff.is_none());
    assert!(
        (leg1.telemetry.utilization - 0.55).abs() < 1e-6,
        "legacy fallback should divide billed_tokens (55k) by default_context_window (100k), got {}",
        leg1.telemetry.utilization
    );

    // Second delta: +35_000 -> 90_000 / 100_000 = 0.90 >= 0.85 -> triggers handoff!
    let leg2: TelemetryIngestResponse = client
        .post(format!("{base}/api/v1/agents/worker-legacy/telemetry"))
        .bearer_auth(&operator.token)
        .json(&TelemetryIngestRequest {
            usage: Some(TokenUsage {
                input_tokens: 35_000,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                context_window: 0,
                cost_usd: 0.02,
                context_used: 0,
            }),
            gate_failed: None,
            summary: Some("legacy fallback crossed compact_at".to_string()),
        })
        .send()
        .await
        .expect("POST legacy 2")
        .json()
        .await
        .expect("parse leg2");
    assert!(
        leg2.handoff.is_some(),
        "legacy fallback summed tokens crossing default_context_window must trigger handoff"
    );
    assert_eq!(leg2.telemetry.handoff_count, 1);

    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());
}
