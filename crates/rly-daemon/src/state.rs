use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use rly_core::{
    default_workspace_driver, list_team_blueprints, load_team_blueprint, new_ulid, now_ms,
    workspaces_dir, AdapterMode, AgentMessage, AgentRole, AgentStatus, AgentTelemetry,
    ApiComputeRequest, ApiHandoffRequest, ApprovalKind, BusSendRequest, Caller,
    CheckpointApiRequest, ComputeProfile, Confinement, ContextPolicy, DaemonEvent, DaemonLockInfo,
    DaemonStatusResponse, EffortLevel, ForkApiRequest, GateActivity, GateRunError, GateRunOutcome,
    GateStatus, GitPlumbing, GovernanceMode, HandoffOutcome, HandoffRequest, HandoffTrigger,
    PendingApproval, PromoteApiRequest, PromoteCompiler, PromoteRequest, PromoteResult,
    RelayConfig, ResolveApprovalResponse, Result, RewindApiRequest, RewindApiResponse, RlyError,
    RuntimeAgentInfo, SelfHealStatus, ShadowGate, SpawnAgentRequest, SpawnConfig, StateNode,
    StateStore, StreamEvent, TeamAgentSpec, TeamBlueprint, TeamControlRequest, TeamControlResponse,
    TeamUpRequest, TeamUpResponse, VerificationState, WorkspaceRecord, WorkspaceStatus,
    WorkspaceSyncRequest, WorkspaceSyncResponse, NODES_REF_PREFIX,
};
use rly_gate::{CheckoutRetry, ShadowGateEngine, SoftLeaseEngine, SHADOW_INDEX_ID};
use rly_runtime::{
    carry_extra_args, confinement_of, is_pid_alive, permission_mode_args, RuntimeManager, Successor,
};
use tokio::sync::{broadcast, watch, Mutex, Notify, RwLock};
use tracing::warn;

use crate::activity::ActivityLog;
use crate::approvals::{self, Lead};
use crate::bus;
use crate::leases::{self, lock, LeaseTracker};
use crate::selfheal::{self, OpenPrompt, RetryDelays};
use crate::telemetry::{self, SessionWindow, TelemetryMap};
use crate::tokens::AgentTokens;

/// `daemon_state` namespace: key = agent id, value = the permission mode of its blueprint entry.
const NS_PERMISSION_MODES: &str = "agent_permission_modes";

/// Deferred action attached to a `PendingApproval` so resolving with `approve = true`
/// executes the exact pending handoff, compute escalation, worker spawn, or fork.
#[derive(Debug, Clone)]
pub enum DeferredApprovalAction {
    Handoff {
        request: HandoffRequest,
        respawn: Respawn,
    },
    Spawn {
        request: SpawnAgentRequest,
        /// Whether an agent asked for it, not the operator.
        by_agent: bool,
    },
    Fork {
        request: ForkApiRequest,
    },
    /// Post a message that its sender may not pin by itself.
    Pin {
        request: BusSendRequest,
    },
}

impl DeferredApprovalAction {
    /// The approval that asks for this action.
    fn approval(&self, reason: String) -> PendingApproval {
        let (kind, agent_id, requested_compute, trigger) = match self {
            Self::Handoff { request, .. } => (
                match request.target_compute {
                    Some(_) => ApprovalKind::ComputeEscalation,
                    None => ApprovalKind::ContextHandoff,
                },
                &request.agent_id,
                request.target_compute.clone(),
                Some(request.trigger),
            ),
            Self::Spawn { request, .. } => (
                ApprovalKind::WorkerSpawn,
                &request.name,
                Some(approvals::spawn_compute(request)),
                None,
            ),
            Self::Fork { request } => (
                ApprovalKind::WorkerSpawn,
                &request.new_name,
                request.compute.clone(),
                None,
            ),
            Self::Pin { request } => {
                let sender = request.from_agent.clone().unwrap_or_default();
                return PendingApproval {
                    id: new_ulid(),
                    kind: ApprovalKind::DecisionPin,
                    agent_id: sender,
                    reason,
                    requested_compute: None,
                    trigger: None,
                    created_at_ms: now_ms(),
                    resolved: false,
                    approved: None,
                };
            }
        };
        PendingApproval {
            id: new_ulid(),
            kind,
            agent_id: agent_id.clone(),
            reason,
            requested_compute,
            trigger,
            created_at_ms: now_ms(),
            resolved: false,
            approved: None,
        }
    }
}

/// An approval, and what it is about.
#[derive(Debug)]
pub struct ApprovalEntry {
    pub approval: PendingApproval,
    /// `None` when it is resolved, and while it is being carried out.
    pub action: Option<DeferredApprovalAction>,
    /// The agent that asked, known by its token.
    pub asked_by: Option<String>,
    /// Which token that was (`AgentTokens::number`): a later agent of the same name has another.
    pub asked_with: Option<u64>,
}

/// How a handoff starts the agent's new process.
#[derive(Debug, Clone, Default)]
pub struct Respawn {
    pub cli_binary_override: Option<PathBuf>,
    /// `None`: those of the running process.
    pub extra_args: Option<Vec<String>>,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct AgentPolicyRecord {
    pub context_policy: Option<ContextPolicy>,
    pub pinned_objective: String,
    /// This and the next two are what the running process was started with. A handoff carries them
    /// over.
    pub cli_binary_override: Option<PathBuf>,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Of the agent's blueprint entry.
    pub permission_mode: Option<String>,
    pub dry_run: bool,
}

impl AgentPolicyRecord {
    pub fn respawn(&self) -> Respawn {
        Respawn {
            cli_binary_override: self.cli_binary_override.clone(),
            extra_args: None,
            dry_run: self.dry_run,
        }
    }

    /// `extra_args` for a process on `cli` in the place of the one on `from` that this is about. Its
    /// permission mode is `asked`, else that of the blueprint, else that of the running process. The
    /// latter two are dropped if `cli` does not know them, which gives fewer permissions, not more.
    pub(crate) fn args_on(
        &self,
        from: &str,
        cli: &str,
        asked: Option<&str>,
    ) -> Result<Vec<String>> {
        let mode = match (asked, &self.permission_mode) {
            (Some(asked), _) => Some(permission_mode_args(cli, asked)?),
            (None, Some(mode)) => permission_mode_args(cli, mode).ok(),
            (None, None) => None,
        };
        let mut args = carry_extra_args(&self.extra_args, from, cli);
        if let Some(mode) = mode {
            remove_option(&mut args, &mode[0]);
            args.extend(mode);
        }
        Ok(args)
    }
}

impl Default for AgentPolicyRecord {
    fn default() -> Self {
        Self {
            context_policy: None,
            pinned_objective: "Continue current workspace task".to_string(),
            cli_binary_override: None,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            permission_mode: None,
            dry_run: false,
        }
    }
}

/// Runtime backend abstraction allowing production to use `rly_runtime::RuntimeManager` directly
/// while unit tests can inject a deterministic in-process mock runtime.
#[derive(Clone)]
pub enum RuntimeBackend {
    Real(Arc<RuntimeManager>),
    #[cfg(test)]
    Mock(Arc<crate::tests::MockRuntime>),
}

impl RuntimeBackend {
    pub fn subscribe(&self) -> broadcast::Receiver<(String, StreamEvent)> {
        match self {
            RuntimeBackend::Real(mgr) => mgr.subscribe(),
            #[cfg(test)]
            RuntimeBackend::Mock(mock) => mock.subscribe(),
        }
    }

    pub async fn spawn_agent(
        &self,
        config: SpawnConfig,
        dry_run: bool,
    ) -> Result<RuntimeAgentInfo> {
        match self {
            RuntimeBackend::Real(mgr) => mgr.spawn_agent(config, dry_run).await,
            #[cfg(test)]
            RuntimeBackend::Mock(mock) => mock.spawn_agent(config, dry_run).await,
        }
    }

    pub async fn send_prompt(&self, agent_id: &str, prompt: &str) -> Result<()> {
        match self {
            RuntimeBackend::Real(mgr) => mgr.send_prompt(agent_id, prompt).await,
            #[cfg(test)]
            RuntimeBackend::Mock(mock) => mock.send_prompt(agent_id, prompt).await,
        }
    }

    pub async fn stop_agent(&self, agent_id: &str) -> Result<()> {
        match self {
            RuntimeBackend::Real(mgr) => mgr.stop_agent(agent_id).await,
            #[cfg(test)]
            RuntimeBackend::Mock(mock) => mock.stop_agent(agent_id).await,
        }
    }

    pub async fn stop_all(&self) -> Result<()> {
        match self {
            RuntimeBackend::Real(mgr) => mgr.stop_all().await,
            #[cfg(test)]
            RuntimeBackend::Mock(mock) => mock.stop_all().await,
        }
    }

    pub async fn get_agent(&self, agent_id: &str) -> Option<RuntimeAgentInfo> {
        match self {
            RuntimeBackend::Real(mgr) => mgr.get_agent(agent_id).await,
            #[cfg(test)]
            RuntimeBackend::Mock(mock) => mock.get_agent(agent_id).await,
        }
    }

    pub async fn list_agents(&self) -> Vec<RuntimeAgentInfo> {
        match self {
            RuntimeBackend::Real(mgr) => mgr.list_agents().await,
            #[cfg(test)]
            RuntimeBackend::Mock(mock) => mock.list_agents().await,
        }
    }

    pub async fn execute_handoff(
        &self,
        req: HandoffRequest,
        successor: Successor,
        dry_run: bool,
    ) -> Result<HandoffOutcome> {
        match self {
            RuntimeBackend::Real(mgr) => mgr.execute_handoff_as(req, successor, dry_run).await,
            #[cfg(test)]
            RuntimeBackend::Mock(mock) => mock.execute_handoff(req, successor).await,
        }
    }
}

/// Shows the gate as running until dropped, however the run ends.
pub struct RunningGate<'a> {
    activity: &'a std::sync::Mutex<GateActivity>,
}

impl Drop for RunningGate<'_> {
    fn drop(&mut self) {
        *lock(self.activity) = GateActivity::default();
    }
}

