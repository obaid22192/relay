//! Everything that talks to `rlyd`. Results reach the UI as `Update`s, never the other way round.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::StreamExt;
use rly_core::{
    now_ms, AlertsQuery, ApiComputeRequest, ApiHandoffRequest, ComputeProfile, DaemonEvent,
    DashboardSnapshot, GateRunOutcome, HandoffOutcome, HandoffTrigger, PromoteApiRequest,
    PromoteResult, ResolveApprovalRequest, ResolveApprovalResponse, Result, RlyError,
    RuntimeAgentInfo, SemanticAlert, StateNode, TeamBlueprint,
};
use rly_mcp::{read_operator_lock, DaemonHttpClient, RequestError};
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
    /// The event stream stands; its handshake began at this time.
    Connected {
        since_ms: u64,
    },
    /// It does not.
    Connection(Connection),
    ActionDone {
        action: Action,
        /// The message for the operator.
        result: std::result::Result<String, String>,
    },
}

/// The daemon's answer to a handoff or a compute switch.
type Handoff = std::result::Result<HandoffOutcome, RequestError>;

/// The daemon calls the TUI makes.
pub trait OperatorApi: Send + Sync + 'static {
    fn dashboard(&self) -> impl Future<Output = Result<DashboardSnapshot>> + Send;
    fn alerts(&self, q: &AlertsQuery) -> impl Future<Output = Result<Vec<SemanticAlert>>> + Send;
    fn teams(&self) -> impl Future<Output = Result<Vec<TeamBlueprint>>> + Send;
    fn state(&self, id: &str) -> impl Future<Output = Result<StateNode>> + Send;
    fn agent(&self, id: &str) -> impl Future<Output = Result<RuntimeAgentInfo>> + Send;
    fn handoff(
        &self,
        agent_id: &str,
        req: &ApiHandoffRequest,
    ) -> impl Future<Output = Handoff> + Send;
    fn compute(
        &self,
        agent_id: &str,
        req: &ApiComputeRequest,
    ) -> impl Future<Output = Handoff> + Send;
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
    async fn agent(&self, id: &str) -> Result<RuntimeAgentInfo> {
        self.client().get_agent(id).await
    }
    async fn handoff(&self, agent_id: &str, req: &ApiHandoffRequest) -> Handoff {
        self.client().request_handoff(agent_id, req).await
    }
    async fn compute(&self, agent_id: &str, req: &ApiComputeRequest) -> Handoff {
        self.client().request_compute(agent_id, req).await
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
        // The daemon subscribes this client at some moment of the handshake. What happened in it
        // may be on the stream or not; `Model` takes care of that.
        let since_ms = now_ms();
        if let Ok(mut socket) = connect(&daemon).await {
            connection = Connection::Live;
            if updates.send(Update::Connected { since_ms }).await.is_err() {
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

/// What is known of a handoff that was carried out.
struct HandedOff {
    state_id: Option<String>,
    compute: ComputeProfile,
}

/// Make the handoff `request` for `agent_id` and find out how it ends (`KNOWN-LIMITS.md` 9.8). The
/// daemon finishes a handoff whether or not anybody waits for the answer, so when none comes, what
/// became of the agent says it. An answer always counts as it is: the daemon also hands agents off
/// by itself, and a refused request must not take the credit for that. `wanted`: the compute the
/// agent must run on then.
async fn handed_off(
    api: &impl OperatorApi,
    agent_id: &str,
    wanted: Option<&ComputeProfile>,
    request: impl Future<Output = Handoff>,
) -> Result<HandedOff> {
    // Without a look at the agent before the request, a later one says nothing.
    let before = api.agent(agent_id).await.ok().map(|a| a.last_handoff_id);
    let err = match request.await {
        Ok(outcome) => {
            return Ok(HandedOff {
                state_id: Some(outcome.anchored_state_node.id),
                compute: outcome.new_compute,
            })
        }
        Err(RequestError::Refused(err)) => return Err(err),
        Err(RequestError::Unanswered(err)) => err,
    };
    let Some(before) = before else {
        return Err(err);
    };
    match api.agent(agent_id).await {
        Ok(agent)
            if agent.last_handoff_id.is_some()
                && agent.last_handoff_id != before
                && wanted.is_none_or(|wanted| agent.compute == *wanted) =>
        {
            Ok(HandedOff {
                state_id: agent.last_state_node_id,
                compute: agent.compute,
            })
        }
        _ => Err(err),
    }
}

/// Send a confirmed action to the daemon; the text tells the operator how it went.
pub async fn run_action(api: &impl OperatorApi, action: &Action) -> Result<String> {
    Ok(match action {
        Action::Handoff { agent_id } => {
            let request = ApiHandoffRequest {
                pinned_objective: None,
                summary: None,
                ruled_out_paths: Vec::new(),
                next_actions: Vec::new(),
                trigger: Some(HandoffTrigger::UserRequested),
                // The operator is the one who would approve it.
                force: true,
            };
            let sent = api.handoff(agent_id, &request);
            let done = handed_off(api, agent_id, None, sent).await?;
            match done.state_id {
                Some(id) => format!("Handed off {agent_id} at state {}", short_id(&id)),
                None => format!("Handed off {agent_id}"),
            }
        }
        Action::Compute { agent_id, compute } => {
            let request = ApiComputeRequest {
                cli: compute.cli.clone(),
                model: compute.model.clone(),
                effort: Some(compute.effort),
                summary: None,
                ruled_out_paths: Vec::new(),
                next_actions: Vec::new(),
                cli_binary_override: None,
                force: true,
                permission_mode: None,
            };
            let sent = api.compute(agent_id, &request);
            let new = handed_off(api, agent_id, Some(compute), sent)
                .await?
                .compute;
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
    use rly_core::{ComputeEvent, EffortLevel, HandoffBrief, PendingApproval};
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{mpsc, Semaphore};

    /// How the daemon answers a handoff or a compute switch.
    #[derive(Clone, Copy, PartialEq)]
    enum Answer {
        Done,
        /// Not at all: the connection is lost, or it takes too long.
        None,
        /// With an error.
        Error,
    }

    /// Records every request; `gate` holds back dashboard answers.
    struct Stub {
        answer: Answer,
        /// The agent after the request. Before it, and without this, it has an older handoff.
        handed_off: Option<RuntimeAgentInfo>,
        calls: Mutex<Vec<(String, Value)>>,
        dashboards: AtomicUsize,
        gate: Semaphore,
    }

    impl Stub {
        fn new(open_dashboards: usize) -> Self {
            Self {
                answer: Answer::Done,
                handed_off: None,
                calls: Mutex::default(),
                dashboards: AtomicUsize::new(0),
                gate: Semaphore::new(open_dashboards),
            }
        }

        fn handoff_answer(&self, compute: ComputeProfile) -> Handoff {
            let error = |text: &str| RlyError::Daemon(text.to_string());
            match self.answer {
                Answer::Done => Ok(outcome(compute)),
                Answer::None => Err(RequestError::Unanswered(error("no answer came"))),
                Answer::Error => Err(RequestError::Refused(error("the answer was an error"))),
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
        async fn agent(&self, id: &str) -> Result<RuntimeAgentInfo> {
            let asked = !self.calls.lock().unwrap().is_empty();
            if let Some(agent) = self.handed_off.as_ref().filter(|_| asked) {
                return Ok(agent.clone());
            }
            let mut agents = busy_snapshot().status.agents;
            let mut agent = agents.remove(0);
            agent.agent_id = id.to_string();
            agent.last_handoff_id = Some("older".to_string());
            Ok(agent)
        }
        async fn handoff(&self, id: &str, req: &ApiHandoffRequest) -> Handoff {
            self.record(format!("handoff {id}"), json!(req));
            self.handoff_answer(ComputeProfile::default())
        }
        async fn compute(&self, id: &str, req: &ApiComputeRequest) -> Handoff {
            self.record(format!("compute {id}"), json!(req));
            self.handoff_answer(ComputeProfile {
                cli: req.cli.clone(),
                model: req.model.clone(),
                effort: req.effort.unwrap(),
            })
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

    /// `KNOWN-LIMITS.md` 9.8: the daemon finishes a handoff whoever waits for it, so without an
    /// answer it counts what became of the agent. With one, the answer counts.
    #[tokio::test]
    async fn a_handoff_without_an_answer_is_known_by_what_became_of_the_agent() {
        let compute = ComputeProfile {
            cli: "agy".to_string(),
            model: "gemini".to_string(),
            effort: EffortLevel::High,
        };
        let mut agent = busy_snapshot().status.agents.remove(0);
        agent.last_handoff_id = Some("newer".to_string());
        agent.last_state_node_id = Some("01JANCHORED".to_string());
        agent.compute = compute.clone();
        let handoff = Action::Handoff {
            agent_id: "worker-a".to_string(),
        };
        let switch = Action::Compute {
            agent_id: "worker-a".to_string(),
            compute,
        };
        let run = async |answer: Answer, handed_off: &RuntimeAgentInfo, action: &Action| {
            let stub = Stub {
                answer,
                handed_off: Some(handed_off.clone()),
                ..Stub::new(0)
            };
            run_action(&stub, action).await
        };
        let said = run(Answer::None, &agent, &handoff).await.unwrap();
        assert_eq!(said, "Handed off worker-a at state 01JANCHORED");
        let said = run(Answer::None, &agent, &switch).await.unwrap();
        assert_eq!(said, "worker-a now runs on agy/gemini [high]");

        // The daemon refused, and handed the agent off by itself in between.
        for action in [&handoff, &switch] {
            let err = run(Answer::Error, &agent, action).await.unwrap_err();
            assert!(err.to_string().contains("the answer was an error"), "{err}");
        }

        // Without an answer: the agent is as before, or was handed off by somebody else.
        let mut other = agent.clone();
        other.compute.model = "another".to_string();
        let err = run(Answer::None, &other, &switch).await.unwrap_err();
        assert!(err.to_string().contains("no answer came"), "{err}");
        let mut same = agent.clone();
        same.last_handoff_id = Some("older".to_string());
        let err = run(Answer::None, &same, &handoff).await.unwrap_err();
        assert!(err.to_string().contains("no answer came"), "{err}");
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
            Some(Update::Connected { since_ms }) => {
                assert!(since_ms > 0);
                Connection::Live
            }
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
