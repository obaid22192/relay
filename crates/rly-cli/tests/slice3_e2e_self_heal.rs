mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use common::start_daemon;
use common::{
    create_mock_cli_with_turn_control, create_stdin_recording_mock_cli, decode_mock_stdin_prompts,
    fast_rust_verify_cmd, resolve_workspace_path, run_rly_json, run_rly_ok, write_file_utf8,
    MockTurnMode, TestRepo,
};
use reqwest::StatusCode;
use rly_core::{
    daemon_lock_path, format_semantic_alert, save_team_blueprint, AgentMessage, AgentRole,
    CheckpointApiRequest, CheckpointApiResponse, ContextPolicy, EffortLevel, GateAutomationConfig,
    GateStatus, GovernanceMode, HookPreEditRequest, HookPreEditResponse, LeaseCollisionKind,
    LeasesResponse, RelayConfig, SelfHealPhase, SelfHealResponse, SelfHealStatus, SemanticConfig,
    TeamAgentSpec, TeamBlueprint, TeamMeta, TeamUpRequest, TeamUpResponse, VerificationConfig,
    CHANNEL_AST_ALERTS, CHANNEL_GATE_EVENTS, ROUTE_BUS_MESSAGES, ROUTE_CHECKPOINTS,
    ROUTE_GATE_HEAL, ROUTE_GATE_STATUS, ROUTE_HOOK_PRE_EDIT, ROUTE_LEASES, ROUTE_TEAMS_UP,
    SELF_HEAL_PROMPT_PREFIX,
};
use rly_daemon::DaemonConfig;
use rly_runtime::is_pid_alive;
use tempfile::TempDir;

fn manual_policy() -> Option<ContextPolicy> {
    Some(ContextPolicy {
        warn_at: 0.75,
        compact_at: 0.90,
        strategy: "manual".to_string(),
    })
}

async fn poll_heal_status<F>(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    agent_id: &str,
    timeout: Duration,
    mut predicate: F,
) -> SelfHealStatus
where
    F: FnMut(&SelfHealStatus) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut last: Option<SelfHealResponse> = None;
    while Instant::now() < deadline {
        let resp = client
            .get(format!("{base}{ROUTE_GATE_HEAL}"))
            .bearer_auth(token)
            .send()
            .await
            .expect("GET /api/v1/gate/heal");
        assert_eq!(resp.status(), StatusCode::OK);
        let body: SelfHealResponse = resp.json().await.expect("parse SelfHealResponse");
        if let Some(found) = body.agents.iter().find(|a| a.agent_id == agent_id) {
            if predicate(found) {
                return found.clone();
            }
        }
        last = Some(body);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for SelfHealStatus on `{agent_id}`; last response: {last:?}");
}

