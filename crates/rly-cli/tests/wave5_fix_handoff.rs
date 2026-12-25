//! A handoff is finished even when whoever asked for it goes away (review S1). An agent that hands
//! itself off always does: stopping it kills the process that holds the request open.
//! Owner of the code under test: `gate-semantic` (`rly-daemon`).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::agent::token_of;
use common::daemon::{Daemon, Events};
use common::exe::{build_exe, take_any_argument};
use common::{
    create_stdin_recording_mock_cli, decode_mock_stdin_prompts, default_rust_fixture_config,
    rly_bin, run_rly_ok, FixtureOptions, TestRepo,
};
use rly_core::{
    AdapterMode, AgentRole, AgentStatus, AgentTelemetry, ApiHandoffRequest, DaemonEvent,
    DaemonStatusResponse, HandoffTrigger, RuntimeAgentInfo, SpawnAgentRequest, ROUTE_AGENTS,
    ROUTE_AGENTS_SPAWN, ROUTE_STATUS,
};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const AGENT: &str = "worker-1";

async fn telemetry(daemon: &Daemon) -> AgentTelemetry {
    let status: DaemonStatusResponse = daemon.get_json(ROUTE_STATUS).await;
    status
        .telemetry
        .into_iter()
        .find(|t| t.agent_id == AGENT)
        .expect("telemetry of the agent")
}

/// Working, or done with its turn and waiting for the next one.
fn alive(status: AgentStatus) -> bool {
    matches!(status, AgentStatus::Running | AgentStatus::Idle)
}

async fn agent(daemon: &Daemon) -> RuntimeAgentInfo {
    let agents: Vec<RuntimeAgentInfo> = daemon.get_json(ROUTE_AGENTS).await;
    agents
        .into_iter()
        .find(|a| a.agent_id == AGENT)
        .expect("the agent")
}

/// Send a handoff request, wait until the daemon is working on it, then drop the connection
/// without reading a response.
async fn post_and_hang_up(daemon: &Daemon, token: &str, path: &str, body: &str) {
    let address = (daemon.agent.host.as_str(), daemon.agent.port);
    let mut stream = TcpStream::connect(address).await.expect("connect");
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {}:{}\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        daemon.agent.host,
        daemon.agent.port,
        token,
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("send the request");

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let now = telemetry(daemon).await;
        if now.status == AgentStatus::HandingOff || now.handoff_count > 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the handoff never started\n{}",
            daemon.log()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(stream);
}

fn repo() -> TestRepo {
    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(default_rust_fixture_config("rustc --version")),
        include_wave1_team: false,
        ..Default::default()
    });
    run_rly_ok(&repo.root, &["init"]);
    repo
}

