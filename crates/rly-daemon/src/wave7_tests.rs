//! Wave 7 daemon tests: one token per agent, and what it opens; the approval for an agent that would
//! be less confined; the permission mode after a compute switch; starts without their client; gate
//! runs that end in an error.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use reqwest::StatusCode;
use rly_core::{
    save_team_blueprint, shadow_dir, AdapterMode, AgentRole, AgentStatus, ApiErrorBody,
    ApprovalKind, Caller, DaemonStatusResponse, GovernanceMode, SelfHealPhase, SpawnAgentRequest,
    StreamEvent, TeamAgentSpec, TeamBlueprint, TeamMeta, TeamUpRequest, VerificationState,
    API_CODE_AGENT_TOKEN_REQUIRED, API_CODE_OTHER_AGENT, API_CODE_UNAUTHORIZED, ROUTE_AGENTS,
    ROUTE_AGENTS_SPAWN, ROUTE_BUS_SEND, ROUTE_CHECKPOINTS, ROUTE_DASHBOARD, ROUTE_FORK,
    ROUTE_GATE_HEAL, ROUTE_GATE_RUN, ROUTE_GATE_STATUS, ROUTE_HOOK_PRE_EDIT, ROUTE_LEASES_RELEASE,
    ROUTE_LEASES_TOUCH, ROUTE_REWIND, ROUTE_STATUS, ROUTE_TEAMS_UP, ROUTE_TEAM_CONTROL,
    RPC_AGENTS_HANDOFF, RPC_BUS_SEND, RPC_GATE_STATUS, RPC_LEASES_RELEASE, RPC_LEASES_TOUCH,
};
use serde_json::{json, Value};
use tempfile::TempDir;

use crate::selfheal::RetryDelays;
use crate::slice3_tests::{
    eventually, gate_config, no_watcher, Fixture, SESSION, SESSION_TS_EDITED,
};
use crate::start_daemon;
use crate::state::AgentPolicyRecord;
use crate::tests::{init_test_git_repo, test_config};
use crate::wave5_control_tests::build_cli;
use crate::wave5_tests::{member, report};
use crate::wave6_tests::{assert_refused, control, own, rpc_refusal, worker, OPERATOR, SHARED};

impl Fixture {
    /// The status and the code that `token` gets for a read that every token opens.
    async fn opens(&self, token: &str) -> (StatusCode, String) {
        self.call_as(Some(token), "GET", ROUTE_STATUS, &Value::Null)
            .await
    }

    /// `caller` gets the answer `other_agent` for `body`, in a text that names all of `named`.
    pub(crate) async fn assert_other_agent(
        &self,
        caller: &Caller,
        route: &str,
        body: &Value,
        named: &[&str],
    ) {
        let token = self.token(caller);
        let (status, text) = self.text_as(Some(&token), "POST", route, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{route}: {text}");
        let error: ApiErrorBody = serde_json::from_str(&text).expect("error body");
        assert_eq!(error.code.as_deref(), Some(API_CODE_OTHER_AGENT), "{route}");
        for name in named {
            assert!(error.error.contains(&format!("`{name}`")), "{text}");
        }
    }

    pub(crate) fn team(&self, name: &str, agents: Vec<TeamAgentSpec>) -> TeamUpRequest {
        team_in(self.repo.path(), name, agents)
    }

    /// The process of `agent` ends on its own.
    async fn end_process(&self, agent: &str) {
        let mut agents = self.mock.agents.write().await;
        let agent = agents.get_mut(agent).expect("agent");
        (agent.status, agent.pid) = (AgentStatus::Stopped, None);
    }
}

/// Saves the blueprint of an autonomous team. The request to start it.
fn team_in(repo: &Path, name: &str, agents: Vec<TeamAgentSpec>) -> TeamUpRequest {
    let team = TeamMeta {
        name: name.to_string(),
        description: String::new(),
        mode: GovernanceMode::Autonomous,
    };
    let blueprint = TeamBlueprint { team, agents };
    save_team_blueprint(repo, name, &blueprint).expect("save blueprint");
    TeamUpRequest {
        team_name: name.to_string(),
        initial_objective: None,
        cli_binary_overrides: Default::default(),
        dry_run: false,
    }
}

fn unknown_token() -> (StatusCode, String) {
    let code = API_CODE_UNAUTHORIZED.to_string();
    (StatusCode::UNAUTHORIZED, code)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_agent_is_started_with_a_token_of_its_own() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("by-operator").await;
    let team = fx.team("two", vec![member("in-team", "claude", None)]);
    fx.state.team_up(team).await.expect("team up");
    fx.spawn_lead("lead-1", "claude").await;
    let lead = &own("lead-1");
    let spawn = |name: &str| control("spawn", None, json!(worker(name)), Value::Null);
    let answer = fx
        .post_as(lead, ROUTE_TEAM_CONTROL, &spawn("by-lead"))
        .await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    *fx.state.governance_mode.write().await = GovernanceMode::Supervised;
    let answer = fx
        .post_as(lead, ROUTE_TEAM_CONTROL, &spawn("approved"))
        .await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    assert_eq!(fx.state.agent_token("approved"), None, "not started yet");
    let approval = fx.state.list_approvals().await.remove(0);
    let resolved = fx.state.resolve_approval(&approval.id, true).await;
    resolved.expect("approved");

    let spawned = fx.mock.spawned.read().await.clone();
    let names: Vec<&str> = spawned.iter().map(|s| s.agent_id.as_str()).collect();
    let expected = ["by-operator", "in-team", "lead-1", "by-lead", "approved"];
    assert_eq!(names, expected);
    let file = fx.handle.lock_info().operator_lock.clone().expect("path");
    let mut tokens = vec![fx.token(SHARED), fx.token(OPERATOR)];
    for config in &spawned {
        let token = config.agent_token.as_ref().expect("a token").expose();
        assert_eq!(token.len(), 64);
        let known = fx.state.agent_token(&config.agent_id);
        assert_eq!(known.as_deref(), Some(token), "{}", config.agent_id);
        assert_eq!(fx.opens(token).await.0, StatusCode::OK);
        assert_eq!(config.operator_dir.as_deref(), file.parent());
        tokens.push(token.to_string());
    }
    tokens.sort();
    tokens.dedup();
    assert_eq!(tokens.len(), 2 + spawned.len(), "all different");
    assert_eq!(fx.state.agent_token("nobody"), None);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_keeps_its_token_until_it_ends() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    let first = fx.token(&own("worker-1"));
    let route = |action: &str| format!("{ROUTE_AGENTS}/worker-1/{action}");
    let compute = json!({ "cli": "agy", "model": "m" });

    for (action, body) in [("handoff", json!({})), ("compute", compute)] {
        let answer = fx.post_as(OPERATOR, &route(action), &body).await;
        assert_eq!(answer.0, StatusCode::OK, "{action}: {answer:?}");
        assert_eq!(fx.token(&own("worker-1")), first, "{action}");
    }
    let given = fx.mock.respawned.read().await.clone();
    let folder = fx.handle.lock_info().operator_lock.clone().expect("path");
    assert_eq!(given.len(), 2);
    for successor in &given {
        let token = successor.agent_token.as_ref().expect("a token");
        assert_eq!(token.expose(), first);
        assert_eq!(successor.operator_dir.as_deref(), folder.parent());
    }

    // The end of a process that has been replaced is not the end of the agent.
    let exited = StreamEvent::Exited { exit_code: Some(0) };
    fx.stream("worker-1", [exited.clone()]).await;
    assert_eq!(fx.opens(&first).await.0, StatusCode::OK);

    // Stopped, and started again under the same name.
    fx.state.stop_agent("worker-1").await.expect("stop");
    assert_eq!(fx.state.agent_token("worker-1"), None);
    assert_eq!(fx.opens(&first).await, unknown_token());
    fx.spawn("worker-1").await;
    let second = fx.token(&own("worker-1"));
    assert_ne!(first, second);
    assert_eq!(fx.opens(&first).await, unknown_token());
    assert_eq!(fx.opens(&second).await.0, StatusCode::OK);

    // Its process ends.
    fx.end_process("worker-1").await;
    fx.mock.emit_stream("worker-1", exited);
    eventually("the token to be forgotten", || async {
        fx.state.agent_token("worker-1").is_none().then_some(())
    })
    .await;
    assert_eq!(fx.opens(&second).await, unknown_token());

    // Nobody tells that it has ended.
    fx.spawn("worker-1").await;
    let third = fx.token(&own("worker-1"));
    fx.end_process("worker-1").await;
    assert_eq!(fx.opens(&third).await, unknown_token());
    assert_eq!(fx.state.agent_token("worker-1"), None);

    // The operator hands off an agent that has none: its new process gets one that is known.
    let answer = fx.post_as(OPERATOR, &route("handoff"), &json!({})).await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    let fourth = fx.token(&own("worker-1"));
    assert_ne!(fourth, third);
    let given = fx.mock.respawned.read().await.last().cloned();
    let given = given.expect("handoff").agent_token.expect("a token");
    assert_eq!(given.expose(), fourth);

    // A handoff that leaves no process.
    *fx.mock.handoff_error.write().await = Some("`agy` is not installed".to_string());
    let answer = fx.post_as(OPERATOR, &route("handoff"), &json!({})).await;
    assert_eq!(answer.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fx.state.agent_token("worker-1"), None);
    assert_eq!(fx.opens(&fourth).await, unknown_token());
    fx.stop().await;
}

/// Relay does not read the output of a terminal, so nothing reports its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_token_of_an_agent_in_a_terminal_ends_with_its_process() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    let token = fx.token(&own("worker-1"));
    let mock = &fx.mock;
    let runs_in_terminal_as = |pid: u32| async move {
        let mut agents = mock.agents.write().await;
        let agent = agents.get_mut("worker-1").expect("agent");
        (agent.mode, agent.pid) = (AdapterMode::InteractivePty, Some(pid));
    };
    // This process, and none.
    runs_in_terminal_as(std::process::id()).await;
    assert_eq!(fx.opens(&token).await.0, StatusCode::OK);
    runs_in_terminal_as(999_999_999).await;
    assert_eq!(fx.opens(&token).await, unknown_token());
    assert_eq!(fx.handle.agent_token("worker-1"), None);
    fx.stop().await;
}