/// Shared daemon state owned by `rlyd` across HTTP, JSON-RPC, WebSocket, and background tasks.
pub struct DaemonState {
    pub repo_root: PathBuf,
    /// As in `.relay/daemon.json`: with the shared token.
    pub lock_info: DaemonLockInfo,
    /// As in the operator file: with the operator token.
    pub operator_lock: DaemonLockInfo,
    pub store: Arc<dyn StateStore>,
    pub git: Arc<dyn GitPlumbing>,
    pub config: RelayConfig,
    pub gate: Arc<ShadowGateEngine>,
    pub runtime: RuntimeBackend,
    pub events_tx: broadcast::Sender<DaemonEvent>,
    pub shutdown_tx: watch::Sender<bool>,
    pub active_team: RwLock<Option<String>>,
    pub governance_mode: RwLock<GovernanceMode>,
    pub telemetry: TelemetryMap,
    /// Context-window facts behind `telemetry`, keyed by agent id.
    pub session_windows: std::sync::Mutex<BTreeMap<String, SessionWindow>>,
    /// The context window that a CLI last reported for a model, by CLI and model. It does so only
    /// at the end of a turn, so that a new process would be measured by the default until then.
    pub reported_windows: std::sync::Mutex<BTreeMap<(String, String), u64>>,
    pub agent_policies: RwLock<BTreeMap<String, AgentPolicyRecord>>,
    pub approvals: RwLock<BTreeMap<String, ApprovalEntry>>,
    /// Agents that are being started or handed off. See `starting`.
    pub in_start: RwLock<HashSet<String>>,
    /// Names of the agents that agents are starting, from before `in_start` has them. See
    /// `place_for`.
    spawn_places: Mutex<Vec<Weak<str>>>,
    /// The agents' own tokens. Each is known while its agent is in `in_start` or running.
    pub(crate) tokens: AgentTokens,
    pub soft_leases: Arc<SoftLeaseEngine>,
    pub lease_tracker: LeaseTracker,
    /// What each agent did last.
    pub(crate) activity: ActivityLog,
    /// Requests an automatic Shadow Gate run (see `selfheal::spawn_gate_worker`).
    pub gate_trigger: Notify,
    /// Held for a whole gate run including its post-processing.
    pub gate_run_lock: Mutex<()>,
    gate_activity: std::sync::Mutex<GateActivity>,
    /// Of the last gate run, if it ended in an error.
    gate_error: std::sync::Mutex<Option<GateRunError>>,
    /// How long the gate worker waits after such a run. Changed by tests only.
    pub(crate) gate_retry: std::sync::Mutex<RetryDelays>,
    /// Closed-loop self-heal state keyed by workspace id. Change it through `selfheal` only, which
    /// also writes it to the store (same for `open_prompts`).
    pub self_heal: RwLock<BTreeMap<String, SelfHealStatus>>,
    /// Self-heal prompts still waiting for a fix, keyed by workspace id.
    pub open_prompts: RwLock<BTreeMap<String, OpenPrompt>>,
    /// Serializes snapshotting a workspace and recording the resulting node, and rewinds. The
    /// snapshot of a handoff is taken in the runtime, without it.
    checkpoint_lock: std::sync::Mutex<()>,
}

