//! Wave 5 daemon tests: operator routes, events and page, the Git version check, blueprint
//! permission modes, and what survives a restart or a hard kill of `rlyd`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::time::{Duration, Instant};

use reqwest::{Method, StatusCode};
use rly_core::{
    check_git_version, now_ms, relay_dir, save_team_blueprint, AgentRole, AgentStatus,
    ApiHandoffRequest, Caller, DaemonEvent, DaemonStatusResponse, DashboardSnapshot, EffortLevel,
    ForkApiRequest, GateActivity, GateCandidateResult, GateRunOutcome, GitCliPlumbing, GitPlumbing,
    GovernanceMode, LeasesResponse, PromoteResult, RewindApiRequest, SelfHealPhase, StateNode,
    StatesResponse, StreamEvent, TeamAgentSpec, TeamBlueprint, TeamMeta, TeamUpRequest,
    VerificationReport, VerificationState, WorkspaceRecord, CHANNEL_GATE_EVENTS,
    DAEMON_NS_GATE_RUN, DAEMON_NS_SELF_HEAL, DAEMON_NS_TELEMETRY, DEFAULT_STATES_LIMIT,
    LIST_REPORT_TAIL_BYTES, ROUTE_DASHBOARD, ROUTE_HEALTH, ROUTE_LEASES, ROUTE_PROMOTE, ROUTE_RPC,
    ROUTE_STATES, ROUTE_STATUS, ROUTE_TEAMS_UP, ROUTE_UI, ROUTE_WORKSPACES, ROUTE_WS,
    RPC_DASHBOARD, RPC_STATES_LIST, SELF_HEAL_PROMPT_PREFIX,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::broadcast;

use crate::selfheal::{self, SELF_HEAL_AGENT};
use crate::slice3_tests::{
    drain, eventually, gate_config, no_watcher, Fixture, SESSION, SESSION_TS_EDITED,
};
use crate::tests::{init_test_git_repo, run_git, test_config};
use crate::wave4_tests::{call, close, promote_onto, slow_check};
use crate::{server, start_daemon_with_git};

pub(crate) fn report(stdout: String) -> VerificationReport {
    VerificationReport {
        command: "check".to_string(),
        exit_code: 1,
        stdout,
        stderr: String::new(),
        duration_ms: 1,
        blamed_workspace_id: None,
        blamed_state_id: None,
        conflicts: Vec::new(),
        summary: "check failed".to_string(),
    }
}

impl Fixture {
    /// Insert a copy of `like` under another id, as the newest state.
    fn insert_node(&self, like: &StateNode, id: &str, verification: VerificationState) {
        let node = StateNode {
            id: id.to_string(),
            timestamp_ms: now_ms() + 1_000,
            verification,
            ..like.clone()
        };
        self.state.store.insert_state_node(&node).expect("insert");
    }

    async fn status_of(&self, method: Method, route: &str, token: Option<&str>) -> StatusCode {
        let url = format!("{}{route}", self.handle.lock_info().base_url());
        let mut request = self.client.request(method, url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        request.send().await.expect("request").status()
    }

    async fn get_error(&self, route: &str) -> (StatusCode, String) {
        let lock = self.handle.operator_lock_info();
        let url = format!("{}{route}", lock.base_url());
        let request = self.client.get(url).bearer_auth(&lock.token);
        let response = request.send().await.expect("GET");
        let status = response.status();
        let error: rly_core::ApiErrorBody = response.json().await.expect("error body");
        (status, error.code.expect("error code"))
    }

    /// Self-heal prompts that reached a live agent of this daemon.
    async fn prompts(&self) -> Vec<String> {
        let prompts = self.mock.prompts.read().await;
        let prompts = prompts.iter().map(|(_, prompt)| prompt.clone());
        prompts
            .filter(|prompt| prompt.starts_with(SELF_HEAL_PROMPT_PREFIX))
            .collect()
    }

    /// Ids of the rejected states `agent` got a self-heal DM about.
    fn direct_messages(&self, agent: &str) -> Vec<String> {
        let messages = self.messages(&format!("dm:{agent}")).into_iter();
        messages
            .filter(|m| m.from_agent == SELF_HEAL_AGENT)
            .map(|m| m.state_node_id)
            .collect()
    }
}

pub(crate) fn forced_handoff() -> ApiHandoffRequest {
    ApiHandoffRequest {
        pinned_objective: None,
        summary: None,
        ruled_out_paths: Vec::new(),
        next_actions: Vec::new(),
        trigger: None,
        force: true,
    }
}

fn ids(nodes: &[StateNode]) -> Vec<&str> {
    nodes.iter().map(|n| n.id.as_str()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashboard_and_state_routes_agree_with_each_other() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;
    fx.write("worker-1", "notes.txt", "more notes\n");
    let green = fx.checkpoint("worker-1", true);
    fx.write("worker-1", SESSION, SESSION_TS_EDITED);
    fx.touch("worker-1", SESSION).await;
    fx.state.gate_run().await.expect("gate run");
    fx.write("worker-2", "check.txt", "RED 1\n");
    let red = fx.checkpoint("worker-2", true);
    fx.state.gate_run().await.expect("gate run");
    let queued = fx.checkpoint("worker-2", true);
    let huge = report("x".repeat(3 * LIST_REPORT_TAIL_BYTES));
    fx.insert_node(&red, "huge-1", VerificationState::Failed(huge.clone()));

    let snapshot: DashboardSnapshot = fx.get(ROUTE_DASHBOARD, &[]).await;
    let mut status: DaemonStatusResponse = fx.get(ROUTE_STATUS, &[]).await;
    let gate = &mut status.gate;
    assert_eq!(ids(&gate.queued_nodes), [&queued.id]);
    assert_eq!(ids(&gate.integrated_nodes), [&green.id]);
    assert_eq!(ids(&gate.failed_nodes), [red.id.as_str(), "huge-1"]);
    for node in &mut gate.failed_nodes {
        *node = node.with_truncated_report(LIST_REPORT_TAIL_BYTES);
    }
    assert_eq!(snapshot.status, status);
    assert_eq!(
        ids(&snapshot.nodes),
        [&green.id, &red.id, &queued.id, "huge-1"]
    );
    assert_eq!(snapshot.nodes_total, 4);
    assert_eq!(snapshot.gate_activity, GateActivity::default());
    assert_eq!(snapshot.self_heal, selfheal::status(&fx.state).await);
    assert_eq!(snapshot.self_heal.agents.len(), 1);
    let leases: LeasesResponse = fx.get(ROUTE_LEASES, &[]).await;
    assert_eq!(snapshot.leases, leases.leases);
    assert_eq!(snapshot.leases.len(), 1);
    let branch = fx.state.git.current_branch().expect("branch");
    assert_eq!(snapshot.promote_target_branch, branch);
    let workspaces: Vec<WorkspaceRecord> = fx.get(ROUTE_WORKSPACES, &[]).await;
    assert_eq!(snapshot.workspaces, workspaces);
    assert_eq!(workspaces.len(), 2);

    let rpc = fx.rpc(RPC_DASHBOARD, json!({})).await.result;
    let rpc: DashboardSnapshot = serde_json::from_value(rpc.expect("result")).expect("snapshot");
    assert_eq!((rpc.nodes, rpc.status), (snapshot.nodes.clone(), status));

    // Lists carry the tail of a report, a single state all of it.
    let states: StatesResponse = fx.get(ROUTE_STATES, &[]).await;
    assert_eq!((&states.nodes, states.total), (&snapshot.nodes, 4));
    let VerificationState::Failed(listed) = &states.nodes[3].verification else {
        panic!("{:?}", states.nodes[3]);
    };
    assert!(listed.stdout.len() < huge.stdout.len());
    let full: StateNode = fx.get(&format!("{ROUTE_STATES}/huge"), &[]).await;
    assert_eq!(full.verification, VerificationState::Failed(huge));
    let by_id: StateNode = fx.get(&format!("{ROUTE_STATES}/{}", green.id), &[]).await;
    assert_eq!(by_id.id, green.id);
    fx.insert_node(&red, "huge-2", VerificationState::Unverified);
    let ambiguous = fx.get_error(&format!("{ROUTE_STATES}/huge")).await;
    assert_eq!(
        ambiguous,
        (StatusCode::BAD_REQUEST, "ambiguous_state_node".to_string())
    );
    let unknown = fx.get_error(&format!("{ROUTE_STATES}/nope")).await;
    assert_eq!(
        unknown,
        (StatusCode::NOT_FOUND, "state_node_not_found".to_string())
    );

    // Filter and limit.
    let of_worker: StatesResponse = fx.get(ROUTE_STATES, &[("workspace", "worker-1")]).await;
    assert_eq!(
        (ids(&of_worker.nodes), of_worker.total),
        (vec![&*green.id], 1)
    );
    let newest: StatesResponse = fx.get(ROUTE_STATES, &[("limit", "2")]).await;
    assert_eq!(
        (ids(&newest.nodes), newest.total),
        (vec!["huge-1", "huge-2"], 5)
    );
    let unknown = fx
        .get_error(&format!("{ROUTE_STATES}?workspace=nope"))
        .await;
    assert_eq!(
        unknown,
        (StatusCode::NOT_FOUND, "workspace_not_found".to_string())
    );
    for i in 0..DEFAULT_STATES_LIMIT {
        fx.insert_node(&red, &format!("more-{i:03}"), VerificationState::Unverified);
    }
    let total = DEFAULT_STATES_LIMIT + 5;
    let cut: StatesResponse = fx.get(ROUTE_STATES, &[]).await;
    assert_eq!((cut.nodes.len(), cut.total), (DEFAULT_STATES_LIMIT, total));
    let snapshot: DashboardSnapshot = fx.get(ROUTE_DASHBOARD, &[]).await;
    assert_eq!((snapshot.nodes, snapshot.nodes_total), (cut.nodes, total));
    let rpc = fx.rpc(RPC_STATES_LIST, json!({"limit": 0})).await.result;
    let all: StatesResponse = serde_json::from_value(rpc.expect("result")).expect("states");
    assert_eq!((all.nodes.len(), all.total), (total, total));

    let mut configured = gate_config(false, 3);
    configured.git.default_branch = Some(" refs/heads/release ".to_string());
    let fx = fx.restart_with(&configured).await;
    let snapshot: DashboardSnapshot = fx.get(ROUTE_DASHBOARD, &[]).await;
    assert_eq!(snapshot.promote_target_branch, "release");
    fx.stop().await;
}

fn created(events: &[DaemonEvent]) -> Vec<&StateNode> {
    let nodes = events.iter().filter_map(|event| match event {
        DaemonEvent::StateNodeCreated { node } => Some(node),
        _ => None,
    });
    nodes.collect()
}

fn updated(events: &mut broadcast::Receiver<DaemonEvent>) -> Vec<WorkspaceRecord> {
    let workspaces = drain(events).into_iter().filter_map(|event| match event {
        DaemonEvent::WorkspaceUpdated { workspace } => Some(workspace),
        _ => None,
    });
    workspaces.collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_are_announced_as_events() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    let mut events = fx.state.events_tx.subscribe();
    let created_ws = fx.spawn("worker-1").await;
    assert_eq!(updated(&mut events), [created_ws]);
    fx.spawn("worker-1").await;
    assert!(updated(&mut events).is_empty(), "it exists already");

    fx.write("worker-1", "check.txt", "RED 1\n");
    let red = fx.checkpoint("worker-1", true);
    assert_eq!(created(&drain(&mut events)), [&red]);

    fx.state.gate_run().await.expect("gate run");
    let seen = drain(&mut events);
    let position = |wanted: fn(&DaemonEvent) -> bool| seen.iter().position(wanted);
    let started = position(|e| matches!(e, DaemonEvent::GateRunStarted { .. }));
    let ended = position(|e| matches!(e, DaemonEvent::GateUpdate { .. }));
    assert!(started.is_some() && started < ended, "{seen:?}");
    let DaemonEvent::GateRunStarted { state_ids, .. } = &seen[started.expect("started")] else {
        unreachable!()
    };
    assert_eq!(state_ids, std::slice::from_ref(&red.id));

    // The fix that `rlyd` checkpoints itself.
    fx.write("worker-1", "check.txt", "GREEN 1\n");
    fx.finish_turn("worker-1", false, None).await;
    let fix = fx.ready_checkpoints("worker-1").pop().expect("fix");
    assert_ne!(fix.id, red.id);
    assert_eq!(created(&drain(&mut events)), [&fix]);
    fx.state.gate_run().await.expect("gate run");

    let fork = ForkApiRequest {
        workspace: "worker-1".to_string(),
        new_name: "worker-2".to_string(),
        agent_id: None,
        role: None,
        compute: None,
    };
    let forked = fx.state.fork(fork).expect("fork");
    assert_eq!(updated(&mut events), [forked]);
    let rewind = RewindApiRequest {
        workspace: "worker-1".to_string(),
        state_id: red.id.clone(),
    };
    fx.state.rewind(rewind).expect("rewind");
    let rewound = updated(&mut events);
    assert_eq!(rewound, [fx.workspace("worker-1")]);
    assert_eq!(rewound[0].head_state_id.as_ref(), Some(&red.id));

    let outcome = fx
        .state
        .handoff_agent(&Caller::Operator, "worker-1", forced_handoff())
        .await;
    let anchor = outcome.expect("handoff").anchored_state_node;
    let seen = drain(&mut events);
    assert_eq!(created(&seen), [&anchor]);
    assert!(seen.iter().any(
        |e| matches!(e, DaemonEvent::WorkspaceUpdated { workspace } if workspace.id == "worker-1")
    ));

    let promoted: PromoteResult = fx.post(ROUTE_PROMOTE, &promote_onto("release", None)).await;
    let announced = drain(&mut events)
        .into_iter()
        .find_map(|event| match event {
            DaemonEvent::Promoted { result } => Some(result),
            _ => None,
        });
    assert_eq!(announced, Some(promoted));
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_promote_that_cannot_update_the_checkout_is_a_409_but_counts() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    // A promote onto the checked-out branch needs a clean working tree.
    fs::write(fx.repo.path().join(".git/info/exclude"), ".relay/\n").expect("write");
    run_git(fx.repo.path(), &["add", "-A"]);
    run_git(fx.repo.path(), &["commit", "-m", "config"]);
    fx.spawn("worker-1").await;
    fx.write("worker-1", "check.txt", "GREEN 2\n");
    let node = fx.checkpoint("worker-1", true);
    fx.state.gate_run().await.expect("gate run");
    let git = GitCliPlumbing::new(fx.repo.path()).expect("git");
    let branch = git.current_branch().expect("branch");
    let tip = || git.resolve_ref(&format!("refs/heads/{branch}"));
    let before = tip().expect("resolve");

    let index_lock = fx.repo.path().join(".git/index.lock");
    fs::write(&index_lock, "").expect("lock the index");
    let onto_checkout = promote_onto(&branch, None);
    assert_eq!(
        fx.error_of(ROUTE_PROMOTE, &onto_checkout).await,
        (StatusCode::CONFLICT, "checkout_not_synced".to_string())
    );
    fs::remove_file(&index_lock).expect("unlock the index");
    assert_ne!(tip().expect("resolve"), before, "the branch has moved");
    run_git(fx.repo.path(), &["reset", "--hard"]);
    assert_eq!(
        fx.error_of(ROUTE_PROMOTE, &onto_checkout).await,
        (StatusCode::CONFLICT, "nothing_to_promote".to_string())
    );

    let snapshot: DashboardSnapshot = fx.get(ROUTE_DASHBOARD, &[]).await;
    assert_eq!(snapshot.promote_target_branch, branch);
    assert_eq!(
        ids(&snapshot.status.gate.integrated_nodes),
        [node.id.as_str()]
    );
    assert!(snapshot.status.gate.queued_nodes.is_empty());
    assert!(!snapshot.gate_activity.running);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_activity_covers_the_whole_run_and_ends_when_it_is_cancelled() {
    let scratch = TempDir::new().expect("tempdir");
    let mut config = gate_config(true, 3);
    config.verification.command = slow_check(&scratch.path().join("pid"));
    let fx = Fixture::start(config).await;
    fx.spawn("worker-1").await;
    let before = now_ms();
    fx.write("worker-1", "check.txt", "GREEN 1\n");
    let node = fx.checkpoint("worker-1", true);
    let running = eventually("a gate run", || async {
        let snapshot: DashboardSnapshot = fx.get(ROUTE_DASHBOARD, &[]).await;
        Some(snapshot.gate_activity).filter(|activity| activity.running)
    })
    .await;
    assert_eq!(running.state_ids, [node.id]);
    assert!(running.started_at_ms.expect("start") >= before);

    let state = fx.state.clone();
    fx.stop().await;
    assert_eq!(state.gate_activity(), GateActivity::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_page_and_health_answer_without_a_token() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    let open: Vec<&str> = server::open_routes().into_iter().map(|r| r.0).collect();
    assert_eq!(open, [ROUTE_HEALTH, ROUTE_WS, ROUTE_UI, "/ui/"]);

    let protected: Vec<&str> = server::protected_routes()
        .into_iter()
        .map(|r| r.0)
        .collect();
    for route in [ROUTE_DASHBOARD, ROUTE_STATES, ROUTE_WORKSPACES, ROUTE_RPC] {
        assert!(protected.contains(&route), "{route}");
    }
    for route in protected {
        assert!(
            route.starts_with("/api/v1/") || route == ROUTE_RPC,
            "{route}"
        );
        let route = route.replace(":id", "some-id");
        for token in [None, Some("wrong")] {
            let mut answers = Vec::new();
            for method in [Method::GET, Method::POST] {
                answers.push(fx.status_of(method, &route, token).await);
            }
            assert!(
                answers.contains(&StatusCode::UNAUTHORIZED),
                "{route}: {answers:?}"
            );
            let refused = [StatusCode::UNAUTHORIZED, StatusCode::METHOD_NOT_ALLOWED];
            assert!(
                answers.iter().all(|status| refused.contains(status)),
                "{route}: {answers:?}"
            );
        }
    }
    for route in [ROUTE_UI, "/ui/"] {
        let url = format!("{}{route}", fx.handle.lock_info().base_url());
        let page = fx.client.get(url).send().await.expect("GET page");
        assert_eq!(page.status(), StatusCode::OK);
        for (header, expected) in [
            ("content-type", "text/html; charset=utf-8"),
            ("cache-control", "no-store"),
            ("x-content-type-options", "nosniff"),
            ("referrer-policy", "no-referrer"),
            ("x-frame-options", "DENY"),
            (
                "content-security-policy",
                "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
                 connect-src 'self'; base-uri 'none'; form-action 'none'",
            ),
        ] {
            let value = page.headers().get(header).expect(header);
            assert_eq!(value, expected, "{header}");
        }
        let body = page.text().await.expect("body");
        assert!(body.contains("<title>"), "{body}");
        assert!(!body.contains(&fx.handle.lock_info().token));
        assert!(!body.contains(&fx.handle.operator_lock_info().token));
    }
    fx.stop().await;
}

#[tokio::test]
async fn an_old_git_stops_the_daemon_before_it_leaves_anything() {
    let repo = init_test_git_repo();
    let config = test_config(repo.path());
    let started = start_daemon_with_git(config, None, || check_git_version((2, 25, 1))).await;
    let error = started.err().expect("refused").to_string();
    assert!(
        error.contains("2.25.1") && error.contains("2.38"),
        "{error}"
    );
    assert!(!relay_dir(repo.path()).exists());
}

pub(crate) fn member(name: &str, cli: &str, permission_mode: Option<&str>) -> TeamAgentSpec {
    TeamAgentSpec {
        name: name.to_string(),
        role: AgentRole::Worker,
        cli: cli.to_string(),
        default_model: "default".to_string(),
        default_effort: EffortLevel::Low,
        can_spawn: false,
        can_adjust_compute: false,
        persistent: false,
        context_policy: None,
        permission_mode: permission_mode.map(str::to_string),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blueprint_permission_modes_become_cli_arguments() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    let request = |name: &str, agents: Vec<TeamAgentSpec>| {
        let blueprint = TeamBlueprint {
            team: TeamMeta {
                name: name.to_string(),
                description: String::new(),
                mode: GovernanceMode::Supervised,
            },
            agents,
        };
        save_team_blueprint(fx.repo.path(), name, &blueprint).expect("save blueprint");
        TeamUpRequest {
            team_name: name.to_string(),
            initial_objective: None,
            cli_binary_overrides: BTreeMap::new(),
            dry_run: true,
        }
    };

    let wrong = request(
        "wrong",
        vec![
            member("worker-ok", "claude", Some("plan")),
            member("worker-bad", "agy", Some("yolo")),
        ],
    );
    let refused = fx.post_raw(ROUTE_TEAMS_UP, &wrong).await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let body = refused.text().await.expect("body");
    assert!(
        body.contains("worker-bad") && body.contains("yolo"),
        "{body}"
    );
    assert!(fx.mock.spawned.read().await.is_empty());
    assert!(fx.state.store.list_workspaces().expect("list").is_empty());
    assert_eq!(*fx.state.active_team.read().await, None);

    let right = request(
        "right",
        vec![
            member("worker-c", "claude", Some("accept-edits")),
            member("worker-a", "agy", Some("accept-edits")),
            member("worker-0", "claude", None),
        ],
    );
    fx.state.team_up(right).await.expect("team up");
    let spawned = fx.mock.spawned.read().await;
    let args: Vec<_> = spawned.iter().map(|s| s.extra_args.join(" ")).collect();
    assert_eq!(
        args,
        ["--permission-mode acceptEdits", "--mode accept-edits", ""]
    );
    drop(spawned);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telemetry_goes_on_after_a_restart_except_for_the_gauge() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    fx.spawn("worker-1").await;
    let handed_off = fx
        .state
        .handoff_agent(&Caller::Operator, "worker-1", forced_handoff())
        .await;
    handed_off.expect("handoff");
    let usage = call(50_000, 1_000);
    fx.stream("worker-1", [StreamEvent::Usage { usage }]).await;
    fx.write("worker-1", "check.txt", "RED 1\n");
    fx.checkpoint("worker-1", true);
    fx.state.gate_run().await.expect("gate run");
    let before = fx.telemetry("worker-1").await;
    assert_eq!(before.handoff_count, 1);
    assert_eq!(before.consecutive_gate_failures, 1);
    assert!(before.utilization > 0.0);

    let fx = fx.restart().await;
    let restored = fx.telemetry("worker-1").await;
    let mut expected = before.clone();
    expected.status = AgentStatus::Stopped;
    expected.pid = None;
    expected.session_id = None;
    expected.usage.context_used = 0;
    expected.utilization = 0.0;
    // Read back from JSON, which does not promise the last digit of a float.
    assert!(close(restored.usage.cost_usd, before.usage.cost_usd));
    expected.usage.cost_usd = restored.usage.cost_usd;
    assert_eq!(restored, expected);
    // Operators see it although the agent does not run yet.
    let status: DaemonStatusResponse = fx.get(ROUTE_STATUS, &[]).await;
    let dashboard: DashboardSnapshot = fx.get(ROUTE_DASHBOARD, &[]).await;
    for status in [status, dashboard.status] {
        assert!(status.agents.is_empty(), "{:?}", status.agents);
        assert_eq!(status.telemetry, std::slice::from_ref(&restored));
    }

    // The agent's next process adds to the bill and brings its own gauge.
    fx.spawn("worker-1").await;
    let spawned = fx.telemetry("worker-1").await;
    assert_eq!(spawned.usage, restored.usage);
    assert_eq!(spawned.utilization, 0.0);
    assert_eq!(spawned.handoff_count, 1);
    // Those were of the process before (`KNOWN-LIMITS.md` 4.6).
    assert_eq!(spawned.consecutive_gate_failures, 0);
    let usage = call(20_000, 1_000);
    fx.stream("worker-1", [StreamEvent::Usage { usage }]).await;
    let after = fx.telemetry("worker-1").await;
    assert_eq!(
        after.usage.billed_tokens(),
        before.usage.billed_tokens() + call(20_000, 1_000).billed_tokens()
    );
    assert!(close(after.usage.cost_usd, before.usage.cost_usd + 0.01));
    let window = after.usage.context_window as f64;
    assert!(close(after.utilization, 20_000.0 / window));
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telemetry_is_saved_while_running_but_not_on_every_change() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    fx.spawn("worker-1").await;
    let began = Instant::now();
    let mut versions = BTreeSet::new();
    let mut changes = 0;
    while began.elapsed() < Duration::from_millis(2_500) {
        let usage = call(10_000, 1_000);
        fx.stream("worker-1", [StreamEvent::Usage { usage }]).await;
        changes += 1;
        versions.extend(fx.rows(DAEMON_NS_TELEMETRY));
    }
    // One right away, then one per second.
    let allowed = began.elapsed().as_secs() as usize + 2;
    assert!(versions.len() <= allowed, "{} writes", versions.len());
    assert!(changes > allowed, "{changes} changes");

    // The last change arrives without a shutdown.
    let current = fx.telemetry("worker-1").await;
    // Compared as text: `serde_json` may read a float back with another last digit.
    let current = serde_json::to_string(&current).expect("serialize");
    eventually("the last change in the store", || async {
        let (_, row) = fx.rows(DAEMON_NS_TELEMETRY).pop()?;
        (row == current).then_some(())
    })
    .await;
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_was_not_running_is_prompted_once_when_it_starts() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    fx.spawn("worker-1").await;
    fx.state.stop_agent("worker-1").await.expect("stop agent");
    fx.write("worker-1", "check.txt", "RED 1\n");
    let red = fx.checkpoint("worker-1", true).id;
    fx.state.gate_run().await.expect("gate run");
    assert!(fx.prompts().await.is_empty());

    // Still owed after a restart without the worker, and to nobody else.
    let fx = fx.restart().await;
    let status = fx.heal_status("worker-1").await.expect("loop");
    assert!(!status.prompt_delivered);
    fx.spawn("worker-2").await;
    fx.spawn_in("helper", "worker-1").await;
    assert!(fx.prompts().await.is_empty());

    fx.spawn("worker-1").await;
    let prompts = fx.prompts().await;
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(prompts[0].contains(&red), "{prompts:?}");
    fx.spawn("worker-1").await;
    assert_eq!(fx.prompts().await.len(), 1);

    let fx = fx.restart().await;
    fx.spawn("worker-1").await;
    assert!(fx.prompts().await.is_empty());
    let status = fx.heal_status("worker-1").await.expect("loop");
    assert_eq!((status.attempts, status.prompt_delivered), (1, true));
    assert_eq!(fx.direct_messages("worker-1"), [red.as_str()]);
    fx.stop().await;
}

/// Kills at later points, reconstructed from the rows they leave behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verdicts_already_acted_on_are_not_acted_on_twice() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", "check.txt", "RED 1\n");
    let red = fx.checkpoint("worker-1", true).id;
    fx.state.gate_run().await.expect("gate run");
    assert_eq!(fx.prompts().await.len(), 1);
    let loop_row = fx.rows(DAEMON_NS_SELF_HEAL);
    let put = |fx: &Fixture, namespace: &str, key: &str, row: &str| {
        let store = &fx.state.store;
        store.put_daemon_state(namespace, key, row).expect("put");
    };
    let journal = json!([red]).to_string();

    // After the prompt and the DM, before the loop was saved.
    fx.state
        .store
        .delete_daemon_state(DAEMON_NS_SELF_HEAL, Some("worker-1"))
        .expect("delete");
    put(&fx, DAEMON_NS_GATE_RUN, "unrouted", &journal);
    let fx = fx.restart().await;
    let status = fx.heal_status("worker-1").await.expect("loop");
    assert_eq!((status.attempts, status.prompt_delivered), (1, true));
    fx.spawn("worker-1").await;
    assert!(fx.prompts().await.is_empty());
    assert_eq!(fx.direct_messages("worker-1"), [red.as_str()]);

    // After the loop was saved, before the journal was.
    put(&fx, DAEMON_NS_GATE_RUN, "unrouted", &journal);
    let fx = fx.restart().await;
    let status = fx.heal_status("worker-1").await.expect("loop");
    assert_eq!(status.attempts, 1);
    assert_eq!(fx.direct_messages("worker-1"), [red]);
    assert!(fx.rows(DAEMON_NS_GATE_RUN).is_empty());

    // A green verdict that never closed its loop.
    fx.spawn("worker-1").await;
    fx.write("worker-1", "check.txt", "GREEN 1\n");
    let green = fx.checkpoint("worker-1", true).id;
    fx.state.gate_run().await.expect("gate run");
    let healed = |fx: &Fixture| {
        let events = fx.self_heal_events().into_iter();
        events.filter(|e| e.contains("HEALED")).count()
    };
    let announced = healed(&fx);
    put(&fx, DAEMON_NS_SELF_HEAL, "worker-1", &loop_row[0].1);
    put(
        &fx,
        DAEMON_NS_GATE_RUN,
        "unrouted",
        &json!([green]).to_string(),
    );
    let fx = fx.restart().await;
    let status = fx.heal_status("worker-1").await.expect("loop");
    assert_eq!(status.phase, SelfHealPhase::Healed);
    assert_eq!(status.healed_state_id, Some(green));
    assert_eq!(healed(&fx), announced + 1);
    assert!(fx.rows(DAEMON_NS_SELF_HEAL).is_empty());

    // A rejection that has been fixed and judged without a daemon since the kill.
    put(&fx, DAEMON_NS_GATE_RUN, "unrouted", &journal);
    let fx = fx.restart().await;
    assert_eq!(fx.heal_status("worker-1").await, None);
    assert!(fx.rows(DAEMON_NS_GATE_RUN).is_empty());
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn re_verifications_do_not_touch_the_worker() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", SESSION, SESSION_TS_EDITED);
    fx.touch("worker-1", SESSION).await;
    fx.write("worker-1", "check.txt", "RED 1\n");
    let red = fx.checkpoint("worker-1", true);
    fx.state.gate_run().await.expect("gate run");
    let leases = fx.leases_of("worker-1");
    assert!(!leases.is_empty());
    let status = fx.heal_status("worker-1").await;
    let telemetry = fx.telemetry("worker-1").await;
    let open = fx.state.open_prompts.read().await.clone();
    assert_eq!((telemetry.consecutive_gate_failures, open.len()), (1, 1));

    let result = |state: VerificationState, reverify_target: Option<&str>| GateCandidateResult {
        state_node_id: red.id.clone(),
        workspace_id: "worker-1".to_string(),
        agent_id: "worker-1".to_string(),
        state,
        shadow_tree_sha: None,
        reverify_target: reverify_target.map(str::to_string),
    };
    let act_on = |processed: Vec<GateCandidateResult>| {
        let state = fx.state.clone();
        async move {
            let outcome = GateRunOutcome {
                processed,
                shadow_main_tree_sha: String::new(),
                not_run: Vec::new(),
            };
            selfheal::update_failure_counters(&state, &outcome).await;
            selfheal::post_process(&state, &outcome.processed).await;
        }
    };
    let known = fx.messages(CHANNEL_GATE_EVENTS);
    for state in [
        VerificationState::Integrated(report(String::new())),
        VerificationState::Failed(report(String::new())),
        VerificationState::Conflict(report(String::new())),
    ] {
        act_on(vec![result(state, Some("release"))]).await;
        // The gate engine, which these outcomes did not come from, reports the verdict.
        assert_eq!(fx.messages(CHANNEL_GATE_EVENTS), known);
        assert_eq!(fx.heal_status("worker-1").await, status);
        assert_eq!(fx.telemetry("worker-1").await, telemetry);
        assert_eq!(*fx.state.open_prompts.read().await, open);
        assert_eq!(fx.leases_of("worker-1"), leases);
        assert_eq!(fx.prompts().await.len(), 1);
        assert_eq!(fx.direct_messages("worker-1").len(), 1);
    }

    // Next to one, the worker's own rejected checkpoint is still routed and prompted.
    fx.write("worker-1", "check.txt", "RED 2\n");
    let red2 = fx.checkpoint("worker-1", false);
    let failed = VerificationState::Failed(report(String::new()));
    let own = GateCandidateResult {
        state_node_id: red2.id.clone(),
        ..result(failed.clone(), None)
    };
    act_on(vec![own, result(failed, Some("release"))]).await;
    let status = fx.heal_status("worker-1").await.expect("loop");
    assert_eq!((status.attempts, status.prompt_delivered), (2, true));
    assert_eq!(fx.telemetry("worker-1").await.consecutive_gate_failures, 2);
    assert_eq!(fx.prompts().await.len(), 2);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_promote_is_re_verified_with_one_message_per_verdict() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", "notes.txt", "from the worker\n");
    fx.checkpoint("worker-1", true);
    fx.state.gate_run().await.expect("gate run");
    let telemetry = fx.telemetry("worker-1").await;

    // The user's own commits break the work, and then repair it.
    for (check, verdict) in [
        ("RED\n", "REVERIFY FAILED"),
        ("GREEN again\n", "REVERIFIED"),
    ] {
        std::fs::write(fx.repo.path().join("check.txt"), check).expect("write");
        run_git(fx.repo.path(), &["commit", "-am", "upstream change"]);
        let onto_release = promote_onto("release", None);
        let refused = fx.error_of(ROUTE_PROMOTE, &onto_release).await;
        assert_eq!(refused.0, StatusCode::CONFLICT);

        let known = fx.messages(CHANNEL_GATE_EVENTS).len();
        let outcome = fx.state.gate_run().await.expect("re-verification");
        let [result] = &outcome.processed[..] else {
            panic!("one result expected: {:?}", outcome.processed);
        };
        assert_eq!(result.reverify_target.as_deref(), Some("release"));
        let messages = fx.messages(CHANNEL_GATE_EVENTS);
        let [message] = &messages[known..] else {
            panic!("one message expected: {:?}", &messages[known..]);
        };
        assert!(message.body.starts_with(verdict), "{}", message.body);
        assert!(message.body.contains("`release`"), "{}", message.body);
    }
    assert!(fx.prompts().await.is_empty());
    assert!(fx.direct_messages("worker-1").is_empty());
    assert_eq!(fx.heal_status("worker-1").await, None);
    assert_eq!(fx.telemetry("worker-1").await, telemetry);
    fx.stop().await;
}

/// The pause hook these need exists in debug builds only.
#[cfg(debug_assertions)]
mod killed {
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};

    use super::*;
    use crate::run_daemon_forever;
    use crate::selfheal::KILL_TEST_ENV;
    use crate::wave4_tests::replace_config;

    const CHILD_REPO_ENV: &str = "RELAY_TEST_CHILD_DAEMON_REPO";

    /// Not a test: `rlyd` as a process of its own for the kill tests, which start this very binary.
    #[test]
    #[ignore = "started by the kill tests"]
    fn child_daemon() {
        let Some(repo) = std::env::var_os(CHILD_REPO_ENV) else {
            return;
        };
        let config = test_config(&PathBuf::from(repo));
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(run_daemon_forever(config)).expect("rlyd");
    }

    struct KilledOnDrop(Child);

    impl Drop for KilledOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Run `rlyd` as a process on `repo` and kill it after it stored the rejection of the queued
    /// checkpoint, before it reacted to it.
    async fn kill_after_the_verdict(repo: &Path) {
        let scratch = TempDir::new().expect("tempdir");
        let marker = scratch.path().join("paused");
        replace_config(repo, &gate_config(true, 3));
        let child = Command::new(std::env::current_exe().expect("test binary"))
            .args(["wave5_tests::killed::child_daemon", "--exact", "--ignored"])
            .env(CHILD_REPO_ENV, repo)
            .env(KILL_TEST_ENV, &marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start rlyd");
        let child = KilledOnDrop(child);
        eventually("the verdict", || async { marker.exists().then_some(()) }).await;
        drop(child);
        replace_config(repo, &gate_config(false, 3));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_kill_between_verdict_and_loop_loses_neither_first_nor_later_attempts() {
        let mut fx = Fixture::start(gate_config(false, 3)).await;
        fx.spawn("worker-1").await;
        let mut rejected = Vec::new();
        for attempt in 1..=2 {
            fx.write("worker-1", "check.txt", &format!("RED {attempt}\n"));
            rejected.push(fx.checkpoint("worker-1", true).id);
            let repo = fx.stop().await;
            kill_after_the_verdict(repo.path()).await;

            fx = Fixture::start_in(repo).await;
            let node = fx.state.store.get_state_node(&rejected[attempt - 1]);
            let verdict = node.expect("get").expect("node").verification;
            assert!(
                matches!(verdict, VerificationState::Failed(_)),
                "{verdict:?}"
            );
            let status = fx.heal_status("worker-1").await.expect("loop");
            assert_eq!(status.phase, SelfHealPhase::AwaitingFix);
            assert_eq!(status.attempts as usize, attempt);
            assert_eq!(status.last_failed_state_id, rejected.last().cloned());
            assert!(!status.prompt_delivered, "no worker is running yet");
            assert_eq!(fx.direct_messages("worker-1"), rejected);
            assert!(fx.rows(DAEMON_NS_GATE_RUN).is_empty());

            fx.spawn("worker-1").await;
            let prompts = fx.prompts().await;
            assert_eq!(prompts.len(), 1, "{prompts:?}");
            assert!(prompts[0].contains(&rejected[attempt - 1]), "{prompts:?}");
            let status = fx.heal_status("worker-1").await.expect("loop");
            assert!(status.prompt_delivered);
            fx.spawn("worker-1").await;
            assert_eq!(fx.prompts().await.len(), 1);
        }

        // Nothing is repeated by a restart, and the loop goes on as usual.
        let fx = fx.restart().await;
        fx.spawn("worker-1").await;
        assert!(fx.prompts().await.is_empty());
        assert_eq!(fx.direct_messages("worker-1"), rejected);
        fx.write("worker-1", "check.txt", "GREEN 1\n");
        fx.finish_turn("worker-1", false, None).await;
        fx.state.gate_run().await.expect("gate run");
        let status = fx.heal_status("worker-1").await.expect("loop");
        assert_eq!(status.phase, SelfHealPhase::Healed);
        fx.stop().await;
    }
}
