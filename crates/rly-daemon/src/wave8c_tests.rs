//! Wave 8, second half, round 2: a switch keeps the effort, and a snapshot has what happened
//! before it was asked for.

use rly_core::{
    AgentActivity, ApiComputeRequest, ComputeProfile, DashboardSnapshot, EffortLevel,
    GovernanceMode, LeaseCollisionKind, SemanticAlert, StreamEvent, ROUTE_DASHBOARD,
};
use serde_json::{json, Value};

use crate::slice3_tests::{
    gate_config, lease_config, no_watcher, Fixture, CHECKOUT, SESSION, SESSION_TS_EDITED,
};
use crate::wave6_tests::worker;
use crate::wave8b_tests::switch;

/// `KNOWN-LIMITS.md` 6.20: a switch that named no effort made it `high`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_without_an_effort_keeps_that_of_the_agent() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let start = rly_core::SpawnAgentRequest {
        effort: Some(EffortLevel::Low),
        ..worker("worker-1")
    };
    fx.state.spawn_agent(start).await.expect("spawn");

    for (cli, asked, expected) in [
        ("agy", None, EffortLevel::Low),
        ("claude", Some(EffortLevel::Max), EffortLevel::Max),
        ("claude", None, EffortLevel::Max),
    ] {
        let request = ApiComputeRequest {
            effort: asked,
            ..switch(cli)
        };
        let switched = fx.state.compute_switch_agent("worker-1", request).await;
        assert_eq!(switched.expect("switch").new_compute.effort, expected);
    }

    // Of an agent that has not run since a restart, only the workspace knows it.
    let compute = ComputeProfile {
        effort: EffortLevel::XHigh,
        ..ComputeProfile::default()
    };
    let store = &fx.state.store;
    store
        .update_workspace_compute("worker-1", &compute)
        .expect("compute");
    let fx = fx.restart().await;
    assert!(fx.mock.agents.read().await.is_empty());
    *fx.state.governance_mode.write().await = GovernanceMode::Supervised;
    let switched = fx
        .state
        .compute_switch_agent("worker-1", switch("agy"))
        .await;
    switched.expect_err("waits for an approval");
    let approval = fx.state.list_approvals().await.pop().expect("approval");
    let wanted = approval.requested_compute.expect("compute");
    assert_eq!(
        (wanted.cli.as_str(), wanted.effort),
        ("agy", compute.effort)
    );
    fx.stop().await;
}

/// `KNOWN-LIMITS.md` 9.5: a page that was opened later showed no earlier alert.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_has_the_newest_alerts_from_before_it() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    let snapshot = async |fx: &Fixture| -> Vec<SemanticAlert> {
        let snapshot: DashboardSnapshot = fx.get(ROUTE_DASHBOARD, &[]).await;
        snapshot.recent_alerts
    };
    assert_eq!(snapshot(&fx).await, []);

    fx.spawn("worker-auth").await;
    fx.spawn("worker-checkout").await;
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    fx.touch("worker-auth", SESSION).await;
    fx.pre_edit("worker-checkout", Some(CHECKOUT)).await;
    let alerts = snapshot(&fx).await;
    assert_eq!(alerts.len(), 1);
    let alert = &alerts[0];
    assert_eq!(alert.target_agent_id, "worker-checkout");
    assert_eq!(alert.target_file, CHECKOUT);

    // More than are shown, which an earlier daemon has stored, and in no order.
    for n in (0..60).rev() {
        let old = SemanticAlert {
            id: format!("old-{n:02}"),
            kind: LeaseCollisionKind::ImportCoupled,
            lease_id: format!("lease-{n}"),
            timestamp_ms: 1000 + n,
            ..alert.clone()
        };
        fx.state.store.insert_semantic_alert(&old).expect("insert");
    }
    let fx = fx.restart().await;
    let shown = snapshot(&fx).await;
    let ids: Vec<&str> = shown.iter().map(|alert| alert.id.as_str()).collect();
    let mut expected: Vec<String> = (11..60).map(|n| format!("old-{n:02}")).collect();
    expected.push(alert.id.clone());
    assert_eq!(ids, expected);
    fx.stop().await;
}

fn said(text: &str, is_delta: bool) -> StreamEvent {
    StreamEvent::AssistantText {
        text: text.to_string(),
        is_delta,
    }
}

fn tool(input: Value) -> StreamEvent {
    StreamEvent::ToolUse {
        tool_name: "Write".to_string(),
        tool_use_id: None,
        input,
    }
}

/// 9.5 too: nor what the agents had done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_has_what_each_agent_did_last() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;
    let of = async |agent: &str| -> Vec<StreamEvent> {
        let snapshot: DashboardSnapshot = fx.get(ROUTE_DASHBOARD, &[]).await;
        let all: Vec<AgentActivity> = snapshot.recent_activity;
        assert!(all.iter().all(|a| a.at_ms <= snapshot.generated_at_ms));
        assert!(all.is_sorted_by_key(|a| (a.agent_id.clone(), a.at_ms)));
        let of_agent = all.into_iter().filter(|a| a.agent_id == agent);
        of_agent.map(|a| a.stream).collect()
    };
    assert_eq!(of("worker-1").await, []);

    // `stream` says "events handled" after them.
    let handled = said("events handled", false);
    fx.stream("worker-2", [said("quiet", false)]).await;
    let busy = (0..30).map(|n| said(&format!("step {n}"), false));
    fx.stream("worker-1", busy).await;
    let mut expected: Vec<StreamEvent> = (11..30)
        .map(|n| said(&format!("step {n}"), false))
        .collect();
    expected.push(handled.clone());
    assert_eq!(of("worker-1").await, expected);
    // A busy agent takes nothing from a quiet one.
    assert_eq!(
        of("worker-2").await,
        [said("quiet", false), handled.clone()]
    );

    // A text in pieces is one entry, and long texts are cut, whole files in a tool's input too.
    let pieces = (0..1000).map(|n| said(&format!("{n} "), true));
    fx.stream("worker-1", pieces).await;
    let file = "é".repeat(100_000);
    let input = json!({ "file_path": "src/a.rs", "content": file, "edits": [file], "n": 1 });
    fx.stream("worker-1", [tool(input)]).await;
    let events = of("worker-1").await;
    let [.., StreamEvent::AssistantText { text, is_delta }, _, StreamEvent::ToolUse { input, .. }, _] =
        events.as_slice()
    else {
        panic!("{events:?}");
    };
    assert!(*is_delta && text.starts_with('…') && text.ends_with(" 998 999 "));
    assert_eq!(text.chars().count(), 501);
    assert_eq!(events.len(), 20);
    let content = format!("…{}", "é".repeat(500));
    let short = json!({ "file_path": "src/a.rs", "content": content, "edits": "…", "n": 1 });
    assert_eq!(*input, short);
    fx.stop().await;
}
