//! Wave 5 durability and configuration through a real `rlyd` process: telemetry across a restart,
//! `permission_mode` in team blueprints, and the Git version check. Mock CLIs only.

mod common;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::daemon::Daemon;
use common::exe::{build_exe, take_any_argument};
use common::{
    create_scripted_usage_mock_cli, create_stdin_recording_mock_cli, decode_mock_stdin_prompts,
    default_rust_fixture_config, fast_rust_verify_cmd, resolve_workspace_path, rly_bin, run_rly_ok,
    write_file_utf8, FixtureOptions, MockModelCall, MockUsageTurn, TestRepo,
};
use rly_core::{
    daemon_lock_path, save_team_blueprint, AdapterMode, AgentRole, AgentStatus, AgentTelemetry,
    ApiHandoffRequest, CheckpointApiRequest, CheckpointApiResponse, ContextPolicy,
    DaemonStatusResponse, EffortLevel, GateAutomationConfig, GovernanceMode, RelayConfig,
    RuntimeAgentInfo, SelfHealPhase, SelfHealResponse, SelfHealStatus, SpawnAgentRequest,
    TeamAgentSpec, TeamBlueprint, TeamMeta, TeamUpRequest, TeamUpResponse, VerificationConfig,
    ROUTE_AGENTS, ROUTE_AGENTS_SPAWN, ROUTE_CHECKPOINTS, ROUTE_GATE_HEAL, ROUTE_STATUS,
    ROUTE_TEAMS_UP, SELF_HEAL_PROMPT_PREFIX,
};
use tempfile::TempDir;

const TEAM: &str = "w5-team";

fn agent(name: &str, cli: &str, permission_mode: Option<&str>) -> TeamAgentSpec {
    TeamAgentSpec {
        name: name.to_string(),
        role: AgentRole::Worker,
        cli: cli.to_string(),
        default_model: if cli == "agy" {
            "gemini-4-neon-low".to_string()
        } else {
            "sonnet".to_string()
        },
        default_effort: EffortLevel::Low,
        can_spawn: false,
        can_adjust_compute: false,
        persistent: false,
        // No automatic handoffs: the tests ask for them.
        context_policy: Some(ContextPolicy {
            warn_at: 0.90,
            compact_at: 0.95,
            strategy: "manual".to_string(),
        }),
        permission_mode: permission_mode.map(str::to_string),
    }
}

fn team_repo(agents: Vec<TeamAgentSpec>) -> TestRepo {
    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(default_rust_fixture_config("rustc --version")),
        include_wave1_team: false,
        ..Default::default()
    });
    run_rly_ok(&repo.root, &["init"]);
    save_team(&repo, agents);
    repo
}

fn save_team(repo: &TestRepo, agents: Vec<TeamAgentSpec>) {
    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: TEAM.to_string(),
            description: "Wave 5 QA".to_string(),
            mode: GovernanceMode::Autonomous,
        },
        agents,
    };
    save_team_blueprint(&repo.root, TEAM, &blueprint).expect("save blueprint");
}

fn team_up_request(overrides: BTreeMap<String, PathBuf>) -> TeamUpRequest {
    // Every CLI of every blueprint here is overridden, so a real one is never started.
    assert!(
        overrides.contains_key("claude") && overrides.contains_key("agy"),
        "override both CLIs"
    );
    TeamUpRequest {
        team_name: TEAM.to_string(),
        initial_objective: Some("Say ready".to_string()),
        cli_binary_overrides: overrides,
        dry_run: false,
    }
}

struct Mocks {
    dir: TempDir,
    overrides: BTreeMap<String, PathBuf>,
}

impl Mocks {
    fn recording() -> Self {
        let dir = tempfile::tempdir().expect("mock dir");
        let overrides = ["claude", "agy"]
            .into_iter()
            .map(|cli| {
                let args_log = dir.path().join(format!("{cli}_args.log"));
                let mock = create_stdin_recording_mock_cli(
                    dir.path(),
                    cli,
                    cli,
                    &args_log,
                    &dir.path().join(format!("{cli}_stdin.log")),
                );
                (cli.to_string(), take_any_argument(mock, &args_log))
            })
            .collect();
        Self { dir, overrides }
    }

