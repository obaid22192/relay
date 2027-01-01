use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reqwest::{header, Client, Response, StatusCode};
use rly_core::{
    daemon_lock_path, AgentMessage, AgentToken, AlertsQuery, ApiComputeRequest, ApiErrorBody,
    ApiHandoffRequest, BusMessagesQuery, BusSendRequest, CheckpointApiRequest,
    CheckpointApiResponse, DaemonLockInfo, DaemonStatusResponse, DashboardSnapshot, ForkApiRequest,
    GateRunOutcome, GateStatus, HandoffOutcome, HealthResponse, HookPreEditRequest,
    HookPreEditResponse, JsonRpcRequest, JsonRpcResponse, LeaseReleaseRequest,
    LeaseReleaseResponse, LeaseTouchRequest, LeaseTouchResponse, LeasesQuery, LeasesResponse,
    PendingApproval, PromoteApiRequest, PromoteResult, PromptAgentRequest, ResolveApprovalRequest,
    ResolveApprovalResponse, Result, RewindApiRequest, RewindApiResponse, RlyError,
    RuntimeAgentInfo, SelfHealResponse, SemanticAlert, SpawnAgentRequest, StateNode, StatesQuery,
    StatesResponse, TeamBlueprint, TeamControlRequest, TeamControlResponse, TeamUpRequest,
    TeamUpResponse, TelemetryIngestRequest, TelemetryIngestResponse, WorkspaceRecord,
    WorkspaceSyncRequest, WorkspaceSyncResponse, API_CODE_AGENT_TOKEN_REQUIRED,
    API_CODE_OPERATOR_REQUIRED, API_CODE_OTHER_AGENT, ENV_AGENT_TOKEN, ROUTE_AGENTS,
    ROUTE_AGENTS_SPAWN, ROUTE_ALERTS, ROUTE_APPROVALS, ROUTE_BUS_MESSAGES, ROUTE_BUS_SEND,
    ROUTE_CHECKPOINTS, ROUTE_DASHBOARD, ROUTE_FORK, ROUTE_GATE_HEAL, ROUTE_GATE_RUN,
    ROUTE_GATE_STATUS, ROUTE_HEALTH, ROUTE_HOOK_PRE_EDIT, ROUTE_LEASES, ROUTE_LEASES_RELEASE,
    ROUTE_LEASES_TOUCH, ROUTE_PROMOTE, ROUTE_REWIND, ROUTE_RPC, ROUTE_SHUTDOWN, ROUTE_STATES,
    ROUTE_STATUS, ROUTE_TEAMS, ROUTE_TEAMS_UP, ROUTE_TEAM_CONTROL, ROUTE_WORKSPACES,
    ROUTE_WORKSPACES_SYNC, RPC_ERROR_AGENT_TOKEN_REQUIRED, RPC_ERROR_OPERATOR_REQUIRED,
    RPC_ERROR_OTHER_AGENT,
};
use rly_runtime::is_pid_alive;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

const DEFAULT_TIMEOUT_SECS: u64 = 30;
const LIVE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a daemon that runs may refuse connections: it does while it starts, and from
/// `rly daemon stop` until its process ends.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
const SETTLE_POLL: Duration = Duration::from_millis(100);
/// Snapshotting or writing a large workspace can outlast the default, and a handoff waits for the
/// old process to end as well; giving up early invites a duplicate.
const WORKSPACE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// A gate run lasts as long as the verification command, which has no time limit by default.
/// A promote waits for a run in progress.
const GATE_RUN_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
/// `code` of the `409` that stands for [`RlyError::PromoteConfigChange`].
const CODE_PROMOTE_CONFIG_CHANGE: &str = "promote_config_change";

/// Why a request failed, for callers to whom it matters whether the daemon decided that.
#[derive(Debug)]
pub enum RequestError {
    /// The daemon answered, with an error.
    Refused(RlyError),
    /// No answer came, or none that can be read. The daemon may have done what was asked.
    Unanswered(RlyError),
}

impl From<RequestError> for RlyError {
    fn from(err: RequestError) -> Self {
        match err {
            RequestError::Refused(err) | RequestError::Unanswered(err) => err,
        }
    }
}

/// Thin authenticated HTTP client communicating with `rlyd` over `127.0.0.1:<port>`.
///
/// It holds one of the daemon's credentials ([`rly_core::auth`]), chosen by the constructor: the
/// agent's (`from_repo_root`) or the operator's (`operator_*`). Neither replaces the other. The
/// agent's is the own token of the agent in whose session this process runs, else the shared one.
#[derive(Debug, Clone)]
pub struct DaemonHttpClient {
    lock: DaemonLockInfo,
    /// Sent in place of `lock.token`. Kept apart from `lock`, which is printed and compared.
    own_token: Option<AgentToken>,
    /// Where `lock` comes from, for an operator client that was found through the repository.
    operator_file: Option<PathBuf>,
    http: Client,
}

impl DaemonHttpClient {
    pub fn from_lock(lock: DaemonLockInfo) -> Self {
        Self::from_lock_with_timeout(lock, Duration::from_secs(DEFAULT_TIMEOUT_SECS))
    }

    /// Like [`Self::from_lock`] with a custom total per-request timeout (CLI hooks use a short
    /// one so a hung daemon never stalls an agent's edit).
    pub fn from_lock_with_timeout(lock: DaemonLockInfo, timeout: Duration) -> Self {
        // `rlyd` is on this machine: a proxy could not reach it, and would get to see the token.
        let http = Client::builder()
            .no_proxy()
            .timeout(timeout)
            .build()
            .expect("an HTTP client without TLS or a proxy needs nothing that can be missing");
        Self {
            lock,
            own_token: None,
            operator_file: None,
            http,
        }
    }

    /// Client with the **agent** credential, for `rly mcp` and `rly hook`: the token in
    /// [`ENV_AGENT_TOKEN`] when there is one, else the shared token.
    pub fn from_repo_root(repo_root: &Path) -> Result<Self> {
        Self::from_repo_root_with_timeout(repo_root, Duration::from_secs(DEFAULT_TIMEOUT_SECS))
    }

    /// [`Self::from_repo_root`] with a custom total per-request timeout.
    pub fn from_repo_root_with_timeout(repo_root: &Path, timeout: Duration) -> Result<Self> {
        let lock = read_daemon_lock(repo_root)?;
        Ok(Self {
            own_token: own_agent_token(),
            ..Self::from_lock_with_timeout(lock, timeout)
        })
    }

    /// Client with the **operator** token, for the commands a person runs.
    pub fn operator_from_repo_root(repo_root: &Path) -> Result<Self> {
        Self::operator_from_agent_lock(&read_daemon_lock(repo_root)?, repo_root)
    }

    fn operator_from_agent_lock(agent_lock: &DaemonLockInfo, repo_root: &Path) -> Result<Self> {
        let lock = follow_operator_lock(agent_lock, repo_root)?;
        Ok(Self {
            operator_file: agent_lock.operator_lock.clone(),
            ..Self::from_lock(lock)
        })
    }

