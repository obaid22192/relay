use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use rly_core::{
    default_workspace_driver, list_team_blueprints, load_team_blueprint, new_ulid, now_ms,
    workspaces_dir, AdapterMode, AgentRole, AgentStatus, AgentTelemetry, ApiComputeRequest,
    ApiHandoffRequest, ApprovalKind, CheckpointApiRequest, ComputeProfile, ContextPolicy,
    DaemonEvent, DaemonLockInfo, DaemonStatusResponse, EffortLevel, ForkApiRequest, GateActivity,
    GateRunOutcome, GateStatus, GitPlumbing, GovernanceMode, HandoffOutcome, HandoffRequest,
    HandoffTrigger, PendingApproval, PromoteApiRequest, PromoteCompiler, PromoteRequest,
    PromoteResult, RelayConfig, ResolveApprovalResponse, Result, RewindApiRequest,
    RewindApiResponse, RlyError, RuntimeAgentInfo, SelfHealStatus, ShadowGate, SpawnAgentRequest,
    SpawnConfig, StateNode, StateStore, StreamEvent, TeamAgentSpec, TeamBlueprint,
    TeamControlRequest, TeamControlResponse, TeamUpRequest, TeamUpResponse, TokenScope,
    VerificationState, WorkspaceRecord, WorkspaceStatus, NODES_REF_PREFIX,
};
use rly_gate::{ShadowGateEngine, SoftLeaseEngine};
use rly_runtime::{permission_mode_args, RuntimeManager};
use tokio::sync::{broadcast, watch, Mutex, Notify, RwLock};
use tracing::warn;

use crate::approvals::{self, Lead};
use crate::bus;
use crate::leases::{lock, LeaseTracker};
use crate::selfheal::{self, OpenPrompt};
use crate::telemetry::{self, SessionWindow, TelemetryMap};

/// Deferred action attached to a `PendingApproval` so resolving with `approve = true`
/// executes the exact pending handoff, compute escalation, or worker spawn.
#[derive(Debug, Clone)]
pub enum DeferredApprovalAction {
    Handoff {
        request: HandoffRequest,
        cli_binary_override: Option<PathBuf>,
        dry_run: bool,
    },
    Spawn {
        request: SpawnAgentRequest,
        /// Of the token it was asked with.
        scope: TokenScope,
    },
}

#[derive(Debug, Clone)]
pub struct AgentPolicyRecord {
    pub context_policy: Option<ContextPolicy>,
    pub pinned_objective: String,
    pub cli_binary_override: Option<PathBuf>,
    /// What the agent was started with. A handoff carries it over.
    pub extra_args: Vec<String>,
    pub dry_run: bool,
}