fn wait_for_stdin_prompt<F>(stdin_log: &Path, timeout: Duration, mut predicate: F) -> String
where
    F: FnMut(&str) -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let prompts = decode_mock_stdin_prompts(stdin_log);
        if let Some(found) = prompts.into_iter().find(|p| predicate(p)) {
            return found;
        }
        std::thread::sleep(Duration::from_millis(75));
    }
    let seen = decode_mock_stdin_prompts(stdin_log);
    panic!(
        "timed out waiting for matching stdin prompt in {}; seen prompts: {seen:#?}",
        stdin_log.display()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice3_exit_criteria_soft_lease_warnings_and_closed_loop_self_heal() {
    let config = RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
        },
        semantic: SemanticConfig {
            enabled: true,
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

    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: "slice3-self-heal".to_string(),
            description: "Slice 3 Exit Criteria E2E squad".to_string(),
            mode: GovernanceMode::Autonomous,
        },
        agents: vec![
            TeamAgentSpec {
                permission_mode: None,
                name: "lead-architect".to_string(),
                role: AgentRole::Lead,
                cli: "agy".to_string(),
                default_model: "gemini-4-neon-high".to_string(),
                default_effort: EffortLevel::High,
                can_spawn: true,
                can_adjust_compute: true,
                persistent: true,
                context_policy: manual_policy(),
            },
            TeamAgentSpec {
                permission_mode: None,
                name: "worker-auth".to_string(),
                role: AgentRole::Worker,
                cli: "agy".to_string(),
                default_model: "gemini-4-neon-high".to_string(),
                default_effort: EffortLevel::Medium,
                can_spawn: false,
                can_adjust_compute: false,
                persistent: false,
                context_policy: manual_policy(),
            },
            TeamAgentSpec {
                permission_mode: None,
                name: "worker-checkout".to_string(),
                role: AgentRole::Worker,
                cli: "claude".to_string(),
                default_model: "sonnet".to_string(),
                default_effort: EffortLevel::Medium,
                can_spawn: false,
                can_adjust_compute: false,
                persistent: false,
                context_policy: manual_policy(),
            },
        ],
    };
    save_team_blueprint(&repo.root, "slice3-self-heal", &blueprint).expect("save blueprint");

    let mock_dir = TempDir::new().expect("mock dir");
    let agy_args = mock_dir.path().join("agy_args.log");
    let agy_stdin = mock_dir.path().join("agy_stdin.log");
    let mock_agy =
        create_stdin_recording_mock_cli(mock_dir.path(), "heal_agy", "agy", &agy_args, &agy_stdin);

    let checkout_args = mock_dir.path().join("checkout_args.log");
    let checkout_stdin = mock_dir.path().join("checkout_stdin.log");
    // HoldOpen keeps worker-checkout mid-turn after receiving self-heal prompts so this test
    // deterministically exercises explicit worker checkpoints (daemon auto-checkpoint on turn end
    // is tested separately in `slice3_auto_checkpoint_heals_when_worker_finishes_turn_without_checkpoint`).
    let mock_claude = create_mock_cli_with_turn_control(
        mock_dir.path(),
        "heal_claude",
        "claude",
        &checkout_args,
        &checkout_stdin,
        MockTurnMode::HoldOpen,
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
    overrides.insert("claude".to_string(), mock_claude);

    let up_resp = client
        .post(format!("{base}{ROUTE_TEAMS_UP}"))
        .bearer_auth(&operator.token)
        .json(&TeamUpRequest {
            team_name: "slice3-self-heal".to_string(),
            initial_objective: Some("Modify auth and checkout safely".to_string()),
            cli_binary_overrides: overrides,
            dry_run: false,
        })
        .send()
        .await
        .expect("POST /api/v1/teams/up");
    assert_eq!(up_resp.status(), StatusCode::OK);
    let team_up: TeamUpResponse = up_resp.json().await.expect("parse TeamUpResponse");
    assert_eq!(team_up.agents.len(), 3);

    let spawned_pids: Vec<u32> = team_up.agents.iter().filter_map(|a| a.pid).collect();
    let ws_auth = team_up
        .agents
        .iter()
        .find(|a| a.agent_id == "worker-auth")
        .expect("worker-auth")
        .workspace_id
        .clone();
    let ws_checkout = team_up
        .agents
        .iter()
        .find(|a| a.agent_id == "worker-checkout")
        .expect("worker-checkout")
        .workspace_id
        .clone();
    let ws_auth_path = resolve_workspace_path(&repo.root, &ws_auth);
    let ws_checkout_path = resolve_workspace_path(&repo.root, &ws_checkout);

    // -----------------------------------------------------------------------
    // Part 1: Two parallel agents edit coupled symbols -> automatic soft-lease warning
    // (NO manual `leases/touch` call — relies on the live `notify` watcher!)
    // -----------------------------------------------------------------------
    write_file_utf8(
        &ws_auth_path.join("src/auth/session.rs"),
        r#"pub struct UserSession {
    pub user_id: String,
    pub token: String,
    pub audience: String,
}

pub fn verify_session(session: &UserSession) -> bool {
    !session.user_id.is_empty() && session.token.starts_with("tok_") && !session.audience.is_empty()
}
"#,
    );

    // Wait for watcher to automatically register worker-auth's lease on UserSession
    let lease_deadline = Instant::now() + Duration::from_secs(10);
    let mut auth_leased = false;
    while Instant::now() < lease_deadline {
        let leases: LeasesResponse = client
            .get(format!("{base}{ROUTE_LEASES}"))
            .bearer_auth(&lock.token)
            .query(&[("agent_id", "worker-auth")])
            .send()
            .await
            .expect("GET leases")
            .json()
            .await
            .expect("parse leases");
        if leases
            .leases
            .iter()
            .any(|l| l.file_path == "src/auth/session.rs" && l.symbol_name == "UserSession")
        {
            auth_leased = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    assert!(
        auth_leased,
        "watcher must automatically register worker-auth's UserSession lease"
    );

    let expected_alert = format_semantic_alert("worker-auth", "UserSession", "src/auth/session.rs");

    // worker-checkout's pre-edit hook on coupled src/checkout.rs receives the soft-lease warning
    let pre_edit: HookPreEditResponse = client
        .post(format!("{base}{ROUTE_HOOK_PRE_EDIT}"))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-checkout".to_string(),
            file_path: Some("src/checkout.rs".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: Some(ws_checkout.clone()),
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("pre-edit worker-checkout")
        .json()
        .await
        .expect("parse pre-edit");
    assert!(pre_edit.allow);
    assert!(
        pre_edit.collisions.iter().any(|c| {
            c.kind == LeaseCollisionKind::ImportCoupled
                && c.lease.symbol_name == "UserSession"
                && c.message == expected_alert
        }),
        "expected automatic ImportCoupled collision, got {:?}",
        pre_edit.collisions
    );
    assert!(pre_edit.injected_context.contains(&expected_alert));

    // `#ast-alerts` carries the soft-lease warning automatically
    let ast_alerts: Vec<AgentMessage> = client
        .get(format!("{base}{ROUTE_BUS_MESSAGES}"))
        .bearer_auth(&lock.token)
        .query(&[("channel", CHANNEL_AST_ALERTS)])
        .send()
        .await
        .expect("GET #ast-alerts")
        .json()
        .await
        .expect("parse #ast-alerts");
    assert!(
        ast_alerts.iter().any(|m| m.body.contains(&expected_alert)),
        "#ast-alerts must contain automatic soft-lease warning, got {:?}",
        ast_alerts
    );

    // -----------------------------------------------------------------------
    // Part 2: Attempt 1 — worker-checkout breaks verification & checkpoints ready_for_gate=true
    // (NO manual `gate/run` call — Shadow Gate runs automatically!)
    // -----------------------------------------------------------------------
    write_file_utf8(
        &ws_checkout_path.join("src/checkout.rs"),
        r#"use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session, "unexpected_extra_arg") {
        return Err("unauthorized");
    }
    Ok(amount_cents)
}
"#,
    );

    let ckpt1_resp = client
        .post(format!("{base}{ROUTE_CHECKPOINTS}"))
        .bearer_auth(&operator.token)
        .json(&CheckpointApiRequest {
            workspace: ws_checkout.clone(),
            summary: "broken checkout signature attempt 1".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-checkout".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("POST checkpoint 1");
    assert_eq!(ckpt1_resp.status(), StatusCode::OK);
    let ckpt1: CheckpointApiResponse = ckpt1_resp.json().await.expect("parse ckpt1");

    let heal1 = poll_heal_status(
        &client,
        &base,
        &lock.token,
        "worker-checkout",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::AwaitingFix && s.attempts == 1,
    )
    .await;
    assert_eq!(heal1.max_attempts, 3);
    assert_eq!(
        heal1.last_failed_state_id.as_deref(),
        Some(ckpt1.node.id.as_str())
    );
    assert!(
        heal1.prompt_delivered,
        "self-heal prompt must be delivered to live worker-checkout: {heal1:?}"
    );
    let diag1 = heal1
        .last_diagnostic
        .as_ref()
        .expect("last_diagnostic must be populated");
    assert_eq!(diag1.status, "FAILED");
    assert!(
        diag1.excerpt.contains("E0061") || diag1.excerpt.contains("verify_session"),
        "diagnostic excerpt must include real rustc error, got:\n{}",
        diag1.excerpt
    );

    // Verify DM to worker-checkout and #gate-events carry the routed diagnostic
    let dm_msgs: Vec<AgentMessage> = client
        .get(format!("{base}{ROUTE_BUS_MESSAGES}"))
        .bearer_auth(&operator.token)
        .query(&[("channel", "dm:worker-checkout")])
        .send()
        .await
        .expect("GET dm:worker-checkout")
        .json()
        .await
        .expect("parse dm:worker-checkout");
    assert!(
        dm_msgs.iter().any(|m| {
            m.body.starts_with(SELF_HEAL_PROMPT_PREFIX)
                && m.body.contains("attempt 1/3")
                && (m.body.contains("E0061") || m.body.contains("verify_session"))
        }),
        "dm:worker-checkout must contain formatted self-heal prompt with rustc diagnostics: {dm_msgs:?}"
    );

    let gate_msgs: Vec<AgentMessage> = client
        .get(format!("{base}{ROUTE_BUS_MESSAGES}"))
        .bearer_auth(&lock.token)
        .query(&[("channel", CHANNEL_GATE_EVENTS)])
        .send()
        .await
        .expect("GET #gate-events")
        .json()
        .await
        .expect("parse #gate-events");
    assert!(
        gate_msgs
            .iter()
            .any(|m| m.body.contains("E0061") || m.body.contains("verify_session")),
        "#gate-events must contain compiler diagnostics: {gate_msgs:?}"
    );

    // Verify the LIVE mock agent actually received the self-heal prompt on stdin
    let received_prompt_1 = wait_for_stdin_prompt(&checkout_stdin, Duration::from_secs(10), |p| {
        p.contains(SELF_HEAL_PROMPT_PREFIX)
            && p.contains("attempt 1/3")
            && (p.contains("E0061") || p.contains("verify_session"))
    });
    assert!(received_prompt_1.contains(&ckpt1.node.id));

    // -----------------------------------------------------------------------
    // Part 3: Attempt 2 — a second broken checkpoint proves iterative self-heal
    // -----------------------------------------------------------------------
    write_file_utf8(
        &ws_checkout_path.join("src/checkout.rs"),
        r#"use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(_session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session("wrong_type_not_session") {
        return Err("unauthorized");
    }
    Ok(amount_cents)
}
"#,
    );

    let ckpt2_resp = client
        .post(format!("{base}{ROUTE_CHECKPOINTS}"))
        .bearer_auth(&operator.token)
        .json(&CheckpointApiRequest {
            workspace: ws_checkout.clone(),
            summary: "broken checkout type mismatch attempt 2".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-checkout".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("POST checkpoint 2");
    assert_eq!(ckpt2_resp.status(), StatusCode::OK);
    let ckpt2: CheckpointApiResponse = ckpt2_resp.json().await.expect("parse ckpt2");

    let heal2 = poll_heal_status(
        &client,
        &base,
        &lock.token,
        "worker-checkout",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::AwaitingFix && s.attempts == 2,
    )
    .await;
    assert_eq!(
        heal2.last_failed_state_id.as_deref(),
        Some(ckpt2.node.id.as_str())
    );
    assert!(heal2.prompt_delivered);

    let received_prompt_2 = wait_for_stdin_prompt(&checkout_stdin, Duration::from_secs(10), |p| {
        p.contains(SELF_HEAL_PROMPT_PREFIX)
            && p.contains("attempt 2/3")
            && (p.contains("E0308") || p.contains("mismatched types"))
    });
    assert!(received_prompt_2.contains(&ckpt2.node.id));

    // -----------------------------------------------------------------------
    // Part 4: Fix written + re-checkpointed ready -> VERIFIED_INTEGRATED, Healed, leases released
    // -----------------------------------------------------------------------
    write_file_utf8(
        &ws_checkout_path.join("src/checkout.rs"),
        r#"use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session) {
        return Err("unauthorized");
    }
    Ok(amount_cents.saturating_add(1))
}
"#,
    );

    let ckpt3_resp = client
        .post(format!("{base}{ROUTE_CHECKPOINTS}"))
        .bearer_auth(&operator.token)
        .json(&CheckpointApiRequest {
            workspace: ws_checkout.clone(),
            summary: "fix checkout call to verify_session".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-checkout".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("POST checkpoint 3");
    assert_eq!(ckpt3_resp.status(), StatusCode::OK);
    let ckpt3: CheckpointApiResponse = ckpt3_resp.json().await.expect("parse ckpt3");

    let healed = poll_heal_status(
        &client,
        &base,
        &lock.token,
        "worker-checkout",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::Healed,
    )
    .await;
    assert_eq!(
        healed.healed_state_id.as_deref(),
        Some(ckpt3.node.id.as_str())
    );

    // Shadow Queue is green: ckpt3 is integrated, queued_nodes empty
    let gate_status: GateStatus = client
        .get(format!("{base}{ROUTE_GATE_STATUS}"))
        .bearer_auth(&lock.token)
        .send()
        .await
        .expect("GET gate/status")
        .json()
        .await
        .expect("parse GateStatus");
    assert!(
        gate_status.queued_nodes.is_empty(),
        "shadow queue must be drained: {:?}",
        gate_status.queued_nodes
    );
    assert!(
        gate_status
            .integrated_nodes
            .iter()
            .any(|n| n.id == ckpt3.node.id && n.verification.is_integrated()),
        "fixed checkpoint must be VERIFIED_INTEGRATED: {:?}",
        gate_status.integrated_nodes
    );

    // worker-checkout's leases must be released upon integration
    let checkout_leases: LeasesResponse = client
        .get(format!("{base}{ROUTE_LEASES}"))
        .bearer_auth(&lock.token)
        .query(&[("workspace", ws_checkout.as_str())])
        .send()
        .await
        .expect("GET checkout leases")
        .json()
        .await
        .expect("parse checkout leases");
    assert!(
        checkout_leases.leases.is_empty(),
        "integrated workspace leases must be released, got {:?}",
        checkout_leases.leases
    );

    // CLI `rly gate heal --json` reflects the healed status
    let cli_heal = run_rly_json(&repo.root, &["gate", "heal", "--json"]);
    let parsed_cli_heal: SelfHealResponse =
        serde_json::from_value(cli_heal.clone()).expect("parse `rly gate heal --json`");
    assert!(parsed_cli_heal
        .agents
        .iter()
        .any(|a| a.agent_id == "worker-checkout" && a.phase == SelfHealPhase::Healed));

    // Clean shutdown: daemon.json removed and zero orphan processes
    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());

    let reap_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < reap_deadline {
        if spawned_pids.iter().all(|&pid| !is_pid_alive(pid)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "orphan mock processes still alive after shutdown: {:?}",
        spawned_pids
            .into_iter()
            .filter(|&p| is_pid_alive(p))
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice3_self_heal_exhaustion_escalates_to_lead_and_stops_prompting() {
    let config = RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
        },
        semantic: SemanticConfig {
            enabled: true,
            watch_debounce_ms: 100,
            block_on_collision: false,
        },
        gate: GateAutomationConfig {
            auto_run: true,
            self_heal: true,
            max_self_heal_attempts: 2,
        },
        ..Default::default()
    };

    let repo = TestRepo::new_rust_session_fixture(config);
    run_rly_ok(&repo.root, &["init"]);

    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: "slice3-exhaust".to_string(),
            description: "Slice 3 self-heal exhaustion squad".to_string(),
            mode: GovernanceMode::Autonomous,
        },
        agents: vec![
            TeamAgentSpec {
                permission_mode: None,
                name: "lead-architect".to_string(),
                role: AgentRole::Lead,
                cli: "agy".to_string(),
                default_model: "gemini-4-neon-high".to_string(),
                default_effort: EffortLevel::High,
                can_spawn: true,
                can_adjust_compute: true,
                persistent: true,
                context_policy: manual_policy(),
            },
            TeamAgentSpec {
                permission_mode: None,
                name: "worker-b".to_string(),
                role: AgentRole::Worker,
                cli: "claude".to_string(),
                default_model: "sonnet".to_string(),
                default_effort: EffortLevel::Medium,
                can_spawn: false,
                can_adjust_compute: false,
                persistent: false,
                context_policy: manual_policy(),
            },
        ],
    };
    save_team_blueprint(&repo.root, "slice3-exhaust", &blueprint).expect("save blueprint");

    let mock_dir = TempDir::new().expect("mock dir");
    let lead_args = mock_dir.path().join("lead_args.log");
    let lead_stdin = mock_dir.path().join("lead_stdin.log");
    let mock_agy = create_stdin_recording_mock_cli(
        mock_dir.path(),
        "exhaust_lead",
        "agy",
        &lead_args,
        &lead_stdin,
    );

    let worker_args = mock_dir.path().join("worker_args.log");
    let worker_stdin = mock_dir.path().join("worker_stdin.log");
    let mock_claude = create_mock_cli_with_turn_control(
        mock_dir.path(),
        "exhaust_worker",
        "claude",
        &worker_args,
        &worker_stdin,
        MockTurnMode::HoldOpen,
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
    overrides.insert("claude".to_string(), mock_claude);

    let up_resp = client
        .post(format!("{base}{ROUTE_TEAMS_UP}"))
        .bearer_auth(&operator.token)
        .json(&TeamUpRequest {
            team_name: "slice3-exhaust".to_string(),
            initial_objective: Some("Test self-heal exhaustion".to_string()),
            cli_binary_overrides: overrides,
            dry_run: false,
        })
        .send()
        .await
        .expect("teams/up");
    assert_eq!(up_resp.status(), StatusCode::OK);
    let team_up: TeamUpResponse = up_resp.json().await.expect("parse TeamUpResponse");
    let spawned_pids: Vec<u32> = team_up.agents.iter().filter_map(|a| a.pid).collect();
    let ws_b = team_up
        .agents
        .iter()
        .find(|a| a.agent_id == "worker-b")
        .expect("worker-b")
        .workspace_id
        .clone();
    let ws_b_path = resolve_workspace_path(&repo.root, &ws_b);

    // Trigger 2 allowed self-heal attempts (1 <= 2, 2 <= 2)
    for attempt in 1..=2u32 {
        write_file_utf8(
            &ws_b_path.join("src/checkout.rs"),
            &format!(
                "use crate::auth::session::{{verify_session, UserSession}};\n\
                 pub fn process_checkout(s: &UserSession, _: u64) -> Result<u64, &'static str> {{\n\
                     let _ = verify_session(s, {attempt});\n\
                     Ok(0)\n\
                 }}\n"
            ),
        );
        let resp = client
            .post(format!("{base}{ROUTE_CHECKPOINTS}"))
            .bearer_auth(&operator.token)
            .json(&CheckpointApiRequest {
                workspace: ws_b.clone(),
                summary: format!("broken attempt {attempt}"),
                ready_for_gate: true,
                agent_id: Some("worker-b".to_string()),
                compute: None,
            })
            .send()
            .await
            .expect("checkpoint");
        assert_eq!(resp.status(), StatusCode::OK);

        let st = poll_heal_status(
            &client,
            &base,
            &lock.token,
            "worker-b",
            Duration::from_secs(15),
            |s| s.phase == SelfHealPhase::AwaitingFix && s.attempts == attempt,
        )
        .await;
        assert!(st.prompt_delivered);

        let expected_tag = format!("attempt {attempt}/2");
        wait_for_stdin_prompt(&worker_stdin, Duration::from_secs(10), |p| {
            p.contains(SELF_HEAL_PROMPT_PREFIX) && p.contains(&expected_tag)
        });
    }

    let prompts_before_exhaustion = decode_mock_stdin_prompts(&worker_stdin)
        .into_iter()
        .filter(|p| p.contains(SELF_HEAL_PROMPT_PREFIX))
        .count();
    assert_eq!(prompts_before_exhaustion, 2);

    // 3rd failure exceeds max_self_heal_attempts (2) -> Exhausted + Lead escalation DM, NO 3rd prompt to worker-b
    write_file_utf8(
        &ws_b_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(s: &UserSession, _: u64) -> Result<u64, &'static str> {\n\
             let _ = verify_session(s, 3);\n\
             Ok(0)\n\
         }\n",
    );
    let ckpt3 = client
        .post(format!("{base}{ROUTE_CHECKPOINTS}"))
        .bearer_auth(&operator.token)
        .json(&CheckpointApiRequest {
            workspace: ws_b.clone(),
            summary: "broken attempt 3 exceeds max".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-b".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("checkpoint 3");
    assert_eq!(ckpt3.status(), StatusCode::OK);

    let exhausted = poll_heal_status(
        &client,
        &base,
        &lock.token,
        "worker-b",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::Exhausted,
    )
    .await;
    assert_eq!(exhausted.max_attempts, 2);
    assert_eq!(exhausted.attempts, exhausted.max_attempts + 1);

    // Lead escalation DM must exist on `dm:lead-architect`
    let lead_dms: Vec<AgentMessage> = client
        .get(format!("{base}{ROUTE_BUS_MESSAGES}"))
        .bearer_auth(&operator.token)
        .query(&[("channel", "dm:lead-architect")])
        .send()
        .await
        .expect("GET dm:lead-architect")
        .json()
        .await
        .expect("parse dm:lead-architect");
    assert!(
        lead_dms.iter().any(|m| {
            let lower = m.body.to_ascii_lowercase();
            m.body.contains("worker-b")
                && (lower.contains("exhaust")
                    || lower.contains("escalat")
                    || lower.contains("max")
                    || lower.contains("self-heal"))
        }),
        "expected exhaustion escalation DM to `dm:lead-architect`, got {lead_dms:?}"
    );

    // Verify no additional self-heal prompt was sent to worker-b after exhaustion
    tokio::time::sleep(Duration::from_millis(300)).await;
    let prompts_after_exhaustion = decode_mock_stdin_prompts(&worker_stdin)
        .into_iter()
        .filter(|p| p.contains(SELF_HEAL_PROMPT_PREFIX))
        .count();
    assert_eq!(
        prompts_after_exhaustion, 2,
        "daemon must stop prompting worker-b once self-heal is Exhausted"
    );

    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());

    let reap_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < reap_deadline {
        if spawned_pids.iter().all(|&pid| !is_pid_alive(pid)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("orphan processes remained after exhaustion test shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice3_cli_checkpoint_routes_through_live_daemon_and_triggers_auto_gate() {
    let config = RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
        },
        semantic: SemanticConfig {
            enabled: true,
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
            "ws-cli",
            "--agent",
            "worker-cli",
            "--cli",
            "claude",
        ],
    );
    let ws_cli_path = resolve_workspace_path(&repo.root, "ws-cli");

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let base = lock.base_url();
    let client = reqwest::Client::new();

    // 1. Introduce a compile break and run `rly checkpoint ws-cli -m ... --ready` via the CLI
    write_file_utf8(
        &ws_cli_path.join("src/checkout.rs"),
        r#"use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session, "cli_extra_arg") {
        return Err("unauthorized");
    }
    Ok(amount_cents)
}
"#,
    );

    let broken_val = run_rly_json(
        &repo.root,
        &[
            "checkpoint",
            "ws-cli",
            "-m",
            "cli broken checkpoint",
            "--ready",
            "--agent",
            "worker-cli",
            "--json",
        ],
    );
    let broken_id = broken_val["id"]
        .as_str()
        .expect("CLI checkpoint JSON must include StateNode id")
        .to_string();

    // Live daemon must automatically run the Shadow Gate without any `rly gate run` call
    let heal = poll_heal_status(
        &client,
        &base,
        &lock.token,
        "worker-cli",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::AwaitingFix && s.attempts == 1,
    )
    .await;
    assert_eq!(
        heal.last_failed_state_id.as_deref(),
        Some(broken_id.as_str())
    );
    let diag = heal
        .last_diagnostic
        .as_ref()
        .expect("diagnostic must be recorded");
    assert!(
        diag.excerpt.contains("E0061") || diag.excerpt.contains("verify_session"),
        "expected rustc diagnostics from auto-run triggered by CLI checkpoint, got:\n{}",
        diag.excerpt
    );

    // 2. Fix the workspace and run `rly checkpoint ws-cli -m ... --ready` again -> auto-heals!
    write_file_utf8(
        &ws_cli_path.join("src/checkout.rs"),
        r#"use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session) {
        return Err("unauthorized");
    }
    Ok(amount_cents + 5)
}
"#,
    );

    let fixed_val = run_rly_json(
        &repo.root,
        &[
            "checkpoint",
            "ws-cli",
            "-m",
            "cli fixed checkpoint",
            "--ready",
            "--agent",
            "worker-cli",
            "--json",
        ],
    );
    let fixed_id = fixed_val["id"]
        .as_str()
        .expect("CLI fixed checkpoint JSON must include StateNode id")
        .to_string();

    let healed = poll_heal_status(
        &client,
        &base,
        &lock.token,
        "worker-cli",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::Healed,
    )
    .await;
    assert_eq!(healed.healed_state_id.as_deref(), Some(fixed_id.as_str()));

    let gate_status: GateStatus = client
        .get(format!("{base}{ROUTE_GATE_STATUS}"))
        .bearer_auth(&lock.token)
        .send()
        .await
        .expect("GET gate/status")
        .json()
        .await
        .expect("parse GateStatus");
    assert!(gate_status.queued_nodes.is_empty());
    assert!(gate_status
        .integrated_nodes
        .iter()
        .any(|n| n.id == fixed_id && n.verification.is_integrated()));

    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice3_auto_checkpoint_heals_when_worker_finishes_turn_without_checkpoint() {
    let config = RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
        },
        semantic: SemanticConfig {
            enabled: true,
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

    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: "slice3-auto-ckpt".to_string(),
            description: "Slice 3 daemon-side auto-checkpoint on turn completion".to_string(),
            mode: GovernanceMode::Autonomous,
        },
        agents: vec![TeamAgentSpec {
            permission_mode: None,
            name: "worker-auto".to_string(),
            role: AgentRole::Worker,
            cli: "claude".to_string(),
            default_model: "sonnet".to_string(),
            default_effort: EffortLevel::Medium,
            can_spawn: false,
            can_adjust_compute: false,
            persistent: false,
            context_policy: manual_policy(),
        }],
    };
    save_team_blueprint(&repo.root, "slice3-auto-ckpt", &blueprint).expect("save blueprint");

    let mock_dir = TempDir::new().expect("mock dir");
    let args_log = mock_dir.path().join("auto_args.log");
    let stdin_log = mock_dir.path().join("auto_stdin.log");
    let release_turn_file = mock_dir.path().join("release_self_heal_turn.flag");
    let mock_claude = create_mock_cli_with_turn_control(
        mock_dir.path(),
        "auto_ckpt_claude",
        "claude",
        &args_log,
        &stdin_log,
        MockTurnMode::WaitForFile(release_turn_file.clone()),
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
            team_name: "slice3-auto-ckpt".to_string(),
            initial_objective: None,
            cli_binary_overrides: overrides,
            dry_run: false,
        })
        .send()
        .await
        .expect("POST /api/v1/teams/up");
    assert_eq!(up_resp.status(), StatusCode::OK);
    let team_up: TeamUpResponse = up_resp.json().await.expect("parse TeamUpResponse");
    let spawned_pids: Vec<u32> = team_up.agents.iter().filter_map(|a| a.pid).collect();
    let ws_auto = team_up.agents[0].workspace_id.clone();
    let ws_auto_path = resolve_workspace_path(&repo.root, &ws_auto);

    // 1. Introduce a compile break and submit it -> Shadow Gate quarantines & prompts worker-auto
    write_file_utf8(
        &ws_auto_path.join("src/checkout.rs"),
        r#"use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session, "broken_auto_ckpt") {
        return Err("unauthorized");
    }
    Ok(amount_cents)
}
"#,
    );

    let broken_ckpt: CheckpointApiResponse = client
        .post(format!("{base}{ROUTE_CHECKPOINTS}"))
        .bearer_auth(&operator.token)
        .json(&CheckpointApiRequest {
            workspace: ws_auto.clone(),
            summary: "broken before auto-checkpoint fix".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-auto".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("POST broken checkpoint")
        .json()
        .await
        .expect("parse broken checkpoint");

    let awaiting = poll_heal_status(
        &client,
        &base,
        &lock.token,
        "worker-auto",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::AwaitingFix && s.attempts == 1,
    )
    .await;
    assert!(awaiting.prompt_delivered);
    assert_eq!(
        awaiting.last_failed_state_id.as_deref(),
        Some(broken_ckpt.node.id.as_str())
    );

    // Wait until the live mock agent has received the self-heal prompt (and is holding mid-turn)
    wait_for_stdin_prompt(&stdin_log, Duration::from_secs(10), |p| {
        p.contains(SELF_HEAL_PROMPT_PREFIX) && p.contains(&broken_ckpt.node.id)
    });

    // 2. Worker fixes the file in its workspace and merely finishes its turn — NO checkpoint call!
    write_file_utf8(
        &ws_auto_path.join("src/checkout.rs"),
        r#"use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session) {
        return Err("unauthorized");
    }
    Ok(amount_cents + 42)
}
"#,
    );
    write_file_utf8(&release_turn_file, "finish-turn\n");

    // 3. rlyd must auto-checkpoint, run the Shadow Gate, and transition worker-auto to Healed
    let healed = poll_heal_status(
        &client,
        &base,
        &lock.token,
        "worker-auto",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::Healed,
    )
    .await;
    let auto_state_id = healed
        .healed_state_id
        .as_deref()
        .expect("healed_state_id must record the daemon auto-checkpoint")
        .to_string();
    assert_ne!(auto_state_id, broken_ckpt.node.id);

    let gate_status: GateStatus = client
        .get(format!("{base}{ROUTE_GATE_STATUS}"))
        .bearer_auth(&lock.token)
        .send()
        .await
        .expect("GET gate/status")
        .json()
        .await
        .expect("parse GateStatus");
    assert!(gate_status.queued_nodes.is_empty());
    let integrated = gate_status
        .integrated_nodes
        .iter()
        .find(|n| n.id == auto_state_id)
        .unwrap_or_else(|| {
            panic!(
                "auto-checkpoint {auto_state_id} not found in integrated_nodes: {:?}",
                gate_status.integrated_nodes
            )
        });
    assert!(integrated.verification.is_integrated());
    assert!(
        integrated.intent.contains("auto-checkpointed"),
        "auto-checkpoint StateNode intent should identify daemon auto-checkpointing, got: {}",
        integrated.intent
    );

    // `#gate-events` must carry the `SELF-HEAL:` auto-checkpoint notice
    let gate_msgs: Vec<AgentMessage> = client
        .get(format!("{base}{ROUTE_BUS_MESSAGES}"))
        .bearer_auth(&lock.token)
        .query(&[("channel", CHANNEL_GATE_EVENTS)])
        .send()
        .await
        .expect("GET #gate-events")
        .json()
        .await
        .expect("parse #gate-events");
    assert!(
        gate_msgs.iter().any(|m| {
            m.body.contains("SELF-HEAL:")
                && m.body.contains("auto-checkpointed")
                && m.body.contains(&auto_state_id)
        }),
        "expected SELF-HEAL auto-checkpoint notice for {auto_state_id} on #gate-events, got: {gate_msgs:?}"
    );

    // Leases held by ws_auto are released upon integration
    let leases: LeasesResponse = client
        .get(format!("{base}{ROUTE_LEASES}"))
        .bearer_auth(&lock.token)
        .query(&[("workspace", ws_auto.as_str())])
        .send()
        .await
        .expect("GET ws_auto leases")
        .json()
        .await
        .expect("parse ws_auto leases");
    assert!(leases.leases.is_empty());

    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());

    let reap_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < reap_deadline {
        if spawned_pids.iter().all(|&pid| !is_pid_alive(pid)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("orphan processes remained after auto-checkpoint test shutdown");
}
