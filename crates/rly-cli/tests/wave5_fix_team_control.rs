//! A Lead agent can start and switch agents, but only agent CLIs (review B1). Anything else runs
//! as a program outside every restriction Relay puts on an agent.
//! Owners of the code under test: `cli-tui` (the MCP tool, `rly-mcp`) and `gate-semantic` (the
//! daemon, `rly-daemon`).
//!
//! Where a refusal could be missing, the request carries a marker program as its binary, so that
//! the worst a failing test starts is that.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use common::daemon::Daemon;
use common::exe::marker_exe;
use common::{
    create_stdin_recording_mock_cli, default_rust_fixture_config, rly_bin, run_rly_ok,
    FixtureOptions, TestRepo,
};
use reqwest::StatusCode;
use rly_core::{
    save_team_blueprint, AdapterMode, AgentRole, ApiComputeRequest, ApiErrorBody, ContextPolicy,
    EffortLevel, GovernanceMode, PendingApproval, RuntimeAgentInfo, SpawnAgentRequest,
    TeamAgentSpec, TeamBlueprint, TeamControlRequest, TeamControlResponse, TeamMeta, TeamUpRequest,
    TeamUpResponse, ROUTE_AGENTS, ROUTE_AGENTS_SPAWN, ROUTE_APPROVALS, ROUTE_TEAMS_UP,
    ROUTE_TEAM_CONTROL,
};
use serde_json::{json, Value};

/// What `cli` may not be: a shell, the raw terminal adapter, and a path to a CLI that would start
/// without Relay's settings.
const REFUSED: [&str; 3] = ["powershell", "pty", "agy.exe"];
const ALLOWED: [&str; 4] = ["claude", "claude-code", "agy", "antigravity"];

fn repo() -> TestRepo {
    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(default_rust_fixture_config("rustc --version")),
        include_wave1_team: false,
        ..Default::default()
    });
    run_rly_ok(&repo.root, &["init"]);
    repo
}

fn spawn_request(name: &str, cli: &str, binary: Option<PathBuf>) -> SpawnAgentRequest {
    let dry_run = binary.is_none();
    SpawnAgentRequest {
        name: name.to_string(),
        role: Some(AgentRole::Worker),
        cli: cli.to_string(),
        model: Some("sonnet".to_string()),
        effort: Some(EffortLevel::Low),
        mode: AdapterMode::StructuredStream,
        prompt: Some("Say ready".to_string()),
        workspace_name: None,
        cli_binary_override: binary,
        extra_args: Vec::new(),
        env: BTreeMap::new(),
        dry_run,
    }
}

fn spawn_by_lead(request: SpawnAgentRequest, reason: &str) -> TeamControlRequest {
    TeamControlRequest {
        caller_agent_id: "lead".to_string(),
        caller_role: AgentRole::Lead,
        action: "spawn".to_string(),
        target_agent_id: None,
        spawn: Some(request),
        compute: None,
        reason: Some(reason.to_string()),
    }
}

fn escalate_by_lead(target: &str, cli: &str, binary: PathBuf) -> TeamControlRequest {
    TeamControlRequest {
        caller_agent_id: "lead".to_string(),
        caller_role: AgentRole::Lead,
        action: "escalate".to_string(),
        target_agent_id: Some(target.to_string()),
        spawn: None,
        compute: Some(ApiComputeRequest {
            cli: cli.to_string(),
            model: "anything".to_string(),
            effort: None,
            summary: None,
            ruled_out_paths: Vec::new(),
            next_actions: Vec::new(),
            cli_binary_override: Some(binary),
            force: false,
            permission_mode: None,
        }),
        reason: Some("need more".to_string()),
    }
}

/// `None` when the daemon refused with `invalid_argument`, else what it did instead.
async fn not_refused(daemon: &Daemon, request: &TeamControlRequest) -> Option<String> {
    let resp = daemon.post(ROUTE_TEAM_CONTROL, request).await;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let code = serde_json::from_str::<ApiErrorBody>(&body)
        .ok()
        .and_then(|e| e.code);
    if status == StatusCode::BAD_REQUEST && code.as_deref() == Some("invalid_argument") {
        return None;
    }
    let cli = match (&request.spawn, &request.compute) {
        (Some(spawn), _) => spawn.cli.as_str(),
        (None, Some(compute)) => compute.cli.as_str(),
        (None, None) => "?",
    };
    let body: String = body.chars().take(200).collect();
    Some(format!("{} `{cli}`: {status} {body}", request.action))
}

async fn agents(daemon: &Daemon) -> Vec<RuntimeAgentInfo> {
    daemon.get_json(ROUTE_AGENTS).await
}

async fn approvals(daemon: &Daemon) -> Vec<PendingApproval> {
    daemon.get_json(ROUTE_APPROVALS).await
}

