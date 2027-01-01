//! Wave 8 daemon tests, second half: a state that another process records at the same time; the
//! count of gate failures of an agent that is started again; the workspace name `shadow`; the
//! event of a gate run that ends in an error; what an agent is told before an edit, and how often;
//! the permission mode and the program of an agent that changes its CLI; the slow gate retry.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rly_core::{
    new_ulid, now_ms, relay_db_path, AgentMessage, ApiComputeRequest, Caller, DaemonEvent,
    ForkApiRequest, HandoffTrigger, HookPreEditResponse, SelfHealPhase, SqliteStateStore,
    StateNode, StateStore, WorkspaceRecord, CHANNEL_AST_ALERTS, SEMANTIC_ALERT_PREFIX,
    SOFT_LEASE_AGENT,
};
use serde_json::json;

use crate::leases;
use crate::selfheal::RetryDelays;
use crate::slice3_tests::{
    drain, eventually, gate_config, lease_config, no_watcher, Fixture, CHECKOUT,
    CHECKOUT_TS_EDITED, SESSION, SESSION_TS_EDITED,
};
use crate::wave4_tests::call;
use crate::wave5_tests::{forced_handoff, member};
use crate::wave6_tests::worker;
use crate::wave7_tests::{block_gate, run_error, wait_for_attempts};

/// `KNOWN-LIMITS.md` 7.5: a CLI without the daemon, or the runtime's handoff, may record a state
/// between the daemon's look at the head and its own write. That state was then no ancestor of
/// any later one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_state_that_another_process_records_meanwhile_stays_in_the_history() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    let like = fx.checkpoint("worker-1", false);

    let done = Arc::new(AtomicBool::new(false));
    let other = {
        let (done, like) = (Arc::clone(&done), like.clone());
        let path = relay_db_path(fx.repo.path());
        std::thread::spawn(move || {
            let store = SqliteStateStore::open(&path).expect("open the store");
            while !done.load(Ordering::SeqCst) {
                let node = StateNode {
                    id: new_ulid(),
                    ..like.clone()
                };
                store.append_state_node(&node).expect("append");
            }
        })
    };
    for _ in 0..15 {
        fx.checkpoint("worker-1", false);
    }
    done.store(true, Ordering::SeqCst);
    other.join().expect("the other process");

    let all = fx.state.store.list_state_nodes(Some("worker-1"));
    let all = all.expect("states");
    let parents: std::collections::HashMap<_, _> = all
        .iter()
        .map(|node| (node.id.clone(), node.parents.first().cloned()))
        .collect();
    let mut history = 0;
    let mut next = fx.workspace("worker-1").head_state_id;
    while let Some(id) = next {
        history += 1;
        next = parents[&id].clone();
    }
    assert!(all.len() > 16, "the other one recorded nothing");
    assert_eq!(history, all.len());
    fx.stop().await;
}

/// `KNOWN-LIMITS.md` 4.6: the count belonged to the name, so an agent that was started again was
/// replaced right after its first turn, for what an earlier process had done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_is_started_again_is_not_handed_off_for_earlier_gate_failures() {
    let fx = Fixture::start(no_watcher(gate_config(true, 5))).await;
    fx.spawn("worker-1").await;
    fx.submit("worker-1", "RED 1\n").await;
    fx.submit("worker-1", "RED 2\n").await;
    assert_eq!(fx.telemetry("worker-1").await.consecutive_gate_failures, 2);

    // By the next daemon, and by the same one.
    let fx = fx.restart().await;
    for _ in 0..2 {
        fx.spawn("worker-1").await;
        assert_eq!(fx.telemetry("worker-1").await.consecutive_gate_failures, 0);
        fx.finish_turn("worker-1", false, None).await;
        assert!(fx.triggers().await.is_empty());
        fx.submit("worker-1", &format!("RED {}\n", new_ulid()))
            .await;
        assert_eq!(fx.telemetry("worker-1").await.consecutive_gate_failures, 1);
    }

    // Its own failures count as before.
    fx.submit("worker-1", "RED 5\n").await;
    fx.finish_turn("worker-1", false, None).await;
    let expected = [HandoffTrigger::ConsecutiveGateFailures];
    assert_eq!(fx.triggers().await, expected);
    fx.stop().await;
}

