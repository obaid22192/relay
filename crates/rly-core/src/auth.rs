//! The daemon's two credentials and which routes each may call (Wave 6, `KNOWN-LIMITS.md` 6.11).
//!
//! `rlyd` issues two bearer tokens at start:
//!
//! - The **agent token** is written to `.relay/daemon.json` inside the repository, where the
//!   agent-side tools (`rly mcp`, the edit hooks) find it. It opens only [`AGENT_ROUTES`] and
//!   [`AGENT_RPC_METHODS`].
//! - The **operator token** is written to a file in [`operator_dir`], outside the repository.
//!   It opens every route. `.relay/daemon.json` names that file in
//!   [`DaemonLockInfo::operator_lock`](crate::DaemonLockInfo); the file holds a full
//!   `DaemonLockInfo` whose `token` is the operator token.
//!
//! Everything not listed here needs the operator token: an unknown route or RPC method is
//! refused for an agent, never allowed.
//!
//! What this does **not** give: agents run as the operator's OS user, so an agent with an
//! unconfined shell can still read the operator file, or run `rly` itself. The sandbox of a
//! confined agent (`agy`) denies [`operator_dir`] to the agent's own tools, but not to code the
//! agent writes and Relay runs outside the sandbox (the verification command), and not to an
//! unconfined agent it is allowed to start in autonomous mode. All agents share one agent
//! token, so the `agent_id` an agent sends is still its own claim. `KNOWN-LIMITS.md` 6.11 has
//! the full list.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::api::{
    ROUTE_AGENTS, ROUTE_ALERTS, ROUTE_BUS_MESSAGES, ROUTE_BUS_SEND, ROUTE_CHECKPOINTS, ROUTE_FORK,
    ROUTE_GATE_HEAL, ROUTE_GATE_STATUS, ROUTE_HOOK_PRE_EDIT, ROUTE_LEASES, ROUTE_LEASES_RELEASE,
    ROUTE_LEASES_TOUCH, ROUTE_REWIND, ROUTE_RPC, ROUTE_STATUS, ROUTE_TEAM_CONTROL, RPC_ALERTS_LIST,
    RPC_GATE_HEAL, RPC_LEASES_LIST, RPC_LEASES_RELEASE, RPC_LEASES_TOUCH,
};
use crate::error::{Result, RlyError};

/// What a bearer token may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenScope {
    /// The token in `.relay/daemon.json`: bus, checkpoints, leases, hooks, supervised team control.
    Agent,
    /// The token in [`operator_dir`]: everything.
    Operator,
}

impl TokenScope {
    /// Whether a caller holding `self` may use something that needs `required`.
    pub fn allows(self, required: TokenScope) -> bool {
        self == TokenScope::Operator || required == TokenScope::Agent
    }
}

/// `GET /api/v1/agents/:id`.
pub const ROUTE_AGENT_BY_ID: &str = "/api/v1/agents/:id";
/// `POST /api/v1/agents/:id/handoff`. With `force: true` it needs the operator token
/// ([`handoff_required_scope`]); the handler checks that, not the router.
pub const ROUTE_AGENT_HANDOFF: &str = "/api/v1/agents/:id/handoff";

pub const RPC_BUS_SEND: &str = "bus.send";
pub const RPC_BUS_MESSAGES: &str = "bus.messages";
pub const RPC_GATE_STATUS: &str = "gate.status";
pub const RPC_AGENTS_LIST: &str = "agents.list";
/// Same `force` rule as [`ROUTE_AGENT_HANDOFF`].
pub const RPC_AGENTS_HANDOFF: &str = "agents.handoff";
pub const RPC_HOOK_PRE_EDIT: &str = "hook.pre_edit";

/// `(method, route)` pairs the agent token opens. Routes use the router's `:name` form for a
/// path segment. `POST /rpc` is listed because the dispatcher checks each method against
/// [`AGENT_RPC_METHODS`].
pub const AGENT_ROUTES: &[(&str, &str)] = &[
    ("GET", ROUTE_STATUS),
    ("GET", ROUTE_AGENTS),
    ("GET", ROUTE_AGENT_BY_ID),
    ("POST", ROUTE_AGENT_HANDOFF),
    ("POST", ROUTE_BUS_SEND),
    ("GET", ROUTE_BUS_MESSAGES),
    ("POST", ROUTE_CHECKPOINTS),
    ("POST", ROUTE_REWIND),
    ("POST", ROUTE_FORK),
    ("GET", ROUTE_GATE_STATUS),
    ("GET", ROUTE_GATE_HEAL),
    ("GET", ROUTE_LEASES),
    ("POST", ROUTE_LEASES_TOUCH),
    ("POST", ROUTE_LEASES_RELEASE),
    ("GET", ROUTE_ALERTS),
    ("POST", ROUTE_HOOK_PRE_EDIT),
    ("POST", ROUTE_TEAM_CONTROL),
    ("POST", ROUTE_RPC),
];