/// Give a program that was wrongly started the time to leave its marker.
async fn assert_not_started(marker: &Path) {
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!marker.exists(), "the refused program was started");
}

/// The worker that escalations aim at: a real process, on a mock CLI.
async fn spawn_worker(daemon: &Daemon, mocks: &Path) -> RuntimeAgentInfo {
    let mock = create_stdin_recording_mock_cli(
        mocks,
        "worker-1",
        "claude",
        &mocks.join("args.log"),
        &mocks.join("stdin.log"),
    );
    daemon
        .post_json(
            ROUTE_AGENTS_SPAWN,
            &spawn_request("worker-1", "claude", Some(mock)),
        )
        .await
}

async fn supervise(daemon: &Daemon, root: &Path) {
    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: "watched".to_string(),
            description: "Wave 5 QA".to_string(),
            mode: GovernanceMode::Supervised,
        },
        agents: vec![TeamAgentSpec {
            name: "lead".to_string(),
            role: AgentRole::Lead,
            cli: "claude".to_string(),
            default_model: "opus".to_string(),
            default_effort: EffortLevel::High,
            can_spawn: true,
            can_adjust_compute: true,
            persistent: false,
            context_policy: Some(ContextPolicy {
                warn_at: 0.90,
                compact_at: 0.95,
                strategy: "manual".to_string(),
            }),
            permission_mode: None,
        }],
    };
    save_team_blueprint(root, "watched", &blueprint).expect("save blueprint");
    let _: TeamUpResponse = daemon
        .post_json(
            ROUTE_TEAMS_UP,
            &TeamUpRequest {
                team_name: "watched".to_string(),
                initial_objective: None,
                cli_binary_overrides: BTreeMap::new(),
                // Nothing is started.
                dry_run: true,
            },
        )
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_refuses_a_lead_that_asks_for_another_program() {
    let repo = repo();
    let dir = tempfile::tempdir().expect("marker dir");
    let (program, marker) = marker_exe(dir.path());
    let daemon = Daemon::start(&repo.root).await;
    let worker = spawn_worker(&daemon, dir.path()).await;

    let mut wrong = Vec::new();
    for (i, cli) in REFUSED.into_iter().enumerate() {
        let request = spawn_request(&format!("extra-{i}"), cli, Some(program.clone()));
        wrong.extend(not_refused(&daemon, &spawn_by_lead(request, "help")).await);
        let request = escalate_by_lead("worker-1", cli, program.clone());
        wrong.extend(not_refused(&daemon, &request).await);
    }
    assert!(wrong.is_empty(), "not refused:\n{}", wrong.join("\n"));

    assert_not_started(&marker).await;
    let now = agents(&daemon).await;
    assert_eq!(now.len(), 1, "{now:?}");
    assert_eq!(now[0].compute, worker.compute);
    assert_eq!(now[0].handoff_count, 0);
    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_supervised_daemon_refuses_instead_of_asking_the_operator() {
    let repo = repo();
    let dir = tempfile::tempdir().expect("marker dir");
    let (program, marker) = marker_exe(dir.path());
    let daemon = Daemon::start(&repo.root).await;
    supervise(&daemon, &repo.root).await;
    let before = approvals(&daemon).await;

    let mut wrong = Vec::new();
    for (i, cli) in REFUSED.into_iter().enumerate() {
        let request = spawn_request(&format!("extra-{i}"), cli, Some(program.clone()));
        wrong.extend(not_refused(&daemon, &spawn_by_lead(request, "help")).await);
        let request = escalate_by_lead("lead", cli, program.clone());
        wrong.extend(not_refused(&daemon, &request).await);
    }
    assert!(wrong.is_empty(), "not refused:\n{}", wrong.join("\n"));
    assert_eq!(approvals(&daemon).await, before);
    assert_not_started(&marker).await;
    daemon.stop();
}

/// The check must not cost anyone what they could do before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lead_still_starts_agent_clis_and_the_operator_still_starts_anything() {
    let repo = repo();
    let dir = tempfile::tempdir().expect("marker dir");
    let (program, marker) = marker_exe(dir.path());
    let daemon = Daemon::start(&repo.root).await;

    for (i, cli) in ALLOWED.into_iter().enumerate() {
        let request = spawn_request(&format!("ok-{i}"), cli, None);
        let done: TeamControlResponse = daemon
            .post_json(ROUTE_TEAM_CONTROL, &spawn_by_lead(request, "help"))
            .await;
        assert_eq!(done.status, "spawned", "{cli}: {done:?}");
    }

    // `rly run --cli <other>`.
    let request = spawn_request("own-tool", "my-tool", Some(program));
    let resp = daemon.post(ROUTE_AGENTS_SPAWN, &request).await;
    assert_eq!(resp.status(), StatusCode::OK);
    for _ in 0..200 {
        if marker.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(marker.exists(), "the operator's program did not run");
    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_for_a_spawn_shows_what_would_be_started() {
    let repo = repo();
    let daemon = Daemon::start(&repo.root).await;
    supervise(&daemon, &repo.root).await;

    let mut request = spawn_request("helper", "claude", None);
    request.model = Some("claude-fable-5-2".to_string());
    request.effort = Some(EffortLevel::High);
    request.prompt = Some(format!(
        "PROMPT-START rewrite the billing module {}PROMPT-TAIL",
        "and more ".repeat(3_000)
    ));
    request.extra_args = vec!["--permission-mode".to_string(), "plan".to_string()];
    let asked: TeamControlResponse = daemon
        .post_json(
            ROUTE_TEAM_CONTROL,
            &spawn_by_lead(request, "AGENT-REASON the queue is long"),
        )
        .await;
    assert_eq!(asked.status, "approval_required", "{asked:?}");

    let pending = approvals(&daemon).await;
    assert_eq!(pending.len(), 1, "{pending:?}");
    let reason = &pending[0].reason;
    for shown in [
        "AGENT-REASON",
        "claude",
        "claude-fable-5-2",
        "plan",
        "PROMPT-START",
    ] {
        assert!(
            reason.contains(shown),
            "`{shown}` is missing from:\n{reason}"
        );
    }
    assert!(
        !reason.contains("PROMPT-TAIL"),
        "the whole prompt is in the approval ({} characters)",
        reason.len()
    );
    let compute = pending[0]
        .requested_compute
        .as_ref()
        .expect("requested_compute of a spawn");
    assert_eq!(compute.cli, "claude");
    assert_eq!(compute.model, "claude-fable-5-2");
    assert_eq!(compute.effort, EffortLevel::High);
    daemon.stop();
}

/// `rly mcp serve` for a Lead agent, with no daemon behind it: whatever it refuses, it refuses
/// itself.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl Mcp {
    fn start(root: &Path) -> Self {
        let mut child = Command::new(rly_bin())
            .args([
                "mcp",
                "serve",
                "--agent",
                "lead",
                "--workspace",
                "ws-lead",
                "--role",
                "lead",
            ])
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn `rly mcp serve`");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));
        let mut mcp = Self {
            child,
            stdin,
            stdout,
            next_id: 0,
        };
        mcp.call(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "relay-qa", "version": "0.1.0" }
            }),
        );
        mcp
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let request =
            json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params });
        let stdin = self.stdin.as_mut().expect("mcp stdin");
        writeln!(stdin, "{request}").expect("write to mcp");
        stdin.flush().expect("flush mcp");
        loop {
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line).expect("read from mcp");
            assert!(n > 0, "`rly mcp serve` closed its output");
            if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
                if value["id"] == self.next_id {
                    return value;
                }
            }
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_mcp_tool_offers_only_agent_clis() {
    let repo = repo();
    let mut mcp = Mcp::start(&repo.root);
    let listed = mcp.call("tools/list", json!({}));
    let tool = listed["result"]["tools"]
        .as_array()
        .and_then(|tools| tools.iter().find(|t| t["name"] == "rly_team_control"))
        .unwrap_or_else(|| panic!("no rly_team_control in {listed}"));
    let cli = &tool["inputSchema"]["properties"]["cli"];
    let offered: BTreeSet<&str> = cli["enum"]
        .as_array()
        .unwrap_or_else(|| panic!("`cli` has no enum: {cli}"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(offered, BTreeSet::from(ALLOWED));
}

#[test]
fn the_mcp_tool_refuses_another_program_before_sending_anything() {
    let repo = repo();
    let mut mcp = Mcp::start(&repo.root);
    let mut wrong = Vec::new();
    for cli in REFUSED {
        for (action, arguments) in [
            (
                "spawn",
                json!({ "action": "spawn", "name": "extra", "cli": cli, "prompt": "hi" }),
            ),
            (
                "escalate",
                json!({ "action": "escalate", "target_agent_id": "extra", "cli": cli,
                        "model": "anything" }),
            ),
        ] {
            let resp = mcp.call(
                "tools/call",
                json!({ "name": "rly_team_control", "arguments": arguments }),
            );
            let text = resp.to_string();
            let failed = resp.get("error").is_some() || resp["result"]["isError"] == true;
            // Without a daemon every call fails; only a refusal of the CLI says which are allowed.
            if !(failed && text.contains("claude")) {
                wrong.push(format!("{action} `{cli}`: {text}"));
            }
        }
    }
    assert!(wrong.is_empty(), "not refused:\n{}", wrong.join("\n"));
}
