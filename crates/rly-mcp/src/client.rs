use std::fs;
use std::path::Path;
use std::time::Duration;

use reqwest::{header, Client, Response, StatusCode};
use rly_core::{
    daemon_lock_path, AgentMessage, AlertsQuery, ApiComputeRequest, ApiErrorBody,
    ApiHandoffRequest, BusMessagesQuery, BusSendRequest, CheckpointApiRequest,
    CheckpointApiResponse, DaemonLockInfo, DaemonStatusResponse, DashboardSnapshot, ForkApiRequest,
    GateRunOutcome, GateStatus, HandoffOutcome, HealthResponse, HookPreEditRequest,
    HookPreEditResponse, JsonRpcRequest, JsonRpcResponse, LeaseReleaseRequest,
    LeaseReleaseResponse, LeaseTouchRequest, LeaseTouchResponse, LeasesQuery, LeasesResponse,
    PendingApproval, PromoteApiRequest, PromoteResult, PromptAgentRequest, ResolveApprovalRequest,
    ResolveApprovalResponse, Result, RewindApiRequest, RewindApiResponse, RlyError,
    RuntimeAgentInfo, SelfHealResponse, SemanticAlert, SpawnAgentRequest, StateNode, StatesQuery,
    StatesResponse, TeamBlueprint, TeamControlRequest, TeamControlResponse, TeamUpRequest,
    TeamUpResponse, TelemetryIngestRequest, TelemetryIngestResponse, WorkspaceRecord, ROUTE_AGENTS,
    ROUTE_AGENTS_SPAWN, ROUTE_ALERTS, ROUTE_APPROVALS, ROUTE_BUS_MESSAGES, ROUTE_BUS_SEND,
    ROUTE_CHECKPOINTS, ROUTE_DASHBOARD, ROUTE_FORK, ROUTE_GATE_HEAL, ROUTE_GATE_RUN,
    ROUTE_GATE_STATUS, ROUTE_HEALTH, ROUTE_HOOK_PRE_EDIT, ROUTE_LEASES, ROUTE_LEASES_RELEASE,
    ROUTE_LEASES_TOUCH, ROUTE_PROMOTE, ROUTE_REWIND, ROUTE_RPC, ROUTE_SHUTDOWN, ROUTE_STATES,
    ROUTE_STATUS, ROUTE_TEAMS, ROUTE_TEAMS_UP, ROUTE_TEAM_CONTROL, ROUTE_WORKSPACES,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

const DEFAULT_TIMEOUT_SECS: u64 = 30;
const LIVE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Snapshotting a large workspace can outlast the default; giving up early invites a duplicate.
const CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// A gate run lasts as long as the verification command, which has no time limit by default.
/// A promote waits for a run in progress.
const GATE_RUN_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Thin authenticated HTTP client communicating with `rlyd` over `127.0.0.1:<port>`.
#[derive(Debug, Clone)]
pub struct DaemonHttpClient {
    lock: DaemonLockInfo,
    http: Client,
}

impl DaemonHttpClient {
    pub fn from_lock(lock: DaemonLockInfo) -> Self {
        Self::from_lock_with_timeout(lock, Duration::from_secs(DEFAULT_TIMEOUT_SECS))
    }

    /// Like [`Self::from_lock`] with a custom total per-request timeout (CLI hooks use a short
    /// one so a hung daemon never stalls an agent's edit).
    pub fn from_lock_with_timeout(lock: DaemonLockInfo, timeout: Duration) -> Self {
        let http = Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self { lock, http }
    }

    pub fn from_repo_root(repo_root: &Path) -> Result<Self> {
        let lock = read_daemon_lock(repo_root)?;
        Ok(Self::from_lock(lock))
    }

    /// Client for the live daemon, or `None` when it is safe to use the store directly because no
    /// daemon is running. A daemon that holds the lock but does not answer in time is an error:
    /// it may still be using `.relay/shadow`.
    pub async fn connect_if_live(repo_root: &Path) -> Result<Option<Self>> {
        match read_daemon_lock(repo_root) {
            Ok(lock) => Self::probe(lock, LIVE_PROBE_TIMEOUT).await,
            Err(_) => Ok(None),
        }
    }

    async fn probe(lock: DaemonLockInfo, timeout: Duration) -> Result<Option<Self>> {
        let client = Self::from_lock(lock);
        let health = client
            .http
            .get(client.url(ROUTE_HEALTH))
            .header(header::AUTHORIZATION, client.auth_header_value())
            .timeout(timeout)
            .send()
            .await;
        match health {
            Ok(resp) if resp.status().is_success() => Ok(Some(client)),
            Err(err) if err.is_timeout() => Err(RlyError::Daemon(format!(
                "rlyd (pid {}) at {} is not answering, so nothing was changed. If this shell is \
                 sandboxed without network access, run the command outside the sandbox; if rlyd \
                 is hung, stop it first",
                client.lock.pid,
                client.base_url()
            ))),
            // Refused, or answered by something that is not this repository's daemon: stale lock.
            _ => Ok(None),
        }
    }

    pub fn lock_info(&self) -> &DaemonLockInfo {
        &self.lock
    }

    pub fn base_url(&self) -> String {
        self.lock.base_url()
    }

    fn url(&self, route: &str) -> String {
        format!("{}{}", self.lock.base_url(), route)
    }

    fn auth_header_value(&self) -> String {
        format!("Bearer {}", self.lock.token)
    }

    async fn get_json<T: DeserializeOwned>(&self, route: &str) -> Result<T> {
        let resp = self
            .http
            .get(self.url(route))
            .header(header::AUTHORIZATION, self.auth_header_value())
            .send()
            .await
            .map_err(|e| RlyError::Daemon(format!("GET {route} failed: {e}")))?;
        parse_json_response(resp, route).await
    }

    async fn get_json_with_query<Q: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        route: &str,
        query: &Q,
    ) -> Result<T> {
        let resp = self
            .http
            .get(self.url(route))
            .header(header::AUTHORIZATION, self.auth_header_value())
            .query(query)
            .send()
            .await
            .map_err(|e| RlyError::Daemon(format!("GET {route} failed: {e}")))?;
        parse_json_response(resp, route).await
    }

    async fn post_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        route: &str,
        body: &B,
    ) -> Result<T> {
        let resp = self
            .http
            .post(self.url(route))
            .header(header::AUTHORIZATION, self.auth_header_value())
            .json(body)
            .send()
            .await
            .map_err(|e| RlyError::Daemon(format!("POST {route} failed: {e}")))?;
        parse_json_response(resp, route).await
    }

    async fn post_json_or_empty<B: Serialize + ?Sized>(
        &self,
        route: &str,
        body: Option<&B>,
    ) -> Result<Value> {
        let req = self
            .http
            .post(self.url(route))
            .header(header::AUTHORIZATION, self.auth_header_value());
        let req = match body {
            Some(b) => req.json(b),
            None => req,
        };
        let resp = req
            .send()
            .await
            .map_err(|e| RlyError::Daemon(format!("POST {route} failed: {e}")))?;
        parse_value_or_empty_response(resp, route).await
    }

    pub async fn health(&self) -> Result<HealthResponse> {
        self.get_json(ROUTE_HEALTH).await
    }

    pub async fn status(&self) -> Result<DaemonStatusResponse> {
        self.get_json(ROUTE_STATUS).await
    }

    pub async fn shutdown(&self) -> Result<Value> {
        self.post_json_or_empty::<Value>(ROUTE_SHUTDOWN, None).await
    }

    pub async fn teams_list(&self) -> Result<Vec<TeamBlueprint>> {
        self.get_json(ROUTE_TEAMS).await
    }

    pub async fn team_up(&self, req: &TeamUpRequest) -> Result<TeamUpResponse> {
        self.post_json(ROUTE_TEAMS_UP, req).await
    }

    pub async fn agents_list(&self) -> Result<Vec<RuntimeAgentInfo>> {
        self.get_json(ROUTE_AGENTS).await
    }

    pub async fn spawn_agent(&self, req: &SpawnAgentRequest) -> Result<RuntimeAgentInfo> {
        self.post_json(ROUTE_AGENTS_SPAWN, req).await
    }

    pub async fn get_agent(&self, agent_id: &str) -> Result<RuntimeAgentInfo> {
        let route = format!("{ROUTE_AGENTS}/{}", encode_path_segment(agent_id));
        self.get_json(&route).await
    }

    pub async fn prompt_agent(&self, agent_id: &str, req: &PromptAgentRequest) -> Result<Value> {
        let route = format!("{ROUTE_AGENTS}/{}/prompt", encode_path_segment(agent_id));
        self.post_json_or_empty(&route, Some(req)).await
    }

    pub async fn stop_agent(&self, agent_id: &str) -> Result<Value> {
        let route = format!("{ROUTE_AGENTS}/{}/stop", encode_path_segment(agent_id));
        self.post_json_or_empty::<Value>(&route, None).await
    }

    pub async fn handoff_agent(
        &self,
        agent_id: &str,
        req: &ApiHandoffRequest,
    ) -> Result<HandoffOutcome> {
        let route = format!("{ROUTE_AGENTS}/{}/handoff", encode_path_segment(agent_id));
        self.post_json(&route, req).await
    }

    pub async fn compute_agent(
        &self,
        agent_id: &str,
        req: &ApiComputeRequest,
    ) -> Result<HandoffOutcome> {
        let route = format!("{ROUTE_AGENTS}/{}/compute", encode_path_segment(agent_id));
        self.post_json(&route, req).await
    }

    pub async fn ingest_telemetry(
        &self,
        agent_id: &str,
        req: &TelemetryIngestRequest,
    ) -> Result<TelemetryIngestResponse> {
        let route = format!("{ROUTE_AGENTS}/{}/telemetry", encode_path_segment(agent_id));
        self.post_json(&route, req).await
    }

    pub async fn list_approvals(&self) -> Result<Vec<PendingApproval>> {
        self.get_json(ROUTE_APPROVALS).await
    }

    pub async fn resolve_approval(
        &self,
        approval_id: &str,
        req: &ResolveApprovalRequest,
    ) -> Result<ResolveApprovalResponse> {
        let route = format!(
            "{ROUTE_APPROVALS}/{}/resolve",
            encode_path_segment(approval_id)
        );
        self.post_json(&route, req).await
    }

    pub async fn bus_send(&self, req: &BusSendRequest) -> Result<AgentMessage> {
        self.post_json(ROUTE_BUS_SEND, req).await
    }

    pub async fn bus_messages(&self, query: &BusMessagesQuery) -> Result<Vec<AgentMessage>> {
        self.get_json_with_query(ROUTE_BUS_MESSAGES, query).await
    }

    pub async fn checkpoint(&self, req: &CheckpointApiRequest) -> Result<CheckpointApiResponse> {
        let resp = self
            .http
            .post(self.url(ROUTE_CHECKPOINTS))
            .header(header::AUTHORIZATION, self.auth_header_value())
            .timeout(CHECKPOINT_TIMEOUT)
            .json(req)
            .send()
            .await
            .map_err(|e| RlyError::Daemon(format!("POST {ROUTE_CHECKPOINTS} failed: {e}")))?;
        parse_json_response(resp, ROUTE_CHECKPOINTS).await
    }

    pub async fn rewind(&self, req: &RewindApiRequest) -> Result<RewindApiResponse> {
        self.post_json(ROUTE_REWIND, req).await
    }

    pub async fn fork(&self, req: &ForkApiRequest) -> Result<WorkspaceRecord> {
        self.post_json(ROUTE_FORK, req).await
    }

    pub async fn gate_run(&self) -> Result<GateRunOutcome> {
        let resp = self
            .http
            .post(self.url(ROUTE_GATE_RUN))
            .header(header::AUTHORIZATION, self.auth_header_value())
            .timeout(GATE_RUN_TIMEOUT)
            .send()
            .await
            .map_err(|e| RlyError::Daemon(format!("POST {ROUTE_GATE_RUN} failed: {e}")))?;
        parse_json_response(resp, ROUTE_GATE_RUN).await
    }

    /// Compile verified states into a canonical Git commit (`POST /api/v1/promote`).
    pub async fn promote(&self, req: &PromoteApiRequest) -> Result<PromoteResult> {
        let resp = self
            .http
            .post(self.url(ROUTE_PROMOTE))
            .header(header::AUTHORIZATION, self.auth_header_value())
            .timeout(GATE_RUN_TIMEOUT)
            .json(req)
            .send()
            .await
            .map_err(|e| RlyError::Daemon(format!("POST {ROUTE_PROMOTE} failed: {e}")))?;
        self.reject_unknown_route(&resp, "cannot promote yet")?;
        parse_json_response(resp, ROUTE_PROMOTE).await
    }

    /// Tell an rlyd without the route from a 404 about its contents: an unknown workspace is a
    /// 404 with a JSON body; an unknown route has none.
    fn reject_unknown_route(&self, resp: &Response, lacks: &str) -> Result<()> {
        if resp.status() == StatusCode::NOT_FOUND && resp.content_length() == Some(0) {
            return Err(RlyError::Daemon(format!(
                "the running rlyd (version {}) {lacks}; restart it (`rly daemon stop`) and try \
                 again",
                self.lock.version
            )));
        }
        Ok(())
    }

    /// Everything an operator surface draws, in one call (`GET /api/v1/dashboard`).
    pub async fn dashboard(&self) -> Result<DashboardSnapshot> {
        let resp = self
            .http
            .get(self.url(ROUTE_DASHBOARD))
            .header(header::AUTHORIZATION, self.auth_header_value())
            .send()
            .await
            .map_err(|e| RlyError::Daemon(format!("GET {ROUTE_DASHBOARD} failed: {e}")))?;
        self.reject_unknown_route(&resp, "has no dashboard yet")?;
        parse_json_response(resp, ROUTE_DASHBOARD).await
    }

    /// The newest state nodes, oldest first, with shortened reports (`GET /api/v1/states`).
    pub async fn states(&self, query: &StatesQuery) -> Result<StatesResponse> {
        self.get_json_with_query(ROUTE_STATES, query).await
    }

    /// One state node with its full verification report (`GET /api/v1/states/:id`).
    pub async fn state(&self, id_or_prefix: &str) -> Result<StateNode> {
        let route = format!("{ROUTE_STATES}/{}", encode_path_segment(id_or_prefix));
        self.get_json(&route).await
    }

    /// All workspaces (`GET /api/v1/workspaces`).
    pub async fn workspaces(&self) -> Result<Vec<WorkspaceRecord>> {
        self.get_json(ROUTE_WORKSPACES).await
    }

    pub async fn gate_status(&self) -> Result<GateStatus> {
        self.get_json(ROUTE_GATE_STATUS).await
    }

    pub async fn hook_pre_edit(&self, req: &HookPreEditRequest) -> Result<HookPreEditResponse> {
        self.post_json(ROUTE_HOOK_PRE_EDIT, req).await
    }

    /// List active soft leases (`GET /api/v1/leases`).
    pub async fn leases(&self, query: &LeasesQuery) -> Result<LeasesResponse> {
        self.get_json_with_query(ROUTE_LEASES, query).await
    }

    /// Re-index one workspace file now and refresh its soft leases.
    pub async fn lease_touch(&self, req: &LeaseTouchRequest) -> Result<LeaseTouchResponse> {
        self.post_json(ROUTE_LEASES_TOUCH, req).await
    }

    /// Release a workspace's soft leases (all of them, or those on one file).
    pub async fn lease_release(&self, req: &LeaseReleaseRequest) -> Result<LeaseReleaseResponse> {
        self.post_json(ROUTE_LEASES_RELEASE, req).await
    }

    /// List delivered soft-lease alerts (`GET /api/v1/alerts`).
    pub async fn alerts(&self, query: &AlertsQuery) -> Result<Vec<SemanticAlert>> {
        self.get_json_with_query(ROUTE_ALERTS, query).await
    }

    /// Closed-loop self-heal state per agent (`GET /api/v1/gate/heal`).
    pub async fn gate_heal(&self) -> Result<SelfHealResponse> {
        self.get_json(ROUTE_GATE_HEAL).await
    }

    pub async fn team_control(&self, req: &TeamControlRequest) -> Result<TeamControlResponse> {
        self.post_json(ROUTE_TEAM_CONTROL, req).await
    }

    pub async fn json_rpc(&self, req: &JsonRpcRequest) -> Result<JsonRpcResponse> {
        self.post_json(ROUTE_RPC, req).await
    }
}