/// JSON-RPC methods the agent token may call on `POST /rpc`.
pub const AGENT_RPC_METHODS: &[&str] = &[
    RPC_BUS_SEND,
    RPC_BUS_MESSAGES,
    RPC_GATE_STATUS,
    RPC_AGENTS_LIST,
    RPC_AGENTS_HANDOFF,
    RPC_HOOK_PRE_EDIT,
    RPC_LEASES_LIST,
    RPC_LEASES_TOUCH,
    RPC_LEASES_RELEASE,
    RPC_ALERTS_LIST,
    RPC_GATE_HEAL,
];

/// The scope `method path` needs. `path` may be a router template (`/api/v1/agents/:id`) or a
/// real request path (`/api/v1/agents/worker-1`), without the query. Anything that is not in
/// [`AGENT_ROUTES`] needs the operator token, which includes `/ws`.
///
/// Two things to know. The open routes (`/health`, `/ui`) take no token at all, so do not ask
/// about them. And a `:name` segment matches any word: `GET /api/v1/agents/spawn` reads as
/// `GET /api/v1/agents/:id`, so a new literal route beside a template must be given its scope
/// on purpose (the daemon's route table test lists every route for that reason).
pub fn required_scope(method: &str, path: &str) -> TokenScope {
    let listed = AGENT_ROUTES.iter().any(|(agent_method, template)| {
        agent_method.eq_ignore_ascii_case(method) && route_matches(template, path)
    });
    if listed {
        TokenScope::Agent
    } else {
        TokenScope::Operator
    }
}

/// The scope a JSON-RPC method needs. Unknown methods need the operator token.
pub fn rpc_required_scope(method: &str) -> TokenScope {
    if AGENT_RPC_METHODS.contains(&method) {
        TokenScope::Agent
    } else {
        TokenScope::Operator
    }
}

/// A handoff with `force` skips the approval, so only the operator may ask for it.
pub fn handoff_required_scope(force: bool) -> TokenScope {
    if force {
        TokenScope::Operator
    } else {
        TokenScope::Agent
    }
}