/// Everything that an agent does under its own name, in another one's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_acts_under_its_own_name_and_in_its_own_workspace() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;
    let agent = &own("worker-1");
    fx.write("worker-2", SESSION, SESSION_TS_EDITED);
    assert!(!fx.touch("worker-2", SESSION).await.leases.is_empty());
    let node = fx.checkpoint("worker-2", false);

    let message = |from: &str| json!({ "channel": "#talk", "body": "hi", "from_agent": from, "pinned": false });
    let checkpoint =
        |workspace: &str| json!({ "workspace": workspace, "summary": "s", "ready_for_gate": true });
    let rewind =
        |workspace: &str, state: &str| json!({ "workspace": workspace, "state_id": state });
    let touch = |workspace: &str| json!({ "workspace": workspace, "file_path": SESSION });
    let release = |workspace: &str| json!({ "workspace": workspace });
    let handoff = format!("{ROUTE_AGENTS}/worker-2/handoff");
    let before = fx.workspace("worker-2").head_state_id;
    let calls = [
        (ROUTE_BUS_SEND, message("worker-2")),
        (ROUTE_CHECKPOINTS, checkpoint("worker-2")),
        (ROUTE_REWIND, rewind("worker-2", &node.id)),
        (ROUTE_LEASES_TOUCH, touch("worker-2")),
        (ROUTE_LEASES_RELEASE, release("worker-2")),
        (handoff.as_str(), json!({})),
    ];
    for (route, body) in &calls {
        let both = ["worker-1", "worker-2"];
        fx.assert_other_agent(agent, route, body, &both).await;
        let answer = fx.post_as(SHARED, route, body).await;
        let refused = (StatusCode::FORBIDDEN, API_CODE_AGENT_TOKEN_REQUIRED);
        assert_eq!((answer.0, answer.1.as_str()), refused, "{route}");
    }
    let by_id = json!({ "agent_id": "worker-2" });
    for (method, params) in [
        (RPC_BUS_SEND, message("worker-2")),
        (RPC_LEASES_TOUCH, touch("worker-2")),
        (RPC_LEASES_RELEASE, release("worker-2")),
        (RPC_AGENTS_HANDOFF, by_id),
    ] {
        let answer = fx.rpc_as(agent, method, params.clone()).await;
        assert_eq!(rpc_refusal(&answer), Some(API_CODE_OTHER_AGENT), "{method}");
        let answer = fx.rpc_as(SHARED, method, params).await;
        let refused = Some(API_CODE_AGENT_TOKEN_REQUIRED);
        assert_eq!(rpc_refusal(&answer), refused, "{method}");
    }
    assert!(fx.messages("#talk").is_empty());
    assert_eq!(fx.workspace("worker-2").head_state_id, before);
    assert!(!fx.leases_of("worker-2").is_empty());
    assert_eq!(fx.handoff_count().await, 0);

    // The same under its own.
    let own_node = fx.checkpoint("worker-1", false);
    let own_handoff = format!("{ROUTE_AGENTS}/worker-1/handoff");
    for (route, body) in [
        (ROUTE_BUS_SEND, message("worker-1")),
        (ROUTE_CHECKPOINTS, checkpoint("worker-1")),
        (ROUTE_REWIND, rewind("worker-1", &own_node.id)),
        (ROUTE_LEASES_TOUCH, touch("worker-1")),
        (ROUTE_LEASES_RELEASE, release("worker-1")),
        (own_handoff.as_str(), json!({})),
        // Its own workspace only: `wave8_tests` has the fork of another one (6.15 a).
        (
            ROUTE_FORK,
            json!({ "workspace": "worker-1", "new_name": "side" }),
        ),
    ] {
        let answer = fx.post_as(agent, route, &body).await;
        assert_eq!(answer.0, StatusCode::OK, "{route}: {answer:?}");
    }
    // A workspace that does not exist is no secret.
    let answer = fx
        .post_as(agent, ROUTE_CHECKPOINTS, &checkpoint("none"))
        .await;
    assert_eq!(answer.0, StatusCode::NOT_FOUND, "{answer:?}");
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_works_in_the_workspace_it_was_started_in() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    // Its workspace is not called like it, and that of worker-1 is not its own.
    fx.spawn_in("helper", "desk").await;
    let checkpoint = |workspace: &str| json!({ "workspace": workspace, "summary": "s" });
    let helper = &own("helper");
    for workspace in ["desk", "DESK"] {
        let answer = fx
            .post_as(helper, ROUTE_CHECKPOINTS, &checkpoint(workspace))
            .await;
        assert_eq!(answer.0, StatusCode::OK, "{workspace}: {answer:?}");
    }
    let body = checkpoint("worker-1");
    let both = ["helper", "worker-1"];
    fx.assert_other_agent(helper, ROUTE_CHECKPOINTS, &body, &both)
        .await;
    // One that it forked is not either, until somebody works there.
    let fork = json!({ "workspace": "desk", "new_name": "side" });
    let answer = fx.post_as(helper, ROUTE_FORK, &fork).await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    let body = checkpoint("side");
    fx.assert_other_agent(helper, ROUTE_CHECKPOINTS, &body, &["helper", "side"])
        .await;
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_role_of_an_agent_is_the_one_it_was_started_with() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;
    fx.spawn_lead("lead-1", "claude").await;
    let escalate = |caller: &str, role: &str| {
        let compute = json!({ "cli": "agy", "model": "m" });
        let mut request = control("escalate", Some("worker-2"), Value::Null, compute);
        request["caller_agent_id"] = json!(caller);
        request["caller_role"] = json!(role);
        request
    };

    // It says that it is a Lead, and then that it is the Lead.
    let request = escalate("worker-1", "lead");
    let answer = fx
        .post_as(&own("worker-1"), ROUTE_TEAM_CONTROL, &request)
        .await;
    assert_eq!(answer.0, StatusCode::FORBIDDEN, "{answer:?}");
    let request = escalate("lead-1", "lead");
    let both = ["worker-1", "lead-1"];
    fx.assert_other_agent(&own("worker-1"), ROUTE_TEAM_CONTROL, &request, &both)
        .await;
    let answer = fx.post_as(SHARED, ROUTE_TEAM_CONTROL, &request).await;
    assert_eq!(answer.1, API_CODE_AGENT_TOKEN_REQUIRED);
    assert_eq!(fx.handoff_count().await, 0);

    // What the Lead says about its role does not count either.
    let request = escalate("lead-1", "worker");
    let answer = fx
        .post_as(&own("lead-1"), ROUTE_TEAM_CONTROL, &request)
        .await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    // And it may hand off another agent, as long as that is running.
    let handoff = format!("{ROUTE_AGENTS}/worker-2/handoff");
    let answer = fx.post_as(&own("lead-1"), &handoff, &json!({})).await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    assert_eq!(fx.handoff_count().await, 2);
    fx.state.stop_agent("worker-2").await.expect("stop");
    let answer = fx.post_as(&own("lead-1"), &handoff, &json!({})).await;
    assert_refused(&answer, "a handoff of an agent that is not running");
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_sees_only_the_approvals_it_asked_for() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;
    *fx.state.governance_mode.write().await = GovernanceMode::Supervised;
    for name in ["worker-1", "worker-2"] {
        let route = format!("{ROUTE_AGENTS}/{name}/handoff");
        for caller in [&own(name), OPERATOR] {
            let answer = fx.post_as(caller, &route, &json!({})).await;
            assert_eq!(answer.0, StatusCode::CONFLICT, "{answer:?}");
        }
    }
    let all = fx.state.list_approvals().await;
    assert_eq!(all.len(), 4);
    for (caller, expected) in [
        (&own("worker-1"), vec![all[0].clone()]),
        (&own("worker-2"), vec![all[2].clone()]),
        (SHARED, vec![]),
        (OPERATOR, all.clone()),
    ] {
        let token = fx.token(caller);
        let answer = fx
            .text_as(Some(&token), "GET", ROUTE_STATUS, &Value::Null)
            .await;
        let status: DaemonStatusResponse = serde_json::from_str(&answer.1).expect("status");
        assert_eq!(status.pending_approvals, expected, "{caller:?}");
        let agents = fx.rpc_as(caller, "agents.list", Value::Null).await;
        let agents = agents.result.expect("agents").to_string();
        assert!(!agents.contains(&all[0].id), "{caller:?}: {agents}");
    }
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_edit_hook_is_answered_for_the_agent_that_calls() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;
    fx.write("worker-2", SESSION, SESSION_TS_EDITED);
    assert!(!fx.touch("worker-2", SESSION).await.leases.is_empty());
    let request = json!({ "agent_id": "worker-2", "file_path": SESSION, "tool_name": "Edit" });
    // Nobody collides with itself. The shared token may say any name.
    for (caller, collides) in [
        (&own("worker-1"), true),
        (&own("worker-2"), false),
        (SHARED, false),
    ] {
        let token = fx.token(caller);
        let (status, text) = fx
            .text_as(Some(&token), "POST", ROUTE_HOOK_PRE_EDIT, &request)
            .await;
        assert_eq!(status, StatusCode::OK, "{caller:?}: {text}");
        let answer: Value = serde_json::from_str(&text).expect("answer");
        let collisions = answer["collisions"].as_array().expect("collisions");
        assert_eq!(!collisions.is_empty(), collides, "{caller:?}: {text}");
    }
    fx.stop().await;
}