/// Read and parse `.relay/daemon.json` from `repo_root`.
pub fn read_daemon_lock(repo_root: &Path) -> Result<DaemonLockInfo> {
    let path = daemon_lock_path(repo_root);
    if !path.is_file() {
        return Err(RlyError::Daemon(format!(
            "daemon lock not found at {} (is `rlyd` running?)",
            path.display()
        )));
    }
    let raw = fs::read_to_string(&path).map_err(|e| {
        RlyError::Daemon(format!(
            "failed to read daemon lock {}: {e}",
            path.display()
        ))
    })?;
    let lock: DaemonLockInfo = serde_json::from_str(&raw).map_err(|e| {
        RlyError::Daemon(format!(
            "invalid daemon lock JSON at {}: {e}",
            path.display()
        ))
    })?;
    Ok(lock)
}

async fn parse_json_response<T: DeserializeOwned>(resp: Response, route: &str) -> Result<T> {
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| RlyError::Daemon(format!("failed reading response from {route}: {e}")))?;

    if !status.is_success() {
        return Err(map_http_error(status, route, &text));
    }

    serde_json::from_str(&text)
        .map_err(|e| RlyError::Daemon(format!("invalid JSON response from {route}: {e}")))
}

async fn parse_value_or_empty_response(resp: Response, route: &str) -> Result<Value> {
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| RlyError::Daemon(format!("failed reading response from {route}: {e}")))?;

    if !status.is_success() {
        return Err(map_http_error(status, route, &text));
    }

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(trimmed)
        .map_err(|e| RlyError::Daemon(format!("invalid JSON response from {route}: {e}")))
}

