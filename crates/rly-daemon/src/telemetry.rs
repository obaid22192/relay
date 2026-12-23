//! Per-agent context/cost telemetry and the `ContextPolicy` handoffs derived from it.
//!
//! Utilization is the context gauge of the latest model call over the model's context window;
//! billing counters only add up to session totals. Usage reported while a turn is running updates
//! the numbers, but handoffs are decided when the turn ends.

use std::sync::Arc;

use rly_core::{
    now_ms, AgentStatus, AgentTelemetry, ApprovalKind, ComputeProfile, ContextPolicy, DaemonEvent,
    GovernanceMode, HandoffOutcome, HandoffRequest, HandoffTrigger, PendingApproval, Result,
    RlyError, StreamEvent, TelemetryConfig, TelemetryIngestRequest, TelemetryIngestResponse,
    TokenUsage,
};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::leases::lock;
use crate::selfheal;
use crate::state::{AgentPolicyRecord, DaemonState, DeferredApprovalAction};

const DEFAULT_WARN_AT: f32 = 0.75;
const DEFAULT_COMPACT_AT: f32 = 0.85;
const DEFAULT_STRATEGY: &str = "auto_handoff_respawn";
const CONSECUTIVE_GATE_FAILURE_THRESHOLD: u32 = 2;

/// What the daemon knows about the context window of an agent's current process.
#[derive(Debug, Clone, Default)]
pub struct SessionWindow {
    pub pid: Option<u32>,
    /// Whether the spawn or handoff that started the process has been booked. Its first events can
    /// be faster.
    pub registered: bool,
    /// Exact model id; `ComputeProfile::model` may be an alias (`opus`) or `default`.
    pub model: Option<String>,
    /// Window size reported by the CLI, `0` until it reports one.
    pub reported: u64,
    /// Tokens billed to the agent's earlier processes, which its totals include.
    pub billed_before: u64,
}

impl SessionWindow {
    fn resolve(&self, config: &TelemetryConfig, compute: &ComputeProfile) -> u64 {
        let reported = Some(self.reported);
        let window = config.resolve_context_window(&compute.model, reported);
        match &self.model {
            Some(model) if window == config.default_context_window => {
                config.resolve_context_window(model, reported)
            }
            _ => window,
        }
    }
}

/// Record what the process `pid` disclosed about its session.
fn note_session(
    state: &DaemonState,
    tel: &mut AgentTelemetry,
    pid: Option<u32>,
    update: impl FnOnce(&mut SessionWindow),
) {
    let mut windows = lock(&state.session_windows);
    let window = windows.entry(tel.agent_id.clone()).or_default();
    if pid.is_some() && window.pid != pid {
        *window = new_session(tel, pid);
    }
    update(window);
}

/// Book the start of `pid`, which replaces the agent's previous process.
pub(crate) fn begin_session(state: &DaemonState, tel: &mut AgentTelemetry, pid: Option<u32>) {
    {
        let mut windows = lock(&state.session_windows);
        let window = windows.entry(tel.agent_id.clone()).or_default();
        if window.registered || pid.is_none() || window.pid != pid {
            *window = new_session(tel, pid);
        }
        window.registered = true;
    }
    refresh_utilization(state, tel);
}

/// Nothing is in the context of a new process, but the agent's bill goes on.
fn new_session(tel: &mut AgentTelemetry, pid: Option<u32>) -> SessionWindow {
    tel.usage.context_used = 0;
    tel.warn_triggered = false;
    tel.compact_triggered = false;
    SessionWindow {
        pid,
        billed_before: tel.usage.billed_tokens(),
        ..SessionWindow::default()
    }
}

/// Usage of an agent that has not reported any yet.
pub(crate) fn fresh_usage(
    state: &DaemonState,
    agent_id: &str,
    compute: &ComputeProfile,
) -> TokenUsage {
    TokenUsage {
        context_window: session_window(state, agent_id).resolve(&state.config.telemetry, compute),
        ..TokenUsage::default()
    }
}

