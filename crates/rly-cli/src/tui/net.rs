//! Everything that talks to `rlyd`. Results reach the UI as `Update`s, never the other way round.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::StreamExt;
use rly_core::{
    AlertsQuery, ApiComputeRequest, ApiHandoffRequest, DaemonEvent, DashboardSnapshot,
    GateRunOutcome, HandoffOutcome, HandoffTrigger, PromoteApiRequest, PromoteResult,
    ResolveApprovalRequest, ResolveApprovalResponse, Result, RlyError, SemanticAlert, StateNode,
    TeamBlueprint,
};
use rly_mcp::{read_operator_lock, DaemonHttpClient};
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header::AUTHORIZATION, HeaderValue};
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::model::{Action, Connection, Fetched};
use crate::format::{explain_promote_refusal, short_id, short_sha};

/// Refetch even without an event, in case one was missed.
const REFETCH_EVERY: Duration = Duration::from_secs(5);
/// Pause between two fetches, so that a stream of events does not keep the daemon busy.
const REFETCH_GAP: Duration = Duration::from_millis(200);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum Update {
    Event(Box<DaemonEvent>),
    Fetched(Box<Fetched>),
    FetchFailed(String),
    FullState(Box<StateNode>),
    Connection(Connection),
    ActionDone {
        action: Action,
        /// The message for the operator.
        result: std::result::Result<String, String>,
    },
}

/// The daemon calls the TUI makes.
pub trait OperatorApi: Send + Sync + 'static {
    fn dashboard(&self) -> impl Future<Output = Result<DashboardSnapshot>> + Send;
    fn alerts(&self, q: &AlertsQuery) -> impl Future<Output = Result<Vec<SemanticAlert>>> + Send;
    fn teams(&self) -> impl Future<Output = Result<Vec<TeamBlueprint>>> + Send;
    fn state(&self, id: &str) -> impl Future<Output = Result<StateNode>> + Send;
    fn handoff(
        &self,
        agent_id: &str,
        req: &ApiHandoffRequest,
    ) -> impl Future<Output = Result<HandoffOutcome>> + Send;
    fn compute(
        &self,
        agent_id: &str,
        req: &ApiComputeRequest,
    ) -> impl Future<Output = Result<HandoffOutcome>> + Send;
    fn promote(
        &self,
        req: &PromoteApiRequest,
    ) -> impl Future<Output = Result<PromoteResult>> + Send;
    fn gate_run(&self) -> impl Future<Output = Result<GateRunOutcome>> + Send;
    fn resolve(
        &self,
        approval_id: &str,
        req: &ResolveApprovalRequest,
    ) -> impl Future<Output = Result<ResolveApprovalResponse>> + Send;
}

/// The repository's daemon. A restarted `rlyd` has a new token and maybe a new port, so the
/// client is replaced from the lock file before each reconnect.
pub struct Daemon {
    repo_root: PathBuf,
    client: Mutex<DaemonHttpClient>,
}

impl Daemon {
    pub fn new(repo_root: PathBuf, client: DaemonHttpClient) -> Self {
        Self {
            repo_root,
            client: Mutex::new(client),
        }
    }

