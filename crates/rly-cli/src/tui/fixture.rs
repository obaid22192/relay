//! Sample daemon state shared by the TUI's unit tests.

use std::path::PathBuf;

use rly_core::{
    AgentRole, AgentStatus, AgentTelemetry, ApprovalKind, ComputeProfile, DaemonStatusResponse,
    DashboardSnapshot, EffortLevel, GateActivity, GateStatus, GovernanceMode, LeaseCollisionKind,
    PendingApproval, RuntimeAgentInfo, SelfHealPhase, SelfHealResponse, SelfHealStatus,
    SemanticAlert, StateNode, TokenUsage, VerificationReport, VerificationState,
    WorkspaceDriverKind, WorkspaceRecord, WorkspaceStatus,
};

use super::model::{Connection, Fetched, Model};

pub const NOW_MS: u64 = 1_800_000_000_000;

pub fn node(id: &str, workspace_id: &str, parents: &[&str]) -> StateNode {
    StateNode {
        id: id.to_string(),
        git_tree_sha: "0123456789abcdef".to_string(),
        parents: parents.iter().map(ToString::to_string).collect(),
        workspace_id: workspace_id.to_string(),
        agent_id: workspace_id.replace("ws-", "worker-"),
        role: AgentRole::Worker,
        compute: ComputeProfile::default(),
        timestamp_ms: NOW_MS - 60_000,
        intent: format!("intent of {id}"),
        handoff_id: None,
        ready_for_gate: true,
        touched_symbols: Vec::new(),
        verification: VerificationState::Unverified,
    }
}

pub fn report(summary: &str, stderr: &str, blamed: Option<&str>) -> VerificationReport {
    VerificationReport {
        command: "cargo check".to_string(),
        exit_code: 101,
        stdout: String::new(),
        stderr: stderr.to_string(),
        duration_ms: 1500,
        blamed_workspace_id: blamed.map(ToString::to_string),
        blamed_state_id: None,
        conflicts: Vec::new(),
        summary: summary.to_string(),
    }
}

pub fn alert(id: &str) -> SemanticAlert {
    SemanticAlert {
        id: id.to_string(),
        kind: LeaseCollisionKind::DirectSymbol,
        lease_id: "lease".to_string(),
        holder_agent_id: "worker-a".to_string(),
        holder_workspace_id: "ws-a".to_string(),
        target_agent_id: "worker-b".to_string(),
        target_file: "src/checkout.rs".to_string(),
        lease_file_path: "src/session.rs".to_string(),
        symbol_name: "UserSession".to_string(),
        message: "SEMANTIC ALERT: 'worker-a' holds an active lease on 'UserSession'".to_string(),
        timestamp_ms: NOW_MS - 5_000,
    }
}

pub fn fetched(snapshot: DashboardSnapshot) -> Fetched {
    Fetched {
        snapshot,
        alerts: Vec::new(),
        team: None,
    }
}

pub fn empty_snapshot() -> DashboardSnapshot {
    DashboardSnapshot {
        generated_at_ms: NOW_MS,
        status: DaemonStatusResponse {
            pid: 4242,
            host: "127.0.0.1".to_string(),
            port: 7501,
            repo_root: PathBuf::from("/repo"),
            active_team: None,
            governance_mode: GovernanceMode::Autonomous,
            agents: Vec::new(),
            telemetry: Vec::new(),
            pending_approvals: Vec::new(),
            gate: GateStatus {
                shadow_main_tree_sha: None,
                shadow_workspace_path: PathBuf::from("/repo/.relay/shadow"),
                queued_nodes: Vec::new(),
                integrated_nodes: Vec::new(),
                failed_nodes: Vec::new(),
                conflict_nodes: Vec::new(),
                run_error: None,
                shadow_base_notes: Vec::new(),
                reverifications: Vec::new(),
            },
        },
        workspaces: Vec::new(),
        nodes: Vec::new(),
        nodes_total: 0,
        gate_activity: GateActivity::default(),
        self_heal: SelfHealResponse {
            auto_run: true,
            self_heal: true,
            max_attempts: 3,
            agents: Vec::new(),
        },
        leases: Vec::new(),
        promote_target_branch: "main".to_string(),
        recent_alerts: Vec::new(),
        recent_activity: Vec::new(),
    }
}