fn session_window(state: &DaemonState, agent_id: &str) -> SessionWindow {
    let windows = lock(&state.session_windows);
    windows.get(agent_id).cloned().unwrap_or_default()
}

/// Add newly reported usage: billing counters accumulate, utilization follows the context gauge.
fn apply_usage(
    state: &DaemonState,
    tel: &mut AgentTelemetry,
    pid: Option<u32>,
    delta: &TokenUsage,
) {
    note_session(state, tel, pid, |window| {
        if delta.context_window > 0 {
            window.reported = delta.context_window;
        }
    });
    tel.usage.accumulate(delta);
    refresh_utilization(state, tel);
}

fn refresh_utilization(state: &DaemonState, tel: &mut AgentTelemetry) {
    let session = session_window(state, &tel.agent_id);
    tel.usage.context_window = session.resolve(&state.config.telemetry, &tel.compute);
    // Without a gauge, what was billed stands in for it: to this process, not to earlier ones.
    let context_used = match tel.usage.context_used {
        0 => tel
            .usage
            .billed_tokens()
            .saturating_sub(session.billed_before),
        gauge => gauge,
    };
    tel.utilization = TokenUsage {
        context_used,
        context_window: tel.usage.context_window,
        ..TokenUsage::default()
    }
    .utilization();
}

/// Add the last usage of a replaced process to the agent's bill. Its context is gone.
async fn book_late_usage(state: &DaemonState, agent_id: &str, usage: &TokenUsage) {
    let mut tel_map = state.telemetry.write().await;
    let Some(tel) = tel_map.get_mut(agent_id) else {
        return;
    };
    let billing = TokenUsage {
        context_used: 0,
        context_window: 0,
        ..usage.clone()
    };
    tel.usage.accumulate(&billing);
    if let Some(window) = lock(&state.session_windows).get_mut(agent_id) {
        window.billed_before = window.billed_before.saturating_add(billing.billed_tokens());
    }
    tel.updated_at_ms = now_ms();
    state.broadcast(DaemonEvent::TelemetryUpdate {
        telemetry: tel.clone(),
    });
}

/// A runtime event and the process it came from.
struct Observed {
    agent_id: String,
    /// The agent's pid when the event arrived.
    pid: Option<u32>,
    event: StreamEvent,
}

/// Spawn the background task that listens to `RuntimeManager::subscribe()`, updates per-agent
/// `AgentTelemetry`, broadcasts `DaemonEvent::AgentStream` & `TelemetryUpdate`, and evaluates
/// context/error-loop policies automatically.
pub fn spawn_stream_listener(state: Arc<DaemonState>) -> JoinHandle<()> {
    let mut events = observe_runtime(&state);
    let mut shutdown_rx = state.shutdown_tx.subscribe();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        debug!("stream listener shutting down");
                        break;
                    }
                }
                observed = events.recv() => {
                    let Some(observed) = observed else {
                        debug!("runtime stream channel closed");
                        break;
                    };
                    handle_stream_event(&state, observed).await;
                }
            }
        }
    })
}

/// Empty the runtime's bounded channel independently of how long the daemon takes to react (a
/// handoff takes seconds), and note each event's process while that is still known.
fn observe_runtime(state: &DaemonState) -> UnboundedReceiver<Observed> {
    let mut stream_rx = state.runtime.subscribe();
    let runtime = state.runtime.clone();
    let (observed_tx, observed_rx) = unbounded_channel();

    tokio::spawn(async move {
        loop {
            let received = tokio::select! {
                _ = observed_tx.closed() => break,
                received = stream_rx.recv() => received,
            };
            match received {
                Ok((agent_id, event)) => {
                    let pid = runtime.get_agent(&agent_id).await.and_then(|a| a.pid);
                    let _ = observed_tx.send(Observed {
                        agent_id,
                        pid,
                        event,
                    });
                }
                Err(RecvError::Lagged(skipped)) => {
                    warn!(
                        skipped,
                        "daemon stream listener lagged behind runtime events"
                    );
                }
                Err(RecvError::Closed) => break,
            }
        }
    });
    observed_rx
}