/// 4.6 too: when self-heal has given up on a workspace, the Lead decides, not another process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_failures_hand_nobody_off_once_self_heal_has_given_up() {
    let fx = Fixture::start(no_watcher(gate_config(true, 1))).await;
    fx.spawn("worker-1").await;
    fx.submit("worker-1", "RED 1\n").await;
    let given_up = fx.submit("worker-1", "RED 2\n").await;
    assert_eq!(given_up.phase, SelfHealPhase::Exhausted);
    assert_eq!(fx.telemetry("worker-1").await.consecutive_gate_failures, 2);
    fx.finish_turn("worker-1", false, None).await;
    assert!(fx.triggers().await.is_empty());

    // A full context has nothing to do with it: without a handoff the agent could not go on.
    let window = fx.telemetry("worker-1").await.usage.context_window;
    let full = call(window / 100 * 95, 0);
    fx.finish_turn("worker-1", false, Some(full)).await;
    assert_eq!(fx.triggers().await, [HandoffTrigger::ContextThreshold]);
    fx.stop().await;
}

/// `KNOWN-LIMITS.md` 6.25: the Shadow Gate's own workspace has the index `shadow`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_new_workspace_is_called_shadow() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    let fork = |name: &str| ForkApiRequest {
        workspace: "worker-1".to_string(),
        new_name: name.to_string(),
        agent_id: None,
        role: None,
        compute: None,
    };
    // Windows drops the dots at the end of a file name.
    for name in ["shadow", "Shadow", "SHADOW", "shadow."] {
        let team = fx.team(
            "two",
            vec![
                member("worker-0", "claude", None),
                member(name, "claude", None),
            ],
        );
        for refused in [
            fx.state.spawn_agent(worker(name)).await.map(|_| ()),
            fx.state.fork(fork(name)).map(|_| ()),
            fx.state.team_up(team).await.map(|_| ()),
        ] {
            let refused = refused.expect_err(name).to_string();
            assert!(refused.contains("Shadow Gate"), "{name}: {refused}");
        }
    }
    // Not half a team either.
    let workspaces = || fx.state.store.list_workspaces().expect("list");
    assert_eq!(workspaces().len(), 1, "{:?}", workspaces());
    fx.state.fork(fork("shadow-2")).expect("another name");

    // One from before this rule is still shown, and its work can be taken out of it.
    let old = WorkspaceRecord {
        id: "shadow".to_string(),
        name: "shadow".to_string(),
        path: fx.workspace("worker-1").path.with_file_name("shadow"),
        agent_id: "old".to_string(),
        head_state_id: None,
        port_offset: 900,
        ..fx.workspace("worker-1")
    };
    std::fs::create_dir_all(&old.path).expect("folder");
    fx.state.store.insert_workspace(&old).expect("insert");
    let dashboard: serde_json::Value = fx.get(rly_core::ROUTE_DASHBOARD, &[]).await;
    let listed = dashboard["workspaces"].as_array().expect("workspaces");
    assert!(listed.iter().any(|ws| ws["name"] == "shadow"), "{listed:?}");
    fx.write("shadow", "kept.txt", "kept\n");
    fx.checkpoint("shadow", false);
    let copy = ForkApiRequest {
        workspace: "shadow".to_string(),
        ..fork("rescued")
    };
    fx.state.fork(copy).expect("fork");
    assert!(fx.path("rescued", "kept.txt").is_file());
    fx.stop().await;
}

