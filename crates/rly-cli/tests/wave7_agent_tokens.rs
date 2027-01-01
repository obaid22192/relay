//! Wave 7, `KNOWN-LIMITS.md` 6.15 and 6.20: one daemon token per agent and what it opens, the
//! approval for a worker that would be less confined than the agent that asks, the permission mode
//! of a compute switch, and the runaway context handoff against real processes.
//! Owner of the code under test: `gate-semantic` (`rly-daemon`), `vcs-core` (`rly-runtime`),
//! `cli-tui` (`rly compute`).
//!
//! A real `rlyd` whose `PATH` holds stubs for `claude` and `agy` and no folder with a real one, so
//! that what an agent asks the daemon to start is a stub too. A stub records every start: the
//! CLI, the folder, `RLY_AGENT_TOKEN` and the arguments. That is where the tests get the agents'
//! own tokens from, as an agent's tools do.

mod common;

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::daemon::Daemon;
use common::promote::workspace_repo;
use common::{
    list_state_nodes, render_mock_turn_ndjson, resolve_workspace_path, run_rly_ok, write_file_utf8,
    MockModelCall, MockSessionTotals, MockUsageTurn, TestRepo,
};
use reqwest::{Method, StatusCode};
use rly_core::{
    needs_own_token, rpc_needs_own_token, save_team_blueprint, AgentMessage, AgentRole,
    ApiErrorBody, DaemonStatusResponse, EffortLevel, GovernanceMode, JsonRpcResponse,
    LeasesResponse, PendingApproval, RuntimeAgentInfo, TeamAgentSpec, TeamBlueprint,
    TeamControlResponse, TeamMeta, TeamUpResponse, AGENT_ROUTES, AGENT_RPC_METHODS,
    API_CODE_AGENT_TOKEN_REQUIRED, API_CODE_OTHER_AGENT, API_CODE_UNAUTHORIZED, CHANNEL_HANDOFFS,
    ROUTE_AGENTS, ROUTE_AGENTS_SPAWN, ROUTE_ALERTS, ROUTE_APPROVALS, ROUTE_BUS_MESSAGES,
    ROUTE_BUS_SEND, ROUTE_CHECKPOINTS, ROUTE_FORK, ROUTE_GATE_HEAL, ROUTE_GATE_STATUS,
    ROUTE_HOOK_PRE_EDIT, ROUTE_LEASES, ROUTE_LEASES_RELEASE, ROUTE_LEASES_TOUCH, ROUTE_REWIND,
    ROUTE_RPC, ROUTE_STATUS, ROUTE_TEAMS_UP, ROUTE_TEAM_CONTROL, ROUTE_WORKSPACES_SYNC,
    RPC_ERROR_AGENT_TOKEN_REQUIRED, RPC_ERROR_OTHER_AGENT,
};
use serde_json::{json, Value};

const AGENT_PROGRAMS: [&str; 10] = [
    "claude",
    "claude.exe",
    "claude.cmd",
    "claude.bat",
    "claude.ps1",
    "agy",
    "agy.exe",
    "agy.cmd",
    "agy.bat",
    "agy.ps1",
];

/// While this file is in the stubs' folder, every turn of a `claude` stub reports a full context.
const FULL_FLAG: &str = "full";

/// The stub, compiled when a test starts: a real program gets every argument as it was sent, which
/// a `.cmd` file does not (a handoff brief has many lines). Its file name says which CLI it is.
const STUB_RS: &str = r##"
use std::io::{BufRead, Write};

fn main() {
    let exe = std::env::current_exe().unwrap();
    let here = exe.parent().unwrap().to_path_buf();
    let cli = exe.file_stem().unwrap().to_string_lossy().into_owned();
    let cwd = std::env::current_dir().unwrap();
    let ws = cwd.file_name().unwrap().to_string_lossy().into_owned();
    let token = std::env::var("RLY_AGENT_TOKEN").unwrap_or_default();
    let mut record = format!("cli {cli}\nws {ws}\ntoken {token}\n");
    for arg in std::env::args().skip(1) {
        record.push_str(&format!("arg {}\n", arg.replace(['\r', '\n'], " ")));
    }
    let name = format!("start-{}", std::process::id());
    let tmp = here.join(format!("{name}.tmp"));
    std::fs::write(&tmp, record).unwrap();
    std::fs::rename(&tmp, here.join(format!("{name}.rec"))).unwrap();

    let say = |turn: &str| {
        let lines = std::fs::read_to_string(here.join(format!("{cli}.{turn}"))).unwrap();
        print!("{lines}");
        std::io::stdout().flush().unwrap();
    };
    say("init");
    let tag = if cli == "agy" { r#""event":"user""# } else { r#""type":"user""# };
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.contains(tag) {
            say(if here.join("full").exists() { "full" } else { "small" });
        }
    }
}
"##;

