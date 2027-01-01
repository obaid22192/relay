//! Wave 4 daemon tests: gauge-based context telemetry, state that survives a restart, leftover
//! and interrupted gate queues, pre-edit alert scoping, and promotion through the daemon.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use axum::response::IntoResponse;
use reqwest::StatusCode;
use rly_core::{
    new_ulid, write_default_config, AgentRole, ApiErrorBody, ApiHandoffRequest, Caller,
    ContextPolicy, GitCliPlumbing, GitPlumbing, GovernanceMode, HandoffTrigger,
    HookPreEditResponse, LeaseReleaseRequest, LeaseReleaseResponse, PromoteApiRequest,
    PromoteResult, RelayConfig, RlyError, SelfHealPhase, StateStore, StreamEvent, TelemetryConfig,
    TelemetryIngestRequest, TelemetryIngestResponse, TokenUsage, VerificationState,
    WorkspaceStatus, CHANNEL_GATE_EVENTS, CHANNEL_HANDOFFS, DAEMON_NS_OPEN_PROMPTS,
    DAEMON_NS_RELEASED_FILES, DAEMON_NS_SELF_HEAL, RELAY_CONFIG_FILE, ROUTE_GATE_RUN,
    ROUTE_LEASES_RELEASE, ROUTE_PROMOTE, RPC_PROMOTE, SEMANTIC_ALERT_PREFIX,
};
use rly_runtime::is_pid_alive;
use serde_json::json;
use tempfile::TempDir;

use crate::routes::ApiError;
use crate::selfheal::SELF_HEAL_TAG;
use crate::slice3_tests::{
    eventually, gate_config, lease_config, no_watcher, open_to_the_gate, small_usage, Fixture,
    CHECKOUT, CHECKOUT_TS_EDITED, SESSION, SESSION_TS_EDITED,
};
use crate::telemetry::CONTEXT_POLICY_AGENT;
use crate::tests::run_git;

/// One model call: `context` tokens in the window, of which `cached` were resent from the cache.
pub(crate) fn call(context: u64, cached: u64) -> TokenUsage {
    TokenUsage {
        input_tokens: context - cached - 500,
        output_tokens: 500,
        cache_read_tokens: cached,
        cache_write_tokens: 0,
        context_window: 0,
        cost_usd: 0.01,
        context_used: context,
    }
}

/// Usage that only moves billing counters.
fn billing(tokens: u64) -> TokenUsage {
    TokenUsage {
        input_tokens: tokens,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        context_window: 0,
        cost_usd: 0.0,
        context_used: 0,
    }
}

fn windows(default: u64, configured: &[(&str, u64)]) -> RelayConfig {
    RelayConfig {
        telemetry: TelemetryConfig {
            default_context_window: default,
            context_windows: configured
                .iter()
                .map(|(model, window)| (model.to_string(), *window))
                .collect::<BTreeMap<_, _>>(),
        },
        ..no_watcher(lease_config())
    }
}

pub(crate) fn close(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() < 1e-6
}

impl Fixture {
    /// Emit stream events and wait until the daemon has handled all of them.
    pub(crate) async fn stream(&self, agent: &str, events: impl IntoIterator<Item = StreamEvent>) {
        let mut seen = self.state.events_tx.subscribe();
        for event in events {
            self.mock.emit_stream(agent, event);
        }
        let marker = StreamEvent::AssistantText {
            text: "events handled".to_string(),
            is_delta: false,
        };
        self.mock.emit_stream(agent, marker.clone());
        eventually("stream events handled", || {
            let handled = crate::slice3_tests::drain(&mut seen).iter().any(|e| {
                matches!(e, rly_core::DaemonEvent::AgentStream { stream, .. } if *stream == marker)
            });
            async move { handled.then_some(()) }
        })
        .await;
    }

    pub(crate) async fn telemetry(&self, agent: &str) -> rly_core::AgentTelemetry {
        let map = self.state.telemetry.read().await;
        map.get(agent).cloned().expect("telemetry")
    }

    async fn ingest(&self, agent: &str, usage: TokenUsage) -> TelemetryIngestResponse {
        self.post(
            &format!("/api/v1/agents/{agent}/telemetry"),
            &TelemetryIngestRequest {
                usage: Some(usage),
                gate_failed: None,
                summary: None,
            },
        )
        .await
    }

    async fn ingest_gate_failure(&self, agent: &str) {
        let _: TelemetryIngestResponse = self
            .post(
                &format!("/api/v1/agents/{agent}/telemetry"),
                &TelemetryIngestRequest {
                    usage: None,
                    gate_failed: Some(true),
                    summary: None,
                },
            )
            .await;
    }

    async fn handoffs(&self) -> usize {
        self.mock.handoff_calls.read().await.len()
    }

    pub(crate) fn rows(&self, namespace: &str) -> Vec<(String, String)> {
        let rows = self.state.store.list_daemon_state(namespace);
        rows.expect("list daemon state")
    }

    /// Stop this daemon and start another one with `config` on the same repo.
    pub(crate) async fn restart_with(self, config: &RelayConfig) -> Self {
        let repo = self.stop().await;
        replace_config(repo.path(), config);
        Self::start_in(repo).await
    }

    pub(crate) async fn restart(self) -> Self {
        Self::start_in(self.stop().await).await
    }

    pub(crate) async fn error_of<B: serde::Serialize>(
        &self,
        route: &str,
        body: &B,
    ) -> (StatusCode, String) {
        let res = self.post_raw(route, body).await;
        let status = res.status();
        let error: ApiErrorBody = res.json().await.expect("error body");
        (status, error.code.expect("error code"))
    }
}

/// `write_default_config` leaves an existing file alone.
pub(crate) fn replace_config(repo_root: &Path, config: &RelayConfig) {
    fs::remove_file(repo_root.join(RELAY_CONFIG_FILE)).expect("remove config");
    write_default_config(repo_root, config).expect("write config");
}

fn usage(usage: TokenUsage) -> StreamEvent {
    StreamEvent::Usage { usage }
}