    /// The command line of every start of `cli`, one argument per entry.
    fn args(&self, cli: &str) -> Vec<String> {
        fs::read_to_string(self.dir.path().join(format!("{cli}_args.log")))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Block until `cli` has read `count` prompts: by then its arguments are all logged.
    async fn wait_for_prompts(&self, cli: &str, count: usize, daemon: &Daemon) {
        let log = self.dir.path().join(format!("{cli}_stdin.log"));
        let deadline = Instant::now() + Duration::from_secs(30);
        while decode_mock_stdin_prompts(&log).len() < count {
            assert!(
                Instant::now() < deadline,
                "mock {cli} did not get {count} prompt(s)\n{}",
                daemon.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// How often `flag` is followed by `value`.
fn count_flag(args: &[String], flag: &str, value: &str) -> usize {
    args.windows(2)
        .filter(|w| w[0] == flag && w[1] == value)
        .count()
}

async fn telemetry(daemon: &Daemon, agent_id: &str) -> Option<AgentTelemetry> {
    let status: DaemonStatusResponse = daemon.get_json(ROUTE_STATUS).await;
    status
        .telemetry
        .into_iter()
        .find(|t| t.agent_id == agent_id)
}

async fn wait_for_telemetry(
    daemon: &Daemon,
    agent_id: &str,
    what: &str,
    ready: impl Fn(&AgentTelemetry) -> bool,
) -> AgentTelemetry {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let last = telemetry(daemon, agent_id).await;
        if let Some(found) = last.as_ref().filter(|t| ready(t)) {
            return found.clone();
        }
        assert!(
            Instant::now() < deadline,
            "{what} not reached for {agent_id}: {last:#?}\n{}",
            daemon.log()
        );
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
}

async fn handoff(daemon: &Daemon, agent_id: &str) {
    let resp = daemon
        .post(
            &format!("{ROUTE_AGENTS}/{agent_id}/handoff"),
            &ApiHandoffRequest {
                pinned_objective: Some("continue".to_string()),
                summary: None,
                ruled_out_paths: Vec::new(),
                next_actions: Vec::new(),
                trigger: None,
                force: true,
            },
        )
        .await;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    assert!(status.is_success(), "handoff: {status} {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn billing_totals_cost_and_handoffs_survive_a_restart() {
    let repo = team_repo(vec![agent("worker-t", "claude", None)]);
    let mut mocks = Mocks::recording();
    let call = |input, output, cost| MockModelCall {
        input_tokens: input,
        cache_read_tokens: 700,
        cache_write_tokens: 40,
        output_tokens: output,
        cost_usd: cost,
        tool_name: None,
    };
    let scripted = create_scripted_usage_mock_cli(
        mocks.dir.path(),
        "tel",
        "claude",
        "sonnet",
        &mocks.dir.path().join("claude_args.log"),
        &mocks.dir.path().join("claude_stdin.log"),
        &[MockUsageTurn {
            calls: vec![call(1_000, 200, 0.25), call(2_000, 300, 0.5)],
            context_window: Some(200_000),
            hold_before_result_file: None,
            hold_after_first_call_file: None,
        }],
    );
    let scripted = take_any_argument(scripted, &mocks.dir.path().join("claude_args.log"));
    mocks.overrides.insert("claude".to_string(), scripted);
    // 1_940 for the first call and 3_040 for the second.
    let first_turn = 4_980;

    let daemon = Daemon::start(&repo.root).await;
    let _: TeamUpResponse = daemon
        .post_json(ROUTE_TEAMS_UP, &team_up_request(mocks.overrides.clone()))
        .await;
    wait_for_telemetry(&daemon, "worker-t", "first turn", |t| {
        t.status == AgentStatus::Idle && t.usage.billed_tokens() == first_turn
    })
    .await;
    handoff(&daemon, "worker-t").await;
    wait_for_telemetry(&daemon, "worker-t", "handoff and its turn", |t| {
        t.handoff_count == 1
            && t.status == AgentStatus::Idle
            && t.usage.billed_tokens() > first_turn
    })
    .await;
    let before = telemetry(&daemon, "worker-t").await.expect("telemetry");
    assert!(before.usage.cost_usd > 0.75, "{before:#?}");

    // Stopped at once: a delayed write must not be lost by a clean shutdown.
    daemon.stop();
    let daemon = Daemon::start(&repo.root).await;

    let after = telemetry(&daemon, "worker-t")
        .await
        .expect("telemetry of worker-t after the restart");
    let billing = |t: &AgentTelemetry| {
        (
            t.usage.input_tokens,
            t.usage.output_tokens,
            t.usage.cache_read_tokens,
            t.usage.cache_write_tokens,
        )
    };
    assert_eq!(billing(&after), billing(&before), "{after:#?}");
    assert!(
        (after.usage.cost_usd - before.usage.cost_usd).abs() < 1e-9,
        "cost {} became {}",
        before.usage.cost_usd,
        after.usage.cost_usd
    );
    assert_eq!(after.handoff_count, before.handoff_count);
    // The old process is gone, so its context gauge says nothing any more.
    assert_eq!(after.usage.context_used, 0, "{after:#?}");
    assert_eq!(after.utilization, 0.0, "{after:#?}");

    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blueprint_permission_mode_reaches_both_clis_and_survives_a_handoff() {
    let repo = team_repo(vec![
        agent("worker-c", "claude", Some("accept-edits")),
        agent("worker-a", "agy", Some("accept-edits")),
    ]);
    let mocks = Mocks::recording();
    let daemon = Daemon::start(&repo.root).await;
    let _: TeamUpResponse = daemon
        .post_json(ROUTE_TEAMS_UP, &team_up_request(mocks.overrides.clone()))
        .await;
    mocks.wait_for_prompts("claude", 1, &daemon).await;
    mocks.wait_for_prompts("agy", 1, &daemon).await;

    let claude = mocks.args("claude");
    assert_eq!(
        count_flag(&claude, "--permission-mode", "acceptEdits"),
        1,
        "{claude:?}"
    );
    let agy = mocks.args("agy");
    assert_eq!(count_flag(&agy, "--mode", "accept-edits"), 1, "{agy:?}");

    handoff(&daemon, "worker-c").await;
    mocks.wait_for_prompts("claude", 2, &daemon).await;
    let claude = mocks.args("claude");
    assert_eq!(
        count_flag(&claude, "--permission-mode", "acceptEdits"),
        2,
        "the new process after a handoff must keep the mode: {claude:?}"
    );

    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blueprint_without_permission_mode_sets_none() {
    let repo = team_repo(vec![
        agent("worker-c", "claude", None),
        agent("worker-a", "agy", None),
    ]);
    let mocks = Mocks::recording();
    let daemon = Daemon::start(&repo.root).await;
    let _: TeamUpResponse = daemon
        .post_json(ROUTE_TEAMS_UP, &team_up_request(mocks.overrides.clone()))
        .await;
    mocks.wait_for_prompts("claude", 1, &daemon).await;
    mocks.wait_for_prompts("agy", 1, &daemon).await;

    let claude = mocks.args("claude");
    assert!(
        !claude.iter().any(|a| a.starts_with("--permission-mode")),
        "{claude:?}"
    );
    let agy = mocks.args("agy");
    for mode in ["accept-edits", "auto", "plan"] {
        assert_eq!(count_flag(&agy, "--mode", mode), 0, "{agy:?}");
    }

    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_permission_mode_fails_team_up_before_any_agent_starts() {
    // The valid agent comes first, so starting agents one by one would start it.
    let repo = team_repo(vec![
        agent("worker-ok", "claude", Some("plan")),
        agent("worker-bad", "agy", Some("yolo")),
    ]);
    let mocks = Mocks::recording();
    let daemon = Daemon::start(&repo.root).await;

    let resp = daemon
        .post(ROUTE_TEAMS_UP, &team_up_request(mocks.overrides.clone()))
        .await;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    assert!(status.is_client_error(), "{status} {body}");
    assert!(body.contains("worker-bad"), "name the agent: {body}");
    assert!(body.contains("yolo"), "name the mode: {body}");

    let after: DaemonStatusResponse = daemon.get_json(ROUTE_STATUS).await;
    assert!(after.agents.is_empty(), "{:?}", after.agents);
    // A mock logs its arguments as soon as it starts.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(mocks.args("claude"), Vec::<String>::new());
    assert_eq!(mocks.args("agy"), Vec::<String>::new());

    daemon.stop();
}

/// Self-heal attempts and diagnostics of `worker-h`, as the daemon reports them.
async fn heal_status(daemon: &Daemon) -> Option<SelfHealStatus> {
    let heal: SelfHealResponse = daemon.get_json(ROUTE_GATE_HEAL).await;
    heal.agents.into_iter().find(|a| a.agent_id == "worker-h")
}

fn self_heal_prompts(mocks: &Mocks) -> Vec<String> {
    decode_mock_stdin_prompts(&mocks.dir.path().join("claude_stdin.log"))
        .into_iter()
        .filter(|p| p.contains(SELF_HEAL_PROMPT_PREFIX))
        .collect()
}

/// KNOWN-LIMITS 4.1: the daemon dies after the rejection is stored and before anything about it
/// was sent or saved for the worker.
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs a debug build: the hook that stops rlyd at the kill point is compiled only \
              with debug assertions"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_killed_after_a_rejection_still_tells_the_worker_exactly_once() {
    let repo = TestRepo::new_rust_session_fixture(RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
        },
        gate: GateAutomationConfig {
            auto_run: true,
            self_heal: true,
            max_self_heal_attempts: 3,
        },
        ..Default::default()
    });
    run_rly_ok(&repo.root, &["init"]);
    save_team(&repo, vec![agent("worker-h", "claude", None)]);

    let marker_dir = tempfile::tempdir().expect("marker dir");
    let marker = marker_dir.path().join("paused");
    let first = Mocks::recording();
    let daemon = Daemon::start_with_env(
        &repo.root,
        &[("RELAY_TEST_PAUSE_BEFORE_SELF_HEAL", marker.as_os_str())],
    )
    .await;
    let team: TeamUpResponse = daemon
        .post_json(ROUTE_TEAMS_UP, &team_up_request(first.overrides.clone()))
        .await;
    first.wait_for_prompts("claude", 1, &daemon).await;
    let workspace = team.agents[0].workspace_id.clone();
    write_file_utf8(
        &resolve_workspace_path(&repo.root, &workspace).join("src/checkout.rs"),
        "pub const BROKEN = ;\n",
    );
    let rejected: CheckpointApiResponse = daemon
        .post_json(
            ROUTE_CHECKPOINTS,
            &CheckpointApiRequest {
                workspace: workspace.clone(),
                summary: "does not compile".to_string(),
                ready_for_gate: true,
                agent_id: Some("worker-h".to_string()),
                compute: None,
            },
        )
        .await;

    let deadline = Instant::now() + Duration::from_secs(30);
    while !marker.exists() {
        assert!(
            Instant::now() < deadline,
            "the daemon never reached the kill point\n{}",
            daemon.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    daemon.kill();
    assert_eq!(
        self_heal_prompts(&first),
        Vec::<String>::new(),
        "the kill point must come before the worker is told"
    );

    // Without the variable, or it would pause again.
    let daemon = Daemon::start(&repo.root).await;
    let restored = heal_status(&daemon)
        .await
        .unwrap_or_else(|| panic!("the loop of worker-h is lost\n{}", daemon.log()));
    assert_eq!(restored.phase, SelfHealPhase::AwaitingFix, "{restored:?}");
    assert_eq!(restored.attempts, 1, "{restored:?}");
    assert_eq!(
        restored.last_failed_state_id.as_deref(),
        Some(rejected.node.id.as_str())
    );

    let second = Mocks::recording();
    let spawn = |mocks: &Mocks| SpawnAgentRequest {
        name: "worker-h".to_string(),
        role: Some(AgentRole::Worker),
        cli: "claude".to_string(),
        model: Some("sonnet".to_string()),
        effort: Some(EffortLevel::Low),
        mode: AdapterMode::StructuredStream,
        prompt: None,
        workspace_name: Some(workspace.clone()),
        cli_binary_override: Some(mocks.overrides["claude"].clone()),
        extra_args: Vec::new(),
        env: BTreeMap::new(),
        dry_run: false,
    };
    let _: RuntimeAgentInfo = daemon.post_json(ROUTE_AGENTS_SPAWN, &spawn(&second)).await;
    second.wait_for_prompts("claude", 1, &daemon).await;
    // Room for a second delivery to show up.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let prompts = self_heal_prompts(&second);
    assert_eq!(prompts.len(), 1, "exactly one delivery: {prompts:#?}");
    assert!(prompts[0].contains(&rejected.node.id), "{}", prompts[0]);
    let delivered = heal_status(&daemon).await.expect("loop of worker-h");
    assert_eq!(delivered.attempts, 1, "{delivered:?}");
    assert!(delivered.prompt_delivered, "{delivered:?}");

    daemon.stop();
}

/// A `git` that says it is 2.25.1 and otherwise is the real one, with the `PATH` that finds it.
fn old_git_path(dir: &Path) -> (OsString, PathBuf) {
    let exe = format!("git{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").expect("PATH");
    let real = std::env::split_paths(&path)
        .map(|p| p.join(&exe))
        .find(|p| p.is_file())
        .expect("git on PATH");
    let source = dir.join("stub.rs");
    fs::write(
        &source,
        r#"fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "version") {
        println!("git version 2.25.1");
        return;
    }
    let real = std::env::var_os("QA_REAL_GIT").expect("QA_REAL_GIT");
    let status = std::process::Command::new(real).args(&args).status().expect("git");
    std::process::exit(status.code().unwrap_or(1));
}
"#,
    )
    .expect("write stub source");
    build_exe(&source, &dir.join(&exe));
    let stubbed = std::env::join_paths(
        std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&path)),
    )
    .expect("join PATH");
    (stubbed, real)
}

/// Run `rly <args>` against the old Git and return its exit success and combined output. A command
/// that is still running after 20 seconds (a daemon that came up) is killed and reported as such.
fn run_with_old_git(root: &Path, args: &[&str], path: &OsString, real: &Path) -> (bool, String) {
    let output = tempfile::NamedTempFile::new().expect("output file");
    let mut child = Command::new(rly_bin())
        .args(args)
        .current_dir(root)
        .env("PATH", path)
        .env("QA_REAL_GIT", real)
        .stdin(Stdio::null())
        .stdout(Stdio::from(output.reopen().expect("stdout")))
        .stderr(Stdio::from(output.reopen().expect("stderr")))
        .spawn()
        .expect("spawn rly");
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut text = fs::read_to_string(output.path()).unwrap_or_default();
    if status.is_none() {
        text.push_str("\n[still running after 20 s]");
    }
    (status.is_some_and(|s| s.success()), text)
}

#[test]
fn init_and_daemon_refuse_a_git_that_is_too_old() {
    let stub = tempfile::tempdir().expect("stub dir");
    let (path, real) = old_git_path(stub.path());
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());

    let assert_refused = |args: &[&str]| {
        let (success, text) = run_with_old_git(&repo.root, args, &path, &real);
        assert!(!success, "rly {args:?} must fail on Git 2.25.1:\n{text}");
        assert!(
            text.contains("2.38") && text.contains("2.25.1"),
            "rly {args:?} must name both versions:\n{text}"
        );
        assert!(!text.contains("still running"), "rly {args:?}:\n{text}");
    };

    assert_refused(&["init"]);
    // Initialised with the real Git, so that only the version is wrong for the daemon.
    run_rly_ok(&repo.root, &["init"]);
    assert_refused(&["daemon", "serve", "--port", "0"]);
    assert!(
        !daemon_lock_path(&repo.root).exists(),
        "a daemon that refuses to start must leave no daemon.json"
    );
}