    /// Operator client for the live daemon, or `None` when it is safe to use the store directly
    /// because no daemon is running: `.relay/daemon.json` does not exist, or nothing of the daemon
    /// it names is left, neither an answer nor the process.
    ///
    /// Everything else is an error, never a reason to use the store: a `daemon.json` that cannot be
    /// read or is of another repository, a daemon that lives but does not answer (it may still be
    /// using `.relay/shadow`), and a live daemon whose operator token cannot be read.
    pub async fn operator_connect_if_live(repo_root: &Path) -> Result<Option<Self>> {
        Self::connect_within(repo_root, SETTLE_TIMEOUT, None).await
    }

    /// Like [`Self::operator_connect_if_live`], for the commands that agents may use too: in an
    /// agent's session ([`ENV_AGENT_TOKEN`] is set) the client holds that agent's own token, so
    /// that the daemon knows who asks. Anywhere else it holds the operator's, and never the shared
    /// token in place of either.
    pub async fn caller_connect_if_live(repo_root: &Path) -> Result<Option<Self>> {
        let own = own_agent_token();
        let has_own = own.is_some();
        let connected = Self::connect_within(repo_root, SETTLE_TIMEOUT, own).await;
        connected.map_err(|err| match err {
            RlyError::Auth(why) if !has_own => RlyError::Auth(format!(
                "{why}. An agent can use its own token for this command instead, but \
                 {ENV_AGENT_TOKEN} is not set here"
            )),
            err => err,
        })
    }

    /// With the token `own`, or with the operator's when there is none.
    async fn connect_within(
        repo_root: &Path,
        settle: Duration,
        own: Option<AgentToken>,
    ) -> Result<Option<Self>> {
        let deadline = Instant::now() + settle;
        loop {
            let Some(agent_lock) = read_daemon_lock_if_present(repo_root)? else {
                return Ok(None);
            };
            // Whether it lives is asked first: a crashed daemon may have left a lock without an
            // operator file, and that must not block the commands that work without a daemon.
            if Self::answers(&agent_lock, LIVE_PROBE_TIMEOUT).await? {
                if own.is_none() {
                    return Self::operator_from_agent_lock(&agent_lock, repo_root).map(Some);
                }
                check_repo_root(&agent_lock, &daemon_lock_path(repo_root), repo_root)?;
                return Ok(Some(Self {
                    own_token: own,
                    ..Self::from_lock(agent_lock)
                }));
            }
            if !is_pid_alive(agent_lock.pid) {
                return Ok(None);
            }
            check_repo_root(&agent_lock, &daemon_lock_path(repo_root), repo_root)?;
            if Instant::now() >= deadline {
                return Err(RlyError::Daemon(format!(
                    "rlyd (pid {pid}) does not answer at {}, but process {pid} is running, so \
                     nothing was changed. If rlyd is starting or stopping, try again in a moment. \
                     If that process is not rlyd, delete {}",
                    agent_lock.base_url(),
                    daemon_lock_path(repo_root).display(),
                    pid = agent_lock.pid,
                )));
            }
            tokio::time::sleep(SETTLE_POLL).await;
        }
    }

    /// Whether the daemon that `lock` names answers at its address. Another program there, such as
    /// the `rlyd` of another repository that has taken over the port, does not count.
    async fn answers(lock: &DaemonLockInfo, timeout: Duration) -> Result<bool> {
        let client = Self::from_lock_with_timeout(lock.clone(), timeout);
        let health = async {
            // The route is open, so whoever answers does not get the token.
            let response = client.http.get(client.url(ROUTE_HEALTH)).send().await?;
            response.error_for_status()?.json::<HealthResponse>().await
        };
        match health.await {
            Ok(health) => Ok(health.pid == lock.pid),
            Err(err) if err.is_timeout() => Err(RlyError::Daemon(format!(
                "rlyd (pid {}) at {} is not answering, so nothing was changed. If this shell is \
                 sandboxed without network access, run the command outside the sandbox; if rlyd \
                 is hung, stop it first",
                lock.pid,
                client.base_url()
            ))),
            Err(_) => Ok(false),
        }
    }

    /// Whether requests are made with an agent's own token, and so in that agent's name.
    pub fn is_own_agent(&self) -> bool {
        self.own_token.is_some()
    }

    /// The file with the operator token that this client uses.
    pub fn operator_file(&self) -> Option<&Path> {
        self.operator_file.as_deref()
    }