/// `KNOWN-LIMITS.md` 9.6: nothing followed `GateRunStarted` when the run ended in an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gate_run_that_ends_in_an_error_is_an_event() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;
    fx.write("worker-1", "one.txt", "1\n");
    let node = fx.checkpoint("worker-1", true);
    let mut events = fx.state.events_tx.subscribe();
    let mut gate_events = || -> Vec<DaemonEvent> {
        let mut events = drain(&mut events);
        events.retain(|event| {
            matches!(
                event,
                DaemonEvent::GateRunStarted { .. }
                    | DaemonEvent::GateRunFailed { .. }
                    | DaemonEvent::GateUpdate { .. }
            )
        });
        events
    };

    let shadow = block_gate(&fx);
    fx.state.gate_run().await.expect_err("blocked");
    let shown = fx.state.gate_status().await.expect("status").run_error;
    let shown = shown.expect("the run's error");
    let seen = gate_events();
    assert!(
        matches!(seen[0], DaemonEvent::GateRunStarted { .. }),
        "{seen:?}"
    );
    let failed = DaemonEvent::GateRunFailed {
        error: shown.error,
        state_ids: vec![node.id.clone()],
    };
    assert_eq!(seen[1..], [failed]);

    // A run with a verdict and an error has both events.
    std::fs::remove_file(&shadow).expect("unblock the gate");
    let broken = StateNode {
        id: new_ulid(),
        git_tree_sha: "1234567890123456789012345678901234567890".to_string(),
        workspace_id: "worker-2".to_string(),
        parents: vec![],
        ..node.clone()
    };
    let store = &fx.state.store;
    store.insert_state_node(&broken).expect("insert node");
    fx.state.gate_run().await.expect("a verdict");
    let seen = gate_events();
    let failed = seen.iter().find_map(|event| match event {
        DaemonEvent::GateRunFailed { state_ids, .. } => Some(state_ids.clone()),
        _ => None,
    });
    assert_eq!(failed, Some(vec![broken.id]), "{seen:?}");
    let verdicts = |event: &DaemonEvent| matches!(event, DaemonEvent::GateUpdate { .. });
    assert!(seen.iter().any(verdicts), "{seen:?}");
    fx.stop().await;
}

fn warnings(response: &HookPreEditResponse) -> usize {
    let context = &response.injected_context;
    context.matches(SEMANTIC_ALERT_PREFIX).count()
}

/// `KNOWN-LIMITS.md` 4.4: the same warning came with every edit of the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_is_warned_once_of_a_lease() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-auth").await;
    fx.spawn("worker-checkout").await;
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    fx.touch("worker-auth", SESSION).await;
    let edit = |file: &'static str| fx.pre_edit("worker-checkout", Some(file));

    let first = edit(CHECKOUT).await;
    assert_eq!((first.collisions.len(), warnings(&first)), (1, 1));
    for _ in 0..2 {
        let again = edit(CHECKOUT).await;
        assert_eq!(warnings(&again), 0, "{}", again.injected_context);
        // Programs still see it.
        assert_eq!(again.collisions, first.collisions);
        assert_eq!(again.alerts, first.alerts);
    }
    assert_eq!(fx.messages(CHANNEL_AST_ALERTS).len(), 1);
    // Another file is another warning.
    assert_eq!(warnings(&edit(SESSION).await), 1);
    assert_eq!(warnings(&edit(SESSION).await), 0);

    // The holder of the lease hears once of the coupled change, too.
    fx.write("worker-checkout", CHECKOUT, CHECKOUT_TS_EDITED);
    fx.touch("worker-checkout", CHECKOUT).await;
    let holder = || fx.pre_edit("worker-auth", Some(SESSION));
    assert!(warnings(&holder().await) > 0);
    assert_eq!(warnings(&holder().await), 0);

    // The next process of the agent has not read it.
    let handoff = fx
        .state
        .handoff_agent(&Caller::Operator, "worker-checkout", forced_handoff());
    handoff.await.expect("handoff");
    assert_eq!(warnings(&edit(CHECKOUT).await), 1);
    assert_eq!(warnings(&edit(CHECKOUT).await), 0);

    // A lease that is taken again is a new one.
    let release = rly_core::LeaseReleaseRequest {
        workspace: "worker-auth".to_string(),
        file_path: Some(SESSION.to_string()),
    };
    leases::release(&fx.state, &release).expect("release");
    assert_eq!(warnings(&edit(CHECKOUT).await), 0);
    fx.touch("worker-auth", SESSION).await;
    assert_eq!(warnings(&edit(CHECKOUT).await), 1);
    fx.stop().await;
}

/// Who cannot be known to have read the warning gets it every time: a caller that is no agent of
/// this daemon, and `agy`, which drops what it is told before an edit and asks again after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warning_that_may_not_have_been_read_is_repeated() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-auth").await;
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    fx.touch("worker-auth", SESSION).await;
    let on_agy = rly_core::SpawnAgentRequest {
        cli: "agy".to_string(),
        ..worker("on-agy")
    };
    fx.state.spawn_agent(on_agy).await.expect("spawn");
    fx.spawn("gone").await;
    fx.mock.agents.write().await.remove("gone");
    for agent in ["on-agy", "gone"] {
        for _ in 0..2 {
            let answer = fx.pre_edit(agent, Some(CHECKOUT)).await;
            assert_eq!(warnings(&answer), 1, "{agent}");
        }
    }
    fx.stop().await;
}