/// Whether the event's process has been replaced since (handoff, respawn). Its last words say
/// nothing about its successor: a stale gauge would hand the fresh process off right away.
async fn is_from_replaced_process(state: &DaemonState, observed: &Observed) -> bool {
    let current = state.runtime.get_agent(&observed.agent_id).await;
    matches!(
        (observed.pid, current.and_then(|a| a.pid)),
        (Some(then), Some(now)) if then != now
    )
}

async fn handle_stream_event(state: &Arc<DaemonState>, observed: Observed) {
    state.broadcast(DaemonEvent::AgentStream {
        agent_id: observed.agent_id.clone(),
        stream: observed.event.clone(),
    });
    if is_from_replaced_process(state, &observed).await {
        debug!(agent_id = %observed.agent_id, "event of a replaced process");
        if let StreamEvent::Usage { usage }
        | StreamEvent::TurnComplete {
            usage: Some(usage), ..
        } = &observed.event
        {
            book_late_usage(state, &observed.agent_id, usage).await;
        }
        return;
    }
    let (agent_id, pid, event) = (observed.agent_id.as_str(), observed.pid, observed.event);

    let updated_telemetry = {
        if !state.telemetry.read().await.contains_key(agent_id) {
            let info = state.runtime.get_agent(agent_id).await;
            let (ws_id, compute, pid, session_id) = match info {
                Some(i) => (i.workspace_id, i.compute, i.pid, i.session_id),
                None => (agent_id.to_string(), Default::default(), None, None),
            };
            state
                .telemetry
                .write()
                .await
                .entry(agent_id.to_string())
                .or_insert_with(|| AgentTelemetry {
                    session_id,
                    pid,
                    ..state.new_telemetry(agent_id, ws_id, compute)
                });
        }

        let mut tel_map = state.telemetry.write().await;
        let entry = tel_map.get_mut(agent_id).expect("telemetry entry exists");

        let mut changed = false;
        match &event {
            StreamEvent::SessionInit {
                session_id, model, ..
            } => {
                entry.session_id = Some(session_id.clone());
                entry.status = AgentStatus::Running;
                if let Some(model) = model {
                    note_session(state, entry, pid, |window| {
                        window.model = Some(model.clone());
                    });
                    refresh_utilization(state, entry);
                }
                changed = true;
            }
            StreamEvent::Usage { usage } => {
                apply_usage(state, entry, pid, usage);
                changed = true;
            }
            StreamEvent::TurnComplete {
                session_id,
                usage,
                is_error,
                ..
            } => {
                if let Some(sid) = session_id {
                    entry.session_id = Some(sid.clone());
                }
                if let Some(delta) = usage {
                    apply_usage(state, entry, pid, delta);
                }
                entry.status = if *is_error {
                    AgentStatus::Failed
                } else {
                    AgentStatus::Idle
                };
                changed = true;
            }
            StreamEvent::Exited { exit_code } => {
                entry.status = if *exit_code == Some(0) {
                    AgentStatus::Stopped
                } else {
                    AgentStatus::Failed
                };
                entry.pid = None;
                changed = true;
            }
            StreamEvent::AssistantText { .. }
            | StreamEvent::ToolUse { .. }
            | StreamEvent::ToolResult { .. }
            | StreamEvent::Error { .. } => {}
        }

        if changed {
            entry.updated_at_ms = now_ms();
            Some(entry.clone())
        } else {
            None
        }
    };

    if let Some(tel) = updated_telemetry {
        state.broadcast(DaemonEvent::TelemetryUpdate { telemetry: tel });
    }

    // Before the policy: a handoff it triggers replaces the agent that just finished its fix.
    if matches!(
        event,
        StreamEvent::TurnComplete {
            is_error: false,
            ..
        }
    ) {
        selfheal::checkpoint_finished_turn(state, agent_id).await;
    }

    match event {
        // Mid-turn: a handoff now would kill the agent in the middle of its work.
        StreamEvent::Usage { .. } => {
            let policy = policy_record(state, agent_id).await;
            check_thresholds(state, agent_id, &context_policy(&policy)).await;
        }
        StreamEvent::TurnComplete { .. } => {
            if let Err(err) = evaluate_policy_and_act(state, agent_id, None).await {
                warn!(agent_id, error = %err, "automatic policy evaluation failed");
            }
        }
        _ => {}
    }
}