fn spawn_request(binary: PathBuf) -> SpawnAgentRequest {
    SpawnAgentRequest {
        name: AGENT.to_string(),
        role: Some(AgentRole::Worker),
        cli: "claude".to_string(),
        model: Some("sonnet".to_string()),
        effort: None,
        mode: AdapterMode::StructuredStream,
        prompt: Some("Say ready".to_string()),
        workspace_name: None,
        cli_binary_override: Some(binary),
        extra_args: Vec::new(),
        env: Default::default(),
        dry_run: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handoff_is_finished_after_its_client_hangs_up() {
    let repo = repo();
    let mocks = tempfile::tempdir().expect("mock dir");
    let args_log = mocks.path().join("claude_args.log");
    let stdin_log = mocks.path().join("claude_stdin.log");
    let mock = take_any_argument(
        create_stdin_recording_mock_cli(mocks.path(), AGENT, "claude", &args_log, &stdin_log),
        &args_log,
    );

    let daemon = Daemon::start(&repo.root).await;
    let spawned: RuntimeAgentInfo = daemon
        .post_json(ROUTE_AGENTS_SPAWN, &spawn_request(mock))
        .await;
    wait_for_prompts(&stdin_log, 1, &daemon).await;
    let mut events = Events::connect(&daemon).await;

    let body = serde_json::to_string(&ApiHandoffRequest {
        pinned_objective: None,
        summary: Some("hand over".to_string()),
        ruled_out_paths: Vec::new(),
        next_actions: Vec::new(),
        trigger: Some(HandoffTrigger::AgentRequested),
        force: false,
    })
    .expect("body");
    // The agent asks for itself, with its own token.
    let own = token_of(&stdin_log).await;
    let path = format!("{ROUTE_AGENTS}/{AGENT}/handoff");
    post_and_hang_up(&daemon, &own, &path, &body).await;

    events
        .until("HandoffCompleted", |event| {
            matches!(event, DaemonEvent::HandoffCompleted { .. })
        })
        .await;
    wait_for_prompts(&stdin_log, 2, &daemon).await;
    let after = telemetry(&daemon).await;
    assert!(alive(after.status), "{after:?}");
    assert_eq!(after.handoff_count, 1, "{after:?}");
    let running = agent(&daemon).await;
    assert!(alive(running.status), "{running:?}");
    assert!(running.pid.is_some(), "{running:?}");
    assert_ne!(running.pid, spawned.pid, "{running:?}");
    daemon.stop();
}

async fn wait_for_prompts(stdin_log: &Path, count: usize, daemon: &Daemon) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while decode_mock_stdin_prompts(stdin_log).len() < count {
        assert!(
            Instant::now() < deadline,
            "the mock did not get {count} prompt(s)\n{}",
            daemon.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// An agent CLI that hands itself off the way a real one does: it runs `rly mcp serve` and calls
/// `rly_handoff` through it, so the handoff kills the process that is waiting for its answer. Its
/// successor only writes down what it is told.
fn self_handing_off_cli(dir: &Path, repo: &Path) -> (PathBuf, PathBuf) {
    let prompts = dir.join("successor_stdin.log");
    let born = dir.join("first_life");
    let rly = rly_bin();
    let source = dir.join("self_handoff.rs");
    let exe = dir.join(if cfg!(windows) {
        "self_handoff.exe"
    } else {
        "self_handoff"
    });
    let code = format!(
        r##"use std::io::{{BufRead, Write}};
use std::process::{{Command, Stdio}};

fn main() {{
    let successor = std::path::Path::new({born:?}).exists();
    let mut lines = std::io::stdin().lock().lines();
    if successor {{
        let mut log = std::fs::File::create({prompts:?}).expect("log");
        for line in lines {{
            writeln!(log, "{{}}", line.expect("stdin")).expect("log");
        }}
        return;
    }}
    std::fs::write({born:?}, "").expect("marker");
    lines.next();
    let mut bridge = Command::new({rly:?})
        .arg("--repo")
        .arg({repo:?})
        .args(["mcp", "serve", "--agent", "{AGENT}", "--workspace", "{AGENT}", "--role", "worker"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the bridge");
    let mut to_bridge = bridge.stdin.take().expect("bridge stdin");
    for request in [
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05","capabilities":{{}},"clientInfo":{{"name":"qa","version":"1"}}}}}}"#,
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"rly_handoff","arguments":{{"summary":"my context is full","next_actions":["carry on"]}}}}}}"#,
    ] {{
        writeln!(to_bridge, "{{request}}").expect("write to the bridge");
    }}
    std::thread::sleep(std::time::Duration::from_secs(120));
}}
"##
    );
    fs::write(&source, code).expect("write mock source");
    build_exe(&source, &exe);
    (exe, prompts)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_hands_itself_off_through_the_mcp_bridge_comes_back() {
    let repo = repo();
    let mocks = tempfile::tempdir().expect("mock dir");
    let (cli, successor_stdin) = self_handing_off_cli(mocks.path(), &repo.root);
    let daemon = Daemon::start(&repo.root).await;
    let mut events = Events::connect(&daemon).await;
    let first: RuntimeAgentInfo = daemon
        .post_json(ROUTE_AGENTS_SPAWN, &spawn_request(cli))
        .await;

    events
        .until("HandoffCompleted", |event| {
            matches!(event, DaemonEvent::HandoffCompleted { .. })
        })
        .await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fs::read_to_string(&successor_stdin)
        .unwrap_or_default()
        .contains("Resume work from handoff")
    {
        assert!(
            Instant::now() < deadline,
            "the successor was never told to resume\n{}",
            daemon.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let after = telemetry(&daemon).await;
    assert!(alive(after.status), "{after:?}");
    assert_eq!(after.handoff_count, 1, "{after:?}");
    let running = agent(&daemon).await;
    assert!(alive(running.status), "{running:?}");
    assert_ne!(running.pid, first.pid, "{running:?}");
    daemon.stop();
}