impl DaemonState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repo_root: PathBuf,
        lock_info: DaemonLockInfo,
        operator_lock: DaemonLockInfo,
        store: Arc<dyn StateStore>,
        git: Arc<dyn GitPlumbing>,
        config: RelayConfig,
        gate: Arc<ShadowGateEngine>,
        runtime: RuntimeBackend,
        shutdown_tx: watch::Sender<bool>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(1024);
        let soft_leases = Arc::new(SoftLeaseEngine::new(Arc::clone(&store)));
        Self {
            repo_root,
            lock_info,
            operator_lock,
            store,
            git,
            config,
            gate,
            runtime,
            events_tx,
            shutdown_tx,
            active_team: RwLock::new(None),
            governance_mode: RwLock::new(GovernanceMode::Autonomous),
            telemetry: TelemetryMap::default(),
            session_windows: std::sync::Mutex::new(BTreeMap::new()),
            reported_windows: std::sync::Mutex::new(BTreeMap::new()),
            agent_policies: RwLock::new(BTreeMap::new()),
            approvals: RwLock::new(BTreeMap::new()),
            in_start: RwLock::new(HashSet::new()),
            spawn_places: Mutex::new(Vec::new()),
            tokens: AgentTokens::default(),
            soft_leases,
            lease_tracker: LeaseTracker::default(),
            gate_trigger: Notify::new(),
            gate_run_lock: Mutex::new(()),
            gate_activity: std::sync::Mutex::new(GateActivity::default()),
            gate_error: std::sync::Mutex::new(None),
            gate_retry: std::sync::Mutex::new(RetryDelays::default()),
            activity: ActivityLog::default(),
            self_heal: RwLock::new(BTreeMap::new()),
            open_prompts: RwLock::new(BTreeMap::new()),
            checkpoint_lock: std::sync::Mutex::new(()),
        }
    }

    /// Run synchronous SQLite/Git/indexing work on the blocking pool.
    pub async fn blocking<T, F>(self: &Arc<Self>, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&DaemonState) -> Result<T> + Send + 'static,
    {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || work(&state))
            .await
            .map_err(|err| RlyError::Daemon(format!("background task failed: {err}")))?
    }

    pub fn broadcast(&self, event: DaemonEvent) {
        let _ = self.events_tx.send(event);
    }

    pub fn request_shutdown(&self) {
        self.broadcast(DaemonEvent::DaemonShuttingDown {
            pid: self.lock_info.pid,
        });
        let _ = self.shutdown_tx.send(true);
        // Kills a running verification; its candidate stays queued for the next start.
        self.gate.cancel();
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    /// Whether a start, a handoff or an approved action, which go on without their client, is running.
    pub async fn is_starting_agents(&self) -> bool {
        !self.in_start.read().await.is_empty()
            || self
                .approvals
                .read()
                .await
                .values()
                .any(|entry| !entry.approval.resolved && entry.action.is_none())
    }

    /// See `DaemonHandle::agent_token`.
    pub fn agent_token(&self, agent_id: &str) -> Option<String> {
        let token = self.tokens.get(agent_id)?;
        Some(token.expose().to_string())
    }

    /// The folder of the operator file, which agents are kept out of.
    fn operator_dir(&self) -> Option<PathBuf> {
        let file = self.lock_info.operator_lock.as_deref()?;
        file.parent().map(Path::to_path_buf)
    }

    /// Run `work`, which gives `agent_id` a new process, as the only one that does so. `None` when
    /// something else is at it. Call it in a task that is not dropped with a request.
    async fn starting<T: Send + 'static>(
        &self,
        agent_id: &str,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Option<Result<T>> {
        if !self.in_start.write().await.insert(agent_id.to_string()) {
            return None;
        }
        // Checked after the insert: from then on, a shutdown waits for this.
        let result = if self.is_shutting_down() {
            Err(RlyError::Daemon("rlyd is shutting down".to_string()))
        } else {
            // A task of its own, so that this one can still tidy up after a panic in it.
            detached("start", work).await
        };
        self.in_start.write().await.remove(agent_id);
        self.forget_if_ended(agent_id).await;
        Some(result)
    }

    /// Forget the token of an agent that has no process any more and is not getting one. A later
    /// agent of that name gets a new one.
    pub(crate) async fn forget_if_ended(&self, agent_id: &str) {
        // Held to the end: a start that begins only then issues its token after this.
        let in_start = self.in_start.read().await;
        if !in_start.contains(agent_id) && !self.is_agent_running(agent_id).await {
            self.tokens.forget(agent_id);
        }
    }

    pub fn gate_activity(&self) -> GateActivity {
        lock(&self.gate_activity).clone()
    }

    /// Announce a gate run over `state_ids`. Call it with `gate_run_lock` held.
    pub fn begin_gate_run(&self, state_ids: Vec<String>) -> RunningGate<'_> {
        let started_at_ms = now_ms();
        *lock(&self.gate_activity) = GateActivity {
            running: true,
            started_at_ms: Some(started_at_ms),
            state_ids: state_ids.clone(),
        };
        self.broadcast(DaemonEvent::GateRunStarted {
            state_ids,
            started_at_ms,
        });
        RunningGate {
            activity: &self.gate_activity,
        }
    }

    /// A gate run ended in `err` instead of verdicts: whatever is queued stays so.
    pub(crate) fn gate_run_failed(&self, err: &RlyError) {
        // Not an error of the gate, and the next daemon starts with the queue.
        if self.is_shutting_down() {
            return;
        }
        let queue = self.store.list_ready_queue().unwrap_or_default();
        let state_ids: Vec<String> = queue.into_iter().map(|node| node.id).collect();
        let error = err.to_string();
        let failed_at_ms = now_ms();
        {
            let mut last = lock(&self.gate_error);
            let next = last.as_ref().and_then(|e| e.next_attempt_at_ms);
            *last = Some(GateRunError {
                error: error.clone(),
                state_ids: state_ids.clone(),
                attempts: last.as_ref().map_or(0, |e| e.attempts) + 1,
                failed_at_ms,
                // For `rly gate run` between two automatic runs.
                next_attempt_at_ms: next.filter(|at| *at > failed_at_ms),
            });
        }
        // After it is on record, for clients that answer the event with a look at the status.
        self.broadcast(DaemonEvent::GateRunFailed { error, state_ids });
    }

    /// The gate worker runs the gate again after `delay`.
    pub(crate) fn gate_retries_in(&self, delay: Duration) {
        if let Some(error) = lock(&self.gate_error).as_mut() {
            error.next_attempt_at_ms = Some(now_ms() + delay.as_millis() as u64);
        }
    }

    pub(crate) fn gate_run_worked(&self) {
        *lock(&self.gate_error) = None;
    }

    pub(crate) fn last_gate_error(&self) -> Option<GateRunError> {
        lock(&self.gate_error).clone()
    }

    /// Why states in `queued` have no verdict, if the last gate run ended in an error. Those that
    /// have left the queue since (`rly gate run` without this daemon) are not in it.
    pub(crate) fn gate_run_error(&self, queued: &[StateNode]) -> Option<GateRunError> {
        let mut error = self.last_gate_error()?;
        if !error.state_ids.is_empty() {
            error
                .state_ids
                .retain(|id| queued.iter().any(|node| node.id == *id));
            if error.state_ids.is_empty() {
                return None;
            }
        }
        Some(error)
    }

    pub async fn status(&self) -> Result<DaemonStatusResponse> {
        let gate = self.gate_status().await?;
        Ok(self.status_with(gate).await)
    }

    /// `status` as `caller` may see it: an agent sees only the approvals it asked for itself.
    pub async fn status_for(&self, caller: &Caller) -> Result<DaemonStatusResponse> {
        let mut status = self.status().await?;
        if *caller != Caller::Operator {
            let approvals = self.approvals.read().await;
            status.pending_approvals.retain(|approval| {
                let entry = approvals.get(&approval.id);
                let asked_by = entry.and_then(|e| e.asked_by.as_ref());
                let asked_with = entry.and_then(|e| e.asked_with);
                asked_by.is_some_and(|agent_id| {
                    caller.is(agent_id)
                        && asked_with.is_some()
                        && asked_with == self.tokens.number(agent_id)
                })
            });
        }
        Ok(status)
    }

    /// `status` around gate lists that have been read already.
    pub async fn status_with(&self, gate: GateStatus) -> DaemonStatusResponse {
        let agents = self.runtime.list_agents().await;
        let telemetry: Vec<AgentTelemetry> =
            self.telemetry.read().await.values().cloned().collect();
        let pending_approvals: Vec<PendingApproval> = self
            .approvals
            .read()
            .await
            .values()
            .filter(|entry| !entry.approval.resolved)
            .map(|entry| entry.approval.clone())
            .collect();
        let active_team = self.active_team.read().await.clone();
        let governance_mode = *self.governance_mode.read().await;

        DaemonStatusResponse {
            pid: self.lock_info.pid,
            host: self.lock_info.host.clone(),
            port: self.lock_info.port,
            repo_root: self.repo_root.clone(),
            active_team,
            governance_mode,
            agents,
            telemetry,
            pending_approvals,
            gate,
        }
    }

    pub fn list_teams(&self) -> Result<Vec<TeamBlueprint>> {
        list_team_blueprints(&self.repo_root)
    }

    /// Detached from the caller: half a team must not be left when it goes away.
    pub async fn team_up(self: &Arc<Self>, req: TeamUpRequest) -> Result<TeamUpResponse> {
        let state = Arc::clone(self);
        detached("team up", async move { state.team_up_now(req).await }).await
    }

    async fn team_up_now(self: &Arc<Self>, req: TeamUpRequest) -> Result<TeamUpResponse> {
        let blueprint = load_team_blueprint(&self.repo_root, &req.team_name)?;
        // Before anything changes: one wrong entry must not leave half a team running.
        let permission_args = blueprint
            .agents
            .iter()
            .map(blueprint_permission_args)
            .collect::<Result<Vec<_>>>()?;
        for spec in &blueprint.agents {
            validate_workspace_name(&spec.name)?;
            self.check_case(spec.name.trim()).await?;
        }
        *self.active_team.write().await = Some(blueprint.team.name.clone());
        *self.governance_mode.write().await = blueprint.team.mode;

        let objective = req
            .initial_objective
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if blueprint.team.description.trim().is_empty() {
                    format!("Team {}", blueprint.team.name)
                } else {
                    blueprint.team.description.clone()
                }
            });

        let mut workspaces = Vec::with_capacity(blueprint.agents.len());
        let mut agents = Vec::with_capacity(blueprint.agents.len());

        for (spec, extra_args) in blueprint.agents.iter().zip(permission_args) {
            let compute = ComputeProfile {
                cli: spec.cli.clone(),
                model: spec.default_model.clone(),
                effort: spec.default_effort,
            };
            let cli_override = req.cli_binary_overrides.get(&spec.cli).cloned();
            let start = AgentStart {
                agent_id: spec.name.clone(),
                workspace: spec.name.clone(),
                role: spec.role,
                compute,
                mode: AdapterMode::StructuredStream,
                prompt: req.initial_objective.clone(),
                policy: AgentPolicyRecord {
                    context_policy: spec.context_policy.clone(),
                    pinned_objective: objective.clone(),
                    cli_binary_override: cli_override,
                    extra_args,
                    env: BTreeMap::new(),
                    permission_mode: spec.permission_mode.clone(),
                    dry_run: req.dry_run,
                },
            };
            let (ws, info) = self.start_agent(start).await?;
            workspaces.push(ws);
            agents.push(info);
        }

        Ok(TeamUpResponse {
            blueprint,
            workspaces,
            agents,
        })
    }

    /// Detached from the caller, whose request is dropped with its connection.
    pub async fn spawn_agent(self: &Arc<Self>, req: SpawnAgentRequest) -> Result<RuntimeAgentInfo> {
        let state = Arc::clone(self);
        detached("spawn", async move { state.spawn_agent_now(req).await }).await
    }

    async fn spawn_agent_now(self: &Arc<Self>, req: SpawnAgentRequest) -> Result<RuntimeAgentInfo> {
        let agent_name = req.name.trim();
        if agent_name.is_empty() {
            return Err(RlyError::InvalidArgument(
                "agent name cannot be empty".to_string(),
            ));
        }
        let ws_name = req
            .workspace_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(agent_name);
        // First, so that a name that is the folder of another workspace is refused as that.
        self.check_workspace_name(ws_name)?;
        self.check_case(agent_name).await?;
        let objective = req
            .prompt
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Task for agent {agent_name}"));

        let start = AgentStart {
            agent_id: agent_name.to_string(),
            workspace: ws_name.to_string(),
            role: req.role.unwrap_or(AgentRole::Worker),
            compute: approvals::spawn_compute(&req),
            mode: req.mode,
            prompt: req.prompt,
            policy: AgentPolicyRecord {
                context_policy: None,
                pinned_objective: objective,
                cli_binary_override: req.cli_binary_override,
                extra_args: req.extra_args,
                env: req.env,
                permission_mode: None,
                dry_run: req.dry_run,
            },
        };
        let (_, info) = self.start_agent(start).await?;
        Ok(info)
    }

    /// Every agent is started here, and gets its own token here.
    async fn start_agent(
        self: &Arc<Self>,
        start: AgentStart,
    ) -> Result<(WorkspaceRecord, RuntimeAgentInfo)> {
        let agent_id = start.agent_id.trim().to_string();
        let state = Arc::clone(self);
        let work = async move { state.start_agent_now(start).await };
        self.starting(&agent_id, work).await.unwrap_or_else(|| {
            Err(RlyError::InvalidArgument(format!(
                "agent `{agent_id}` is being started or handed off already"
            )))
        })
    }

    async fn start_agent_now(
        &self,
        start: AgentStart,
    ) -> Result<(WorkspaceRecord, RuntimeAgentInfo)> {
        let AgentStart {
            agent_id,
            workspace,
            role,
            compute,
            mode,
            prompt,
            policy,
        } = start;
        let ws = self.ensure_workspace(&workspace, &agent_id, role, &compute)?;
        let config = SpawnConfig {
            agent_id: agent_id.clone(),
            workspace_id: ws.id.clone(),
            workspace_path: ws.path.clone(),
            role,
            compute,
            mode,
            initial_prompt: prompt,
            append_system_prompt: self.render_pinned_decisions_prompt()?,
            mcp_config_path: None,
            settings_path: None,
            json_schema: None,
            resume_session_id: None,
            agy_mode: None,
            env: policy.env.clone(),
            cli_binary_override: policy.cli_binary_override.clone(),
            extra_args: policy.extra_args.clone(),
            // From here on, one that the name still has is that of a process to be replaced.
            agent_token: Some(self.tokens.issue(agent_id.trim())),
            operator_dir: self.operator_dir(),
        };
        let dry_run = policy.dry_run;
        self.save_permission_mode(&agent_id, policy.permission_mode.as_deref());
        self.agent_policies.write().await.insert(agent_id, policy);

        let info = self.runtime.spawn_agent(config, dry_run).await?;
        self.register_telemetry_from_info(&info).await;
        selfheal::deliver_missed(self, &info).await;
        Ok((ws, info))
    }

    /// Keep the permission mode that the blueprint gives `agent_id` for the next daemon, which
    /// may be asked to switch the agent to another CLI before anything starts it again.
    fn save_permission_mode(&self, agent_id: &str, mode: Option<&str>) {
        let saved = match mode {
            Some(mode) => serde_json::to_string(mode)
                .map_err(RlyError::from)
                .and_then(|json| {
                    self.store
                        .put_daemon_state(NS_PERMISSION_MODES, agent_id, &json)
                }),
            None => self
                .store
                .delete_daemon_state(NS_PERMISSION_MODES, Some(agent_id))
                .map(|_| ()),
        };
        // It costs a later switch the mode, which gives fewer permissions, not the start.
        if let Err(err) = saved {
            warn!(agent_id, error = %err, "failed to save the permission mode");
        }
    }

    /// Take over the permission modes of the agents of previous daemons. Must run before any agent
    /// starts.
    pub async fn restore_permission_modes(self: &Arc<Self>) -> Result<()> {
        let rows = self
            .blocking(|state| state.store.list_daemon_state(NS_PERMISSION_MODES))
            .await?;
        let mut policies = self.agent_policies.write().await;
        for (agent_id, json) in rows {
            match serde_json::from_str(&json) {
                Ok(mode) => policies.entry(agent_id).or_default().permission_mode = Some(mode),
                Err(err) => warn!(agent_id, error = %err, "unreadable permission mode"),
            }
        }
        Ok(())
    }

    pub async fn get_agent(&self, agent_id: &str) -> Result<RuntimeAgentInfo> {
        self.runtime
            .get_agent(agent_id)
            .await
            .ok_or_else(|| RlyError::AgentNotFound(agent_id.to_string()))
    }

    pub async fn list_agents(&self) -> Vec<RuntimeAgentInfo> {
        self.runtime.list_agents().await
    }

    pub async fn is_agent_running(&self, agent_id: &str) -> bool {
        let agent = self.runtime.get_agent(agent_id).await;
        agent.is_some_and(|agent| is_running(&agent))
    }

    /// Whether a new agent called `name` would take the place of a running one: the runtime stops
    /// the one that has the name. In another case it would still get the same folders on Windows.
    pub async fn is_name_running(&self, name: &str) -> bool {
        let name = name.trim().to_lowercase();
        let agents = self.runtime.list_agents().await;
        agents
            .iter()
            .any(|agent| is_running(agent) && agent.agent_id.to_lowercase() == name)
    }

    /// Refuses `name` when it is that of a running agent in another case (`KNOWN-LIMITS.md`
    /// 6.15 e). One of exactly that name is replaced, as before.
    async fn check_case(&self, name: &str) -> Result<()> {
        let lower = name.to_lowercase();
        let agents = self.runtime.list_agents().await;
        let other = agents.into_iter().find(|agent| {
            is_running(agent) && agent.agent_id != name && agent.agent_id.to_lowercase() == lower
        });
        let Some(RuntimeAgentInfo {
            agent_id: other, ..
        }) = other
        else {
            return Ok(());
        };
        Err(RlyError::InvalidArgument(format!(
            "an agent `{other}` is running, and `{name}` differs from it only in upper and lower \
             case: on Windows and macOS the two would share one folder under `.relay/runtime`, \
             token included. Stop `{other}` first, or choose another name"
        )))
    }

    pub async fn stop_agent(&self, agent_id: &str) -> Result<()> {
        let stopped = self.runtime.stop_agent(agent_id).await;
        self.forget_if_ended(agent_id).await;
        stopped?;
        if let Some(tel) = self.telemetry.write().await.get_mut(agent_id) {
            tel.status = AgentStatus::Stopped;
            tel.pid = None;
            tel.updated_at_ms = now_ms();
            self.broadcast(DaemonEvent::TelemetryUpdate {
                telemetry: tel.clone(),
            });
        }
        Ok(())
    }

    pub async fn send_prompt(&self, agent_id: &str, prompt: &str) -> Result<()> {
        self.runtime.send_prompt(agent_id, prompt).await
    }

    pub async fn handoff_agent(
        self: &Arc<Self>,
        caller: &Caller,
        agent_id: &str,
        req: ApiHandoffRequest,
    ) -> Result<HandoffOutcome> {
        let workspace_id = self.resolve_agent_workspace(agent_id).await?;
        let policy = self
            .agent_policies
            .read()
            .await
            .get(agent_id)
            .cloned()
            .unwrap_or_default();

        let trigger = req.trigger.unwrap_or(HandoffTrigger::UserRequested);
        let mode = *self.governance_mode.read().await;
        let mut reason = approvals::handoff_reason(mode, caller, trigger, &req);
        let texts = req.pinned_objective.iter().chain(&req.summary);
        let told = has_text(texts.chain(&req.next_actions).chain(&req.ruled_out_paths));
        let note = self.foreign_text_note(mode, caller, agent_id, told).await?;
        let pinned_objective = req
            .pinned_objective
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| policy.pinned_objective.clone());
        let respawn = policy.respawn();

        let handoff_req = HandoffRequest {
            agent_id: agent_id.to_string(),
            workspace_id,
            trigger,
            pinned_objective,
            summary: req.summary,
            ruled_out_paths: req.ruled_out_paths,
            next_actions: req.next_actions,
            target_compute: None,
        };

        let supervised = mode == GovernanceMode::Supervised && !req.force;
        if supervised || note.is_some() {
            reason.push_str(&note.unwrap_or_default());
            let request = handoff_req;
            let action = DeferredApprovalAction::Handoff { request, respawn };
            return Err(self.approval_required(caller, reason, action).await);
        }

        self.execute_handoff_now(handoff_req, respawn).await
    }

    pub async fn compute_switch_agent(
        self: &Arc<Self>,
        agent_id: &str,
        req: ApiComputeRequest,
    ) -> Result<HandoffOutcome> {
        self.compute_switch(&Caller::Operator, agent_id, req, None)
            .await
    }

    /// `lead`: the agent in whose name the switch is asked for, or `None` for an operator.
    async fn compute_switch(
        self: &Arc<Self>,
        caller: &Caller,
        agent_id: &str,
        req: ApiComputeRequest,
        lead: Option<Lead<'_>>,
    ) -> Result<HandoffOutcome> {
        let workspace_id = self.resolve_agent_workspace(agent_id).await?;
        let policy = self
            .agent_policies
            .read()
            .await
            .get(agent_id)
            .cloned()
            .unwrap_or_default();

        let running = self.runtime.get_agent(agent_id).await;
        let current = match &running {
            Some(agent) => Some(agent.compute.clone()),
            None => {
                let workspace = self.store.get_workspace(&workspace_id)?;
                workspace.map(|workspace| workspace.compute)
            }
        };
        let target_compute = ComputeProfile {
            cli: req.cli.clone(),
            model: req.model.clone(),
            // A switch that names none is not about the effort (`KNOWN-LIMITS.md` 6.20).
            effort: req
                .effort
                .or(current.as_ref().map(|compute| compute.effort))
                .unwrap_or(EffortLevel::High),
        };
        let from = current
            .as_ref()
            .map_or(target_compute.cli.as_str(), |compute| &compute.cli);
        let extra_args =
            policy.args_on(from, &target_compute.cli, req.permission_mode.as_deref())?;
        // The program of the running process is one of its CLI.
        let same_cli = from.eq_ignore_ascii_case(&target_compute.cli);
        let program = policy.cli_binary_override.filter(|_| same_cli);
        let respawn = Respawn {
            cli_binary_override: req.cli_binary_override.or(program),
            extra_args: Some(extra_args.clone()),
            dry_run: policy.dry_run,
        };

        let handoff_req = HandoffRequest {
            agent_id: agent_id.to_string(),
            workspace_id,
            trigger: HandoffTrigger::ComputeEscalation,
            pinned_objective: policy.pinned_objective.clone(),
            summary: req.summary,
            ruled_out_paths: req.ruled_out_paths,
            next_actions: req.next_actions,
            target_compute: Some(target_compute.clone()),
        };

        // The new process gets the mode and the environment of the running one.
        let adapter = running.map(|agent| agent.mode).unwrap_or_default();
        let mode = *self.governance_mode.read().await;
        let supervised = mode == GovernanceMode::Supervised && !req.force;
        let mut note = self
            .confinement_note(mode, caller, &target_compute.cli, adapter, &policy.env)
            .await?;
        if note.is_none() {
            let (summary, next) = (&handoff_req.summary, &handoff_req.next_actions);
            let texts = summary.iter().chain(next);
            let told = has_text(texts.chain(&handoff_req.ruled_out_paths));
            note = self.foreign_text_note(mode, caller, agent_id, told).await?;
        }
        if supervised || note.is_some() {
            let mut reason =
                approvals::compute_reason(lead, &handoff_req, &target_compute, &extra_args);
            reason.push_str(&note.unwrap_or_default());
            let request = handoff_req;
            let action = DeferredApprovalAction::Handoff { request, respawn };
            return Err(self.approval_required(caller, reason, action).await);
        }

        self.execute_handoff_now(handoff_req, respawn).await
    }

    /// Why the operator has to approve that agent `caller` starts a process on `cli`, although the
    /// team, in `team_mode`, is autonomous: the process would be less confined than the agent, which
    /// could do through it what it may not do itself. `None` if there is no such reason.
    async fn confinement_note(
        &self,
        team_mode: GovernanceMode,
        caller: &Caller,
        cli: &str,
        mode: AdapterMode,
        env: &BTreeMap<String, String>,
    ) -> Result<Option<String>> {
        let Some(caller) = caller.agent_id() else {
            return Ok(None);
        };
        if team_mode != GovernanceMode::Autonomous {
            return Ok(None);
        }
        let (own_cli, own) = self.agent_confinement(caller).await?;
        let less = confinement_of(&self.repo_root, cli, mode, env) < own;
        Ok(less.then(|| approvals::confinement_note(caller, &own_cli, cli)))
    }

    /// The same for a handoff of agent `agent_id`, which already is less confined than `caller`: it
    /// would do what `caller` tells its new process, if the request tells it anything (`told`).
    async fn foreign_text_note(
        &self,
        team_mode: GovernanceMode,
        caller: &Caller,
        agent_id: &str,
        told: bool,
    ) -> Result<Option<String>> {
        let other = caller.agent_id().filter(|caller| *caller != agent_id);
        let Some(caller) = other.filter(|_| told) else {
            return Ok(None);
        };
        if team_mode != GovernanceMode::Autonomous {
            return Ok(None);
        }
        let (own_cli, own) = self.agent_confinement(caller).await?;
        let (cli, confinement) = self.agent_confinement(agent_id).await?;
        let less = confinement < own;
        Ok(less.then(|| approvals::foreign_text_note(caller, &own_cli, agent_id, &cli)))
    }

    /// The place of agent `name`, which `caller` wants to start: hold it until that agent runs. The
    /// error is why the operator has to approve the spawn, whatever the team mode: as many agents
    /// run or are being started as agents may start by themselves (`[team] max_agents`,
    /// `KNOWN-LIMITS.md` 6.11 e). There is always a place without a limit, and for the operator.
    async fn place_for(
        &self,
        caller: &Caller,
        name: &str,
    ) -> std::result::Result<Arc<str>, String> {
        let place: Arc<str> = name.trim().into();
        let limit = self.config.team.max_agents;
        if limit == 0 || caller.agent_id().is_none() {
            return Ok(place);
        }
        // Held to the end: of two requests at the same time, the later one counts the earlier.
        let mut places = self.spawn_places.lock().await;
        places.retain(|place| place.strong_count() > 0);
        let held = places.iter().filter_map(Weak::upgrade);
        let mut agents: HashSet<String> = held.map(|place| place.to_string()).collect();
        // Before the running ones: an agent is in at least one of the two while it starts.
        agents.extend(self.in_start.read().await.iter().cloned());
        let running = self.runtime.list_agents().await;
        agents.extend(running.into_iter().filter(is_running).map(|a| a.agent_id));
        if agents.len() >= limit as usize {
            return Err(approvals::crowd_note(agents.len(), limit));
        }
        places.push(Arc::downgrade(&place));
        Ok(place)
    }

    /// Post `req` for `caller`, whose name on it has been checked (`auth::check_bus_sender`).
    ///
    /// A pinned message is put before every agent as a decision it must obey, so through one a
    /// confined agent could direct an unconfined one, and a worker the whole team
    /// (`KNOWN-LIMITS.md` 6.11 c). The operator pins, and so does a Lead that is not confined. The
    /// pin of any other agent waits for the operator, in every team mode, and nothing is posted
    /// before the operator approves it.
    pub async fn send_on_bus(&self, caller: &Caller, req: BusSendRequest) -> Result<AgentMessage> {
        if bus::is_pin(&req) {
            if let Some(agent_id) = caller.agent_id() {
                if let Some(why) = self.why_not_pin(agent_id).await {
                    approvals::check_pin_length(&req)?;
                    let reason = approvals::pin_reason(agent_id, why, &req);
                    let action = DeferredApprovalAction::Pin { request: req };
                    return Err(self.approval_required(caller, reason, action).await);
                }
            }
        }
        bus::post_message(self, req)
    }

    /// Why agent `agent_id` may not pin a message by itself, in words that end the sentence "so
    /// ...". `None` for a Lead that is not confined.
    async fn why_not_pin(&self, agent_id: &str) -> Option<&'static str> {
        const NOT_A_LEAD: &str = "only you and a Lead pin without asking";
        let Ok((_, confinement)) = self.agent_confinement(agent_id).await else {
            return Some(NOT_A_LEAD);
        };
        let role = self
            .runtime
            .get_agent(agent_id)
            .await
            .map(|agent| agent.role);
        if confinement == Confinement::Confined {
            Some("an agent that Relay confines to its workspace does not pin without asking")
        } else if role != Some(AgentRole::Lead) {
            Some(NOT_A_LEAD)
        } else {
            None
        }
    }

    /// The CLI that `agent_id` runs on, and how confined it is there.
    async fn agent_confinement(&self, agent_id: &str) -> Result<(String, Confinement)> {
        let agent = self.get_agent(agent_id).await?;
        let policies = self.agent_policies.read().await;
        let no_env = BTreeMap::new();
        let env = policies.get(agent_id).map_or(&no_env, |policy| &policy.env);
        let confinement = confinement_of(&self.repo_root, &agent.compute.cli, agent.mode, env);
        Ok((agent.compute.cli, confinement))
    }

    /// Execute a `Checkpoint -> HandoffBrief -> Respawn` transition through `RuntimeBackend`,
    /// update live telemetry, and broadcast `HandoffCompleted` + `TelemetryUpdate`.
    pub async fn execute_handoff_now(
        self: &Arc<Self>,
        req: HandoffRequest,
        respawn: Respawn,
    ) -> Result<HandoffOutcome> {
        let agent_id = req.agent_id.clone();
        self.handoff_unless_running(req, respawn)
            .await?
            .ok_or_else(|| {
                RlyError::Handoff(format!("agent `{agent_id}` is already being handed off"))
            })
    }

    /// `None` when the agent is being started or handed off already.
    ///
    /// Detached from the caller, which may be the very agent (through its MCP bridge) that the
    /// handoff stops.
    pub(crate) async fn handoff_unless_running(
        self: &Arc<Self>,
        req: HandoffRequest,
        respawn: Respawn,
    ) -> Result<Option<HandoffOutcome>> {
        let state = Arc::clone(self);
        detached("handoff", async move {
            let agent_id = req.agent_id.clone();
            let run = Arc::clone(&state);
            let work = async move {
                let agent_id = req.agent_id.clone();
                let status_before = run.telemetry.write().await.get_mut(&agent_id).map(|tel| {
                    tel.updated_at_ms = now_ms();
                    std::mem::replace(&mut tel.status, AgentStatus::HandingOff)
                });
                // As in `starting`: a panic must not leave the status as it is now.
                let inner = Arc::clone(&run);
                let result = detached(
                    "handoff",
                    async move { inner.run_handoff(req, respawn).await },
                )
                .await;
                if result.is_err() {
                    run.end_failed_handoff(&agent_id, status_before).await;
                }
                result
            };
            state.starting(&agent_id, work).await.transpose()
        })
        .await
    }

    async fn run_handoff(&self, req: HandoffRequest, respawn: Respawn) -> Result<HandoffOutcome> {
        let agent_id = req.agent_id.clone();
        let workspace_id = req.workspace_id.clone();
        let trigger = req.trigger;

        let successor = Successor {
            cli_binary_override: respawn.cli_binary_override,
            extra_args: respawn.extra_args,
            agent_token: Some(self.tokens.keep_or_issue(&agent_id)),
            operator_dir: self.operator_dir(),
        };
        let handoff = self
            .runtime
            .execute_handoff(req, successor.clone(), respawn.dry_run);
        let outcome = handoff.await?;
        if let Some(extra_args) = successor.extra_args {
            let mut policies = self.agent_policies.write().await;
            let policy = policies.entry(agent_id.clone()).or_default();
            policy.extra_args = extra_args;
            policy.cli_binary_override = successor.cli_binary_override;
        }

        let updated_tel = {
            let mut map = self.telemetry.write().await;
            let entry = map.entry(agent_id.clone()).or_insert_with(|| {
                self.new_telemetry(&agent_id, workspace_id.clone(), outcome.new_compute.clone())
            });
            entry.compute = outcome.new_compute.clone();
            entry.status = AgentStatus::Running;
            entry.pid = outcome.respawned_pid;
            entry.session_id = outcome.respawned_session_id.clone();
            entry.consecutive_gate_failures = 0;
            entry.handoff_count = entry.handoff_count.saturating_add(1);
            entry.updated_at_ms = now_ms();
            telemetry::begin_session(self, entry, outcome.respawned_pid, Some(trigger));
            entry.clone()
        };

        self.broadcast(DaemonEvent::StateNodeCreated {
            node: outcome.anchored_state_node.clone(),
        });
        self.broadcast_workspace(&workspace_id);
        self.broadcast(DaemonEvent::HandoffCompleted {
            outcome: Box::new(outcome.clone()),
        });
        self.broadcast(DaemonEvent::TelemetryUpdate {
            telemetry: updated_tel,
        });
        selfheal::redeliver_after_handoff(self, &agent_id).await;

        Ok(outcome)
    }

    /// Show what a failed handoff left behind: the old process, or none.
    async fn end_failed_handoff(&self, agent_id: &str, status_before: Option<AgentStatus>) {
        let left = self.runtime.get_agent(agent_id).await;
        let pid = left.as_ref().and_then(|agent| agent.pid);
        let mut telemetry = self.telemetry.write().await;
        let Some(tel) = telemetry.get_mut(agent_id) else {
            return;
        };
        tel.status = match (left, status_before) {
            (Some(_), Some(before)) if pid == tel.pid => before,
            (Some(agent), _) => agent.status,
            (None, _) => AgentStatus::Stopped,
        };
        tel.pid = pid;
        tel.updated_at_ms = now_ms();
        self.broadcast(DaemonEvent::TelemetryUpdate {
            telemetry: tel.clone(),
        });
    }

    /// `asked_by`: the agent that asked for it, unless it was the operator or Relay itself.
    pub async fn create_pending_approval(
        &self,
        asked_by: Option<&str>,
        reason: String,
        action: DeferredApprovalAction,
    ) -> PendingApproval {
        let approval = action.approval(reason);
        let entry = ApprovalEntry {
            approval: approval.clone(),
            action: Some(action),
            asked_by: asked_by.map(str::to_string),
            asked_with: asked_by.and_then(|agent_id| self.tokens.number(agent_id)),
        };
        self.approvals
            .write()
            .await
            .insert(approval.id.clone(), entry);
        self.broadcast(DaemonEvent::ApprovalRequired {
            approval: approval.clone(),
        });
        approval
    }

    /// The answer to a request of `caller` that now waits for the operator.
    async fn approval_required(
        &self,
        caller: &Caller,
        reason: String,
        action: DeferredApprovalAction,
    ) -> RlyError {
        let approval = self
            .create_pending_approval(caller.agent_id(), reason, action)
            .await;
        RlyError::ApprovalRequired {
            approval_id: approval.id,
            reason: approval.reason,
        }
    }

    /// Oldest first: they are kept by id, and `new_ulid` only counts up.
    pub async fn list_approvals(&self) -> Vec<PendingApproval> {
        self.approvals
            .read()
            .await
            .values()
            .map(|entry| entry.approval.clone())
            .collect()
    }

    /// Answer an approval, and carry out its action when it is approved. An action that fails
    /// leaves the approval pending, with the error in its reason, to be tried again or rejected.
    pub async fn resolve_approval(
        self: &Arc<Self>,
        approval_id: &str,
        approve: bool,
    ) -> Result<ResolveApprovalResponse> {
        let (state, approval_id) = (Arc::clone(self), approval_id.to_string());
        detached("approval", async move {
            state.carry_out_approval(&approval_id, approve).await
        })
        .await
    }

    async fn carry_out_approval(
        self: &Arc<Self>,
        approval_id: &str,
        approve: bool,
    ) -> Result<ResolveApprovalResponse> {
        let action = {
            let mut guard = self.approvals.write().await;
            let entry = guard.get_mut(approval_id).ok_or_else(|| {
                RlyError::InvalidArgument(format!("approval `{approval_id}` not found"))
            })?;
            if entry.approval.resolved {
                return Err(RlyError::InvalidArgument(format!(
                    "approval `{approval_id}` is already resolved"
                )));
            }
            entry.action.take().ok_or_else(|| {
                RlyError::InvalidArgument(format!(
                    "approval `{approval_id}` is already being carried out"
                ))
            })?
        };

        let mut handoff = None;
        if approve {
            let done = match action.clone() {
                // As in `starting`: a shutdown waits for what has got past this.
                _ if self.is_shutting_down() => {
                    Err(RlyError::Daemon("rlyd is shutting down".to_string()))
                }
                DeferredApprovalAction::Handoff { request, respawn } => {
                    self.execute_handoff_now(request, respawn).await.map(Some)
                }
                // The text of the approval does not say that it would stop one, and no agent forks a
                // workspace for another one (`auth::check_fork`).
                DeferredApprovalAction::Spawn {
                    request: SpawnAgentRequest { name, .. },
                    by_agent: true,
                }
                | DeferredApprovalAction::Fork {
                    request: ForkApiRequest { new_name: name, .. },
                } if self.is_name_running(&name).await => Err(RlyError::InvalidArgument(format!(
                    "an agent `{}` is running by now",
                    name.trim()
                ))),
                DeferredApprovalAction::Spawn { request, .. } => {
                    self.spawn_agent_now(request).await.map(|_| None)
                }
                DeferredApprovalAction::Fork { request } => self.fork(request).map(|_| None),
                DeferredApprovalAction::Pin { request } => {
                    bus::post_message(self, request).map(|_| None)
                }
            };
            match done {
                Ok(outcome) => handoff = outcome,
                Err(err) => {
                    self.reopen_approval(approval_id, action, &err).await;
                    return Err(err);
                }
            }
        }

        let approval = {
            let mut guard = self.approvals.write().await;
            let entry = guard
                .get_mut(approval_id)
                .expect("approvals are never removed");
            let approval = &mut entry.approval;
            approval.resolved = true;
            approval.approved = Some(approve);
            approval.clone()
        };
        self.broadcast(DaemonEvent::ApprovalResolved {
            approval: approval.clone(),
        });
        Ok(ResolveApprovalResponse { approval, handoff })
    }

    /// Make an approval whose action failed answerable again.
    async fn reopen_approval(
        &self,
        approval_id: &str,
        action: DeferredApprovalAction,
        err: &RlyError,
    ) {
        warn!(approval_id, error = %err, "an approved action failed");
        let mut guard = self.approvals.write().await;
        let Some(entry) = guard.get_mut(approval_id) else {
            return;
        };
        let approval = &mut entry.approval;
        let note = approvals::failure_note(err);
        if !approval.reason.ends_with(&note) {
            approval.reason.push_str(&note);
        }
        entry.action = Some(action);
        self.broadcast(DaemonEvent::ApprovalRequired {
            approval: entry.approval.clone(),
        });
    }

    pub fn checkpoint(&self, req: CheckpointApiRequest) -> Result<StateNode> {
        let _serial = self.lock_checkpoints();
        let ws = self.checkpoint_workspace(&req)?;
        let state_id = new_ulid();
        let git_tree_sha = self.git.checkpoint_tree(&ws.id, &ws.path, &state_id)?;
        self.say_what_was_left_out(&ws, &state_id, req.agent_id.as_deref());
        self.record_checkpoint(ws, state_id, git_tree_sha, req)
    }

    /// Tell the agent that made the checkpoint `state_id` of `ws` (`made_by`, else the one of the
    /// workspace), on its direct channel, what the snapshot leaves out (`KNOWN-LIMITS.md` 6.14):
    /// its work is verified without those files.
    fn say_what_was_left_out(&self, ws: &WorkspaceRecord, state_id: &str, made_by: Option<&str>) {
        let left_out = self.git.checkpoint_left_out(&ws.id);
        if left_out.is_empty() {
            return;
        }
        let body = format!(
            "[checkpoint] The checkpoint {state_id} of workspace `{}` leaves out what is not the \
             workspace's own:\n- {}",
            ws.name,
            left_out.join("\n- ")
        );
        let request = BusSendRequest {
            channel: selfheal::direct_channel(made_by.unwrap_or(&ws.agent_id)),
            body,
            from_agent: Some(selfheal::SELF_HEAL_AGENT.to_string()),
            // Self-heal would take it for its own message about a rejection of that state.
            state_node_id: None,
            pinned: false,
        };
        if let Err(err) = bus::post_message(self, request) {
            warn!(workspace = %ws.name, error = %err, "cannot say what a checkpoint left out");
        }
    }

    /// `checkpoint`, unless there is nothing new to verify since `failed_state_id` was rejected:
    /// the workspace tree is unchanged, or a newer ready checkpoint already exists.
    pub fn checkpoint_fix(
        &self,
        req: CheckpointApiRequest,
        failed_state_id: &str,
    ) -> Result<Option<StateNode>> {
        let _serial = self.lock_checkpoints();
        let ws = self.checkpoint_workspace(&req)?;
        let failed = self
            .store
            .get_state_node(failed_state_id)?
            .ok_or_else(|| RlyError::StateNodeNotFound(failed_state_id.to_string()))?;
        if self.has_ready_checkpoint_after(&ws.id, &failed.id)? {
            return Ok(None);
        }

        let state_id = new_ulid();
        let git_tree_sha = self.git.checkpoint_tree(&ws.id, &ws.path, &state_id)?;
        self.say_what_was_left_out(&ws, &state_id, req.agent_id.as_deref());
        if git_tree_sha == failed.git_tree_sha {
            self.git
                .delete_ref(&format!("{NODES_REF_PREFIX}{state_id}"))?;
            return Ok(None);
        }
        self.record_checkpoint(ws, state_id, git_tree_sha, req)
            .map(Some)
    }

    /// Whether `workspace_id` has a `ready_for_gate` checkpoint recorded after `state_id`.
    pub fn has_ready_checkpoint_after(&self, workspace_id: &str, state_id: &str) -> Result<bool> {
        // Listed oldest first.
        let nodes = self.store.list_state_nodes(Some(workspace_id))?;
        Ok(nodes
            .iter()
            .skip_while(|node| node.id != state_id)
            .skip(1)
            .any(|node| node.ready_for_gate))
    }

    pub(crate) fn lock_checkpoints(&self) -> std::sync::MutexGuard<'_, ()> {
        self.checkpoint_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn checkpoint_workspace(&self, req: &CheckpointApiRequest) -> Result<WorkspaceRecord> {
        self.store
            .get_workspace(&req.workspace)?
            .ok_or_else(|| RlyError::WorkspaceNotFound(req.workspace.clone()))
    }

    fn record_checkpoint(
        &self,
        ws: WorkspaceRecord,
        state_id: String,
        git_tree_sha: String,
        req: CheckpointApiRequest,
    ) -> Result<StateNode> {
        let verification = if req.ready_for_gate {
            VerificationState::Queued
        } else {
            VerificationState::Unverified
        };

        let node = StateNode {
            id: state_id,
            git_tree_sha,
            // The store takes the head as it is then: the snapshot may have waited for the one of
            // a handoff, whose state is recorded by now (`KNOWN-LIMITS.md` 7.5).
            parents: Vec::new(),
            workspace_id: ws.id.clone(),
            agent_id: req.agent_id.unwrap_or(ws.agent_id),
            role: ws.role,
            compute: req.compute.unwrap_or(ws.compute),
            timestamp_ms: now_ms(),
            intent: req.summary,
            handoff_id: None,
            ready_for_gate: req.ready_for_gate,
            touched_symbols: Vec::new(),
            verification,
        };

        let node = self.store.append_state_node(&node)?;
        self.broadcast(DaemonEvent::StateNodeCreated { node: node.clone() });
        if node.ready_for_gate && self.config.gate.auto_run {
            self.gate_trigger.notify_one();
        }
        Ok(node)
    }

    pub fn rewind(&self, req: RewindApiRequest) -> Result<RewindApiResponse> {
        // It writes the head too: a checkpoint in between would get the head from before the
        // rewind as its parent.
        let _serial = self.lock_checkpoints();
        let ws = self
            .store
            .get_workspace(&req.workspace)?
            .ok_or_else(|| RlyError::WorkspaceNotFound(req.workspace.clone()))?;
        let node = self
            .store
            .get_state_node(&req.state_id)?
            .ok_or_else(|| RlyError::StateNodeNotFound(req.state_id.clone()))?;

        // The head has a part in what the files are measured against.
        leases::while_base_moves(self, &ws.id, || {
            self.git.rewind_tree(&ws.id, &ws.path, &node.git_tree_sha)?;
            self.store.update_workspace_head(&ws.id, Some(&node.id))
        })?;
        // The rewind is done either way: a link that cannot be made is not a reason to say no.
        if let Err(err) = rly_core::relink_dependencies(&self.repo_root, &ws.path, &self.config) {
            warn!(workspace = %ws.name, error = %err, "cannot link dependencies after a rewind");
        }
        self.broadcast_workspace(&ws.id);

        Ok(RewindApiResponse {
            workspace_id: ws.id,
            workspace_name: ws.name,
            target_state_id: node.id,
            target_tree_sha: node.git_tree_sha,
        })
    }

    /// `rly ws sync`: bring the commits of a branch into a workspace, also while its agent runs. An
    /// agent that did not ask for it itself is told on its direct channel, because its files change
    /// under it.
    pub async fn sync_workspace(
        self: &Arc<Self>,
        caller: &Caller,
        req: WorkspaceSyncRequest,
    ) -> Result<WorkspaceSyncResponse> {
        let agents = self.runtime.list_agents().await;
        let caller = caller.clone();
        self.blocking(move |state| {
            let _serial = state.lock_checkpoints();
            let synced = leases::while_base_moves(state, &req.workspace, || {
                rly_gate::sync_workspace(
                    state.store.as_ref(),
                    state.git.as_ref(),
                    &state.config,
                    &req,
                )
            })?;
            if let Some(state_id) = &synced.state_id {
                state.announce_sync(&caller, &agents, &synced, state_id);
            }
            Ok(synced)
        })
        .await
    }

    /// The sync is done either way: nothing that fails here is a reason to call it failed.
    fn announce_sync(
        &self,
        caller: &Caller,
        agents: &[RuntimeAgentInfo],
        synced: &WorkspaceSyncResponse,
        state_id: &str,
    ) {
        match self.store.get_state_node(state_id) {
            Ok(Some(node)) => self.broadcast(DaemonEvent::StateNodeCreated { node }),
            Ok(None) => {}
            Err(err) => warn!(state_id, error = %err, "cannot announce the state of a sync"),
        }
        self.broadcast_workspace(&synced.workspace_id);
        let ws = match self.store.get_workspace(&synced.workspace_id) {
            Ok(Some(ws)) => ws,
            Ok(None) => return,
            Err(err) => {
                warn!(workspace = %synced.workspace_name, error = %err, "cannot tell of a sync");
                return;
            }
        };
        if let Err(err) = rly_core::relink_dependencies(&self.repo_root, &ws.path, &self.config) {
            warn!(workspace = %ws.name, error = %err, "cannot link dependencies after a sync");
        }
        self.say_what_was_left_out(&ws, state_id, None);

        let mut working: Vec<&str> = agents
            .iter()
            .filter(|agent| agent.workspace_id == ws.id)
            .map(|agent| agent.agent_id.as_str())
            .collect();
        if working.is_empty() {
            working.push(&ws.agent_id);
        }
        working.retain(|agent| caller.agent_id() != Some(*agent));
        selfheal::say_synced(self, caller, &working, synced, state_id);
    }

    /// `fork`, or in an autonomous team an approval for it, if an agent wants the workspace for a CLI
    /// that would be less confined than it is itself.
    pub async fn fork_by(&self, caller: &Caller, req: ForkApiRequest) -> Result<WorkspaceRecord> {
        let note = match &req.compute {
            Some(compute) => {
                let (team_mode, mode) = (
                    *self.governance_mode.read().await,
                    AdapterMode::StructuredStream,
                );
                self.confinement_note(team_mode, caller, &compute.cli, mode, &BTreeMap::new())
                    .await?
            }
            None => None,
        };
        let (Some(note), Some(agent_id)) = (note, caller.agent_id()) else {
            return self.fork(req);
        };
        // Not something that cannot be carried out.
        self.fork_source(&req)?;
        let reason = approvals::fork_reason(agent_id, &req) + &note;
        let action = DeferredApprovalAction::Fork { request: req };
        Err(self.approval_required(caller, reason, action).await)
    }

    /// The workspace that `req` forks, if the new one can be made.
    fn fork_source(&self, req: &ForkApiRequest) -> Result<WorkspaceRecord> {
        self.new_workspace_path(&req.new_name)?;
        self.store
            .get_workspace(&req.workspace)?
            .ok_or_else(|| RlyError::WorkspaceNotFound(req.workspace.clone()))
    }

    pub fn fork(&self, req: ForkApiRequest) -> Result<WorkspaceRecord> {
        let source = self.fork_source(&req)?;

        let tree_sha = match source.head_state_id.as_deref() {
            Some(head_id) => {
                let head_node = self
                    .store
                    .get_state_node(head_id)?
                    .ok_or_else(|| RlyError::StateNodeNotFound(head_id.to_string()))?;
                head_node.git_tree_sha
            }
            None => source.base_tree_sha.clone(),
        };

        let driver = default_workspace_driver(&self.repo_root);
        let port_offset = self.store.next_port_offset(
            self.config.workspace.port_offset_base,
            self.config.workspace.port_offset_step,
        )?;
        let new_path = self.new_workspace_path(&req.new_name)?;
        driver.materialize(
            &self.repo_root,
            &new_path,
            &tree_sha,
            self.git.as_ref(),
            &self.config,
        )?;

        let forked = WorkspaceRecord {
            id: req.new_name.clone(),
            name: req.new_name.clone(),
            path: new_path,
            agent_id: req.agent_id.unwrap_or_else(|| req.new_name.clone()),
            role: req.role.unwrap_or(source.role),
            compute: req.compute.unwrap_or(source.compute),
            base_tree_sha: tree_sha,
            head_state_id: source.head_state_id,
            port_offset,
            driver_kind: driver.kind(),
            status: WorkspaceStatus::Forked,
            created_at_ms: now_ms(),
        };

        self.store.insert_workspace(&forked)?;
        self.broadcast(DaemonEvent::WorkspaceUpdated {
            workspace: forked.clone(),
        });
        Ok(forked)
    }

    pub async fn gate_run(self: &Arc<Self>) -> Result<GateRunOutcome> {
        selfheal::run_gate(self).await
    }

    /// Compile verified states into a Git commit on the target branch.
    pub async fn promote(self: &Arc<Self>, req: PromoteApiRequest) -> Result<PromoteResult> {
        let workspace_id = match req.workspace {
            Some(name) => match self.store.get_workspace(name.trim())? {
                Some(ws) => Some(ws.id),
                None => return Err(RlyError::WorkspaceNotFound(name)),
            },
            None => None,
        };
        let promote = PromoteRequest {
            target_branch: req.target_branch,
            team_blueprint: req.team_blueprint,
            commit_message: req.commit_message,
            workspace_id,
            allow_config_change: req.allow_config_change,
        };

        // Detached from the caller: a client that disconnects must not leave the branch updated
        // without the promoted states on record.
        let state = Arc::clone(self);
        let work = tokio::spawn(async move {
            // A gate run moves shadow-main and the integrated set, but not at the same instant.
            let _serial = state.gate_run_lock.lock().await;
            if state.is_shutting_down() {
                return Err(RlyError::Daemon("rlyd is shutting down".to_string()));
            }
            // `CheckoutNotSynced` means that the branch did move, but the error has no result to
            // announce. Snapshots show nothing of a promote, so they are right without the event.
            let result = state
                .blocking(move |state| state.gate.promote(&promote))
                .await?;
            state.broadcast(DaemonEvent::Promoted {
                result: result.clone(),
            });
            Ok(result)
        });
        work.await
            .map_err(|err| RlyError::Daemon(format!("promote task failed: {err}")))?
    }

    /// `rly sync`: bring the checkout up to what a promote left it behind of. Like a promote, it
    /// waits for the gate and goes on without its client.
    pub async fn sync_checkout(self: &Arc<Self>) -> Result<CheckoutRetry> {
        let state = Arc::clone(self);
        let work = tokio::spawn(async move {
            let _serial = state.gate_run_lock.lock().await;
            if state.is_shutting_down() {
                return Err(RlyError::Daemon("rlyd is shutting down".to_string()));
            }
            state
                .blocking(|state| {
                    rly_gate::sync_checkout_again(state.store.as_ref(), state.git.as_ref())
                })
                .await
        });
        work.await
            .map_err(|err| RlyError::Daemon(format!("checkout sync task failed: {err}")))?
    }

    pub async fn gate_status(&self) -> Result<GateStatus> {
        let gate = Arc::clone(&self.gate);
        let mut status = tokio::task::spawn_blocking(move || gate.status())
            .await
            .map_err(|err| RlyError::Daemon(format!("gate status join error: {err}")))??;
        status.run_error = self.gate_run_error(&status.queued_nodes);
        Ok(status)
    }

    /// `req` has gone through `auth::own_team_control`: for an agent, its name and role are its own.
    /// In autonomous mode, a spawn or an escalation is carried out at once, unless the new process
    /// would be less confined than the agent that asks.
    pub async fn team_control(
        self: &Arc<Self>,
        caller: &Caller,
        req: TeamControlRequest,
    ) -> Result<TeamControlResponse> {
        if req.caller_role != AgentRole::Lead {
            return Err(RlyError::Auth(format!(
                "team_control action `{}` is restricted to Lead agents (caller `{}` has role `{}`)",
                req.action, req.caller_agent_id, req.caller_role
            )));
        }

        match req.action.trim().to_ascii_lowercase().as_str() {
            "spawn" => {
                let spawn_req = req.spawn.ok_or_else(|| {
                    RlyError::InvalidArgument(
                        "team_control action `spawn` requires `spawn` payload".to_string(),
                    )
                })?;
                approvals::check_agent_cli(&spawn_req.cli)?;
                let team_mode = *self.governance_mode.read().await;
                let (cli, mode) = (&spawn_req.cli, spawn_req.mode);
                let note = self
                    .confinement_note(team_mode, caller, cli, mode, &spawn_req.env)
                    .await?;
                let place = self.place_for(caller, &spawn_req.name).await;
                if team_mode == GovernanceMode::Supervised || note.is_some() || place.is_err() {
                    let mut reason = approvals::spawn_reason(
                        &req.caller_agent_id,
                        req.reason.as_deref(),
                        &spawn_req,
                    );
                    reason.push_str(&note.unwrap_or_default());
                    reason.push_str(&place.err().unwrap_or_default());
                    let action = DeferredApprovalAction::Spawn {
                        request: spawn_req,
                        by_agent: *caller != Caller::Operator,
                    };
                    let approval = self
                        .create_pending_approval(caller.agent_id(), reason, action)
                        .await;
                    return Ok(TeamControlResponse {
                        action: "spawn".to_string(),
                        status: "approval_required".to_string(),
                        agent: None,
                        handoff: None,
                        pending_approval: Some(approval),
                    });
                }

                let state = Arc::clone(self);
                let start = async move {
                    let agent = state.spawn_agent_now(spawn_req).await;
                    drop(place);
                    agent
                };
                let agent = detached("spawn", start).await?;
                Ok(TeamControlResponse {
                    action: "spawn".to_string(),
                    status: "spawned".to_string(),
                    agent: Some(agent),
                    handoff: None,
                    pending_approval: None,
                })
            }
            "escalate" => {
                let target_id = req.target_agent_id.ok_or_else(|| {
                    RlyError::InvalidArgument(
                        "team_control action `escalate` requires `target_agent_id`".to_string(),
                    )
                })?;
                let mut compute_req = req.compute.ok_or_else(|| {
                    RlyError::InvalidArgument(
                        "team_control action `escalate` requires `compute` payload".to_string(),
                    )
                })?;

                approvals::check_agent_cli(&compute_req.cli)?;
                // Only an operator may skip supervision.
                compute_req.force = false;

                let lead = Lead {
                    agent_id: &req.caller_agent_id,
                    said: req.reason.as_deref(),
                    caller,
                };
                match self
                    .compute_switch(caller, &target_id, compute_req, Some(lead))
                    .await
                {
                    Ok(outcome) => Ok(TeamControlResponse {
                        action: "escalate".to_string(),
                        status: "escalated".to_string(),
                        agent: self.runtime.get_agent(&target_id).await,
                        handoff: Some(outcome),
                        pending_approval: None,
                    }),
                    Err(RlyError::ApprovalRequired { approval_id, .. }) => {
                        let approval = self
                            .approvals
                            .read()
                            .await
                            .get(&approval_id)
                            .map(|entry| entry.approval.clone());
                        Ok(TeamControlResponse {
                            action: "escalate".to_string(),
                            status: "approval_required".to_string(),
                            agent: None,
                            handoff: None,
                            pending_approval: approval,
                        })
                    }
                    Err(err) => Err(err),
                }
            }
            "pause" => {
                let target_id = req.target_agent_id.ok_or_else(|| {
                    RlyError::InvalidArgument(
                        "team_control action `pause` requires `target_agent_id`".to_string(),
                    )
                })?;
                self.stop_agent(&target_id).await?;
                Ok(TeamControlResponse {
                    action: "pause".to_string(),
                    status: "paused".to_string(),
                    agent: self.runtime.get_agent(&target_id).await,
                    handoff: None,
                    pending_approval: None,
                })
            }
            other => Err(RlyError::InvalidArgument(format!(
                "unknown team_control action `{other}` (expected spawn|escalate|pause)"
            ))),
        }
    }

    pub async fn register_telemetry_from_info(&self, info: &RuntimeAgentInfo) {
        let mut tel = AgentTelemetry {
            status: info.status,
            session_id: info.session_id.clone(),
            pid: info.pid,
            handoff_count: info.handoff_count,
            ..self.new_telemetry(
                &info.agent_id,
                info.workspace_id.clone(),
                info.compute.clone(),
            )
        };
        {
            let mut map = self.telemetry.write().await;
            // The agent's totals go on, whether this or an earlier daemon started them. Its gate
            // failures in a row do not: they are those of the process before, and would have this
            // one replaced after its first turn (`KNOWN-LIMITS.md` 4.6).
            if let Some(previous) = map.get(&info.agent_id) {
                tel.usage = previous.usage.clone();
                tel.handoff_count = previous.handoff_count.max(info.handoff_count);
            }
            telemetry::begin_session(self, &mut tel, info.pid, None);
            map.insert(info.agent_id.clone(), tel.clone());
        }
        self.broadcast(DaemonEvent::TelemetryUpdate { telemetry: tel });
    }

    /// Telemetry of an agent about which nothing has been reported yet.
    pub(crate) fn new_telemetry(
        &self,
        agent_id: &str,
        workspace_id: String,
        compute: ComputeProfile,
    ) -> AgentTelemetry {
        AgentTelemetry {
            agent_id: agent_id.to_string(),
            workspace_id,
            usage: telemetry::fresh_usage(self, agent_id, &compute),
            compute,
            status: AgentStatus::Running,
            session_id: None,
            pid: None,
            utilization: 0.0,
            consecutive_gate_failures: 0,
            handoff_count: 0,
            warn_triggered: false,
            compact_triggered: false,
            auto_handoff_off: false,
            updated_at_ms: now_ms(),
        }
    }

    /// Announce the record of `workspace_id` as it is in the store now.
    fn broadcast_workspace(&self, workspace_id: &str) {
        match self.store.get_workspace(workspace_id) {
            Ok(Some(workspace)) => self.broadcast(DaemonEvent::WorkspaceUpdated { workspace }),
            Ok(None) => {}
            Err(err) => warn!(workspace_id, error = %err, "cannot announce the workspace"),
        }
    }

    async fn resolve_agent_workspace(&self, agent_id: &str) -> Result<String> {
        if let Some(info) = self.runtime.get_agent(agent_id).await {
            return Ok(info.workspace_id);
        }
        if let Some(tel) = self.telemetry.read().await.get(agent_id) {
            return Ok(tel.workspace_id.clone());
        }
        if let Some(ws) = self.store.get_workspace(agent_id)? {
            return Ok(ws.id);
        }
        Err(RlyError::AgentNotFound(agent_id.to_string()))
    }

    /// Where a new workspace `name` goes. Not into the folder of another one, which would lose the
    /// work in it: Windows knows a folder by a short name (`WORKER~1`) too.
    fn new_workspace_path(&self, name: &str) -> Result<PathBuf> {
        validate_workspace_name(name)?;
        if let Some(taken) = self.store.get_workspace(name)? {
            return Err(RlyError::WorkspaceAlreadyExists(taken.name));
        }
        let path = workspaces_dir(&self.repo_root).join(name);
        if let Some(taken) = rly_core::workspace_in_folder(self.store.as_ref(), &path)? {
            return Err(RlyError::WorkspaceAlreadyExists(taken.name));
        }
        Ok(path)
    }

    /// The workspace called `ws_name`, if there is one. An error for a name that cannot be a
    /// workspace, or that is the folder of another one.
    fn workspace_called(&self, ws_name: &str) -> Result<Option<WorkspaceRecord>> {
        validate_workspace_name(ws_name)?;
        match self.store.get_workspace(ws_name)? {
            // Also found by a name that only is the same folder, such as in another case.
            Some(existing) if existing.name != ws_name && existing.id != ws_name => {
                Err(RlyError::WorkspaceAlreadyExists(existing.name))
            }
            existing => Ok(existing),
        }
    }

    /// What [`Self::ensure_workspace`] refuses, before anything is made.
    fn check_workspace_name(&self, ws_name: &str) -> Result<()> {
        if self.workspace_called(ws_name)?.is_none() {
            self.new_workspace_path(ws_name)?;
        }
        Ok(())
    }

    fn ensure_workspace(
        &self,
        ws_name: &str,
        agent_id: &str,
        role: AgentRole,
        compute: &ComputeProfile,
    ) -> Result<WorkspaceRecord> {
        if let Some(existing) = self.workspace_called(ws_name)? {
            return Ok(existing);
        }
        let ws_path = self.new_workspace_path(ws_name)?;

        let driver = default_workspace_driver(&self.repo_root);
        let port_offset = self.store.next_port_offset(
            self.config.workspace.port_offset_base,
            self.config.workspace.port_offset_step,
        )?;
        let base_tree_sha = self.git.head_tree_sha()?;
        driver.materialize(
            &self.repo_root,
            &ws_path,
            &base_tree_sha,
            self.git.as_ref(),
            &self.config,
        )?;

        let ws = WorkspaceRecord {
            id: ws_name.to_string(),
            name: ws_name.to_string(),
            path: ws_path,
            agent_id: agent_id.to_string(),
            role,
            compute: compute.clone(),
            base_tree_sha,
            head_state_id: None,
            port_offset,
            driver_kind: driver.kind(),
            status: WorkspaceStatus::Active,
            created_at_ms: now_ms(),
        };

        self.store.insert_workspace(&ws)?;
        self.broadcast(DaemonEvent::WorkspaceUpdated {
            workspace: ws.clone(),
        });
        Ok(ws)
    }

    fn render_pinned_decisions_prompt(&self) -> Result<Option<String>> {
        let decisions = self.store.list_pinned_decisions()?;
        if decisions.is_empty() {
            return Ok(None);
        }
        let mut out = String::from("Pinned #team-decisions (MUST OBEY):\n");
        for dec in decisions {
            out.push_str(&bus::message_line(&dec));
        }
        Ok(Some(out))
    }
}

