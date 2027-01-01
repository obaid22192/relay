//! Who may call what: the tokens of `rly_core::auth`, checked per route; the names and workspaces
//! that an agent's own token stands for; and the parts of a request that only the operator may set
//! although the route is open to agents.

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::{MatchedPath, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rly_core::{
    handoff_required_scope, needs_own_token, required_scope, ws_bearer_from_protocols, AdapterMode,
    AgentRole, ApiErrorBody, BusMessagesQuery, BusSendRequest, Caller, CheckpointApiRequest,
    ForkApiRequest, HookPreEditRequest, RewindApiRequest, RlyError, TeamControlRequest, TokenScope,
    WorkspaceSyncRequest, API_CODE_UNAUTHORIZED,
};
use rly_runtime::permission_mode_args;

use crate::approvals::check_agent_cli;
use crate::bus;
use crate::routes::ApiError;
use crate::selfheal::direct_channel_agent;
use crate::state::DaemonState;

/// Constant-time byte-slice comparison to avoid timing side-channels on bearer token validation.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Extract a Bearer token from the `Authorization` header (`Bearer <token>`).
pub fn extract_bearer_header(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// The token a browser offers for `/ws` in place of the `Authorization` header it cannot set.
pub fn extract_ws_protocol_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(ws_bearer_from_protocols)
}

/// Whose token `candidate` is, or `None` for a token this daemon did not issue, or not to an agent
/// that is still there.
pub async fn caller(state: &DaemonState, candidate: Option<&str>) -> Option<Caller> {
    let candidate = candidate.filter(|token| !token.is_empty())?.as_bytes();
    // Always all of them, so that the time taken does not tell which one was closer.
    let operator = constant_time_eq(state.operator_lock.token.as_bytes(), candidate);
    let shared = constant_time_eq(state.lock_info.token.as_bytes(), candidate);
    let agent = state.tokens.holder(candidate);
    if operator {
        Some(Caller::Operator)
    } else if let Some(agent_id) = agent {
        // Its end may not have been told: a terminal reports none.
        state.forget_if_ended(&agent_id).await;
        let known = state.tokens.holder(candidate)? == agent_id;
        known.then_some(Caller::Agent { agent_id })
    } else if shared {
        Some(Caller::Shared)
    } else {
        None
    }
}

/// Whether the token of `caller` opens `what`, which needs the scope `required` and, if
/// `own_token`, a token that says which agent is calling.
pub fn check_caller(
    caller: &Caller,
    required: TokenScope,
    own_token: bool,
    what: impl Into<String>,
) -> Result<(), ApiError> {
    if !caller.scope().allows(required) {
        Err(ApiError::OperatorRequired(what.into()))
    } else if own_token && *caller == Caller::Shared {
        Err(ApiError::AgentTokenRequired(what.into()))
    } else {
        Ok(())
    }
}

/// Why `caller`, which is not the operator, may not do `what`. `why` names the other agent.
fn other_agent(caller: &Caller, what: &str, why: &str) -> ApiError {
    match caller.agent_id() {
        Some(own) => ApiError::OtherAgent(format!("refused {what} by agent `{own}`: {why}")),
        None => ApiError::AgentTokenRequired(what.to_string()),
    }
}

/// An agent asks and speaks under its own name only.
fn check_name(caller: &Caller, named: &str, what: &str) -> Result<(), ApiError> {
    if caller.is(named) {
        return Ok(());
    }
    let why = format!("the request is in the name of `{named}`");
    Err(other_agent(caller, what, &why))
}

/// An agent changes only the workspace it works in, whoever made that.
pub async fn check_workspace(
    state: &DaemonState,
    caller: &Caller,
    workspace: &str,
    what: &str,
) -> Result<(), ApiError> {
    if *caller == Caller::Operator {
        return Ok(());
    }
    let found = state.store.get_workspace(workspace)?;
    let found = found.ok_or_else(|| RlyError::WorkspaceNotFound(workspace.to_string()))?;
    let own = match caller.agent_id() {
        Some(agent_id) => state.runtime.get_agent(agent_id).await,
        None => None,
    };
    if own.is_some_and(|agent| agent.workspace_id == found.id) {
        return Ok(());
    }
    let why = format!(
        "it works in another workspace than `{}`, which is that of `{}`",
        found.name, found.agent_id
    );
    Err(other_agent(caller, what, &why))
}

/// The role that `caller` was started with. What a request says about it is only a claim.
async fn recorded_role(state: &DaemonState, caller: &Caller) -> Option<AgentRole> {
    let agent = state.runtime.get_agent(caller.agent_id()?).await;
    agent.map(|agent| agent.role)
}

/// An agent may ask for a handoff of itself, and a Lead for that of any agent, as long as it is
/// running. Of one that is not, the handoff would start a process in a workspace that has none,
/// which is a spawn, on whatever CLI the workspace record names.
pub async fn check_handoff(
    state: &DaemonState,
    caller: &Caller,
    agent_id: &str,
    force: bool,
) -> Result<(), ApiError> {
    let required = handoff_required_scope(force);
    check_caller(caller, required, true, "a forced handoff")?;
    if !caller.is(agent_id) && recorded_role(state, caller).await != Some(AgentRole::Lead) {
        let what = format!("a handoff of `{agent_id}`");
        let why = "only a Lead may do that to another agent";
        return Err(other_agent(caller, &what, why));
    }
    let running = state.is_agent_running(agent_id).await;
    only_operator_if(caller, !running, || {
        format!("a handoff of `{agent_id}`, which is not running,")
    })
}

/// Permission modes an agent may start another one in. `auto` is left to people.
const AGENT_PERMISSION_MODES: [&str; 2] = ["accept-edits", "plan"];

/// `req` as `caller` may ask for it: in its own name, and in the role it was started with.
///
/// The CLI allowlist of team control looks at a name. Everything else that decides what runs under
/// it, and how confined, is the operator's: an agent may ask for what `rly_team_control` offers.
pub async fn own_team_control(
    state: &DaemonState,
    caller: &Caller,
    mut req: TeamControlRequest,
) -> Result<TeamControlRequest, ApiError> {
    check_name(caller, &req.caller_agent_id, "team control")?;
    if *caller != Caller::Operator {
        // Not known only while its process is being started.
        req.caller_role = recorded_role(state, caller)
            .await
            .unwrap_or(AgentRole::Worker);
    }
    check_team_control(state, caller, &req).await?;
    Ok(req)
}

async fn check_team_control(
    state: &DaemonState,
    caller: &Caller,
    req: &TeamControlRequest,
) -> Result<(), ApiError> {
    let (spawn, compute) = (req.spawn.as_ref(), req.compute.as_ref());
    let own_program = spawn.is_some_and(|s| s.cli_binary_override.is_some())
        || compute.is_some_and(|c| c.cli_binary_override.is_some());
    only_operator_if(caller, own_program, || "`cli_binary_override`".to_string())?;
    let mode = compute.and_then(|c| c.permission_mode.as_deref());
    let own_mode = mode.is_some_and(|mode| !AGENT_PERMISSION_MODES.contains(&mode));
    only_operator_if(caller, own_mode, || {
        format!("the permission mode `{}`", mode.unwrap_or_default())
    })?;
    // An escalation is a handoff to another compute.
    let escalate = req.action.trim().eq_ignore_ascii_case("escalate");
    if let Some(target) = req.target_agent_id.as_deref().filter(|_| escalate) {
        let running = state.is_agent_running(target).await;
        only_operator_if(caller, !running, || {
            format!("an escalation of `{target}`, which is not running,")
        })?;
    }
    let Some(spawn) = spawn else {
        return Ok(());
    };
    only_operator_if(caller, !spawn.env.is_empty(), || {
        "`env` of a new agent".to_string()
    })?;
    // Arguments can name programs too, such as those of an MCP server.
    let known_args = spawn.extra_args.is_empty()
        || AGENT_PERMISSION_MODES.iter().any(|mode| {
            permission_mode_args(&spawn.cli, mode).is_ok_and(|args| args == spawn.extra_args)
        });
    only_operator_if(caller, !known_args, || {
        format!(
            "`extra_args` of a new agent, other than for the permission modes {},",
            AGENT_PERMISSION_MODES.join(" and ")
        )
    })?;
    let terminal = spawn.mode == AdapterMode::InteractivePty;
    only_operator_if(caller, terminal, || {
        "a new agent in an interactive terminal".to_string()
    })?;
    let role = spawn.role.unwrap_or(AgentRole::Worker);
    only_operator_if(caller, role != AgentRole::Worker, || {
        format!("a new agent with the role `{role}`")
    })?;
    only_operator_if(caller, spawn.dry_run, || {
        "`dry_run` of a new agent".to_string()
    })?;
    let taken = state.is_name_running(&spawn.name).await;
    only_operator_if(caller, taken, || {
        format!(
            "a new agent in the place of `{}`, which is running,",
            spawn.name.trim()
        )
    })
}

/// `req` as `caller` may ask for it. The gate prompts the agent of a checkpoint about it, and the
/// commit of a promote names it, so for an agent that is itself. What it says about the compute is
/// not taken either.
pub async fn own_checkpoint(
    state: &DaemonState,
    caller: &Caller,
    mut req: CheckpointApiRequest,
) -> Result<CheckpointApiRequest, ApiError> {
    let what = format!("a checkpoint of `{}`", req.workspace);
    check_workspace(state, caller, &req.workspace, &what).await?;
    if let Some(own) = caller.agent_id() {
        check_name(caller, req.agent_id.as_deref().unwrap_or(own), &what)?;
        req.agent_id = Some(own.to_string());
        req.compute = None;
    }
    Ok(req)
}

/// The alerts of the pre-edit hook are recorded for the agent that edits. That is the caller, if it
/// says so with its own token; no edit is held up over it.
pub fn own_pre_edit(caller: &Caller, mut req: HookPreEditRequest) -> HookPreEditRequest {
    if let Some(own) = caller.agent_id() {
        req.agent_id = own.to_string();
    }
    req
}

/// The CLI of a workspace is what a later handoff in it starts, and its agent is the one that the
/// gate prompts with what the check of its checkpoints prints.
pub async fn check_fork(
    state: &DaemonState,
    caller: &Caller,
    req: &ForkApiRequest,
) -> Result<(), ApiError> {
    let cli = req.compute.as_ref().map(|compute| compute.cli.as_str());
    let own_program = cli.is_some_and(|cli| check_agent_cli(cli).is_err());
    only_operator_if(caller, own_program, || {
        format!("a fork that runs `{}`", cli.unwrap_or_default())
    })?;
    let agent_id = req.agent_id.as_deref().unwrap_or(&req.new_name);
    let of_another = agent_id != req.new_name || state.runtime.get_agent(agent_id).await.is_some();
    only_operator_if(caller, of_another, || {
        format!("a fork for `{agent_id}`, which is not a new agent named like the fork,")
    })?;
    // A fork is a copy of the last checkpoint of the workspace: what another agent has written.
    // A Lead reads the work of its team anyway.
    if *caller == Caller::Operator || recorded_role(state, caller).await == Some(AgentRole::Lead) {
        return Ok(());
    }
    let what = format!("a fork of `{}`", req.workspace);
    check_workspace(state, caller, &req.workspace, &what).await
}

/// A sync writes into the workspace, so an agent asks for one of its own only. What it brings in are
/// the commits of a branch, which every agent can read. A Lead keeps the workspaces of its team up
/// to date.
pub async fn check_sync(
    state: &DaemonState,
    caller: &Caller,
    req: &WorkspaceSyncRequest,
) -> Result<(), ApiError> {
    if recorded_role(state, caller).await == Some(AgentRole::Lead) {
        return Ok(());
    }
    let what = format!("a sync of `{}`", req.workspace);
    check_workspace(state, caller, &req.workspace, &what).await
}

/// The checkout is the user's own, and what is brought into it was promoted already: a Lead may ask
/// for that, other agents have no business there.
pub async fn check_checkout_sync(state: &DaemonState, caller: &Caller) -> Result<(), ApiError> {
    let lead = recorded_role(state, caller).await == Some(AgentRole::Lead);
    only_operator_if(caller, !lead, || {
        "a sync of the checkout by anyone but a Lead".to_string()
    })
}

/// `req` as `caller` may ask for it, with the full id of the state. A rewind puts the files of that
/// state into the workspace. For an agent it is a state of its own workspace, or one that the head
/// of that builds on (what the workspace was forked from): any other is what another agent has
/// written, which it may not fork either ([`check_fork`]).
pub async fn own_rewind(
    state: &DaemonState,
    caller: &Caller,
    mut req: RewindApiRequest,
) -> Result<RewindApiRequest, ApiError> {
    let what = format!("a rewind of `{}`", req.workspace);
    check_workspace(state, caller, &req.workspace, &what).await?;
    if *caller == Caller::Operator || recorded_role(state, caller).await == Some(AgentRole::Lead) {
        return Ok(req);
    }
    let found = state.store.get_workspace(&req.workspace)?;
    let own = found.ok_or_else(|| RlyError::WorkspaceNotFound(req.workspace.clone()))?;
    let found = state.store.get_state_node(&req.state_id)?;
    let node = found.ok_or_else(|| RlyError::StateNodeNotFound(req.state_id.clone()))?;
    if node.workspace_id != own.id && !builds_on(state, own.head_state_id, &node.id)? {
        let why = format!(
            "state `{}` is of workspace `{}`, and `{}` does not build on it",
            node.id, node.workspace_id, own.name
        );
        return Err(other_agent(caller, &what, &why));
    }
    req.state_id = node.id;
    Ok(req)
}

/// Whether the state `head` is `state_id`, or has it among its ancestors.
fn builds_on(state: &DaemonState, head: Option<String>, state_id: &str) -> rly_core::Result<bool> {
    let mut seen = HashSet::new();
    let mut next: Vec<String> = head.into_iter().collect();
    while let Some(id) = next.pop() {
        if id == state_id {
            return Ok(true);
        }
        if let Some(node) = state.store.get_state_node(&id)? {
            next.extend(
                node.parents
                    .into_iter()
                    .filter(|id| seen.insert(id.clone())),
            );
        }
    }
    Ok(false)
}

/// A direct channel (`dm:<agent>`) is read by that agent and by the operator: what the gate
/// tells an agent about its work, and what agents tell each other, is not for every process
/// that can read the shared token. Asked for by name it is refused; in a read of every channel
/// it is left out ([`bus::read_messages_for`]).
pub fn check_bus_read(caller: &Caller, query: &BusMessagesQuery) -> Result<(), ApiError> {
    let of = query.channel.as_deref().and_then(direct_channel_agent);
    match of {
        Some(agent_id) if !caller.is(agent_id) => {
            let what = format!("reading the direct channel of `{agent_id}`");
            Err(other_agent(caller, &what, "it reads its own only"))
        }
        _ => Ok(()),
    }
}

/// On the bus, a message without a sender is the operator's. What an agent says there must not pass
/// for the word of the operator, of Relay, or of another agent.
pub fn check_bus_sender(caller: &Caller, req: &BusSendRequest) -> Result<(), ApiError> {
    let sender = req.from_agent.as_deref().unwrap_or_default();
    only_operator_if(caller, !bus::is_agent_sender(sender), || {
        "a message whose `from_agent` is missing, a name that Relay or the operator uses, or not \
         plain text,"
            .to_string()
    })?;
    check_name(caller, sender, "a message on the bus")
}

fn only_operator_if(
    caller: &Caller,
    condition: bool,
    what: impl FnOnce() -> String,
) -> Result<(), ApiError> {
    if condition && *caller != Caller::Operator {
        return Err(ApiError::OperatorRequired(what()));
    }
    Ok(())
}

/// Standard `401 Unauthorized` JSON response for missing or invalid bearer tokens.
pub fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ApiErrorBody {
            error: "unauthorized: missing or invalid bearer token".to_string(),
            code: Some(API_CODE_UNAUTHORIZED.to_string()),
        }),
    )
        .into_response()
}

/// Axum middleware enforcing `Authorization: Bearer <token>` on `/api/v1/*` and `/rpc`: `401` for
/// an unknown token, `403` for one that does not open the route. Handlers find the [`Caller`] in
/// the request extensions.
pub async fn require_bearer_auth(
    State(state): State<Arc<DaemonState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(caller) = caller(&state, extract_bearer_header(request.headers())).await else {
        return unauthorized_response();
    };
    let method = request.method().as_str();
    // The route that was matched, so that the check and the router cannot read a path differently.
    let path = match request.extensions().get::<MatchedPath>() {
        Some(route) => route.as_str(),
        None => request.uri().path(),
    };
    let (required, own_token) = (required_scope(method, path), needs_own_token(method, path));
    if let Err(refused) = check_caller(&caller, required, own_token, format!("{method} {path}")) {
        return refused.into_response();
    }
    request.extensions_mut().insert(caller);
    next.run(request).await
}
