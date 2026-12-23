use std::sync::Arc;

use rly_core::{
    now_ms, AgentStatus, AgentTelemetry, ApprovalKind, ContextPolicy, DaemonEvent, GovernanceMode,
    HandoffOutcome, HandoffRequest, HandoffTrigger, PendingApproval, Result, RlyError, StreamEvent,
    TelemetryIngestRequest, TelemetryIngestResponse, TokenUsage,
};
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::selfheal;
use crate::state::{DaemonState, DeferredApprovalAction};

const DEFAULT_WARN_AT: f32 = 0.75;
const DEFAULT_COMPACT_AT: f32 = 0.85;
const DEFAULT_STRATEGY: &str = "auto_handoff_respawn";
const CONSECUTIVE_GATE_FAILURE_THRESHOLD: u32 = 2;

/// Spawn the background task that listens to `RuntimeManager::subscribe()`, updates per-agent
/// `AgentTelemetry`, broadcasts `DaemonEvent::AgentStream` & `TelemetryUpdate`, and evaluates
/// context/error-loop policies automatically.
pub fn spawn_stream_listener(state: Arc<DaemonState>) -> JoinHandle<()> {
    let mut stream_rx = state.runtime.subscribe();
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
                recv = stream_rx.recv() => {
                    match recv {
                        Ok((agent_id, event)) => {
                            handle_stream_event(&state, &agent_id, event).await;
                        }
                        Err(RecvError::Lagged(skipped)) => {
                            warn!(skipped, "daemon stream listener lagged behind runtime events");
                        }
                        Err(RecvError::Closed) => {
                            debug!("runtime stream channel closed");
                            break;
                        }
                    }
                }
            }
        }
    })
}

async fn handle_stream_event(state: &Arc<DaemonState>, agent_id: &str, event: StreamEvent) {
    state.broadcast(DaemonEvent::AgentStream {
        agent_id: agent_id.to_string(),
        stream: event.clone(),
    });

    let mut should_evaluate_policy = false;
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
                    agent_id: agent_id.to_string(),
                    workspace_id: ws_id,
                    compute,
                    status: AgentStatus::Running,
                    session_id,
                    pid,
                    usage: TokenUsage::default(),
                    utilization: 0.0,
                    consecutive_gate_failures: 0,
                    handoff_count: 0,
                    warn_triggered: false,
                    compact_triggered: false,
                    updated_at_ms: now_ms(),
                });
        }

        let mut tel_map = state.telemetry.write().await;
        let entry = tel_map.get_mut(agent_id).expect("telemetry entry exists");

        let mut changed = false;
        match &event {
            StreamEvent::SessionInit { session_id, .. } => {
                entry.session_id = Some(session_id.clone());
                entry.status = AgentStatus::Running;
                changed = true;
            }
            StreamEvent::Usage { usage } => {
                entry.usage.accumulate(usage);
                entry.utilization = entry.usage.utilization();
                changed = true;
                should_evaluate_policy = true;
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
                    entry.usage.accumulate(delta);
                    entry.utilization = entry.usage.utilization();
                    should_evaluate_policy = true;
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

    if should_evaluate_policy {
        if let Err(err) = evaluate_policy_and_act(state, agent_id, None).await {
            warn!(agent_id, error = %err, "automatic policy evaluation failed");
        }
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

        if let Some(delta) = req.usage {
            tel.usage.accumulate(&delta);
            tel.utilization = tel.usage.utilization();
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

    state.broadcast(DaemonEvent::TelemetryUpdate {
        telemetry: updated,
    });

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
        let tel = AgentTelemetry {
            agent_id: agent_id.to_string(),
            workspace_id: ws.id,
            compute: ws.compute,
            status: AgentStatus::Running,
            session_id: None,
            pid: None,
            usage: TokenUsage::default(),
            utilization: 0.0,
            consecutive_gate_failures: 0,
            handoff_count: 0,
            warn_triggered: false,
            compact_triggered: false,
            updated_at_ms: now_ms(),
        };
        state.telemetry.write().await.insert(agent_id.to_string(), tel);
        return Ok(());
    }
    Err(RlyError::AgentNotFound(agent_id.to_string()))
}

async fn evaluate_policy_and_act(
    state: &Arc<DaemonState>,
    agent_id: &str,
    summary: Option<String>,
) -> Result<(Option<HandoffOutcome>, Option<PendingApproval>)> {
    let policy_record = state
        .agent_policies
        .read()
        .await
        .get(agent_id)
        .cloned()
        .unwrap_or_default();

    let policy = policy_record.context_policy.unwrap_or(ContextPolicy {
        warn_at: DEFAULT_WARN_AT,
        compact_at: DEFAULT_COMPACT_AT,
        strategy: DEFAULT_STRATEGY.to_string(),
    });

    let (trigger, workspace_id, reason, telemetry_changed) = {
        let mut tel_map = state.telemetry.write().await;
        let Some(tel) = tel_map.get_mut(agent_id) else {
            return Ok((None, None));
        };

        let mut changed = false;
        if tel.utilization >= policy.warn_at as f64 && !tel.warn_triggered {
            tel.warn_triggered = true;
            changed = true;
        }

        let trigger = if tel.utilization >= policy.compact_at as f64 {
            if !tel.compact_triggered {
                tel.compact_triggered = true;
                changed = true;
            }
            Some((
                HandoffTrigger::ContextThreshold,
                format!(
                    "Context utilization {:.1}% reached compact_at threshold {:.1}%",
                    tel.utilization * 100.0,
                    policy.compact_at * 100.0
                ),
            ))
        } else if tel.consecutive_gate_failures >= CONSECUTIVE_GATE_FAILURE_THRESHOLD {
            Some((
                HandoffTrigger::ConsecutiveGateFailures,
                format!(
                    "Agent reached {} consecutive Shadow Gate failures",
                    tel.consecutive_gate_failures
                ),
            ))
        } else {
            None
        };

        if changed {
            tel.updated_at_ms = now_ms();
        }
        let ws_id = tel.workspace_id.clone();
        let snap = if changed { Some(tel.clone()) } else { None };
        (trigger, ws_id, snap, changed)
    };

    if telemetry_changed {
        if let Some(tel) = reason {
            state.broadcast(DaemonEvent::TelemetryUpdate { telemetry: tel });
        }
    }

    let Some((trigger_kind, trigger_reason)) = trigger else {
        return Ok((None, None));
    };

    let strategy = policy.strategy.trim().to_ascii_lowercase();
    if strategy == "manual" {
        return Ok((None, None));
    }

    let handoff_req = HandoffRequest {
        agent_id: agent_id.to_string(),
        workspace_id,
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