/// An edit that is refused says why every time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_edit_always_has_its_warning() {
    let mut config = no_watcher(lease_config());
    config.semantic.block_on_collision = true;
    let fx = Fixture::start(config).await;
    fx.spawn("worker-auth").await;
    fx.spawn("worker-checkout").await;
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    fx.touch("worker-auth", SESSION).await;
    for _ in 0..2 {
        let answer = fx.pre_edit("worker-checkout", Some(CHECKOUT)).await;
        assert_eq!((answer.allow, warnings(&answer)), (false, 1));
    }
    fx.stop().await;
}

/// `KNOWN-LIMITS.md` 4.5: a note that somebody posted was shown before every edit from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_on_the_alert_channel_is_shown_for_a_while_or_for_its_file() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-1").await;
    let minute = 60_000;
    let note = |from: &str, age_ms: u64, body: &str| AgentMessage {
        id: new_ulid(),
        channel: CHANNEL_AST_ALERTS.to_string(),
        from_agent: from.to_string(),
        state_node_id: String::new(),
        pinned: false,
        body: body.to_string(),
        timestamp_ms: now_ms() - age_ms,
    };
    for message in [
        note("lead", 29 * minute, "new note"),
        note("lead", 31 * minute, "old note"),
        note(
            "lead",
            31 * minute,
            "I am changing `src\\auth\\session.ts`.",
        ),
        note("lead", 31 * minute, "see checkout.ts:12, please"),
        note("lead", 31 * minute, "(.github/workflows/ci.yml)"),
        note(
            "lead",
            31 * minute,
            "not lib/auth/session.ts or session.tsx",
        ),
    ] {
        fx.state.store.insert_message(&message).expect("insert");
    }
    let shown = |file: Option<&'static str>| {
        let fx = &fx;
        async move {
            let answer = fx.pre_edit("worker-1", file).await;
            let bodies: Vec<String> = answer.alerts.into_iter().map(|m| m.body).collect();
            for body in &bodies {
                assert!(answer.injected_context.contains(body), "{body}");
            }
            assert!(!answer.injected_context.contains("old note"));
            bodies
        }
    };
    assert_eq!(
        shown(Some(SESSION)).await,
        ["I am changing `src\\auth\\session.ts`.", "new note"]
    );
    assert_eq!(
        shown(Some(CHECKOUT)).await,
        ["see checkout.ts:12, please", "new note"]
    );
    let hidden = ".github/workflows/ci.yml";
    assert_eq!(
        shown(Some(hidden)).await,
        ["(.github/workflows/ci.yml)", "new note"]
    );
    assert_eq!(shown(Some("notes.txt")).await, ["new note"]);
    assert_eq!(shown(None).await, ["new note"]);

    // Old ones do not take the places of those that are shown, and Relay's own have their own rule.
    let own = note(SOFT_LEASE_AGENT, 31 * minute, "of Relay");
    fx.state.store.insert_message(&own).expect("insert");
    for _ in 0..25 {
        let old = note("lead", 40 * minute, "old note");
        fx.state.store.insert_message(&old).expect("insert");
    }
    assert_eq!(shown(None).await, ["of Relay", "new note"]);
    fx.stop().await;
}

pub(crate) fn switch(cli: &str) -> ApiComputeRequest {
    let request = json!({ "cli": cli, "model": "m" });
    serde_json::from_value(request).expect("compute request")
}

impl Fixture {
    async fn last_args(&self) -> String {
        let respawned = self.mock.respawned.read().await;
        let args = respawned.last().and_then(|s| s.extra_args.clone());
        args.expect("arguments").join(" ")
    }

    async fn last_program(&self) -> Option<std::path::PathBuf> {
        let respawned = self.mock.respawned.read().await;
        respawned
            .last()
            .expect("handoff")
            .cli_binary_override
            .clone()
    }
}