    /// The lock file this client was built from. Its `token` is not the one that is sent when
    /// [`Self::is_own_agent`].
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
        let own = self.own_token.as_ref().map(AgentToken::expose);
        format!("Bearer {}", own.unwrap_or(&self.lock.token))
    }

    async fn get_json<T: DeserializeOwned>(&self, route: &str) -> Result<T> {
        let resp = self
            .http
            .get(self.url(route))
            .header(header::AUTHORIZATION, self.auth_header_value())
            .send()
            .await
            .map_err(|e| RlyError::Daemon(format!("GET {route} failed: {e}")))?;
        self.parse_json_response(resp, route).await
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
        self.parse_json_response(resp, route).await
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
        self.parse_json_response(resp, route).await
    }

    /// [`Self::post_json`] for work on all the files of a workspace.
    async fn post_workspace_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        route: &str,
        body: &B,
    ) -> Result<T> {
        Ok(self.request_workspace_json(route, body).await?)
    }

    /// [`Self::post_workspace_json`] that tells a refusal from a request without an answer.
    async fn request_workspace_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        route: &str,
        body: &B,
    ) -> std::result::Result<T, RequestError> {
        let resp = self
            .http
            .post(self.url(route))
            .header(header::AUTHORIZATION, self.auth_header_value())
            .timeout(WORKSPACE_TIMEOUT)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                RequestError::Unanswered(RlyError::Daemon(format!("POST {route} failed: {e}")))
            })?;
        // The status is an answer already. A success that cannot be read says too little.
        let error = match resp.status().is_success() {
            true => RequestError::Unanswered,
            false => RequestError::Refused,
        };
        self.parse_json_response(resp, route).await.map_err(error)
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
        self.parse_value_or_empty_response(resp, route).await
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
        Ok(self.request_handoff(agent_id, req).await?)
    }

    /// [`Self::handoff_agent`] that tells a refusal from a request without an answer.
    pub async fn request_handoff(
        &self,
        agent_id: &str,
        req: &ApiHandoffRequest,
    ) -> std::result::Result<HandoffOutcome, RequestError> {
        let route = format!("{ROUTE_AGENTS}/{}/handoff", encode_path_segment(agent_id));
        self.request_workspace_json(&route, req).await
    }

    pub async fn compute_agent(
        &self,
        agent_id: &str,
        req: &ApiComputeRequest,
    ) -> Result<HandoffOutcome> {
        Ok(self.request_compute(agent_id, req).await?)
    }

    /// [`Self::compute_agent`] that tells a refusal from a request without an answer.
    pub async fn request_compute(
        &self,
        agent_id: &str,
        req: &ApiComputeRequest,
    ) -> std::result::Result<HandoffOutcome, RequestError> {
        let route = format!("{ROUTE_AGENTS}/{}/compute", encode_path_segment(agent_id));
        self.request_workspace_json(&route, req).await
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

    /// Approving carries the request out, which can be a handoff or a new workspace.
    pub async fn resolve_approval(
        &self,
        approval_id: &str,
        req: &ResolveApprovalRequest,
    ) -> Result<ResolveApprovalResponse> {
        let route = format!(
            "{ROUTE_APPROVALS}/{}/resolve",
            encode_path_segment(approval_id)
        );
        self.post_workspace_json(&route, req).await
    }

    pub async fn bus_send(&self, req: &BusSendRequest) -> Result<AgentMessage> {
        self.post_json(ROUTE_BUS_SEND, req).await
    }

    pub async fn bus_messages(&self, query: &BusMessagesQuery) -> Result<Vec<AgentMessage>> {
        self.get_json_with_query(ROUTE_BUS_MESSAGES, query).await
    }

    pub async fn checkpoint(&self, req: &CheckpointApiRequest) -> Result<CheckpointApiResponse> {
        self.post_workspace_json(ROUTE_CHECKPOINTS, req).await
    }

    pub async fn rewind(&self, req: &RewindApiRequest) -> Result<RewindApiResponse> {
        self.post_workspace_json(ROUTE_REWIND, req).await
    }

    pub async fn fork(&self, req: &ForkApiRequest) -> Result<WorkspaceRecord> {
        self.post_workspace_json(ROUTE_FORK, req).await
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
        self.parse_json_response(resp, ROUTE_GATE_RUN).await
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
        self.parse_json_response(resp, ROUTE_PROMOTE).await
    }

    /// Bring a branch's commits into a workspace (`POST /api/v1/workspaces/sync`).
    pub async fn sync_workspace(
        &self,
        req: &WorkspaceSyncRequest,
    ) -> Result<WorkspaceSyncResponse> {
        let route = ROUTE_WORKSPACES_SYNC;
        let resp = self
            .http
            .post(self.url(route))
            .header(header::AUTHORIZATION, self.auth_header_value())
            .timeout(WORKSPACE_TIMEOUT)
            .json(req)
            .send()
            .await
            .map_err(|e| RlyError::Daemon(format!("POST {route} failed: {e}")))?;
        self.reject_unknown_route(&resp, "cannot sync workspaces yet")?;
        self.parse_json_response(resp, route).await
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
        self.parse_json_response(resp, ROUTE_DASHBOARD).await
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

    /// A refusal of the token is an `Err`, like on the REST routes; every other JSON-RPC error is
    /// left in the response.
    pub async fn json_rpc(&self, req: &JsonRpcRequest) -> Result<JsonRpcResponse> {
        let resp: JsonRpcResponse = self.post_json(ROUTE_RPC, req).await?;
        match &resp.error {
            Some(err) if err.code == RPC_ERROR_OPERATOR_REQUIRED => {
                Err(operator_required(&req.method, &err.message))
            }
            Some(err) if err.code == RPC_ERROR_AGENT_TOKEN_REQUIRED => {
                Err(own_token_required(&req.method, &err.message))
            }
            Some(err) if err.code == RPC_ERROR_OTHER_AGENT => {
                Err(other_agent(&req.method, &err.message))
            }
            _ => Ok(resp),
        }
    }

    async fn parse_json_response<T: DeserializeOwned>(
        &self,
        resp: Response,
        route: &str,
    ) -> Result<T> {
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| RlyError::Daemon(format!("failed reading response from {route}: {e}")))?;

        if !status.is_success() {
            return Err(self.map_http_error(status, route, &text));
        }

        serde_json::from_str(&text)
            .map_err(|e| RlyError::Daemon(format!("invalid JSON response from {route}: {e}")))
    }

    async fn parse_value_or_empty_response(&self, resp: Response, route: &str) -> Result<Value> {
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| RlyError::Daemon(format!("failed reading response from {route}: {e}")))?;

        if !status.is_success() {
            return Err(self.map_http_error(status, route, &text));
        }

        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(trimmed)
            .map_err(|e| RlyError::Daemon(format!("invalid JSON response from {route}: {e}")))
    }

    fn map_http_error(&self, status: StatusCode, route: &str, body_text: &str) -> RlyError {
        let message = if let Ok(err_body) = serde_json::from_str::<ApiErrorBody>(body_text) {
            match err_body.code.as_deref() {
                Some(API_CODE_OPERATOR_REQUIRED) if status == StatusCode::FORBIDDEN => {
                    return operator_required(route, &err_body.error);
                }
                Some(API_CODE_AGENT_TOKEN_REQUIRED) if status == StatusCode::FORBIDDEN => {
                    return own_token_required(route, &err_body.error);
                }
                Some(API_CODE_OTHER_AGENT) if status == StatusCode::FORBIDDEN => {
                    return other_agent(route, &err_body.error);
                }
                Some(CODE_PROMOTE_CONFIG_CHANGE) => {
                    // The variant's own text starts the body and would otherwise be there twice.
                    let prefix = RlyError::PromoteConfigChange(String::new()).to_string();
                    let detail = err_body.error.strip_prefix(&prefix);
                    let detail = detail.unwrap_or(&err_body.error).to_string();
                    return RlyError::PromoteConfigChange(detail);
                }
                Some(code) => format!("{} ({code})", err_body.error),
                None => err_body.error,
            }
        } else if !body_text.trim().is_empty() {
            body_text.trim().to_string()
        } else {
            format!("HTTP {}", status.as_u16())
        };

        if status == StatusCode::UNAUTHORIZED && self.is_own_agent() {
            RlyError::Auth(format!(
                "rlyd does not know the token in {ENV_AGENT_TOKEN} ({route}: {message}). The \
                 agent it was made for has been stopped, or rlyd was restarted since. Do not \
                 retry; ask the operator (the person who runs Relay) to start the agent again"
            ))
        } else if status == StatusCode::UNAUTHORIZED {
            RlyError::Auth(format!("unauthorized request to {route}: {message}"))
        } else {
            RlyError::Daemon(format!(
                "daemon API error on {route} (HTTP {}): {message}",
                status.as_u16()
            ))
        }
    }
}

/// The own token of the agent in whose session this process runs.
fn own_agent_token() -> Option<AgentToken> {
    let token = std::env::var(ENV_AGENT_TOKEN).ok()?;
    let token = token.trim();
    (!token.is_empty()).then(|| AgentToken::new(token))
}

/// The **agent** credential: read and parse `.relay/daemon.json` from `repo_root`.
pub fn read_daemon_lock(repo_root: &Path) -> Result<DaemonLockInfo> {
    let path = daemon_lock_path(repo_root);
    let lock = read_daemon_lock_if_present(repo_root)?.ok_or_else(|| {
        RlyError::Daemon(format!(
            "daemon lock not found at {} (is `rlyd` running?)",
            path.display()
        ))
    })?;
    check_repo_root(&lock, &path, repo_root)?;
    Ok(lock)
}