/// Handle `POST /api/v1/agents/:id/telemetry`, updating usage and/or gate-failure counters
/// and evaluating `ContextPolicy` + `GovernanceMode`.
pub async fn ingest_telemetry(
    state: &Arc<DaemonState>,
    agent_id: &str,
    req: TelemetryIngestRequest,
) -> Result<TelemetryIngestResponse> {
    // Ensure agent exists in telemetry, runtime, or workspace store.
    ensure_agent_telemetry_exists(state, agent_id).await?;

    let updated = {
        let mut tel_map = state.telemetry.write().await;
        let tel = tel_map
            .get_mut(agent_id)
            .ok_or_else(|| RlyError::AgentNotFound(agent_id.to_string()))?;

        if let Some(delta) = &req.usage {
            apply_usage(state, tel, tel.pid, delta);
        }
        if let Some(failed) = req.gate_failed {
            if failed {
                tel.consecutive_gate_failures = tel.consecutive_gate_failures.saturating_add(1);
            } else {
                tel.consecutive_gate_failures = 0;
            }
        }
        tel.updated_at_ms = now_ms();
        tel.clone()
    };

    state.broadcast(DaemonEvent::TelemetryUpdate { telemetry: updated });

    let (handoff, pending_approval) = evaluate_policy_and_act(state, agent_id, req.summary).await?;

    let final_telemetry = state
        .telemetry
        .read()
        .await
        .get(agent_id)
        .cloned()
        .ok_or_else(|| RlyError::AgentNotFound(agent_id.to_string()))?;

    Ok(TelemetryIngestResponse {
        telemetry: final_telemetry,
        handoff,
        pending_approval,
    })
}

async fn ensure_agent_telemetry_exists(state: &DaemonState, agent_id: &str) -> Result<()> {
    if state.telemetry.read().await.contains_key(agent_id) {
        return Ok(());
    }
    if let Some(info) = state.runtime.get_agent(agent_id).await {
        state.register_telemetry_from_info(&info).await;
        return Ok(());
    }
    if let Some(ws) = state.store.get_workspace(agent_id)? {
        let tel = state.new_telemetry(agent_id, ws.id, ws.compute);
        state
            .telemetry
            .write()
            .await
            .insert(agent_id.to_string(), tel);
        return Ok(());
    }
    Err(RlyError::AgentNotFound(agent_id.to_string()))
}

async fn policy_record(state: &DaemonState, agent_id: &str) -> AgentPolicyRecord {
    let policies = state.agent_policies.read().await;
    policies.get(agent_id).cloned().unwrap_or_default()
}

fn context_policy(record: &AgentPolicyRecord) -> ContextPolicy {
    record.context_policy.clone().unwrap_or(ContextPolicy {
        warn_at: DEFAULT_WARN_AT,
        compact_at: DEFAULT_COMPACT_AT,
        strategy: DEFAULT_STRATEGY.to_string(),
    })
}

