use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::{
    AdapterMode, AgentStatus, HandoffOutcome, HandoffTrigger, RuntimeAgentInfo, StreamEvent,
    TokenUsage,
};
use crate::semantic::{LeaseCollision, SelfHealStatus, SemanticAlert};
use crate::types::{
    AgentMessage, AgentRole, ComputeProfile, EffortLevel, GateRunOutcome, GateStatus,
    GovernanceMode, PromoteResult, SemanticLease, StateNode, TeamBlueprint, WorkspaceRecord,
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
/// `GET` → [`LeasesResponse`] (query: [`LeasesQuery`]).
pub const ROUTE_LEASES: &str = "/api/v1/leases";
/// `POST` [`LeaseTouchRequest`] → [`LeaseTouchResponse`]: synchronously re-index one workspace
/// file (same code path as the debounced watcher) and refresh its soft leases.
pub const ROUTE_LEASES_TOUCH: &str = "/api/v1/leases/touch";
/// `POST` [`LeaseReleaseRequest`] → [`LeaseReleaseResponse`].
pub const ROUTE_LEASES_RELEASE: &str = "/api/v1/leases/release";
/// `GET` → `Vec<SemanticAlert>` (query: [`AlertsQuery`]).
pub const ROUTE_ALERTS: &str = "/api/v1/alerts";
/// `GET` → [`SelfHealResponse`]: closed-loop self-heal state per agent.
pub const ROUTE_GATE_HEAL: &str = "/api/v1/gate/heal";

/// `POST` [`PromoteApiRequest`] → `PromoteResult`: compile verified states into a Git commit.
pub const ROUTE_PROMOTE: &str = "/api/v1/promote";
/// JSON-RPC 2.0 mirror of [`ROUTE_PROMOTE`] (same params and result).
pub const RPC_PROMOTE: &str = "promote";

/// `GET` -> [`DashboardSnapshot`]: everything an operator surface (`rly tui`, the web page)
/// needs to draw itself, in one authenticated call. Verification reports in it are
/// truncated to [`LIST_REPORT_TAIL_BYTES`].
pub const ROUTE_DASHBOARD: &str = "/api/v1/dashboard";
/// `GET` -> [`StatesResponse`] (query: [`StatesQuery`]), reports truncated like the dashboard.
/// `GET /api/v1/states/:id` (id or unique prefix) -> the full [`StateNode`], 404 when unknown.
pub const ROUTE_STATES: &str = "/api/v1/states";
/// `GET` -> `Vec<WorkspaceRecord>`.
pub const ROUTE_WORKSPACES: &str = "/api/v1/workspaces";
/// `POST` [`WorkspaceSyncRequest`] -> [`WorkspaceSyncResponse`]: `rly ws sync`.
pub const ROUTE_WORKSPACES_SYNC: &str = "/api/v1/workspaces/sync";
/// `POST`, no body: `rly sync` beside a running daemon. Brings the checkout in line after a
/// promote that could not (`rly_gate::sync_checkout_again`), between gate runs. The operator's
/// only. Answer: `{"result": "nothing_to_do" | "synced" | "moved_on", "branch", "commit"}`.
pub const ROUTE_CHECKOUT_SYNC: &str = "/api/v1/checkout/sync";
/// `GET` -> the static operator web page (HTML with inline CSS and JS, no secrets in it).
/// Served **without** authentication; the page asks for the bearer token and sends it with
/// every API call. Sub-paths (`/ui/...`) are reserved for its assets.
pub const ROUTE_UI: &str = "/ui";
/// JSON-RPC 2.0 mirrors of [`ROUTE_DASHBOARD`] and [`ROUTE_STATES`].
pub const RPC_DASHBOARD: &str = "dashboard";
pub const RPC_STATES_LIST: &str = "states.list";

/// `stdout` / `stderr` bytes kept per verification report in list routes.
pub const LIST_REPORT_TAIL_BYTES: usize = 4096;
/// State nodes returned by [`ROUTE_STATES`] and [`ROUTE_DASHBOARD`] when no limit is given.
pub const DEFAULT_STATES_LIMIT: usize = 200;

/// JSON-RPC 2.0 method names mirroring the Slice 3 REST routes on `POST /rpc`.
pub const RPC_LEASES_LIST: &str = "leases.list";
pub const RPC_LEASES_TOUCH: &str = "leases.touch";
pub const RPC_LEASES_RELEASE: &str = "leases.release";
pub const RPC_ALERTS_LIST: &str = "alerts.list";
pub const RPC_GATE_HEAL: &str = "gate.heal";

/// A running `rlyd` and one credential for it. The daemon writes it twice (see [`crate::auth`]):
///
/// - to `.relay/daemon.json`, where `token` is the **agent** token and `operator_lock` names
///   the second file;
/// - to that second file, outside the repository, where `token` is the **operator** token and
///   `operator_lock` is `None`.
///
/// Both files are readable only by the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonLockInfo {
    pub pid: u32,
    pub host: String,
    pub port: u16,
    /// The bearer token of whoever loaded this file: agent or operator.
    pub token: String,
    pub repo_root: PathBuf,
    pub started_at_ms: u64,
    pub version: String,
    /// In `.relay/daemon.json`: the file that holds the operator's copy of this struct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_lock: Option<PathBuf>,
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
    /// The daemon no longer hands this agent off for context by itself: its fresh session was
    /// already at the limit (`KNOWN-LIMITS.md` 5.4). A person's `rly handoff` still works.
    #[serde(default)]
    pub auto_handoff_off: bool,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    ContextHandoff,
    ComputeEscalation,
    WorkerSpawn,
    /// An agent other than an unconfined Lead wants a message pinned: every agent is told to obey
    /// what is pinned, so it would speak to all of them with the operator's weight.
    DecisionPin,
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
    /// Soft leases of `workspace_id` on `file_path` were replaced (empty = released).
    LeaseUpdated {
        workspace_id: String,
        agent_id: String,
        file_path: String,
        leases: Vec<SemanticLease>,
    },
    /// A soft-lease collision alert was delivered (`#ast-alerts`).
    SemanticAlert {
        alert: SemanticAlert,
    },
    /// Closed-loop self-heal state changed (diagnostics routed / healed / exhausted).
    SelfHeal {
        status: SelfHealStatus,
    },
    /// A checkpoint was recorded (any workspace, ready for the gate or not).
    StateNodeCreated {
        node: StateNode,
    },
    /// A workspace was created, forked, rewound or had its compute profile changed.
    WorkspaceUpdated {
        workspace: WorkspaceRecord,
    },
    /// The Shadow Gate started working through these queued states, in this order.
    /// `GateUpdate` follows when the run ends with an outcome, `GateRunFailed` when it ends
    /// in an error. A run over an empty queue has no ids.
    GateRunStarted {
        state_ids: Vec<String>,
        started_at_ms: u64,
    },
    /// The gate run ended in an error, not in verdicts: the gate is idle again and these
    /// states are still queued. The same as `GateStatus::run_error`.
    GateRunFailed {
        error: String,
        state_ids: Vec<String>,
    },
    /// `rly promote` committed verified states to a branch.
    Promoted {
        result: PromoteResult,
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
    /// Permission mode of the new process (`accept-edits`, `plan`, `auto`), in the words of
    /// `rly run --permission-mode`. `None`: the mode of the agent's blueprint entry if it has
    /// one, else that of the running process, put in the new CLI's words when the CLI
    /// changes, else none (`KNOWN-LIMITS.md` 6.20). An agent may ask only for what it may
    /// give a new agent.
    #[serde(default)]
    pub permission_mode: Option<String>,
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

/// `rly ws sync <workspace> [--onto <branch>]`: bring the commits of a branch into a workspace
/// with a three-way merge (the workspace's base, the branch, the workspace's head state), so
/// that work which only fits together with the branch's new commits can be verified and
/// promoted (`KNOWN-LIMITS.md` 2.5). Refused while the workspace has edits that no checkpoint
/// holds. It never queues anything for the gate by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSyncRequest {
    /// Workspace id or name.
    pub workspace: String,
    /// The branch to take the commits from. `None`: the branch `rly promote` would commit to.
    #[serde(default)]
    pub onto: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSyncResponse {
    pub workspace_id: String,
    pub workspace_name: String,
    pub onto_branch: String,
    /// The commit of `onto_branch` that the workspace now builds on.
    pub onto_commit: String,
    /// Nothing to bring in: the workspace already builds on that commit's tree.
    pub up_to_date: bool,
    /// The checkpoint the sync made (not queued for the gate). `None` when `up_to_date`.
    #[serde(default)]
    pub state_id: Option<String>,
    /// Files that both sides changed and that now hold conflict markers, for the agent or a
    /// person to resolve before the next checkpoint is queued.
    #[serde(default)]
    pub conflict_files: Vec<String>,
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
    /// Absolute path (inside the agent's workspace) or workspace-relative path about to be edited.
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    /// Workspace id or name of the editing agent; resolved from `agent_id` when omitted.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Optional symbol names the edit is known to touch (enables `DirectSymbol` collisions).
    #[serde(default)]
    pub symbols: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookPreEditResponse {
    /// False only when `[semantic] block_on_collision = true` and `collisions` is non-empty.
    pub allow: bool,
    /// `#ast-alerts` bus messages relevant to this agent/edit.
    pub alerts: Vec<AgentMessage>,
    pub team_decisions: Vec<AgentMessage>,
    /// Text pushed into the agent's tool context: `SEMANTIC ALERT: ...` lines for `collisions`
    /// followed by pinned `#team-decisions`.
    pub injected_context: String,
    /// Symbol/import-aware soft-lease collisions for `file_path` (leases held by *other* agents).
    #[serde(default)]
    pub collisions: Vec<LeaseCollision>,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeasesQuery {
    /// Workspace id or name.
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub file_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeasesResponse {
    pub leases: Vec<SemanticLease>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseTouchRequest {
    /// Workspace id or name whose file changed.
    pub workspace: String,
    /// Absolute path inside the workspace, or workspace-relative path.
    pub file_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseTouchResponse {
    /// Leases now held by the workspace on `file_path` (empty when the file matches its base).
    pub leases: Vec<SemanticLease>,
    /// Alerts emitted because other agents' leases collide with this change.
    pub alerts: Vec<SemanticAlert>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseReleaseRequest {
    pub workspace: String,
    #[serde(default)]
    pub file_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseReleaseResponse {
    pub released: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertsQuery {
    /// Only alerts delivered to this agent.
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub since_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfHealResponse {
    pub auto_run: bool,
    pub self_heal: bool,
    pub max_attempts: u32,
    pub agents: Vec<SelfHealStatus>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromoteApiRequest {
    /// Workspace id or name; every workspace when omitted. Unknown workspaces are a 404.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Defaults to `[git] default_branch`, else the checked-out branch.
    #[serde(default)]
    pub target_branch: Option<String>,
    #[serde(default)]
    pub team_blueprint: Option<String>,
    #[serde(default)]
    pub commit_message: Option<String>,
    /// See [`PromoteRequest::allow_config_change`](crate::types::PromoteRequest).
    #[serde(default)]
    pub allow_config_change: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatesQuery {
    /// Workspace id or name; every workspace when omitted. Unknown workspaces are a 404.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Return only the newest `limit` nodes ([`DEFAULT_STATES_LIMIT`] when omitted, `0` = all).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatesResponse {
    /// Oldest first. `parents` may name nodes that the limit cut off.
    pub nodes: Vec<StateNode>,
    /// Number of nodes that match the query before the limit was applied.
    pub total: usize,
}

/// What the Shadow Gate is doing right now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateActivity {
    pub running: bool,
    #[serde(default)]
    pub started_at_ms: Option<u64>,
    /// States of the run in progress, in queue order (empty when idle).
    #[serde(default)]
    pub state_ids: Vec<String>,
}

/// One consistent picture of the daemon for operator surfaces. Clients fetch it on start
/// and after a reconnect, then keep it current from `DaemonEvent`s on `/ws` (or simply
/// fetch it again when an event arrives).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DashboardSnapshot {
    pub generated_at_ms: u64,
    pub status: DaemonStatusResponse,
    pub workspaces: Vec<WorkspaceRecord>,
    /// The newest [`DEFAULT_STATES_LIMIT`] state nodes of all workspaces, oldest first.
    pub nodes: Vec<StateNode>,
    pub nodes_total: usize,
    pub gate_activity: GateActivity,
    pub self_heal: SelfHealResponse,
    pub leases: Vec<SemanticLease>,
    /// The branch `rly promote` would commit to by default.
    pub promote_target_branch: String,
    /// The newest semantic alerts, oldest first (at most 50), so that a page or TUI opened
    /// later shows them too (`KNOWN-LIMITS.md` 9.5).
    #[serde(default)]
    pub recent_alerts: Vec<crate::semantic::SemanticAlert>,
    /// The newest stream events per agent, grouped by agent and oldest first within each (at
    /// most 20 each; pieces of one text are joined, long texts cut). Kept in memory by `rlyd`,
    /// so empty after it restarts.
    #[serde(default)]
    pub recent_activity: Vec<AgentActivity>,
}

/// One entry of [`DashboardSnapshot::recent_activity`]: what `DaemonEvent::AgentStream` carried.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentActivity {
    pub agent_id: String,
    pub at_ms: u64,
    pub stream: StreamEvent,
}
