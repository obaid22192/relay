use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::middleware;
use axum::routing::{get, post};
use axum::Router;
use rly_core::{
    Result, RlyError, ROUTE_AGENTS, ROUTE_AGENTS_SPAWN, ROUTE_ALERTS, ROUTE_APPROVALS,
    ROUTE_BUS_MESSAGES, ROUTE_BUS_SEND, ROUTE_CHECKPOINTS, ROUTE_FORK, ROUTE_GATE_HEAL,
    ROUTE_GATE_RUN, ROUTE_GATE_STATUS, ROUTE_HEALTH, ROUTE_HOOK_PRE_EDIT, ROUTE_LEASES,
    ROUTE_LEASES_RELEASE, ROUTE_LEASES_TOUCH, ROUTE_PROMOTE, ROUTE_REWIND, ROUTE_RPC,
    ROUTE_SHUTDOWN, ROUTE_STATUS, ROUTE_TEAMS, ROUTE_TEAMS_UP, ROUTE_TEAM_CONTROL, ROUTE_WS,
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

/// Build the complete Axum router with:
/// - Unauthenticated `GET /health`
/// - Bearer-authenticated `/api/v1/*` and `POST /rpc`
/// - Header-or-query-token-authenticated `GET /ws`
pub fn build_router(state: Arc<DaemonState>) -> Router {
    let protected_api = Router::new()
        .route(ROUTE_STATUS, get(routes::status))
        .route(ROUTE_SHUTDOWN, post(routes::shutdown))
        .route(ROUTE_TEAMS, get(routes::list_teams))
        .route(ROUTE_TEAMS_UP, post(routes::team_up))
        .route(ROUTE_AGENTS, get(routes::list_agents))
        .route(ROUTE_AGENTS_SPAWN, post(routes::spawn_agent))
        .route("/api/v1/agents/:id", get(routes::get_agent))
        .route("/api/v1/agents/:id/stop", post(routes::stop_agent))
        .route("/api/v1/agents/:id/prompt", post(routes::prompt_agent))
        .route("/api/v1/agents/:id/handoff", post(routes::handoff_agent))
        .route("/api/v1/agents/:id/compute", post(routes::compute_agent))
        .route(
            "/api/v1/agents/:id/telemetry",
            post(routes::ingest_telemetry),
        )
        .route(ROUTE_APPROVALS, get(routes::list_approvals))
        .route(
            "/api/v1/approvals/:id/resolve",
            post(routes::resolve_approval),
        )
        .route(ROUTE_BUS_SEND, post(routes::bus_send))
        .route(ROUTE_BUS_MESSAGES, get(routes::bus_messages))
        .route(ROUTE_CHECKPOINTS, post(routes::checkpoint))
        .route(ROUTE_REWIND, post(routes::rewind))
        .route(ROUTE_FORK, post(routes::fork))
        .route(ROUTE_GATE_RUN, post(routes::gate_run))
        .route(ROUTE_GATE_STATUS, get(routes::gate_status))
        .route(ROUTE_GATE_HEAL, get(routes::gate_heal))
        .route(ROUTE_PROMOTE, post(routes::promote))
        .route(ROUTE_LEASES, get(routes::list_leases))
        .route(ROUTE_LEASES_TOUCH, post(routes::touch_lease))
        .route(ROUTE_LEASES_RELEASE, post(routes::release_leases))
        .route(ROUTE_ALERTS, get(routes::list_alerts))
        .route(ROUTE_HOOK_PRE_EDIT, post(routes::hook_pre_edit))
        .route(ROUTE_TEAM_CONTROL, post(routes::team_control))
        .route(ROUTE_RPC, post(routes::rpc_dispatch))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            require_bearer_auth,
        ));

    Router::new()
        .route(ROUTE_HEALTH, get(routes::health))
        .route(ROUTE_WS, get(routes::ws_handler))
        .merge(protected_api)
        .with_state(state)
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
