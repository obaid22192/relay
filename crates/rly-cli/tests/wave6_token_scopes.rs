//! Wave 6: the agent tokens open what `rly_core::auth` lists and nothing else, checked against a
//! real `rlyd` for every route, every `/rpc` method and `/ws`; the operator token stays out of the
//! repository. Since Wave 7 there are two agent tokens: the shared one of `.relay/daemon.json`,
//! which reads, and the one of each agent, which its own process is given.
//! Owner of the code under test: `gate-semantic` (`rly-daemon`).
//!
//! A failure here has to explain itself, because some of it is rare. Every request of a test's own
//! is written to its captured output with the token's name and the answer, and a failing test ends
//! with the tail of the daemon's log ([`Watched`]).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use common::agent::running_agent;
use common::daemon::Daemon;
use common::promote::{ready_and_gate, workspace_repo, ws_file};
use common::{
    latest_state_for_workspace, list_state_nodes, run_git_ok, run_rly_ok, write_file_utf8, TestRepo,
};
use futures_util::StreamExt;
use reqwest::{Method, StatusCode};
use rly_core::{
    needs_own_token, operator_lock_file_name, required_scope, rpc_needs_own_token,
    rpc_required_scope, save_team_blueprint, ws_protocols_for, AgentMessage, AgentRole,
    AgentStatus, ApiErrorBody, BusSendRequest, CheckpointApiResponse, DaemonEvent, DaemonLockInfo,
    DaemonStatusResponse, EffortLevel, GovernanceMode, JsonRpcRequest, JsonRpcResponse,
    PendingApproval, RuntimeAgentInfo, TeamAgentSpec, TeamBlueprint, TeamControlResponse, TeamMeta,
    TeamUpResponse, TokenScope, API_CODE_AGENT_TOKEN_REQUIRED, API_CODE_OPERATOR_REQUIRED,
    API_CODE_OTHER_AGENT, API_CODE_UNAUTHORIZED, ENV_OPERATOR_DIR, NODES_REF_PREFIX, ROUTE_AGENTS,
    ROUTE_AGENTS_SPAWN, ROUTE_ALERTS, ROUTE_APPROVALS, ROUTE_BUS_MESSAGES, ROUTE_BUS_SEND,
    ROUTE_CHECKPOINTS, ROUTE_DASHBOARD, ROUTE_FORK, ROUTE_GATE_HEAL, ROUTE_GATE_RUN,
    ROUTE_GATE_STATUS, ROUTE_HOOK_PRE_EDIT, ROUTE_LEASES, ROUTE_LEASES_RELEASE, ROUTE_LEASES_TOUCH,
    ROUTE_PROMOTE, ROUTE_REWIND, ROUTE_RPC, ROUTE_SHUTDOWN, ROUTE_STATES, ROUTE_STATUS,
    ROUTE_TEAMS, ROUTE_TEAMS_UP, ROUTE_TEAM_CONTROL, ROUTE_WORKSPACES, ROUTE_WORKSPACES_SYNC,
    RPC_ERROR_AGENT_TOKEN_REQUIRED, RPC_ERROR_OPERATOR_REQUIRED, RPC_ERROR_OTHER_AGENT,
    WS_PROTOCOL,
};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header, HeaderValue};
use tokio_tungstenite::tungstenite::Message;

const WRONG_TOKEN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Lines of the daemon's log, and characters of an answer, that a failure shows.
/// `rly sync` through the daemon. `rly-core` has no constant for it.
const ROUTE_CHECKOUT_SYNC: &str = "/api/v1/checkout/sync";

const LOG_TAIL_LINES: usize = 60;
const ANSWER_SHOWN: usize = 300;

fn log_tail(daemon: &Daemon) -> String {
    let log = daemon.log();
    let lines: Vec<&str> = log.lines().collect();
    let from = lines.len().saturating_sub(LOG_TAIL_LINES);
    format!(
        "--- rlyd.log, last {} of {} lines ---\n{}",
        lines.len() - from,
        lines.len(),
        lines[from..].join("\n")
    )
}

/// A daemon whose log is printed when the test fails, whichever assertion or helper failed.
struct Watched(Option<Daemon>);

impl Watched {
    async fn start(root: &Path) -> Self {
        Self::start_with_env(root, &[]).await
    }

    async fn start_with_env(root: &Path, envs: &[(&str, &OsStr)]) -> Self {
        Self(Some(Daemon::start_with_env(root, envs).await))
    }

    fn stop(mut self) {
        eprintln!("step: `rly daemon stop`\n{}", log_tail(&self));
        self.0.take().expect("daemon").stop();
    }

    fn kill(mut self) {
        self.0.take().expect("daemon").kill();
    }
}

impl std::ops::Deref for Watched {
    type Target = Daemon;

    fn deref(&self) -> &Daemon {
        self.0.as_ref().expect("daemon")
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        if let (true, Some(daemon)) = (std::thread::panicking(), &self.0) {
            eprintln!("{}", log_tail(daemon));
        }
    }
}

/// Which token this is, without printing it.
fn token_name(daemon: &Daemon, token: Option<&str>) -> &'static str {
    match token {
        None => "no token",
        Some(WRONG_TOKEN) => "the wrong token",
        Some(token) if token == daemon.operator.token => "the operator token",
        Some(token) if token == daemon.agent.token => "the shared token",
        Some(_) => "an agent's own token",
    }
}

fn shown(text: &str) -> String {
    let mut start: String = text.chars().take(ANSWER_SHOWN).collect();
    if start.len() < text.len() {
        start.push('…');
    }
    start
}

fn code_of(body: &str) -> Option<String> {
    serde_json::from_str::<ApiErrorBody>(body).ok()?.code
}

async fn spawn_dry_run(daemon: &Daemon, name: &str) {
    let _: RuntimeAgentInfo = daemon
        .post_json(
            ROUTE_AGENTS_SPAWN,
            &json!({ "name": name, "cli": "claude", "dry_run": true }),
        )
        .await;
}

fn blueprint(repo: &TestRepo, name: &str, mode: GovernanceMode, agent: &str) {
    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: name.to_string(),
            description: "Wave 6 QA".to_string(),
            mode,
        },
        agents: vec![TeamAgentSpec {
            name: agent.to_string(),
            role: AgentRole::Worker,
            cli: "claude".to_string(),
            default_model: "sonnet".to_string(),
            default_effort: EffortLevel::Low,
            can_spawn: false,
            can_adjust_compute: false,
            persistent: false,
            context_policy: None,
            permission_mode: None,
        }],
    };
    save_team_blueprint(&repo.root, name, &blueprint).expect("save blueprint");
}

/// The names under which `rlyd` would find a real agent CLI on its `PATH`.
const AGENT_PROGRAMS: [&str; 8] = [
    "claude",
    "claude.exe",
    "claude.cmd",
    "claude.bat",
    "agy",
    "agy.exe",
    "agy.cmd",
    "agy.bat",
];

/// A `PATH` for a daemon on which `claude` is a stub that only reads its input, and on which no
/// folder holds a real agent CLI: what an agent spawns without `dry_run` starts nothing else.
struct StubCli {
    dir: tempfile::TempDir,
    path: OsString,
}

impl StubCli {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("stub dir");
        if cfg!(windows) {
            write_file_utf8(
                &dir.path().join("claude.cmd"),
                "@echo off\r\necho started>>\"%~dp0started.log\"\r\nfindstr \"^\" >nul\r\n",
            );
        } else {
            let stub = dir.path().join("claude");
            write_file_utf8(
                &stub,
                "#!/bin/sh\necho started >>\"$(dirname \"$0\")/started.log\"\nexec cat >/dev/null\n",
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("chmod");
            }
        }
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

