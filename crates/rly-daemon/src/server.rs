use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::middleware;
use axum::routing::{get, post, MethodRouter};
use axum::Router;
use rly_core::{
    Result, RlyError, ROUTE_AGENTS, ROUTE_AGENTS_SPAWN, ROUTE_AGENT_BY_ID, ROUTE_AGENT_HANDOFF,
    ROUTE_ALERTS, ROUTE_APPROVALS, ROUTE_BUS_MESSAGES, ROUTE_BUS_SEND, ROUTE_CHECKPOINTS,
    ROUTE_DASHBOARD, ROUTE_FORK, ROUTE_GATE_HEAL, ROUTE_GATE_RUN, ROUTE_GATE_STATUS, ROUTE_HEALTH,
    ROUTE_HOOK_PRE_EDIT, ROUTE_LEASES, ROUTE_LEASES_RELEASE, ROUTE_LEASES_TOUCH, ROUTE_PROMOTE,
    ROUTE_REWIND, ROUTE_RPC, ROUTE_SHUTDOWN, ROUTE_STATES, ROUTE_STATUS, ROUTE_TEAMS,
    ROUTE_TEAMS_UP, ROUTE_TEAM_CONTROL, ROUTE_UI, ROUTE_WORKSPACES, ROUTE_WORKSPACES_SYNC,
    ROUTE_WS,
};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::auth::require_bearer_auth;
use crate::routes;
use crate::state::DaemonState;

/// Bind a TCP listener strictly on loopback `127.0.0.1:<port>` (supporting `port == 0` for
/// ephemeral OS-assigned ports).
pub async fn bind_loopback_listener(host: &str, port: u16) -> Result<(TcpListener, SocketAddr)> {
    let trimmed = host.trim();
    if !trimmed.is_empty() && trimmed != "127.0.0.1" && !trimmed.eq_ignore_ascii_case("localhost") {
        return Err(RlyError::Daemon(format!(
            "rlyd must bind strictly to 127.0.0.1 (refused non-loopback host `{host}`)"
        )));
    }

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|err| RlyError::Daemon(format!("failed to bind {addr}: {err}")))?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| RlyError::Daemon(format!("failed to read bound address: {err}")))?;
    Ok((listener, local_addr))
}

type Route = (&'static str, MethodRouter<Arc<DaemonState>>);

/// Routes that answer without the `Authorization` header. `/ws` checks its token itself, because
/// browsers can only send it as a subprotocol.
pub(crate) fn open_routes() -> Vec<Route> {
    vec![
        (ROUTE_HEALTH, get(routes::health)),
        (ROUTE_WS, get(routes::ws_handler)),
        (ROUTE_UI, get(routes::ui)),
        ("/ui/", get(routes::ui)),
    ]
}

/// Routes behind the bearer token: `/api/v1/*` and `POST /rpc`. Which of the two tokens opens a
/// route is decided by `rly_core::required_scope`.
pub(crate) fn protected_routes() -> Vec<Route> {
    vec![
        (ROUTE_STATUS, get(routes::status)),
        (ROUTE_DASHBOARD, get(routes::dashboard)),
        (ROUTE_STATES, get(routes::list_states)),
        ("/api/v1/states/:id", get(routes::get_state)),
        (ROUTE_WORKSPACES, get(routes::list_workspaces)),
        (ROUTE_SHUTDOWN, post(routes::shutdown)),
        (ROUTE_TEAMS, get(routes::list_teams)),
        (ROUTE_TEAMS_UP, post(routes::team_up)),
        (ROUTE_AGENTS, get(routes::list_agents)),
        (ROUTE_AGENTS_SPAWN, post(routes::spawn_agent)),
        (ROUTE_AGENT_BY_ID, get(routes::get_agent)),
        ("/api/v1/agents/:id/stop", post(routes::stop_agent)),
        ("/api/v1/agents/:id/prompt", post(routes::prompt_agent)),
        (ROUTE_AGENT_HANDOFF, post(routes::handoff_agent)),
        ("/api/v1/agents/:id/compute", post(routes::compute_agent)),
        (
            "/api/v1/agents/:id/telemetry",
            post(routes::ingest_telemetry),
        ),
        (ROUTE_APPROVALS, get(routes::list_approvals)),
        (
            "/api/v1/approvals/:id/resolve",
            post(routes::resolve_approval),
        ),
        (ROUTE_BUS_SEND, post(routes::bus_send)),
        (ROUTE_BUS_MESSAGES, get(routes::bus_messages)),
        (ROUTE_CHECKPOINTS, post(routes::checkpoint)),
        (ROUTE_REWIND, post(routes::rewind)),
        (ROUTE_WORKSPACES_SYNC, post(routes::sync_workspace)),
        (routes::ROUTE_CHECKOUT_SYNC, post(routes::sync_checkout)),
        (ROUTE_FORK, post(routes::fork)),
        (ROUTE_GATE_RUN, post(routes::gate_run)),
        (ROUTE_GATE_STATUS, get(routes::gate_status)),
        (ROUTE_GATE_HEAL, get(routes::gate_heal)),
        (ROUTE_PROMOTE, post(routes::promote)),
        (ROUTE_LEASES, get(routes::list_leases)),
        (ROUTE_LEASES_TOUCH, post(routes::touch_lease)),
        (ROUTE_LEASES_RELEASE, post(routes::release_leases)),
        (ROUTE_ALERTS, get(routes::list_alerts)),
        (ROUTE_HOOK_PRE_EDIT, post(routes::hook_pre_edit)),
        (ROUTE_TEAM_CONTROL, post(routes::team_control)),
        (ROUTE_RPC, post(routes::rpc_dispatch)),
    ]
}

/// Build the complete Axum router: [`open_routes`], and [`protected_routes`] behind the
/// bearer-token check.
pub fn build_router(state: Arc<DaemonState>) -> Router {
    let collect = |routes: Vec<Route>| {
        routes
            .into_iter()
            .fold(Router::new(), |router, (path, methods)| {
                router.route(path, methods)
            })
    };
    let protected = collect(protected_routes()).route_layer(middleware::from_fn_with_state(
        Arc::clone(&state),
        require_bearer_auth,
    ));
    collect(open_routes()).merge(protected).with_state(state)
}

/// Serve the daemon router until the shutdown watch channel transitions to `true`.
pub async fn serve_until_shutdown(
    listener: TcpListener,
    router: Router,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
}
