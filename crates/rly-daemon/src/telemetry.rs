//! Per-agent context/cost telemetry and the `ContextPolicy` handoffs derived from it.
//!
//! Utilization is the context gauge of the latest model call over the model's context window;
//! billing counters only add up to session totals. Usage reported while a turn is running updates
//! the numbers, but handoffs are decided when the turn ends.
//!
//! A context handoff only helps an agent whose fresh session is well below its threshold. Of any
//! other, each new process would be handed off as soon as it has read its brief, and so on without
//! end. The daemon finds that out from the first such process, says so once, and leaves the agent
//! alone (see [`context_handoff_helps`]), which `AgentTelemetry::auto_handoff_off` shows.
//!
//! An agent's telemetry is saved to the store, so that its bill and handoff count go on after a
//! restart of `rlyd`. Its context gauge does not: the process it measured is gone, so the gauge
//! reads zero until the agent's next process reports one.

use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::time::Duration;

use rly_core::{
    now_ms, AgentStatus, AgentTelemetry, ApprovalKind, BusSendRequest, ComputeProfile,
    ContextPolicy, DaemonEvent, GovernanceMode, HandoffOutcome, HandoffRequest, HandoffTrigger,
    PendingApproval, Result, RlyError, StreamEvent, TelemetryIngestRequest,
    TelemetryIngestResponse, TokenUsage, CHANNEL_HANDOFFS, DAEMON_NS_TELEMETRY,
};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::sync::{Mutex, Notify, RwLock, RwLockReadGuard, RwLockWriteGuard};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::bus;
use crate::leases::lock;
use crate::selfheal;
use crate::state::{AgentPolicyRecord, DaemonState, DeferredApprovalAction};
use crate::text::one_line;

const DEFAULT_WARN_AT: f32 = 0.75;
const DEFAULT_COMPACT_AT: f32 = 0.85;
const DEFAULT_STRATEGY: &str = "auto_handoff_respawn";
const CONSECUTIVE_GATE_FAILURE_THRESHOLD: u32 = 2;

/// Sender of what the daemon has to say about an agent's context handoffs.
pub const CONTEXT_POLICY_AGENT: &str = "context-policy";

/// A session that starts with more than this share of its `compact_at` threshold has no room to
/// work in: its first turn, which nobody asked for, can already take it over the threshold.
const FRESH_SESSION_SHARE: f64 = 0.8;

/// Changes are saved right away, but not more often than this. A killed daemon loses at most the
/// changes of one interval.
const SAVE_INTERVAL: Duration = Duration::from_secs(1);

/// Telemetry by agent id. Every write wakes the saver (see [`spawn_saver`]).
#[derive(Default)]
pub struct TelemetryMap {
    agents: RwLock<BTreeMap<String, AgentTelemetry>>,
    changed: Notify,
    /// The rows as last written to the store.
    saved: Mutex<BTreeMap<String, String>>,
}

impl TelemetryMap {
    pub async fn read(&self) -> RwLockReadGuard<'_, BTreeMap<String, AgentTelemetry>> {
        self.agents.read().await
    }

    pub async fn write(&self) -> TelemetryWriteGuard<'_> {
        TelemetryWriteGuard {
            agents: self.agents.write().await,
            changed: &self.changed,
        }
    }
}

pub struct TelemetryWriteGuard<'a> {
    agents: RwLockWriteGuard<'a, BTreeMap<String, AgentTelemetry>>,
    changed: &'a Notify,
}

impl Deref for TelemetryWriteGuard<'_> {
    type Target = BTreeMap<String, AgentTelemetry>;

    fn deref(&self) -> &Self::Target {
        &self.agents
    }
}

impl DerefMut for TelemetryWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.agents
    }
}

impl Drop for TelemetryWriteGuard<'_> {
    fn drop(&mut self) {
        self.changed.notify_one();
    }
}

/// Background task that keeps the saved telemetry up to date until the daemon shuts down.
pub fn spawn_saver(state: Arc<DaemonState>) -> JoinHandle<()> {
    let mut shutdown_rx = state.shutdown_tx.subscribe();
    tokio::spawn(async move {
        while !state.is_shutting_down() {
            tokio::select! {
                _ = shutdown_rx.changed() => continue,
                _ = state.telemetry.changed.notified() => save(&state).await,
            }
            // Changes made in the meantime are waiting as one permit.
            tokio::select! {
                _ = shutdown_rx.changed() => {}
                _ = tokio::time::sleep(SAVE_INTERVAL) => {}
            }
        }
    })
}