/// Two agents; `ws-b` forked from the first state of `ws-a`; a handoff, a queued and a failed
/// state; one pending approval, one alert.
pub fn busy_snapshot() -> DashboardSnapshot {
    let mut snapshot = empty_snapshot();
    let compute = ComputeProfile {
        cli: "claude".to_string(),
        model: "haiku".to_string(),
        effort: EffortLevel::Low,
    };
    for (index, (letter, utilization)) in [("a", 0.72), ("b", 0.90)].into_iter().enumerate() {
        let agent_id = format!("worker-{letter}");
        let workspace_id = format!("ws-{letter}");
        snapshot.status.agents.push(RuntimeAgentInfo {
            agent_id: agent_id.clone(),
            workspace_id: workspace_id.clone(),
            workspace_path: PathBuf::from("/repo/.relay/workspaces").join(&agent_id),
            role: AgentRole::Worker,
            compute: compute.clone(),
            mode: Default::default(),
            status: AgentStatus::Running,
            pid: Some(100 + index as u32),
            session_id: Some(format!("session-{letter}")),
            started_at_ms: NOW_MS - 600_000,
            handoff_count: 1,
            last_handoff_id: None,
            last_state_node_id: None,
        });
        snapshot.status.telemetry.push(AgentTelemetry {
            agent_id: agent_id.clone(),
            workspace_id: workspace_id.clone(),
            compute: compute.clone(),
            status: AgentStatus::Running,
            session_id: None,
            pid: None,
            usage: TokenUsage {
                input_tokens: 1_200_000,
                output_tokens: 34_000,
                cost_usd: 1.25,
                context_window: 200_000,
                context_used: 144_000,
                ..TokenUsage::default()
            },
            utilization,
            consecutive_gate_failures: 0,
            handoff_count: 1,
            warn_triggered: true,
            compact_triggered: false,
            auto_handoff_off: false,
            updated_at_ms: NOW_MS - 1_000,
        });
        snapshot.workspaces.push(WorkspaceRecord {
            id: workspace_id,
            name: format!("tree-{letter}"),
            path: PathBuf::from("/repo/.relay/workspaces").join(&agent_id),
            agent_id,
            role: AgentRole::Worker,
            compute: compute.clone(),
            base_tree_sha: "base".to_string(),
            head_state_id: None,
            port_offset: 100,
            driver_kind: WorkspaceDriverKind::PortableFallback,
            status: WorkspaceStatus::Active,
            created_at_ms: NOW_MS - 700_000,
        });
    }

    let mut first = node("01JSTATEAAA1", "ws-a", &[]);
    first.verification = VerificationState::Integrated(report("Integrated cleanly", "", None));
    let mut handoff = node("01JSTATEAAA2", "ws-a", &["01JSTATEAAA1"]);
    handoff.handoff_id = Some("01JHANDOFF".to_string());
    let mut failed = node("01JSTATEBBB1", "ws-b", &["01JSTATEAAA1"]);
    failed.verification = VerificationState::Failed(report(
        "cargo check failed",
        "error[E0061]: this function takes 2 arguments",
        Some("ws-b"),
    ));
    let mut queued = node("01JSTATEAAA3", "ws-a", &["01JSTATEAAA2"]);
    queued.verification = VerificationState::Queued;

    snapshot.status.gate.integrated_nodes = vec![first.clone()];
    snapshot.status.gate.failed_nodes = vec![failed.clone()];
    snapshot.status.gate.queued_nodes = vec![queued.clone()];
    snapshot.nodes = vec![first, handoff, failed, queued];
    snapshot.nodes_total = snapshot.nodes.len();
    snapshot.gate_activity = GateActivity {
        running: true,
        started_at_ms: Some(NOW_MS - 12_000),
        state_ids: vec!["01JSTATEAAA3".to_string()],
    };
    snapshot.self_heal.agents.push(SelfHealStatus {
        agent_id: "worker-b".to_string(),
        workspace_id: "ws-b".to_string(),
        phase: SelfHealPhase::AwaitingFix,
        attempts: 2,
        max_attempts: 3,
        last_failed_state_id: Some("01JSTATEBBB1".to_string()),
        last_diagnostic: None,
        healed_state_id: None,
        prompt_delivered: true,
        updated_at_ms: NOW_MS - 2_000,
    });
    snapshot.status.pending_approvals.push(PendingApproval {
        id: "01JAPPROVAL1".to_string(),
        kind: ApprovalKind::ContextHandoff,
        agent_id: "worker-b".to_string(),
        reason: "context at 90%".to_string(),
        requested_compute: None,
        trigger: None,
        created_at_ms: NOW_MS - 3_000,
        resolved: false,
        approved: None,
    });
    snapshot.status.active_team = Some("squad".to_string());
    snapshot.status.governance_mode = GovernanceMode::Supervised;
    snapshot
}

/// `DaemonStatusResponse` of [`busy_snapshot`].
pub fn busy_status() -> DaemonStatusResponse {
    busy_snapshot().status
}

pub fn busy_model() -> Model {
    let mut fetched = fetched(busy_snapshot());
    fetched.alerts.push(alert("01JALERT"));
    Model::new(fetched, Connection::Live, NOW_MS)
}