impl Default for AgentPolicyRecord {
    fn default() -> Self {
        Self {
            context_policy: None,
            pinned_objective: "Continue current workspace task".to_string(),
            cli_binary_override: None,
            extra_args: Vec::new(),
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
        cli_binary_override: Option<PathBuf>,
        dry_run: bool,
    ) -> Result<HandoffOutcome> {
        match self {
            RuntimeBackend::Real(mgr) => {
                mgr.execute_handoff(req, cli_binary_override, dry_run).await
            }
            #[cfg(test)]
            RuntimeBackend::Mock(mock) => {
                mock.execute_handoff(req, cli_binary_override, dry_run)
                    .await
            }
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
    /// As in `.relay/daemon.json`: with the agent token.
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
    /// An unresolved approval without an action is being carried out right now.
    pub approvals: RwLock<BTreeMap<String, (PendingApproval, Option<DeferredApprovalAction>)>>,
    /// Agents that are being handed off. An agent is never handed off twice at the same time.
    pub handoff_in_flight: RwLock<HashSet<String>>,
    pub soft_leases: Arc<SoftLeaseEngine>,
    pub lease_tracker: LeaseTracker,
    /// Requests an automatic Shadow Gate run (see `selfheal::spawn_gate_worker`).
    pub gate_trigger: Notify,
    /// Held for a whole gate run including its post-processing.
    pub gate_run_lock: Mutex<()>,
    gate_activity: std::sync::Mutex<GateActivity>,
    /// Closed-loop self-heal state keyed by workspace id. Change it through `selfheal` only, which
    /// also writes it to the store (same for `open_prompts`).
    pub self_heal: RwLock<BTreeMap<String, SelfHealStatus>>,
    /// Self-heal prompts still waiting for a fix, keyed by workspace id.
    pub open_prompts: RwLock<BTreeMap<String, OpenPrompt>>,
    /// Serializes snapshotting a workspace and recording the resulting node.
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
            handoff_in_flight: RwLock::new(HashSet::new()),
            soft_leases,
            lease_tracker: LeaseTracker::default(),
            gate_trigger: Notify::new(),
            gate_run_lock: Mutex::new(()),
            gate_activity: std::sync::Mutex::new(GateActivity::default()),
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

    /// Whether a handoff or an approved action, which go on without their client, is running.
    pub async fn is_starting_agents(&self) -> bool {
        !self.handoff_in_flight.read().await.is_empty()
            || self
                .approvals
                .read()
                .await
                .values()
                .any(|(approval, action)| !approval.resolved && action.is_none())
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

    pub async fn status(&self) -> Result<DaemonStatusResponse> {
        let gate = self.gate_status().await?;
        Ok(self.status_with(gate).await)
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
            .filter(|(a, _)| !a.resolved)
            .map(|(a, _)| a.clone())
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

    pub async fn team_up(&self, req: TeamUpRequest) -> Result<TeamUpResponse> {
        let blueprint = load_team_blueprint(&self.repo_root, &req.team_name)?;
        // Before anything changes: one wrong entry must not leave half a team running.
        let permission_args = blueprint
            .agents
            .iter()
            .map(blueprint_permission_args)
            .collect::<Result<Vec<_>>>()?;
        *self.active_team.write().await = Some(blueprint.team.name.clone());
        *self.governance_mode.write().await = blueprint.team.mode;

        let pinned_decisions_prompt = self.render_pinned_decisions_prompt()?;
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
            let ws = self.ensure_workspace(&spec.name, &spec.name, spec.role, &compute)?;
            let cli_override = req.cli_binary_overrides.get(&spec.cli).cloned();

            self.agent_policies.write().await.insert(
                spec.name.clone(),
                AgentPolicyRecord {
                    context_policy: spec.context_policy.clone(),
                    pinned_objective: objective.clone(),
                    cli_binary_override: cli_override.clone(),
                    extra_args: extra_args.clone(),
                    dry_run: req.dry_run,
                },
            );

            let spawn_cfg = SpawnConfig {
                agent_id: spec.name.clone(),
                workspace_id: ws.id.clone(),
                workspace_path: ws.path.clone(),
                role: spec.role,
                compute: compute.clone(),
                mode: AdapterMode::StructuredStream,
                initial_prompt: req.initial_objective.clone(),
                append_system_prompt: pinned_decisions_prompt.clone(),
                mcp_config_path: None,
                settings_path: None,
                json_schema: None,
                resume_session_id: None,
                agy_mode: None,
                env: BTreeMap::new(),
                cli_binary_override: cli_override,
                extra_args,
            };

            let info = self.runtime.spawn_agent(spawn_cfg, req.dry_run).await?;
            self.register_telemetry_from_info(&info).await;
            selfheal::deliver_missed(self, &info).await;
            workspaces.push(ws);
            agents.push(info);
        }

        Ok(TeamUpResponse {
            blueprint,
            workspaces,
            agents,
        })
    }

    pub async fn spawn_agent(&self, req: SpawnAgentRequest) -> Result<RuntimeAgentInfo> {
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

        let role = req.role.unwrap_or(AgentRole::Worker);
        let compute = approvals::spawn_compute(&req);

        let ws = self.ensure_workspace(ws_name, agent_name, role, &compute)?;
        let pinned_decisions_prompt = self.render_pinned_decisions_prompt()?;
        let objective = req
            .prompt
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Task for agent {agent_name}"));

        self.agent_policies.write().await.insert(
            agent_name.to_string(),
            AgentPolicyRecord {
                context_policy: None,
                pinned_objective: objective,
                cli_binary_override: req.cli_binary_override.clone(),
                extra_args: req.extra_args.clone(),
                dry_run: req.dry_run,
            },
        );

        let spawn_cfg = SpawnConfig {
            agent_id: agent_name.to_string(),
            workspace_id: ws.id.clone(),
            workspace_path: ws.path.clone(),
            role,
            compute,
            mode: req.mode,
            initial_prompt: req.prompt.clone(),
            append_system_prompt: pinned_decisions_prompt,
            mcp_config_path: None,
            settings_path: None,
            json_schema: None,
            resume_session_id: None,
            agy_mode: None,
            env: req.env.clone(),
            cli_binary_override: req.cli_binary_override.clone(),
            extra_args: req.extra_args.clone(),
        };

        let info = self.runtime.spawn_agent(spawn_cfg, req.dry_run).await?;
        self.register_telemetry_from_info(&info).await;
        selfheal::deliver_missed(self, &info).await;
        Ok(info)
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

    pub async fn stop_agent(&self, agent_id: &str) -> Result<()> {
        self.runtime.stop_agent(agent_id).await?;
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

    /// `scope`: of the token it is asked with.
    pub async fn handoff_agent(
        self: &Arc<Self>,
        scope: TokenScope,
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
        let reason = approvals::handoff_reason(scope, trigger, &req);
        let pinned_objective = req
            .pinned_objective
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| policy.pinned_objective.clone());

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

        let mode = *self.governance_mode.read().await;
        if mode == GovernanceMode::Supervised && !req.force {
            let approval = self
                .create_pending_approval(
                    ApprovalKind::ContextHandoff,
                    agent_id,
                    reason,
                    None,
                    Some(trigger),
                    DeferredApprovalAction::Handoff {
                        request: handoff_req,
                        cli_binary_override: policy.cli_binary_override,
                        dry_run: policy.dry_run,
                    },
                )
                .await;
            return Err(RlyError::ApprovalRequired {
                approval_id: approval.id,
                reason: approval.reason,
            });
        }

        self.execute_handoff_now(handoff_req, policy.cli_binary_override, policy.dry_run)
            .await
    }

    pub async fn compute_switch_agent(
        self: &Arc<Self>,
        agent_id: &str,
        req: ApiComputeRequest,
    ) -> Result<HandoffOutcome> {
        self.compute_switch(agent_id, req, None).await
    }

    /// `lead`: the agent that asks for the switch, or `None` for an operator.
    async fn compute_switch(
        self: &Arc<Self>,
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

        let target_compute = ComputeProfile {
            cli: req.cli.clone(),
            model: req.model.clone(),
            effort: req.effort.unwrap_or(EffortLevel::High),
        };
        let cli_override = req.cli_binary_override.or(policy.cli_binary_override);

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

        let mode = *self.governance_mode.read().await;
        if mode == GovernanceMode::Supervised && !req.force {
            let extra_args = &policy.extra_args;
            let reason = approvals::compute_reason(lead, &handoff_req, &target_compute, extra_args);
            let approval = self
                .create_pending_approval(
                    ApprovalKind::ComputeEscalation,
                    agent_id,
                    reason,
                    Some(target_compute),
                    Some(HandoffTrigger::ComputeEscalation),
                    DeferredApprovalAction::Handoff {
                        request: handoff_req,
                        cli_binary_override: cli_override,
                        dry_run: policy.dry_run,
                    },
                )
                .await;
            return Err(RlyError::ApprovalRequired {
                approval_id: approval.id,
                reason: approval.reason,
            });
        }

        self.execute_handoff_now(handoff_req, cli_override, policy.dry_run)
            .await
    }

    /// Execute a `Checkpoint -> HandoffBrief -> Respawn` transition through `RuntimeBackend`,
    /// update live telemetry, and broadcast `HandoffCompleted` + `TelemetryUpdate`.
    pub async fn execute_handoff_now(
        self: &Arc<Self>,
        req: HandoffRequest,
        cli_binary_override: Option<PathBuf>,
        dry_run: bool,
    ) -> Result<HandoffOutcome> {
        let agent_id = req.agent_id.clone();
        self.handoff_unless_running(req, cli_binary_override, dry_run)
            .await?
            .ok_or_else(|| {
                RlyError::Handoff(format!("agent `{agent_id}` is already being handed off"))
            })
    }

    /// `None` when the agent is being handed off already.
    ///
    /// Detached from the caller, which may be the very agent (through its MCP bridge) that the
    /// handoff stops.
    pub(crate) async fn handoff_unless_running(
        self: &Arc<Self>,
        req: HandoffRequest,
        cli_binary_override: Option<PathBuf>,
        dry_run: bool,
    ) -> Result<Option<HandoffOutcome>> {
        let state = Arc::clone(self);
        detached("handoff", async move {
            let agent_id = req.agent_id.clone();
            if !state
                .handoff_in_flight
                .write()
                .await
                .insert(agent_id.clone())
            {
                return Ok(None);
            }
            // Checked after the insert: from then on, a shutdown waits for this handoff.
            let result = if state.is_shutting_down() {
                Err(RlyError::Daemon("rlyd is shutting down".to_string()))
            } else {
                let status_before = state.telemetry.write().await.get_mut(&agent_id).map(|tel| {
                    tel.updated_at_ms = now_ms();
                    std::mem::replace(&mut tel.status, AgentStatus::HandingOff)
                });
                // A task of its own, so that this one can still tidy up after a panic in it.
                let run = Arc::clone(&state);
                let result = detached("handoff", async move {
                    run.run_handoff(req, cli_binary_override, dry_run).await
                })
                .await;
                if result.is_err() {
                    state.end_failed_handoff(&agent_id, status_before).await;
                }
                result
            };
            state.handoff_in_flight.write().await.remove(&agent_id);
            result.map(Some)
        })
        .await
    }

    async fn run_handoff(
        &self,
        req: HandoffRequest,
        cli_binary_override: Option<PathBuf>,
        dry_run: bool,
    ) -> Result<HandoffOutcome> {
        let agent_id = req.agent_id.clone();
        let workspace_id = req.workspace_id.clone();
        let trigger = req.trigger;

        let outcome = self
            .runtime
            .execute_handoff(req, cli_binary_override, dry_run)
            .await?;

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

    pub async fn create_pending_approval(
        &self,
        kind: ApprovalKind,
        agent_id: &str,
        reason: String,
        requested_compute: Option<ComputeProfile>,
        trigger: Option<HandoffTrigger>,
        action: DeferredApprovalAction,
    ) -> PendingApproval {
        let approval = PendingApproval {
            id: new_ulid(),
            kind,
            agent_id: agent_id.to_string(),
            reason,
            requested_compute,
            trigger,
            created_at_ms: now_ms(),
            resolved: false,
            approved: None,
        };
        self.approvals
            .write()
            .await
            .insert(approval.id.clone(), (approval.clone(), Some(action)));
        self.broadcast(DaemonEvent::ApprovalRequired {
            approval: approval.clone(),
        });
        approval
    }

    /// Oldest first: they are kept by id, and `new_ulid` only counts up.
    pub async fn list_approvals(&self) -> Vec<PendingApproval> {
        self.approvals
            .read()
            .await
            .values()
            .map(|(a, _)| a.clone())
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
            if entry.0.resolved {
                return Err(RlyError::InvalidArgument(format!(
                    "approval `{approval_id}` is already resolved"
                )));
            }
            entry.1.take().ok_or_else(|| {
                RlyError::InvalidArgument(format!(
                    "approval `{approval_id}` is already being carried out"
                ))
            })?
        };

        let mut handoff = None;
        if approve {
            let done = match action.clone() {
                // As in `handoff_unless_running`: a shutdown waits for what has got past this.
                _ if self.is_shutting_down() => {
                    Err(RlyError::Daemon("rlyd is shutting down".to_string()))
                }
                DeferredApprovalAction::Handoff {
                    request,
                    cli_binary_override,
                    dry_run,
                } => self
                    .execute_handoff_now(request, cli_binary_override, dry_run)
                    .await
                    .map(Some),
                // The text of the approval does not say that it would stop one.
                DeferredApprovalAction::Spawn { request, scope }
                    if scope != TokenScope::Operator
                        && self.is_name_running(&request.name).await =>
                {
                    Err(RlyError::InvalidArgument(format!(
                        "an agent `{}` is running by now",
                        request.name.trim()
                    )))
                }
                DeferredApprovalAction::Spawn { request, .. } => {
                    self.spawn_agent(request).await.map(|_| None)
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
            let (approval, _) = guard
                .get_mut(approval_id)
                .expect("approvals are never removed");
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
        let Some((approval, pending)) = guard.get_mut(approval_id) else {
            return;
        };
        let note = approvals::failure_note(err);
        if !approval.reason.ends_with(&note) {
            approval.reason.push_str(&note);
        }
        *pending = Some(action);
        self.broadcast(DaemonEvent::ApprovalRequired {
            approval: approval.clone(),
        });
    }

    pub fn checkpoint(&self, req: CheckpointApiRequest) -> Result<StateNode> {
        let _serial = self.lock_checkpoints();
        let ws = self.checkpoint_workspace(&req)?;
        let state_id = new_ulid();
        let git_tree_sha = self.git.checkpoint_tree(&ws.id, &ws.path, &state_id)?;
        self.record_checkpoint(ws, state_id, git_tree_sha, req)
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

    fn lock_checkpoints(&self) -> std::sync::MutexGuard<'_, ()> {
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
        let parents: Vec<String> = ws.head_state_id.into_iter().collect();
        let verification = if req.ready_for_gate {
            VerificationState::Queued
        } else {
            VerificationState::Unverified
        };

        let node = StateNode {
            id: state_id,
            git_tree_sha,
            parents,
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

        self.store.insert_state_node(&node)?;
        self.store.update_workspace_head(&ws.id, Some(&node.id))?;
        self.broadcast(DaemonEvent::StateNodeCreated { node: node.clone() });
        if node.ready_for_gate && self.config.gate.auto_run {
            self.gate_trigger.notify_one();
        }
        Ok(node)
    }

    pub fn rewind(&self, req: RewindApiRequest) -> Result<RewindApiResponse> {
        let ws = self
            .store
            .get_workspace(&req.workspace)?
            .ok_or_else(|| RlyError::WorkspaceNotFound(req.workspace.clone()))?;
        let node = self
            .store
            .get_state_node(&req.state_id)?
            .ok_or_else(|| RlyError::StateNodeNotFound(req.state_id.clone()))?;

        self.git.rewind_tree(&ws.id, &ws.path, &node.git_tree_sha)?;
        self.store.update_workspace_head(&ws.id, Some(&node.id))?;
        self.broadcast_workspace(&ws.id);

        Ok(RewindApiResponse {
            workspace_id: ws.id,
            workspace_name: ws.name,
            target_state_id: node.id,
            target_tree_sha: node.git_tree_sha,
        })
    }

    pub fn fork(&self, req: ForkApiRequest) -> Result<WorkspaceRecord> {
        validate_workspace_name(&req.new_name)?;
        if self.store.get_workspace(&req.new_name)?.is_some() {
            return Err(RlyError::WorkspaceAlreadyExists(req.new_name));
        }

        let source = self
            .store
            .get_workspace(&req.workspace)?
            .ok_or_else(|| RlyError::WorkspaceNotFound(req.workspace.clone()))?;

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
        let new_path = workspaces_dir(&self.repo_root).join(&req.new_name);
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

    pub async fn gate_status(&self) -> Result<GateStatus> {
        let gate = Arc::clone(&self.gate);
        tokio::task::spawn_blocking(move || gate.status())
            .await
            .map_err(|err| RlyError::Daemon(format!("gate status join error: {err}")))?
    }

    /// `caller_role` is only what the caller says, so this must be safe for any agent: in autonomous
    /// mode, a spawn or an escalation is carried out at once. See also `auth::check_team_control`.
    /// `scope`: of the token it is asked with.
    pub async fn team_control(
        self: &Arc<Self>,
        scope: TokenScope,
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
                let mode = *self.governance_mode.read().await;
                if mode == GovernanceMode::Supervised {
                    let worker_name = spawn_req.name.clone();
                    let approval = self
                        .create_pending_approval(
                            ApprovalKind::WorkerSpawn,
                            &worker_name,
                            approvals::spawn_reason(
                                &req.caller_agent_id,
                                req.reason.as_deref(),
                                &spawn_req,
                            ),
                            Some(approvals::spawn_compute(&spawn_req)),
                            None,
                            DeferredApprovalAction::Spawn {
                                request: spawn_req,
                                scope,
                            },
                        )
                        .await;
                    return Ok(TeamControlResponse {
                        action: "spawn".to_string(),
                        status: "approval_required".to_string(),
                        agent: None,
                        handoff: None,
                        pending_approval: Some(approval),
                    });
                }

                let agent = self.spawn_agent(spawn_req).await?;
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
                    scope,
                };
                match self
                    .compute_switch(&target_id, compute_req, Some(lead))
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
                            .map(|(a, _)| a.clone());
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
            // The agent's totals go on, whether this or an earlier daemon started them.
            if let Some(previous) = map.get(&info.agent_id) {
                tel.usage = previous.usage.clone();
                tel.handoff_count = previous.handoff_count.max(info.handoff_count);
                tel.consecutive_gate_failures = previous.consecutive_gate_failures;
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

    fn ensure_workspace(
        &self,
        ws_name: &str,
        agent_id: &str,
        role: AgentRole,
        compute: &ComputeProfile,
    ) -> Result<WorkspaceRecord> {
        validate_workspace_name(ws_name)?;
        if let Some(existing) = self.store.get_workspace(ws_name)? {
            return Ok(existing);
        }

        let driver = default_workspace_driver(&self.repo_root);
        let port_offset = self.store.next_port_offset(
            self.config.workspace.port_offset_base,
            self.config.workspace.port_offset_step,
        )?;
        let base_tree_sha = self.git.head_tree_sha()?;
        let ws_path = workspaces_dir(&self.repo_root).join(ws_name);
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

/// Whether `agent` is there to be stopped or handed off. `Failed` alone does not tell: an errored
/// turn sets it too, and leaves the process waiting for the next prompt.
fn is_running(agent: &RuntimeAgentInfo) -> bool {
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
    Ok(())
}