/// Write the telemetry that changed since the last call.
pub async fn save(state: &Arc<DaemonState>) {
    let mut saved = state.telemetry.saved.lock().await;
    let mut changed = Vec::new();
    for (agent_id, tel) in state.telemetry.read().await.iter() {
        match serde_json::to_string(tel) {
            Ok(row) if saved.get(agent_id) != Some(&row) => changed.push((agent_id.clone(), row)),
            Ok(_) => {}
            Err(err) => warn!(agent_id, error = %err, "cannot serialize telemetry"),
        }
    }
    if changed.is_empty() {
        return;
    }
    let written = state
        .blocking(move |state| {
            for (agent_id, row) in &changed {
                state
                    .store
                    .put_daemon_state(DAEMON_NS_TELEMETRY, agent_id, row)?;
            }
            Ok(changed)
        })
        .await;
    match written {
        Ok(rows) => saved.extend(rows),
        Err(err) => warn!(error = %err, "failed to save telemetry"),
    }
}

/// Go on with the totals of previous daemons. Must run before any agent starts.
pub async fn restore(state: &Arc<DaemonState>) -> Result<()> {
    let rows = state
        .blocking(|state| state.store.list_daemon_state(DAEMON_NS_TELEMETRY))
        .await?;
    let mut agents = state.telemetry.write().await;
    for (agent_id, row) in rows {
        let mut tel: AgentTelemetry = match serde_json::from_str(&row) {
            Ok(tel) => tel,
            Err(err) => {
                warn!(agent_id, error = %err, "unreadable telemetry row");
                continue;
            }
        };
        // No agent process outlives its daemon.
        tel.status = AgentStatus::Stopped;
        tel.pid = None;
        tel.session_id = None;
        let window = new_session(&mut tel, None);
        lock(&state.session_windows).insert(agent_id.clone(), window);
        refresh_utilization(state, &mut tel);
        agents.insert(agent_id, tel);
    }
    if !agents.is_empty() {
        info!(agents = agents.len(), "continuing agent telemetry");
    }
    Ok(())
}

/// What the daemon knows about the context window of an agent's current process.
#[derive(Debug, Clone, Default)]
pub struct SessionWindow {
    pub pid: Option<u32>,
    /// Whether the spawn or handoff that started the process has been booked. Its first events can
    /// be faster.
    pub registered: bool,
    /// Exact model id; `ComputeProfile::model` may be an alias (`opus`) or `default`.
    pub model: Option<String>,
    /// Window size reported by the CLI, `0` until it reports one.
    pub reported: u64,
    /// Tokens billed to the agent's earlier processes, which its totals include.
    pub billed_before: u64,
    /// Tokens in the context at the first usage report, `0` until there is one.
    pub first_context: u64,
    /// Whether the process was started by a context handoff.
    pub after_context_handoff: bool,
}

impl SessionWindow {
    /// What the CLI reported in this session, else the window that the config gives for the model,
    /// else what the same CLI reported for the same model before, else the default.
    fn resolve(&self, state: &DaemonState, compute: &ComputeProfile) -> u64 {
        let config = &state.config.telemetry;
        let reported = Some(self.reported);
        let mut window = config.resolve_context_window(&compute.model, reported);
        if let Some(model) = &self.model {
            if window == config.default_context_window {
                window = config.resolve_context_window(model, reported);
            }
        }
        if self.reported > 0 || window != config.default_context_window {
            return window;
        }
        let key = model_key(compute, self.model.as_ref());
        let earlier = lock(&state.reported_windows).get(&key).copied();
        earlier.unwrap_or(window)
    }
}

/// Key of [`DaemonState::reported_windows`]. `model` is the exact id, if the session disclosed it.
fn model_key(compute: &ComputeProfile, model: Option<&String>) -> (String, String) {
    let model = model.unwrap_or(&compute.model);
    (
        compute.cli.to_ascii_lowercase(),
        model.trim().to_ascii_lowercase(),
    )
}

