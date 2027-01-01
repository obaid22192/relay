//! What operator surfaces (`rly tui`, the web page) read: the state history and one snapshot of
//! everything they show.

use std::sync::Arc;

use rly_core::{
    now_ms, shadow_dir, DashboardSnapshot, GateStatus, Result, RlyError, SemanticAlert,
    SemanticLease, StateNode, StatesQuery, StatesResponse, VerificationState, WorkspaceRecord,
    DEFAULT_STATES_LIMIT, LIST_REPORT_TAIL_BYTES, SHADOW_MAIN_REF,
};
use rly_gate::default_promote_branch;

use crate::leases;
use crate::selfheal;
use crate::state::DaemonState;

/// Soft-lease alerts in a snapshot.
const ALERTS_SHOWN: usize = 50;

/// The part of a snapshot that comes from the store and Git.
struct Stored {
    workspaces: Vec<WorkspaceRecord>,
    nodes: Vec<StateNode>,
    nodes_total: usize,
    gate: GateStatus,
    leases: Vec<SemanticLease>,
    alerts: Vec<SemanticAlert>,
    promote_target_branch: String,
}

/// `GET /api/v1/dashboard`
pub async fn snapshot(state: &Arc<DaemonState>) -> Result<DashboardSnapshot> {
    // Read before the store, so that a run ending in between is never shown as an idle gate next
    // to states it has judged but that still look queued.
    let gate_activity = state.gate_activity();
    let stored = state.blocking(read_stored).await?;
    Ok(DashboardSnapshot {
        generated_at_ms: now_ms(),
        status: state.status_with(stored.gate).await,
        workspaces: stored.workspaces,
        nodes: stored.nodes,
        nodes_total: stored.nodes_total,
        gate_activity,
        self_heal: selfheal::status(state).await,
        leases: stored.leases,
        promote_target_branch: stored.promote_target_branch,
        recent_alerts: stored.alerts,
        recent_activity: state.activity.recent(),
    })
}

fn read_stored(state: &DaemonState) -> Result<Stored> {
    // One read of the history, so that the gate lists and the DAG cannot disagree about a state.
    let nodes = truncated(state.store.list_state_nodes(None)?);
    let gate = gate_status(state, &nodes)?;
    let (nodes, nodes_total) = newest(nodes, DEFAULT_STATES_LIMIT);
    Ok(Stored {
        workspaces: state.store.list_workspaces()?,
        nodes,
        nodes_total,
        gate,
        leases: state.soft_leases.list_leases()?,
        alerts: leases::recent_alerts(state, ALERTS_SHOWN)?,
        promote_target_branch: default_promote_branch(&state.config, &state.git.current_branch()?),
    })
}

/// `GET /api/v1/states`
pub fn states(state: &DaemonState, query: &StatesQuery) -> Result<StatesResponse> {
    let workspace_id = match &query.workspace {
        Some(name) => match state.store.get_workspace(name.trim())? {
            Some(ws) => Some(ws.id),
            None => return Err(RlyError::WorkspaceNotFound(name.clone())),
        },
        None => None,
    };
    let nodes = state.store.list_state_nodes(workspace_id.as_deref())?;
    let (nodes, total) = newest(nodes, query.limit.unwrap_or(DEFAULT_STATES_LIMIT));
    Ok(StatesResponse {
        nodes: truncated(nodes),
        total,
    })
}

/// The last `limit` of `nodes` (all of them for `0`), and how many there were.
fn newest(mut nodes: Vec<StateNode>, limit: usize) -> (Vec<StateNode>, usize) {
    let total = nodes.len();
    if limit > 0 && total > limit {
        nodes.drain(..total - limit);
    }
    (nodes, total)
}

fn truncated(nodes: Vec<StateNode>) -> Vec<StateNode> {
    nodes
        .iter()
        .map(|node| node.with_truncated_report(LIST_REPORT_TAIL_BYTES))
        .collect()
}

/// `DaemonState::gate_status`, but made from `nodes` instead of two more reads of the store.
fn gate_status(state: &DaemonState, nodes: &[StateNode]) -> Result<GateStatus> {
    let select = |wanted: fn(&StateNode) -> bool| -> Vec<StateNode> {
        nodes.iter().filter(|n| wanted(n)).cloned().collect()
    };
    let queued_nodes = select(|n| n.ready_for_gate && n.verification.is_pending_gate());
    Ok(GateStatus {
        shadow_main_tree_sha: state.git.resolve_ref(SHADOW_MAIN_REF)?,
        shadow_workspace_path: shadow_dir(&state.repo_root),
        run_error: state.gate_run_error(&queued_nodes),
        shadow_base_notes: rly_core::shadow_base_notes(state.store.as_ref()),
        reverifications: rly_core::reverifications(state.store.as_ref()),
        queued_nodes,
        integrated_nodes: select(|n| n.verification.is_integrated()),
        failed_nodes: select(|n| matches!(n.verification, VerificationState::Failed(_))),
        conflict_nodes: select(|n| matches!(n.verification, VerificationState::Conflict(_))),
    })
}