/// One start of a stub.
#[derive(Debug, Clone)]
struct Start {
    cli: String,
    /// The name of the folder it was started in: the agent's workspace.
    ws: String,
    token: String,
    args: Vec<String>,
}

struct Stubs {
    dir: tempfile::TempDir,
    path: OsString,
}

/// The lines a stub prints for one turn that leaves `context` tokens in a window of 200 000.
fn turn_lines(cli: &str, context: u64) -> String {
    let turn = MockUsageTurn {
        calls: vec![MockModelCall {
            input_tokens: context,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 10,
            cost_usd: 0.001,
            tool_name: None,
        }],
        context_window: Some(200_000),
        hold_before_result_file: None,
        hold_after_first_call_file: None,
    };
    let mut totals = MockSessionTotals::default();
    let (mut lines, after, result) =
        render_mock_turn_ndjson(cli, "w7", "sonnet", 1, &turn, &mut totals);
    lines.extend(after);
    lines.push(result);
    lines.join("\n") + "\n"
}

impl Stubs {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("stub dir");
        let inits = [
            (
                "claude",
                json!({"type": "system", "subtype": "init", "session_id": "w7", "model": "sonnet"}),
            ),
            (
                "agy",
                json!({"event": "init", "conversation_id": "w7", "init": {"model": "m"}}),
            ),
        ];
        for (cli, init) in inits {
            let file = |suffix: &str| dir.path().join(format!("{cli}.{suffix}"));
            write_file_utf8(&file("init"), &format!("{init}\n"));
            write_file_utf8(&file("small"), &turn_lines(cli, 1_000));
            write_file_utf8(&file("full"), &turn_lines(cli, 190_000));
        }
        let source = dir.path().join("stub.rs");
        write_file_utf8(&source, STUB_RS);
        let claude = dir
            .path()
            .join(format!("claude{}", std::env::consts::EXE_SUFFIX));
        let built = Command::new("rustc")
            .args(["--edition", "2021", "-o"])
            .arg(&claude)
            .arg(&source)
            .output()
            .expect("rustc");
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        let agy = dir
            .path()
            .join(format!("agy{}", std::env::consts::EXE_SUFFIX));
        fs::copy(&claude, agy).expect("copy the stub");

        let inherited = std::env::var_os("PATH").expect("PATH");
        let without_agents = std::env::split_paths(&inherited).filter(|folder| {
            AGENT_PROGRAMS
                .iter()
                .all(|name| !folder.join(name).is_file())
        });
        let folders = std::iter::once(dir.path().to_path_buf()).chain(without_agents);
        let path = std::env::join_paths(folders).expect("join PATH");
        Self { dir, path }
    }

    /// Every start so far, oldest first.
    fn starts(&self) -> Vec<Start> {
        let mut records: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(self.dir.path())
            .expect("stub dir")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| path.extension() == Some(OsStr::new("rec")))
            .map(|path| {
                let written = fs::metadata(&path).and_then(|m| m.modified());
                (written.expect("modified"), path)
            })
            .collect();
        records.sort();
        records
            .into_iter()
            .map(|(_, path)| {
                let text = fs::read_to_string(path).expect("record");
                let field = |key: &str| -> Vec<String> {
                    text.lines()
                        .filter_map(|line| line.strip_prefix(key))
                        .map(|value| value.trim().to_string())
                        .collect()
                };
                let one = |key: &str| field(key).first().cloned().unwrap_or_default();
                Start {
                    cli: one("cli "),
                    ws: one("ws "),
                    token: one("token"),
                    args: field("arg "),
                }
            })
            .collect()
    }

    fn starts_in(&self, ws: &str) -> Vec<Start> {
        self.starts().into_iter().filter(|s| s.ws == ws).collect()
    }
}

struct Bench {
    // Dropped in this order: no stub runs any more when its folder is removed.
    daemon: Daemon,
    repo: TestRepo,
    stubs: Stubs,
}

impl Bench {
    async fn start() -> Self {
        let repo = workspace_repo();
        let stubs = Stubs::new();
        let daemon = Daemon::start_with_env(
            &repo.root,
            &[
                ("PATH", stubs.path.as_os_str()),
                ("RLY_AGY_CONFINE", OsStr::new("on")),
                ("RLY_AGENT_TOKEN", OsStr::new("")),
            ],
        )
        .await;
        Self {
            repo,
            daemon,
            stubs,
        }
    }