    /// The stub ran, so it was the stub that the daemon took for `claude`.
    async fn wait_for_start(&self) {
        for _ in 0..300 {
            if self.dir.path().join("started.log").exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the stub `claude` never ran");
    }
}

/// A daemon with one checkpoint and the agents that the matrices aim at. Nothing is started.
async fn seeded() -> (TestRepo, Watched, String) {
    seeded_with_env(&[]).await
}

async fn seeded_with_env(envs: &[(&str, &OsStr)]) -> (TestRepo, Watched, String) {
    let repo = workspace_repo();
    blueprint(&repo, "squad", GovernanceMode::Autonomous, "squad-worker");
    run_rly_ok(&repo.root, &["checkpoint", "ws-a", "-m", "seed"]);
    let state_id = latest_state_for_workspace(&repo.root, "ws-a").id;
    let daemon = Watched::start_with_env(&repo.root, envs).await;
    for name in ["worker-1", "victim-stop", "victim-pause"] {
        spawn_dry_run(&daemon, name).await;
    }
    (repo, daemon, state_id)
}

struct Row {
    /// The function in `routes.rs`, to hold this table against `server.rs`.
    handler: &'static str,
    /// The token the route needs, written out here and not asked of the code under test.
    needs: TokenScope,
    method: &'static str,
    path: String,
    body: Option<Value>,
}

fn get(handler: &'static str, needs: TokenScope, path: impl Into<String>) -> Row {
    Row {
        handler,
        needs,
        method: "GET",
        path: path.into(),
        body: None,
    }
}

fn post(handler: &'static str, needs: TokenScope, path: impl Into<String>, body: Value) -> Row {
    Row {
        handler,
        needs,
        method: "POST",
        path: path.into(),
        body: Some(body),
    }
}

const AGENT: TokenScope = TokenScope::Agent;
const OPERATOR: TokenScope = TokenScope::Operator;

/// The routes on which the shared token is not enough, written out here too.
const OWN_TOKEN_HANDLERS: [&str; 9] = [
    "handoff_agent",
    "bus_send",
    "checkpoint",
    "rewind",
    "sync_workspace",
    "fork",
    "touch_lease",
    "release_leases",
    "team_control",
];

/// One valid request for every protected route, in the name of `me`. `tag` keeps what one token
/// creates apart from what another does. Shutdown is last: once it is accepted, nothing after it is
/// answered.
fn rows(tag: &str, state_id: &str, me: &str) -> Vec<Row> {
    let agent = format!("{ROUTE_AGENTS}/worker-1");
    vec![
        get("status", AGENT, ROUTE_STATUS),
        get("dashboard", OPERATOR, ROUTE_DASHBOARD),
        get("list_states", OPERATOR, ROUTE_STATES),
        get("get_state", OPERATOR, format!("{ROUTE_STATES}/{state_id}")),
        get("list_workspaces", OPERATOR, ROUTE_WORKSPACES),
        get("list_teams", OPERATOR, ROUTE_TEAMS),
        post(
            "team_up",
            OPERATOR,
            ROUTE_TEAMS_UP,
            json!({ "team_name": "squad", "dry_run": true }),
        ),
        get("list_agents", AGENT, ROUTE_AGENTS),
        post(
            "spawn_agent",
            OPERATOR,
            ROUTE_AGENTS_SPAWN,
            json!({ "name": format!("new-{tag}"), "cli": "claude", "dry_run": true }),
        ),
        get("get_agent", AGENT, agent.clone()),
        post(
            "stop_agent",
            OPERATOR,
            format!("{ROUTE_AGENTS}/victim-stop/stop"),
            json!({}),
        ),
        post(
            "prompt_agent",
            OPERATOR,
            format!("{agent}/prompt"),
            json!({ "prompt": "carry on" }),
        ),
        post(
            "handoff_agent",
            AGENT,
            format!("{ROUTE_AGENTS}/{me}/handoff"),
            json!({ "summary": "matrix", "force": false }),
        ),
        post(
            "compute_agent",
            OPERATOR,
            format!("{agent}/compute"),
            json!({ "cli": "claude", "model": "opus" }),
        ),
        post(
            "ingest_telemetry",
            OPERATOR,
            format!("{agent}/telemetry"),
            json!({}),
        ),
        get("list_approvals", OPERATOR, ROUTE_APPROVALS),
        post(
            "resolve_approval",
            OPERATOR,
            format!("{ROUTE_APPROVALS}/01J00000000000000000000000/resolve"),
            json!({ "approve": false }),
        ),
        post(
            "bus_send",
            AGENT,
            ROUTE_BUS_SEND,
            json!({ "channel": "#qa", "body": tag, "from_agent": me }),
        ),
        get("bus_messages", AGENT, ROUTE_BUS_MESSAGES),
        post(
            "checkpoint",
            AGENT,
            ROUTE_CHECKPOINTS,
            json!({ "workspace": "ws-a", "summary": tag }),
        ),
        post(
            "rewind",
            AGENT,
            ROUTE_REWIND,
            json!({ "workspace": "ws-a", "state_id": state_id }),
        ),
        post(
            "sync_workspace",
            AGENT,
            ROUTE_WORKSPACES_SYNC,
            json!({ "workspace": "ws-a" }),
        ),
        post("sync_checkout", OPERATOR, ROUTE_CHECKOUT_SYNC, json!({})),
        post(
            "fork",
            AGENT,
            ROUTE_FORK,
            json!({ "workspace": "ws-a", "new_name": format!("fork-{tag}") }),
        ),
        post("gate_run", OPERATOR, ROUTE_GATE_RUN, json!({})),
        get("gate_status", AGENT, ROUTE_GATE_STATUS),
        get("gate_heal", AGENT, ROUTE_GATE_HEAL),
        post("promote", OPERATOR, ROUTE_PROMOTE, json!({})),
        get("list_leases", AGENT, ROUTE_LEASES),
        post(
            "touch_lease",
            AGENT,
            ROUTE_LEASES_TOUCH,
            json!({ "workspace": "ws-a", "file_path": "src/lib.rs" }),
        ),
        post(
            "release_leases",
            AGENT,
            ROUTE_LEASES_RELEASE,
            json!({ "workspace": "ws-a" }),
        ),
        get("list_alerts", AGENT, ROUTE_ALERTS),
        post(
            "hook_pre_edit",
            AGENT,
            ROUTE_HOOK_PRE_EDIT,
            json!({ "agent_id": me }),
        ),
        post(
            "team_control",
            AGENT,
            ROUTE_TEAM_CONTROL,
            json!({ "caller_agent_id": me, "caller_role": AgentRole::Lead,
                    "action": "pause", "target_agent_id": "victim-pause" }),
        ),
        post(
            "rpc_dispatch",
            AGENT,
            ROUTE_RPC,
            rpc_request("agents.list", json!({})),
        ),
        post("shutdown", OPERATOR, ROUTE_SHUTDOWN, json!({})),
    ]
}

fn rpc_request(method: &str, params: Value) -> Value {
    serde_json::to_value(JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(7),
        method: method.to_string(),
        params,
    })
    .expect("rpc request")
}

