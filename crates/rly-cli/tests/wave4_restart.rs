mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{
    create_mock_cli_with_turn_control, create_stdin_recording_mock_cli, decode_mock_stdin_prompts,
    fast_rust_verify_cmd, operator_lock, resolve_workspace_path, rly_bin, run_rly_json, run_rly_ok,
    write_file_utf8, MockTurnMode, TestRepo,
};
use reqwest::StatusCode;
use rly_core::{
    daemon_lock_path, relay_db_path, save_team_blueprint, AdapterMode, AgentMessage, AgentRole,
    AgentStatus, CheckpointApiRequest, CheckpointApiResponse, ContextPolicy, DaemonLockInfo,
    DaemonStatusResponse, EffortLevel, GateAutomationConfig, GateStatus, GovernanceMode,
    HealthResponse, LeaseReleaseRequest, LeaseReleaseResponse, LeaseTouchRequest, LeasesResponse,
    RelayConfig, RuntimeAgentInfo, SelfHealPhase, SelfHealResponse, SelfHealStatus, SemanticConfig,
    SpawnAgentRequest, SqliteStateStore, StateStore, TeamAgentSpec, TeamBlueprint, TeamMeta,
    TeamUpRequest, TeamUpResponse, VerificationConfig, DAEMON_NS_OPEN_PROMPTS, DAEMON_NS_SELF_HEAL,
    ENV_OPERATOR_DIR, ROUTE_BUS_MESSAGES, ROUTE_CHECKPOINTS, ROUTE_GATE_HEAL, ROUTE_GATE_STATUS,
    ROUTE_HEALTH, ROUTE_LEASES, ROUTE_LEASES_RELEASE, ROUTE_LEASES_TOUCH, ROUTE_STATUS,
    ROUTE_TEAMS_UP, SELF_HEAL_PROMPT_PREFIX,
};
use rly_runtime::is_pid_alive;
use tempfile::TempDir;

/// Real independent daemon OS process (`rly --repo <repo> daemon serve --port 0`), which invokes
/// `rly_daemon::run_daemon_forever` (the exact `rlyd` runtime) and guarantees cleanup on Drop.
struct RealDaemonProcess {
    repo_root: PathBuf,
    child: Option<Child>,
    _operator_dir: TempDir,
    /// The operator's credential.
    pub lock: DaemonLockInfo,
}