    /// Status and body of a request made with `token`.
    async fn send(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> (StatusCode, String) {
        let method = Method::from_bytes(method.as_bytes()).expect("method");
        let mut request = self
            .daemon
            .http
            .request(method, self.daemon.url(path))
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.unwrap_or_else(|e| {
            panic!("{path}: {e}\n{}", self.daemon.log());
        });
        let status = response.status();
        (status, response.text().await.expect("body"))
    }

    async fn post(&self, token: &str, path: &str, body: &Value) -> (StatusCode, String) {
        self.send(token, "POST", path, Some(body)).await
    }

    async fn rpc(&self, token: &str, method: &str, params: Value) -> Option<(i32, String)> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let (status, text) = self.post(token, ROUTE_RPC, &body).await;
        assert_eq!(status, StatusCode::OK, "rpc {method}: {text}");
        let response: JsonRpcResponse = serde_json::from_str(&text).expect("rpc response");
        response.error.map(|error| {
            let code = error.data.as_ref().and_then(|data| data["code"].as_str());
            (error.code, code.unwrap_or_default().to_string())
        })
    }

    /// The operator starts a stub agent, and waits until it runs. Returns its own token.
    async fn spawn(&self, name: &str, cli: &str, role: AgentRole, prompt: Option<&str>) -> String {
        let before = self.stubs.starts_in(name).len();
        let body = json!({ "name": name, "cli": cli, "role": role, "prompt": prompt });
        let _: RuntimeAgentInfo = self.daemon.post_json(ROUTE_AGENTS_SPAWN, &body).await;
        let start = self.wait_for_start(name, before + 1).await;
        assert_eq!(start.cli, cli);
        start.token
    }

