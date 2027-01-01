use std::fmt;
use std::sync::Arc;

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderName, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures_util::{SinkExt, StreamExt};
use rly_core::{
    required_scope, rpc_needs_own_token, rpc_required_scope, AlertsQuery, ApiComputeRequest,
    ApiErrorBody, ApiHandoffRequest, BusMessagesQuery, BusSendRequest, Caller,
    CheckpointApiRequest, CheckpointApiResponse, DaemonEvent, ForkApiRequest, HealthResponse,
    HookPreEditRequest, JsonRpcRequest, JsonRpcResponse, LeaseReleaseRequest, LeaseTouchRequest,
    LeasesQuery, PromoteApiRequest, PromptAgentRequest, ResolveApprovalRequest, RewindApiRequest,
    RlyError, SpawnAgentRequest, StatesQuery, TeamControlRequest, TeamUpRequest,
    TelemetryIngestRequest, WorkspaceSyncRequest, WorkspaceSyncResponse,
    API_CODE_AGENT_TOKEN_REQUIRED, API_CODE_OPERATOR_REQUIRED, API_CODE_OTHER_AGENT,
    ENV_AGENT_TOKEN, ROUTE_WS, RPC_AGENTS_HANDOFF, RPC_AGENTS_LIST, RPC_ALERTS_LIST,
    RPC_BUS_MESSAGES, RPC_BUS_SEND, RPC_DASHBOARD, RPC_ERROR_AGENT_TOKEN_REQUIRED,
    RPC_ERROR_OPERATOR_REQUIRED, RPC_ERROR_OTHER_AGENT, RPC_GATE_HEAL, RPC_GATE_STATUS,
    RPC_HOOK_PRE_EDIT, RPC_LEASES_LIST, RPC_LEASES_RELEASE, RPC_LEASES_TOUCH, RPC_PROMOTE,
    RPC_STATES_LIST, WS_PROTOCOL,
};
use rly_gate::CheckoutRetry;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};

use crate::auth::{self, extract_bearer_header, extract_ws_protocol_token, unauthorized_response};
use crate::bus;
use crate::dashboard;
use crate::leases;
use crate::selfheal;
use crate::state::DaemonState;
use crate::telemetry;

/// Why a request was refused.
#[derive(Debug)]
pub enum ApiError {
    Core(RlyError),
    /// An agent's token was used for something only the operator may do. Names that thing.
    OperatorRequired(String),
    /// The shared token was used for something that an agent needs its own for. Names that thing.
    AgentTokenRequired(String),
    /// An agent's own token was used in another agent's name, or for its workspace. The message.
    OtherAgent(String),
}

impl From<RlyError> for ApiError {
    fn from(err: RlyError) -> Self {
        Self::Core(err)
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Core(err) => err.fmt(f),
            Self::OperatorRequired(what) => write!(
                f,
                "{what} needs the operator token; agents have to ask the operator for it"
            ),
            Self::AgentTokenRequired(what) => write!(
                f,
                "{what} needs the agent's own token ({ENV_AGENT_TOKEN}); the one in \
                 .relay/daemon.json only reads"
            ),
            Self::OtherAgent(message) => f.write_str(message),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = match &self {
            Self::Core(err) => core_error_status(err),
            Self::OperatorRequired(_) => (StatusCode::FORBIDDEN, API_CODE_OPERATOR_REQUIRED),
            Self::AgentTokenRequired(_) => (StatusCode::FORBIDDEN, API_CODE_AGENT_TOKEN_REQUIRED),
            Self::OtherAgent(_) => (StatusCode::FORBIDDEN, API_CODE_OTHER_AGENT),
        };
        (
            status,
            Json(ApiErrorBody {
                error: self.to_string(),
                code: Some(code.to_string()),
            }),
        )
            .into_response()
    }
}