// ---------------------------------------------------------------------------------------------
// Context telemetry
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_call_turn_is_measured_by_its_gauge() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-1").await;

    // Five calls resend a context of ~46k: 220k tokens billed, more than the whole window.
    let calls = [
        call(42_000, 0),
        call(43_000, 42_000),
        call(44_000, 43_000),
        call(45_000, 44_000),
        call(46_000, 45_000),
    ];
    fx.stream("worker-1", calls.map(usage)).await;
    fx.finish_turn("worker-1", false, None).await;

    let tel = fx.telemetry("worker-1").await;
    assert_eq!(tel.usage.context_used, 46_000);
    assert_eq!(tel.usage.billed_tokens(), 220_000);
    assert!((tel.usage.cost_usd - 0.05).abs() < 1e-9);
    assert_eq!(tel.usage.context_window, 200_000);
    assert!(close(tel.utilization, 0.23), "{}", tel.utilization);
    assert!(!tel.warn_triggered && !tel.compact_triggered);

    // Billing-only events, from the stream or the API, leave the gauge alone.
    fx.stream("worker-1", [usage(billing(500_000))]).await;
    fx.finish_turn("worker-1", false, Some(billing(500_000)))
        .await;
    let posted = fx.ingest("worker-1", billing(500_000)).await;
    assert!(posted.handoff.is_none());
    assert_eq!(posted.telemetry.usage.billed_tokens(), 1_720_000);
    assert!(close(posted.telemetry.utilization, 0.23));
    assert_eq!(fx.handoffs().await, 0);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_waits_for_the_end_of_the_turn_and_resets_the_gauge() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-1").await;

    fx.stream("worker-1", [usage(call(150_000, 0))]).await;
    let tel = fx.telemetry("worker-1").await;
    assert!(tel.warn_triggered && !tel.compact_triggered);

    fx.stream("worker-1", [usage(call(176_000, 150_000))]).await;
    let tel = fx.telemetry("worker-1").await;
    assert!(tel.compact_triggered && close(tel.utilization, 0.88));
    assert_eq!(fx.handoffs().await, 0, "the turn is still running");

    // The old process reports once more while it is being replaced.
    *fx.mock.last_words.write().await = vec![
        usage(call(178_000, 176_000)),
        StreamEvent::TurnComplete {
            session_id: Some("old".to_string()),
            result_text: None,
            usage: Some(call(178_000, 176_000)),
            is_error: false,
        },
    ];
    fx.finish_turn("worker-1", false, None).await;
    let calls = fx.mock.handoff_calls.read().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].trigger, HandoffTrigger::ContextThreshold);

    let tel = fx.telemetry("worker-1").await;
    assert_eq!(tel.handoff_count, 1);
    assert_eq!(tel.usage.context_used, 0, "{:?}", tel.usage);
    assert_eq!(tel.usage.context_window, 200_000);
    assert!(close(tel.utilization, 0.0));
    assert!(!tel.warn_triggered && !tel.compact_triggered);
    assert_ne!(tel.session_id.as_deref(), Some("old"));

    // The new process is measured from scratch.
    fx.stream("worker-1", [usage(call(20_000, 0))]).await;
    fx.finish_turn("worker-1", false, None).await;
    assert!(close(fx.telemetry("worker-1").await.utilization, 0.1));
    assert_eq!(fx.handoffs().await, 1);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn billing_goes_on_across_handoffs_and_respawns() {
    let fx = Fixture::start(windows(100_000, &[])).await;
    fx.spawn("worker-1").await;
    let billed = |tel: &rly_core::AgentTelemetry, tokens: u64, calls: u32| {
        assert_eq!(tel.usage.billed_tokens(), tokens, "{:?}", tel.usage);
        let cost = f64::from(calls) * 0.01;
        assert!((tel.usage.cost_usd - cost).abs() < 1e-9, "{:?}", tel.usage);
    };
    let starts_over = |tel: &rly_core::AgentTelemetry| {
        assert_eq!(
            (tel.usage.context_used, tel.usage.context_window),
            (0, 100_000)
        );
        assert!(close(tel.utilization, 0.0));
        assert!(!tel.warn_triggered && !tel.compact_triggered);
    };

    // The turn that fills the context, and one more call that is billed during the handoff.
    let full = call(180_000, 0);
    *fx.mock.last_words.write().await = vec![usage(call(190_000, 180_000))];
    fx.stream("worker-1", [usage(call(20_000, 0))]).await;
    fx.finish_turn("worker-1", false, Some(full)).await;
    fx.stream("worker-1", []).await;
    let tel = fx.telemetry("worker-1").await;
    assert_eq!(tel.handoff_count, 1);
    billed(&tel, 390_000, 3);
    starts_over(&tel);

    // Without a gauge, only the bill of the new process counts as its context.
    let tel = fx.ingest("worker-1", billing(50_000)).await;
    assert!(tel.handoff.is_none());
    billed(&tel.telemetry, 440_000, 3);
    assert!(close(tel.telemetry.utilization, 0.5));
    let tel = fx.ingest("worker-1", call(80_000, 0)).await;
    assert!(tel.handoff.is_none() && tel.telemetry.warn_triggered);

    // The same for an agent that is stopped and spawned again.
    fx.state.stop_agent("worker-1").await.expect("stop agent");
    fx.spawn("worker-1").await;
    let tel = fx.telemetry("worker-1").await;
    billed(&tel, 520_000, 4);
    starts_over(&tel);
    let tel = fx.ingest("worker-1", billing(10_000)).await;
    assert!(tel.handoff.is_none() && close(tel.telemetry.utilization, 0.1));
    assert_eq!(fx.handoffs().await, 1);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thresholds_are_inclusive_and_follow_the_gauge_down() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-1").await;

    // Just below: a warning, which the CLI resolves by compacting its own context.
    fx.stream("worker-1", [usage(call(169_999, 0))]).await;
    fx.finish_turn("worker-1", false, None).await;
    assert!(fx.telemetry("worker-1").await.warn_triggered);
    fx.stream("worker-1", [usage(call(30_000, 0))]).await;
    assert!(!fx.telemetry("worker-1").await.warn_triggered);
    fx.finish_turn("worker-1", false, None).await;
    assert_eq!(fx.handoffs().await, 0);

    // 85% exactly, first seen when the turn ends.
    fx.finish_turn("worker-1", false, Some(call(170_000, 0)))
        .await;
    assert_eq!(fx.handoffs().await, 1);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_window_comes_from_the_cli_then_the_config() {
    let config = windows(100_000, &[("big", 1_000_000), ("big-lite", 400_000)]);
    let fx = Fixture::start(config).await;
    fx.spawn("worker-1").await;
    let utilization = |response: TelemetryIngestResponse| {
        assert!(response.handoff.is_none());
        response.telemetry.utilization
    };

    // Unknown model: the default window.
    assert!(close(
        utilization(fx.ingest("worker-1", call(40_000, 0)).await),
        0.4
    ));
    // The same for a client that does not mention the window at all.
    let silent: TelemetryIngestResponse = fx
        .post(
            "/api/v1/agents/worker-1/telemetry",
            &json!({"usage": {"input_tokens": 0, "output_tokens": 0, "context_used": 50_000}}),
        )
        .await;
    assert_eq!(silent.telemetry.usage.context_window, 100_000);
    assert!(close(utilization(silent), 0.5));
    fx.ingest("worker-1", call(40_000, 0)).await;
    // The session discloses which model it really runs.
    let init = |model: &str| StreamEvent::SessionInit {
        session_id: "s".to_string(),
        model: Some(model.to_string()),
        cli: "claude".to_string(),
    };
    fx.stream("worker-1", [init("BIG-lite-2")]).await;
    assert!(close(fx.telemetry("worker-1").await.utilization, 0.1));
    fx.stream("worker-1", [init("big-2")]).await;
    assert!(close(fx.telemetry("worker-1").await.utilization, 0.04));

    // What the CLI reports wins, also for later usage that does not repeat it.
    let mut reported = call(40_000, 0);
    reported.context_window = 160_000;
    assert!(close(
        utilization(fx.ingest("worker-1", reported).await),
        0.25
    ));
    assert!(close(
        utilization(fx.ingest("worker-1", call(80_000, 0)).await),
        0.5
    ));

    // A new process has not disclosed its model yet, but it runs on the same compute.
    let mut full = call(150_000, 0);
    full.context_window = 160_000;
    assert!(fx.ingest("worker-1", full).await.handoff.is_some());
    assert!(close(
        utilization(fx.ingest("worker-1", call(40_000, 0)).await),
        0.25
    ));
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_without_a_gauge_falls_back_to_billed_tokens() {
    let fx = Fixture::start(windows(100_000, &[])).await;
    fx.spawn("worker-1").await;
    let first = fx.ingest("worker-1", billing(50_000)).await;
    assert!(first.handoff.is_none() && close(first.telemetry.utilization, 0.5));
    assert!(fx
        .ingest("worker-1", billing(40_000))
        .await
        .handoff
        .is_some());
    let fresh = fx.ingest("worker-1", billing(10_000)).await;
    assert!(fresh.handoff.is_none() && close(fresh.telemetry.utilization, 0.1));
    fx.stop().await;
}

// ---------------------------------------------------------------------------------------------
// Context handoffs that cannot help
// ---------------------------------------------------------------------------------------------

/// Window that the `claude` of these tests reports, at the end of a turn as the real one does.
const REPORTED_WINDOW: u64 = 1_000_000;

impl Fixture {
    async fn compact_at(&self, agent: &str, compact_at: f32) {
        let mut policies = self.state.agent_policies.write().await;
        let policy = policies.get_mut(agent).expect("policy of a spawned agent");
        policy.context_policy = Some(ContextPolicy {
            warn_at: compact_at / 2.0,
            compact_at,
            strategy: "auto_handoff_respawn".to_string(),
        });
    }

    /// One turn whose model calls leave `contexts` in the window.
    async fn turn(&self, agent: &str, contexts: &[u64]) {
        let init = StreamEvent::SessionInit {
            session_id: "s".to_string(),
            model: Some("claude-haiku-5-5".to_string()),
            cli: "claude".to_string(),
        };
        let calls = contexts.iter().map(|context| usage(call(*context, 0)));
        self.stream(agent, std::iter::once(init).chain(calls)).await;
        let closing = TokenUsage {
            context_window: REPORTED_WINDOW,
            context_used: *contexts.last().expect("a model call"),
            ..billing(0)
        };
        self.finish_turn(agent, false, Some(closing)).await;
    }

    pub(crate) async fn triggers(&self) -> Vec<HandoffTrigger> {
        let calls = self.mock.handoff_calls.read().await;
        calls.iter().map(|call| call.trigger).collect()
    }

    /// What the daemon said in `channel` about context handoffs.
    fn notices(&self, channel: &str) -> Vec<String> {
        self.messages(channel)
            .into_iter()
            .filter(|message| message.from_agent == CONTEXT_POLICY_AGENT)
            .map(|message| message.body)
            .collect()
    }

    async fn handoff_by(&self, trigger: HandoffTrigger) {
        let request = ApiHandoffRequest {
            pinned_objective: None,
            summary: None,
            ruled_out_paths: vec![],
            next_actions: vec![],
            trigger: Some(trigger),
            force: false,
        };
        self.state
            .handoff_agent(&Caller::Operator, "worker-1", request)
            .await
            .expect("handoff");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_context_handoff_that_does_not_help_is_not_repeated() {
    use HandoffTrigger::{
        AgentRequested, ComputeEscalation, ConsecutiveGateFailures, ContextThreshold, UserRequested,
    };

    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("lead-1").await;
    let mut agents = fx.mock.agents.write().await;
    agents.get_mut("lead-1").expect("lead").role = AgentRole::Lead;
    drop(agents);
    fx.spawn("worker-1").await;
    fx.compact_at("worker-1", 0.01).await;

    // As seen live: every new process runs its "Resume work" turn, which alone is over 1%.
    for _ in 0..5 {
        fx.turn("worker-1", &[44_000, 46_000]).await;
    }
    assert_eq!(fx.triggers().await, [ContextThreshold]);
    let notices = fx.notices(CHANNEL_HANDOFFS);
    assert_eq!(notices.len(), 1, "{notices:?}");
    for part in ["`worker-1`", "44000", "10000", "1.0%", "rly handoff"] {
        assert!(notices[0].contains(part), "no {part}: {}", notices[0]);
    }
    assert_eq!(fx.notices("dm:lead-1"), notices);
    assert!(fx.telemetry("worker-1").await.compact_triggered);
    assert!(fx.telemetry("worker-1").await.auto_handoff_off);
    assert!(!fx.telemetry("lead-1").await.auto_handoff_off);

    // Gate failures still hand it off. That, or the agent's own wish, changes nothing about it.
    for _ in 0..2 {
        fx.ingest_gate_failure("worker-1").await;
    }
    fx.turn("worker-1", &[44_000]).await;
    fx.handoff_by(AgentRequested).await;
    fx.turn("worker-1", &[44_000]).await;
    let mut expected = vec![ContextThreshold, ConsecutiveGateFailures, AgentRequested];
    assert_eq!(fx.triggers().await, expected);
    assert_eq!(fx.notices(CHANNEL_HANDOFFS).len(), 1);

    // Nor does a person's: the fresh session is as full as the others.
    fx.handoff_by(UserRequested).await;
    for _ in 0..3 {
        fx.turn("worker-1", &[44_000]).await;
    }
    expected.push(UserRequested);
    assert_eq!(fx.triggers().await, expected);
    assert_eq!(fx.notices(CHANNEL_HANDOFFS).len(), 1);

    // Another model may have another window, so it is tried again, and found useless once more.
    let switch = serde_json::json!({ "cli": "claude", "model": "other" });
    let switch = serde_json::from_value(switch).expect("compute request");
    let switched = fx.state.compute_switch_agent("worker-1", switch).await;
    switched.expect("switch");
    assert!(!fx.telemetry("worker-1").await.auto_handoff_off);
    for _ in 0..3 {
        fx.turn("worker-1", &[44_000]).await;
    }
    expected.extend([ComputeEscalation, ContextThreshold]);
    assert_eq!(fx.triggers().await, expected);
    assert_eq!(fx.notices(CHANNEL_HANDOFFS).len(), 2);

    // The next daemon still shows it.
    let fx = fx.restart().await;
    assert!(fx.telemetry("worker-1").await.auto_handoff_off);
    let mut expected = Vec::new();

    // A new start turns it on, here with a policy that leaves room.
    fx.spawn("worker-1").await;
    assert!(!fx.telemetry("worker-1").await.auto_handoff_off);
    fx.compact_at("worker-1", 0.1).await;
    fx.turn("worker-1", &[44_000, 90_000]).await;
    assert_eq!(fx.triggers().await, expected);
    fx.turn("worker-1", &[101_000]).await;
    expected.push(ContextThreshold);
    assert_eq!(fx.triggers().await, expected);
    assert_eq!(fx.notices(CHANNEL_HANDOFFS).len(), 2);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_fills_its_context_is_handed_off_every_time() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-1").await;
    for handoffs in 1..=3 {
        fx.turn("worker-1", &[45_000, 300_000]).await;
        assert_eq!(fx.handoffs().await, handoffs - 1);
        fx.turn("worker-1", &[600_000, 860_000]).await;
        assert_eq!(fx.handoffs().await, handoffs);
    }
    // Also in the very turn that resumes the work.
    fx.turn("worker-1", &[45_000, 860_000]).await;
    assert_eq!(fx.handoffs().await, 4);
    assert!(fx.notices(CHANNEL_HANDOFFS).is_empty());
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_threshold_just_above_a_fresh_session_leaves_no_room_either() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-1").await;
    // 50k: a fresh session is below it, but not after its first turn.
    fx.compact_at("worker-1", 0.05).await;
    for _ in 0..4 {
        fx.turn("worker-1", &[44_000, 58_000]).await;
    }
    assert_eq!(fx.handoffs().await, 1);
    assert_eq!(fx.notices(CHANNEL_HANDOFFS).len(), 1);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_supervisor_is_not_asked_again_for_a_handoff_that_does_not_help() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-1").await;
    fx.compact_at("worker-1", 0.01).await;
    *fx.state.governance_mode.write().await = GovernanceMode::Supervised;

    fx.turn("worker-1", &[44_000]).await;
    let asked = fx.state.list_approvals().await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    let approved = fx.state.resolve_approval(&asked[0].id, true).await;
    assert!(approved.expect("approve").handoff.is_some());

    for _ in 0..3 {
        fx.turn("worker-1", &[44_000]).await;
    }
    assert_eq!(fx.state.list_approvals().await.len(), 1);
    assert_eq!(fx.handoffs().await, 1);
    assert_eq!(fx.notices(CHANNEL_HANDOFFS).len(), 1);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_the_cli_reported_holds_for_later_sessions_of_the_model() {
    let fx = Fixture::start(windows(200_000, &[("configured", 400_000)])).await;
    fx.spawn("worker-1").await;
    let seen = |tel: rly_core::AgentTelemetry| (tel.usage.context_used, tel.usage.context_window);

    // Nothing is known about the model until the first turn ends.
    let first_call = [usage(call(44_000, 0))];
    fx.stream("worker-1", first_call.clone()).await;
    assert_eq!(seen(fx.telemetry("worker-1").await), (44_000, 200_000));
    fx.turn("worker-1", &[46_000]).await;
    assert_eq!(seen(fx.telemetry("worker-1").await), (46_000, 1_000_000));

    // The next process reports its window as late. It is the same model.
    fx.handoff_by(HandoffTrigger::UserRequested).await;
    assert_eq!(seen(fx.telemetry("worker-1").await), (0, 1_000_000));
    fx.stream("worker-1", first_call.clone()).await;
    let tel = fx.telemetry("worker-1").await;
    assert!(close(tel.utilization, 0.044), "{}", tel.utilization);
    fx.spawn("worker-2").await;
    fx.stream("worker-2", first_call).await;
    assert_eq!(seen(fx.telemetry("worker-2").await), (44_000, 1_000_000));

    // Another model may have another window, and what the config says of one still counts.
    for (model, window) in [("other", 200_000), ("configured", 400_000)] {
        let init = StreamEvent::SessionInit {
            session_id: "s".to_string(),
            model: Some(model.to_string()),
            cli: "claude".to_string(),
        };
        fx.stream("worker-2", [init]).await;
        let tel = fx.telemetry("worker-2").await;
        assert_eq!(tel.usage.context_window, window, "{model}");
    }
    fx.stop().await;
}

// ---------------------------------------------------------------------------------------------
// State that survives a restart
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_heal_loop_continues_after_a_restart() {
    let fx = Fixture::start(gate_config(true, 3)).await;
    fx.spawn("worker-1").await;
    let before = fx.submit("worker-1", "RED 1\n").await;
    assert!(before.prompt_delivered && before.attempts == 1);

    let fx = fx.restart().await;
    assert_eq!(fx.heal_status("worker-1").await, Some(before));

    // The respawned agent ends a turn with the prompt of the previous daemon still open.
    fx.spawn("worker-1").await;
    fx.finish_turn("worker-1", false, None).await;
    assert_eq!(fx.ready_checkpoints("worker-1").len(), 1, "nothing changed");
    fx.write("worker-1", "check.txt", "RED 2\n");
    fx.finish_turn("worker-1", false, None).await;
    let second = eventually("second attempt", || async {
        let status = fx.heal_status("worker-1").await?;
        (status.attempts == 2).then_some(status)
    })
    .await;
    assert_eq!(second.phase, SelfHealPhase::AwaitingFix);

    let fx = fx.restart().await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", "check.txt", "GREEN again\n");
    fx.finish_turn("worker-1", false, None).await;
    fx.wait_for_phase("worker-1", SelfHealPhase::Healed).await;
    let last = fx.ready_checkpoints("worker-1").pop().expect("fix");
    assert!(last.intent.contains("attempt 2/3"), "{}", last.intent);

    // A closed loop leaves nothing behind.
    assert!(fx.rows(DAEMON_NS_SELF_HEAL).is_empty());
    assert!(fx.rows(DAEMON_NS_OPEN_PROMPTS).is_empty());
    let fx = fx.restart().await;
    assert_eq!(fx.heal_status("worker-1").await, None);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_loop_stays_exhausted_after_a_restart() {
    let fx = Fixture::start(gate_config(true, 1)).await;
    fx.spawn("worker-1").await;
    fx.submit("worker-1", "RED 1\n").await;
    let exhausted = fx.submit("worker-1", "RED 2\n").await;
    assert_eq!(exhausted.phase, SelfHealPhase::Exhausted);

    let fx = fx.restart().await;
    assert_eq!(fx.heal_status("worker-1").await, Some(exhausted));
    fx.spawn("worker-1").await;
    let again = fx.submit("worker-1", "RED 3\n").await;
    assert_eq!(again.phase, SelfHealPhase::Exhausted);
    assert!(!again.prompt_delivered);
    assert!(fx.mock.prompts.read().await.is_empty());
    let escalations = fx.self_heal_events();
    let escalations = escalations.iter().filter(|e| e.contains("EXHAUSTED"));
    assert_eq!(escalations.count(), 1, "escalated once, not per daemon");

    // Fixed by hand after all.
    fx.submit("worker-1", "GREEN\n").await;
    fx.wait_for_phase("worker-1", SelfHealPhase::Healed).await;
    assert!(fx.rows(DAEMON_NS_SELF_HEAL).is_empty());
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_failing_workspace_of_an_agent_survives_a_restart() {
    let fx = Fixture::start(gate_config(true, 3)).await;
    let workspaces = ["feature-a", "feature-b"];
    for workspace in workspaces {
        fx.spawn_in("worker-1", workspace).await;
    }
    fx.submit("feature-a", "RED 1\n").await;
    fx.submit("feature-a", "RED 2\n").await;
    fx.submit("feature-b", "RED 1\n").await;
    let keys = |fx: &Fixture, namespace: &str| -> Vec<String> {
        fx.rows(namespace).into_iter().map(|row| row.0).collect()
    };
    let attempts = |fx: Fixture| async move {
        let mut found = Vec::new();
        for workspace in workspaces {
            let status = fx.heal_status(workspace).await;
            assert!(status.iter().all(|s| s.agent_id == "worker-1"));
            found.push(status.map(|s| s.attempts));
        }
        (fx, found)
    };

    let (fx, found) = attempts(fx.restart().await).await;
    assert_eq!(found, [Some(2), Some(1)]);
    assert_eq!(keys(&fx, DAEMON_NS_SELF_HEAL), workspaces);
    assert_eq!(keys(&fx, DAEMON_NS_OPEN_PROMPTS), workspaces);

    // Fixing one of them leaves the other one's loop alone.
    fx.spawn_in("worker-1", "feature-a").await;
    fx.write("feature-a", "check.txt", "GREEN again\n");
    fx.finish_turn("worker-1", false, None).await;
    fx.wait_for_phase("feature-a", SelfHealPhase::Healed).await;
    let (fx, found) = attempts(fx.restart().await).await;
    assert_eq!(found, [None, Some(1)]);
    assert_eq!(keys(&fx, DAEMON_NS_SELF_HEAL), ["feature-b"]);
    assert_eq!(keys(&fx, DAEMON_NS_OPEN_PROMPTS), ["feature-b"]);

    fx.spawn_in("worker-1", "feature-b").await;
    fx.write("feature-b", "check.txt", "GREEN again\n");
    fx.finish_turn("worker-1", false, None).await;
    fx.wait_for_phase("feature-b", SelfHealPhase::Healed).await;
    assert!(fx.rows(DAEMON_NS_SELF_HEAL).is_empty());
    assert!(fx.rows(DAEMON_NS_OPEN_PROMPTS).is_empty());
    fx.stop().await;
}

/// Write `check.txt`, checkpoint it, and run the gate with the self-heal loop out of action.
async fn judge_without_loop(fx: &Fixture, workspace: &str, check: &str) -> VerificationState {
    fx.write(workspace, "check.txt", check);
    let node = fx.checkpoint(workspace, true);
    fx.state.gate_run().await.expect("gate run");
    let node = fx.state.store.get_state_node(&node.id).expect("get node");
    node.expect("node exists").verification
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_loops_catch_up_with_verdicts_of_other_gate_runs() {
    let healing = gate_config(false, 3);
    let mut elsewhere = healing.clone();
    elsewhere.gate.self_heal = false;

    let fx = Fixture::start(healing.clone()).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", "check.txt", "RED 1\n");
    fx.checkpoint("worker-1", true);
    fx.state.gate_run().await.expect("gate run");
    let first = fx.heal_status("worker-1").await.expect("status");

    // Rejected again behind the loop's back: it goes on from the newer checkpoint.
    let fx = fx.restart_with(&elsewhere).await;
    assert_eq!(fx.heal_status("worker-1").await, None);
    let verdict = judge_without_loop(&fx, "worker-1", "RED 2\n").await;
    assert!(matches!(verdict, VerificationState::Failed(_)));
    let newest = fx.ready_checkpoints("worker-1").pop().expect("node").id;
    let fx = fx.restart_with(&healing).await;
    let status = fx.heal_status("worker-1").await.expect("status");
    assert_eq!(status.attempts, first.attempts);
    assert_eq!(status.last_failed_state_id.as_ref(), Some(&newest));
    assert_eq!(status.last_diagnostic.expect("diag").state_node_id, newest);
    fx.spawn("worker-1").await;
    fx.write("worker-1", "check.txt", "RED 3\n");
    fx.finish_turn("worker-1", false, None).await;
    assert_eq!(fx.ready_checkpoints("worker-1").len(), 3);
    fx.state.gate_run().await.expect("gate run");
    assert_eq!(
        fx.heal_status("worker-1").await.expect("status").attempts,
        2
    );

    // Integrated behind its back: done.
    let fx = fx.restart_with(&elsewhere).await;
    let verdict = judge_without_loop(&fx, "worker-1", "GREEN 2\n").await;
    assert!(verdict.is_integrated());
    assert_eq!(fx.rows(DAEMON_NS_SELF_HEAL).len(), 1);
    let fx = fx.restart_with(&healing).await;
    assert_eq!(fx.heal_status("worker-1").await, None);
    assert!(fx.rows(DAEMON_NS_SELF_HEAL).is_empty());
    assert!(fx.rows(DAEMON_NS_OPEN_PROMPTS).is_empty());
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_nobody_needs_are_dropped_on_start() {
    let fx = Fixture::start(gate_config(true, 3)).await;
    fx.spawn("worker-2").await;
    fx.spawn("worker-1").await;
    fx.submit("worker-1", "RED 1\n").await;

    // The same rejected checkpoint in an archived workspace.
    let store = &fx.state.store;
    let mut archived = fx.workspace("worker-1");
    archived.id = "worker-old".to_string();
    archived.name = archived.id.clone();
    archived.status = WorkspaceStatus::Archived;
    store.insert_workspace(&archived).expect("insert workspace");
    let mut node = fx.ready_checkpoints("worker-1").pop().expect("node");
    let failed_state_id = std::mem::replace(&mut node.id, new_ulid());
    node.workspace_id = archived.id.clone();
    store.insert_state_node(&node).expect("insert node");

    let row_for = |namespace: &str, workspace: &str| {
        let (_, row) = fx.rows(namespace).pop().expect("row");
        if workspace == "worker-1" {
            return row;
        }
        let row = row.replace("worker-1", workspace);
        row.replace(&failed_state_id, &node.id)
    };
    for namespace in [DAEMON_NS_SELF_HEAL, DAEMON_NS_OPEN_PROMPTS] {
        let rows = [
            ("worker-old", row_for(namespace, "worker-old")),
            ("worker-gone", row_for(namespace, "worker-gone")),
            ("worker-x", "not json".to_string()),
            // Not the workspace it says it is about.
            ("worker-2", row_for(namespace, "worker-1")),
        ];
        for (key, row) in rows {
            store.put_daemon_state(namespace, key, &row).expect("put");
        }
    }
    for (key, mark) in [
        ("worker-1\nno-such-file.txt", "null"),
        ("worker-old\nno-such-file.txt", "null"),
        ("worker-gone\nno-such-file.txt", "null"),
        ("worker-1\nnotes.txt", "17"),
        ("worker-1\ncheck.txt", "not json"),
    ] {
        store
            .put_daemon_state(DAEMON_NS_RELEASED_FILES, key, mark)
            .expect("put");
    }

    let fx = fx.restart().await;
    let keys = |namespace: &str| -> Vec<String> {
        fx.rows(namespace).into_iter().map(|row| row.0).collect()
    };
    assert_eq!(keys(DAEMON_NS_SELF_HEAL), ["worker-1"]);
    assert_eq!(keys(DAEMON_NS_OPEN_PROMPTS), ["worker-1"]);
    assert_eq!(
        keys(DAEMON_NS_RELEASED_FILES),
        ["worker-1\nno-such-file.txt"]
    );
    assert_eq!(fx.heal_status("worker-old").await, None);
    assert_eq!(fx.heal_status("worker-gone").await, None);
    fx.stop().await;
}

async fn release(fx: &Fixture, workspace: &str, file: &str) -> usize {
    let req = LeaseReleaseRequest {
        workspace: workspace.to_string(),
        file_path: Some(file.to_string()),
    };
    let res: LeaseReleaseResponse = fx.post(ROUTE_LEASES_RELEASE, &req).await;
    res.released
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_release_survives_a_restart() {
    let fx = Fixture::start(lease_config()).await;
    fx.spawn("worker-1").await;
    for (file, text) in [(SESSION, SESSION_TS_EDITED), (CHECKOUT, CHECKOUT_TS_EDITED)] {
        fx.write("worker-1", file, text);
        fx.touch("worker-1", file).await;
        assert_eq!(release(&fx, "worker-1", file).await, 1);
    }
    assert_eq!(fx.rows(DAEMON_NS_RELEASED_FILES).len(), 2);

    // Only one of the two files is edited again while no daemon is watching.
    let checkout = fx.path("worker-1", CHECKOUT);
    let repo = fx.stop().await;
    let edited = CHECKOUT_TS_EDITED.replace("order-", "invoice-");
    fs::write(checkout, edited).expect("edit while down");
    let fx = Fixture::start_in(repo).await;
    fx.wait_leased("worker-1", CHECKOUT, true).await;
    // The startup scan goes through the files in order; this one is reported after it.
    fx.write("worker-1", "zz.txt", "new\n");
    fx.wait_leased("worker-1", "zz.txt", true).await;
    let leased = |file: &str| fx.leases_of("worker-1").iter().any(|l| l.file_path == file);
    assert!(!leased(SESSION), "still released");
    assert_eq!(fx.rows(DAEMON_NS_RELEASED_FILES).len(), 1);

    // A new edit leases the file again and ends the release for good.
    let edited = SESSION_TS_EDITED.replace("scope", "tenant");
    fx.write("worker-1", SESSION, &edited);
    fx.wait_leased("worker-1", SESSION, true).await;
    eventually("end of the release", || async {
        let marks = fx.rows(DAEMON_NS_RELEASED_FILES);
        marks.is_empty().then_some(())
    })
    .await;

    // So does asking for the lease explicitly.
    assert_eq!(release(&fx, "worker-1", SESSION).await, 1);
    assert_eq!(fx.rows(DAEMON_NS_RELEASED_FILES).len(), 1);
    assert_eq!(fx.touch("worker-1", SESSION).await.leases.len(), 1);
    assert!(fx.rows(DAEMON_NS_RELEASED_FILES).is_empty());
    fx.stop().await;
}

// ---------------------------------------------------------------------------------------------
// Leftover queue and shutdown
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leftover_queue_is_run_once_on_start() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", "check.txt", "GREEN 2\n");
    let node = fx.checkpoint("worker-1", true);

    // Not without `auto_run`.
    let fx = fx.restart().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fx.state.store.list_ready_queue().expect("queue").len(), 1);

    let fx = fx.restart_with(&gate_config(true, 3)).await;
    let runs = |fx: &Fixture| {
        let runs = fx.state.store.list_verification_runs(Some(&node.id));
        runs.expect("list runs").len()
    };
    // The gate records a run right after the verdict.
    eventually("leftover checkpoint integrated", || async {
        let node = fx.state.store.get_state_node(&node.id).expect("get node")?;
        (node.verification.is_integrated() && runs(&fx) > 0).then_some(())
    })
    .await;

    let fx = fx.restart().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(runs(&fx), 1);
    fx.stop().await;
}

/// Writes its pid to `pid_file`, then takes a minute.
pub(crate) fn slow_check(pid_file: &Path) -> String {
    open_to_the_gate(pid_file.parent().expect("parent"));
    let file = pid_file.display();
    if cfg!(windows) {
        format!(
            "powershell -NoProfile -NonInteractive -Command \
             \"[IO.File]::WriteAllText('{file}', $PID); Start-Sleep 60\""
        )
    } else {
        format!("sh -c 'echo $$ > \"{file}\"; sleep 60; :'")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_cancels_a_running_verification() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("verifier.pid");
    let mut slow = gate_config(false, 3);
    slow.verification.command = slow_check(&pid_file);
    let fx = Fixture::start(slow).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", "check.txt", "GREEN 2\n");
    let node = fx.checkpoint("worker-1", true);

    // Requested by a client that is still waiting for the outcome.
    let lock = fx.handle.operator_lock_info().clone();
    let request = fx
        .client
        .post(format!("{}{ROUTE_GATE_RUN}", lock.base_url()))
        .bearer_auth(&lock.token)
        .send();
    let request = tokio::spawn(request);
    let verifier: u32 = eventually("running verification", || async {
        fs::read_to_string(&pid_file).ok()?.trim().parse().ok()
    })
    .await;
    assert!(is_pid_alive(verifier));

    let started = Instant::now();
    let repo = fx.stop().await;
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(8), "took {elapsed:?}");
    assert!(!is_pid_alive(verifier), "verifier outlived the daemon");
    let response = request.await.expect("join").expect("response");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

    // Not judged and not reported.
    let store = crate::stopping::open_store(repo.path()).expect("open store");
    let stored = store.get_state_node(&node.id).expect("get node");
    let stored = stored.expect("node").verification;
    assert!(matches!(stored, VerificationState::Queued), "{stored:?}");
    let runs = store.list_verification_runs(Some(&node.id));
    assert!(runs.expect("runs").is_empty());
    let messages = store.list_messages(Some(CHANNEL_GATE_EVENTS));
    let messages = messages.expect("messages");
    assert!(!messages.iter().any(|m| m.body.contains(SELF_HEAL_TAG)));
    drop(store);

    replace_config(repo.path(), &gate_config(true, 3));
    let fx = Fixture::start_in(repo).await;
    eventually("interrupted checkpoint integrated", || async {
        let node = fx.state.store.get_state_node(&node.id).expect("get node")?;
        node.verification.is_integrated().then_some(())
    })
    .await;
    fx.stop().await;
}

// ---------------------------------------------------------------------------------------------
// Pre-edit alerts
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_edit_only_shows_alerts_about_the_edited_file() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-auth").await;
    fx.spawn("worker-checkout").await;
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    fx.touch("worker-auth", SESSION).await;

    let coupled = fx.pre_edit("worker-checkout", Some(CHECKOUT)).await;
    assert_eq!((coupled.collisions.len(), coupled.alerts.len()), (1, 1));
    let warnings =
        |res: &HookPreEditResponse| res.injected_context.matches(SEMANTIC_ALERT_PREFIX).count();
    assert_eq!(warnings(&coupled), 1, "{}", coupled.injected_context);

    // The alert is still active, but says nothing about this file.
    for file in ["notes.txt", "src/new.ts"] {
        let unrelated = fx.pre_edit("worker-checkout", Some(file)).await;
        assert!(unrelated.collisions.is_empty() && unrelated.alerts.is_empty());
        assert!(!unrelated.injected_context.contains(SEMANTIC_ALERT_PREFIX));
    }

    // The leased file itself: the earlier alert is about it, and so is the new collision.
    let leased = fx.pre_edit("worker-checkout", Some(SESSION)).await;
    assert_eq!((leased.collisions.len(), leased.alerts.len()), (1, 2));
    assert_eq!(warnings(&leased), 1, "{}", leased.injected_context);

    // Without a file there is nothing to scope by.
    let plain = fx.pre_edit("worker-checkout", None).await;
    assert_eq!(plain.alerts.len(), 2);
    assert!(plain.injected_context.contains(SEMANTIC_ALERT_PREFIX));

    // Once the other agent changes its file, the holder is told too. It collides with nothing.
    fx.write("worker-checkout", CHECKOUT, CHECKOUT_TS_EDITED);
    fx.touch("worker-checkout", CHECKOUT).await;
    let holder = fx.pre_edit("worker-auth", Some(SESSION)).await;
    assert!(holder.allow && holder.collisions.is_empty());
    assert!(!holder.alerts.is_empty());
    assert_eq!(warnings(&holder), holder.alerts.len());
    assert!(holder.injected_context.contains("'worker-checkout' holds"));
    let elsewhere = fx.pre_edit("worker-auth", Some("notes.txt")).await;
    assert_eq!((elsewhere.alerts.len(), warnings(&elsewhere)), (0, 0));
    fx.stop().await;
}

// ---------------------------------------------------------------------------------------------
// Promotion
// ---------------------------------------------------------------------------------------------

pub(crate) fn promote_onto(branch: &str, workspace: Option<&str>) -> PromoteApiRequest {
    PromoteApiRequest {
        workspace: workspace.map(str::to_string),
        target_branch: Some(branch.to_string()),
        team_blueprint: Some("squad".to_string()),
        commit_message: Some("land it".to_string()),
        allow_config_change: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promote_over_rest_and_rpc() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    fx.spawn("worker-1").await;
    let everything = promote_onto("release", None);
    assert_eq!(
        fx.error_of(ROUTE_PROMOTE, &everything).await,
        (StatusCode::CONFLICT, "nothing_to_promote".to_string())
    );
    for unknown in ["nobody", ""] {
        assert_eq!(
            fx.error_of(ROUTE_PROMOTE, &promote_onto("release", Some(unknown)))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }

    fx.write("worker-1", "check.txt", "GREEN 2\n");
    let node = fx.checkpoint("worker-1", true);
    fx.state.gate_run().await.expect("gate run");

    // Onto the checked-out branch only with a clean working tree.
    fs::write(fx.repo.path().join("notes.txt"), "dirty\n").expect("write");
    assert_eq!(
        fx.error_of(ROUTE_PROMOTE, &PromoteApiRequest::default())
            .await,
        (StatusCode::CONFLICT, "dirty_working_tree".to_string())
    );

    let promoted: PromoteResult = fx
        .post(ROUTE_PROMOTE, &promote_onto("release", Some("worker-1")))
        .await;
    assert_eq!(promoted.branch, "release");
    assert_eq!(promoted.promoted_state_ids, [node.id]);
    let git = GitCliPlumbing::new(fx.repo.path()).expect("git");
    assert_eq!(
        git.resolve_ref("refs/heads/release").expect("resolve"),
        Some(promoted.commit_sha)
    );
    let trailer = ("Team-Blueprint".to_string(), "squad".to_string());
    assert!(promoted.trailers.contains(&trailer));

    // The JSON-RPC mirror.
    let again = fx
        .rpc(RPC_PROMOTE, json!({"target_branch": "release"}))
        .await;
    let error = again.error.expect("rpc error").message;
    assert!(error.contains("Nothing to promote"), "{error}");
    fx.write("worker-1", "extra.txt", "more\n");
    let node = fx.checkpoint("worker-1", true);
    fx.state.gate_run().await.expect("gate run");
    let invalid = fx.rpc(RPC_PROMOTE, json!({"target_branch": 1})).await;
    assert_eq!(invalid.error.expect("rpc error").code, -32602);
    let params = json!({"target_branch": "release", "workspace": "worker-1"});
    let response = fx.rpc(RPC_PROMOTE, params).await;
    assert!(response.error.is_none(), "{:?}", response.error);
    let result = response.result.expect("result");
    let result: PromoteResult = serde_json::from_value(result).expect("PromoteResult");
    assert_eq!(result.promoted_state_ids, [node.id]);
    let all = fx.rpc(RPC_PROMOTE, serde_json::Value::Null).await;
    assert!(all.error.expect("rpc error").message.contains("Nothing to"));
    fx.stop().await;
}

#[test]
fn only_promote_conflicts_are_reported_as_such() {
    let status = |err: RlyError| ApiError::from(err).into_response().status();
    let detail = || "detail".to_string();
    assert_eq!(
        status(RlyError::PromoteConflict(detail())),
        StatusCode::CONFLICT
    );
    assert_eq!(
        status(RlyError::Verification(detail())),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicting_selective_promote_is_a_409() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    for (workspace, file) in [("worker-1", "notes.txt"), ("worker-2", "other.txt")] {
        fx.spawn(workspace).await;
        fx.write(workspace, file, "from the worker\n");
        fx.checkpoint(workspace, true);
    }
    fx.state.gate_run().await.expect("gate run");
    fs::write(fx.repo.path().join("notes.txt"), "from upstream\n").expect("write");
    run_git(fx.repo.path(), &["commit", "-am", "upstream change"]);

    assert_eq!(
        fx.error_of(ROUTE_PROMOTE, &promote_onto("release", Some("worker-1")))
            .await,
        (StatusCode::CONFLICT, "promote_conflict".to_string())
    );
    // `release` would start at `HEAD`, which moved since the gate run: refused until re-verified.
    let onto_release = promote_onto("release", Some("worker-2"));
    assert_eq!(
        fx.error_of(ROUTE_PROMOTE, &onto_release).await,
        (StatusCode::CONFLICT, "promote_conflict".to_string())
    );
    fx.state.gate_run().await.expect("re-verification");
    let other: PromoteResult = fx.post(ROUTE_PROMOTE, &onto_release).await;
    assert_eq!(other.promoted_state_ids.len(), 1);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promote_waits_for_the_gate_and_outlives_its_client() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", "check.txt", "GREEN 2\n");
    fx.checkpoint("worker-1", true);
    fx.state.gate_run().await.expect("gate run");

    let gate_run = fx.state.gate_run_lock.lock().await;
    let lock = fx.handle.operator_lock_info();
    let gave_up = fx
        .client
        .post(format!("{}{ROUTE_PROMOTE}", lock.base_url()))
        .bearer_auth(&lock.token)
        .json(&promote_onto("release", None))
        .timeout(Duration::from_millis(500))
        .send()
        .await
        .expect_err("no answer while the gate is running");
    assert!(gave_up.is_timeout());
    let git = GitCliPlumbing::new(fx.repo.path()).expect("git");
    let release = || git.resolve_ref("refs/heads/release").expect("resolve");
    assert_eq!(release(), None);

    drop(gate_run);
    eventually("promotion finished without its client", || async {
        release()
    })
    .await;
    // Recorded as promoted, too.
    let again = promote_onto("release", None);
    let again = fx.error_of(ROUTE_PROMOTE, &again).await;
    assert_eq!(again.1, "nothing_to_promote");
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_failure_handoff_waits_for_the_end_of_the_turn() {
    let fx = Fixture::start(gate_config(true, 3)).await;
    fx.spawn("worker-1").await;
    fx.submit("worker-1", "RED 1\n").await;
    fx.submit("worker-1", "RED 2\n").await;

    fx.stream("worker-1", [usage(small_usage())]).await;
    assert_eq!(fx.handoffs().await, 0, "working on the fix");
    // Also when the turn itself reports no usage.
    fx.finish_turn("worker-1", false, None).await;
    let calls = fx.mock.handoff_calls.read().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].trigger, HandoffTrigger::ConsecutiveGateFailures);
    fx.stop().await;
}