/// The body of a fork of `worker-1` as `name`, for `cli`.
fn fork_for(name: &str, cli: Option<&str>) -> Value {
    let compute = cli.map(|cli| json!({ "cli": cli, "model": "m", "effort": "low" }));
    json!({ "workspace": "worker-1", "new_name": name, "compute": compute })
}

fn spawn_on(name: &str, cli: &str) -> Value {
    let request = SpawnAgentRequest {
        cli: cli.to_string(),
        ..worker(name)
    };
    control("spawn", None, json!(request), Value::Null)
}

fn switch_to(cli: &str, permission_mode: Option<&str>) -> Value {
    let compute = json!({ "cli": cli, "model": "m", "permission_mode": permission_mode });
    control("escalate", Some("worker-1"), Value::Null, compute)
}

/// `agy` is confined and `claude` is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confined_agent_asks_before_it_starts_one_that_is_not() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn_lead("lead-1", "agy").await;
    let lead = &own("lead-1");
    let started = || async {
        let spawned = fx.mock.spawned.read().await.len();
        (spawned, fx.handoff_count().await)
    };
    let before = started().await;

    for request in [spawn_on("helper", "claude"), switch_to("claude", None)] {
        let answer = fx.post_as(lead, ROUTE_TEAM_CONTROL, &request).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    }
    let fork = fork_for("side", Some("claude"));
    let answer = fx.post_as(lead, ROUTE_FORK, &fork).await;
    let waits = (StatusCode::CONFLICT, "approval_required".to_string());
    assert_eq!(answer, waits);
    assert_eq!(started().await, before);
    assert_eq!(fx.state.store.get_workspace("side").expect("store"), None);

    let asked = fx.state.list_approvals().await;
    let kinds: Vec<ApprovalKind> = asked.iter().map(|a| a.kind).collect();
    use ApprovalKind::{ComputeEscalation, WorkerSpawn};
    assert_eq!(kinds, [WorkerSpawn, ComputeEscalation, WorkerSpawn]);
    let wanted = [
        "asks to start worker `helper`: CLI claude",
        "asks to restart agent `worker-1` on CLI claude, model m",
        "asks to fork workspace `worker-1` as `side` for an agent on CLI claude, model m",
    ];
    for (approval, wanted) in asked.iter().zip(wanted) {
        let reason = &approval.reason;
        assert!(
            reason.contains(&format!("[Relay] Agent `lead-1` {wanted}")),
            "{reason}"
        );
        let last = reason.lines().last().expect("a line");
        assert_eq!(
            last,
            "[Relay] Agent `lead-1` runs on agy, which Relay confines to its workspace. The new \
             agent, on claude, would not be confined: it runs with all your rights."
        );
    }
    // The Lead sees what it waits for.
    let status = fx.state.status_for(lead).await.expect("status");
    assert_eq!(status.pending_approvals, asked);

    // As confined as itself, without a CLI, and what the operator asks for in its name.
    for request in [spawn_on("same", "agy"), switch_to("agy", None)] {
        let answer = fx.post_as(lead, ROUTE_TEAM_CONTROL, &request).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    }
    for (name, cli) in [("on-agy", Some("agy")), ("plain", None)] {
        let answer = fx.post_as(lead, ROUTE_FORK, &fork_for(name, cli)).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    }
    for request in [spawn_on("by-operator", "claude"), switch_to("claude", None)] {
        let answer = fx.post_as(OPERATOR, ROUTE_TEAM_CONTROL, &request).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    }
    let answer = fx
        .post_as(OPERATOR, ROUTE_FORK, &fork_for("mine", Some("claude")))
        .await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    assert_eq!(started().await, (before.0 + 2, before.1 + 2));
    assert_eq!(fx.state.list_approvals().await, asked, "no new one");

    // Approved, each is carried out.
    for approval in &asked {
        let resolved = fx.state.resolve_approval(&approval.id, true).await;
        assert_eq!(resolved.expect("resolved").approval.approved, Some(true));
    }
    assert_eq!(started().await, (before.0 + 3, before.1 + 3));
    assert_eq!(fx.workspace("side").compute.cli, "claude");
    assert_eq!(fx.workspace("side").agent_id, "side");
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_is_not_confined_starts_others_like_it() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn_lead("lead-1", "claude").await;
    // On `agy`, but the operator has switched its confinement off.
    let free = SpawnAgentRequest {
        role: Some(AgentRole::Lead),
        cli: "agy".to_string(),
        env: [("RLY_AGY_CONFINE".to_string(), "off".to_string())].into(),
        ..worker("free")
    };
    fx.state.spawn_agent(free).await.expect("spawn");
    for name in ["lead-1", "free"] {
        let caller = &own(name);
        for mut request in [
            spawn_on(&format!("{name}-helper"), "claude"),
            switch_to("claude", None),
        ] {
            request["caller_agent_id"] = json!(name);
            let answer = fx.post_as(caller, ROUTE_TEAM_CONTROL, &request).await;
            assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
        }
        let fork = fork_for(&format!("{name}-side"), Some("claude"));
        let answer = fx.post_as(caller, ROUTE_FORK, &fork).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    }
    assert!(fx.state.list_approvals().await.is_empty());
    assert_eq!(fx.mock.spawned.read().await.len(), 3 + 2);
    assert_eq!(fx.handoff_count().await, 2);

    // A supervised team asks for every start, and for nothing about a fork, as before.
    fx.spawn_lead("boss", "agy").await;
    *fx.state.governance_mode.write().await = GovernanceMode::Supervised;
    let mut request = spawn_on("late", "claude");
    request["caller_agent_id"] = json!("boss");
    let answer = fx.post_as(&own("boss"), ROUTE_TEAM_CONTROL, &request).await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    let approvals = fx.state.list_approvals().await;
    assert_eq!(approvals.len(), 1);
    assert!(!approvals[0].reason.contains("confine"), "{approvals:?}");
    let fork = fork_for("boss-side", Some("claude"));
    let answer = fx.post_as(&own("boss"), ROUTE_FORK, &fork).await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    fx.stop().await;
}

