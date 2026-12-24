//! Who may call what: the two tokens of `rly_core::auth`, checked per route, and the parts of a
//! request that only the operator may set although the route is open to agents.

use std::sync::Arc;

use axum::extract::{MatchedPath, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rly_core::{
    handoff_required_scope, required_scope, ws_bearer_from_protocols, AdapterMode, AgentRole,
    ApiErrorBody, BusSendRequest, CheckpointApiRequest, ForkApiRequest, TeamControlRequest,
    TokenScope, API_CODE_UNAUTHORIZED,
};
use rly_runtime::permission_mode_args;

use crate::approvals::check_agent_cli;
use crate::bus;
use crate::routes::ApiError;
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

/// What `candidate` opens, or `None` for a token this daemon did not issue.
pub fn token_scope(state: &DaemonState, candidate: Option<&str>) -> Option<TokenScope> {
    let candidate = candidate.filter(|token| !token.is_empty())?.as_bytes();
    // Always both, so that the time taken does not tell which one was closer.
    let operator = constant_time_eq(state.operator_lock.token.as_bytes(), candidate);
    let agent = constant_time_eq(state.lock_info.token.as_bytes(), candidate);
    if operator {
        Some(TokenScope::Operator)
    } else if agent {
        Some(TokenScope::Agent)
    } else {
        None
    }
}

/// `what` names the thing that was refused.
pub fn check_scope(
    scope: TokenScope,
    required: TokenScope,
    what: impl Into<String>,
) -> Result<(), ApiError> {
    if scope.allows(required) {
        Ok(())
    } else {
        Err(ApiError::OperatorRequired(what.into()))
    }
}

/// An agent may ask for the handoff of an agent that is running. Of any other, the handoff would
/// start a process in a workspace that has none, which is a spawn, on whatever CLI the workspace
/// record names.
pub async fn check_handoff(
    state: &DaemonState,
    scope: TokenScope,
    agent_id: &str,
    force: bool,
) -> Result<(), ApiError> {
    check_scope(scope, handoff_required_scope(force), "a forced handoff")?;
    let running = state.is_agent_running(agent_id).await;
    only_operator_if(scope, !running, || {
        format!("a handoff of `{agent_id}`, which is not running,")
    })
}

/// Permission modes an agent may start another one in. `auto` is left to people.
const AGENT_PERMISSION_MODES: [&str; 2] = ["accept-edits", "plan"];

/// The CLI allowlist of team control looks at a name. Everything else that decides what runs under
/// it, and how confined, is the operator's: an agent may ask for what `rly_team_control` offers.
pub async fn check_team_control(
    state: &DaemonState,
    scope: TokenScope,
    req: &TeamControlRequest,
) -> Result<(), ApiError> {
    let (spawn, compute) = (req.spawn.as_ref(), req.compute.as_ref());
    let own_program = spawn.is_some_and(|s| s.cli_binary_override.is_some())
        || compute.is_some_and(|c| c.cli_binary_override.is_some());
    only_operator_if(scope, own_program, || "`cli_binary_override`".to_string())?;
    // An escalation is a handoff to another compute.
    let escalate = req.action.trim().eq_ignore_ascii_case("escalate");
    if let Some(target) = req.target_agent_id.as_deref().filter(|_| escalate) {
        let running = state.is_agent_running(target).await;
        only_operator_if(scope, !running, || {
            format!("an escalation of `{target}`, which is not running,")
        })?;
    }
    let Some(spawn) = spawn else {
        return Ok(());
    };
    only_operator_if(scope, !spawn.env.is_empty(), || {
        "`env` of a new agent".to_string()
    })?;
    // Arguments can name programs too, such as those of an MCP server.
    let known_args = spawn.extra_args.is_empty()
        || AGENT_PERMISSION_MODES.iter().any(|mode| {
            permission_mode_args(&spawn.cli, mode).is_ok_and(|args| args == spawn.extra_args)
        });
    only_operator_if(scope, !known_args, || {
        format!(
            "`extra_args` of a new agent, other than for the permission modes {},",
            AGENT_PERMISSION_MODES.join(" and ")
        )
    })?;
    let terminal = spawn.mode == AdapterMode::InteractivePty;
    only_operator_if(scope, terminal, || {
        "a new agent in an interactive terminal".to_string()
    })?;
    let role = spawn.role.unwrap_or(AgentRole::Worker);
    only_operator_if(scope, role != AgentRole::Worker, || {
        format!("a new agent with the role `{role}`")
    })?;
    only_operator_if(scope, spawn.dry_run, || {
        "`dry_run` of a new agent".to_string()
    })?;
    let taken = state.is_name_running(&spawn.name).await;
    only_operator_if(scope, taken, || {
        format!(
            "a new agent in the place of `{}`, which is running,",
            spawn.name.trim()
        )
    })
}

/// The gate prompts the agent of a checkpoint about it, and the commit of a promote names it. So an
/// agent can only name one that works in that workspace; else it is the workspace's own. What it
/// says about the compute is not taken either.
pub async fn own_checkpoint(
    state: &DaemonState,
    scope: TokenScope,
    mut req: CheckpointApiRequest,
) -> CheckpointApiRequest {
    if scope != TokenScope::Operator {
        req.compute = None;
        if let Some(agent_id) = req.agent_id.take() {
            let agent = state.runtime.get_agent(&agent_id).await;
            let in_workspace = agent.is_some_and(|agent| agent.workspace_id == req.workspace);
            req.agent_id = in_workspace.then_some(agent_id);
        }
    }
    req
}

/// The CLI of a workspace is what a later handoff in it starts, and its agent is the one that the
/// gate prompts with what the check of its checkpoints prints.
pub async fn check_fork(
    state: &DaemonState,
    scope: TokenScope,
    req: &ForkApiRequest,
) -> Result<(), ApiError> {
    let cli = req.compute.as_ref().map(|compute| compute.cli.as_str());
    let own_program = cli.is_some_and(|cli| check_agent_cli(cli).is_err());
    only_operator_if(scope, own_program, || {
        format!("a fork that runs `{}`", cli.unwrap_or_default())
    })?;
    let agent_id = req.agent_id.as_deref().unwrap_or(&req.new_name);
    let of_another = agent_id != req.new_name || state.runtime.get_agent(agent_id).await.is_some();
    only_operator_if(scope, of_another, || {
        format!("a fork for `{agent_id}`, which is not a new agent named like the fork,")
    })
}

/// On the bus, a message without a sender is the operator's. What an agent says there must not pass
/// for the word of the operator or of Relay.
pub fn check_bus_sender(scope: TokenScope, req: &BusSendRequest) -> Result<(), ApiError> {
    let sender = req.from_agent.as_deref().unwrap_or_default();
    only_operator_if(scope, !bus::is_agent_sender(sender), || {
        "a message whose `from_agent` is missing, a name that Relay or the operator uses, or not \
         plain text,"
            .to_string()
    })
}

fn only_operator_if(
    scope: TokenScope,
    condition: bool,
    what: impl FnOnce() -> String,
) -> Result<(), ApiError> {
    if condition && scope != TokenScope::Operator {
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
/// an unknown token, `403` for one that does not open the route. Handlers find the caller's
/// [`TokenScope`] in the request extensions.
pub async fn require_bearer_auth(
    State(state): State<Arc<DaemonState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(scope) = token_scope(&state, extract_bearer_header(request.headers())) else {
        return unauthorized_response();
    };
    let method = request.method().as_str();
    // The route that was matched, so that the check and the router cannot read a path differently.
    let path = match request.extensions().get::<MatchedPath>() {
        Some(route) => route.as_str(),
        None => request.uri().path(),
    };
    let required = required_scope(method, path);
    if let Err(refused) = check_scope(scope, required, format!("{method} {path}")) {
        return refused.into_response();
    }
    request.extensions_mut().insert(scope);
    next.run(request).await
}