fn map_http_error(status: StatusCode, route: &str, body_text: &str) -> RlyError {
    let message = if let Ok(err_body) = serde_json::from_str::<ApiErrorBody>(body_text) {
        match err_body.code {
            Some(code) => format!("{} ({code})", err_body.error),
            None => err_body.error,
        }
    } else if !body_text.trim().is_empty() {
        body_text.trim().to_string()
    } else {
        format!("HTTP {}", status.as_u16())
    };

    if status == StatusCode::UNAUTHORIZED {
        RlyError::Auth(format!("unauthorized request to {route}: {message}"))
    } else {
        RlyError::Daemon(format!(
            "daemon API error on {route} (HTTP {}): {message}",
            status.as_u16()
        ))
    }
}

fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use serde_json::json;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_http_server(
        status_line: &'static str,
        response_body: String,
    ) -> (u16, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
            req_text
        });
        (port, handle)
    }

    fn sample_lock(port: u16, token: &str) -> DaemonLockInfo {
        DaemonLockInfo {
            pid: 4242,
            host: "127.0.0.1".to_string(),
            port,
            token: token.to_string(),
            repo_root: PathBuf::from("/repo"),
            started_at_ms: 1_700_000_000_000,
            version: "0.1.0".to_string(),
        }
    }

    #[test]
    fn from_repo_root_reads_daemon_lock_json() {
        let dir = tempdir().unwrap();
        let err = DaemonHttpClient::from_repo_root(dir.path()).unwrap_err();
        assert!(matches!(err, RlyError::Daemon(_)));

        let lock_path = daemon_lock_path(dir.path());
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let lock = sample_lock(7501, "secret-token-123");
        fs::write(&lock_path, serde_json::to_string_pretty(&lock).unwrap()).unwrap();

        let client = DaemonHttpClient::from_repo_root(dir.path()).unwrap();
        assert_eq!(client.lock_info(), &lock);
        assert_eq!(client.base_url(), "http://127.0.0.1:7501");
    }

    #[tokio::test]
    async fn probe_tells_live_stale_and_unresponsive_daemons_apart() {
        let probe =
            |port| DaemonHttpClient::probe(sample_lock(port, "tok"), Duration::from_secs(5));

        let (port, _server) = spawn_mock_http_server("200 OK", "{}".to_string()).await;
        assert!(probe(port).await.unwrap().is_some());

        let (port, _server) = spawn_mock_http_server("401 Unauthorized", "{}".to_string()).await;
        assert!(probe(port).await.unwrap().is_none());

        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        assert!(probe(port).await.unwrap().is_none());

        // Accepts connections (kernel backlog) but never answers.
        let hung = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let lock = sample_lock(hung.local_addr().unwrap().port(), "tok");
        let err = DaemonHttpClient::probe(lock, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not answering"), "{err}");

        let no_lock = tempdir().unwrap();
        assert!(DaemonHttpClient::connect_if_live(no_lock.path())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn health_attaches_bearer_token_and_parses_response() {
        let body = serde_json::to_string(&HealthResponse {
            status: "ok".to_string(),
            pid: 4242,
            version: "0.1.0".to_string(),
            started_at_ms: 1_700_000_000_000,
        })
        .unwrap();
        let (port, server) = spawn_mock_http_server("200 OK", body).await;

        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok-abc"));
        let health = client.health().await.unwrap();
        assert_eq!(health.status, "ok");
        assert_eq!(health.pid, 4242);

        let raw_req = server.await.unwrap();
        assert!(raw_req.starts_with("GET /health HTTP/1.1"));
        assert!(raw_req
            .to_ascii_lowercase()
            .contains("authorization: bearer tok-abc"));
    }

    #[tokio::test]
    async fn unauthorized_maps_to_rly_error_auth() {
        let body = serde_json::to_string(&ApiErrorBody {
            error: "invalid bearer token".to_string(),
            code: Some("unauthorized".to_string()),
        })
        .unwrap();
        let (port, _server) = spawn_mock_http_server("401 Unauthorized", body).await;

        let client = DaemonHttpClient::from_lock(sample_lock(port, "bad-tok"));
        let err = client.agents_list().await.unwrap_err();
        assert!(matches!(err, RlyError::Auth(msg) if msg.contains("invalid bearer token")));
    }

    #[tokio::test]
    async fn server_error_maps_to_rly_error_daemon() {
        let body = serde_json::to_string(&ApiErrorBody {
            error: "agent not found".to_string(),
            code: Some("not_found".to_string()),
        })
        .unwrap();
        let (port, _server) = spawn_mock_http_server("404 Not Found", body).await;

        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let err = client.get_agent("missing-agent").await.unwrap_err();
        assert!(matches!(err, RlyError::Daemon(msg) if msg.contains("agent not found")));
    }

    #[tokio::test]
    async fn json_rpc_roundtrip_over_rpc_route() {
        let body = serde_json::to_string(&JsonRpcResponse::ok(json!(1), json!({ "status": "ok" })))
            .unwrap();
        let (port, server) = spawn_mock_http_server("200 OK", body).await;

        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok-rpc"));
        let resp = client
            .json_rpc(&JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(1),
                method: "daemon.status".to_string(),
                params: json!({}),
            })
            .await
            .unwrap();
        assert_eq!(resp.result, Some(json!({ "status": "ok" })));
        let raw_req = server.await.unwrap();
        assert!(raw_req.starts_with("POST /rpc HTTP/1.1"));
    }

    fn sample_lease() -> rly_core::SemanticLease {
        rly_core::SemanticLease {
            id: "01JLEASE".to_string(),
            workspace_id: "ws-auth".to_string(),
            agent_id: "worker-auth".to_string(),
            file_path: "src/auth/session.ts".to_string(),
            symbol_name: "UserSession".to_string(),
            symbol_kind: "interface".to_string(),
            acquired_at_ms: 1_700_000_000_000,
        }
    }

    #[tokio::test]
    async fn leases_sends_only_set_filters_as_query() {
        let expected = LeasesResponse {
            leases: vec![sample_lease()],
        };
        let (port, server) =
            spawn_mock_http_server("200 OK", serde_json::to_string(&expected).unwrap()).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let resp = client
            .leases(&LeasesQuery {
                workspace: Some("ws-auth".to_string()),
                agent_id: None,
                file_path: Some("src/auth/session.ts".to_string()),
            })
            .await
            .unwrap();
        assert_eq!(resp, expected);

        let raw_req = server.await.unwrap();
        assert!(
            raw_req.starts_with(
                "GET /api/v1/leases?workspace=ws-auth&file_path=src%2Fauth%2Fsession.ts HTTP/1.1"
            ),
            "{raw_req}"
        );
    }

    #[tokio::test]
    async fn lease_touch_and_release_post_typed_bodies() {
        let touched = LeaseTouchResponse {
            leases: vec![sample_lease()],
            alerts: Vec::new(),
        };
        let (port, server) =
            spawn_mock_http_server("200 OK", serde_json::to_string(&touched).unwrap()).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let resp = client
            .lease_touch(&LeaseTouchRequest {
                workspace: "ws-auth".to_string(),
                file_path: "src/auth/session.ts".to_string(),
            })
            .await
            .unwrap();
        assert_eq!(resp, touched);
        let raw_req = server.await.unwrap();
        assert!(raw_req.starts_with("POST /api/v1/leases/touch HTTP/1.1"));

        let (port, server) =
            spawn_mock_http_server("200 OK", r#"{"released":3}"#.to_string()).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let resp = client
            .lease_release(&LeaseReleaseRequest {
                workspace: "ws-auth".to_string(),
                file_path: None,
            })
            .await
            .unwrap();
        assert_eq!(resp.released, 3);
        let raw_req = server.await.unwrap();
        assert!(raw_req.starts_with("POST /api/v1/leases/release HTTP/1.1"));
    }

    #[tokio::test]
    async fn alerts_and_gate_heal_hit_their_routes() {
        let (port, server) = spawn_mock_http_server("200 OK", "[]".to_string()).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let alerts = client
            .alerts(&AlertsQuery {
                agent_id: Some("worker-checkout".to_string()),
                since_id: Some("01JALERT".to_string()),
            })
            .await
            .unwrap();
        assert!(alerts.is_empty());
        let raw_req = server.await.unwrap();
        assert!(raw_req
            .starts_with("GET /api/v1/alerts?agent_id=worker-checkout&since_id=01JALERT HTTP/1.1"));

        let body = r#"{"auto_run":true,"self_heal":true,"max_attempts":3,"agents":[]}"#;
        let (port, server) = spawn_mock_http_server("200 OK", body.to_string()).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let heal = client.gate_heal().await.unwrap();
        assert_eq!(heal.max_attempts, 3);
        let raw_req = server.await.unwrap();
        assert!(raw_req.starts_with("GET /api/v1/gate/heal HTTP/1.1"));
    }

    #[tokio::test]
    async fn promote_posts_filters_and_tells_an_old_daemon_from_an_unknown_workspace() {
        let promoted = PromoteResult {
            commit_sha: "c".repeat(40),
            branch: "release".to_string(),
            tree_sha: "t".repeat(40),
            promoted_state_ids: vec!["01JSTATE".to_string()],
            trailers: vec![("Agent-Id".to_string(), "worker-1".to_string())],
        };
        let req = PromoteApiRequest {
            workspace: Some("ws-auth".to_string()),
            target_branch: Some("release".to_string()),
            ..PromoteApiRequest::default()
        };
        let (port, server) =
            spawn_mock_http_server("200 OK", serde_json::to_string(&promoted).unwrap()).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        assert_eq!(client.promote(&req).await.unwrap(), promoted);
        let raw_req = server.await.unwrap();
        assert!(raw_req.starts_with("POST /api/v1/promote HTTP/1.1"));

        for (body, expected) in [
            (String::new(), "restart it"),
            (
                r#"{"error":"Workspace not found: ws-auth","code":"workspace_not_found"}"#
                    .to_string(),
                "Workspace not found: ws-auth",
            ),
        ] {
            let (port, server) = spawn_mock_http_server("404 Not Found", body).await;
            let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
            let err = client.promote(&req).await.unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn operator_routes_send_their_paths_and_parse_typed_bodies() {
        let states = StatesResponse {
            nodes: Vec::new(),
            total: 7,
        };
        let (port, server) =
            spawn_mock_http_server("200 OK", serde_json::to_string(&states).unwrap()).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let query = StatesQuery {
            workspace: Some("ws-auth".to_string()),
            limit: Some(5),
        };
        assert_eq!(client.states(&query).await.unwrap(), states);
        assert!(server
            .await
            .unwrap()
            .starts_with("GET /api/v1/states?workspace=ws-auth&limit=5 HTTP/1.1"));

        let (port, server) = spawn_mock_http_server("200 OK", "[]".to_string()).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        assert!(client.workspaces().await.unwrap().is_empty());
        assert!(server
            .await
            .unwrap()
            .starts_with("GET /api/v1/workspaces HTTP/1.1"));

        let missing = r#"{"error":"StateNode not found: 01J/x","code":"state_node_not_found"}"#;
        let (port, server) = spawn_mock_http_server("404 Not Found", missing.to_string()).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let err = client.state("01J/x").await.unwrap_err().to_string();
        assert!(err.contains("StateNode not found"), "{err}");
        assert!(server
            .await
            .unwrap()
            .starts_with("GET /api/v1/states/01J%2Fx HTTP/1.1"));
    }

    #[tokio::test]
    async fn dashboard_parses_the_snapshot_and_names_an_old_daemon() {
        let body = json!({
            "generated_at_ms": 1,
            "status": {
                "pid": 4242, "host": "127.0.0.1", "port": 7501, "repo_root": "/repo",
                "active_team": null, "governance_mode": "supervised",
                "agents": [], "telemetry": [], "pending_approvals": [],
                "gate": {
                    "shadow_main_tree_sha": null, "shadow_workspace_path": "/repo/.relay/shadow",
                    "queued_nodes": [], "integrated_nodes": [], "failed_nodes": [],
                    "conflict_nodes": []
                }
            },
            "workspaces": [], "nodes": [], "nodes_total": 0,
            "gate_activity": { "running": false },
            "self_heal": {
                "auto_run": true, "self_heal": true, "max_attempts": 3, "agents": []
            },
            "leases": [], "promote_target_branch": "main"
        });
        let (port, server) = spawn_mock_http_server("200 OK", body.to_string()).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let snapshot = client.dashboard().await.unwrap();
        assert_eq!(snapshot.promote_target_branch, "main");
        assert_eq!(snapshot.status.pid, 4242);
        assert!(server
            .await
            .unwrap()
            .starts_with("GET /api/v1/dashboard HTTP/1.1"));

        let (port, _server) = spawn_mock_http_server("404 Not Found", String::new()).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let err = client.dashboard().await.unwrap_err().to_string();
        assert!(err.contains("has no dashboard yet; restart it"), "{err}");
    }

    #[test]
    fn encode_path_segment_escapes_special_chars() {
        assert_eq!(encode_path_segment("worker-1"), "worker-1");
        assert_eq!(encode_path_segment("a/b c"), "a%2Fb%20c");
    }
}