/// `None` only when there is no such file. The repository it names is not checked.
fn read_daemon_lock_if_present(repo_root: &Path) -> Result<Option<DaemonLockInfo>> {
    let path = daemon_lock_path(repo_root);
    let unusable = |why: String| {
        RlyError::Daemon(format!(
            "cannot tell whether rlyd is running: {} {why}. If no rlyd is running, delete that file",
            path.display()
        ))
    };
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(unusable(format!("cannot be read ({err})"))),
    };
    // Only the position: serde's own text can quote the file, which holds a token.
    let lock: DaemonLockInfo = serde_json::from_str(&raw)
        .map_err(|err| unusable(format!("is not a daemon lock (line {})", err.line())))?;
    if !is_this_machine(&lock.host) {
        return Err(unusable(not_this_machine(&lock.host)));
    }
    Ok(Some(lock))
}

/// Whether `host` is an address of this machine alone. `rlyd` listens on `127.0.0.1` and writes
/// that into its lock files. Agents can write `.relay/daemon.json`: a name or another address in
/// it would send the tokens of everyone who reads the file to another machine
/// (`KNOWN-LIMITS.md` 6.11 d). A name is refused too, `localhost` included: what it stands for is
/// not decided here.
fn is_this_machine(host: &str) -> bool {
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|address| address.is_loopback())
}

fn not_this_machine(host: &str) -> String {
    // The file is not the daemon's own word, so its text is shown cut and on one line.
    let shown: String = host.chars().filter(|c| !c.is_control()).take(80).collect();
    format!(
        "names the host `{shown}`, and rlyd listens on this machine only (127.0.0.1): the file was \
         not written by rlyd, and no token was sent there"
    )
}

/// `lock`, read from `path`, must be of the daemon that serves `repo_root`. In a copy of a
/// repository's folder it is not.
fn check_repo_root(lock: &DaemonLockInfo, path: &Path, repo_root: &Path) -> Result<()> {
    let same = lock.repo_root == repo_root
        || matches!(
            (fs::canonicalize(&lock.repo_root), fs::canonicalize(repo_root)),
            (Ok(served), Ok(ours)) if served == ours
        );
    if same {
        return Ok(());
    }
    Err(RlyError::Daemon(format!(
        "{} is of the rlyd (pid {}) that serves {}, not {}. If this folder is a copy of that one, \
         delete {}",
        path.display(),
        lock.pid,
        lock.repo_root.display(),
        repo_root.display(),
        daemon_lock_path(repo_root).display(),
    )))
}

/// The **operator** credential: the file that `.relay/daemon.json` points to.
///
/// The result comes from the operator's file alone, its `host` and `port` included: an agent can
/// rewrite `.relay/daemon.json` and must not be able to send the operator's token elsewhere.
///
/// Never falls back to the agent token. A file of another daemon (`pid`, `port` or repository
/// differ) is an error too: the pointer is stale, or somebody changed `.relay/daemon.json`.
pub fn read_operator_lock(repo_root: &Path) -> Result<DaemonLockInfo> {
    follow_operator_lock(&read_daemon_lock(repo_root)?, repo_root)
}

fn follow_operator_lock(agent_lock: &DaemonLockInfo, repo_root: &Path) -> Result<DaemonLockInfo> {
    check_repo_root(agent_lock, &daemon_lock_path(repo_root), repo_root)?;
    let Some(path) = &agent_lock.operator_lock else {
        return Err(RlyError::Auth(format!(
            "this command needs the operator token, and the running rlyd (pid {}, version {}) does \
             not say where it is. It is probably an older version: restart rlyd (`rly daemon stop` \
             cannot end that one, so end its process)",
            agent_lock.pid, agent_lock.version
        )));
    };
    let cannot_read = |why: String| {
        RlyError::Auth(format!(
            "this command needs the operator token at {}, which cannot be read from here: {why}",
            path.display()
        ))
    };
    let raw = fs::read_to_string(path).map_err(|e| cannot_read(e.to_string()))?;
    // Only the position: serde's own text can quote the file, which holds the token.
    let lock: DaemonLockInfo = serde_json::from_str(&raw)
        .map_err(|e| cannot_read(format!("not a daemon lock (line {})", e.line())))?;
    if !is_this_machine(&lock.host) {
        return Err(cannot_read(format!("it {}", not_this_machine(&lock.host))));
    }
    if (lock.pid, lock.port) != (agent_lock.pid, agent_lock.port) {
        return Err(RlyError::Auth(format!(
            "the operator token at {} belongs to another rlyd (pid {}, port {}) than \
             .relay/daemon.json names (pid {}, port {}); one of the files is stale. Restart rlyd",
            path.display(),
            lock.pid,
            lock.port,
            agent_lock.pid,
            agent_lock.port
        )));
    }
    check_repo_root(&lock, path, repo_root)?;
    Ok(lock)
}

/// The agent token was used for `action`, or for a form of it that only the operator may use
/// (`detail` says which). Agents read this too, in MCP tool results.
fn operator_required(action: &str, detail: &str) -> RlyError {
    RlyError::Auth(format!(
        "`{action}` was refused for the agent token: {detail}. Do not retry it unchanged; if it is \
         needed, ask the operator (the person who runs Relay) to do it",
        detail = detail.trim_end_matches('.')
    ))
}

/// The shared token of `.relay/daemon.json` was used for `action`, which changes something.
fn own_token_required(action: &str, detail: &str) -> RlyError {
    RlyError::Auth(format!(
        "`{action}` was refused: {detail}. It needs the agent's own token, and this process has \
         none: {ENV_AGENT_TOKEN} is not set. rlyd sets it for the agents it starts (`rly run`, \
         `rly up`). Do not retry; ask the operator (the person who runs Relay) to do it, or to \
         start the agent through rlyd",
        detail = detail.trim_end_matches('.')
    ))
}