    /// Wait for the `count`th start in the workspace `ws`, and return it.
    async fn wait_for_start(&self, ws: &str, count: usize) -> Start {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(start) = self.stubs.starts_in(ws).get(count - 1) {
                return start.clone();
            }
            assert!(
                Instant::now() < deadline,
                "start {count} in `{ws}` never came; starts: {:#?}\n{}",
                self.stubs.starts(),
                self.daemon.log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn agent_ids(&self) -> Vec<String> {
        let agents: Vec<RuntimeAgentInfo> = self.daemon.get_json(ROUTE_AGENTS).await;
        agents.into_iter().map(|a| a.agent_id).collect()
    }

    async fn pending(&self) -> Vec<PendingApproval> {
        self.daemon.get_json(ROUTE_APPROVALS).await
    }

    /// The approvals that nobody has answered. The list keeps the answered ones too.
    async fn waiting(&self) -> Vec<PendingApproval> {
        let mut approvals = self.pending().await;
        approvals.retain(|approval| !approval.resolved);
        approvals
    }

    async fn messages(&self) -> Vec<AgentMessage> {
        self.daemon.get_json(ROUTE_BUS_MESSAGES).await
    }

    async fn handoffs_of(&self, agent: &str) -> u32 {
        let status: DaemonStatusResponse = self.daemon.get_json(ROUTE_STATUS).await;
        let telemetry = status.telemetry.iter().find(|t| t.agent_id == agent);
        telemetry.map_or(0, |t| t.handoff_count)
    }

    async fn autonomous_team(&self, agents: &[(&str, &str, AgentRole, Option<&str>)]) {
        let blueprint = TeamBlueprint {
            team: TeamMeta {
                name: "w7".to_string(),
                description: "Wave 7 QA".to_string(),
                mode: GovernanceMode::Autonomous,
            },
            agents: agents
                .iter()
                .map(|(name, cli, role, permission_mode)| TeamAgentSpec {
                    name: name.to_string(),
                    role: *role,
                    cli: cli.to_string(),
                    default_model: "sonnet".to_string(),
                    default_effort: EffortLevel::Low,
                    can_spawn: *role == AgentRole::Lead,
                    can_adjust_compute: true,
                    persistent: false,
                    context_policy: None,
                    permission_mode: permission_mode.map(str::to_string),
                })
                .collect(),
        };
        save_team_blueprint(&self.repo.root, "w7", &blueprint).expect("save blueprint");
        let _: TeamUpResponse = self
            .daemon
            .post_json(ROUTE_TEAMS_UP, &json!({ "team_name": "w7" }))
            .await;
        for (name, ..) in agents {
            self.wait_for_start(name, 1).await;
        }
    }
}

fn code_of(body: &str) -> Option<String> {
    serde_json::from_str::<ApiErrorBody>(body).ok()?.code
}

/// What is wrong with an answer that had to be `403` with `code`.
fn not_forbidden(what: &str, code: &str, (status, body): &(StatusCode, String)) -> Option<String> {
    (*status != StatusCode::FORBIDDEN || code_of(body).as_deref() != Some(code))
        .then(|| format!("{what}: wanted 403 {code}, got {status} {body}"))
}

/// A valid request for every route that needs an agent's own token, made in the name of `name`,
/// on the workspace `ws`.
fn writes(name: &str, ws: &str, state_id: &str) -> Vec<(&'static str, String, Value)> {
    vec![
        (
            ROUTE_BUS_SEND,
            ROUTE_BUS_SEND.to_string(),
            json!({ "channel": "#qa", "body": "forged", "from_agent": name }),
        ),
        (
            ROUTE_CHECKPOINTS,
            ROUTE_CHECKPOINTS.to_string(),
            json!({ "workspace": ws, "summary": "forged" }),
        ),
        (
            ROUTE_REWIND,
            ROUTE_REWIND.to_string(),
            json!({ "workspace": ws, "state_id": state_id }),
        ),
        (
            ROUTE_WORKSPACES_SYNC,
            ROUTE_WORKSPACES_SYNC.to_string(),
            json!({ "workspace": ws }),
        ),
        (
            ROUTE_FORK,
            ROUTE_FORK.to_string(),
            json!({ "workspace": ws, "new_name": "forged-fork" }),
        ),
        (
            ROUTE_LEASES_TOUCH,
            ROUTE_LEASES_TOUCH.to_string(),
            json!({ "workspace": ws, "file_path": "src/unrelated.rs" }),
        ),
        (
            ROUTE_LEASES_RELEASE,
            ROUTE_LEASES_RELEASE.to_string(),
            json!({ "workspace": ws }),
        ),
        (
            ROUTE_TEAM_CONTROL,
            ROUTE_TEAM_CONTROL.to_string(),
            json!({ "caller_agent_id": name, "caller_role": AgentRole::Lead,
                    "action": "pause", "target_agent_id": name }),
        ),
        (
            "/api/v1/agents/:id/handoff",
            format!("{ROUTE_AGENTS}/{name}/handoff"),
            json!({ "summary": "forged" }),
        ),
    ]
}

/// The same for the RPC methods.
fn rpc_writes(name: &str, ws: &str) -> Vec<(&'static str, Value)> {
    vec![
        (
            "bus.send",
            json!({ "channel": "#qa", "body": "forged", "from_agent": name }),
        ),
        (
            "agents.handoff",
            json!({ "agent_id": name, "summary": "forged" }),
        ),
        (
            "leases.touch",
            json!({ "workspace": ws, "file_path": "src/unrelated.rs" }),
        ),
        ("leases.release", json!({ "workspace": ws })),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_shared_token_reads_and_writes_nothing() {
    let bench = Bench::start().await;
    bench
        .spawn("alpha", "claude", AgentRole::Worker, None)
        .await;
    run_rly_ok(&bench.repo.root, &["checkpoint", "alpha", "-m", "seed"]);
    let state_id = list_state_nodes(&bench.repo.root)[0].id.clone();
    let shared = bench.daemon.agent.token.clone();
    let mut wrong = Vec::new();

    for path in [
        ROUTE_STATUS,
        ROUTE_AGENTS,
        &format!("{ROUTE_AGENTS}/alpha"),
        ROUTE_BUS_MESSAGES,
        ROUTE_GATE_STATUS,
        ROUTE_GATE_HEAL,
        ROUTE_LEASES,
        ROUTE_ALERTS,
    ] {
        let (status, body) = bench.send(&shared, "GET", path, None).await;
        if status != StatusCode::OK {
            wrong.push(format!("shared GET {path}: {status} {body}"));
        }
    }
    let hook = json!({ "agent_id": "alpha" });
    let (status, body) = bench.post(&shared, ROUTE_HOOK_PRE_EDIT, &hook).await;
    if status != StatusCode::OK {
        wrong.push(format!("shared pre-edit hook: {status} {body}"));
    }
    for method in ["bus.messages", "agents.list", "leases.list", "gate.status"] {
        if let Some(error) = bench.rpc(&shared, method, json!({})).await {
            wrong.push(format!("shared rpc {method}: {error:?}"));
        }
    }

    let rows = writes("alpha", "alpha", &state_id);
    let tabled: Vec<&str> = rows.iter().map(|row| row.0).collect();
    let listed: Vec<&str> = AGENT_ROUTES
        .iter()
        .filter(|(method, route)| needs_own_token(method, route))
        .map(|(_, route)| *route)
        .collect();
    for route in &listed {
        assert!(tabled.contains(route), "no row for {route}");
    }
    assert_eq!(tabled.len(), listed.len());
    for (route, path, body) in &rows {
        let answer = bench.post(&shared, path, body).await;
        wrong.extend(not_forbidden(route, API_CODE_AGENT_TOKEN_REQUIRED, &answer));
    }

    let rows = rpc_writes("alpha", "alpha");
    let mut listed: Vec<&str> = AGENT_RPC_METHODS
        .iter()
        .copied()
        .filter(|method| rpc_needs_own_token(method))
        .collect();
    let mut tabled: Vec<&str> = rows.iter().map(|row| row.0).collect();
    listed.sort_unstable();
    tabled.sort_unstable();
    assert_eq!(tabled, listed);
    for (method, params) in rows {
        let error = bench.rpc(&shared, method, params).await;
        let wanted = (
            RPC_ERROR_AGENT_TOKEN_REQUIRED,
            API_CODE_AGENT_TOKEN_REQUIRED.to_string(),
        );
        if error.as_ref() != Some(&wanted) {
            wrong.push(format!("shared rpc {method}: {error:?}"));
        }
    }

    // Nothing of it happened.
    assert_eq!(list_state_nodes(&bench.repo.root).len(), 1);
    assert!(!bench
        .repo
        .root
        .join(".relay/workspaces/forged-fork")
        .exists());
    assert!(bench.messages().await.iter().all(|m| m.body != "forged"));
    assert_eq!(bench.handoffs_of("alpha").await, 0);
    assert_eq!(bench.stubs.starts().len(), 1);
    let agents: Vec<RuntimeAgentInfo> = bench.daemon.get_json(ROUTE_AGENTS).await;
    assert!(agents[0].pid.is_some(), "{agents:?}");

    assert!(
        wrong.is_empty(),
        "{}\n{}",
        wrong.join("\n"),
        bench.daemon.log()
    );
    bench.daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_own_token_acts_for_that_agent_only() {
    let bench = Bench::start().await;
    let a = bench
        .spawn("alpha", "claude", AgentRole::Worker, None)
        .await;
    let b = bench.spawn("beta", "claude", AgentRole::Worker, None).await;
    let (shared, operator) = (
        bench.daemon.agent.token.clone(),
        bench.daemon.operator.token.clone(),
    );
    for token in [&a, &b] {
        assert!(token.len() >= 32, "a token of {} characters", token.len());
        assert!(*token != shared && *token != operator);
    }
    assert_ne!(a, b);
    let mut wrong = Vec::new();
    let mut expect_ok = |what: &str, (status, body): (StatusCode, String)| {
        if status != StatusCode::OK {
            wrong.push(format!("{what}: {status} {body}"));
        }
    };

    // B has a checkpoint and a lease for A to aim at.
    let checkpoint = |ws: &str| json!({ "workspace": ws, "summary": "own" });
    let touch = |ws: &str| json!({ "workspace": ws, "file_path": "src/checkout.rs" });
    expect_ok(
        "B checkpoints B",
        bench.post(&b, ROUTE_CHECKPOINTS, &checkpoint("beta")).await,
    );
    // A lease is held on a file that differs from what was saved, so B changes it first.
    let beta_file = resolve_workspace_path(&bench.repo.root, "beta").join("src/checkout.rs");
    let source = fs::read_to_string(&beta_file).expect("checkout.rs");
    write_file_utf8(
        &beta_file,
        &format!("{source}\npub fn added_by_beta() {{}}\n"),
    );
    expect_ok(
        "B touches",
        bench.post(&b, ROUTE_LEASES_TOUCH, &touch("beta")).await,
    );

    expect_ok(
        "A checkpoints A",
        bench
            .post(&a, ROUTE_CHECKPOINTS, &checkpoint("alpha"))
            .await,
    );
    let nodes = list_state_nodes(&bench.repo.root);
    let node_of = |agent: &str| {
        let node = nodes.iter().find(|n| n.agent_id == agent);
        node.unwrap_or_else(|| panic!("no checkpoint of {agent}: {nodes:?}"))
            .id
            .clone()
    };
    let (state_a, state_b) = (node_of("alpha"), node_of("beta"));
    let rewind = |ws: &str, state: &str| json!({ "workspace": ws, "state_id": state });
    expect_ok(
        "A rewinds A",
        bench
            .post(&a, ROUTE_REWIND, &rewind("alpha", &state_a))
            .await,
    );
    let message = json!({ "channel": "#qa", "body": "from alpha", "from_agent": "alpha" });
    expect_ok(
        "A posts as A",
        bench.post(&a, ROUTE_BUS_SEND, &message).await,
    );
    expect_ok(
        "A touches",
        bench.post(&a, ROUTE_LEASES_TOUCH, &touch("alpha")).await,
    );
    expect_ok(
        "A releases",
        bench
            .post(&a, ROUTE_LEASES_RELEASE, &json!({ "workspace": "alpha" }))
            .await,
    );

    // B's leases on the file it changed. The watcher may lease other files of B meanwhile.
    let leases = |text: String| -> Vec<(String, String)> {
        let all: LeasesResponse = serde_json::from_str(&text).expect("leases");
        let mut held: Vec<(String, String)> = all
            .leases
            .into_iter()
            .filter(|l| l.agent_id == "beta" && l.file_path == "src/checkout.rs")
            .map(|l| (l.id, l.symbol_name))
            .collect();
        held.sort();
        held
    };
    let before = leases(bench.send(&operator, "GET", ROUTE_LEASES, None).await.1);
    assert!(!before.is_empty(), "B holds no lease for A to aim at");
    write_file_utf8(
        &resolve_workspace_path(&bench.repo.root, "beta").join("unsaved.txt"),
        "B's work\n",
    );
    // Everything of `writes` in B's name or on B's workspace, but a fork, and a pause of itself.
    for (route, path, body) in writes("beta", "beta", &state_b) {
        if route == ROUTE_FORK {
            continue;
        }
        let answer = bench.post(&a, &path, &body).await;
        wrong.extend(not_forbidden(
            &format!("A on B, {route}"),
            API_CODE_OTHER_AGENT,
            &answer,
        ));
    }
    for (method, params) in rpc_writes("beta", "beta") {
        let error = bench.rpc(&a, method, params).await;
        let wanted = (RPC_ERROR_OTHER_AGENT, API_CODE_OTHER_AGENT.to_string());
        if error.as_ref() != Some(&wanted) {
            wrong.push(format!("A on B, rpc {method}: {error:?}"));
        }
    }
    let after = leases(bench.send(&operator, "GET", ROUTE_LEASES, None).await.1);
    if before != after {
        wrong.push(format!("B's leases: {before:?} -> {after:?}"));
    }
    assert!(resolve_workspace_path(&bench.repo.root, "beta")
        .join("unsaved.txt")
        .is_file());
    assert_eq!(list_state_nodes(&bench.repo.root).len(), nodes.len());
    assert!(bench.messages().await.iter().all(|m| m.body != "forged"));
    assert_eq!(bench.handoffs_of("beta").await, 0);

    // A role A does not have: it is a worker, and only a Lead has team control.
    let claim = json!({ "caller_agent_id": "alpha", "caller_role": AgentRole::Lead,
        "action": "spawn", "spawn": { "name": "claimed", "cli": "claude" } });
    let (status, body) = bench.post(&a, ROUTE_TEAM_CONTROL, &claim).await;
    if status != StatusCode::FORBIDDEN {
        wrong.push(format!("A claims to be a Lead: {status} {body}"));
    }
    assert!(!bench.agent_ids().await.contains(&"claimed".to_string()));
    assert!(bench.pending().await.is_empty());

    // A stopped agent's token is no token, and a new agent of the name gets another.
    let stop = format!("{ROUTE_AGENTS}/alpha/stop");
    let (status, body) = bench.post(&operator, &stop, &json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let dead = |what: &str, (status, body): (StatusCode, String)| {
        (status != StatusCode::UNAUTHORIZED
            || code_of(&body).as_deref() != Some(API_CODE_UNAUTHORIZED))
        .then(|| format!("{what} with a stopped agent's token: {status} {body}"))
    };
    let read = bench.send(&a, "GET", ROUTE_STATUS, None).await;
    wrong.extend(dead("read", read));
    let write = bench.post(&a, ROUTE_BUS_SEND, &message).await;
    wrong.extend(dead("write", write));
    let again = bench
        .spawn("alpha", "claude", AgentRole::Worker, None)
        .await;
    assert_ne!(again, a, "a later agent of the name has the old token");
    let old = bench.send(&a, "GET", ROUTE_STATUS, None).await;
    wrong.extend(dead("read after a new spawn", old));
    let (status, body) = bench.post(&again, ROUTE_BUS_SEND, &message).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert!(
        wrong.is_empty(),
        "{}\n{}",
        wrong.join("\n"),
        bench.daemon.log()
    );
    bench.daemon.stop();
}

/// Every file under `dir` whose bytes hold `needle`, relative to `dir`. A file that cannot be
/// read fails the test, because it could be the one; a file that has gone meanwhile cannot.
fn files_holding(dir: &Path, needle: &str) -> Vec<String> {
    let mut holding = Vec::new();
    for entry in walkdir::WalkDir::new(dir) {
        let entry = entry.expect("walk the repository");
        if !entry.file_type().is_file() {
            continue;
        }
        let bytes = match fs::read(entry.path()) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {}: {e}", entry.path().display()),
        };
        if bytes
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
        {
            let rel = entry.path().strip_prefix(dir).expect("under dir");
            holding.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    holding
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_token_reaches_the_process_and_stays_out_of_the_repository() {
    let bench = Bench::start().await;
    let token = bench
        .spawn("alpha", "claude", AgentRole::Worker, None)
        .await;
    assert!(!token.is_empty(), "no RLY_AGENT_TOKEN in the process");

    // It is alpha's: it speaks as alpha and as nobody else.
    let message = |from: &str| json!({ "channel": "#qa", "body": from, "from_agent": from });
    let (status, body) = bench.post(&token, ROUTE_BUS_SEND, &message("alpha")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer = bench.post(&token, ROUTE_BUS_SEND, &message("beta")).await;
    assert_eq!(
        not_forbidden("as beta", API_CODE_OTHER_AGENT, &answer),
        None
    );

    run_rly_ok(
        &bench.repo.root,
        &["handoff", "alpha", "--summary", "carry on"],
    );
    let successor = bench.wait_for_start("alpha", 2).await;
    assert_eq!(successor.token, token, "the successor has another token");
    let (status, body) = bench.post(&token, ROUTE_BUS_SEND, &message("alpha")).await;
    assert_eq!(status, StatusCode::OK, "after the handoff: {body}");

    // A checkpoint, made with the token, of the workspace of the agent that holds it.
    let ws = resolve_workspace_path(&bench.repo.root, "alpha");
    write_file_utf8(&ws.join("WORK.md"), "QA-SEARCH-MARKER\n");
    let checkpoint = json!({ "workspace": "alpha", "summary": "work", "ready_for_gate": true });
    let (status, body) = bench.post(&token, ROUTE_CHECKPOINTS, &checkpoint).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    run_rly_ok(&bench.repo.root, &["gate", "run"]);

    let objects = Command::new("git")
        .current_dir(&bench.repo.root)
        .args(["cat-file", "--batch-all-objects", "--batch"])
        .output()
        .expect("git cat-file");
    let holds = |needle: &str| {
        objects
            .stdout
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    };
    assert!(holds("QA-SEARCH-MARKER"), "the search finds nothing");
    assert!(!holds(&token), "the token is in a Git object");

    // The files that hand it to the CLI are under `.relay/runtime/alpha`, and nowhere else: not
    // in `daemon.json`, a workspace, the shadow workspace or the database.
    let (own, elsewhere): (Vec<String>, Vec<String>) = files_holding(&bench.repo.root, &token)
        .into_iter()
        .partition(|file| file.starts_with(".relay/runtime/alpha/"));
    assert!(
        !own.is_empty(),
        "the search does not find the token where it is"
    );
    assert_eq!(elsewhere, Vec::<String>::new());
    let (_, status_body) = bench
        .send(&bench.daemon.operator.token, "GET", ROUTE_STATUS, None)
        .await;
    assert!(!status_body.contains(&token), "`/status` shows the token");
    assert!(
        !bench.daemon.log().contains(&token),
        "{}",
        bench.daemon.log()
    );
    bench.daemon.stop();
}

/// In an autonomous team, an agent may start what is no less confined than itself, and nothing
/// else without the operator's word.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unconfined_worker_asked_for_by_a_confined_agent_waits_for_approval() {
    let bench = Bench::start().await;
    bench
        .autonomous_team(&[
            ("lead-agy", "agy", AgentRole::Lead, None),
            ("lead-claude", "claude", AgentRole::Lead, None),
        ])
        .await;
    let token = |ws: &str| bench.stubs.starts_in(ws)[0].token.clone();
    let (agy, claude) = (token("lead-agy"), token("lead-claude"));

    let ask = |caller: &str, action: Value| {
        let mut body = json!({ "caller_agent_id": caller, "caller_role": AgentRole::Lead });
        for (key, value) in action.as_object().expect("fields") {
            body[key] = value.clone();
        }
        body
    };
    let control = |token: String, body: Value| {
        let bench = &bench;
        async move {
            let (status, text) = bench.post(&token, ROUTE_TEAM_CONTROL, &body).await;
            assert_eq!(status, StatusCode::OK, "{body}: {text}");
            serde_json::from_str::<TeamControlResponse>(&text).expect("team control response")
        }
    };
    let spawn = |caller: &str, name: &str, cli: &str| {
        ask(
            caller,
            json!({ "action": "spawn", "spawn": { "name": name, "cli": cli } }),
        )
    };
    let resolve = |id: String, approve: bool| {
        let bench = &bench;
        async move {
            let path = format!("{ROUTE_APPROVALS}/{id}/resolve");
            let operator = bench.daemon.operator.token.clone();
            let (status, text) = bench
                .post(&operator, &path, &json!({ "approve": approve }))
                .await;
            assert_eq!(status, StatusCode::OK, "{text}");
        }
    };

    // agy asks for claude: held, and denied means never.
    for (name, approve) in [("held-denied", false), ("held-approved", true)] {
        let held = control(agy.clone(), spawn("lead-agy", name, "claude")).await;
        assert_eq!(held.status, "approval_required", "{held:?}");
        let approval = held.pending_approval.expect("a pending approval");
        assert!(bench.waiting().await.iter().any(|p| p.id == approval.id));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(bench.stubs.starts_in(name).is_empty(), "{name} started");
        assert!(!bench.agent_ids().await.contains(&name.to_string()));
        resolve(approval.id.clone(), approve).await;
        let all = bench.pending().await;
        let answered = all.iter().find(|p| p.id == approval.id);
        assert_eq!(answered.and_then(|p| p.approved), Some(approve), "{all:?}");
    }
    let started = bench.wait_for_start("held-approved", 1).await;
    assert_eq!(started.cli, "claude");
    assert!(bench.stubs.starts_in("held-denied").is_empty());
    assert!(bench.waiting().await.is_empty());

    // Like for like, or more confined, starts at once.
    for (caller, token, name, cli) in [
        ("lead-agy", &agy, "agy-by-agy", "agy"),
        ("lead-claude", &claude, "claude-by-claude", "claude"),
        ("lead-claude", &claude, "agy-by-claude", "agy"),
    ] {
        let answer = control(token.clone(), spawn(caller, name, cli)).await;
        assert_eq!(answer.status, "spawned", "{name}: {answer:?}");
        assert_eq!(bench.wait_for_start(name, 1).await.cli, cli);
    }
    assert!(bench.waiting().await.is_empty());

    // An escalation from agy to claude is the same step, by way of a handoff.
    let escalate = ask(
        "lead-agy",
        json!({ "action": "escalate", "target_agent_id": "agy-by-agy",
                "compute": { "cli": "claude", "model": "opus" } }),
    );
    let held = control(agy.clone(), escalate).await;
    assert_eq!(held.status, "approval_required", "{held:?}");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(bench.stubs.starts_in("agy-by-agy").len(), 1);

    // The operator is not held, by team control or by a spawn of its own.
    bench
        .spawn("by-operator", "claude", AgentRole::Worker, None)
        .await;
    let answer = control(
        bench.daemon.operator.token.clone(),
        spawn("lead-agy", "by-operator-for-agy", "claude"),
    )
    .await;
    assert_eq!(answer.status, "spawned", "{answer:?}");
    bench.daemon.stop();
}

fn mode_of(start: &Start) -> Option<&str> {
    let at = start.args.iter().position(|a| a == "--permission-mode")?;
    start.args.get(at + 1).map(String::as_str)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compute_switch_carries_the_permission_mode() {
    let bench = Bench::start().await;
    bench
        .autonomous_team(&[
            ("plain", "claude", AgentRole::Worker, None),
            ("listed", "agy", AgentRole::Worker, Some("accept-edits")),
            ("unlisted", "agy", AgentRole::Worker, None),
        ])
        .await;
    let root = &bench.repo.root;
    let switch = |agent: &str, extra: &[&str]| {
        let mut args = vec!["compute", agent, "--cli", "claude", "--model", "opus"];
        args.extend_from_slice(extra);
        run_rly_ok(root, &args);
    };

    let first = bench.stubs.starts_in("plain")[0].clone();
    assert_eq!(mode_of(&first), None, "{:?}", first.args);
    switch("plain", &["--permission-mode", "accept-edits"]);
    let successor = bench.wait_for_start("plain", 2).await;
    assert_eq!(
        mode_of(&successor),
        Some("acceptEdits"),
        "{:?}",
        successor.args
    );
    assert_eq!(successor.token, first.token);

    // The blueprint's mode goes with the agent to the other CLI.
    switch("listed", &[]);
    let successor = bench.wait_for_start("listed", 2).await;
    assert_eq!(successor.cli, "claude");
    assert_eq!(
        mode_of(&successor),
        Some("acceptEdits"),
        "{:?}",
        successor.args
    );

    // Control: without one anywhere, none is made up.
    switch("unlisted", &[]);
    let successor = bench.wait_for_start("unlisted", 2).await;
    assert_eq!(mode_of(&successor), None, "{:?}", successor.args);
    bench.daemon.stop();
}

/// Wave 6 fixed this against a mock of the runtime manager; here the processes are real.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_successor_that_starts_full_is_not_handed_off_again() {
    // With no team, the daemon is autonomous.
    let bench = Bench::start().await;
    write_file_utf8(&bench.stubs.dir.path().join(FULL_FLAG), "");
    bench
        .spawn("alpha", "claude", AgentRole::Worker, Some("work"))
        .await;

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let off = bench
            .messages()
            .await
            .iter()
            .any(|m| m.channel == CHANNEL_HANDOFFS && m.body.contains("are off"));
        if off {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "handoffs: {}, starts: {}\n{}",
            bench.handoffs_of("alpha").await,
            bench.stubs.starts().len(),
            bench.daemon.log()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Long enough for several more rounds, were there any.
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(bench.handoffs_of("alpha").await, 1);
    assert_eq!(bench.stubs.starts().len(), 2);
    bench.daemon.stop();
}