/// Record what the process `pid` disclosed about its session.
fn note_session(
    state: &DaemonState,
    tel: &mut AgentTelemetry,
    pid: Option<u32>,
    update: impl FnOnce(&mut SessionWindow),
) {
    let mut windows = lock(&state.session_windows);
    let window = windows.entry(tel.agent_id.clone()).or_default();
    if pid.is_some() && window.pid != pid {
        *window = new_session(tel, pid);
    }
    update(window);
}

/// Book the start of `pid`, which replaces the agent's previous process: by a handoff, or because
/// the agent was started (`None`).
pub(crate) fn begin_session(
    state: &DaemonState,
    tel: &mut AgentTelemetry,
    pid: Option<u32>,
    handoff: Option<HandoffTrigger>,
) {
    use HandoffTrigger::{ComputeEscalation, ContextThreshold};
    {
        let mut windows = lock(&state.session_windows);
        let window = windows.entry(tel.agent_id.clone()).or_default();
        if window.registered || pid.is_none() || window.pid != pid {
            *window = new_session(tel, pid);
        }
        window.registered = true;
        window.after_context_handoff = handoff == Some(ContextThreshold);
    }
    // Started again, or on another compute, the agent gets a new chance. After any other handoff,
    // also one that a person asked for, its session is as full as the one before.
    if matches!(handoff, None | Some(ComputeEscalation)) {
        tel.auto_handoff_off = false;
    }
    refresh_utilization(state, tel);
}

/// Nothing is in the context of a new process, but the agent's bill goes on.
fn new_session(tel: &mut AgentTelemetry, pid: Option<u32>) -> SessionWindow {
    tel.usage.context_used = 0;
    tel.warn_triggered = false;
    tel.compact_triggered = false;
    SessionWindow {
        pid,
        billed_before: tel.usage.billed_tokens(),
        ..SessionWindow::default()
    }
}

/// Usage of an agent that has not reported any yet.
pub(crate) fn fresh_usage(
    state: &DaemonState,
    agent_id: &str,
    compute: &ComputeProfile,
) -> TokenUsage {
    TokenUsage {
        context_window: session_window(state, agent_id).resolve(state, compute),
        ..TokenUsage::default()
    }
}

fn session_window(state: &DaemonState, agent_id: &str) -> SessionWindow {
    let windows = lock(&state.session_windows);
    windows.get(agent_id).cloned().unwrap_or_default()
}

/// Add newly reported usage: billing counters accumulate, utilization follows the context gauge.
fn apply_usage(
    state: &DaemonState,
    tel: &mut AgentTelemetry,
    pid: Option<u32>,
    delta: &TokenUsage,
) {
    let mut model = None;
    note_session(state, tel, pid, |window| {
        if delta.context_window > 0 {
            window.reported = delta.context_window;
        }
        model.clone_from(&window.model);
    });
    if delta.context_window > 0 {
        let mut windows = lock(&state.reported_windows);
        // Also under the name that the next session has until it discloses its model.
        for model in [model.as_ref(), None] {
            windows.insert(model_key(&tel.compute, model), delta.context_window);
        }
    }
    tel.usage.accumulate(delta);
    let context_used = refresh_utilization(state, tel);
    if let Some(window) = lock(&state.session_windows).get_mut(&tel.agent_id) {
        if window.first_context == 0 {
            window.first_context = context_used;
        }
    }
}

/// Returns the tokens in the context.
fn refresh_utilization(state: &DaemonState, tel: &mut AgentTelemetry) -> u64 {
    let session = session_window(state, &tel.agent_id);
    tel.usage.context_window = session.resolve(state, &tel.compute);
    // Without a gauge, what was billed stands in for it: to this process, not to earlier ones.
    let context_used = match tel.usage.context_used {
        0 => tel
            .usage
            .billed_tokens()
            .saturating_sub(session.billed_before),
        gauge => gauge,
    };
    tel.utilization = TokenUsage {
        context_used,
        context_window: tel.usage.context_window,
        ..TokenUsage::default()
    }
    .reported_utilization();
    context_used
}