/// Status and body, or the reason there is none (which must not stop the other rows).
async fn send(
    daemon: &Daemon,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(StatusCode, String), String> {
    let what = format!("{method} {path} with {}", token_name(daemon, token));
    let sent = body
        .map(|body| shown(&body.to_string()))
        .unwrap_or_default();
    let method = Method::from_bytes(method.as_bytes()).expect("method");
    let mut request = daemon.http.request(method, daemon.url(path));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    let answer = async {
        let response = request.send().await.map_err(|e| format!("{e:?}"))?;
        let status = response.status();
        Ok::<_, String>((status, response.text().await.map_err(|e| e.to_string())?))
    }
    .await;
    match &answer {
        Ok((status, body)) => eprintln!("step: {what} {sent} -> {status} {}", shown(body)),
        Err(error) => eprintln!("step: {what} {sent} -> no answer: {error}"),
    }
    answer
}

/// What is wrong with the answer to a request that the token is good for.
fn refused_for_scope(status: StatusCode, body: &str) -> bool {
    status == StatusCode::UNAUTHORIZED
        || status == StatusCode::FORBIDDEN
        || code_of(body).as_deref() == Some(API_CODE_OPERATOR_REQUIRED)
}

/// A body the daemon cannot read would hide a missing scope check behind a validation error.
fn unreadable_body(status: StatusCode) -> bool {
    status == StatusCode::UNSUPPORTED_MEDIA_TYPE || status == StatusCode::UNPROCESSABLE_ENTITY
}

#[test]
fn the_matrix_has_a_row_for_every_protected_route() {
    let server = include_str!("../../rly-daemon/src/server.rs");
    let protected = server
        .split("fn protected_routes()")
        .nth(1)
        .and_then(|rest| rest.split("fn build_router").next())
        .expect("`protected_routes` followed by `build_router` in server.rs");
    let served: BTreeSet<&str> = protected
        .split("routes::")
        .skip(1)
        .filter_map(|rest| {
            rest.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .next()
        })
        // `routes::ROUTE_…` is the path of a route, not its handler.
        .filter(|name| name.chars().any(|c| c.is_ascii_lowercase()))
        .collect();
    let tested: BTreeSet<&str> = rows("x", "x", "x").iter().map(|row| row.handler).collect();
    assert!(!served.is_empty());
    assert_eq!(served, tested, "left: server.rs, right: the matrix");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_answers_each_token_as_the_contract_says() {
    let mocks = tempfile::tempdir().expect("mock dir");
    let (_repo, daemon, state_id) = seeded().await;
    let mut wrong = Vec::new();

    for (label, token) in [("no token", None), ("wrong token", Some(WRONG_TOKEN))] {
        for row in rows("nobody", &state_id, "worker-1") {
            let answer = send(&daemon, token, row.method, &row.path, row.body.as_ref()).await;
            match answer {
                Ok((status, body))
                    if status == StatusCode::UNAUTHORIZED
                        && code_of(&body).as_deref() == Some(API_CODE_UNAUTHORIZED) => {}
                other => wrong.push(format!("{label} {} {}: {other:?}", row.method, row.path)),
            }
        }
    }

    // An agent of its own, a Lead that works in `ws-a`, which every row's request is good for.
    let own = running_agent(
        &daemon.operator,
        mocks.path(),
        "worker-a",
        AgentRole::Lead,
        Some("ws-a"),
    )
    .await;

    // The shared token first: what it is refused changes nothing.
    let shared = daemon.agent.token.clone();
    for (label, token, me) in [("shared", &shared, "worker-a"), ("own", &own, "worker-a")] {
        for row in rows(label, &state_id, me) {
            let answer = send(
                &daemon,
                Some(token),
                row.method,
                &row.path,
                row.body.as_ref(),
            )
            .await;
            let needs_own = OWN_TOKEN_HANDLERS.contains(&row.handler);
            let refused_with = |wanted: &str| match &answer {
                Ok((status, body)) => {
                    *status == StatusCode::FORBIDDEN && code_of(body).as_deref() == Some(wanted)
                }
                Err(_) => false,
            };
            let right = match row.needs {
                TokenScope::Operator => refused_with(API_CODE_OPERATOR_REQUIRED),
                TokenScope::Agent if label == "shared" && needs_own => {
                    refused_with(API_CODE_AGENT_TOKEN_REQUIRED)
                }
                TokenScope::Agent => matches!(
                    &answer,
                    Ok((status, body))
                        if !refused_for_scope(*status, body) && !unreadable_body(*status)
                ),
            };
            if !right {
                wrong.push(format!("{label} {} {}: {answer:?}", row.method, row.path));
            }
            let listed = required_scope(row.method, &row.path);
            if listed != row.needs {
                wrong.push(format!(
                    "`required_scope` says {listed:?} for {} {}",
                    row.method, row.path
                ));
            }
            if needs_own_token(row.method, &row.path) != needs_own {
                wrong.push(format!(
                    "`needs_own_token` disagrees about {} {}",
                    row.method, row.path
                ));
            }
        }
    }

    // What the agent was refused did not happen.
    let agents: Vec<RuntimeAgentInfo> = daemon.get_json(ROUTE_AGENTS).await;
    if agents
        .iter()
        .any(|a| a.agent_id == "new-shared" || a.agent_id == "new-own")
    {
        wrong.push("an agent token spawned an agent".to_string());
    }

    for row in rows("operator", &state_id, "worker-1") {
        let token = Some(daemon.operator.token.as_str());
        let answer = send(&daemon, token, row.method, &row.path, row.body.as_ref()).await;
        match &answer {
            Ok((status, body))
                if !refused_for_scope(*status, body) && !unreadable_body(*status) => {}
            _ => wrong.push(format!("operator {} {}: {answer:?}", row.method, row.path)),
        }
    }

    assert!(wrong.is_empty(), "{}\n{}", wrong.join("\n"), daemon.log());
}

/// Every method of the dispatcher, with params it accepts.
fn rpc_rows(tag: &str, state_id: &str, me: &str) -> Vec<(&'static str, Value)> {
    vec![
        ("status", json!({})),
        (
            "bus.send",
            json!({ "channel": "#qa", "body": tag, "from_agent": me }),
        ),
        ("bus.messages", json!({})),
        ("checkpoint", json!({ "workspace": "ws-a", "summary": tag })),
        (
            "rewind",
            json!({ "workspace": "ws-a", "state_id": state_id }),
        ),
        ("workspaces.sync", json!({ "workspace": "ws-a" })),
        (
            "fork",
            json!({ "workspace": "ws-a", "new_name": format!("rpc-fork-{tag}") }),
        ),
        ("gate.run", json!({})),
        ("gate.status", json!({})),
        ("agents.list", json!({})),
        (
            "agents.handoff",
            json!({ "agent_id": me, "summary": "rpc", "force": false }),
        ),
        (
            "agents.compute",
            json!({ "agent_id": "worker-1", "cli": "claude", "model": "opus" }),
        ),
        ("team.up", json!({ "team_name": "squad", "dry_run": true })),
        ("hook.pre_edit", json!({ "agent_id": me })),
        ("dashboard", json!({})),
        ("states.list", json!({})),
        ("leases.list", json!({})),
        (
            "leases.touch",
            json!({ "workspace": "ws-a", "file_path": "src/lib.rs" }),
        ),
        ("leases.release", json!({ "workspace": "ws-a" })),
        ("alerts.list", json!({})),
        ("gate.heal", json!({})),
        ("promote", json!({})),
        ("no.such.method", json!({})),
    ]
}

/// The methods an agent may call, written out here and not asked of the code under test.
const AGENT_METHODS: [&str; 11] = [
    "bus.send",
    "bus.messages",
    "gate.status",
    "agents.list",
    "agents.handoff",
    "hook.pre_edit",
    "leases.list",
    "leases.touch",
    "leases.release",
    "alerts.list",
    "gate.heal",
];

/// The ones among them for which the shared token is not enough.
const OWN_TOKEN_METHODS: [&str; 4] = [
    "bus.send",
    "agents.handoff",
    "leases.touch",
    "leases.release",
];

/// The names of the dispatcher's match arms in `routes.rs`, as literals or `RPC_*` constants.
#[test]
fn the_rpc_matrix_has_every_method_of_the_dispatcher() {
    let constants: BTreeMap<&str, &str> = BTreeMap::from([
        ("RPC_BUS_SEND", rly_core::RPC_BUS_SEND),
        ("RPC_BUS_MESSAGES", rly_core::RPC_BUS_MESSAGES),
        ("RPC_GATE_STATUS", rly_core::RPC_GATE_STATUS),
        ("RPC_AGENTS_LIST", rly_core::RPC_AGENTS_LIST),
        ("RPC_AGENTS_HANDOFF", rly_core::RPC_AGENTS_HANDOFF),
        ("RPC_HOOK_PRE_EDIT", rly_core::RPC_HOOK_PRE_EDIT),
        ("RPC_DASHBOARD", rly_core::RPC_DASHBOARD),
        ("RPC_STATES_LIST", rly_core::RPC_STATES_LIST),
        ("RPC_LEASES_LIST", rly_core::RPC_LEASES_LIST),
        ("RPC_LEASES_TOUCH", rly_core::RPC_LEASES_TOUCH),
        ("RPC_LEASES_RELEASE", rly_core::RPC_LEASES_RELEASE),
        ("RPC_ALERTS_LIST", rly_core::RPC_ALERTS_LIST),
        ("RPC_GATE_HEAL", rly_core::RPC_GATE_HEAL),
        ("RPC_PROMOTE", rly_core::RPC_PROMOTE),
    ]);
    let routes = include_str!("../../rly-daemon/src/routes.rs");
    let dispatcher = routes
        .split("fn rpc_dispatch(")
        .nth(1)
        .and_then(|rest| rest.split("other =>").next())
        .expect("`rpc_dispatch` with a catch-all arm in routes.rs");
    let served: BTreeSet<&str> =
        dispatcher
            .lines()
            .filter_map(|line| line.trim().split_once("=>"))
            .map(|(pattern, _)| pattern.trim())
            .filter_map(|pattern| {
                if let Some(literal) = pattern.strip_prefix('"') {
                    literal.strip_suffix('"')
                } else if pattern.starts_with("RPC_") {
                    Some(*constants.get(pattern).unwrap_or_else(|| {
                        panic!("add `{pattern}` to this test's table of constants")
                    }))
                } else {
                    None
                }
            })
            .collect();
    let mut tested: BTreeSet<&str> = rpc_rows("x", "x", "x").iter().map(|(m, _)| *m).collect();
    tested.remove("no.such.method");
    assert!(!served.is_empty());
    assert_eq!(served, tested, "left: routes.rs, right: the matrix");
}

async fn rpc(
    daemon: &Daemon,
    token: &str,
    method: &str,
    params: Value,
) -> Result<(StatusCode, String), String> {
    let body = rpc_request(method, params);
    send(daemon, Some(token), "POST", ROUTE_RPC, Some(&body)).await
}

/// `(number, data.code)` of the error in a `200` answer, or `None` for a result.
fn rpc_error(
    answer: &Result<(StatusCode, String), String>,
) -> Result<Option<(i32, Option<String>)>, String> {
    let (status, body) = answer.as_ref().map_err(Clone::clone)?;
    if *status != StatusCode::OK {
        return Err(format!("{status} {body}"));
    }
    let response: JsonRpcResponse =
        serde_json::from_str(body).map_err(|e| format!("{e}: {body}"))?;
    Ok(response.error.map(|error| {
        let code = error
            .data
            .as_ref()
            .and_then(|data| data["code"].as_str())
            .map(str::to_string);
        (error.code, code)
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_rpc_method_answers_each_token_as_the_contract_says() {
    const METHOD_NOT_FOUND: i32 = -32601;
    const INVALID_PARAMS: i32 = -32602;

    let mocks = tempfile::tempdir().expect("mock dir");
    let (_repo, daemon, state_id) = seeded().await;
    let mut wrong = Vec::new();

    for (method, params) in rpc_rows("nobody", &state_id, "worker-1") {
        match rpc(&daemon, WRONG_TOKEN, method, params).await {
            Ok((status, body))
                if status == StatusCode::UNAUTHORIZED
                    && code_of(&body).as_deref() == Some(API_CODE_UNAUTHORIZED) => {}
            other => wrong.push(format!("wrong token {method}: {other:?}")),
        }
    }

    let own = running_agent(
        &daemon.operator,
        mocks.path(),
        "worker-a",
        AgentRole::Worker,
        Some("ws-a"),
    )
    .await;
    for (label, token, me) in [
        ("shared", daemon.agent.token.clone(), "worker-a"),
        ("own", own, "worker-a"),
        ("operator", daemon.operator.token.clone(), "worker-1"),
    ] {
        for (method, params) in rpc_rows(label, &state_id, me) {
            let answer = rpc(&daemon, &token, method, params).await;
            let for_agents = AGENT_METHODS.contains(&method);
            let needs_own = OWN_TOKEN_METHODS.contains(&method);
            if for_agents != (rpc_required_scope(method) == TokenScope::Agent) {
                wrong.push(format!("`rpc_required_scope` disagrees about {method}"));
            }
            if needs_own != rpc_needs_own_token(method) {
                wrong.push(format!("`rpc_needs_own_token` disagrees about {method}"));
            }
            let refused_with = |number: i32, code: &str| Some((number, Some(code.to_string())));
            let right = match rpc_error(&answer) {
                Err(_) => false,
                Ok(error) if label != "operator" && !for_agents => {
                    error == refused_with(RPC_ERROR_OPERATOR_REQUIRED, API_CODE_OPERATOR_REQUIRED)
                }
                Ok(error) if label == "shared" && needs_own => {
                    error
                        == refused_with(
                            RPC_ERROR_AGENT_TOKEN_REQUIRED,
                            API_CODE_AGENT_TOKEN_REQUIRED,
                        )
                }
                Ok(Some((number, _))) if method == "no.such.method" => number == METHOD_NOT_FOUND,
                Ok(Some((number, _))) => ![
                    RPC_ERROR_OPERATOR_REQUIRED,
                    RPC_ERROR_AGENT_TOKEN_REQUIRED,
                    RPC_ERROR_OTHER_AGENT,
                    METHOD_NOT_FOUND,
                    INVALID_PARAMS,
                ]
                .contains(&number),
                Ok(None) => method != "no.such.method",
            };
            if !right {
                wrong.push(format!("{label} {method}: {answer:?}"));
            }
        }
    }

    assert!(wrong.is_empty(), "{}\n{}", wrong.join("\n"), daemon.log());
}

async fn handoffs_of(daemon: &Daemon, agent: &str) -> u32 {
    let status: DaemonStatusResponse = daemon.get_json(ROUTE_STATUS).await;
    status
        .telemetry
        .iter()
        .find(|t| t.agent_id == agent)
        .unwrap_or_else(|| panic!("no telemetry of `{agent}` in {status:?}"))
        .handoff_count
}

/// `force` skips the approval of a supervised team, so only the operator may ask for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forced_handoff_is_the_operators() {
    let mocks = tempfile::tempdir().expect("mock dir");
    let repo = workspace_repo();
    blueprint(&repo, "watched", GovernanceMode::Supervised, "squad-mate");
    let daemon = Watched::start(&repo.root).await;
    let _: TeamUpResponse = daemon
        .post_json(
            ROUTE_TEAMS_UP,
            &json!({ "team_name": "watched", "dry_run": true }),
        )
        .await;
    let agent = running_agent(
        &daemon.operator,
        mocks.path(),
        "worker-1",
        AgentRole::Worker,
        None,
    )
    .await;
    let path = format!("{ROUTE_AGENTS}/worker-1/handoff");

    let forced = json!({ "summary": "skip the queue", "force": true });
    let (status, body) = send(&daemon, Some(&agent), "POST", &path, Some(&forced))
        .await
        .expect("forced handoff");
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        code_of(&body).as_deref(),
        Some(API_CODE_OPERATOR_REQUIRED),
        "{body}"
    );

    let params = json!({ "agent_id": "worker-1", "summary": "skip the queue", "force": true });
    let answer = rpc(&daemon, &agent, "agents.handoff", params).await;
    assert_eq!(
        rpc_error(&answer),
        Ok(Some((
            RPC_ERROR_OPERATOR_REQUIRED,
            Some(API_CODE_OPERATOR_REQUIRED.to_string())
        ))),
        "{answer:?}"
    );

    assert_eq!(
        handoffs_of(&daemon, "worker-1").await,
        0,
        "after the agent's forced handoffs were refused"
    );
    let pending: Vec<PendingApproval> = daemon.get_json(ROUTE_APPROVALS).await;
    assert!(pending.is_empty(), "{pending:?}");

    // Unforced, the agent is let through to the approval that supervision asks for.
    let unforced = json!({ "summary": "my context is full" });
    let (status, body) = send(&daemon, Some(&agent), "POST", &path, Some(&unforced))
        .await
        .expect("unforced handoff");
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        code_of(&body).as_deref(),
        Some("approval_required"),
        "{body}"
    );
    assert_eq!(handoffs_of(&daemon, "worker-1").await, 0);

    let operator = daemon.operator.token.clone();
    let (status, body) = send(&daemon, Some(&operator), "POST", &path, Some(&forced))
        .await
        .expect("operator's forced handoff");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(handoffs_of(&daemon, "worker-1").await, 1);
    daemon.stop();
}

/// Open `/ws` with one extra request header and prove that events arrive. Returns the subprotocol
/// the daemon selected.
async fn subscribes(daemon: &Daemon, name: header::HeaderName, value: String) -> Option<String> {
    let mut request = daemon
        .operator
        .ws_url()
        .into_client_request()
        .expect("ws url");
    request
        .headers_mut()
        .insert(name, HeaderValue::from_str(&value).expect("header"));
    let (mut socket, response) = tokio_tungstenite::connect_async(request)
        .await
        .unwrap_or_else(|e| panic!("connect /ws: {e}\n{}", daemon.log()));
    let selected = response
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .map(|value| value.to_str().expect("ascii").to_string());

    eprintln!("step: /ws connected, subprotocol {selected:?}");
    // The daemon subscribes before it answers: the first event sent must arrive.
    let message = BusSendRequest {
        channel: "#qa-ws".to_string(),
        body: "ping".to_string(),
        from_agent: Some("qa".to_string()),
        state_node_id: None,
        pinned: false,
    };
    let sent = daemon.post(ROUTE_BUS_SEND, &message).await;
    let status = sent.status();
    let body = sent.text().await.unwrap_or_default();
    assert_eq!(
        status,
        StatusCode::OK,
        "POST {ROUTE_BUS_SEND} while `/ws` listens: {body}"
    );
    // A running agent has events of its own, which may come first.
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = socket.next().await {
            let Message::Text(text) = frame.expect("ws frame") else {
                continue;
            };
            let event: DaemonEvent = serde_json::from_str(&text).expect("a daemon event");
            if let DaemonEvent::BusMessage { message } = &event {
                assert_eq!(message.body, "ping", "{event:?}");
                return;
            }
        }
        panic!("`/ws` closed\n{}", daemon.log());
    })
    .await
    .unwrap_or_else(|_| panic!("`/ws` lost the first message\n{}", daemon.log()));
    selected
}

/// The upgrade request as a plain HTTP request, so that a refusal can be read in full.
async fn refusal(daemon: &Daemon, query: &str, headers: &[(&str, String)]) -> (StatusCode, String) {
    let mut request = daemon
        .http
        .get(daemon.url(&format!("/ws{query}")))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    let tokens: Vec<&str> = headers.iter().map(|(name, _)| *name).collect();
    let response = request
        .send()
        .await
        .unwrap_or_else(|e| panic!("upgrade request with {tokens:?}: {e:?}"));
    let status = response.status();
    // An accepted upgrade has no body to wait for.
    let body = if status == StatusCode::SWITCHING_PROTOCOLS {
        String::new()
    } else {
        response
            .text()
            .await
            .unwrap_or_else(|e| panic!("body of the {status} refusal: {e:?}"))
    };
    eprintln!(
        "step: GET /ws, token in {tokens:?} -> {status} {}",
        shown(&body)
    );
    (status, body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_takes_the_operator_token_from_a_header_or_a_subprotocol_only() {
    let mocks = tempfile::tempdir().expect("mock dir");
    let repo = workspace_repo();
    let daemon = Watched::start(&repo.root).await;
    let operator = daemon.operator.token.clone();
    let agent = daemon.agent.token.clone();
    let own = running_agent(
        &daemon.operator,
        mocks.path(),
        "worker-1",
        AgentRole::Lead,
        None,
    )
    .await;

    let by_header = format!("Bearer {operator}");
    let selected = subscribes(&daemon, header::AUTHORIZATION, by_header).await;
    assert_eq!(selected, None, "no subprotocol was offered");

    let offered = ws_protocols_for(&operator);
    let selected = subscribes(&daemon, header::SEC_WEBSOCKET_PROTOCOL, offered.clone()).await;
    assert_eq!(selected.as_deref(), Some(WS_PROTOCOL));

    // The request used for the refusals below is one the daemon can accept.
    let (status, body) = refusal(&daemon, "", &[("Sec-WebSocket-Protocol", offered)]).await;
    assert_eq!(status, StatusCode::SWITCHING_PROTOCOLS, "{body}");

    for (what, header, token) in [
        ("agent header", "Authorization", &agent),
        ("agent subprotocol", "Sec-WebSocket-Protocol", &agent),
        ("own header", "Authorization", &own),
        ("own subprotocol", "Sec-WebSocket-Protocol", &own),
        ("wrong header", "Authorization", &WRONG_TOKEN.to_string()),
        (
            "wrong subprotocol",
            "Sec-WebSocket-Protocol",
            &WRONG_TOKEN.to_string(),
        ),
    ] {
        let value = if header == "Authorization" {
            format!("Bearer {token}")
        } else {
            ws_protocols_for(token)
        };
        let (status, body) = refusal(&daemon, "", &[(header, value)]).await;
        let expected = if *token == agent || *token == own {
            (StatusCode::FORBIDDEN, API_CODE_OPERATOR_REQUIRED)
        } else {
            (StatusCode::UNAUTHORIZED, API_CODE_UNAUTHORIZED)
        };
        assert_eq!(status, expected.0, "{what}: {body}");
        assert_eq!(
            code_of(&body).as_deref(),
            Some(expected.1),
            "{what}: {body}"
        );
    }

    for (what, token) in [("operator", &operator), ("agent", &agent), ("own", &own)] {
        let (status, body) = refusal(&daemon, &format!("?token={token}"), &[]).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "?token= with the {what} token: {body}"
        );
    }
    daemon.stop();
}

/// Git compresses its objects, so the search of the files cannot see into them: search every
/// commit, and then every object, the trees of checkpoints included. `marker` is in a promoted
/// file, to show that both searches find what is there.
fn assert_not_in_git(root: &Path, token: &str, marker: &str) {
    let checkpoints = run_git_ok(root, &["for-each-ref", NODES_REF_PREFIX]);
    assert!(!checkpoints.is_empty(), "no checkpoint refs");
    let commits = run_git_ok(root, &["rev-list", "--all", "--reflog"]);
    let grep = |needle: &str| {
        Command::new("git")
            .current_dir(root)
            .args(["grep", "-l", "-F", needle])
            .args(commits.lines())
            .output()
            .expect("git grep")
    };
    assert_eq!(grep(marker).status.code(), Some(0), "the marker");
    let found = grep(token);
    assert_eq!(
        found.status.code(),
        Some(1),
        "the operator token is in a commit:\n{}{}",
        String::from_utf8_lossy(&found.stdout),
        String::from_utf8_lossy(&found.stderr)
    );

    let objects = Command::new("git")
        .current_dir(root)
        .args(["cat-file", "--batch-all-objects", "--batch"])
        .output()
        .expect("git cat-file");
    assert!(objects.status.success(), "git cat-file");
    let holds = |needle: &str| {
        objects
            .stdout
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    };
    assert!(holds(marker), "the marker is in no object");
    assert!(!holds(token), "the operator token is in a Git object");
}

/// Every file under `dir` whose bytes contain `needle`.
fn files_containing(dir: &Path, needle: &str) -> Vec<String> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter(|entry| {
            fs::read(entry.path()).is_ok_and(|bytes| {
                bytes
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes())
            })
        })
        .map(|entry| entry.path().display().to_string())
        .collect()
}