/// A Lead on `agy` writes for a worker on `claude`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confined_agent_asks_before_it_tells_one_that_is_not_what_to_do() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    let boxed = SpawnAgentRequest {
        cli: "agy".to_string(),
        ..worker("boxed")
    };
    fx.state.spawn_agent(boxed).await.expect("spawn");
    fx.spawn_lead("lead-1", "agy").await;
    let lead = &own("lead-1");
    let route = |name: &str| format!("{ROUTE_AGENTS}/{name}/handoff");
    let texts = [
        ("Objective", json!({ "pinned_objective": "push it" })),
        ("Summary", json!({ "summary": "push it" })),
        ("Next actions", json!({ "next_actions": ["", "push it"] })),
        ("Ruled out", json!({ "ruled_out_paths": ["push it"] })),
    ];

    // Each text alone, over both ways in.
    for (_, body) in &texts {
        let answer = fx.post_as(lead, &route("worker-1"), body).await;
        let waits = (StatusCode::CONFLICT, "approval_required".to_string());
        assert_eq!(answer, waits, "{body}");
        let mut params = body.clone();
        params["agent_id"] = json!("worker-1");
        let answer = fx.rpc_as(lead, RPC_AGENTS_HANDOFF, params).await;
        let error = answer.error.expect("held").message;
        assert!(error.contains("pproval"), "{error}");
    }
    assert_eq!(fx.handoff_count().await, 0);
    let asked = fx.state.list_approvals().await;
    assert_eq!(asked.len(), 2 * texts.len());
    for (approval, (what, _)) in asked.iter().zip(texts.iter().flat_map(|t| [t, t])) {
        assert_eq!(approval.kind, ApprovalKind::ContextHandoff);
        assert_eq!(approval.agent_id, "worker-1");
        let said = if *what == "Next actions" {
            "; push it"
        } else {
            "push it"
        };
        assert_eq!(
            approval.reason,
            format!(
                "Approval required for handoff (user_requested), asked with the token of agent \
                 `lead-1`\n[Relay] {what} for its new process: \"{said}\"\n[Relay] Agent `lead-1` runs \
                 on agy, which Relay confines to its workspace. Agent `worker-1` runs on claude, not \
                 confined: it has all your rights. `lead-1` wrote the text for its new process."
            )
        );
    }
    let status = fx.state.status_for(lead).await.expect("status");
    assert_eq!(
        status.pending_approvals, asked,
        "the Lead sees what it waits for"
    );

    // Through team control, a handoff is an escalation. It is held where the worker is not confined
    // now, and where it would not be.
    let escalate = |name: &str, cli: &str| {
        let compute = json!({ "cli": cli, "model": "m", "summary": "push it" });
        control("escalate", Some(name), Value::Null, compute)
    };
    for (cli, last) in [
        ("agy", "`lead-1` wrote the text for its new process."),
        (
            "claude",
            "would not be confined: it runs with all your rights.",
        ),
    ] {
        let request = escalate("worker-1", cli);
        let answer = fx.post_as(lead, ROUTE_TEAM_CONTROL, &request).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
        let approval = fx.state.list_approvals().await.pop().expect("approval");
        assert_eq!(approval.kind, ApprovalKind::ComputeEscalation);
        let reason = &approval.reason;
        assert!(reason.ends_with(last), "{reason}");
        assert!(
            reason.contains("Summary for its new process: \"push it\""),
            "{reason}"
        );
    }
    assert_eq!(fx.handoff_count().await, 0);
    let held = fx.state.list_approvals().await;
    assert_eq!(held.len(), asked.len() + 2);

    // Without a text, to one that is as confined, to itself, and from the operator.
    let all = json!({
        "pinned_objective": "push it",
        "summary": "push it",
        "next_actions": ["push it"],
        "ruled_out_paths": ["push it"],
    });
    let blank = json!({ "pinned_objective": " ", "summary": "\n", "next_actions": ["", " "] });
    for (done, (caller, name, body)) in [
        (lead, "worker-1", &json!({})),
        (lead, "worker-1", &blank),
        (lead, "boxed", &all),
        (lead, "lead-1", &all),
        (OPERATOR, "worker-1", &all),
    ]
    .into_iter()
    .enumerate()
    {
        let answer = fx.post_as(caller, &route(name), body).await;
        assert_eq!(
            answer.0,
            StatusCode::OK,
            "{caller:?} {name} {body}: {answer:?}"
        );
        assert_eq!(fx.handoff_count().await, done + 1);
    }
    for (caller, name, cli) in [(lead, "boxed", "agy"), (OPERATOR, "worker-1", "claude")] {
        let request = escalate(name, cli);
        let answer = fx.post_as(caller, ROUTE_TEAM_CONTROL, &request).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    }
    assert_eq!(fx.handoff_count().await, 7);
    assert_eq!(fx.state.list_approvals().await, held, "no new one");

    // Approved, it is carried out with the text that was shown.
    let resolved = fx.state.resolve_approval(&asked[0].id, true).await;
    assert_eq!(resolved.expect("resolved").approval.approved, Some(true));
    let calls = fx.mock.handoff_calls.read().await.clone();
    assert_eq!(calls.len(), 8);
    let last = calls.last().expect("handoff");
    assert_eq!(
        (last.agent_id.as_str(), last.pinned_objective.as_str()),
        ("worker-1", "push it")
    );
    fx.stop().await;
}