/// `KNOWN-LIMITS.md` 6.20: after a restart of `rlyd` a switch did not know the mode that the
/// blueprint gives the agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_after_a_restart_knows_the_permission_mode_of_the_blueprint() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let modes = vec![
        member("worker-1", "claude", Some("accept-edits")),
        member("worker-2", "claude", Some("accept-edits")),
    ];
    let team = fx.team("pair", modes);
    fx.state.team_up(team).await.expect("team up");
    // Started by hand since, without a mode: that of the blueprint is no longer its own.
    fx.spawn("worker-2").await;
    let agents = fx.mock.agents.read().await.clone();

    let mut fx = fx.restart().await;
    for _ in 0..2 {
        for (agent, expected) in [("worker-1", "--mode accept-edits"), ("worker-2", "")] {
            // As the real runtime, which starts one that it does not know from its workspace.
            let mut ended = agents[agent].clone();
            (ended.status, ended.pid) = (rly_core::AgentStatus::Stopped, None);
            fx.mock
                .agents
                .write()
                .await
                .insert(agent.to_string(), ended);
            let switched = fx.state.compute_switch_agent(agent, switch("agy")).await;
            switched.expect("switch");
            assert_eq!(fx.last_args().await, expected, "{agent}");
        }
        fx = fx.restart().await;
    }
    fx.stop().await;
}

/// 6.20 too: the program that an agent was started with is one of its CLI. On a switch to another
/// CLI it was started with that one's arguments.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_to_another_cli_leaves_the_program_of_the_old_one_behind() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let program = |name: &str| Some(Path::new("/opt").join(name));
    let start = rly_core::SpawnAgentRequest {
        cli_binary_override: program("my-claude"),
        ..worker("worker-1")
    };
    assert_eq!(start.cli, "claude");
    fx.state.spawn_agent(start).await.expect("spawn");
    let to = |request: ApiComputeRequest| {
        let fx = &fx;
        async move {
            let switched = fx.state.compute_switch_agent("worker-1", request).await;
            switched.expect("switch");
            fx.last_program().await
        }
    };

    assert_eq!(to(switch("Claude")).await, program("my-claude"));
    assert_eq!(to(switch("agy")).await, None);
    // Nor does it come back.
    assert_eq!(to(switch("claude")).await, None);
    let asked = ApiComputeRequest {
        cli_binary_override: program("my-agy"),
        ..switch("agy")
    };
    assert_eq!(to(asked).await, program("my-agy"));
    // A plain handoff stays on the CLI and keeps it.
    let handoff = fx
        .state
        .handoff_agent(&Caller::Operator, "worker-1", forced_handoff());
    handoff.await.expect("handoff");
    assert_eq!(fx.last_program().await, program("my-agy"));
    fx.stop().await;
}

/// The run that the gate worker makes by itself every five minutes after the quick ones, here
/// every few milliseconds. Nobody asks for any of these runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gate_goes_on_trying_after_its_quick_retries() {
    let fx = Fixture::start(no_watcher(gate_config(true, 3))).await;
    let slow = Duration::from_millis(300);
    *leases::lock(&fx.state.gate_retry) = RetryDelays {
        quick: Duration::from_millis(20),
        slow,
    };
    fx.spawn("worker-1").await;
    let shadow = block_gate(&fx);
    fx.write("worker-1", "one.txt", "1\n");
    let node = fx.checkpoint("worker-1", true);

    // The first run, three quick retries, and three slow ones.
    let error = wait_for_attempts(&fx, 7).await;
    assert_eq!(error["state_ids"], json!([node.id]));
    let next = error["next_attempt_at_ms"].as_u64().expect("a next one");
    let failed = error["failed_at_ms"].as_u64().expect("a time");
    assert!(next >= failed + slow.as_millis() as u64, "{error}");
    // Reported once, not with every retry.
    assert_eq!(fx.self_heal_events().len(), 1);

    std::fs::remove_file(&shadow).expect("unblock the gate");
    eventually("a verdict", || async {
        let node = fx.state.store.get_state_node(&node.id).expect("get")?;
        node.verification.is_integrated().then_some(())
    })
    .await;
    eventually("no error", || async {
        run_error(&fx).await.is_null().then_some(())
    })
    .await;
    fx.stop().await;
}