fn operator_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("operator dir")
        .map(|entry| entry.expect("entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

async fn start_in(repo: &TestRepo, operator_dir: &Path) -> Watched {
    let envs: [(&str, &OsStr); 1] = [(ENV_OPERATOR_DIR, operator_dir.as_os_str())];
    Watched::start_with_env(&repo.root, &envs).await
}

fn pointer(daemon: &Daemon) -> std::path::PathBuf {
    daemon
        .agent
        .operator_lock
        .clone()
        .expect("daemon.json names the operator file")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_operator_token_is_outside_the_repository_while_rlyd_runs_and_gone_after() {
    let repo = workspace_repo();
    let dir = tempfile::tempdir().expect("operator dir");
    let daemon = start_in(&repo, dir.path()).await;
    let (agent, operator) = (daemon.agent.clone(), daemon.operator.clone());

    assert_ne!(agent.token, operator.token);
    for token in [&agent.token, &operator.token] {
        assert!(token.len() >= 32, "{} characters", token.len());
    }

    let file = pointer(&daemon);
    assert_eq!(
        fs::canonicalize(file.parent().expect("parent")).expect("canonicalize"),
        fs::canonicalize(dir.path()).expect("canonicalize"),
        "{}",
        file.display()
    );
    assert_eq!(
        file.file_name().and_then(OsStr::to_str),
        Some(operator_lock_file_name(agent.pid, agent.started_at_ms).as_str())
    );
    // The operator file is the same lock with the other token and no pointer.
    assert_eq!(
        operator,
        DaemonLockInfo {
            token: operator.token.clone(),
            operator_lock: None,
            ..agent.clone()
        }
    );
    #[cfg(unix)]
    {
        use rly_core::daemon_lock_path;
        use std::os::unix::fs::PermissionsExt;
        for path in [&file, &daemon_lock_path(&repo.root)] {
            let mode = fs::metadata(path).expect("metadata").permissions().mode();
            assert_eq!(mode & 0o077, 0, "{} is {mode:o}", path.display());
        }
    }

    // Use the daemon, then look for the operator token wherever it could have been written.
    spawn_dry_run(&daemon, "worker-1").await;
    run_rly_ok(&repo.root, &["checkpoint", "ws-a", "-m", "traffic"]);
    run_rly_ok(&repo.root, &["handoff", "worker-1", "--summary", "traffic"]);
    write_file_utf8(&ws_file(&repo.root, "FEATURE.md"), "QA-SEARCH-MARKER\n");
    ready_and_gate(&repo.root, "traffic to promote");
    run_rly_ok(&repo.root, &["promote"]);
    assert_not_in_git(&repo.root, &operator.token, "QA-SEARCH-MARKER");
    let found = files_containing(&repo.root, &operator.token);
    assert!(found.is_empty(), "the operator token is in {found:?}");
    assert!(!daemon.log().contains(&operator.token), "{}", daemon.log());
    assert!(
        !files_containing(&repo.root, &agent.token).is_empty(),
        "the search does not find the agent token in daemon.json"
    );

    daemon.stop();
    assert!(!file.exists(), "{} survived shutdown", file.display());
    assert_eq!(operator_files(dir.path()), Vec::<String>::new());
}

/// The folder is shared by every repository of the user.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_daemons_operator_file_is_reaped_and_a_live_ones_is_not() {
    let dir = tempfile::tempdir().expect("operator dir");
    let (first_repo, second_repo) = (workspace_repo(), workspace_repo());

    let live = start_in(&first_repo, dir.path()).await;
    let live_file = pointer(&live);
    let doomed = start_in(&second_repo, dir.path()).await;
    let stale_file = pointer(&doomed);
    assert!(
        live_file.exists(),
        "a second daemon removed a live one's file"
    );
    doomed.kill();
    assert!(
        stale_file.exists(),
        "a killed daemon cannot remove its file"
    );

    let next = start_in(&second_repo, dir.path()).await;
    assert!(
        !stale_file.exists(),
        "the dead daemon's operator file is still there: {:?}",
        operator_files(dir.path())
    );
    assert!(live_file.exists());
    next.stop();
    assert!(
        live_file.exists(),
        "a shutdown removed another daemon's file"
    );
    live.stop();
    assert_eq!(operator_files(dir.path()), Vec::<String>::new());
}

async fn stop_as_operator(daemon: &Daemon, agent: &str) {
    let path = format!("{ROUTE_AGENTS}/{agent}/stop");
    let (status, body) = post_as(daemon, &daemon.operator.token, &path, &json!({})).await;
    assert_eq!(status, StatusCode::OK, "operator, POST {path}: {body}");
}

/// POST `body` with `token`.
async fn post_as(daemon: &Daemon, token: &str, path: &str, body: &Value) -> (StatusCode, String) {
    send(daemon, Some(token), "POST", path, Some(body))
        .await
        .unwrap_or_else(|e| panic!("POST {path}: {e}\n{}", daemon.log()))
}

fn assert_operator_only(what: &str, (status, body): &(StatusCode, String)) {
    assert_eq!(*status, StatusCode::FORBIDDEN, "{what}: {body}");
    assert_eq!(
        code_of(body).as_deref(),
        Some(API_CODE_OPERATOR_REQUIRED),
        "{what}: {body}"
    );
}

fn assert_not_refused(what: &str, (status, body): &(StatusCode, String)) {
    assert!(
        !refused_for_scope(*status, body) && !unreadable_body(*status),
        "{what}: {status} {body}"
    );
}

async fn assert_rpc_operator_only(daemon: &Daemon, token: &str, method: &str, params: Value) {
    let answer = rpc(daemon, token, method, params).await;
    assert_eq!(
        rpc_error(&answer),
        Ok(Some((
            RPC_ERROR_OPERATOR_REQUIRED,
            Some(API_CODE_OPERATOR_REQUIRED.to_string())
        ))),
        "{method}: {answer:?}"
    );
}

async fn agent_ids(daemon: &Daemon) -> Vec<String> {
    let agents: Vec<RuntimeAgentInfo> = daemon.get_json(ROUTE_AGENTS).await;
    agents.into_iter().map(|a| a.agent_id).collect()
}

async fn team_up(daemon: &Daemon, team: &str) {
    let _: TeamUpResponse = daemon
        .post_json(
            ROUTE_TEAMS_UP,
            &json!({ "team_name": team, "dry_run": true }),
        )
        .await;
}

/// A message with no sender is stored as the operator's, so an agent has to name itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_cannot_post_as_the_operator() {
    let mocks = tempfile::tempdir().expect("mock dir");
    let repo = workspace_repo();
    let daemon = Watched::start(&repo.root).await;
    let agent = running_agent(
        &daemon.operator,
        mocks.path(),
        "worker-1",
        AgentRole::Worker,
        None,
    )
    .await;
    let operator = daemon.operator.token.clone();

    for from in [
        None,
        Some("operator"),
        Some(" Operator "),
        Some("self-heal"),
        Some("Soft-Lease"),
        Some("SHADOW-GATE"),
        Some("[operator]"),
        Some("operator\u{200b}"),
        Some("worker-1\nworker-2"),
    ] {
        let message = |text: &str| {
            let mut body = json!({ "channel": "#qa", "body": format!("{text} {from:?}") });
            if let Some(from) = from {
                body["from_agent"] = json!(from);
            }
            body
        };
        let refused = post_as(&daemon, &agent, ROUTE_BUS_SEND, &message("forged")).await;
        assert_operator_only(&format!("bus/send from {from:?}"), &refused);
        assert_rpc_operator_only(&daemon, &agent, "bus.send", message("forged over rpc")).await;

        let (status, body) = post_as(&daemon, &operator, ROUTE_BUS_SEND, &message("real")).await;
        assert_eq!(status, StatusCode::OK, "operator from {from:?}: {body}");
        let answer = rpc(&daemon, &operator, "bus.send", message("real over rpc")).await;
        assert_eq!(rpc_error(&answer), Ok(None), "{answer:?}");
    }

    let stored: Vec<AgentMessage> = daemon.get_json(ROUTE_BUS_MESSAGES).await;
    assert!(
        stored.iter().all(|m| !m.body.starts_with("forged")),
        "{stored:?}"
    );
    daemon.stop();
}

/// The CLI allowlist looks at a name. These decide what really runs under it, or in whose place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_cannot_choose_the_program_that_team_control_runs() {
    // The stub `claude` is for a daemon that lets one of these through.
    let mocks = tempfile::tempdir().expect("mock dir");
    let stub = StubCli::new();
    let (repo, daemon, _) = seeded_with_env(&[("PATH", stub.path.as_os_str())]).await;
    stop_as_operator(&daemon, "victim-stop").await;

    // The Lead that asks.
    let lead = running_agent(
        &daemon.operator,
        mocks.path(),
        "lead",
        AgentRole::Lead,
        None,
    )
    .await;

    let program = repo.root.join("no-such-cli").display().to_string();
    let spawn = |name: &str, extra: Value| {
        let mut spawn = json!({ "name": name, "cli": "claude" });
        for (key, value) in extra.as_object().expect("fields") {
            spawn[key] = value.clone();
        }
        json!({ "caller_agent_id": "lead", "caller_role": AgentRole::Lead,
                "action": "spawn", "spawn": spawn })
    };
    let escalate = |target: &str, compute: Value| {
        json!({ "caller_agent_id": "lead", "caller_role": AgentRole::Lead,
                "action": "escalate", "target_agent_id": target, "compute": compute })
    };
    let opus = json!({ "cli": "claude", "model": "opus" });
    // (case, what the refusal names, request). The reason is checked: a dry run is refused too,
    // and must not hide that the other check is gone.
    let cases = [
        (
            "spawn with cli_binary_override",
            "`cli_binary_override`",
            spawn(
                "own-program",
                json!({ "dry_run": true, "cli_binary_override": program }),
            ),
        ),
        (
            "spawn with env",
            "`env` of a new agent",
            spawn(
                "own-env",
                json!({ "dry_run": true, "env": { "PATH": program } }),
            ),
        ),
        (
            "spawn that drops the permission rules",
            "`extra_args`",
            spawn(
                "own-unconfined",
                json!({ "dry_run": true, "extra_args": ["--dangerously-skip-permissions"] }),
            ),
        ),
        (
            "spawn with its own MCP servers",
            "`extra_args`",
            spawn(
                "own-mcp",
                json!({ "dry_run": true, "extra_args": ["--mcp-config", program] }),
            ),
        ),
        (
            "spawn with more than a permission mode",
            "`extra_args`",
            spawn(
                "own-more",
                json!({ "dry_run": true, "extra_args":
                        ["--permission-mode", "acceptEdits", "--dangerously-skip-permissions"] }),
            ),
        ),
        (
            "spawn in a terminal",
            "interactive terminal",
            spawn(
                "own-pty",
                json!({ "dry_run": true, "mode": "interactive_pty" }),
            ),
        ),
        (
            "spawn of a lead",
            "with the role",
            spawn(
                "own-lead",
                json!({ "dry_run": true, "role": AgentRole::Lead }),
            ),
        ),
        (
            "spawn of a verifier",
            "with the role",
            spawn(
                "own-verifier",
                json!({ "dry_run": true, "role": AgentRole::Verifier }),
            ),
        ),
        (
            "spawn as a dry run",
            "`dry_run`",
            spawn("own-dry", json!({ "dry_run": true })),
        ),
        (
            "escalate with cli_binary_override",
            "`cli_binary_override`",
            escalate(
                "worker-1",
                json!({ "cli": "claude", "model": "opus", "cli_binary_override": program }),
            ),
        ),
        (
            "escalate a stopped agent",
            "not running",
            escalate("victim-stop", opus.clone()),
        ),
        (
            "escalate an unknown name",
            "not running",
            escalate("nobody-here", opus.clone()),
        ),
        // Last: the operator's copies of these put new agents where `worker-1` is.
        (
            "spawn in the place of a running agent",
            "which is running",
            spawn("worker-1", json!({})),
        ),
        (
            "spawn under a running agent's name in another case",
            "which is running",
            spawn("Worker-1", json!({})),
        ),
    ];

    for (what, reason, body) in &cases {
        let answer = post_as(&daemon, &lead, ROUTE_TEAM_CONTROL, body).await;
        assert_operator_only(what, &answer);
        assert!(answer.1.contains(reason), "{what}: {}", answer.1);
    }
    let ids = agent_ids(&daemon).await;
    assert!(
        !ids.iter().any(|id| id.starts_with("own-")),
        "an agent was spawned: {ids:?}"
    );
    for agent in ["worker-1", "victim-stop"] {
        assert_eq!(
            handoffs_of(&daemon, agent).await,
            0,
            "`{agent}` after the refused requests"
        );
    }
    let pending: Vec<PendingApproval> = daemon.get_json(ROUTE_APPROVALS).await;
    assert!(pending.is_empty(), "{pending:?}");

    for (what, _, body) in &cases {
        let answer = post_as(&daemon, &daemon.operator.token, ROUTE_TEAM_CONTROL, body).await;
        assert_not_refused(what, &answer);
    }
    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_cannot_fork_onto_a_cli_off_the_allowlist() {
    let mocks = tempfile::tempdir().expect("mock dir");
    let repo = workspace_repo();
    run_rly_ok(&repo.root, &["checkpoint", "ws-a", "-m", "seed"]);
    let daemon = Watched::start(&repo.root).await;
    let own = running_agent(
        &daemon.operator,
        mocks.path(),
        "worker-a",
        AgentRole::Worker,
        Some("ws-a"),
    )
    .await;
    let fork = |name: &str| {
        json!({ "workspace": "ws-a", "new_name": name,
                "compute": { "cli": "not-an-agent-cli", "model": "x", "effort": "low" } })
    };

    let answer = post_as(&daemon, &own, ROUTE_FORK, &fork("agent-fork")).await;
    assert_operator_only("fork onto another CLI", &answer);
    assert!(!repo.root.join(".relay/workspaces/agent-fork").exists());

    // A fork names the agent that the gate then prompts with what its checks print.
    spawn_dry_run(&daemon, "worker-1").await;
    let for_another =
        |name: &str| json!({ "workspace": "ws-a", "new_name": name, "agent_id": "worker-1" });
    let answer = post_as(&daemon, &own, ROUTE_FORK, &for_another("agent-fork-2")).await;
    assert_operator_only("fork for another agent", &answer);
    assert!(!repo.root.join(".relay/workspaces/agent-fork-2").exists());
    let named_like_it = json!({ "workspace": "ws-a", "new_name": "worker-1" });
    let answer = post_as(&daemon, &own, ROUTE_FORK, &named_like_it).await;
    assert_operator_only("fork named like an agent", &answer);
    let answer = post_as(
        &daemon,
        &daemon.operator.token,
        ROUTE_FORK,
        &for_another("operator-fork-2"),
    )
    .await;
    assert_not_refused("fork for another agent", &answer);

    let answer = post_as(
        &daemon,
        &daemon.operator.token,
        ROUTE_FORK,
        &fork("operator-fork"),
    )
    .await;
    assert_not_refused("fork onto another CLI", &answer);
    daemon.stop();
}

/// A handoff of an agent that is not running starts a program for it: a spawn without approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_handoff_does_not_start_a_program() {
    let mocks = tempfile::tempdir().expect("mock dir");
    let (repo, daemon, _) = seeded().await;
    // A Lead, which may ask for the handoff of others, so that only "not running" refuses it.
    let agent = running_agent(
        &daemon.operator,
        mocks.path(),
        "lead",
        AgentRole::Lead,
        None,
    )
    .await;
    let operator = daemon.operator.token.clone();
    let body = json!({ "summary": "wake up", "force": false });

    // A stopped agent. It was a dry run, so is whatever a handoff would start.
    stop_as_operator(&daemon, "victim-stop").await;
    let path = format!("{ROUTE_AGENTS}/victim-stop/handoff");
    let answer = post_as(&daemon, &agent, &path, &body).await;
    assert_operator_only("handoff of a stopped agent", &answer);
    let params = json!({ "agent_id": "victim-stop", "summary": "wake up", "force": false });
    assert_rpc_operator_only(&daemon, &agent, "agents.handoff", params).await;
    assert_eq!(handoffs_of(&daemon, "victim-stop").await, 0);
    let info: RuntimeAgentInfo = daemon
        .get_json(&format!("{ROUTE_AGENTS}/victim-stop"))
        .await;
    assert_eq!(
        info.status,
        AgentStatus::Stopped,
        "the refused handoffs: {info:?}"
    );
    let answer = post_as(&daemon, &operator, &path, &body).await;
    assert_not_refused("operator, handoff of a stopped agent", &answer);

    // A name the daemon has never seen.
    let unknown = format!("{ROUTE_AGENTS}/nobody-here/handoff");
    let answer = post_as(&daemon, &agent, &unknown, &body).await;
    assert_operator_only("handoff of an unknown name", &answer);
    let params = json!({ "agent_id": "nobody-here", "summary": "wake up", "force": false });
    assert_rpc_operator_only(&daemon, &agent, "agents.handoff", params).await;
    let answer = post_as(&daemon, &operator, &unknown, &body).await;
    assert_eq!(answer.0, StatusCode::NOT_FOUND, "{answer:?}");

    // A name with a workspace and no agent: `worker-a` owns `ws-a`. Supervised, so that a daemon
    // that lets this through asks for an approval and still starts nothing.
    blueprint(
        &repo,
        "watched",
        GovernanceMode::Supervised,
        "watched-worker",
    );
    team_up(&daemon, "watched").await;
    let path = format!("{ROUTE_AGENTS}/worker-a/handoff");
    let answer = post_as(&daemon, &agent, &path, &body).await;
    assert_operator_only("handoff of a name with no agent", &answer);
    let params = json!({ "agent_id": "worker-a", "summary": "wake up", "force": false });
    assert_rpc_operator_only(&daemon, &agent, "agents.handoff", params).await;
    let pending: Vec<PendingApproval> = daemon.get_json(ROUTE_APPROVALS).await;
    assert!(pending.is_empty(), "{pending:?}");
    let ids = agent_ids(&daemon).await;
    assert!(
        !ids.contains(&"worker-a".to_string()),
        "the refused handoff made an agent: {ids:?}"
    );
    let answer = post_as(&daemon, &operator, &path, &body).await;
    assert_not_refused("operator, handoff of a name with no agent", &answer);
    daemon.stop();
}

