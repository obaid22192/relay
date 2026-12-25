//! Wave 6: what an agent has is `.relay/daemon.json` and, since Wave 7, its own token in
//! `RLY_AGENT_TOKEN`. Its hooks and MCP tools work with those alone; `rly promote` and `rly run`
//! do not, and do not fall back to working on the store.
//! Owner of the code under test: `cli-tui` (`rly-cli`, `rly-mcp`).

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use common::agent::running_agent;
use common::daemon::Daemon;
use common::promote::{files_of, rev, verified_repo};
use common::{
    fast_rust_verify_cmd, git_status_porcelain, resolve_workspace_path, rly_bin, run_rly,
    run_rly_ok, run_rly_with_stdin_and_env, write_file_utf8, CmdOutput, TestRepo,
};
use reqwest::StatusCode;
use rly_core::{
    daemon_lock_path, AgentRole, AgentStatus, DaemonStatusResponse, GateAutomationConfig,
    HookPreEditResponse, LeasesResponse, RelayConfig, RuntimeAgentInfo, SemanticConfig,
    VerificationConfig, CHANNEL_TEAM_DECISIONS, ENV_AGENT_TOKEN, ROUTE_AGENTS, ROUTE_AGENTS_SPAWN,
    ROUTE_BUS_SEND, ROUTE_LEASES, ROUTE_STATUS,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

/// The two ways the operator's credential is out of an agent's reach.
#[derive(Debug, Clone, Copy)]
enum Without {
    /// The lock the agent reads does not name the operator file.
    Pointer,
    /// The named file cannot be read.
    File,
}

/// Takes the operator credential away from `rly` until dropped. The test itself keeps its copy.
struct Hidden {
    restore: Box<dyn FnMut()>,
}

impl Hidden {
    fn new(root: &Path, daemon: &Daemon, how: Without) -> Self {
        match how {
            Without::Pointer => {
                let path = daemon_lock_path(root);
                let original = fs::read(&path).expect("read daemon.json");
                let mut lock = daemon.agent.clone();
                lock.operator_lock = None;
                fs::write(&path, serde_json::to_vec(&lock).expect("lock")).expect("daemon.json");
                Self {
                    restore: Box::new(move || {
                        let _ = fs::write(&path, &original);
                    }),
                }
            }
            Without::File => {
                let path = daemon.agent.operator_lock.clone().expect("operator file");
                let aside = path.with_extension("aside");
                fs::rename(&path, &aside).expect("move the operator file aside");
                // A folder in its place cannot be read as a file, on any system.
                fs::create_dir(&path).expect("block the operator file");
                Self {
                    restore: Box::new(move || {
                        let _ = fs::remove_dir(&path);
                        let _ = fs::rename(&aside, &path);
                    }),
                }
            }
        }
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        (self.restore)();
    }
}

/// GET with the agent token.
async fn as_agent<T: DeserializeOwned>(daemon: &Daemon, path: &str) -> T {
    let response = daemon
        .http
        .get(daemon.url(path))
        .bearer_auth(&daemon.agent.token)
        .send()
        .await
        .expect("GET");
    assert_eq!(response.status(), StatusCode::OK, "GET {path}");
    response.json().await.expect("body")
}

async fn spawn_dry_run(daemon: &Daemon, name: &str) {
    let _: RuntimeAgentInfo = daemon
        .post_json(
            ROUTE_AGENTS_SPAWN,
            &json!({ "name": name, "cli": "claude", "dry_run": true }),
        )
        .await;
}

/// `rly mcp serve`, as an agent CLI runs it.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl Mcp {
    fn start(root: &Path, agent: &str, role: &str, token: &str) -> Self {
        let mut child = Command::new(rly_bin())
            .args([
                "mcp",
                "serve",
                "--agent",
                agent,
                "--workspace",
                agent,
                "--role",
                role,
            ])
            .current_dir(root)
            .env(ENV_AGENT_TOKEN, token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn `rly mcp serve`");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 0,
        }
    }

    /// Call a tool that must work, and return the text of its result.
    fn call(&mut self, tool: &str, arguments: Value) -> String {
        self.next_id += 1;
        let request = json!({ "jsonrpc": "2.0", "id": self.next_id, "method": "tools/call",
                              "params": { "name": tool, "arguments": arguments } });
        let stdin = self.stdin.as_mut().expect("mcp stdin");
        writeln!(stdin, "{request}").expect("write to mcp");
        stdin.flush().expect("flush mcp");
        loop {
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line).expect("read from mcp");
            assert!(n > 0, "`rly mcp serve` closed its output");
            let Ok(response) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if response["id"] == self.next_id {
                assert_eq!(response["result"]["isError"], false, "{tool}: {response}");
                return response["result"]["content"][0]["text"]
                    .as_str()
                    .expect("text")
                    .to_string();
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

/// No automatic gate, and a watcher so slow that only an explicit touch can make a lease.
fn agent_repo() -> TestRepo {
    let repo = TestRepo::new_rust_session_fixture(RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
        },
        semantic: SemanticConfig {
            enabled: true,
            watch_debounce_ms: 600_000,
            block_on_collision: false,
        },
        gate: GateAutomationConfig {
            auto_run: false,
            self_heal: false,
            max_self_heal_attempts: 1,
        },
        ..Default::default()
    });
    run_rly_ok(&repo.root, &["init"]);
    repo
}

async fn hooks_and_mcp_tools_work(how: Without) {
    const DECISION: &str = "DECISION-W6: tokens never go into the repository";

    let repo = agent_repo();
    let root = &repo.root;
    let daemon = Daemon::start(root).await;
    spawn_dry_run(&daemon, "victim").await;
    let mocks = tempfile::tempdir().expect("mock dir");
    let operator = &daemon.operator;
    let own = running_agent(operator, mocks.path(), "worker-1", AgentRole::Worker, None).await;
    let leads = running_agent(operator, mocks.path(), "lead", AgentRole::Lead, None).await;
    let decision = json!({ "channel": CHANNEL_TEAM_DECISIONS, "body": DECISION, "pinned": true });
    let posted = daemon.post(ROUTE_BUS_SEND, &decision).await;
    assert_eq!(posted.status(), StatusCode::OK);
    let _hidden = Hidden::new(root, &daemon, how);

    // The pre-edit hook fails open, so only what the daemon alone knows shows that it was asked.
    let out = run_rly_ok(
        root,
        &[
            "hook",
            "pre-edit",
            "--agent",
            "worker-1",
            "--file",
            "src/lib.rs",
            "--format",
            "json",
        ],
    );
    let hook: HookPreEditResponse = serde_json::from_str(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}\n{}", out.stdout, out.stderr));
    assert!(
        hook.team_decisions.iter().any(|m| m.body == DECISION),
        "the pre-edit hook did not reach rlyd: {hook:?}"
    );

    let edited = resolve_workspace_path(root, "worker-1").join("src/auth/session.rs");
    let source = fs::read_to_string(&edited).expect("session.rs");
    let changed = source.replace(
        "pub fn verify_session(session: &UserSession) -> bool {",
        "pub fn verify_session(session: &UserSession, _audience: &str) -> bool {",
    );
    assert_ne!(source, changed);
    write_file_utf8(&edited, &changed);
    let post = run_rly_with_stdin_and_env(
        root,
        &[
            "hook",
            "post-edit",
            "--agent",
            "worker-1",
            "--workspace",
            "worker-1",
            "--file",
            edited.to_str().expect("utf-8 path"),
        ],
        "",
        &[(ENV_AGENT_TOKEN, own.as_str())],
    );
    assert!(post.status.success(), "{}", post.stderr);
    let leases: LeasesResponse = as_agent(&daemon, ROUTE_LEASES).await;
    assert!(
        leases.leases.iter().any(|l| l.agent_id == "worker-1"),
        "the post-edit hook did not reach rlyd: {leases:?}"
    );

    let mut worker = Mcp::start(root, "worker-1", "worker", &own);
    let checkpoint = worker.call("rly_checkpoint", json!({ "summary": "as an agent" }));
    let checkpoint: Value = serde_json::from_str(&checkpoint).expect("checkpoint result");
    let state_id = checkpoint["node"]["id"].as_str().expect("node id");
    worker.call("rly_rewind", json!({ "state_id": state_id }));
    worker.call("rly_fork", json!({ "name": "worker-1-try" }));
    worker.call(
        "rly_bus_post",
        json!({ "target": "#qa", "message": "posted with its own token" }),
    );
    let read = worker.call("rly_bus_read", json!({ "channel": "#qa" }));
    assert!(read.contains("posted with its own token"), "{read}");
    worker.call("rly_handoff", json!({ "summary": "context is full" }));
    let status: DaemonStatusResponse = as_agent(&daemon, ROUTE_STATUS).await;
    let handed_off = status
        .telemetry
        .iter()
        .find(|t| t.agent_id == "worker-1")
        .expect("telemetry");
    assert_eq!(handed_off.handoff_count, 1, "{handed_off:?}");

    let mut lead = Mcp::start(root, "lead", "lead", &leads);
    lead.call(
        "rly_team_control",
        json!({ "action": "pause", "target_agent_id": "victim" }),
    );
    let victim: RuntimeAgentInfo = as_agent(&daemon, &format!("{ROUTE_AGENTS}/victim")).await;
    assert_eq!(victim.status, AgentStatus::Stopped, "{victim:?}");

    drop(_hidden);
    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooks_and_mcp_tools_work_when_the_lock_names_no_operator_file() {
    hooks_and_mcp_tools_work(Without::Pointer).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooks_and_mcp_tools_work_when_the_operator_file_is_unreadable() {
    hooks_and_mcp_tools_work(Without::File).await;
}

fn assert_refused_for_the_operator(what: &str, out: &CmdOutput) {
    assert!(
        !out.status.success(),
        "{what} succeeded\n{}{}",
        out.stdout,
        out.stderr
    );
    let said = format!("{}{}", out.stdout, out.stderr).to_lowercase();
    assert!(
        said.contains("operator"),
        "{what} does not say that the operator token is missing:\n{said}"
    );
}

async fn promote_and_run_need_the_operator(how: Without) {
    const RUN: [&str; 7] = [
        "run",
        "--cli",
        "claude",
        "--name",
        "intruder",
        "--dry-run",
        "hello",
    ];

    // Verified work is waiting, so that a promote that goes ahead would move `main`.
    let repo = verified_repo();
    let root = &repo.root;
    let daemon = Daemon::start(root).await;
    let head = rev(root, "HEAD");
    let tree = git_status_porcelain(root);
    let workspace: PathBuf = root.join(".relay/workspaces/intruder");

    let hidden = Hidden::new(root, &daemon, how);
    assert_refused_for_the_operator("rly promote", &run_rly(root, &["promote"]));
    assert_eq!(rev(root, "HEAD"), head);
    assert_eq!(rev(root, "refs/heads/main"), head);
    assert_eq!(git_status_porcelain(root), tree);

    assert_refused_for_the_operator("rly run", &run_rly(root, &RUN));
    let agents: Vec<RuntimeAgentInfo> = as_agent(&daemon, ROUTE_AGENTS).await;
    assert!(
        agents.iter().all(|a| a.agent_id != "intruder"),
        "{agents:?}"
    );
    assert!(!workspace.exists(), "a workspace was created");

    // The same two commands work once the credential is back.
    drop(hidden);
    run_rly_ok(root, &["promote"]);
    assert_ne!(rev(root, "HEAD"), head);
    assert!(files_of(root, "HEAD").contains(&"FEATURE.md".to_string()));
    run_rly_ok(root, &RUN);
    let agents: Vec<RuntimeAgentInfo> = as_agent(&daemon, ROUTE_AGENTS).await;
    assert!(
        agents.iter().any(|a| a.agent_id == "intruder"),
        "{agents:?}"
    );
    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promote_and_run_are_refused_when_the_lock_names_no_operator_file() {
    promote_and_run_need_the_operator(Without::Pointer).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promote_and_run_are_refused_when_the_operator_file_is_unreadable() {
    promote_and_run_need_the_operator(Without::File).await;
}