/// Add the last usage of a replaced process to the agent's bill. Its context is gone.
async fn book_late_usage(state: &DaemonState, agent_id: &str, usage: &TokenUsage) {
    let mut tel_map = state.telemetry.write().await;
    let Some(tel) = tel_map.get_mut(agent_id) else {
        return;
    };
    let billing = TokenUsage {
        context_used: 0,
        context_window: 0,
        ..usage.clone()
    };
    tel.usage.accumulate(&billing);
    if let Some(window) = lock(&state.session_windows).get_mut(agent_id) {
        window.billed_before = window.billed_before.saturating_add(billing.billed_tokens());
    }
    tel.updated_at_ms = now_ms();
    state.broadcast(DaemonEvent::TelemetryUpdate {
        telemetry: tel.clone(),
    });
}

/// A runtime event and the process it came from.
struct Observed {
    agent_id: String,
    /// The agent's pid when the event arrived.
    pid: Option<u32>,
    event: StreamEvent,
}

/// Spawn the background task that listens to `RuntimeManager::subscribe()`, updates per-agent
/// `AgentTelemetry`, broadcasts `DaemonEvent::AgentStream` & `TelemetryUpdate`, and evaluates
/// context/error-loop policies automatically.
pub fn spawn_stream_listener(state: Arc<DaemonState>) -> JoinHandle<()> {
    let mut events = observe_runtime(&state);
    let mut shutdown_rx = state.shutdown_tx.subscribe();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        debug!("stream listener shutting down");
                        break;
                    }
                }
                observed = events.recv() => {
                    let Some(observed) = observed else {
                        debug!("runtime stream channel closed");
                        break;
                    };
                    handle_stream_event(&state, observed).await;
                }
            }
        }
    })
}

/// Empty the runtime's bounded channel independently of how long the daemon takes to react (a
/// handoff takes seconds), and note each event's process while that is still known.
fn observe_runtime(state: &DaemonState) -> UnboundedReceiver<Observed> {
    let mut stream_rx = state.runtime.subscribe();
    let runtime = state.runtime.clone();
    let (observed_tx, observed_rx) = unbounded_channel();

    tokio::spawn(async move {
        loop {
            let received = tokio::select! {
                _ = observed_tx.closed() => break,
                received = stream_rx.recv() => received,
            };
            match received {
                Ok((agent_id, event)) => {
                    let pid = runtime.get_agent(&agent_id).await.and_then(|a| a.pid);
                    let _ = observed_tx.send(Observed {
                        agent_id,
                        pid,
                        event,
                    });
                }
                Err(RecvError::Lagged(skipped)) => {
                    warn!(
                        skipped,
                        "daemon stream listener lagged behind runtime events"
                    );
                }
                Err(RecvError::Closed) => break,
            }
        }
    });
    observed_rx
}

/// Whether the event's process has been replaced since (handoff, respawn). Its last words say
/// nothing about its successor: a stale gauge would hand the fresh process off right away.
async fn is_from_replaced_process(state: &DaemonState, observed: &Observed) -> bool {
    let current = state.runtime.get_agent(&observed.agent_id).await;
    matches!(
        (observed.pid, current.and_then(|a| a.pid)),
        (Some(then), Some(now)) if then != now
    )
}

