use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::{
    AdapterMode, AgentStatus, HandoffOutcome, HandoffTrigger, RuntimeAgentInfo, StreamEvent,
    TokenUsage,
};
use crate::types::{
    AgentMessage, AgentRole, ComputeProfile, EffortLevel, GateRunOutcome, GateStatus,
    GovernanceMode, StateNode, TeamBlueprint, WorkspaceRecord,
};

pub const DEFAULT_DAEMON_HOST: &str = "127.0.0.1";
pub const DEFAULT_DAEMON_PORT: u16 = 7501;

pub const CHANNEL_TEAM_DECISIONS: &str = "#team-decisions";
pub const CHANNEL_AST_ALERTS: &str = "#ast-alerts";
pub const CHANNEL_GATE_EVENTS: &str = "#gate-events";
pub const CHANNEL_HANDOFFS: &str = "#handoffs";

pub const ROUTE_HEALTH: &str = "/health";
pub const ROUTE_RPC: &str = "/rpc";
pub const ROUTE_WS: &str = "/ws";
pub const ROUTE_STATUS: &str = "/api/v1/status";
pub const ROUTE_SHUTDOWN: &str = "/api/v1/shutdown";
pub const ROUTE_TEAMS: &str = "/api/v1/teams";
pub const ROUTE_TEAMS_UP: &str = "/api/v1/teams/up";
pub const ROUTE_AGENTS: &str = "/api/v1/agents";
pub const ROUTE_AGENTS_SPAWN: &str = "/api/v1/agents/spawn";
pub const ROUTE_APPROVALS: &str = "/api/v1/approvals";
pub const ROUTE_BUS_SEND: &str = "/api/v1/bus/send";
pub const ROUTE_BUS_MESSAGES: &str = "/api/v1/bus/messages";
pub const ROUTE_CHECKPOINTS: &str = "/api/v1/checkpoints";
pub const ROUTE_REWIND: &str = "/api/v1/rewind";
pub const ROUTE_FORK: &str = "/api/v1/fork";
pub const ROUTE_GATE_RUN: &str = "/api/v1/gate/run";
pub const ROUTE_GATE_STATUS: &str = "/api/v1/gate/status";
pub const ROUTE_HOOK_PRE_EDIT: &str = "/api/v1/hook/pre-edit";
pub const ROUTE_TEAM_CONTROL: &str = "/api/v1/team/control";

/// Written to `.relay/daemon.json` with user-only permissions while `rlyd` is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonLockInfo {
    pub pid: u32,
    pub host: String,
    pub port: u16,
    pub token: String,
    pub repo_root: PathBuf,
    pub started_at_ms: u64,
    pub version: String,
}