fn route_matches(template: &str, path: &str) -> bool {
    let mut wanted = template.split('/');
    let mut given = path.split('/');
    loop {
        match (wanted.next(), given.next()) {
            (None, None) => return true,
            (Some(want), Some(got)) => {
                let any_segment = want.starts_with(':') && !got.is_empty();
                if !any_segment && want != got {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// `code` of the `401` body: no token, or one the daemon does not know.
pub const API_CODE_UNAUTHORIZED: &str = "unauthorized";
/// `code` of the `403` body (and the `data.code` of the JSON-RPC error): the agent token was
/// used for something that needs the operator token.
pub const API_CODE_OPERATOR_REQUIRED: &str = "operator_token_required";
/// JSON-RPC error number that goes with [`API_CODE_OPERATOR_REQUIRED`].
pub const RPC_ERROR_OPERATOR_REQUIRED: i32 = -32003;

/// WebSocket subprotocol the daemon selects in its answer.
pub const WS_PROTOCOL: &str = "rly.v1";
/// A browser cannot set `Authorization` on a WebSocket, and a token in the address ends up in
/// the developer console (9.1). The page offers two subprotocols instead: [`WS_PROTOCOL`] and
/// this prefix followed by the token. Other clients keep using the `Authorization` header.
pub const WS_BEARER_PROTOCOL_PREFIX: &str = "rly.bearer.";

/// The token carried in a `Sec-WebSocket-Protocol` request header, if there is one.
pub fn ws_bearer_from_protocols(header_value: &str) -> Option<&str> {
    header_value
        .split(',')
        .map(str::trim)
        .find_map(|protocol| protocol.strip_prefix(WS_BEARER_PROTOCOL_PREFIX))
        .filter(|token| !token.is_empty())
}

/// The value a client sends in `Sec-WebSocket-Protocol` to authenticate with `token`.
pub fn ws_protocols_for(token: &str) -> String {
    format!("{WS_PROTOCOL}, {WS_BEARER_PROTOCOL_PREFIX}{token}")
}

/// Overrides [`operator_dir`]. Tests set it to a temporary folder.
pub const ENV_OPERATOR_DIR: &str = "RLY_OPERATOR_DIR";

/// The folder for operator lock files, outside every repository:
/// `$RLY_OPERATOR_DIR`, else `%LOCALAPPDATA%\relay\operator` on Windows, else
/// `$XDG_STATE_HOME/relay/operator`, else `$HOME/.local/state/relay/operator`.
pub fn operator_dir() -> Result<PathBuf> {
    let env_dir = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(dir) = env_dir(ENV_OPERATOR_DIR) {
        return Ok(dir);
    }
    let base = if cfg!(windows) {
        env_dir("LOCALAPPDATA")
            .or_else(|| env_dir("USERPROFILE").map(|home| home.join("AppData").join("Local")))
    } else {
        env_dir("XDG_STATE_HOME")
            .or_else(|| env_dir("HOME").map(|home| home.join(".local").join("state")))
    };
    base.map(|base| base.join("relay").join("operator"))
        .ok_or_else(|| {
            RlyError::Auth(format!(
                "no folder for the operator token: set {ENV_OPERATOR_DIR}"
            ))
        })
}

/// File name of one daemon's operator lock inside [`operator_dir`].
pub fn operator_lock_file_name(pid: u32, started_at_ms: u64) -> String {
    format!("rlyd-{pid}-{started_at_ms}.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{
        ROUTE_AGENTS_SPAWN, ROUTE_APPROVALS, ROUTE_DASHBOARD, ROUTE_GATE_RUN, ROUTE_PROMOTE,
        ROUTE_SHUTDOWN, ROUTE_STATES, ROUTE_TEAMS_UP, ROUTE_WORKSPACES, ROUTE_WS, RPC_DASHBOARD,
        RPC_PROMOTE, RPC_STATES_LIST,
    };

    #[test]
    fn operator_allows_everything_and_agent_only_agent() {
        assert!(TokenScope::Operator.allows(TokenScope::Operator));
        assert!(TokenScope::Operator.allows(TokenScope::Agent));
        assert!(TokenScope::Agent.allows(TokenScope::Agent));
        assert!(!TokenScope::Agent.allows(TokenScope::Operator));
    }

    #[test]
    fn every_listed_route_needs_only_the_agent_token() {
        for (method, route) in AGENT_ROUTES {
            assert_eq!(
                required_scope(method, route),
                TokenScope::Agent,
                "{method} {route}"
            );
        }
        assert_eq!(
            required_scope("get", "/api/v1/agents/worker-1"),
            TokenScope::Agent
        );
        assert_eq!(
            required_scope("POST", "/api/v1/agents/worker-1/handoff"),
            TokenScope::Agent
        );
    }

    #[test]
    fn operator_routes_and_unknown_routes_need_the_operator_token() {
        let operator_only = [
            ("POST", ROUTE_SHUTDOWN),
            ("POST", ROUTE_TEAMS_UP),
            ("POST", ROUTE_AGENTS_SPAWN),
            ("POST", "/api/v1/agents/worker-1/stop"),
            ("POST", "/api/v1/agents/worker-1/prompt"),
            ("POST", "/api/v1/agents/worker-1/compute"),
            ("POST", "/api/v1/agents/worker-1/telemetry"),
            ("GET", ROUTE_APPROVALS),
            ("POST", "/api/v1/approvals/01J/resolve"),
            ("POST", ROUTE_GATE_RUN),
            ("POST", ROUTE_PROMOTE),
            ("GET", ROUTE_DASHBOARD),
            ("GET", ROUTE_STATES),
            ("GET", "/api/v1/states/01J"),
            ("GET", ROUTE_WORKSPACES),
            ("GET", ROUTE_WS),
            ("GET", "/api/v1/not-a-route"),
            // The method is part of the rule.
            ("POST", ROUTE_STATUS),
            ("DELETE", ROUTE_AGENTS),
            // A template segment matches exactly one segment, and not an empty one.
            ("GET", "/api/v1/agents/worker-1/extra"),
            ("GET", "/api/v1/agents/"),
            ("POST", "/api/v1/agents//handoff"),
        ];
        for (method, path) in operator_only {
            assert_eq!(
                required_scope(method, path),
                TokenScope::Operator,
                "{method} {path}"
            );
        }
    }

    #[test]
    fn rpc_methods_follow_the_same_split() {
        for method in AGENT_RPC_METHODS {
            assert_eq!(rpc_required_scope(method), TokenScope::Agent, "{method}");
        }
        for method in [
            RPC_PROMOTE,
            RPC_DASHBOARD,
            RPC_STATES_LIST,
            "gate.run",
            "agents.compute",
            "team.up",
            "no.such.method",
            "",
        ] {
            assert_eq!(rpc_required_scope(method), TokenScope::Operator, "{method}");
        }
    }

    #[test]
    fn only_a_forced_handoff_needs_the_operator() {
        assert_eq!(handoff_required_scope(false), TokenScope::Agent);
        assert_eq!(handoff_required_scope(true), TokenScope::Operator);
    }

    #[test]
    fn websocket_token_travels_in_the_subprotocol_list() {
        let offered = ws_protocols_for("abc123");
        assert_eq!(offered, "rly.v1, rly.bearer.abc123");
        assert_eq!(ws_bearer_from_protocols(&offered), Some("abc123"));
        assert_eq!(ws_bearer_from_protocols("rly.bearer.x,rly.v1"), Some("x"));
        assert_eq!(ws_bearer_from_protocols("rly.v1"), None);
        assert_eq!(ws_bearer_from_protocols("rly.v1, rly.bearer."), None);
        assert_eq!(ws_bearer_from_protocols(""), None);
    }

    #[test]
    fn operator_lock_name_is_per_daemon() {
        assert_eq!(operator_lock_file_name(42, 1700), "rlyd-42-1700.json");
    }
}