async fn handle_stream_event(state: &Arc<DaemonState>, observed: Observed) {
    // First, so that whoever asks for a snapshot after the event finds it there.
    state.activity.record(&observed.agent_id, &observed.event);
    state.broadcast(DaemonEvent::AgentStream {
        agent_id: observed.agent_id.clone(),
        stream: observed.event.clone(),
    });
    if is_from_replaced_process(state, &observed).await {
        debug!(agent_id = %observed.agent_id, "event of a replaced process");
        if let StreamEvent::Usage { usage }
        | StreamEvent::TurnComplete {
            usage: Some(usage), ..
        } = &observed.event
        {
            book_late_usage(state, &observed.agent_id, usage).await;
        }
        return;
    }
    let (agent_id, pid, event) = (observed.agent_id.as_str(), observed.pid, observed.event);
    if matches!(event, StreamEvent::Exited { .. }) {
        state.forget_if_ended(agent_id).await;
    }

    let updated_telemetry = {
        if !state.telemetry.read().await.contains_key(agent_id) {
            let info = state.runtime.get_agent(agent_id).await;
            let (ws_id, compute, pid, session_id) = match info {
                Some(i) => (i.workspace_id, i.compute, i.pid, i.session_id),
                None => (agent_id.to_string(), Default::default(), None, None),
            };
            state
                .telemetry
                .write()
                .await
                .entry(agent_id.to_string())
                .or_insert_with(|| AgentTelemetry {
                    session_id,
                    pid,
                    ..state.new_telemetry(agent_id, ws_id, compute)
                });
        }

        let mut tel_map = state.telemetry.write().await;
        let entry = tel_map.get_mut(agent_id).expect("telemetry entry exists");

        let mut changed = false;
        match &event {
            StreamEvent::SessionInit {
                session_id, model, ..
            } => {
                entry.session_id = Some(session_id.clone());
                entry.status = AgentStatus::Running;
                if let Some(model) = model {
                    note_session(state, entry, pid, |window| {
                        window.model = Some(model.clone());
                    });
                    refresh_utilization(state, entry);
                }
                changed = true;
            }
            StreamEvent::Usage { usage } => {
                apply_usage(state, entry, pid, usage);
                changed = true;
            }
            StreamEvent::TurnComplete {
                session_id,
                usage,
                is_error,
                ..
            } => {
                if let Some(sid) = session_id {
                    entry.session_id = Some(sid.clone());
                }
                if let Some(delta) = usage {
                    apply_usage(state, entry, pid, delta);
                }
                entry.status = if *is_error {
                    AgentStatus::Failed
                } else {
                    AgentStatus::Idle
                };
                changed = true;
            }
            StreamEvent::Exited { exit_code } => {
                entry.status = if *exit_code == Some(0) {
                    AgentStatus::Stopped
                } else {
                    AgentStatus::Failed
                };
                entry.pid = None;
                changed = true;
            }
            StreamEvent::AssistantText { .. }
            | StreamEvent::ToolUse { .. }
            | StreamEvent::ToolResult { .. }
            | StreamEvent::Error { .. } => {}
        }

        if changed {
            entry.updated_at_ms = now_ms();
            Some(entry.clone())
        } else {
            None
        }
    };

    if let Some(tel) = updated_telemetry {
        state.broadcast(DaemonEvent::TelemetryUpdate { telemetry: tel });
    }

    // Before the policy: a handoff it triggers replaces the agent that just finished its fix.
    if matches!(
        event,
        StreamEvent::TurnComplete {
            is_error: false,
            ..
        }
    ) {
        selfheal::checkpoint_finished_turn(state, agent_id).await;
    }

    match event {
        // Mid-turn: a handoff now would kill the agent in the middle of its work.
        StreamEvent::Usage { .. } => {
            let policy = policy_record(state, agent_id).await;
            check_thresholds(state, agent_id, &context_policy(&policy)).await;
        }
        StreamEvent::TurnComplete { .. } => {
            if let Err(err) = evaluate_policy_and_act(state, agent_id, None).await {
                warn!(agent_id, error = %err, "automatic policy evaluation failed");
            }
        }
        _ => {}
    }
}

/// Handle `POST /api/v1/agents/:id/telemetry`, updating usage and/or gate-failure counters
/// and evaluating `ContextPolicy` + `GovernanceMode`.
pub async fn ingest_telemetry(
    state: &Arc<DaemonState>,
    agent_id: &str,
    req: TelemetryIngestRequest,
) -> Result<TelemetryIngestResponse> {
    // Ensure agent exists in telemetry, runtime, or workspace store.
    ensure_agent_telemetry_exists(state, agent_id).await?;

    let updated = {
        let mut tel_map = state.telemetry.write().await;
        let tel = tel_map
            .get_mut(agent_id)
            .ok_or_else(|| RlyError::AgentNotFound(agent_id.to_string()))?;

        if let Some(delta) = &req.usage {
            apply_usage(state, tel, tel.pid, delta);
        }
        if let Some(failed) = req.gate_failed {
            if failed {
                tel.consecutive_gate_failures = tel.consecutive_gate_failures.saturating_add(1);
            } else {
                tel.consecutive_gate_failures = 0;
            }
        }
        tel.updated_at_ms = now_ms();
        tel.clone()
    };

    state.broadcast(DaemonEvent::TelemetryUpdate { telemetry: updated });

    let (handoff, pending_approval) = evaluate_policy_and_act(state, agent_id, req.summary).await?;

    let final_telemetry = state
        .telemetry
        .read()
        .await
        .get(agent_id)
        .cloned()
        .ok_or_else(|| RlyError::AgentNotFound(agent_id.to_string()))?;

    Ok(TelemetryIngestResponse {
        telemetry: final_telemetry,
        handoff,
        pending_approval,
    })
}