/// A sync writes into the workspace: an agent asks for its own, a Lead for any. Over `/rpc` it is
/// the operator's, as a rewind is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_syncs_its_own_workspace_and_a_lead_any() {
    let mocks = tempfile::tempdir().expect("mock dir");
    // `worker-1` is a dry run with a workspace of its own, which is the other one here.
    let (_repo, daemon, _) = seeded().await;
    let worker = running_agent(
        &daemon.operator,
        mocks.path(),
        "worker-a",
        AgentRole::Worker,
        Some("ws-a"),
    )
    .await;
    let lead = running_agent(
        &daemon.operator,
        mocks.path(),
        "lead",
        AgentRole::Lead,
        None,
    )
    .await;
    let operator = daemon.operator.token.clone();
    let sync = |workspace: &str| json!({ "workspace": workspace });

    let answer = post_as(&daemon, &worker, ROUTE_WORKSPACES_SYNC, &sync("worker-1")).await;
    assert_eq!(answer.0, StatusCode::FORBIDDEN, "another's: {answer:?}");
    assert_eq!(
        code_of(&answer.1).as_deref(),
        Some(API_CODE_OTHER_AGENT),
        "another's: {answer:?}"
    );
    let shared = daemon.agent.token.clone();
    let answer = post_as(&daemon, &shared, ROUTE_WORKSPACES_SYNC, &sync("ws-a")).await;
    assert_eq!(answer.0, StatusCode::FORBIDDEN, "shared: {answer:?}");
    assert_eq!(
        code_of(&answer.1).as_deref(),
        Some(API_CODE_AGENT_TOKEN_REQUIRED),
        "shared: {answer:?}"
    );

    for (what, token, workspace) in [
        ("its own", &worker, "ws-a"),
        ("a Lead, another's", &lead, "ws-a"),
        ("the operator", &operator, "worker-1"),
    ] {
        let (status, body) = post_as(&daemon, token, ROUTE_WORKSPACES_SYNC, &sync(workspace)).await;
        assert_eq!(status, StatusCode::OK, "{what}: {body}");
    }

    for token in [&worker, &lead] {
        assert_rpc_operator_only(&daemon, token, "workspaces.sync", sync("ws-a")).await;
    }
    let answer = rpc(&daemon, &operator, "workspaces.sync", sync("ws-a")).await;
    assert_eq!(rpc_error(&answer), Ok(None), "{answer:?}");
    daemon.stop();
}