/// What `start_agent` needs to know. The policy also says how the process is started.
struct AgentStart {
    agent_id: String,
    workspace: String,
    role: AgentRole,
    compute: ComputeProfile,
    mode: AdapterMode,
    prompt: Option<String>,
    policy: AgentPolicyRecord,
}

/// Whether `agent` is there to be stopped or handed off. `Failed` alone does not tell: an errored
/// turn sets it too, and leaves the process waiting for the next prompt.
fn is_running(agent: &RuntimeAgentInfo) -> bool {
    // Nothing reads the output of a terminal, so its end is not in the record.
    if let (AdapterMode::InteractivePty, Some(pid)) = (agent.mode, agent.pid) {
        return is_pid_alive(pid);
    }
    agent.pid.is_some() || !matches!(agent.status, AgentStatus::Stopped | AgentStatus::Failed)
}

/// Run `work` to its end even if the caller goes away: a request is dropped with its connection.
async fn detached<T: Send + 'static>(
    what: &str,
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    tokio::spawn(work)
        .await
        .map_err(|err| RlyError::Daemon(format!("{what} task failed: {err}")))?
}

/// Whether any of `texts` says something.
fn has_text<'a>(mut texts: impl Iterator<Item = &'a String>) -> bool {
    texts.any(|text| !text.trim().is_empty())
}