async fn ensure_agent_telemetry_exists(state: &DaemonState, agent_id: &str) -> Result<()> {
    if state.telemetry.read().await.contains_key(agent_id) {
        return Ok(());
    }
    if let Some(info) = state.runtime.get_agent(agent_id).await {
        state.register_telemetry_from_info(&info).await;
        return Ok(());
    }
    if let Some(ws) = state.store.get_workspace(agent_id)? {
        let tel = state.new_telemetry(agent_id, ws.id, ws.compute);
        state
            .telemetry
            .write()
            .await
            .insert(agent_id.to_string(), tel);
        return Ok(());
    }
    Err(RlyError::AgentNotFound(agent_id.to_string()))
}

async fn policy_record(state: &DaemonState, agent_id: &str) -> AgentPolicyRecord {
    let policies = state.agent_policies.read().await;
    policies.get(agent_id).cloned().unwrap_or_default()
}

fn context_policy(record: &AgentPolicyRecord) -> ContextPolicy {
    record.context_policy.clone().unwrap_or(ContextPolicy {
        warn_at: DEFAULT_WARN_AT,
        compact_at: DEFAULT_COMPACT_AT,
        strategy: DEFAULT_STRATEGY.to_string(),
    })
}

/// Bring `warn_triggered`/`compact_triggered` in line with the current utilization, which also
/// drops when the CLI compacts its own context. Returns the up-to-date telemetry.
async fn check_thresholds(
    state: &DaemonState,
    agent_id: &str,
    policy: &ContextPolicy,
) -> Option<AgentTelemetry> {
    let mut tel_map = state.telemetry.write().await;
    let tel = tel_map.get_mut(agent_id)?;

    // Compared as `f32`, the policy's precision: 85% of a window does reach `compact_at = 0.85`.
    let utilization = tel.utilization as f32;
    let (warn, compact) = (
        utilization >= policy.warn_at,
        utilization >= policy.compact_at,
    );
    if (tel.warn_triggered, tel.compact_triggered) != (warn, compact) {
        tel.warn_triggered = warn;
        tel.compact_triggered = compact;
        tel.updated_at_ms = now_ms();
        state.broadcast(DaemonEvent::TelemetryUpdate {
            telemetry: tel.clone(),
        });
    }
    Some(tel.clone())
}

/// Whether to hand an agent off that has reached `compact_at`. Not if a context handoff started its
/// session and that began with (almost) as many tokens: the next one would begin with them too.
/// Then says so, once, and answers no until [`begin_session`] gives the agent a new chance.
async fn context_handoff_helps(
    state: &DaemonState,
    tel: &AgentTelemetry,
    policy: &ContextPolicy,
) -> bool {
    if tel.auto_handoff_off {
        return false;
    }
    let agent_id = tel.agent_id.as_str();
    let window = tel.usage.context_window;
    let threshold = f64::from(policy.compact_at) * window as f64;
    let session = session_window(state, agent_id);
    let fresh = session.first_context;
    if !session.after_context_handoff || (fresh as f64) < threshold * FRESH_SESSION_SHARE {
        return true;
    }
    {
        let mut tel_map = state.telemetry.write().await;
        let Some(tel) = tel_map.get_mut(agent_id) else {
            return false;
        };
        // Found out, and said, by another evaluation in the meantime.
        if std::mem::replace(&mut tel.auto_handoff_off, true) {
            return false;
        }
        tel.updated_at_ms = now_ms();
        state.broadcast(DaemonEvent::TelemetryUpdate {
            telemetry: tel.clone(),
        });
    }

    let (name, compact_at) = (one_line(agent_id), policy.compact_at * 100.0);
    warn!(
        agent_id,
        fresh, threshold, "context handoffs do not help this agent: off"
    );
    let notice = format!(
        "Automatic context handoffs of `{name}` are off. They do not help: its threshold is \
         {threshold:.0} tokens (compact_at {compact_at:.1}% of {window}), and the session that the \
         last one started already began with {fresh}. Raise `compact_at`, or start the agent with \
         less in its context. They are on again when the agent is started again, or switched to \
         another CLI or model (`rly compute {name}`). `rly handoff {name}` still hands it off."
    );
    post(state, CHANNEL_HANDOFFS, notice.clone());
    if let Some(lead) = selfheal::lead_agent(state).await {
        post(state, &selfheal::direct_channel(&lead), notice);
    }
    false
}