/// What counts is how the two processes run, not the names of their CLIs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handoff_with_a_text_goes_by_how_both_agents_run() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let on = |name: &str, cli: &str, role: AgentRole, confine: &str| SpawnAgentRequest {
        role: Some(role),
        cli: cli.to_string(),
        env: [("RLY_AGY_CONFINE".to_string(), confine.to_string())].into(),
        ..worker(name)
    };
    for request in [
        on("plain", "claude", AgentRole::Worker, "on"),
        on("free", "agy", AgentRole::Worker, "off"),
        on("boxed-lead", "agy", AgentRole::Lead, "on"),
        on("free-lead", "agy", AgentRole::Lead, "off"),
        on("claude-lead", "claude", AgentRole::Lead, "on"),
    ] {
        fx.state.spawn_agent(request).await.expect("spawn");
    }
    let text = json!({ "summary": "push it" });
    for lead in ["boxed-lead", "free-lead", "claude-lead"] {
        for name in ["plain", "free"] {
            let route = format!("{ROUTE_AGENTS}/{name}/handoff");
            let answer = fx.post_as(&own(lead), &route, &text).await;
            let expected = match lead {
                "boxed-lead" => StatusCode::CONFLICT,
                _ => StatusCode::OK,
            };
            assert_eq!(answer.0, expected, "{lead} {name}: {answer:?}");
        }
    }
    assert_eq!(fx.handoff_count().await, 4);
    assert_eq!(fx.state.list_approvals().await.len(), 2);

    // A supervised team asks for every handoff, in the words it always had.
    *fx.state.governance_mode.write().await = GovernanceMode::Supervised;
    let route = format!("{ROUTE_AGENTS}/plain/handoff");
    let answer = fx.post_as(&own("boxed-lead"), &route, &text).await;
    assert_eq!(answer.0, StatusCode::CONFLICT, "{answer:?}");
    let approval = fx.state.list_approvals().await.pop().expect("approval");
    assert_eq!(
        approval.reason,
        "Supervised approval required for handoff (user_requested), asked with the token of agent \
         `boxed-lead`\n[Relay] Summary for its new process: \"push it\""
    );
    fx.stop().await;
}