fn core_error_status(err: &RlyError) -> (StatusCode, &'static str) {
    match err {
        RlyError::Auth(_) => (StatusCode::FORBIDDEN, "forbidden"),
        RlyError::AgentNotFound(_) => (StatusCode::NOT_FOUND, "agent_not_found"),
        RlyError::WorkspaceNotFound(_) => (StatusCode::NOT_FOUND, "workspace_not_found"),
        RlyError::StateNodeNotFound(_) => (StatusCode::NOT_FOUND, "state_node_not_found"),
        RlyError::AmbiguousStateNode(_) => (StatusCode::BAD_REQUEST, "ambiguous_state_node"),
        RlyError::InvalidArgument(_) => (StatusCode::BAD_REQUEST, "invalid_argument"),
        RlyError::Config(_) => (StatusCode::BAD_REQUEST, "config_error"),
        RlyError::WorkspaceAlreadyExists(_) => (StatusCode::CONFLICT, "workspace_exists"),
        RlyError::ApprovalRequired { .. } => (StatusCode::CONFLICT, "approval_required"),
        RlyError::NothingToPromote(_) => (StatusCode::CONFLICT, "nothing_to_promote"),
        RlyError::DirtyWorkingTree(_) => (StatusCode::CONFLICT, "dirty_working_tree"),
        RlyError::PromoteConflict(_) => (StatusCode::CONFLICT, "promote_conflict"),
        RlyError::CheckoutNotSynced(_) => (StatusCode::CONFLICT, "checkout_not_synced"),
        RlyError::PromoteConfigChange(_) => (StatusCode::CONFLICT, "promote_config_change"),
        RlyError::NotInitialized(_) => (StatusCode::PRECONDITION_FAILED, "not_initialized"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
}

type ApiResult<T> = std::result::Result<Json<T>, ApiError>;

/// `GET /health` — unauthenticated liveness endpoint.
pub async fn health(State(state): State<Arc<DaemonState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        pid: state.lock_info.pid,
        version: state.lock_info.version.clone(),
        started_at_ms: state.lock_info.started_at_ms,
    })
}

/// The operator page, compiled into the binary. It is public, so nothing may be filled in here.
const UI_PAGE: &str = include_str!("../ui/index.html");

/// Inline script and style only, and no connection to anything but this daemon.
const UI_CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'unsafe-inline'; \
    style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'";

const UI_HEADERS: [(HeaderName, &str); 6] = [
    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
    (header::CACHE_CONTROL, "no-store"),
    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    (header::REFERRER_POLICY, "no-referrer"),
    (header::X_FRAME_OPTIONS, "DENY"),
    (header::CONTENT_SECURITY_POLICY, UI_CONTENT_SECURITY_POLICY),
];

/// `GET /ui` — the static operator page, unauthenticated.
pub async fn ui() -> Response {
    (UI_HEADERS, UI_PAGE).into_response()
}

/// `GET /api/v1/dashboard`
pub async fn dashboard(
    State(state): State<Arc<DaemonState>>,
) -> ApiResult<rly_core::DashboardSnapshot> {
    Ok(Json(dashboard::snapshot(&state).await?))
}

/// `GET /api/v1/states`
pub async fn list_states(
    State(state): State<Arc<DaemonState>>,
    Query(query): Query<StatesQuery>,
) -> ApiResult<rly_core::StatesResponse> {
    let resp = state
        .blocking(move |state| dashboard::states(state, &query))
        .await?;
    Ok(Json(resp))
}