fn post(state: &DaemonState, channel: &str, body: String) {
    let message = BusSendRequest {
        channel: channel.to_string(),
        body,
        from_agent: Some(CONTEXT_POLICY_AGENT.to_string()),
        state_node_id: None,
        pinned: false,
    };
    if let Err(err) = bus::post_message(state, message) {
        warn!(channel, error = %err, "failed to post about context handoffs");
    }
}

async fn evaluate_policy_and_act(
    state: &Arc<DaemonState>,
    agent_id: &str,
    summary: Option<String>,
) -> Result<(Option<HandoffOutcome>, Option<PendingApproval>)> {
    // A respawn now would outlive the daemon.
    if state.is_shutting_down() {
        return Ok((None, None));
    }
    let policy_record = policy_record(state, agent_id).await;
    let policy = context_policy(&policy_record);
    let Some(tel) = check_thresholds(state, agent_id, &policy).await else {
        return Ok((None, None));
    };

    let strategy = policy.strategy.trim().to_ascii_lowercase();
    if strategy == "manual" {
        return Ok((None, None));
    }

    let context_handoff =
        tel.compact_triggered && context_handoff_helps(state, &tel, &policy).await;
    let (trigger_kind, trigger_reason) = if context_handoff {
        (
            HandoffTrigger::ContextThreshold,
            format!(
                "Context utilization {:.1}% reached compact_at threshold {:.1}%",
                tel.utilization * 100.0,
                policy.compact_at * 100.0
            ),
        )
    } else if tel.consecutive_gate_failures >= CONSECUTIVE_GATE_FAILURE_THRESHOLD
        // Then the Lead decides, and has been asked to. A full context is another matter.
        && !selfheal::is_exhausted(state, &tel.workspace_id).await
    {
        (
            HandoffTrigger::ConsecutiveGateFailures,
            format!(
                "Agent reached {} consecutive Shadow Gate failures",
                tel.consecutive_gate_failures
            ),
        )
    } else {
        return Ok((None, None));
    };

    let respawn = policy_record.respawn();
    let handoff_req = HandoffRequest {
        agent_id: agent_id.to_string(),
        workspace_id: tel.workspace_id,
        trigger: trigger_kind,
        pinned_objective: policy_record.pinned_objective,
        summary: summary.or_else(|| Some(trigger_reason.clone())),
        ruled_out_paths: Vec::new(),
        next_actions: Vec::new(),
        target_compute: None,
    };

    let governance_mode = *state.governance_mode.read().await;
    let should_auto_execute =
        governance_mode == GovernanceMode::Autonomous && strategy == "auto_handoff_respawn";

    if should_auto_execute {
        let outcome = state.handoff_unless_running(handoff_req, respawn).await?;
        return Ok((outcome, None));
    }

    // Supervised mode or `supervised_handoff` strategy: avoid duplicating an already-pending
    // unresolved approval of the same kind for this agent.
    if let Some(existing) = state
        .approvals
        .read()
        .await
        .values()
        .map(|entry| &entry.approval)
        .find(|a| !a.resolved && a.agent_id == agent_id && a.kind == ApprovalKind::ContextHandoff)
        .cloned()
    {
        return Ok((None, Some(existing)));
    }

    let approval = state
        .create_pending_approval(
            None,
            trigger_reason,
            DeferredApprovalAction::Handoff {
                request: handoff_req,
                respawn,
            },
        )
        .await;

    Ok((None, Some(approval)))
}