/// An agent's own token was used for `action` in the name, or on the workspace, of another one.
fn other_agent(action: &str, detail: &str) -> RlyError {
    RlyError::Auth(format!(
        "`{action}` was refused: {detail}. An agent acts only under its own name and on its own \
         workspace. Do not retry it for another agent; send that agent a message on the bus \
         (`dm:<agent>`), or ask the operator (the person who runs Relay)",
        detail = detail.trim_end_matches('.')
    ))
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

    /// `KNOWN-LIMITS.md` 9.8: the daemon finishes what it has begun, so giving up on the answer
    /// shows an error for something that worked.
    #[tokio::test]
    async fn a_handoff_a_compute_switch_and_an_approval_outlast_the_default_timeout() {
        let default = Duration::from_millis(50);
        for what in ["handoff", "compute", "approval", "status"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let slow = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::time::sleep(default * 10).await;
                let body = r#"{"error":"the daemon's own answer"}"#;
                let answer = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(answer.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
            let client = DaemonHttpClient::from_lock_with_timeout(sample_lock(port, "t"), default);
            let compute = json!({ "cli": "claude", "model": "haiku" });
            let err = match what {
                "handoff" => {
                    let request = serde_json::from_value(json!({})).unwrap();
                    client.handoff_agent("a", &request).await.map(|_| ())
                }
                "compute" => {
                    let request = serde_json::from_value(compute).unwrap();
                    client.compute_agent("a", &request).await.map(|_| ())
                }
                "approval" => {
                    let request = ResolveApprovalRequest { approve: true };
                    client.resolve_approval("a", &request).await.map(|_| ())
                }
                _ => client.status().await.map(|_| ()),
            }
            .unwrap_err()
            .to_string();
            let answered = err.contains("the daemon's own answer");
            assert_eq!(answered, what != "status", "{what}: {err}");
            slow.abort();
        }
    }

    /// What the daemon says decides, unless it says nothing.
    #[tokio::test]
    async fn a_refusal_is_told_from_a_request_without_an_answer() {
        let refusal = r#"{"error":"no"}"#;
        let answers = [
            ("HTTP/1.1 409 Conflict\r\nContent-Length: 14\r\n\r\n", true),
            // The connection ends before the text does.
            ("HTTP/1.1 409 Conflict\r\nContent-Length: 99\r\n\r\n", true),
            ("HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n", false),
            ("HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\n", false),
            ("", false),
        ];
        for (head, refused) in answers {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 8192];
                let _ = socket.read(&mut request).await.unwrap();
                if !head.is_empty() {
                    let answer = format!("{head}{refusal}");
                    socket.write_all(answer.as_bytes()).await.unwrap();
                }
                let _ = socket.shutdown().await;
            });
            let client = DaemonHttpClient::from_lock(sample_lock(port, "t"));
            let request = serde_json::from_value(json!({})).unwrap();
            let err = client.request_handoff("a", &request).await.unwrap_err();
            let said = matches!(err, RequestError::Refused(_));
            assert_eq!(said, refused, "{head:?}: {err:?}");
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_sync_says_when_rlyd_is_too_old_for_it_and_why_it_was_refused() {
        let refusal =
            format!(r#"{{"error":"`ws-b` is not yours","code":"{API_CODE_OTHER_AGENT}"}}"#);
        let synced = r#"{"workspace_id":"i","workspace_name":"ws-a","onto_branch":"main",
                         "onto_commit":"c","up_to_date":true}"#;
        for (status, body, expected) in [
            (
                "404 Not Found",
                "",
                "cannot sync workspaces yet; restart it",
            ),
            (
                "404 Not Found",
                r#"{"error":"Workspace not found: ws-a"}"#,
                "Workspace not found: ws-a",
            ),
            ("403 Forbidden", &refusal, "`ws-b` is not yours"),
            ("200 OK", synced, "main"),
        ] {
            let (port, server) = spawn_mock_http_server(status, body.to_string()).await;
            let client = DaemonHttpClient::from_lock(sample_lock(port, "t"));
            let request = WorkspaceSyncRequest {
                workspace: "ws-a".to_string(),
                onto: None,
            };
            let said = match client.sync_workspace(&request).await {
                Ok(synced) => synced.onto_branch,
                Err(err) => err.to_string(),
            };
            assert!(said.contains(expected), "{status}: {said}");
            let sent = server.await.unwrap();
            assert!(sent.starts_with("POST /api/v1/workspaces/sync "), "{sent}");
        }
    }

    /// Above what any system hands out.
    const DEAD_PID: u32 = 999_999_999;

    fn sample_lock(port: u16, token: &str) -> DaemonLockInfo {
        DaemonLockInfo {
            pid: std::process::id(),
            host: "127.0.0.1".to_string(),
            port,
            token: token.to_string(),
            repo_root: PathBuf::from("/repo"),
            started_at_ms: 1_700_000_000_000,
            version: "0.1.0".to_string(),
            operator_lock: None,
        }
    }

    #[test]
    fn from_repo_root_reads_daemon_lock_json() {
        let dir = tempdir().unwrap();
        let err = DaemonHttpClient::from_repo_root(dir.path()).unwrap_err();
        assert!(matches!(err, RlyError::Daemon(_)));

        let lock = DaemonLockInfo {
            repo_root: dir.path().to_path_buf(),
            ..sample_lock(7501, "secret-token-123")
        };
        write_agent_lock(dir.path(), &lock);

        let client = DaemonHttpClient::from_repo_root(dir.path()).unwrap();
        assert_eq!(client.lock_info(), &lock);
        assert_eq!(client.base_url(), "http://127.0.0.1:7501");
    }

    /// `KNOWN-LIMITS.md` 6.11 (d): whoever can write `.relay/daemon.json` chooses where the
    /// tokens of its readers go.
    #[tokio::test]
    async fn a_lock_that_names_another_machine_gets_no_token() {
        for host in ["192.0.2.7", "example.invalid", "localhost", "0.0.0.0", ""] {
            let dir = tempdir().unwrap();
            let lock = DaemonLockInfo {
                host: host.to_string(),
                ..sample_lock(7501, "shared")
            };
            write_agent_lock(dir.path(), &lock);

            let refused = [
                DaemonHttpClient::from_repo_root(dir.path()).map(|_| ()),
                DaemonHttpClient::operator_from_repo_root(dir.path()).map(|_| ()),
                DaemonHttpClient::operator_connect_if_live(dir.path())
                    .await
                    .map(|_| ()),
                DaemonHttpClient::caller_connect_if_live(dir.path())
                    .await
                    .map(|_| ()),
            ];
            for result in refused {
                let err = result.expect_err(host).to_string();
                assert!(err.contains("this machine only"), "{host}: {err}");
                assert!(!err.contains("shared"), "{host}: {err}");
            }

            // The operator's file is held to the same.
            let home = lock_with_host("127.0.0.1");
            let operator = lock_with_host(host);
            write_locks(dir.path(), &home, &operator);
            let err = DaemonHttpClient::operator_from_repo_root(dir.path()).unwrap_err();
            assert!(err.to_string().contains("this machine only"), "{err}");
        }
        for host in ["127.0.0.1", "127.0.0.9", "::1"] {
            let dir = tempdir().unwrap();
            write_agent_lock(dir.path(), &lock_with_host(host));
            DaemonHttpClient::from_repo_root(dir.path()).expect(host);
        }
    }

    fn lock_with_host(host: &str) -> DaemonLockInfo {
        DaemonLockInfo {
            host: host.to_string(),
            ..sample_lock(7501, "shared")
        }
    }

    /// The body of `/health` of the daemon `sample_lock` names.
    fn health_body(pid: u32) -> String {
        let health = HealthResponse {
            status: "ok".to_string(),
            pid,
            version: "0.1.0".to_string(),
            started_at_ms: 1_700_000_000_000,
        };
        serde_json::to_string(&health).unwrap()
    }

    async fn closed_port() -> u16 {
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        closed.local_addr().unwrap().port()
    }

    #[tokio::test]
    async fn only_the_daemon_of_the_lock_counts_as_an_answer() {
        let answers = |port| async move {
            DaemonHttpClient::answers(&sample_lock(port, "tok"), Duration::from_secs(5)).await
        };

        let (port, server) =
            spawn_mock_http_server("200 OK", health_body(std::process::id())).await;
        assert!(answers(port).await.unwrap());
        let request = server.await.unwrap();
        assert!(!request.contains("tok"), "{request}");

        for (status, body) in [
            ("200 OK", health_body(1)),
            ("200 OK", "{}".to_string()),
            ("401 Unauthorized", health_body(std::process::id())),
        ] {
            let (port, _server) = spawn_mock_http_server(status, body.clone()).await;
            assert!(!answers(port).await.unwrap(), "{status} {body}");
        }
        assert!(!answers(closed_port().await).await.unwrap());

        // Accepts connections (kernel backlog) but never answers.
        let hung = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let lock = sample_lock(hung.local_addr().unwrap().port(), "tok");
        let err = DaemonHttpClient::answers(&lock, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not answering"), "{err}");
    }

    #[tokio::test]
    async fn only_a_missing_file_or_a_dead_process_means_no_daemon() {
        let dir = tempdir().unwrap();
        let connect = || async {
            let settle = Duration::from_millis(250);
            DaemonHttpClient::connect_within(dir.path(), settle, None).await
        };
        let lock_path = daemon_lock_path(dir.path());
        assert!(connect().await.unwrap().is_none());

        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        for damaged in ["{}", "", "\"secret\""] {
            fs::write(&lock_path, damaged).unwrap();
            let err = connect().await.unwrap_err().to_string();
            assert!(err.contains("is not a daemon lock"), "{damaged}: {err}");
            assert!(!err.contains("secret"), "{err}");
        }
        fs::remove_file(&lock_path).unwrap();
        fs::create_dir(&lock_path).unwrap();
        let err = connect().await.unwrap_err().to_string();
        assert!(err.contains("cannot be read"), "{err}");
        fs::remove_dir(&lock_path).unwrap();

        let port = closed_port().await;
        write_agent_lock(dir.path(), &sample_lock(port, "agent"));
        let err = connect().await.unwrap_err().to_string();
        assert!(err.contains("is running, so nothing was changed"), "{err}");

        let dead = |port| DaemonLockInfo {
            pid: DEAD_PID,
            ..sample_lock(port, "agent")
        };
        write_agent_lock(dir.path(), &dead(port));
        assert!(connect().await.unwrap().is_none());

        // Its port now belongs to the daemon of another repository.
        let (port, _server) =
            spawn_mock_http_server("200 OK", health_body(std::process::id())).await;
        write_agent_lock(dir.path(), &dead(port));
        assert!(connect().await.unwrap().is_none());
    }

    /// `rly daemon stop && rly up`: the daemon no longer answers, but has not ended yet.
    #[tokio::test]
    async fn a_daemon_that_is_stopping_is_waited_for() {
        let dir = tempdir().unwrap();
        write_agent_lock(dir.path(), &sample_lock(closed_port().await, "agent"));
        let ends = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            fs::remove_file(daemon_lock_path(dir.path())).unwrap();
        };
        let settle = Duration::from_secs(20);
        let (connected, ()) = tokio::join!(
            DaemonHttpClient::connect_within(dir.path(), settle, None),
            ends
        );
        assert!(connected.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_lock_of_another_repository_is_refused() {
        let (original, copy) = (tempdir().unwrap(), tempdir().unwrap());
        let (port, _server) =
            spawn_mock_http_server("200 OK", health_body(std::process::id())).await;
        let (agent, operator) = (sample_lock(port, "agent"), sample_lock(port, "operator"));
        write_locks(original.path(), &agent, &operator);

        // The same folder under another spelling is the same repository.
        fs::create_dir(original.path().join("sub")).unwrap();
        let detour = original.path().join("sub").join("..");
        assert!(read_daemon_lock(&detour).is_ok());
        assert!(read_operator_lock(&detour).is_ok());

        let copied = daemon_lock_path(copy.path());
        fs::create_dir_all(copied.parent().unwrap()).unwrap();
        fs::copy(daemon_lock_path(original.path()), &copied).unwrap();
        let refused = |err: RlyError| {
            let text = err.to_string();
            assert!(text.contains("If this folder is a copy"), "{text}");
        };
        refused(read_daemon_lock(copy.path()).unwrap_err());
        refused(DaemonHttpClient::from_repo_root(copy.path()).unwrap_err());
        refused(DaemonHttpClient::operator_from_repo_root(copy.path()).unwrap_err());
        let live = DaemonHttpClient::operator_connect_if_live(copy.path()).await;
        refused(live.unwrap_err());

        // Also when only the operator's file is of another repository.
        let foreign = write_locks(original.path(), &agent, &operator);
        let own = DaemonLockInfo {
            operator_lock: Some(foreign),
            ..agent
        };
        write_agent_lock(copy.path(), &own);
        assert!(read_daemon_lock(copy.path()).is_ok());
        refused(read_operator_lock(copy.path()).unwrap_err());
    }

    const PROXY_TEST_CHILD: &str = "RLY_TEST_BEHIND_A_PROXY";

    /// In a process of its own, because the proxy comes from the environment.
    #[tokio::test]
    async fn requests_do_not_go_to_a_proxy() {
        if std::env::var_os(PROXY_TEST_CHILD).is_some() {
            let (port, server) = spawn_mock_http_server("200 OK", "[]".to_string()).await;
            let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
            client.agents_list().await.unwrap();
            assert!(server.await.unwrap().starts_with("GET /api/v1/agents "));
            return;
        }
        let proxy = format!("http://127.0.0.1:{}", closed_port().await);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "client::tests::requests_do_not_go_to_a_proxy"])
            .env(PROXY_TEST_CHILD, "1");
        for name in ["NO_PROXY", "no_proxy", "REQUEST_METHOD"] {
            child.env_remove(name);
        }
        for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            child.env(name, &proxy);
        }
        let output = child.output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }

    #[tokio::test]
    async fn health_attaches_bearer_token_and_parses_response() {
        let (port, server) = spawn_mock_http_server("200 OK", health_body(4242)).await;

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

    /// Write both lock files the way the `rlyd` of `repo` does; returns the path of the operator's.
    fn write_locks(repo: &Path, agent: &DaemonLockInfo, operator: &DaemonLockInfo) -> PathBuf {
        let operator_path = repo.join("operator-home").join("rlyd.json");
        fs::create_dir_all(operator_path.parent().unwrap()).unwrap();
        let operator = DaemonLockInfo {
            repo_root: repo.to_path_buf(),
            ..operator.clone()
        };
        fs::write(&operator_path, serde_json::to_string(&operator).unwrap()).unwrap();
        let agent = DaemonLockInfo {
            operator_lock: Some(operator_path.clone()),
            ..agent.clone()
        };
        write_agent_lock(repo, &agent);
        operator_path
    }

    fn write_agent_lock(repo: &Path, agent: &DaemonLockInfo) {
        let path = daemon_lock_path(repo);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let agent = DaemonLockInfo {
            repo_root: repo.to_path_buf(),
            ..agent.clone()
        };
        fs::write(&path, serde_json::to_string(&agent).unwrap()).unwrap();
    }

    #[test]
    fn read_operator_lock_follows_the_pointer() {
        let dir = tempdir().unwrap();
        let (agent, operator) = (sample_lock(7501, "agent"), sample_lock(7501, "operator"));
        let operator_path = write_locks(dir.path(), &agent, &operator);
        let read = read_operator_lock(dir.path()).unwrap();
        assert_eq!(read.token, operator.token);
        assert_eq!(read.repo_root, dir.path());
        assert_eq!(read_daemon_lock(dir.path()).unwrap().token, "agent");

        // Whoever rewrites the agent's file cannot choose where the operator's token goes, also
        // on this machine (another machine: `a_lock_that_names_another_machine_gets_no_token`).
        let rewritten = DaemonLockInfo {
            host: "127.0.0.9".to_string(),
            ..agent
        };
        write_locks(dir.path(), &rewritten, &operator);
        let client = DaemonHttpClient::operator_from_repo_root(dir.path()).unwrap();
        assert_eq!(client.base_url(), "http://127.0.0.1:7501");
        assert_eq!(client.operator_file(), Some(operator_path.as_path()));
        let agent_client = DaemonHttpClient::from_repo_root(dir.path()).unwrap();
        assert_eq!(agent_client.operator_file(), None);
    }

    #[test]
    fn read_operator_lock_never_falls_back_to_the_agent_token() {
        let dir = tempdir().unwrap();
        let agent = sample_lock(7501, "agent-secret");
        let refused = |expected: &str| {
            let err = read_operator_lock(dir.path()).unwrap_err();
            assert!(matches!(err, RlyError::Auth(_)), "{err:?}");
            let text = err.to_string();
            assert!(text.contains(expected), "{text}");
            assert!(!text.contains("secret"), "{text}");
            assert!(DaemonHttpClient::operator_from_repo_root(dir.path()).is_err());
        };

        write_agent_lock(dir.path(), &agent);
        refused("restart rlyd");

        for other in [
            DaemonLockInfo {
                pid: 1,
                ..sample_lock(7501, "operator-secret")
            },
            sample_lock(7502, "operator-secret"),
        ] {
            write_locks(dir.path(), &agent, &other);
            refused("belongs to another rlyd");
        }

        let path = write_locks(dir.path(), &agent, &agent);
        fs::write(&path, r#""operator-secret""#).unwrap();
        refused("not a daemon lock");

        fs::remove_file(&path).unwrap();
        refused("which cannot be read from here");
        refused(&path.display().to_string());
    }

    #[tokio::test]
    async fn a_live_daemon_without_a_readable_operator_token_is_an_error() {
        let dir = tempdir().unwrap();
        let lock = |port| (sample_lock(port, "agent"), sample_lock(port, "operator"));

        let (port, server) =
            spawn_mock_http_server("200 OK", health_body(std::process::id())).await;
        let (agent, operator) = lock(port);
        write_locks(dir.path(), &agent, &operator);
        let client = DaemonHttpClient::operator_connect_if_live(dir.path())
            .await
            .unwrap()
            .expect("live");
        assert_eq!(client.lock_info().token, "operator");
        server.await.unwrap();

        let (port, _server) =
            spawn_mock_http_server("200 OK", health_body(std::process::id())).await;
        let (agent, operator) = lock(port);
        let path = write_locks(dir.path(), &agent, &operator);
        fs::remove_file(path).unwrap();
        let err = DaemonHttpClient::operator_connect_if_live(dir.path())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot be read"), "{err}");

        // The same files of a daemon that is gone do not stop the work on the store.
        let (mut agent, mut operator) = lock(closed_port().await);
        (agent.pid, operator.pid) = (DEAD_PID, DEAD_PID);
        let path = write_locks(dir.path(), &agent, &operator);
        fs::remove_file(path).unwrap();
        assert!(DaemonHttpClient::operator_connect_if_live(dir.path())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn each_client_sends_the_token_it_was_built_from() {
        for (build, token) in [
            (
                DaemonHttpClient::from_repo_root as fn(&Path) -> Result<DaemonHttpClient>,
                "agent",
            ),
            (DaemonHttpClient::operator_from_repo_root, "operator"),
        ] {
            let dir = tempdir().unwrap();
            let (port, server) = spawn_mock_http_server("200 OK", "[]".to_string()).await;
            let (agent, operator) = (sample_lock(port, "agent"), sample_lock(port, "operator"));
            write_locks(dir.path(), &agent, &operator);
            build(dir.path()).unwrap().agents_list().await.unwrap();
            let request = server.await.unwrap().to_ascii_lowercase();
            assert!(
                request.contains(&format!("authorization: bearer {token}\r\n")),
                "{request}"
            );
        }
    }

    fn sent_with(request: &str, token: &str) -> bool {
        request
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {token}\r\n"))
    }

    const OWN_TOKEN_TEST_CHILD: &str = "RLY_TEST_WITH_AN_OWN_TOKEN";

    /// In processes of their own, because the token comes from the environment.
    #[tokio::test]
    async fn the_own_token_replaces_the_shared_one_and_never_the_operators() {
        let Ok(expected) = std::env::var(OWN_TOKEN_TEST_CHILD) else {
            for (value, agent, caller) in [
                (Some("own"), "own", "own"),
                (Some(" "), "shared", "operator"),
                (Some(""), "shared", "operator"),
                (None, "shared", "operator"),
            ] {
                let test = "the_own_token_replaces_the_shared_one_and_never_the_operators";
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args(["--exact", &format!("client::tests::{test}")])
                    .env(OWN_TOKEN_TEST_CHILD, format!("{agent} {caller}"))
                    .env_remove(ENV_AGENT_TOKEN);
                if let Some(value) = value {
                    child.env(ENV_AGENT_TOKEN, value);
                }
                let output = child.output().unwrap();
                let text = String::from_utf8_lossy(&output.stdout);
                assert!(output.status.success(), "{value:?}: {text}");
                assert!(text.contains("1 passed"), "{value:?}: {text}");
            }
            return;
        };
        let (agent_token, caller_token) = expected.split_once(' ').unwrap();
        let dir = tempdir().unwrap();
        let locks = |port| {
            let (shared, operator) = (sample_lock(port, "shared"), sample_lock(port, "operator"));
            write_locks(dir.path(), &shared, &operator)
        };
        let health = || spawn_mock_http_server("200 OK", health_body(std::process::id()));

        let (port, server) = spawn_mock_http_server("200 OK", "[]".to_string()).await;
        locks(port);
        let client = DaemonHttpClient::from_repo_root(dir.path()).unwrap();
        client.agents_list().await.unwrap();
        assert!(sent_with(&server.await.unwrap(), agent_token));

        let (port, server) = spawn_mock_http_server("200 OK", "{}".to_string()).await;
        locks(port);
        crate::hook::run_hook_post_edit(dir.path(), "ws", "a.rs").await;
        assert!(sent_with(&server.await.unwrap(), agent_token));

        let (port, _server) = health().await;
        locks(port);
        let client = DaemonHttpClient::caller_connect_if_live(dir.path()).await;
        let client = client.unwrap().expect("live");
        assert_eq!(client.auth_header_value(), format!("Bearer {caller_token}"));
        assert_eq!(client.is_own_agent(), caller_token == "own");

        // Without the operator's file, the shared token does not step in.
        let (port, _server) = health().await;
        fs::remove_file(locks(port)).unwrap();
        match DaemonHttpClient::caller_connect_if_live(dir.path()).await {
            Ok(client) => assert!(client.unwrap().is_own_agent()),
            Err(err) => {
                assert_eq!(caller_token, "operator");
                let text = err.to_string();
                for part in [
                    "needs the operator token",
                    "RLY_AGENT_TOKEN is not set here",
                ] {
                    assert!(text.contains(part), "{text}");
                }
            }
        }

        let (port, _server) = health().await;
        locks(port);
        let client = DaemonHttpClient::operator_connect_if_live(dir.path()).await;
        for client in [
            client.unwrap().expect("live"),
            DaemonHttpClient::operator_from_repo_root(dir.path()).unwrap(),
        ] {
            assert_eq!(client.auth_header_value(), "Bearer operator");
            assert!(!client.is_own_agent());
        }
    }

    #[tokio::test]
    async fn an_agent_connects_without_the_operator_file_and_its_token_stays_out_of_sight() {
        let dir = tempdir().unwrap();
        let connect = || {
            let own = Some(AgentToken::new("own-secret"));
            DaemonHttpClient::connect_within(dir.path(), Duration::from_millis(250), own)
        };
        assert!(connect().await.unwrap().is_none());

        let (port, _server) =
            spawn_mock_http_server("200 OK", health_body(std::process::id())).await;
        let lock = sample_lock(port, "shared");
        let operator_file = write_locks(dir.path(), &lock, &lock);
        fs::remove_file(operator_file).unwrap();
        let client = connect().await.unwrap().expect("live");
        assert_eq!(client.auth_header_value(), "Bearer own-secret");
        assert_eq!(client.lock_info().token, "shared");
        assert!(!format!("{client:?}").contains("own-secret"));

        // `daemon.json` in a copy of the repository's folder.
        let (port, _server) =
            spawn_mock_http_server("200 OK", health_body(std::process::id())).await;
        let foreign = DaemonLockInfo {
            repo_root: tempdir().unwrap().path().to_path_buf(),
            ..sample_lock(port, "shared")
        };
        let foreign = serde_json::to_string(&foreign).unwrap();
        fs::write(daemon_lock_path(dir.path()), foreign).unwrap();
        let err = connect().await.unwrap_err().to_string();
        assert!(err.contains("If this folder is a copy"), "{err}");
    }

    #[tokio::test]
    async fn a_refused_agent_token_says_what_to_do() {
        let says = |err: RlyError, parts: &[&str]| {
            assert!(matches!(err, RlyError::Auth(_)), "{err:?}");
            let text = err.to_string();
            for part in parts.iter().chain(&["Do not retry", "the operator"]) {
                assert!(text.contains(part), "{part}: {text}");
            }
            assert!(!text.contains("own-secret"), "{text}");
        };
        let client = |port| DaemonHttpClient {
            own_token: Some(AgentToken::new("own-secret")),
            ..DaemonHttpClient::from_lock(sample_lock(port, "shared"))
        };
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(1),
            method: "bus.send".to_string(),
            params: json!({}),
        };
        for (code, rpc_code, part) in [
            (
                API_CODE_AGENT_TOKEN_REQUIRED,
                RPC_ERROR_AGENT_TOKEN_REQUIRED,
                "RLY_AGENT_TOKEN is not set",
            ),
            (
                API_CODE_OTHER_AGENT,
                RPC_ERROR_OTHER_AGENT,
                "only under its own name",
            ),
        ] {
            let body = json!({ "error": "why it was.", "code": code }).to_string();
            let (port, _server) = spawn_mock_http_server("403 Forbidden", body).await;
            let release = LeaseReleaseRequest {
                workspace: "ws".to_string(),
                file_path: None,
            };
            let err = client(port).lease_release(&release).await.unwrap_err();
            says(err, &[ROUTE_LEASES_RELEASE, "why it was. ", part]);

            let error = json!({ "code": rpc_code, "message": "why", "data": { "code": code } });
            let body = json!({ "jsonrpc": "2.0", "id": 1, "error": error }).to_string();
            let (port, _server) = spawn_mock_http_server("200 OK", body).await;
            let err = client(port).json_rpc(&request).await.unwrap_err();
            says(err, &["`bus.send`", part]);
        }

        let body = json!({ "error": "unknown token", "code": "unauthorized" }).to_string();
        let (port, _server) = spawn_mock_http_server("401 Unauthorized", body).await;
        let err = client(port).agents_list().await.unwrap_err();
        says(err, &[ENV_AGENT_TOKEN, "start the agent again"]);
    }

    #[tokio::test]
    async fn an_operator_only_refusal_names_the_action_and_the_operator() {
        let says_so = |err: RlyError, action: &str| {
            assert!(matches!(err, RlyError::Auth(_)), "{err:?}");
            let text = err.to_string();
            for part in [action, "ask the operator", "Do not retry"] {
                assert!(text.contains(part), "{text}");
            }
        };
        let body = |code: &str| {
            serde_json::to_string(&ApiErrorBody {
                error: "refused".to_string(),
                code: Some(code.to_string()),
            })
            .unwrap()
        };

        let refusal = body(API_CODE_OPERATOR_REQUIRED);
        let (port, _server) = spawn_mock_http_server("403 Forbidden", refusal).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        says_so(client.stop_agent("w").await.unwrap_err(), "/agents/w/stop");

        // Any other 403 keeps its own meaning.
        let (port, _server) = spawn_mock_http_server("403 Forbidden", body("other")).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let err = client.stop_agent("w").await.unwrap_err();
        assert!(matches!(err, RlyError::Daemon(_)), "{err:?}");

        let rpc = |code: i32| {
            json!({
                "jsonrpc": "2.0", "id": 1,
                "error": {
                    "code": code, "message": "refused",
                    "data": { "code": API_CODE_OPERATOR_REQUIRED }
                }
            })
            .to_string()
        };
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(1),
            method: "gate.run".to_string(),
            params: json!({}),
        };
        let (port, _server) =
            spawn_mock_http_server("200 OK", rpc(RPC_ERROR_OPERATOR_REQUIRED)).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        says_so(client.json_rpc(&request).await.unwrap_err(), "`gate.run`");

        let (port, _server) = spawn_mock_http_server("200 OK", rpc(-32601)).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let response = client.json_rpc(&request).await.unwrap();
        assert_eq!(response.error.unwrap().code, -32601);
    }

    #[tokio::test]
    async fn a_refused_configuration_change_keeps_its_type_and_says_it_once() {
        let refused = RlyError::PromoteConfigChange("relay.toml".to_string());
        let body = serde_json::to_string(&ApiErrorBody {
            error: refused.to_string(),
            code: Some(CODE_PROMOTE_CONFIG_CHANGE.to_string()),
        })
        .unwrap();
        let (port, server) = spawn_mock_http_server("409 Conflict", body).await;
        let client = DaemonHttpClient::from_lock(sample_lock(port, "tok"));
        let request = PromoteApiRequest {
            allow_config_change: true,
            ..PromoteApiRequest::default()
        };
        let err = client.promote(&request).await.unwrap_err();
        assert!(matches!(err, RlyError::PromoteConfigChange(_)), "{err:?}");
        assert_eq!(err.to_string(), refused.to_string());
        let sent = server.await.unwrap();
        assert!(sent.contains(r#""allow_config_change":true"#), "{sent}");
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