/// Bring `warn_triggered`/`compact_triggered` in line with the current utilization, which also
/// drops when the CLI compacts its own context. Returns the up-to-date telemetry.
async fn check_thresholds(
    state: &DaemonState,
    agent_id: &str,
    policy: &ContextPolicy,
) -> Option<AgentTelemetry> {
    let mut tel_map = state.telemetry.write().await;
    let tel = tel_map.get_mut(agent_id)?;

    // Compared as `f32`, the policy's precision: 85% of a window does reach `compact_at = 0.85`.
    let utilization = tel.utilization as f32;
    let (warn, compact) = (
        utilization >= policy.warn_at,
        utilization >= policy.compact_at,
    );
    if (tel.warn_triggered, tel.compact_triggered) != (warn, compact) {
        tel.warn_triggered = warn;
        tel.compact_triggered = compact;
        tel.updated_at_ms = now_ms();
        state.broadcast(DaemonEvent::TelemetryUpdate {
            telemetry: tel.clone(),
        });
    }
    Some(tel.clone())
}

async fn evaluate_policy_and_act(
    state: &Arc<DaemonState>,
    agent_id: &str,
    summary: Option<String>,
) -> Result<(Option<HandoffOutcome>, Option<PendingApproval>)> {
    // A respawn now would outlive the daemon.
    if state.is_shutting_down() {
        return Ok((None, None));
    }
    let policy_record = policy_record(state, agent_id).await;
    let policy = context_policy(&policy_record);
    let Some(tel) = check_thresholds(state, agent_id, &policy).await else {
        return Ok((None, None));
    };

    let (trigger_kind, trigger_reason) = if tel.compact_triggered {
        (
            HandoffTrigger::ContextThreshold,
            format!(
                "Context utilization {:.1}% reached compact_at threshold {:.1}%",
                tel.utilization * 100.0,
                policy.compact_at * 100.0
            ),
        )
    } else if tel.consecutive_gate_failures >= CONSECUTIVE_GATE_FAILURE_THRESHOLD {
        (
            HandoffTrigger::ConsecutiveGateFailures,
            format!(
                "Agent reached {} consecutive Shadow Gate failures",
                tel.consecutive_gate_failures
            ),
        )
    } else {
        return Ok((None, None));
    };

    let strategy = policy.strategy.trim().to_ascii_lowercase();
    if strategy == "manual" {
        return Ok((None, None));
    }

    let handoff_req = HandoffRequest {
        agent_id: agent_id.to_string(),
        workspace_id: tel.workspace_id,
        trigger: trigger_kind,
        pinned_objective: policy_record.pinned_objective,
        summary: summary.or_else(|| Some(trigger_reason.clone())),
        ruled_out_paths: Vec::new(),
        next_actions: Vec::new(),
        target_compute: None,
    };

    let governance_mode = *state.governance_mode.read().await;
    let should_auto_execute =
        governance_mode == GovernanceMode::Autonomous && strategy == "auto_handoff_respawn";

    if should_auto_execute {
        // Prevent duplicate concurrent automatic handoffs for the same agent.
        {
            let mut in_flight = state.handoff_in_flight.write().await;
            if !in_flight.insert(agent_id.to_string()) {
                return Ok((None, None));
            }
        }
        let result = state
            .execute_handoff_now(
                handoff_req,
                policy_record.cli_binary_override,
                policy_record.dry_run,
            )
            .await;
        state.handoff_in_flight.write().await.remove(agent_id);
        let outcome = result?;
        return Ok((Some(outcome), None));
    }

    // Supervised mode or `supervised_handoff` strategy: avoid duplicating an already-pending
    // unresolved approval of the same kind for this agent.
    if let Some(existing) = state
        .approvals
        .read()
        .await
        .values()
        .find(|(a, _)| {
            !a.resolved && a.agent_id == agent_id && a.kind == ApprovalKind::ContextHandoff
        })
        .map(|(a, _)| a.clone())
    {
        return Ok((None, Some(existing)));
    }

    let approval = state
        .create_pending_approval(
            ApprovalKind::ContextHandoff,
            agent_id,
            trigger_reason,
            None,
            Some(trigger_kind),
            Some(DeferredApprovalAction::Handoff {
                request: handoff_req,
                cli_binary_override: policy_record.cli_binary_override,
                dry_run: policy_record.dry_run,
            }),
        )
        .await;

    Ok((None, Some(approval)))
}