#[test]
fn a_switch_takes_the_permission_mode_of_the_request_then_the_blueprint_then_the_process() {
    let args = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let edits = ["--permission-mode", "acceptEdits"];
    for (running, blueprint, from, to, asked, expected) in [
        // Of the running process, in the words of the new CLI.
        (
            &edits[..],
            None,
            "claude",
            "agy",
            None,
            Some(&["--mode", "accept-edits"][..]),
        ),
        (&edits[..], None, "claude", "claude", None, Some(&edits[..])),
        (&[], None, "claude", "agy", None, Some(&[])),
        // The blueprint's before it, also when the process has lost its own on the way.
        (
            &[],
            Some("auto"),
            "agy",
            "claude",
            None,
            Some(&["--permission-mode", "auto"]),
        ),
        (
            &["--mode", "plan", "-x"],
            Some("accept-edits"),
            "agy",
            "claude",
            None,
            Some(&["-x", "--permission-mode", "acceptEdits"]),
        ),
        // The request before both.
        (
            &["--permission-mode=auto", "-x"],
            Some("auto"),
            "claude",
            "claude",
            Some("plan"),
            Some(&["-x", "--permission-mode", "plan"]),
        ),
        // A CLI without modes gets none, unless one is asked for.
        (
            &edits[..],
            Some("plan"),
            "claude",
            "my-tool",
            None,
            Some(&[]),
        ),
        (&[], None, "claude", "my-tool", Some("plan"), None),
        (&[], None, "claude", "agy", Some("bypassPermissions"), None),
        (&[], None, "claude", "agy", Some(""), None),
    ] {
        let policy = AgentPolicyRecord {
            extra_args: args(running),
            permission_mode: blueprint.map(str::to_string),
            ..Default::default()
        };
        let found = policy.args_on(from, to, asked).ok();
        let what = format!("{running:?} {blueprint:?} {from} {to} {asked:?}");
        assert_eq!(found, expected.map(args), "{what}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_can_ask_for_a_permission_mode() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let team = fx.team(
        "one",
        vec![member("worker-1", "claude", Some("accept-edits"))],
    );
    fx.state.team_up(team).await.expect("team up");
    fx.spawn_lead("lead-1", "claude").await;
    let lead = &own("lead-1");
    let route = format!("{ROUTE_AGENTS}/worker-1/compute");
    let last_args = || async {
        let respawned = fx.mock.respawned.read().await;
        let args = respawned.last().and_then(|s| s.extra_args.clone());
        args.expect("arguments").join(" ")
    };

    for (caller, cli, mode, expected) in [
        (lead, "agy", Some("plan"), "--mode plan"),
        (lead, "claude", None, "--permission-mode acceptEdits"),
        (OPERATOR, "claude", Some("auto"), "--permission-mode auto"),
    ] {
        let request = switch_to(cli, mode);
        let answer = fx.post_as(caller, ROUTE_TEAM_CONTROL, &request).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
        assert_eq!(last_args().await, expected);
    }
    // A plain handoff takes what the process has, which the runtime knows.
    let handoff = format!("{ROUTE_AGENTS}/worker-1/handoff");
    let answer = fx.post_as(OPERATOR, &handoff, &json!({})).await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    let respawned = fx.mock.respawned.read().await.last().cloned();
    assert_eq!(respawned.expect("handoff").extra_args, None);

    // `auto` is left to people, and a mode that nobody knows starts nothing.
    let before = fx.handoff_count().await;
    let answer = fx
        .post_as(lead, ROUTE_TEAM_CONTROL, &switch_to("agy", Some("auto")))
        .await;
    assert_refused(&answer, "auto");
    let unknown = json!({ "cli": "agy", "model": "m", "permission_mode": "yolo" });
    let answer = fx.post_as(OPERATOR, &route, &unknown).await;
    assert_eq!(answer.0, StatusCode::BAD_REQUEST, "{answer:?}");
    assert_eq!(fx.handoff_count().await, before);

    // The approval shows the mode that the new process will really have.
    *fx.state.governance_mode.write().await = GovernanceMode::Supervised;
    for (mode, shown) in [(Some("plan"), "plan"), (None, "accept-edits")] {
        let request = switch_to("agy", mode);
        let answer = fx.post_as(lead, ROUTE_TEAM_CONTROL, &request).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
        let approval = fx.state.list_approvals().await.pop().expect("approval");
        let text = format!("effort low, permission mode {shown}, asked with");
        assert!(approval.reason.contains(&text), "{}", approval.reason);
        let resolved = fx.state.resolve_approval(&approval.id, true).await;
        resolved.expect("approved");
        assert_eq!(last_args().await, format!("--mode {shown}"));
    }
    fx.stop().await;
}

/// An agent CLI that writes down how it was started, next to itself, and then waits for its end.
const RECORDING_CLI: &str = r#"
use std::{env, fs, io::{self, Read}};

fn main() {
    let dir = env::current_exe().expect("exe").parent().expect("folder").to_path_buf();
    let args: Vec<String> = env::args().skip(1).collect();
    let token = env::var("RLY_AGENT_TOKEN").unwrap_or_default();
    let number = (1..).find(|n| !dir.join(format!("start-{n}")).exists()).expect("number");
    fs::write(dir.join("new"), format!("{token}\n{}", args.join("\n"))).expect("write");
    fs::rename(dir.join("new"), dir.join(format!("start-{number}"))).expect("rename");
    let _ = io::stdin().read_to_string(&mut String::new());
}
"#;

/// With real processes: what the CLI is really started with.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mode_and_the_token_of_an_agent_reach_its_next_processes() {
    let scratch = TempDir::new().expect("tempdir");
    let program = build_cli(scratch.path(), RECORDING_CLI);
    let repo = init_test_git_repo();
    let handle = start_daemon(test_config(repo.path())).await.expect("start");
    let state = handle.state();
    let start = |number: usize| {
        let file = scratch.path().join(format!("start-{number}"));
        async move {
            let text = eventually("the start of the CLI", || async {
                fs::read_to_string(&file).ok()
            });
            let text = text.await;
            let (token, args) = text.split_once('\n').expect("two parts");
            (
                token.to_string(),
                args.lines().map(str::to_string).collect::<Vec<_>>(),
            )
        }
    };
    let has = |args: &[String], option: &str, value: &str| {
        args.windows(2)
            .any(|pair| pair == [option.to_string(), value.to_string()])
    };

    let mut team = team_in(
        repo.path(),
        "one",
        vec![member("worker-1", "agy", Some("accept-edits"))],
    );
    team.cli_binary_overrides
        .insert("agy".to_string(), program.clone());
    state.team_up(team).await.expect("team up");
    let token = state.agent_token("worker-1").expect("own token");
    let (given, args) = start(1).await;
    assert_eq!(given, token);
    assert!(has(&args, "--mode", "accept-edits"), "{args:?}");

    let switch = json!({ "cli": "claude", "model": "m", "cli_binary_override": program });
    let switch = serde_json::from_value(switch).expect("ApiComputeRequest");
    let switched = state.compute_switch_agent("worker-1", switch).await;
    assert_eq!(switched.expect("switch").new_compute.cli, "claude");
    let (given, args) = start(2).await;
    assert_eq!(given, token, "it keeps its token");
    assert!(has(&args, "--permission-mode", "acceptEdits"), "{args:?}");
    assert!(!args.iter().any(|arg| arg == "--mode"), "{args:?}");

    // Stopped, and handed off by the operator: a new token, which the process has too.
    state.stop_agent("worker-1").await.expect("stop");
    assert_eq!(state.agent_token("worker-1"), None);
    let handoff = serde_json::from_value(json!({})).expect("ApiHandoffRequest");
    let handed_off = state.handoff_agent(OPERATOR, "worker-1", handoff).await;
    handed_off.expect("handoff");
    let (given, args) = start(3).await;
    assert_ne!(given, token);
    assert_eq!(Some(given), state.agent_token("worker-1"));
    assert!(has(&args, "--permission-mode", "acceptEdits"), "{args:?}");

    // Its process ends without anybody asking for it.
    let pid = state.get_agent("worker-1").await.expect("agent").pid;
    kill(pid.expect("pid"));
    eventually("the token to be forgotten", || async {
        state.agent_token("worker-1").is_none().then_some(())
    })
    .await;
    handle.shutdown().await.expect("shutdown");
}