impl RealDaemonProcess {
    async fn start(repo_root: &Path) -> Self {
        let operator_dir = tempfile::tempdir().expect("operator dir");
        let mut child = Command::new(rly_bin())
            .arg("--repo")
            .arg(repo_root)
            .args(["daemon", "serve", "--port", "0"])
            .current_dir(repo_root)
            .env(ENV_OPERATOR_DIR, operator_dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn real daemon process (`rly daemon serve`)");

        let expected_pid = child.id();
        let lock_path = daemon_lock_path(repo_root);
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(15);

        let lock = loop {
            if let Ok(Some(status)) = child.try_wait() {
                panic!("real daemon process exited early with status {status}");
            }
            if let Ok(raw) = fs::read_to_string(&lock_path) {
                if let Ok(info) = serde_json::from_str::<DaemonLockInfo>(&raw) {
                    if info.pid == expected_pid {
                        let url = format!("{}{ROUTE_HEALTH}", info.base_url());
                        if let Ok(resp) = client.get(&url).send().await {
                            if resp.status() == StatusCode::OK {
                                if let Ok(health) = resp.json::<HealthResponse>().await {
                                    if health.pid == expected_pid {
                                        break info;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for real daemon (pid={expected_pid}) to write {} and serve /health",
                lock_path.display()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        Self {
            repo_root: repo_root.to_path_buf(),
            child: Some(child),
            _operator_dir: operator_dir,
            lock: operator_lock(&lock),
        }
    }

    fn base_url(&self) -> String {
        self.lock.base_url()
    }

    fn token(&self) -> &str {
        &self.lock.token
    }

    /// Stop via real CLI `rly daemon stop` and wait for the daemon process to exit and remove
    /// `.relay/daemon.json`. Returns elapsed stop duration.
    async fn stop(mut self, timeout: Duration) -> Duration {
        let started = Instant::now();
        run_rly_ok(&self.repo_root, &["daemon", "stop"]);

        let deadline = Instant::now() + timeout;
        let mut child = self.child.take().expect("daemon child present");
        loop {
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "real daemon (pid={}) did not exit within {:?} after `rly daemon stop`",
                    self.lock.pid, timeout
                );
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        let elapsed = started.elapsed();
        assert!(
            !daemon_lock_path(&self.repo_root).exists(),
            ".relay/daemon.json must be removed after `rly daemon stop`"
        );
        elapsed
    }
}

impl Drop for RealDaemonProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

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
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    panic!("timed out waiting for SelfHealStatus on `{agent_id}`; last response: {last:?}");
}

/// Wait until `agent_id` is idle again and has billed at least `billed` tokens.
async fn wait_for_billed_turns(
    client: &reqwest::Client,
    daemon: &RealDaemonProcess,
    agent_id: &str,
    billed: u64,
) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let status: DaemonStatusResponse = client
            .get(format!("{}{ROUTE_STATUS}", daemon.base_url()))
            .bearer_auth(daemon.token())
            .send()
            .await
            .expect("GET /api/v1/status")
            .json()
            .await
            .expect("parse DaemonStatusResponse");
        let found = status.telemetry.iter().find(|t| t.agent_id == agent_id);
        if found.is_some_and(|t| t.status == AgentStatus::Idle && t.usage.billed_tokens() >= billed)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "`{agent_id}` did not finish its turns ({billed} billed tokens): {found:#?}"
        );
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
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
        std::thread::sleep(Duration::from_millis(50));
    }
    let seen = decode_mock_stdin_prompts(stdin_log);
    panic!(
        "timed out waiting for matching stdin prompt in {}; seen prompts: {seen:#?}",
        stdin_log.display()
    );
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
        "orphan processes still alive: {:?}",
        pids.iter()
            .copied()
            .filter(|&p| is_pid_alive(p))
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_continues_self_heal_attempts_and_persists_exhausted_and_healed_cleanup() {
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
            name: "w4-restart-heal".to_string(),
            description: "Wave 4 restart self-heal persistence squad".to_string(),
            mode: GovernanceMode::Autonomous,
        },
        agents: vec![
            TeamAgentSpec {
                permission_mode: None,
                name: "lead-architect".to_string(),
                role: AgentRole::Lead,
                cli: "agy".to_string(),
                default_model: "gemini-4-neon-low".to_string(),
                default_effort: EffortLevel::Low,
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
    save_team_blueprint(&repo.root, "w4-restart-heal", &blueprint).expect("save blueprint");

    let mock_dir = TempDir::new().expect("mock dir");
    let mock_agy = create_stdin_recording_mock_cli(
        mock_dir.path(),
        "r_lead",
        "agy",
        &mock_dir.path().join("lead_args.log"),
        &mock_dir.path().join("lead_stdin.log"),
    );
    let worker_stdin = mock_dir.path().join("worker_stdin.log");
    let mock_claude = create_mock_cli_with_turn_control(
        mock_dir.path(),
        "r_worker",
        "claude",
        &mock_dir.path().join("worker_args.log"),
        &worker_stdin,
        MockTurnMode::HoldOpen,
    );

    let client = reqwest::Client::new();

    // --- Daemon #1: Attempt 1 fails -> AwaitingFix (attempts=1) ---
    let daemon1 = RealDaemonProcess::start(&repo.root).await;
    let mut overrides = BTreeMap::new();
    overrides.insert("agy".to_string(), mock_agy.clone());
    overrides.insert("claude".to_string(), mock_claude.clone());

    let team_up: TeamUpResponse = client
        .post(format!("{}{ROUTE_TEAMS_UP}", daemon1.base_url()))
        .bearer_auth(daemon1.token())
        .json(&TeamUpRequest {
            team_name: "w4-restart-heal".to_string(),
            initial_objective: Some("Restart self-heal test".to_string()),
            cli_binary_overrides: overrides,
            dry_run: false,
        })
        .send()
        .await
        .expect("teams/up")
        .json()
        .await
        .expect("parse TeamUpResponse");

    let pids_1: Vec<u32> = team_up.agents.iter().filter_map(|a| a.pid).collect();
    let ws_b = team_up
        .agents
        .iter()
        .find(|a| a.agent_id == "worker-b")
        .expect("worker-b")
        .workspace_id
        .clone();
    let ws_b_path = resolve_workspace_path(&repo.root, &ws_b);

    write_file_utf8(
        &ws_b_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(s: &UserSession, _: u64) -> Result<u64, &'static str> {\n\
             let _ = verify_session(s, 1);\n\
             Ok(0)\n\
         }\n",
    );
    let ckpt1: CheckpointApiResponse = client
        .post(format!("{}{ROUTE_CHECKPOINTS}", daemon1.base_url()))
        .bearer_auth(daemon1.token())
        .json(&CheckpointApiRequest {
            workspace: ws_b.clone(),
            summary: "broken attempt 1 before restart".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-b".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("checkpoint 1")
        .json()
        .await
        .expect("parse ckpt1");

    let heal1 = poll_heal_status(
        &client,
        &daemon1.base_url(),
        daemon1.token(),
        "worker-b",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::AwaitingFix && s.attempts == 1,
    )
    .await;
    assert_eq!(
        heal1.last_failed_state_id.as_deref(),
        Some(ckpt1.node.id.as_str())
    );

    daemon1.stop(Duration::from_secs(10)).await;
    wait_for_pids_reaped(&pids_1).await;

    // --- Daemon #2: Reloads attempts=1; attempt 2 continues to 2; attempt 3 hits Exhausted ---
    let daemon2 = RealDaemonProcess::start(&repo.root).await;

    let loaded_after_restart1: SelfHealResponse = client
        .get(format!("{}{ROUTE_GATE_HEAL}", daemon2.base_url()))
        .bearer_auth(daemon2.token())
        .send()
        .await
        .expect("GET gate/heal after restart 1")
        .json()
        .await
        .expect("parse SelfHealResponse");
    let loaded_b = loaded_after_restart1
        .agents
        .iter()
        .find(|a| a.agent_id == "worker-b")
        .expect("worker-b self-heal state must survive daemon restart");
    assert_eq!(loaded_b.phase, SelfHealPhase::AwaitingFix);
    assert_eq!(loaded_b.attempts, 1);
    assert_eq!(
        loaded_b.last_failed_state_id.as_deref(),
        Some(ckpt1.node.id.as_str())
    );

    // Attempt 2 under Daemon #2 must increment attempts from 1 -> 2 (NOT reset to 1!).
    write_file_utf8(
        &ws_b_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(s: &UserSession, _: u64) -> Result<u64, &'static str> {\n\
             let _ = verify_session(s, 2);\n\
             Ok(0)\n\
         }\n",
    );
    let ckpt2_resp = client
        .post(format!("{}{ROUTE_CHECKPOINTS}", daemon2.base_url()))
        .bearer_auth(daemon2.token())
        .json(&CheckpointApiRequest {
            workspace: ws_b.clone(),
            summary: "broken attempt 2 after restart".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-b".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("checkpoint 2");
    assert_eq!(ckpt2_resp.status(), StatusCode::OK);

    let heal2 = poll_heal_status(
        &client,
        &daemon2.base_url(),
        daemon2.token(),
        "worker-b",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::AwaitingFix && s.attempts == 2,
    )
    .await;
    assert_eq!(heal2.attempts, 2);

    // Attempt 3 exceeds max_self_heal_attempts (2) -> Exhausted.
    write_file_utf8(
        &ws_b_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(s: &UserSession, _: u64) -> Result<u64, &'static str> {\n\
             let _ = verify_session(s, 3);\n\
             Ok(0)\n\
         }\n",
    );
    let ckpt3_resp = client
        .post(format!("{}{ROUTE_CHECKPOINTS}", daemon2.base_url()))
        .bearer_auth(daemon2.token())
        .json(&CheckpointApiRequest {
            workspace: ws_b.clone(),
            summary: "broken attempt 3 exhausts".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-b".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("checkpoint 3");
    assert_eq!(ckpt3_resp.status(), StatusCode::OK);

    let exhausted = poll_heal_status(
        &client,
        &daemon2.base_url(),
        daemon2.token(),
        "worker-b",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::Exhausted,
    )
    .await;
    assert_eq!(exhausted.attempts, 3);

    daemon2.stop(Duration::from_secs(10)).await;

    // --- Daemon #3: Exhausted MUST survive restart and NOT resume prompting ---
    let daemon3 = RealDaemonProcess::start(&repo.root).await;

    let loaded_exhausted: SelfHealResponse = client
        .get(format!("{}{ROUTE_GATE_HEAL}", daemon3.base_url()))
        .bearer_auth(daemon3.token())
        .send()
        .await
        .expect("GET gate/heal after restart 2")
        .json()
        .await
        .expect("parse SelfHealResponse");
    let loaded_b_ex = loaded_exhausted
        .agents
        .iter()
        .find(|a| a.agent_id == "worker-b")
        .expect("Exhausted status must survive restart");
    assert_eq!(loaded_b_ex.phase, SelfHealPhase::Exhausted);
    assert_eq!(loaded_b_ex.attempts, 3);

    // Spawn worker-b live under Daemon #3 and submit a 4th broken checkpoint:
    // Exhausted must stay Exhausted and MUST NOT send any self-heal prompt!
    let worker3_stdin = mock_dir.path().join("worker3_stdin.log");
    let mock_claude_3 = create_mock_cli_with_turn_control(
        mock_dir.path(),
        "r_worker3",
        "claude",
        &mock_dir.path().join("worker3_args.log"),
        &worker3_stdin,
        MockTurnMode::HoldOpen,
    );
    let spawned3: RuntimeAgentInfo = client
        .post(format!("{}/api/v1/agents/spawn", daemon3.base_url()))
        .bearer_auth(daemon3.token())
        .json(&SpawnAgentRequest {
            name: "worker-b".to_string(),
            role: Some(AgentRole::Worker),
            cli: "claude".to_string(),
            model: Some("sonnet".to_string()),
            effort: Some(EffortLevel::Medium),
            mode: AdapterMode::StructuredStream,
            prompt: None,
            workspace_name: Some(ws_b.clone()),
            cli_binary_override: Some(mock_claude_3),
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            dry_run: false,
        })
        .send()
        .await
        .expect("spawn worker-b under daemon3")
        .json()
        .await
        .expect("parse RuntimeAgentInfo");
    let pids_3: Vec<u32> = spawned3.pid.into_iter().collect();

    write_file_utf8(
        &ws_b_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(s: &UserSession, _: u64) -> Result<u64, &'static str> {\n\
             let _ = verify_session(s, 4);\n\
             Ok(0)\n\
         }\n",
    );
    let ckpt4 = client
        .post(format!("{}{ROUTE_CHECKPOINTS}", daemon3.base_url()))
        .bearer_auth(daemon3.token())
        .json(&CheckpointApiRequest {
            workspace: ws_b.clone(),
            summary: "broken attempt 4 while exhausted".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-b".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("checkpoint 4")
        .text()
        .await
        .expect("read ckpt4");
    let ckpt4: CheckpointApiResponse =
        serde_json::from_str(&ckpt4).unwrap_or_else(|e| panic!("parse ckpt4: {e}: {ckpt4}"));

    let still_ex = poll_heal_status(
        &client,
        &daemon3.base_url(),
        daemon3.token(),
        "worker-b",
        Duration::from_secs(15),
        |s| s.last_failed_state_id.as_deref() == Some(ckpt4.node.id.as_str()),
    )
    .await;
    assert_eq!(still_ex.phase, SelfHealPhase::Exhausted);
    assert!(!still_ex.prompt_delivered);

    tokio::time::sleep(Duration::from_millis(250)).await;
    let prompts_while_exhausted = decode_mock_stdin_prompts(&worker3_stdin)
        .into_iter()
        .filter(|p| p.contains(SELF_HEAL_PROMPT_PREFIX))
        .count();
    assert_eq!(
        prompts_while_exhausted, 0,
        "Exhausted agent must NOT be prompted after restart"
    );

    // Fix and heal -> Healed entry cleaned up on next restart (does not revert to Exhausted).
    write_file_utf8(
        &ws_b_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {\n\
             if !verify_session(session) { return Err(\"unauthorized\"); }\n\
             Ok(amount_cents + 1)\n\
         }\n",
    );
    let ckpt5_resp = client
        .post(format!("{}{ROUTE_CHECKPOINTS}", daemon3.base_url()))
        .bearer_auth(daemon3.token())
        .json(&CheckpointApiRequest {
            workspace: ws_b.clone(),
            summary: "valid fix after exhaustion".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-b".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("checkpoint 5");
    assert_eq!(ckpt5_resp.status(), StatusCode::OK);

    let healed = poll_heal_status(
        &client,
        &daemon3.base_url(),
        daemon3.token(),
        "worker-b",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::Healed,
    )
    .await;
    assert_eq!(healed.attempts, 0);

    daemon3.stop(Duration::from_secs(10)).await;
    wait_for_pids_reaped(&pids_3).await;

    // --- Daemon #4: the healed loop is cleaned up, in the store and in memory ---
    let store = SqliteStateStore::open(&relay_db_path(&repo.root)).expect("open relay.db");
    for namespace in [DAEMON_NS_SELF_HEAL, DAEMON_NS_OPEN_PROMPTS] {
        let rows = store
            .list_daemon_state(namespace)
            .expect("list daemon_state");
        assert!(
            rows.iter().all(|(key, _)| key != &ws_b),
            "healed workspace must leave no `{namespace}` row: {rows:?}"
        );
    }
    // Daemon #3 hands worker-b off after its third rejection, and that handoff makes a state of
    // its own at about the moment of checkpoint 4 (seen on Linux). It may not take checkpoint 4
    // out of the history of the workspace (`KNOWN-LIMITS.md` 7.5).
    let head = store.get_workspace(&ws_b).expect("get workspace");
    let mut next = head.expect("the workspace").head_state_id;
    let mut history = Vec::new();
    while let Some(id) = next {
        let node = store.get_state_node(&id).expect("get state");
        next = node.expect("a state").parents.first().cloned();
        history.push(id);
    }
    assert!(
        history.contains(&ckpt4.node.id),
        "checkpoint 4 (`{}`) is not in {history:?}",
        ckpt4.node.id
    );
    drop(store);
    let daemon4 = RealDaemonProcess::start(&repo.root).await;
    let after_heal: SelfHealResponse = client
        .get(format!("{}{ROUTE_GATE_HEAL}", daemon4.base_url()))
        .bearer_auth(daemon4.token())
        .send()
        .await
        .expect("GET gate/heal after heal restart")
        .json()
        .await
        .expect("parse SelfHealResponse");
    assert!(
        after_heal.agents.iter().all(|a| a.agent_id != "worker-b"),
        "healed entry must be gone after restart, got: {:?}",
        after_heal.agents
    );

    daemon4.stop(Duration::from_secs(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_preserves_open_prompt_and_auto_checkpoints_when_turn_finishes() {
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

    let mock_dir = TempDir::new().expect("mock dir");
    let stdin_1 = mock_dir.path().join("open_stdin_1.log");
    let never_release = mock_dir.path().join("never_created.flag");
    let mock_hold = create_mock_cli_with_turn_control(
        mock_dir.path(),
        "open_hold",
        "claude",
        &mock_dir.path().join("open_args_1.log"),
        &stdin_1,
        MockTurnMode::WaitForFile(never_release),
    );

    let client = reqwest::Client::new();

    // --- Daemon #1: broken checkpoint delivers prompt and leaves open_prompt persisted ---
    let daemon1 = RealDaemonProcess::start(&repo.root).await;
    let info1: RuntimeAgentInfo = client
        .post(format!("{}/api/v1/agents/spawn", daemon1.base_url()))
        .bearer_auth(daemon1.token())
        .json(&SpawnAgentRequest {
            name: "worker-open".to_string(),
            role: Some(AgentRole::Worker),
            cli: "claude".to_string(),
            model: Some("sonnet".to_string()),
            effort: Some(EffortLevel::Medium),
            mode: AdapterMode::StructuredStream,
            prompt: None,
            workspace_name: Some("ws-open".to_string()),
            cli_binary_override: Some(mock_hold),
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            dry_run: false,
        })
        .send()
        .await
        .expect("spawn worker-open")
        .json()
        .await
        .expect("parse RuntimeAgentInfo");
    let pids_1: Vec<u32> = info1.pid.into_iter().collect();
    let ws_open = info1.workspace_id.clone();
    let ws_open_path = resolve_workspace_path(&repo.root, &ws_open);

    write_file_utf8(
        &ws_open_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(s: &UserSession, _: u64) -> Result<u64, &'static str> {\n\
             let _ = verify_session(s, \"broken_before_restart\");\n\
             Ok(0)\n\
         }\n",
    );
    let broken_ckpt: CheckpointApiResponse = client
        .post(format!("{}{ROUTE_CHECKPOINTS}", daemon1.base_url()))
        .bearer_auth(daemon1.token())
        .json(&CheckpointApiRequest {
            workspace: ws_open.clone(),
            summary: "broken before restart with open prompt".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-open".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("POST broken checkpoint")
        .json()
        .await
        .expect("parse broken checkpoint");

    let heal1 = poll_heal_status(
        &client,
        &daemon1.base_url(),
        daemon1.token(),
        "worker-open",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::AwaitingFix && s.attempts == 1 && s.prompt_delivered,
    )
    .await;
    assert_eq!(
        heal1.last_failed_state_id.as_deref(),
        Some(broken_ckpt.node.id.as_str())
    );
    wait_for_stdin_prompt(&stdin_1, Duration::from_secs(10), |p| {
        p.contains(SELF_HEAL_PROMPT_PREFIX) && p.contains(&broken_ckpt.node.id)
    });

    // Stop Daemon #1 while the self-heal prompt is still open!
    daemon1.stop(Duration::from_secs(10)).await;
    wait_for_pids_reaped(&pids_1).await;

    // --- Daemon #2: loads persisted open_prompt ---
    // First, worker-open finishes a turn WITHOUT modifying any files: must NOT create a spurious
    // checkpoint and MUST keep the open prompt open.
    let daemon2 = RealDaemonProcess::start(&repo.root).await;
    // Billing totals go on across a restart, so the turns below are counted from here.
    let status_after_restart: DaemonStatusResponse = client
        .get(format!("{}{ROUTE_STATUS}", daemon2.base_url()))
        .bearer_auth(daemon2.token())
        .send()
        .await
        .expect("GET /api/v1/status after restart")
        .json()
        .await
        .expect("parse DaemonStatusResponse");
    let billed_before = status_after_restart
        .telemetry
        .iter()
        .find(|t| t.agent_id == "worker-open")
        .map_or(0, |t| t.usage.billed_tokens());

    let mock_finish = create_stdin_recording_mock_cli(
        mock_dir.path(),
        "open_finish",
        "claude",
        &mock_dir.path().join("open_args_2.log"),
        &mock_dir.path().join("open_stdin_2.log"),
    );
    let info2: RuntimeAgentInfo = client
        .post(format!("{}/api/v1/agents/spawn", daemon2.base_url()))
        .bearer_auth(daemon2.token())
        .json(&SpawnAgentRequest {
            name: "worker-open".to_string(),
            role: Some(AgentRole::Worker),
            cli: "claude".to_string(),
            model: Some("sonnet".to_string()),
            effort: Some(EffortLevel::Medium),
            mode: AdapterMode::StructuredStream,
            prompt: Some("Inspect only, make no file changes".to_string()),
            workspace_name: Some(ws_open.clone()),
            cli_binary_override: Some(mock_finish),
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            dry_run: false,
        })
        .send()
        .await
        .expect("spawn worker-open under daemon2")
        .json()
        .await
        .expect("parse RuntimeAgentInfo");
    let pids_2: Vec<u32> = info2.pid.into_iter().collect();

    // The no-op turn must really have ended before "nothing happened" means anything: the mock
    // bills 190 tokens for its startup turn and 335 for the prompted one.
    wait_for_stdin_prompt(
        &mock_dir.path().join("open_stdin_2.log"),
        Duration::from_secs(15),
        |p| p.contains("Inspect only"),
    );
    wait_for_billed_turns(&client, &daemon2, "worker-open", billed_before + 190 + 335).await;
    // Turn-end handling (auto-checkpoint) runs after the telemetry update.
    tokio::time::sleep(Duration::from_millis(750)).await;
    let store_mid = SqliteStateStore::open(&relay_db_path(&repo.root)).expect("open relay.db");
    let nodes_after_noop = store_mid
        .list_state_nodes(Some(&ws_open))
        .expect("list_state_nodes");
    assert_eq!(
        nodes_after_noop.len(),
        1,
        "a self-heal turn that changes nothing must NOT create a spurious checkpoint: {nodes_after_noop:?}"
    );
    let still_awaiting: SelfHealResponse = client
        .get(format!("{}{ROUTE_GATE_HEAL}", daemon2.base_url()))
        .bearer_auth(daemon2.token())
        .send()
        .await
        .expect("GET gate/heal after noop turn")
        .json()
        .await
        .expect("parse SelfHealResponse");
    let entry_after_noop = still_awaiting
        .agents
        .iter()
        .find(|a| a.agent_id == "worker-open")
        .expect("worker-open still tracked");
    assert_eq!(entry_after_noop.phase, SelfHealPhase::AwaitingFix);
    assert_eq!(entry_after_noop.attempts, 1);

    // Now fix the workspace on disk and send another prompt turn -> Daemon #2 must auto-checkpoint
    // on TurnComplete, run Shadow Gate, and mark worker-open Healed!
    write_file_utf8(
        &ws_open_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {\n\
             if !verify_session(session) { return Err(\"unauthorized\"); }\n\
             Ok(amount_cents + 99)\n\
         }\n",
    );
    let prompt_resp = client
        .post(format!(
            "{}/api/v1/agents/worker-open/prompt",
            daemon2.base_url()
        ))
        .bearer_auth(daemon2.token())
        .json(&rly_core::PromptAgentRequest {
            prompt: "Finish your fix turn".to_string(),
        })
        .send()
        .await
        .expect("POST prompt after fix");
    assert_eq!(prompt_resp.status(), StatusCode::OK);

    // Daemon #2 must auto-checkpoint worker-open on TurnComplete, run Shadow Gate, and mark Healed!
    let healed = poll_heal_status(
        &client,
        &daemon2.base_url(),
        daemon2.token(),
        "worker-open",
        Duration::from_secs(15),
        |s| s.phase == SelfHealPhase::Healed,
    )
    .await;
    let healed_id = healed
        .healed_state_id
        .expect("healed_state_id must point to the post-restart auto-checkpoint");
    assert_ne!(healed_id, broken_ckpt.node.id);

    let gate_status: GateStatus = client
        .get(format!("{}{ROUTE_GATE_STATUS}", daemon2.base_url()))
        .bearer_auth(daemon2.token())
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
        .find(|n| n.id == healed_id)
        .expect("auto-checkpoint node must be integrated");
    assert!(
        integrated.intent.contains("auto-checkpointed"),
        "expected auto-checkpointed intent, got: {}",
        integrated.intent
    );

    let gate_msgs: Vec<AgentMessage> = client
        .get(format!("{}{ROUTE_BUS_MESSAGES}", daemon2.base_url()))
        .bearer_auth(daemon2.token())
        .query(&[("channel", rly_core::CHANNEL_GATE_EVENTS)])
        .send()
        .await
        .expect("GET #gate-events")
        .json()
        .await
        .expect("parse #gate-events");
    assert!(gate_msgs
        .iter()
        .any(|m| m.body.contains("auto-checkpointed") && m.body.contains(&healed_id)));

    daemon2.stop(Duration::from_secs(10)).await;
    wait_for_pids_reaped(&pids_2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_preserves_explicit_lease_release_on_still_modified_file() {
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
    let ws_auth_path = resolve_workspace_path(&repo.root, "ws-auth");
    let client = reqwest::Client::new();

    // --- Daemon #1: acquire lease on UserSession, then explicitly release it while still modified ---
    let daemon1 = RealDaemonProcess::start(&repo.root).await;

    write_file_utf8(
        &ws_auth_path.join("src/auth/session.ts"),
        r#"export interface UserSession {
  userId: string;
  token: string;
  tenantId: string;
}

export function createSession(userId: string, token: string): UserSession {
  return { userId, token, tenantId: "t1" };
}
"#,
    );

    let touch_resp = client
        .post(format!("{}{ROUTE_LEASES_TOUCH}", daemon1.base_url()))
        .bearer_auth(daemon1.token())
        .json(&LeaseTouchRequest {
            workspace: "ws-auth".to_string(),
            file_path: "src/auth/session.ts".to_string(),
        })
        .send()
        .await
        .expect("touch session.ts");
    assert_eq!(touch_resp.status(), StatusCode::OK);

    let rel_resp: LeaseReleaseResponse = client
        .post(format!("{}{ROUTE_LEASES_RELEASE}", daemon1.base_url()))
        .bearer_auth(daemon1.token())
        .json(&LeaseReleaseRequest {
            workspace: "ws-auth".to_string(),
            file_path: Some("src/auth/session.ts".to_string()),
        })
        .send()
        .await
        .expect("release session.ts")
        .json()
        .await
        .expect("parse LeaseReleaseResponse");
    assert!(rel_resp.released >= 1);

    let leases_before_restart: LeasesResponse = client
        .get(format!("{}{ROUTE_LEASES}", daemon1.base_url()))
        .bearer_auth(daemon1.token())
        .query(&[("workspace", "ws-auth")])
        .send()
        .await
        .expect("GET leases before restart")
        .json()
        .await
        .expect("parse leases");
    assert!(leases_before_restart.leases.is_empty());

    daemon1.stop(Duration::from_secs(10)).await;

    // --- Daemon #2: startup watcher scan must NOT re-lease the explicitly released file! ---
    let daemon2 = RealDaemonProcess::start(&repo.root).await;

    // Modify a DIFFERENT file (`src/unrelated.ts`) and wait for the watcher to lease it.
    // Once `APP_VERSION` appears, we know the startup scan + live watcher have both executed.
    write_file_utf8(
        &ws_auth_path.join("src/unrelated.ts"),
        "export const APP_VERSION = \"2.0.0\";\n",
    );
    let watch_deadline = Instant::now() + Duration::from_secs(10);
    let mut unrelated_leased = false;
    while Instant::now() < watch_deadline {
        let resp: LeasesResponse = client
            .get(format!("{}{ROUTE_LEASES}", daemon2.base_url()))
            .bearer_auth(daemon2.token())
            .query(&[("workspace", "ws-auth")])
            .send()
            .await
            .expect("poll leases after restart")
            .json()
            .await
            .expect("parse leases");
        if resp
            .leases
            .iter()
            .any(|l| l.file_path == "src/unrelated.ts" && l.symbol_name == "APP_VERSION")
        {
            unrelated_leased = true;
            assert!(
                !resp
                    .leases
                    .iter()
                    .any(|l| l.file_path == "src/auth/session.ts"),
                "explicitly released file `src/auth/session.ts` must NOT be re-leased after daemon restart: {:?}",
                resp.leases
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        unrelated_leased,
        "watcher must still lease newly modified `src/unrelated.ts` after restart"
    );

    // Wait briefly to ensure no delayed scan re-leases session.ts, then edit session.ts AGAIN
    // (new mtime/content) and verify a fresh edit DOES re-acquire the lease.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let check_still_released: LeasesResponse = client
        .get(format!("{}{ROUTE_LEASES}", daemon2.base_url()))
        .bearer_auth(daemon2.token())
        .query(&[
            ("workspace", "ws-auth"),
            ("file_path", "src/auth/session.ts"),
        ])
        .send()
        .await
        .expect("check session.ts still released")
        .json()
        .await
        .expect("parse leases");
    assert!(
        check_still_released.leases.is_empty(),
        "session.ts must stay released until modified again: {:?}",
        check_still_released.leases
    );

    // Wait >= 50ms so coarse NTFS mtime definitely advances on the new write.
    tokio::time::sleep(Duration::from_millis(80)).await;
    write_file_utf8(
        &ws_auth_path.join("src/auth/session.ts"),
        r#"export interface UserSession {
  userId: string;
  token: string;
  tenantId: string;
  role: string;
}

export function createSession(userId: string, token: string): UserSession {
  return { userId, token, tenantId: "t1", role: "member" };
}
"#,
    );

    let reacquire_deadline = Instant::now() + Duration::from_secs(10);
    let mut reacquired = false;
    while Instant::now() < reacquire_deadline {
        let resp: LeasesResponse = client
            .get(format!("{}{ROUTE_LEASES}", daemon2.base_url()))
            .bearer_auth(daemon2.token())
            .query(&[
                ("workspace", "ws-auth"),
                ("file_path", "src/auth/session.ts"),
            ])
            .send()
            .await
            .expect("poll reacquired lease")
            .json()
            .await
            .expect("parse leases");
        if resp.leases.iter().any(|l| l.symbol_name == "UserSession") {
            reacquired = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        reacquired,
        "a subsequent edit to `src/auth/session.ts` after restart must re-acquire UserSession lease"
    );

    daemon2.stop(Duration::from_secs(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_runs_leftover_ready_queue_once_when_auto_run_enabled() {
    let config = RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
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
            "ws-leftover",
            "--agent",
            "worker-leftover",
            "--cli",
            "claude",
        ],
    );
    let ws_path = resolve_workspace_path(&repo.root, "ws-leftover");

    // Edit & create a ready checkpoint while NO daemon is running.
    write_file_utf8(
        &ws_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {\n\
             if !verify_session(session) { return Err(\"unauthorized\"); }\n\
             Ok(amount_cents.saturating_add(7))\n\
         }\n",
    );
    let ckpt_val = run_rly_json(
        &repo.root,
        &[
            "checkpoint",
            "ws-leftover",
            "-m",
            "leftover ready checkpoint before rlyd start",
            "--ready",
            "--agent",
            "worker-leftover",
            "--json",
        ],
    );
    let leftover_id = ckpt_val["id"]
        .as_str()
        .expect("checkpoint JSON id")
        .to_string();

    // Confirm offline gate status shows it queued and not yet integrated.
    let offline_status: GateStatus =
        serde_json::from_value(run_rly_json(&repo.root, &["gate", "status", "--json"]))
            .expect("parse offline GateStatus");
    assert_eq!(offline_status.queued_nodes.len(), 1);
    assert_eq!(offline_status.queued_nodes[0].id, leftover_id);
    assert!(offline_status.integrated_nodes.is_empty());

    // Start real daemon with auto_run=true — without calling gate/run, it must drain the queue once!
    let daemon = RealDaemonProcess::start(&repo.root).await;
    let client = reqwest::Client::new();

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let st: GateStatus = client
            .get(format!("{}{ROUTE_GATE_STATUS}", daemon.base_url()))
            .bearer_auth(daemon.token())
            .send()
            .await
            .expect("GET gate/status")
            .json()
            .await
            .expect("parse GateStatus");
        if st.queued_nodes.is_empty()
            && st
                .integrated_nodes
                .iter()
                .any(|n| n.id == leftover_id && n.verification.is_integrated())
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "leftover ready checkpoint `{leftover_id}` was not auto-run at daemon startup; status={st:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Confirm the candidate was verified exactly once (no duplicate startup runs).
    let store = SqliteStateStore::open(&relay_db_path(&repo.root)).expect("open relay.db");
    let runs = store
        .list_verification_runs(Some(&leftover_id))
        .expect("list verification runs");
    assert_eq!(
        runs.len(),
        1,
        "leftover queued checkpoint should run once at startup, got {} runs",
        runs.len()
    );

    daemon.stop(Duration::from_secs(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_stop_during_slow_verification_returns_promptly_reaps_tree_and_leaves_candidate_queued(
) {
    let marker_dir = TempDir::new().expect("marker dir");
    common::open_to_the_gate(marker_dir.path());
    let pid_file = marker_dir.path().join("verifier_pids.txt");

    #[cfg(windows)]
    let slow_cmd = {
        let pid_escaped = pid_file.to_string_lossy().replace('\'', "''");
        format!(
            "powershell.exe -NoProfile -NonInteractive -Command \"$gc = Start-Process powershell.exe -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 60' -WindowStyle Hidden -PassThru; [System.IO.File]::WriteAllText('{pid_escaped}', \\\"$PID,$($gc.Id)\\\"); Start-Sleep -Seconds 60\""
        )
    };
    #[cfg(not(windows))]
    let slow_cmd = {
        let pid_str = pid_file.to_string_lossy();
        format!("sleep 60 & echo \"$$,$!\" > \"{pid_str}\"; sleep 60")
    };

    let config = RelayConfig {
        verification: VerificationConfig {
            command: slow_cmd,
            timeout_secs: 120,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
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
            "ws-slow",
            "--agent",
            "worker-slow",
            "--cli",
            "claude",
        ],
    );
    let ws_slow_path = resolve_workspace_path(&repo.root, "ws-slow");

    let daemon1 = RealDaemonProcess::start(&repo.root).await;
    let client = reqwest::Client::new();

    // Edit & submit ready checkpoint -> triggers slow verification in flight.
    write_file_utf8(
        &ws_slow_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {\n\
             if !verify_session(session) { return Err(\"unauthorized\"); }\n\
             Ok(amount_cents + 123)\n\
         }\n",
    );
    let ckpt: CheckpointApiResponse = client
        .post(format!("{}{ROUTE_CHECKPOINTS}", daemon1.base_url()))
        .bearer_auth(daemon1.token())
        .json(&CheckpointApiRequest {
            workspace: "ws-slow".to_string(),
            summary: "checkpoint interrupted during slow verification".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-slow".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("POST slow checkpoint")
        .json()
        .await
        .expect("parse slow checkpoint");
    let slow_id = ckpt.node.id.clone();

    // Wait until the slow verifier AND its grandchild are actively running.
    let pid_deadline = Instant::now() + Duration::from_secs(15);
    let (verifier_pid, grandchild_pid): (u32, u32) = loop {
        if let Ok(raw) = fs::read_to_string(&pid_file) {
            let parts: Vec<&str> = raw.trim().split(',').collect();
            if parts.len() == 2 {
                if let (Ok(p1), Ok(p2)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
                    break (p1, p2);
                }
            }
        }
        assert!(
            Instant::now() < pid_deadline,
            "timed out waiting for slow verifier to write PIDs to {}",
            pid_file.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(
        is_pid_alive(verifier_pid) && is_pid_alive(grandchild_pid),
        "expected both verifier ({verifier_pid}) and grandchild ({grandchild_pid}) to be running before stop"
    );

    // Stop daemon while verification is mid-flight: must return promptly (< 8s, far below 60s sleep!).
    let stop_elapsed = daemon1.stop(Duration::from_secs(8)).await;
    assert!(
        stop_elapsed < Duration::from_secs(8),
        "`rly daemon stop` during slow verification took too long: {stop_elapsed:?}"
    );

    // Whole verifier process tree (parent + detached grandchild) MUST be reaped!
    wait_for_pids_reaped(&[verifier_pid, grandchild_pid]).await;

    // Unfinished candidate MUST remain Queued (not Failed, not Integrated) for the next start!
    let offline_status: GateStatus =
        serde_json::from_value(run_rly_json(&repo.root, &["gate", "status", "--json"]))
            .expect("parse offline GateStatus after cancelled verification");
    assert!(
        offline_status
            .queued_nodes
            .iter()
            .any(|n| n.id == slow_id),
        "interrupted candidate `{slow_id}` must stay Queued for the next start; status={offline_status:?}"
    );
    assert!(
        offline_status.failed_nodes.is_empty(),
        "interrupted candidate must NOT be marked Failed: {:?}",
        offline_status.failed_nodes
    );

    // Swap verification command to fast rustc and restart daemon -> leftover queued candidate integrates!
    let fast_cfg = RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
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
    write_file_utf8(
        &repo.root.join("relay.toml"),
        &toml::to_string_pretty(&fast_cfg).expect("serialize fast cfg"),
    );

    let daemon2 = RealDaemonProcess::start(&repo.root).await;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let st: GateStatus = client
            .get(format!("{}{ROUTE_GATE_STATUS}", daemon2.base_url()))
            .bearer_auth(daemon2.token())
            .send()
            .await
            .expect("GET gate/status on daemon2")
            .json()
            .await
            .expect("parse GateStatus");
        if st.queued_nodes.is_empty()
            && st
                .integrated_nodes
                .iter()
                .any(|n| n.id == slow_id && n.verification.is_integrated())
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "previously interrupted candidate `{slow_id}` was not integrated on restart; status={st:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    daemon2.stop(Duration::from_secs(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_persists_self_heal_independently_for_one_agent_with_two_failing_workspaces() {
    let config = RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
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
            "ws-multi-1",
            "--agent",
            "worker-multi",
            "--cli",
            "claude",
        ],
    );
    run_rly_ok(
        &repo.root,
        &[
            "ws",
            "create",
            "ws-multi-2",
            "--agent",
            "worker-multi",
            "--cli",
            "claude",
        ],
    );
    let ws1_rec = common::resolve_workspace_record(&repo.root, "ws-multi-1").expect("ws-multi-1");
    let ws2_rec = common::resolve_workspace_record(&repo.root, "ws-multi-2").expect("ws-multi-2");
    let ws1_path = resolve_workspace_path(&repo.root, "ws-multi-1");
    let ws2_path = resolve_workspace_path(&repo.root, "ws-multi-2");

    let client = reqwest::Client::new();

    // --- Daemon #1: fail ws-multi-1 once (attempts=1) and ws-multi-2 twice (attempts=2) ---
    let daemon1 = RealDaemonProcess::start(&repo.root).await;

    write_file_utf8(
        &ws1_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(s: &UserSession, _: u64) -> Result<u64, &'static str> {\n\
             let _ = verify_session(s, \"ws1_err_1\");\n\
             Ok(0)\n\
         }\n",
    );
    let resp = client
        .post(format!("{}{ROUTE_CHECKPOINTS}", daemon1.base_url()))
        .bearer_auth(daemon1.token())
        .json(&CheckpointApiRequest {
            workspace: ws1_rec.id.clone(),
            summary: "ws1 broken 1".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-multi".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("ckpt ws1 #1");
    assert_eq!(resp.status(), StatusCode::OK);

    // Wait for ws-multi-1 attempts=1
    let poll_ws = |base: String,
                   token: String,
                   ws_id: String,
                   expected_attempts: u32,
                   expected_phase: SelfHealPhase| {
        let client = client.clone();
        async move {
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut last = None;
            while Instant::now() < deadline {
                let body: SelfHealResponse = client
                    .get(format!("{base}{ROUTE_GATE_HEAL}"))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .expect("GET gate/heal")
                    .json()
                    .await
                    .expect("parse SelfHealResponse");
                if let Some(found) = body.agents.iter().find(|a| a.workspace_id == ws_id) {
                    if found.phase == expected_phase && found.attempts == expected_attempts {
                        return found.clone();
                    }
                }
                last = Some(body);
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            panic!(
                "timed out waiting for workspace `{ws_id}` phase={expected_phase:?} attempts={expected_attempts}; last={last:?}"
            );
        }
    };

    poll_ws(
        daemon1.base_url(),
        daemon1.token().to_string(),
        ws1_rec.id.clone(),
        1,
        SelfHealPhase::AwaitingFix,
    )
    .await;

    for attempt in 1..=2u32 {
        write_file_utf8(
            &ws2_path.join("src/checkout.rs"),
            &format!(
                "use crate::auth::session::{{verify_session, UserSession}};\n\
                 pub fn process_checkout(s: &UserSession, _: u64) -> Result<u64, &'static str> {{\n\
                     let _ = verify_session(s, \"ws2_err_{attempt}\");\n\
                     Ok(0)\n\
                 }}\n"
            ),
        );
        let r = client
            .post(format!("{}{ROUTE_CHECKPOINTS}", daemon1.base_url()))
            .bearer_auth(daemon1.token())
            .json(&CheckpointApiRequest {
                workspace: ws2_rec.id.clone(),
                summary: format!("ws2 broken {attempt}"),
                ready_for_gate: true,
                agent_id: Some("worker-multi".to_string()),
                compute: None,
            })
            .send()
            .await
            .expect("ckpt ws2");
        assert_eq!(r.status(), StatusCode::OK);

        poll_ws(
            daemon1.base_url(),
            daemon1.token().to_string(),
            ws2_rec.id.clone(),
            attempt,
            SelfHealPhase::AwaitingFix,
        )
        .await;
    }

    daemon1.stop(Duration::from_secs(10)).await;

    // --- Daemon #2: BOTH failing workspaces of `worker-multi` must survive independently ---
    let daemon2 = RealDaemonProcess::start(&repo.root).await;

    let restored: SelfHealResponse = client
        .get(format!("{}{ROUTE_GATE_HEAL}", daemon2.base_url()))
        .bearer_auth(daemon2.token())
        .send()
        .await
        .expect("GET gate/heal after restart")
        .json()
        .await
        .expect("parse SelfHealResponse");

    let s1 = restored
        .agents
        .iter()
        .find(|a| a.workspace_id == ws1_rec.id)
        .unwrap_or_else(|| {
            panic!(
                "ws-multi-1 ({}) must survive restart alongside ws-multi-2; got {:?}",
                ws1_rec.id, restored.agents
            )
        });
    let s2 = restored
        .agents
        .iter()
        .find(|a| a.workspace_id == ws2_rec.id)
        .unwrap_or_else(|| {
            panic!(
                "ws-multi-2 ({}) must survive restart alongside ws-multi-1; got {:?}",
                ws2_rec.id, restored.agents
            )
        });
    assert_eq!(s1.agent_id, "worker-multi");
    assert_eq!(s1.phase, SelfHealPhase::AwaitingFix);
    assert_eq!(s1.attempts, 1);
    assert_eq!(s2.agent_id, "worker-multi");
    assert_eq!(s2.phase, SelfHealPhase::AwaitingFix);
    assert_eq!(s2.attempts, 2);

    // Fix ws-multi-2 -> ws-multi-2 heals while ws-multi-1 remains AwaitingFix (attempts=1).
    write_file_utf8(
        &ws2_path.join("src/checkout.rs"),
        "use crate::auth::session::{verify_session, UserSession};\n\
         pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {\n\
             if !verify_session(session) { return Err(\"unauthorized\"); }\n\
             Ok(amount_cents + 2)\n\
         }\n",
    );
    let r = client
        .post(format!("{}{ROUTE_CHECKPOINTS}", daemon2.base_url()))
        .bearer_auth(daemon2.token())
        .json(&CheckpointApiRequest {
            workspace: ws2_rec.id.clone(),
            summary: "ws2 fixed".to_string(),
            ready_for_gate: true,
            agent_id: Some("worker-multi".to_string()),
            compute: None,
        })
        .send()
        .await
        .expect("ckpt ws2 fix");
    assert_eq!(r.status(), StatusCode::OK);

    poll_ws(
        daemon2.base_url(),
        daemon2.token().to_string(),
        ws2_rec.id.clone(),
        0,
        SelfHealPhase::Healed,
    )
    .await;

    let after_ws2_heal: SelfHealResponse = client
        .get(format!("{}{ROUTE_GATE_HEAL}", daemon2.base_url()))
        .bearer_auth(daemon2.token())
        .send()
        .await
        .expect("GET gate/heal")
        .json()
        .await
        .expect("parse SelfHealResponse");
    let s1_still = after_ws2_heal
        .agents
        .iter()
        .find(|a| a.workspace_id == ws1_rec.id)
        .expect("ws-multi-1 still present");
    assert_eq!(s1_still.phase, SelfHealPhase::AwaitingFix);
    assert_eq!(s1_still.attempts, 1);

    daemon2.stop(Duration::from_secs(10)).await;
}