/// The agent token changes who may override what, not how a team is governed. An agent's spawn
/// cannot be a dry run, so where no approval is asked for it starts a program: the stub.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_team_control_needs_approval_only_under_supervision() {
    let mocks = tempfile::tempdir().expect("mock dir");
    let stub = StubCli::new();
    let (repo, daemon, _) = seeded_with_env(&[("PATH", stub.path.as_os_str())]).await;
    let agent = running_agent(
        &daemon.operator,
        mocks.path(),
        "lead",
        AgentRole::Lead,
        None,
    )
    .await;
    // With the arguments of a permission mode, which an agent may ask for.
    let spawn = |name: &str| {
        json!({ "caller_agent_id": "lead", "caller_role": AgentRole::Lead, "action": "spawn",
                "spawn": { "name": name, "cli": "claude",
                           "extra_args": ["--permission-mode", "acceptEdits"] } })
    };
    let control = |body: Value| {
        let (daemon, agent) = (&daemon, agent.clone());
        async move {
            let (status, text) = post_as(daemon, &agent, ROUTE_TEAM_CONTROL, &body).await;
            assert_eq!(status, StatusCode::OK, "{body}: {text}");
            serde_json::from_str::<TeamControlResponse>(&text).expect("team control response")
        }
    };

    team_up(&daemon, "squad").await; // autonomous
    let spawned = control(spawn("auto-helper")).await;
    assert_eq!(spawned.status, "spawned", "{spawned:?}");
    assert!(spawned.pending_approval.is_none(), "{spawned:?}");
    let ids = agent_ids(&daemon).await;
    assert!(
        ids.contains(&"auto-helper".to_string()),
        "after {spawned:?}: {ids:?}"
    );
    stub.wait_for_start().await;
    let escalated = control(json!({
        "caller_agent_id": "lead", "caller_role": AgentRole::Lead, "action": "escalate",
        "target_agent_id": "worker-1", "compute": { "cli": "claude", "model": "opus" } }))
    .await;
    assert_eq!(escalated.status, "escalated", "{escalated:?}");

    blueprint(
        &repo,
        "watched",
        GovernanceMode::Supervised,
        "watched-worker",
    );
    team_up(&daemon, "watched").await;
    let held = control(spawn("held-helper")).await;
    assert_eq!(held.status, "approval_required", "{held:?}");
    let approval = held.pending_approval.expect("a pending approval");
    let pending: Vec<PendingApproval> = daemon.get_json(ROUTE_APPROVALS).await;
    assert!(pending.iter().any(|p| p.id == approval.id), "{pending:?}");
    let ids = agent_ids(&daemon).await;
    assert!(
        !ids.contains(&"held-helper".to_string()),
        "a held spawn made an agent: {ids:?}"
    );
    daemon.stop();
}