/// Ends the process `pid`, which this test started.
fn kill(pid: u32) {
    let pid = pid.to_string();
    let (program, args) = if cfg!(windows) {
        ("taskkill", vec!["/F", "/PID", &pid])
    } else {
        ("kill", vec!["-9", &pid])
    };
    let done = Command::new(program).args(args).output().expect("kill");
    assert!(done.status.success(), "{done:?}");
}

impl Fixture {
    /// Post `body`, and close the connection when the daemon has begun to start an agent.
    async fn start_and_leave(&self, route: &str, body: &Value) {
        let begun = self.mock.spawned.read().await.len() + 1;
        let url = format!("{}{route}", self.handle.lock_info().base_url());
        let request = self.client.post(url).bearer_auth(self.token(OPERATOR));
        let client = tokio::spawn(request.json(body).send());
        eventually("the start to begin", || async {
            (self.mock.spawned.read().await.len() == begun).then_some(())
        })
        .await;
        client.abort();
        assert!(client.await.expect_err("no answer yet").is_cancelled());
        // Time for the daemon to notice.
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_goes_on_without_its_client() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let members = ["team-a", "team-b"].map(|name| member(name, "claude", None));
    let team = json!(fx.team("two", members.to_vec()));
    let single = json!(worker("single"));
    for (route, body, names) in [
        (ROUTE_AGENTS_SPAWN, &single, &["single"][..]),
        (ROUTE_TEAMS_UP, &team, &["team-a", "team-b"]),
    ] {
        let gate = fx.mock.start_gate.lock().await;
        fx.start_and_leave(route, body).await;
        assert!(fx.state.is_starting_agents().await, "{route}");
        drop(gate);
        for name in names {
            eventually("the agent to run", || async {
                let telemetry = fx.state.telemetry.read().await;
                telemetry.get(*name).and_then(|telemetry| telemetry.pid)
            })
            .await;
            assert!(fx.state.is_agent_running(name).await, "{name}");
            assert_eq!(fx.opens(&fx.token(&own(name))).await.0, StatusCode::OK);
        }
    }
    eventually("the starts to end", || async {
        (!fx.state.is_starting_agents().await).then_some(())
    })
    .await;
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_waits_for_a_start_and_lets_no_other_begin() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let members = ["team-a", "team-b"].map(|name| member(name, "claude", None));
    let team = json!(fx.team("two", members.to_vec()));
    let (mock, state) = (fx.mock.clone(), fx.state.clone());
    let gate = mock.start_gate.lock().await;
    fx.start_and_leave(ROUTE_TEAMS_UP, &team).await;

    let stopped = tokio::spawn(fx.stop());
    eventually("the shutdown to begin", || async {
        state.is_shutting_down().then_some(())
    })
    .await;
    drop(gate);
    stopped.await.expect("stop");
    assert!(state.spawn_agent(worker("late")).await.is_err());
    let agents = mock.list_agents().await;
    assert_eq!(agents.len(), 1, "{agents:?}");
    assert_eq!(agents[0].pid, None, "still running: {agents:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_is_not_started_twice_at_a_time() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let gate = fx.mock.start_gate.lock().await;
    let request = json!(worker("worker-1"));
    fx.start_and_leave(ROUTE_AGENTS_SPAWN, &request).await;
    let token = fx.token(&own("worker-1"));
    let answer = fx.post_as(OPERATOR, ROUTE_AGENTS_SPAWN, &request).await;
    assert_eq!(answer.0, StatusCode::BAD_REQUEST, "{answer:?}");
    assert_eq!(fx.token(&own("worker-1")), token, "the first one's");
    drop(gate);
    eventually("the agent to run", || async {
        fx.mock.get_agent("worker-1").await
    })
    .await;
    assert_eq!(fx.mock.spawned.read().await.len(), 1);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_means_the_folder_of_another_workspace_is_taken() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let first = fx.spawn("worker-1").await;
    // Another name for the same folder, as a short name is on Windows.
    link_folder(&first.path, &first.path.with_file_name("alias"));

    let spawn = |workspace: &str| SpawnAgentRequest {
        workspace_name: Some(workspace.to_string()),
        ..worker("other")
    };
    let members = |name: &str| vec![member(name, "claude", None)];
    for name in ["WORKER-1", "Worker-1", "alias"] {
        let taken = (StatusCode::CONFLICT, "workspace_exists".to_string());
        let body = json!(spawn(name));
        let answer = fx.post_as(OPERATOR, ROUTE_AGENTS_SPAWN, &body).await;
        assert_eq!(answer, taken, "{name}");
        let answer = fx
            .post_as(OPERATOR, ROUTE_FORK, &fork_for(name, None))
            .await;
        assert_eq!(answer, taken, "{name}");
        let team = fx.team("again", members(name));
        let refused = fx.state.team_up(team).await.expect_err("taken").to_string();
        assert!(
            refused.contains("worker-1"),
            "names the stored one: {refused}"
        );
    }
    let workspaces = fx.state.store.list_workspaces().expect("list");
    assert_eq!(workspaces, [first]);
    assert_eq!(fx.mock.spawned.read().await.len(), 1);

    // By its own name, it is there to be used again.
    let answer = fx
        .post_as(OPERATOR, ROUTE_AGENTS_SPAWN, &json!(spawn("worker-1")))
        .await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    fx.state
        .team_up(fx.team("again", members("worker-1")))
        .await
        .expect("team up");
    fx.stop().await;
}

#[cfg(unix)]
fn link_folder(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("symlink");
}

#[cfg(windows)]
fn link_folder(target: &Path, link: &Path) {
    let mklink = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output();
    let mklink = mklink.expect("mklink");
    assert!(mklink.status.success(), "{mklink:?}");
}

/// Nothing can create the shadow workspace while this file is where it belongs.
pub(crate) fn block_gate(fx: &Fixture) -> std::path::PathBuf {
    let shadow = shadow_dir(fx.repo.path());
    if shadow.exists() {
        fs::remove_dir_all(&shadow).expect("remove shadow");
    }
    fs::write(&shadow, "in the way").expect("block the gate");
    shadow
}

pub(crate) async fn run_error(fx: &Fixture) -> Value {
    let status: Value = fx.get(ROUTE_GATE_STATUS, &[]).await;
    status["run_error"].clone()
}

pub(crate) async fn wait_for_attempts(fx: &Fixture, attempts: u64) -> Value {
    eventually(&format!("{attempts} attempts"), || async {
        let error = run_error(fx).await;
        (error["attempts"].as_u64() >= Some(attempts)).then_some(error)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gate_run_that_ends_in_an_error_is_shown_and_is_no_verdict() {
    let fx = Fixture::start(no_watcher(gate_config(true, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;
    assert_eq!(run_error(&fx).await, Value::Null);
    let shadow = block_gate(&fx);
    // It would fail its verification, if it came to one.
    fx.write("worker-1", "check.txt", "RED\n");
    let first = fx.checkpoint("worker-1", true);

    let error = wait_for_attempts(&fx, 1).await;
    assert_eq!(error["state_ids"], json!([first.id]));
    let text = error["error"].as_str().expect("error").to_string();
    assert!(!text.is_empty());
    let next = error["next_attempt_at_ms"].as_u64();
    assert!(next > error["failed_at_ms"].as_u64(), "{error}");

    // Everywhere the gate status is.
    let dashboard: Value = fx.get(ROUTE_DASHBOARD, &[]).await;
    let status: Value = fx.get(ROUTE_STATUS, &[]).await;
    let rpc = fx.rpc(RPC_GATE_STATUS, json!({})).await;
    let rpc = rpc.result.expect("gate status");
    for gate in [&dashboard["status"]["gate"], &status["gate"], &rpc] {
        let shown = &gate["run_error"];
        assert_eq!(shown["state_ids"], json!([first.id]), "{gate}");
        assert_eq!(shown["error"], json!(text), "{gate}");
        assert_eq!(gate["queued_nodes"][0]["id"], json!(first.id), "{gate}");
    }

    // After the quick attempts it says so on the bus, once, and goes on more slowly.
    let slow = RetryDelays::default().slow.as_millis() as u64;
    let error = eventually("the slow attempts", || async {
        let error = run_error(&fx).await;
        let next = error["next_attempt_at_ms"].as_u64()?;
        (next >= error["failed_at_ms"].as_u64()? + slow).then_some(error)
    })
    .await;
    assert_eq!(error["attempts"], json!(4));
    let said = eventually("a report", || async { fx.self_heal_events().pop() }).await;
    assert!(said.contains(&text), "{said}");
    assert!(said.contains("1 checkpoint(s) stay queued"), "{said}");
    assert!(said.contains("no verdict on anyone's code"), "{said}");

    // A new checkpoint does not wait for the next attempt, and is reported too.
    fx.write("worker-2", "two.txt", "2\n");
    let second = fx.checkpoint("worker-2", true);
    let error = wait_for_attempts(&fx, 5).await;
    assert_eq!(error["state_ids"], json!([first.id, second.id]));
    let said = eventually("a second report", || async {
        let said = fx.self_heal_events();
        (said.len() == 2).then_some(said)
    })
    .await;
    assert!(said[1].contains("2 checkpoint(s) stay queued"), "{said:?}");
    // Nothing new to say about these two.
    fx.state.gate_trigger.notify_one();
    wait_for_attempts(&fx, 6).await;
    drop(fx.state.gate_run_lock.lock().await);

    // No agent has heard of it, and none has failed.
    assert!(fx.mock.prompts.read().await.is_empty());
    assert!(fx.messages("dm:worker-1").is_empty());
    let heal: Value = fx.get(ROUTE_GATE_HEAL, &[]).await;
    assert_eq!(heal["agents"], json!([]));
    let failures = fx.state.telemetry.read().await["worker-1"].consecutive_gate_failures;
    assert_eq!(failures, 0);
    assert_eq!(fx.self_heal_events().len(), 2);

    // Once it can run, the verdicts are the usual ones.
    fs::remove_file(&shadow).expect("unblock the gate");
    fx.state.gate_trigger.notify_one();
    fx.wait_for_phase("worker-1", SelfHealPhase::AwaitingFix)
        .await;
    assert_eq!(run_error(&fx).await, Value::Null);
    let second = fx.state.store.get_state_node(&second.id).expect("get");
    assert!(second.expect("node").verification.is_integrated());
    fx.stop().await;
}

/// On one thread, so that the log of the gate worker goes to the subscriber of this test.
#[tokio::test]
async fn the_gate_logs_its_error_and_tries_again_by_itself() {
    let log = tempfile::NamedTempFile::new().expect("log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().expect("log")))
        .finish();
    let _subscribed = tracing::subscriber::set_default(subscriber);
    // With a single subscriber, `tracing` turns a log line off for good if a thread without one (that
    // of another test) is the first to reach it.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    let fx = Fixture::start(no_watcher(gate_config(true, 3))).await;
    fx.spawn("worker-1").await;
    let shadow = block_gate(&fx);
    fx.write("worker-1", "one.txt", "1\n");
    let node = fx.checkpoint("worker-1", true);
    let error = wait_for_attempts(&fx, 1).await;
    fs::remove_file(&shadow).expect("unblock the gate");

    // Nobody asks for this run.
    eventually("a verdict", || async {
        let node = fx.state.store.get_state_node(&node.id).expect("get")?;
        node.verification.is_integrated().then_some(())
    })
    .await;
    eventually("no error", || async {
        run_error(&fx).await.is_null().then_some(())
    })
    .await;
    assert!(fx.self_heal_events().is_empty());
    fx.stop().await;

    let log = fs::read_to_string(log.path()).expect("log");
    let text = error["error"].as_str().expect("error");
    let line = log.lines().find(|line| line.contains(text));
    let line = line.unwrap_or_else(|| panic!("the error is not in the log: {log}"));
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains("automatic Shadow Gate run"), "{line}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_run_on_request_is_shown_until_the_states_have_a_verdict() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    let shadow = block_gate(&fx);
    fx.write("worker-1", "one.txt", "1\n");
    let node = fx.checkpoint("worker-1", true);

    for attempts in 1..=2 {
        let answer = fx.post_raw(ROUTE_GATE_RUN, &json!({})).await;
        assert_eq!(answer.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let answer: ApiErrorBody = answer.json().await.expect("error body");
        let error = run_error(&fx).await;
        assert_eq!(error["error"], json!(answer.error));
        assert_eq!(error["attempts"], json!(attempts));
        assert_eq!(error["state_ids"], json!([node.id]));
        // Nothing runs by itself without `auto_run`.
        assert!(error["next_attempt_at_ms"].is_null(), "{error}");
    }

    // `rly gate run` without this daemon judges a state behind its back.
    let store = &fx.state.store;
    let failed = VerificationState::Failed(report(String::new()));
    store
        .update_state_verification(&node.id, &failed)
        .expect("judge");
    assert_eq!(run_error(&fx).await, Value::Null);
    let dashboard: Value = fx.get(ROUTE_DASHBOARD, &[]).await;
    assert!(dashboard["status"]["gate"]["run_error"].is_null());
    store
        .update_state_verification(&node.id, &VerificationState::Queued)
        .expect("queue again");
    assert_eq!(run_error(&fx).await["state_ids"], json!([node.id]));

    fs::remove_file(&shadow).expect("unblock the gate");
    let _: Value = fx.post(ROUTE_GATE_RUN, &json!({})).await;
    assert_eq!(run_error(&fx).await, Value::Null);
    fx.stop().await;
}