/// Removes every `option value` and `option=value` from `args`.
fn remove_option(args: &mut Vec<String>, option: &str) {
    let mut rest = std::mem::take(args).into_iter();
    while let Some(arg) = rest.next() {
        let after = arg.strip_prefix(option);
        if after == Some("") {
            rest.next();
        } else if !after.is_some_and(|after| after.starts_with('=')) {
            args.push(arg);
        }
    }
}

/// `extra_args` for the permission mode of a blueprint agent. A handoff or compute switch carries
/// them over like those of `rly run --permission-mode`.
fn blueprint_permission_args(spec: &TeamAgentSpec) -> Result<Vec<String>> {
    let Some(mode) = &spec.permission_mode else {
        return Ok(Vec::new());
    };
    permission_mode_args(&spec.cli, mode).map_err(|err| match err {
        RlyError::InvalidArgument(reason) => {
            RlyError::InvalidArgument(format!("agent `{}`: {reason}", spec.name))
        }
        other => other,
    })
}

fn validate_workspace_name(name: &str) -> Result<()> {
    if name.is_empty() || name.trim() != name {
        return Err(RlyError::InvalidArgument(
            "workspace name must be non-empty without leading or trailing whitespace".to_string(),
        ));
    }
    if name == "." || name == ".." {
        return Err(RlyError::InvalidArgument(format!(
            "invalid workspace name `{name}`"
        )));
    }
    if name
        .chars()
        .any(|c| matches!(c, '/' | '\\' | ':' | '\0') || c.is_control())
    {
        return Err(RlyError::InvalidArgument(format!(
            "workspace name `{name}` contains invalid path characters"
        )));
    }
    // It would share the private Git index of the gate's own workspace (`KNOWN-LIMITS.md` 6.25).
    // Windows drops dots and spaces at the end of a file name.
    if name
        .trim_end_matches(['.', ' '])
        .eq_ignore_ascii_case(SHADOW_INDEX_ID)
    {
        return Err(RlyError::InvalidArgument(format!(
            "workspace name `{name}` is taken by the Shadow Gate's own workspace; choose another one"
        )));
    }
    Ok(())
}