/// The gate prompts the agent of a checkpoint and a promote's commit names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_checkpoint_cannot_name_another_agent() {
    let mocks = tempfile::tempdir().expect("mock dir");
    let repo = workspace_repo();
    let daemon = Watched::start(&repo.root).await;
    let own = running_agent(
        &daemon.operator,
        mocks.path(),
        "worker-1",
        AgentRole::Worker,
        None,
    )
    .await;
    let checkpoint = |workspace: &str, name: Option<&str>| {
        let mut body = json!({ "workspace": workspace, "summary": "named" });
        if let Some(name) = name {
            body["agent_id"] = json!(name);
        }
        body
    };

    let before = list_state_nodes(&repo.root).len();
    for (what, workspace, name) in [
        ("another's workspace", "ws-a", Some("worker-1")),
        ("another's workspace and name", "ws-a", Some("worker-a")),
        ("another's name", "worker-1", Some("worker-a")),
    ] {
        let body = checkpoint(workspace, name);
        let (status, text) = post_as(&daemon, &own, ROUTE_CHECKPOINTS, &body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{what}: {text}");
        assert_eq!(
            code_of(&text).as_deref(),
            Some(API_CODE_OTHER_AGENT),
            "{what}: {text}"
        );
    }
    let nodes = list_state_nodes(&repo.root);
    assert_eq!(
        nodes.len(),
        before,
        "a refused checkpoint was recorded: {nodes:?}"
    );

    for (what, token, workspace, name, expected) in [
        ("its own", &own, "worker-1", Some("worker-1"), "worker-1"),
        ("its own, unnamed", &own, "worker-1", None, "worker-1"),
        (
            "the operator's",
            &daemon.operator.token,
            "ws-a",
            Some("worker-1"),
            "worker-1",
        ),
    ] {
        let body = checkpoint(workspace, name);
        let (status, text) = post_as(&daemon, token, ROUTE_CHECKPOINTS, &body).await;
        assert_eq!(status, StatusCode::OK, "{what}: {text}");
        let answer: CheckpointApiResponse = serde_json::from_str(&text).expect("checkpoint");
        assert_eq!(answer.node.agent_id, expected, "{what}: {text}");
    }
    daemon.stop();
}