    pub fn client(&self) -> DaemonHttpClient {
        self.client
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn reload(&self) {
        // Without a lock file no daemon is running; the old address then fails to connect.
        if let Ok(lock) = read_operator_lock(&self.repo_root) {
            let mut client = self.client.lock().unwrap_or_else(PoisonError::into_inner);
            if *client.lock_info() != lock {
                *client = DaemonHttpClient::from_lock(lock);
            }
        }
    }
}

impl OperatorApi for Daemon {
    async fn dashboard(&self) -> Result<DashboardSnapshot> {
        self.client().dashboard().await
    }
    async fn alerts(&self, query: &AlertsQuery) -> Result<Vec<SemanticAlert>> {
        self.client().alerts(query).await
    }
    async fn teams(&self) -> Result<Vec<TeamBlueprint>> {
        self.client().teams_list().await
    }
    async fn state(&self, id: &str) -> Result<StateNode> {
        self.client().state(id).await
    }
    async fn handoff(&self, agent_id: &str, req: &ApiHandoffRequest) -> Result<HandoffOutcome> {
        self.client().handoff_agent(agent_id, req).await
    }
    async fn compute(&self, agent_id: &str, req: &ApiComputeRequest) -> Result<HandoffOutcome> {
        self.client().compute_agent(agent_id, req).await
    }
    async fn promote(&self, req: &PromoteApiRequest) -> Result<PromoteResult> {
        self.client().promote(req).await
    }
    async fn gate_run(&self) -> Result<GateRunOutcome> {
        self.client().gate_run().await
    }
    async fn resolve(
        &self,
        approval_id: &str,
        req: &ResolveApprovalRequest,
    ) -> Result<ResolveApprovalResponse> {
        self.client().resolve_approval(approval_id, req).await
    }
}

/// Fetches snapshots and what goes with them.
#[derive(Default)]
pub struct Fetcher {
    last_alert_id: Option<String>,
    team: Option<String>,
}

impl Fetcher {
    pub async fn fetch(&mut self, api: &impl OperatorApi) -> Result<Fetched> {
        let snapshot = api.dashboard().await?;
        // Alerts and thresholds are extras: without them the dashboard is still right.
        let query = AlertsQuery {
            agent_id: None,
            since_id: self.last_alert_id.clone(),
        };
        let alerts = api.alerts(&query).await.unwrap_or_default();
        if let Some(newest) = alerts.iter().map(|a| &a.id).max() {
            self.last_alert_id = Some(newest.clone());
        }
        let mut team = None;
        let active = &snapshot.status.active_team;
        if active.is_some() && *active != self.team {
            if let Ok(teams) = api.teams().await {
                team = teams
                    .into_iter()
                    .find(|t| Some(&t.team.name) == active.as_ref());
                self.team = active.clone();
            }
        }
        Ok(Fetched {
            snapshot,
            alerts,
            team,
        })
    }
}

/// Fetch whenever `wanted` is notified, and every few seconds anyway. `Notify` holds one permit,
/// so any number of requests during a fetch lead to exactly one more.
pub async fn keep_fetching(
    api: Arc<impl OperatorApi>,
    mut fetcher: Fetcher,
    wanted: Arc<Notify>,
    updates: Sender<Update>,
) {
    loop {
        // Timing out is the periodic refetch.
        let _ = tokio::time::timeout(REFETCH_EVERY, wanted.notified()).await;
        let update = match fetcher.fetch(api.as_ref()).await {
            Ok(fetched) => Update::Fetched(Box::new(fetched)),
            Err(err) => Update::FetchFailed(err.to_string()),
        };
        if updates.send(update).await.is_err() {
            return;
        }
        tokio::time::sleep(REFETCH_GAP).await;
    }
}

/// Follow the daemon's event stream and reconnect for as long as the UI listens.
pub async fn follow_events(daemon: Arc<Daemon>, wanted: Arc<Notify>, updates: Sender<Update>) {
    let mut connection = Connection::Connecting;
    loop {
        if let Ok(mut socket) = connect(&daemon).await {
            connection = Connection::Live;
            if updates.send(Update::Connection(connection)).await.is_err() {
                return;
            }
            // Whatever happened before the connection stood is only in the snapshot.
            wanted.notify_one();
            while let Some(Ok(message)) = socket.next().await {
                match message {
                    WsMessage::Text(text) => forward_event(&text, &wanted, &updates),
                    WsMessage::Close(_) => break,
                    _ => {}
                }
            }
        }
        connection = connection.lost();
        if updates.send(Update::Connection(connection)).await.is_err() {
            return;
        }
        tokio::time::sleep(connection.retry_delay()).await;
        daemon.reload();
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(daemon: &Daemon) -> Result<Socket> {
    let failed = |err: String| RlyError::Daemon(format!("event stream: {err}"));
    let client = daemon.client();
    let lock = client.lock_info();
    let mut request = lock
        .ws_url()
        .into_client_request()
        .map_err(|e| failed(e.to_string()))?;
    let token = HeaderValue::from_str(&format!("Bearer {}", lock.token))
        .map_err(|e| failed(e.to_string()))?;
    request.headers_mut().insert(AUTHORIZATION, token);
    let connecting = tokio_tungstenite::connect_async(request);
    match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(err)) => Err(failed(err.to_string())),
        Err(_) => Err(failed("timed out".to_string())),
    }
}

/// Hand an event to the UI. When the UI is behind (or away in `attach`) or the event is of a kind
/// this version does not know, the next snapshot has to make up for it.
fn forward_event(text: &str, wanted: &Notify, updates: &Sender<Update>) {
    let sent = serde_json::from_str(text)
        .is_ok_and(|event| updates.try_send(Update::Event(Box::new(event))).is_ok());
    if !sent {
        wanted.notify_one();
    }
}

/// Send a confirmed action to the daemon; the text tells the operator how it went.
pub async fn run_action(api: &impl OperatorApi, action: &Action) -> Result<String> {
    Ok(match action {
        Action::Handoff { agent_id } => {
            let outcome = api
                .handoff(
                    agent_id,
                    &ApiHandoffRequest {
                        pinned_objective: None,
                        summary: None,
                        ruled_out_paths: Vec::new(),
                        next_actions: Vec::new(),
                        trigger: Some(HandoffTrigger::UserRequested),
                        // The operator is the one who would approve it.
                        force: true,
                    },
                )
                .await?;
            format!(
                "Handed off {agent_id} at state {}",
                short_id(&outcome.anchored_state_node.id)
            )
        }
        Action::Compute { agent_id, compute } => {
            let outcome = api
                .compute(
                    agent_id,
                    &ApiComputeRequest {
                        cli: compute.cli.clone(),
                        model: compute.model.clone(),
                        effort: Some(compute.effort),
                        summary: None,
                        ruled_out_paths: Vec::new(),
                        next_actions: Vec::new(),
                        cli_binary_override: None,
                        force: true,
                        permission_mode: None,
                    },
                )
                .await?;
            let new = outcome.new_compute;
            format!(
                "{agent_id} now runs on {}/{} [{}]",
                new.cli, new.model, new.effort
            )
        }
        Action::Promote {
            workspace,
            target_branch,
        } => {
            let result = api
                .promote(&PromoteApiRequest {
                    workspace: workspace.as_ref().map(|(id, _)| id.clone()),
                    target_branch: Some(target_branch.clone()),
                    // `allow_config_change` stays off: that takes the command line.
                    ..PromoteApiRequest::default()
                })
                .await
                .map_err(explain_promote_refusal)?;
            format!(
                "Promoted {} state(s) to {} as commit {}",
                result.promoted_state_ids.len(),
                result.branch,
                short_sha(&result.commit_sha)
            )
        }
        Action::GateRun => {
            let outcome = api.gate_run().await?;
            let total = outcome.processed.len();
            let passed = outcome
                .processed
                .iter()
                .filter(|c| c.state.is_integrated())
                .count();
            match total {
                0 => "Gate run finished: nothing was queued".to_string(),
                _ => format!("Gate run finished: {passed} of {total} verified and integrated"),
            }
        }
        Action::Resolve {
            approval_id,
            agent_id,
            approve,
        } => {
            let request = ResolveApprovalRequest { approve: *approve };
            api.resolve(approval_id, &request).await?;
            let verdict = if *approve { "Approved" } else { "Rejected" };
            format!("{verdict} the request of {agent_id}")
        }
    })
}

/// Everything that has arrived so far, without waiting.
pub fn drain(updates: &mut Receiver<Update>) -> Vec<Update> {
    std::iter::from_fn(|| updates.try_recv().ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fixture::{alert, busy_snapshot, empty_snapshot, node};
    use rly_core::{ComputeEvent, ComputeProfile, EffortLevel, HandoffBrief, PendingApproval};
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{mpsc, Semaphore};

    /// Records every request; `gate` holds back dashboard answers.
    struct Stub {
        calls: Mutex<Vec<(String, Value)>>,
        dashboards: AtomicUsize,
        gate: Semaphore,
    }

    impl Stub {
        fn new(open_dashboards: usize) -> Self {
            Self {
                calls: Mutex::default(),
                dashboards: AtomicUsize::new(0),
                gate: Semaphore::new(open_dashboards),
            }
        }

        fn record(&self, call: impl Into<String>, body: Value) {
            self.calls.lock().unwrap().push((call.into(), body));
        }
    }

    fn outcome(compute: ComputeProfile) -> HandoffOutcome {
        HandoffOutcome {
            brief: HandoffBrief {
                id: "brief".to_string(),
                agent_id: "worker-a".to_string(),
                anchored_state_id: "s".to_string(),
                pinned_objective: "o".to_string(),
                verified_progress: Vec::new(),
                pinned_decisions: Vec::new(),
                ruled_out_paths: Vec::new(),
                next_actions: Vec::new(),
                token_count: 1,
            },
            anchored_state_node: node("01JANCHOR", "ws-a", &[]),
            previous_compute: ComputeProfile::default(),
            new_compute: compute.clone(),
            compute_event: ComputeEvent {
                id: "e".to_string(),
                agent_id: "worker-a".to_string(),
                workspace_id: "ws-a".to_string(),
                from_compute: ComputeProfile::default(),
                to_compute: compute,
                trigger: HandoffTrigger::UserRequested,
                handoff_id: None,
                state_node_id: "s".to_string(),
                timestamp_ms: 0,
            },
            respawned_pid: None,
            respawned_session_id: None,
        }
    }

    impl OperatorApi for Stub {
        async fn dashboard(&self) -> Result<DashboardSnapshot> {
            self.dashboards.fetch_add(1, Ordering::SeqCst);
            self.gate.acquire().await.unwrap().forget();
            Ok(empty_snapshot())
        }
        async fn alerts(&self, query: &AlertsQuery) -> Result<Vec<SemanticAlert>> {
            self.record("alerts", json!(query.since_id));
            Ok(vec![alert("01JALERT")])
        }
        async fn teams(&self) -> Result<Vec<TeamBlueprint>> {
            self.record("teams", Value::Null);
            Ok(Vec::new())
        }
        async fn state(&self, id: &str) -> Result<StateNode> {
            Ok(node(id, "ws-a", &[]))
        }
        async fn handoff(&self, id: &str, req: &ApiHandoffRequest) -> Result<HandoffOutcome> {
            self.record(format!("handoff {id}"), json!(req));
            Ok(outcome(ComputeProfile::default()))
        }
        async fn compute(&self, id: &str, req: &ApiComputeRequest) -> Result<HandoffOutcome> {
            self.record(format!("compute {id}"), json!(req));
            Ok(outcome(ComputeProfile {
                cli: req.cli.clone(),
                model: req.model.clone(),
                effort: req.effort.unwrap(),
            }))
        }
        async fn promote(&self, req: &PromoteApiRequest) -> Result<PromoteResult> {
            self.record("promote", json!(req));
            Err(RlyError::Daemon(
                "main moved; run `rly gate run` (promote_conflict)".to_string(),
            ))
        }
        async fn gate_run(&self) -> Result<GateRunOutcome> {
            self.record("gate_run", Value::Null);
            Ok(GateRunOutcome {
                processed: Vec::new(),
                shadow_main_tree_sha: "t".to_string(),
                not_run: Vec::new(),
            })
        }
        async fn resolve(
            &self,
            id: &str,
            req: &ResolveApprovalRequest,
        ) -> Result<ResolveApprovalResponse> {
            self.record(format!("resolve {id}"), json!(req));
            let approval: PendingApproval = busy_snapshot().status.pending_approvals.remove(0);
            Ok(ResolveApprovalResponse {
                approval,
                handoff: None,
            })
        }
    }

    async fn sent(action: Action) -> (String, Value, Result<String>) {
        let stub = Stub::new(0);
        let result = run_action(&stub, &action).await;
        let (call, body) = stub.calls.lock().unwrap().remove(0);
        (call, body, result)
    }

    #[tokio::test]
    async fn each_action_sends_its_request_and_reports_the_outcome() {
        let (call, body, result) = sent(Action::Handoff {
            agent_id: "worker-a".to_string(),
        })
        .await;
        assert_eq!(call, "handoff worker-a");
        assert_eq!(body["force"], true);
        assert_eq!(body["trigger"], "user_requested");
        assert_eq!(result.unwrap(), "Handed off worker-a at state 01JANCHOR");

        let (call, body, result) = sent(Action::Compute {
            agent_id: "worker-a".to_string(),
            compute: ComputeProfile {
                cli: "agy".to_string(),
                model: "gemini".to_string(),
                effort: EffortLevel::XHigh,
            },
        })
        .await;
        assert_eq!(call, "compute worker-a");
        assert_eq!(body["cli"], "agy");
        assert_eq!(body["effort"], "xhigh");
        assert_eq!(body["force"], true);
        assert_eq!(result.unwrap(), "worker-a now runs on agy/gemini [xhigh]");

        let (call, _, result) = sent(Action::GateRun).await;
        assert_eq!(call, "gate_run");
        assert!(result.unwrap().contains("nothing was queued"));

        let (call, body, result) = sent(Action::Resolve {
            approval_id: "01JAPP".to_string(),
            agent_id: "worker-b".to_string(),
            approve: false,
        })
        .await;
        assert_eq!(call, "resolve 01JAPP");
        assert_eq!(body, json!({ "approve": false }));
        assert_eq!(result.unwrap(), "Rejected the request of worker-b");
    }

    #[tokio::test]
    async fn promote_sends_the_branch_it_showed_and_keeps_the_daemons_error_text() {
        for (workspace, id) in [
            (None, Value::Null),
            (
                Some(("ws-a".to_string(), "tree-a".to_string())),
                json!("ws-a"),
            ),
        ] {
            let (call, body, result) = sent(Action::Promote {
                workspace,
                target_branch: "main".to_string(),
            })
            .await;
            assert_eq!(call, "promote");
            assert_eq!(body["workspace"], id);
            assert_eq!(body["target_branch"], "main");
            assert_eq!(body["allow_config_change"], false);
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("run `rly gate run` (promote_conflict)"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn a_burst_of_events_costs_one_more_fetch() {
        let stub = Arc::new(Stub::new(0));
        let wanted = Arc::new(Notify::new());
        let (tx, mut rx) = mpsc::channel(16);
        let task = tokio::spawn(keep_fetching(
            stub.clone(),
            Fetcher::default(),
            wanted.clone(),
            tx,
        ));
        wanted.notify_one();
        while stub.dashboards.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        // The first fetch hangs; the burst queues exactly one more behind it.
        for _ in 0..100 {
            wanted.notify_one();
        }
        assert_eq!(stub.dashboards.load(Ordering::SeqCst), 1);
        stub.gate.add_permits(10);
        for _ in 0..2 {
            assert!(matches!(rx.recv().await, Some(Update::Fetched(_))));
        }
        // Nothing asked for a third one, and the periodic refetch is seconds away.
        tokio::time::sleep(REFETCH_GAP * 3).await;
        assert_eq!(stub.dashboards.load(Ordering::SeqCst), 2);
        task.abort();
    }

    #[tokio::test]
    async fn the_fetcher_asks_only_for_new_alerts() {
        let stub = Stub::new(2);
        let mut fetcher = Fetcher::default();
        fetcher.fetch(&stub).await.unwrap();
        fetcher.fetch(&stub).await.unwrap();
        assert_eq!(
            *stub.calls.lock().unwrap(),
            [
                ("alerts".to_string(), Value::Null),
                ("alerts".to_string(), json!("01JALERT")),
            ]
        );
    }

    #[tokio::test]
    async fn events_the_ui_cannot_take_turn_into_a_refetch() {
        let (tx, mut rx) = mpsc::channel(1);
        let event = r#"{"event":"daemon_shutting_down","pid":7}"#;
        let refetch = |text: &str| {
            let wanted = Notify::new();
            forward_event(text, &wanted, &tx);
            let asked = futures_util::FutureExt::now_or_never(wanted.notified()).is_some();
            asked
        };
        assert!(!refetch(event));
        assert!(refetch(event), "the queue is full");
        assert_eq!(drain(&mut rx).len(), 1);
        assert!(refetch(r#"{"event":"from_the_future"}"#));
    }

    #[tokio::test]
    async fn the_event_stream_reconnects_to_a_restarted_daemon() {
        use tokio::net::TcpListener;
        let dir = tempfile::tempdir().unwrap();
        let lock_path = rly_core::daemon_lock_path(dir.path());
        std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let start = |token: &'static str| {
            let lock_path = lock_path.clone();
            let root = dir.path().to_path_buf();
            async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let operator_path = root.join(format!("operator-{token}.json"));
                let lock = rly_core::DaemonLockInfo {
                    pid: 1,
                    host: "127.0.0.1".to_string(),
                    port: listener.local_addr().unwrap().port(),
                    token: token.to_string(),
                    repo_root: root,
                    started_at_ms: 0,
                    version: "0".to_string(),
                    operator_lock: None,
                };
                std::fs::write(&operator_path, serde_json::to_string(&lock).unwrap()).unwrap();
                let agent_lock = rly_core::DaemonLockInfo {
                    token: "agent".to_string(),
                    operator_lock: Some(operator_path),
                    ..lock.clone()
                };
                std::fs::write(&lock_path, serde_json::to_string(&agent_lock).unwrap()).unwrap();
                (listener, lock)
            }
        };
        async fn accept(listener: &TcpListener, token: &str) -> impl Sized {
            let (stream, _) = listener.accept().await.unwrap();
            let expected = format!("Bearer {token}");
            #[allow(clippy::result_large_err)]
            let check = |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                assert_eq!(req.headers()[AUTHORIZATION], expected.as_str());
                Ok(resp)
            };
            tokio_tungstenite::accept_hdr_async(stream, check)
                .await
                .unwrap()
        }

        let (first, lock) = start("one").await;
        let daemon = Arc::new(Daemon::new(
            dir.path().to_path_buf(),
            DaemonHttpClient::from_lock(lock),
        ));
        let (tx, mut rx) = mpsc::channel(16);
        let task = tokio::spawn(follow_events(daemon, Arc::new(Notify::new()), tx));
        let socket = accept(&first, "one").await;
        let mut next = async || match rx.recv().await {
            Some(Update::Connection(connection)) => connection,
            other => panic!("{other:?}"),
        };
        assert_eq!(next().await, Connection::Live);

        let (second, _) = start("two").await;
        drop((socket, first));
        assert_eq!(next().await, Connection::Disconnected { attempt: 1 });
        let _socket = accept(&second, "two").await;
        assert_eq!(next().await, Connection::Live);
        task.abort();
    }
}