impl DaemonLockInfo {
    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }

    pub fn ws_url(&self) -> String {
        format!("ws://{}:{}{}", self.host, self.port, ROUTE_WS)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentTelemetry {
    pub agent_id: String,
    pub workspace_id: String,
    pub compute: ComputeProfile,
    pub status: AgentStatus,
    pub session_id: Option<String>,
    pub pid: Option<u32>,
    pub usage: TokenUsage,
    pub utilization: f64,
    pub consecutive_gate_failures: u32,
    pub handoff_count: u32,
    pub warn_triggered: bool,
    pub compact_triggered: bool,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    ContextHandoff,
    ComputeEscalation,
    WorkerSpawn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub id: String,
    pub kind: ApprovalKind,
    pub agent_id: String,
    pub reason: String,
    pub requested_compute: Option<ComputeProfile>,
    pub trigger: Option<HandoffTrigger>,
    pub created_at_ms: u64,
    pub resolved: bool,
    pub approved: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonEvent {
    AgentStream {
        agent_id: String,
        stream: StreamEvent,
    },
    BusMessage {
        message: AgentMessage,
    },
    TelemetryUpdate {
        telemetry: AgentTelemetry,
    },
    HandoffCompleted {
        outcome: Box<HandoffOutcome>,
    },
    ApprovalRequired {
        approval: PendingApproval,
    },
    ApprovalResolved {
        approval: PendingApproval,
    },
    GateUpdate {
        outcome: GateRunOutcome,
    },
    DaemonShuttingDown {
        pid: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub pid: u32,
    pub version: String,
    pub started_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatusResponse {
    pub pid: u32,
    pub host: String,
    pub port: u16,
    pub repo_root: PathBuf,
    pub active_team: Option<String>,
    pub governance_mode: GovernanceMode,
    pub agents: Vec<RuntimeAgentInfo>,
    pub telemetry: Vec<AgentTelemetry>,
    pub pending_approvals: Vec<PendingApproval>,
    pub gate: GateStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamUpRequest {
    pub team_name: String,
    #[serde(default)]
    pub initial_objective: Option<String>,
    /// Optional binary overrides keyed by CLI name (e.g., `"claude"` / `"agy"`) for testing.
    #[serde(default)]
    pub cli_binary_overrides: BTreeMap<String, PathBuf>,
    /// If true, materialize workspaces and register agents without spawning external binaries.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamUpResponse {
    pub blueprint: TeamBlueprint,
    pub workspaces: Vec<WorkspaceRecord>,
    pub agents: Vec<RuntimeAgentInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnAgentRequest {
    pub name: String,
    #[serde(default)]
    pub role: Option<AgentRole>,
    pub cli: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<EffortLevel>,
    #[serde(default)]
    pub mode: AdapterMode,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub workspace_name: Option<String>,
    #[serde(default)]
    pub cli_binary_override: Option<PathBuf>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptAgentRequest {
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiHandoffRequest {
    #[serde(default)]
    pub pinned_objective: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub ruled_out_paths: Vec<String>,
    #[serde(default)]
    pub next_actions: Vec<String>,
    #[serde(default)]
    pub trigger: Option<HandoffTrigger>,
    /// Bypass supervised approval gating when invoked directly by the operator.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiComputeRequest {
    pub cli: String,
    pub model: String,
    #[serde(default)]
    pub effort: Option<EffortLevel>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub ruled_out_paths: Vec<String>,
    #[serde(default)]
    pub next_actions: Vec<String>,
    #[serde(default)]
    pub cli_binary_override: Option<PathBuf>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryIngestRequest {
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub gate_failed: Option<bool>,
    #[serde(default)]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryIngestResponse {
    pub telemetry: AgentTelemetry,
    pub handoff: Option<HandoffOutcome>,
    pub pending_approval: Option<PendingApproval>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveApprovalRequest {
    pub approve: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveApprovalResponse {
    pub approval: PendingApproval,
    pub handoff: Option<HandoffOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusSendRequest {
    pub channel: String,
    pub body: String,
    #[serde(default)]
    pub from_agent: Option<String>,
    #[serde(default)]
    pub state_node_id: Option<String>,
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusMessagesQuery {
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub since_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointApiRequest {
    pub workspace: String,
    pub summary: String,
    #[serde(default)]
    pub ready_for_gate: bool,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub compute: Option<ComputeProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindApiRequest {
    pub workspace: String,
    pub state_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindApiResponse {
    pub workspace_id: String,
    pub workspace_name: String,
    pub target_state_id: String,
    pub target_tree_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkApiRequest {
    pub workspace: String,
    pub new_name: String,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub role: Option<AgentRole>,
    #[serde(default)]
    pub compute: Option<ComputeProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookPreEditRequest {
    pub agent_id: String,
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookPreEditResponse {
    pub allow: bool,
    pub alerts: Vec<AgentMessage>,
    pub team_decisions: Vec<AgentMessage>,
    pub injected_context: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamControlRequest {
    pub caller_agent_id: String,
    pub caller_role: AgentRole,
    /// One of `"spawn"`, `"escalate"`, `"pause"`.
    pub action: String,
    #[serde(default)]
    pub target_agent_id: Option<String>,
    #[serde(default)]
    pub spawn: Option<SpawnAgentRequest>,
    #[serde(default)]
    pub compute: Option<ApiComputeRequest>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamControlResponse {
    pub action: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<RuntimeAgentInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff: Option<HandoffOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_approval: Option<PendingApproval>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointApiResponse {
    pub node: StateNode,
}