/// `GET /api/v1/states/:id`
pub async fn get_state(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> ApiResult<rly_core::StateNode> {
    let node = state
        .blocking(move |state| {
            let node = state.store.get_state_node(&id)?;
            node.ok_or(RlyError::StateNodeNotFound(id))
        })
        .await?;
    Ok(Json(node))
}

/// `GET /api/v1/workspaces`
pub async fn list_workspaces(
    State(state): State<Arc<DaemonState>>,
) -> ApiResult<Vec<rly_core::WorkspaceRecord>> {
    let workspaces = state
        .blocking(|state| state.store.list_workspaces())
        .await?;
    Ok(Json(workspaces))
}

/// `GET /api/v1/status`
pub async fn status(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
) -> ApiResult<rly_core::DaemonStatusResponse> {
    let resp = state.status_for(&caller).await?;
    Ok(Json(resp))
}

/// `POST /api/v1/shutdown`
pub async fn shutdown(State(state): State<Arc<DaemonState>>) -> Json<Value> {
    state.request_shutdown();
    Json(json!({
        "status": "shutting_down",
        "pid": state.lock_info.pid,
    }))
}

/// `GET /api/v1/teams`
pub async fn list_teams(
    State(state): State<Arc<DaemonState>>,
) -> ApiResult<Vec<rly_core::TeamBlueprint>> {
    let teams = state.list_teams()?;
    Ok(Json(teams))
}

/// `POST /api/v1/teams/up`
pub async fn team_up(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<TeamUpRequest>,
) -> ApiResult<rly_core::TeamUpResponse> {
    let resp = state.team_up(req).await?;
    Ok(Json(resp))
}

/// `GET /api/v1/agents`
pub async fn list_agents(
    State(state): State<Arc<DaemonState>>,
) -> Json<Vec<rly_core::RuntimeAgentInfo>> {
    Json(state.list_agents().await)
}

/// `POST /api/v1/agents/spawn`
pub async fn spawn_agent(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<SpawnAgentRequest>,
) -> ApiResult<rly_core::RuntimeAgentInfo> {
    let info = state.spawn_agent(req).await?;
    Ok(Json(info))
}

/// `GET /api/v1/agents/:id`
pub async fn get_agent(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> ApiResult<rly_core::RuntimeAgentInfo> {
    let info = state.get_agent(&id).await?;
    Ok(Json(info))
}

/// `POST /api/v1/agents/:id/stop`
pub async fn stop_agent(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    state.stop_agent(&id).await?;
    Ok(Json(json!({
        "agent_id": id,
        "status": "stopped",
    })))
}

/// `POST /api/v1/agents/:id/prompt`
pub async fn prompt_agent(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(req): Json<PromptAgentRequest>,
) -> ApiResult<Value> {
    state.send_prompt(&id, &req.prompt).await?;
    Ok(Json(json!({
        "agent_id": id,
        "status": "sent",
    })))
}

/// `POST /api/v1/agents/:id/handoff`
pub async fn handoff_agent(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<ApiHandoffRequest>,
) -> ApiResult<rly_core::HandoffOutcome> {
    auth::check_handoff(&state, &caller, &id, req.force).await?;
    let outcome = state.handoff_agent(&caller, &id, req).await?;
    Ok(Json(outcome))
}

/// `POST /api/v1/agents/:id/compute`
pub async fn compute_agent(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(req): Json<ApiComputeRequest>,
) -> ApiResult<rly_core::HandoffOutcome> {
    let outcome = state.compute_switch_agent(&id, req).await?;
    Ok(Json(outcome))
}

/// `POST /api/v1/agents/:id/telemetry`
pub async fn ingest_telemetry(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(req): Json<TelemetryIngestRequest>,
) -> ApiResult<rly_core::TelemetryIngestResponse> {
    let resp = telemetry::ingest_telemetry(&state, &id, req).await?;
    Ok(Json(resp))
}

/// `GET /api/v1/approvals`
pub async fn list_approvals(
    State(state): State<Arc<DaemonState>>,
) -> Json<Vec<rly_core::PendingApproval>> {
    Json(state.list_approvals().await)
}

/// `POST /api/v1/approvals/:id/resolve`
pub async fn resolve_approval(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(req): Json<ResolveApprovalRequest>,
) -> ApiResult<rly_core::ResolveApprovalResponse> {
    let resp = state.resolve_approval(&id, req.approve).await?;
    Ok(Json(resp))
}

/// `POST /api/v1/bus/send`
pub async fn bus_send(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<BusSendRequest>,
) -> ApiResult<rly_core::AgentMessage> {
    auth::check_bus_sender(&caller, &req)?;
    let msg = state.send_on_bus(&caller, req).await?;
    Ok(Json(msg))
}

/// `GET /api/v1/bus/messages`
pub async fn bus_messages(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Query(query): Query<BusMessagesQuery>,
) -> ApiResult<Vec<rly_core::AgentMessage>> {
    auth::check_bus_read(&caller, &query)?;
    let msgs = bus::read_messages_for(&state, &caller, &query)?;
    Ok(Json(msgs))
}

/// `POST /api/v1/checkpoints`
pub async fn checkpoint(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<CheckpointApiRequest>,
) -> ApiResult<CheckpointApiResponse> {
    let node = state.checkpoint(auth::own_checkpoint(&state, &caller, req).await?)?;
    Ok(Json(CheckpointApiResponse { node }))
}

/// `POST /api/v1/rewind`
pub async fn rewind(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<RewindApiRequest>,
) -> ApiResult<rly_core::RewindApiResponse> {
    let resp = state.rewind(auth::own_rewind(&state, &caller, req).await?)?;
    Ok(Json(resp))
}

/// `POST /api/v1/workspaces/sync`
pub async fn sync_workspace(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<WorkspaceSyncRequest>,
) -> ApiResult<WorkspaceSyncResponse> {
    auth::check_sync(&state, &caller, &req).await?;
    Ok(Json(state.sync_workspace(&caller, req).await?))
}

/// `POST /api/v1/fork`
pub async fn fork(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<ForkApiRequest>,
) -> ApiResult<rly_core::WorkspaceRecord> {
    auth::check_fork(&state, &caller, &req).await?;
    let ws = state.fork_by(&caller, req).await?;
    Ok(Json(ws))
}

/// `POST /api/v1/gate/run`
pub async fn gate_run(
    State(state): State<Arc<DaemonState>>,
) -> ApiResult<rly_core::GateRunOutcome> {
    let outcome = state.gate_run().await?;
    Ok(Json(outcome))
}

/// `GET /api/v1/gate/status`
pub async fn gate_status(State(state): State<Arc<DaemonState>>) -> ApiResult<rly_core::GateStatus> {
    let status = state.gate_status().await?;
    Ok(Json(status))
}

/// `POST /api/v1/promote`
pub async fn promote(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<PromoteApiRequest>,
) -> ApiResult<rly_core::PromoteResult> {
    let result = state.promote(req).await?;
    Ok(Json(result))
}

/// To be a constant of `rly_core`, beside the others.
pub const ROUTE_CHECKOUT_SYNC: &str = "/api/v1/checkout/sync";

/// The answer of [`ROUTE_CHECKOUT_SYNC`], as `rly sync --json` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckoutSyncResponse {
    pub result: CheckoutSyncResult,
    pub branch: Option<String>,
    pub commit: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutSyncResult {
    NothingToDo,
    Synced,
    /// The branch has other commits since, so what the promote left open does not fit any more.
    MovedOn,
}

/// `POST /api/v1/checkout/sync`: `rly sync`, between the promotes and gate runs of this daemon.
pub async fn sync_checkout(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
) -> ApiResult<CheckoutSyncResponse> {
    auth::check_checkout_sync(&state, &caller).await?;
    let (result, branch, commit) = match state.sync_checkout().await? {
        CheckoutRetry::NothingPending => (CheckoutSyncResult::NothingToDo, None, None),
        CheckoutRetry::Synced { branch, commit } => {
            (CheckoutSyncResult::Synced, Some(branch), Some(commit))
        }
        CheckoutRetry::MovedOn { branch } => (CheckoutSyncResult::MovedOn, Some(branch), None),
        CheckoutRetry::NotCheckedOut { branch } => {
            return Err(RlyError::InvalidArgument(format!(
                "the checkout that a promote left behind is that of `{branch}`, which is not \
                 checked out now. Nothing was changed. Next: `git switch {branch}`, then `rly \
                 sync` again"
            ))
            .into())
        }
    };
    Ok(Json(CheckoutSyncResponse {
        result,
        branch,
        commit,
    }))
}

/// `POST /api/v1/hook/pre-edit`
pub async fn hook_pre_edit(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<HookPreEditRequest>,
) -> ApiResult<rly_core::HookPreEditResponse> {
    let resp = bus::pre_edit_hook(&state, auth::own_pre_edit(&caller, req)).await?;
    Ok(Json(resp))
}

/// `GET /api/v1/leases`
pub async fn list_leases(
    State(state): State<Arc<DaemonState>>,
    Query(query): Query<LeasesQuery>,
) -> ApiResult<rly_core::LeasesResponse> {
    let resp = state
        .blocking(move |state| leases::list(state, &query))
        .await?;
    Ok(Json(resp))
}

/// What an agent may not ask of another agent's workspace, in the words of a refusal.
const LEASE_TOUCH: &str = "a lease refresh";
const LEASE_RELEASE: &str = "a release of leases";

/// `POST /api/v1/leases/touch`
pub async fn touch_lease(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<LeaseTouchRequest>,
) -> ApiResult<rly_core::LeaseTouchResponse> {
    auth::check_workspace(&state, &caller, &req.workspace, LEASE_TOUCH).await?;
    let resp = state
        .blocking(move |state| leases::touch(state, &req))
        .await?;
    Ok(Json(resp))
}

/// `POST /api/v1/leases/release`
pub async fn release_leases(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<LeaseReleaseRequest>,
) -> ApiResult<rly_core::LeaseReleaseResponse> {
    auth::check_workspace(&state, &caller, &req.workspace, LEASE_RELEASE).await?;
    let resp = state
        .blocking(move |state| leases::release(state, &req))
        .await?;
    Ok(Json(resp))
}

/// `GET /api/v1/alerts`
pub async fn list_alerts(
    State(state): State<Arc<DaemonState>>,
    Query(query): Query<AlertsQuery>,
) -> ApiResult<Vec<rly_core::SemanticAlert>> {
    let resp = state
        .blocking(move |state| leases::alerts(state, &query))
        .await?;
    Ok(Json(resp))
}

/// `GET /api/v1/gate/heal`
pub async fn gate_heal(State(state): State<Arc<DaemonState>>) -> Json<rly_core::SelfHealResponse> {
    Json(selfheal::status(&state).await)
}

/// `POST /api/v1/team/control`
pub async fn team_control(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<TeamControlRequest>,
) -> ApiResult<rly_core::TeamControlResponse> {
    let req = auth::own_team_control(&state, &caller, req).await?;
    let resp = state.team_control(&caller, req).await?;
    Ok(Json(resp))
}

#[derive(Debug, Deserialize)]
struct RpcHandoffParams {
    agent_id: String,
    #[serde(flatten)]
    request: ApiHandoffRequest,
}

#[derive(Debug, Deserialize)]
struct RpcComputeParams {
    agent_id: String,
    #[serde(flatten)]
    request: ApiComputeRequest,
}

type RpcResult = std::result::Result<Value, (i32, String)>;

/// Every method `rpc_dispatch` knows. A method that is not listed is not dispatched, so that none
/// can be added without a test asking which token it needs.
pub(crate) const RPC_METHODS: [&str; 22] = [
    "status",
    "checkpoint",
    "rewind",
    "workspaces.sync",
    "fork",
    "gate.run",
    "agents.compute",
    "team.up",
    RPC_BUS_SEND,
    RPC_BUS_MESSAGES,
    RPC_GATE_STATUS,
    RPC_GATE_HEAL,
    RPC_AGENTS_LIST,
    RPC_AGENTS_HANDOFF,
    RPC_HOOK_PRE_EDIT,
    RPC_LEASES_LIST,
    RPC_LEASES_TOUCH,
    RPC_LEASES_RELEASE,
    RPC_ALERTS_LIST,
    RPC_DASHBOARD,
    RPC_STATES_LIST,
    RPC_PROMOTE,
];

fn rpc_error(err: ApiError) -> (i32, String) {
    let code = match &err {
        ApiError::Core(_) => -32000,
        ApiError::OperatorRequired(_) => RPC_ERROR_OPERATOR_REQUIRED,
        ApiError::AgentTokenRequired(_) => RPC_ERROR_AGENT_TOKEN_REQUIRED,
        ApiError::OtherAgent(_) => RPC_ERROR_OTHER_AGENT,
    };
    (code, err.to_string())
}

/// Omitted or null params mean `{}`.
fn rpc_params<P: DeserializeOwned>(
    method: &str,
    params: Value,
) -> std::result::Result<P, (i32, String)> {
    let params = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(params)
        .map_err(|e| (-32602, format!("invalid params for {method}: {e}")))
}

/// Run a synchronous service call.
async fn rpc_blocking<P, T>(
    state: &Arc<DaemonState>,
    params: P,
    call: fn(&DaemonState, &P) -> rly_core::Result<T>,
) -> RpcResult
where
    P: Send + 'static,
    T: Serialize + Send + 'static,
{
    state
        .blocking(move |state| Ok(serde_json::to_value(call(state, &params)?)?))
        .await
        .map_err(|e| (-32000, e.to_string()))
}

fn rpc_failure(id: Value, (code, message): (i32, String)) -> Json<JsonRpcResponse> {
    let mut response = JsonRpcResponse::err(id, code, message);
    let name = match code {
        RPC_ERROR_OPERATOR_REQUIRED => Some(API_CODE_OPERATOR_REQUIRED),
        RPC_ERROR_AGENT_TOKEN_REQUIRED => Some(API_CODE_AGENT_TOKEN_REQUIRED),
        RPC_ERROR_OTHER_AGENT => Some(API_CODE_OTHER_AGENT),
        _ => None,
    };
    if let (Some(error), Some(name)) = (response.error.as_mut(), name) {
        error.data = Some(json!({ "code": name }));
    }
    Json(response)
}

/// `POST /rpc` — JSON-RPC 2.0 dispatcher. Each method is checked against the caller's token.
pub async fn rpc_dispatch(
    State(state): State<Arc<DaemonState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<JsonRpcRequest>,
) -> Json<JsonRpcResponse> {
    if req.jsonrpc != "2.0" {
        return Json(JsonRpcResponse::err(
            req.id,
            -32600,
            "invalid jsonrpc version (expected \"2.0\")",
        ));
    }

    let id = req.id.clone();
    let (required, own_token) = (
        rpc_required_scope(&req.method),
        rpc_needs_own_token(&req.method),
    );
    let what = format!("`{}`", req.method);
    if let Err(refused) = auth::check_caller(&caller, required, own_token, what) {
        return rpc_failure(id, rpc_error(refused));
    }
    match call_method(state, caller, req).await {
        Ok(val) => Json(JsonRpcResponse::ok(id, val)),
        Err(error) => rpc_failure(id, error),
    }
}

/// Does what `req` asks for. The token opens the method; what is checked here is what the caller may
/// not ask of it, also for the methods that are the operator's today.
pub(crate) async fn call_method(
    state: Arc<DaemonState>,
    caller: Caller,
    req: JsonRpcRequest,
) -> RpcResult {
    let method = req.method.as_str();
    let known = RPC_METHODS.contains(&method);
    match method {
        other if !known => Err((-32601, format!("method not found: `{other}`"))),

        "status" => state
            .status_for(&caller)
            .await
            .and_then(|v| Ok(serde_json::to_value(v)?))
            .map_err(|e| (-32000, e.to_string())),

        RPC_BUS_SEND => match serde_json::from_value::<BusSendRequest>(req.params) {
            Ok(params) => match auth::check_bus_sender(&caller, &params) {
                Ok(()) => state
                    .send_on_bus(&caller, params)
                    .await
                    .and_then(|v| Ok(serde_json::to_value(v)?))
                    .map_err(|e| (-32000, e.to_string())),
                Err(refused) => Err(rpc_error(refused)),
            },
            Err(e) => Err((-32602, format!("invalid params for bus.send: {e}"))),
        },

        RPC_BUS_MESSAGES => {
            let query = if req.params.is_null() {
                Ok(BusMessagesQuery::default())
            } else {
                serde_json::from_value::<BusMessagesQuery>(req.params)
            };
            match query {
                Ok(q) => match auth::check_bus_read(&caller, &q) {
                    Ok(()) => bus::read_messages_for(&state, &caller, &q)
                        .and_then(|v| Ok(serde_json::to_value(v)?))
                        .map_err(|e| (-32000, e.to_string())),
                    Err(refused) => Err(rpc_error(refused)),
                },
                Err(e) => Err((-32602, format!("invalid params for bus.messages: {e}"))),
            }
        }

        "checkpoint" => match serde_json::from_value::<CheckpointApiRequest>(req.params) {
            Ok(params) => {
                let params = auth::own_checkpoint(&state, &caller, params).await;
                state
                    .checkpoint(params.map_err(rpc_error)?)
                    .and_then(|node| Ok(serde_json::to_value(CheckpointApiResponse { node })?))
                    .map_err(|e| (-32000, e.to_string()))
            }
            Err(e) => Err((-32602, format!("invalid params for checkpoint: {e}"))),
        },

        "rewind" => match serde_json::from_value::<RewindApiRequest>(req.params) {
            Ok(params) => {
                let params = auth::own_rewind(&state, &caller, params).await;
                state
                    .rewind(params.map_err(rpc_error)?)
                    .and_then(|v| Ok(serde_json::to_value(v)?))
                    .map_err(|e| (-32000, e.to_string()))
            }
            Err(e) => Err((-32602, format!("invalid params for rewind: {e}"))),
        },

        "workspaces.sync" => {
            let params: WorkspaceSyncRequest = rpc_params(method, req.params)?;
            let allowed = auth::check_sync(&state, &caller, &params).await;
            allowed.map_err(rpc_error)?;
            state
                .sync_workspace(&caller, params)
                .await
                .and_then(|v| Ok(serde_json::to_value(v)?))
                .map_err(|e| (-32000, e.to_string()))
        }

        "fork" => match serde_json::from_value::<ForkApiRequest>(req.params) {
            Ok(params) => match auth::check_fork(&state, &caller, &params).await {
                Ok(()) => state
                    .fork_by(&caller, params)
                    .await
                    .and_then(|v| Ok(serde_json::to_value(v)?))
                    .map_err(|e| (-32000, e.to_string())),
                Err(refused) => Err(rpc_error(refused)),
            },
            Err(e) => Err((-32602, format!("invalid params for fork: {e}"))),
        },

        "gate.run" => state
            .gate_run()
            .await
            .and_then(|v| Ok(serde_json::to_value(v)?))
            .map_err(|e| (-32000, e.to_string())),

        RPC_GATE_STATUS => state
            .gate_status()
            .await
            .and_then(|v| Ok(serde_json::to_value(v)?))
            .map_err(|e| (-32000, e.to_string())),

        RPC_AGENTS_LIST => {
            serde_json::to_value(state.list_agents().await).map_err(|e| (-32000, e.to_string()))
        }

        RPC_AGENTS_HANDOFF => match serde_json::from_value::<RpcHandoffParams>(req.params) {
            Ok(RpcHandoffParams { agent_id, request }) => {
                match auth::check_handoff(&state, &caller, &agent_id, request.force).await {
                    Ok(()) => state
                        .handoff_agent(&caller, &agent_id, request)
                        .await
                        .and_then(|v| Ok(serde_json::to_value(v)?))
                        .map_err(|e| (-32000, e.to_string())),
                    Err(refused) => Err(rpc_error(refused)),
                }
            }
            Err(e) => Err((-32602, format!("invalid params for agents.handoff: {e}"))),
        },

        "agents.compute" => match serde_json::from_value::<RpcComputeParams>(req.params) {
            Ok(params) => state
                .compute_switch_agent(&params.agent_id, params.request)
                .await
                .and_then(|v| Ok(serde_json::to_value(v)?))
                .map_err(|e| (-32000, e.to_string())),
            Err(e) => Err((-32602, format!("invalid params for agents.compute: {e}"))),
        },

        "team.up" => match serde_json::from_value::<TeamUpRequest>(req.params) {
            Ok(params) => state
                .team_up(params)
                .await
                .and_then(|v| Ok(serde_json::to_value(v)?))
                .map_err(|e| (-32000, e.to_string())),
            Err(e) => Err((-32602, format!("invalid params for team.up: {e}"))),
        },

        RPC_HOOK_PRE_EDIT => match serde_json::from_value::<HookPreEditRequest>(req.params) {
            Ok(params) => bus::pre_edit_hook(&state, auth::own_pre_edit(&caller, params))
                .await
                .and_then(|v| Ok(serde_json::to_value(v)?))
                .map_err(|e| (-32000, e.to_string())),
            Err(e) => Err((-32602, format!("invalid params for hook.pre_edit: {e}"))),
        },

        RPC_DASHBOARD => dashboard::snapshot(&state)
            .await
            .and_then(|v| Ok(serde_json::to_value(v)?))
            .map_err(|e| (-32000, e.to_string())),

        RPC_STATES_LIST => {
            rpc_blocking(&state, rpc_params(method, req.params)?, dashboard::states).await
        }

        RPC_LEASES_LIST => {
            rpc_blocking(&state, rpc_params(method, req.params)?, leases::list).await
        }

        RPC_LEASES_TOUCH => {
            let params: LeaseTouchRequest = rpc_params(method, req.params)?;
            auth::check_workspace(&state, &caller, &params.workspace, LEASE_TOUCH)
                .await
                .map_err(rpc_error)?;
            rpc_blocking(&state, params, leases::touch).await
        }

        RPC_LEASES_RELEASE => {
            let params: LeaseReleaseRequest = rpc_params(method, req.params)?;
            auth::check_workspace(&state, &caller, &params.workspace, LEASE_RELEASE)
                .await
                .map_err(rpc_error)?;
            rpc_blocking(&state, params, leases::release).await
        }

        RPC_ALERTS_LIST => {
            rpc_blocking(&state, rpc_params(method, req.params)?, leases::alerts).await
        }

        RPC_GATE_HEAL => serde_json::to_value(selfheal::status(&state).await)
            .map_err(|e| (-32000, e.to_string())),

        RPC_PROMOTE => {
            // Omitted params promote everything that is verified.
            let params = match req.params {
                Value::Null => Ok(PromoteApiRequest::default()),
                params => serde_json::from_value::<PromoteApiRequest>(params),
            };
            match params {
                Ok(params) => state
                    .promote(params)
                    .await
                    .and_then(|v| Ok(serde_json::to_value(v)?))
                    .map_err(|e| (-32000, e.to_string())),
                Err(e) => Err((-32602, format!("invalid params for {RPC_PROMOTE}: {e}"))),
            }
        }

        other => Err((-32601, format!("method not found: `{other}`"))),
    }
}

/// `GET /ws` — WebSocket event stream broadcasting `DaemonEvent` JSON frames, for the operator.
///
/// The token comes in the `Authorization` header or, from a browser, as a subprotocol. It is
/// checked before the upgrade, so that a refusal does not depend on the rest of the request.
pub async fn ws_handler(
    State(state): State<Arc<DaemonState>>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let token = extract_bearer_header(&headers).or_else(|| extract_ws_protocol_token(&headers));
    let Some(caller) = auth::caller(&state, token).await else {
        return unauthorized_response();
    };
    let required = required_scope("GET", ROUTE_WS);
    if let Err(refused) = auth::check_caller(&caller, required, false, format!("GET {ROUTE_WS}")) {
        return refused.into_response();
    }
    // From here on, not from when the socket is ready: a client that sees the answer must not miss
    // an event, or a shutdown, that comes right after it.
    let events_rx = state.events_tx.subscribe();
    let shutdown_rx = state.shutdown_tx.subscribe();
    match ws {
        Ok(ws) => ws
            .protocols([WS_PROTOCOL])
            .on_upgrade(move |socket| handle_ws_connection(socket, events_rx, shutdown_rx)),
        Err(rejection) => rejection.into_response(),
    }
}

async fn handle_ws_connection(
    socket: WebSocket,
    mut events_rx: broadcast::Receiver<DaemonEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let (mut sender, mut receiver) = socket.split();

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = sender.send(Message::Close(None)).await;
                    break;
                }
            }
            event = events_rx.recv() => {
                match event {
                    Ok(ev) => {
                        match serde_json::to_string(&ev) {
                            Ok(payload) => {
                                if sender.send(Message::Text(payload)).await.is_err() {
                                    break;
                                }
                            }
                            Err(_) => continue,
                        }
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Ping(bytes))) => {
                        if sender.send(Message::Pong(bytes)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
}
