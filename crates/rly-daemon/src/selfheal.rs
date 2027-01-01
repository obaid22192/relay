//! Automated Shadow Gate runs and the closed self-heal loop:
//!
//! ready checkpoint → gate run → diagnostics routed to the offending worker (`dm:<agent>`,
//! `#gate-events`, live prompt) → worker fixes and re-checkpoints (or `rlyd` does it when the
//! worker's turn ends) → … → green, or escalation to the Lead after `max_self_heal_attempts`.
//!
//! The loop's state is written through to the store, so that it continues after a restart.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rly_core::{
    format_self_heal_prompt, load_team_blueprint, now_ms, AgentRole, AgentStatus, BusMessagesQuery,
    BusSendRequest, Caller, CheckpointApiRequest, DaemonEvent, GateCandidateResult, GateDiagnostic,
    GateRunFailure, GateRunOutcome, Result, RlyError, RuntimeAgentInfo, SelfHealPhase,
    SelfHealResponse, SelfHealStatus, ShadowGate, StateNode, VerificationReport, VerificationState,
    WorkspaceStatus, WorkspaceSyncResponse, CHANNEL_GATE_EVENTS, DAEMON_NS_GATE_RUN,
    DAEMON_NS_OPEN_PROMPTS, DAEMON_NS_SELF_HEAL,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::bus;
use crate::leases;
use crate::state::DaemonState;
use crate::text::one_line;

/// `from_agent` of self-heal bus messages.
pub const SELF_HEAL_AGENT: &str = "self-heal";
/// Tag opening every self-heal message on `#gate-events` (the gate engine posts its own).
pub const SELF_HEAL_TAG: &str = "SELF-HEAL:";

/// Key in [`DAEMON_NS_GATE_RUN`] of the ids of the states in the current gate run whose verdicts
/// still have to be acted on.
///
/// The gate stores a verdict before the loop can react to it. A daemon killed in between leaves
/// this row, which tells its successor which verdicts to act on after all (see [`restore`]). The
/// verdicts alone would not: `rly gate run` without a daemon stores them too.
const JOURNAL_KEY: &str = "unrouted";

/// An agent that stopped reading stdin must not stall the gate.
const PROMPT_DELIVERY_TIMEOUT: Duration = Duration::from_secs(5);
/// Quick retries when the gate itself errors (e.g. a transiently locked shadow workspace). After
/// them the error is reported, and the runs go on at [`RetryDelays::slow`].
const MAX_QUICK_AUTO_RUN_RETRIES: u32 = 3;

/// How long the gate worker waits after a run that ended in an error.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetryDelays {
    /// After the first one. After the next ones, that many times as long.
    pub quick: Duration,
    /// After the quick retries. What stops the gate (a full disk, a file held open) may go away
    /// without a new checkpoint.
    pub slow: Duration,
}

impl Default for RetryDelays {
    fn default() -> Self {
        Self {
            quick: Duration::from_secs(1),
            slow: Duration::from_secs(5 * 60),
        }
    }
}

impl RetryDelays {
    /// How long to wait after the `failures`th automatic run in a row that ended in an error.
    fn after(&self, failures: u32) -> Duration {
        if failures <= MAX_QUICK_AUTO_RUN_RETRIES {
            self.quick * failures
        } else {
            self.slow
        }
    }
}

/// A self-heal prompt handed to a live agent whose fix has not been checkpointed yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenPrompt {
    pub agent_id: String,
    pub workspace_id: String,
    pub failed_state_id: String,
    pub attempt: u32,
    pub max_attempts: u32,
}

/// Background worker running the Shadow Queue whenever `DaemonState::checkpoint` signals
/// `gate_trigger`. `Notify` holds at most one permit, so any number of requests arriving during
/// a run collapse into exactly one follow-up run.
///
/// A run that ends in an error has judged nothing, so no agent hears of it: it is logged, shown in
/// the gate status, reported once on `#gate-events`, and tried again until a run gets through.
pub fn spawn_gate_worker(state: Arc<DaemonState>) -> JoinHandle<()> {
    let mut shutdown_rx = state.shutdown_tx.subscribe();
    tokio::spawn(async move {
        let mut failures = 0;
        let mut retry_at = None;
        // The states that a report on the bus has covered, once there was one.
        let mut reported: Option<HashSet<String>> = None;
        while !state.is_shutting_down() {
            let retry = tokio::time::sleep_until(retry_at.unwrap_or_else(Instant::now));
            tokio::select! {
                _ = shutdown_rx.changed() => continue,
                _ = state.gate_trigger.notified() => {}
                _ = retry, if retry_at.is_some() => {}
            }

            let err = match run_gate(&state).await {
                Err(err) => err,
                // Verdicts on some states and an error on others: those are tried again as
                // after a run without any verdict.
                Ok(outcome) => match outcome.not_run_summary() {
                    Some(summary) => RlyError::Runtime(summary),
                    None => {
                        (failures, retry_at, reported) = (0, None, None);
                        continue;
                    }
                },
            };
            if state.is_shutting_down() {
                break;
            }
            failures += 1;
            let delay = leases::lock(&state.gate_retry).after(failures);
            retry_at = Some(Instant::now() + delay);
            state.gate_retries_in(delay);
            warn!(
                error = %err,
                attempts = failures,
                retry_in_secs = delay.as_secs(),
                "automatic Shadow Gate run ended in an error; its checkpoints stay queued"
            );
            if failures > MAX_QUICK_AUTO_RUN_RETRIES {
                let queued = state.last_gate_error().map_or(Vec::new(), |e| e.state_ids);
                let count = queued.len();
                let mut news = reported.is_none();
                let known = reported.get_or_insert_with(HashSet::new);
                for id in queued {
                    news |= known.insert(id);
                }
                if news {
                    post(
                        &state,
                        CHANNEL_GATE_EVENTS,
                        None,
                        format!(
                            "{SELF_HEAL_TAG} automatic Shadow Gate run could not complete: {err}. \
                             This is no verdict on anyone's code. {count} checkpoint(s) stay \
                             queued; Relay tries again every {} minutes and at the next ready \
                             checkpoint. See `rly gate status`.",
                            delay.as_secs() / 60
                        ),
                    );
                }
            }
        }
        debug!("gate worker shut down");
    })
}

/// Run the Shadow Queue once (runs are serialized) and post-process its outcome.
///
/// The work is detached from the caller: a client that disconnects mid-run must not leave a
/// finished run without its diagnostics routed.
pub async fn run_gate(state: &Arc<DaemonState>) -> Result<GateRunOutcome> {
    let state = Arc::clone(state);
    let run = tokio::spawn(async move {
        let _serial = state.gate_run_lock.lock().await;
        let outcome = state
            .blocking(|state| {
                let queue = state.store.list_ready_queue()?;
                let queue: Vec<String> = queue.into_iter().map(|node| node.id).collect();
                write_journal(state, &queue);
                let _running = state.begin_gate_run(queue);
                state
                    .gate
                    .run_queue()
                    .inspect_err(|_| write_journal(state, &[]))
            })
            .await
            .inspect_err(|err| state.gate_run_failed(err))?;
        if outcome.processed.is_empty() && state.is_shutting_down() {
            return Err(RlyError::Daemon(
                "rlyd is shutting down; queued checkpoints stay queued for its next start"
                    .to_string(),
            ));
        }
        match outcome.not_run_summary() {
            // What it could not run stays queued, and the status says why.
            Some(summary) => state.gate_run_failed(&RlyError::Runtime(summary)),
            None => state.gate_run_worked(),
        }

        state.broadcast(DaemonEvent::GateUpdate {
            outcome: outcome.clone(),
        });
        // Counters first: the worker's reaction to a routed prompt evaluates its handoff policy.
        update_failure_counters(&state, &outcome).await;
        post_process(&state, &outcome.processed).await;

        // What was queued during the run. Not what this run could not run: the gate worker
        // tries that again after a while, as after a run that ends in the error itself.
        let not_run = |id: &str| {
            let same = |failure: &GateRunFailure| failure.state_node_id.as_deref() == Some(id);
            outcome.not_run.iter().any(same)
        };
        if state.config.gate.auto_run
            && !outcome.processed.is_empty()
            && state
                .store
                .list_ready_queue()?
                .iter()
                .any(|node| !not_run(&node.id))
        {
            state.gate_trigger.notify_one();
        }
        Ok(outcome)
    });
    run.await
        .map_err(|err| RlyError::Daemon(format!("gate run task failed: {err}")))?
}

pub(crate) async fn update_failure_counters(state: &DaemonState, outcome: &GateRunOutcome) {
    let mut telemetry = state.telemetry.write().await;
    for candidate in outcome.processed.iter().filter(|c| is_checkpoint(c)) {
        let Some(tel) = telemetry.get_mut(&candidate.agent_id) else {
            continue;
        };
        match candidate.state {
            VerificationState::Integrated(_) => tel.consecutive_gate_failures = 0,
            VerificationState::Failed(_) | VerificationState::Conflict(_) => {
                tel.consecutive_gate_failures = tel.consecutive_gate_failures.saturating_add(1);
            }
            VerificationState::Unverified | VerificationState::Queued => {}
        }
        tel.updated_at_ms = now_ms();
    }
}

/// Whether the verdict is about a queued checkpoint, and so about the worker who made it. A
/// re-verification judges what a refused promote would commit to its target branch: it moves no
/// loop and releases no lease, and the gate engine has already reported it on `#gate-events`.
fn is_checkpoint(candidate: &GateCandidateResult) -> bool {
    candidate.reverify_target.is_none()
}

/// Act on the verdicts of a gate run, in their order.
pub(crate) async fn post_process(state: &Arc<DaemonState>, processed: &[GateCandidateResult]) {
    for (index, candidate) in processed.iter().enumerate() {
        let later = processed[index + 1..].iter().filter(|c| is_checkpoint(c));
        match &candidate.state {
            _ if !is_checkpoint(candidate) => {}
            VerificationState::Integrated(_) => on_integrated(state, candidate).await,
            VerificationState::Failed(report) | VerificationState::Conflict(report) => {
                if state.config.gate.self_heal {
                    // The same run already judged a newer checkpoint of this workspace: its own
                    // result decides what the worker is prompted with.
                    let superseded = later
                        .clone()
                        .any(|later| later.workspace_id == candidate.workspace_id);
                    on_rejected(state, candidate, report, superseded).await;
                }
            }
            VerificationState::Unverified | VerificationState::Queued => {}
        }
        let unrouted: Vec<String> = later.map(|c| c.state_node_id.clone()).collect();
        write_journal(state, &unrouted);
    }
    write_journal(state, &[]);
}

fn write_journal(state: &DaemonState, unrouted: &[String]) {
    let row = Some(unrouted).filter(|ids| !ids.is_empty());
    save_row(state, DAEMON_NS_GATE_RUN, JOURNAL_KEY, row);
}

async fn on_integrated(state: &Arc<DaemonState>, candidate: &GateCandidateResult) {
    let workspace_id = candidate.workspace_id.clone();
    if let Err(err) = state
        .blocking(move |state| leases::release_integrated(state, &workspace_id))
        .await
    {
        warn!(workspace = %candidate.workspace_id, error = %err, "failed to release leases");
    }
    close_prompt(state, &candidate.workspace_id, |_| true).await;

    let Some(mut status) = current_status(state, &candidate.workspace_id).await else {
        return;
    };
    if status.phase == SelfHealPhase::Healed {
        return;
    }

    post(
        state,
        CHANNEL_GATE_EVENTS,
        Some(&candidate.state_node_id),
        format!(
            "{SELF_HEAL_TAG} HEALED: `{}` (workspace `{}`) is green again: checkpoint {} is \
             VERIFIED_INTEGRATED after {} failed attempt(s).",
            candidate.agent_id, candidate.workspace_id, candidate.state_node_id, status.attempts
        ),
    );
    status.agent_id = candidate.agent_id.clone();
    status.phase = SelfHealPhase::Healed;
    status.attempts = 0;
    status.healed_state_id = Some(candidate.state_node_id.clone());
    status.updated_at_ms = now_ms();
    record(state, status).await;
}

async fn on_rejected(
    state: &Arc<DaemonState>,
    candidate: &GateCandidateResult,
    report: &VerificationReport,
    superseded: bool,
) {
    pause_for_kill_test().await;
    let max_attempts = state.config.gate.max_self_heal_attempts;
    let diagnostic = GateDiagnostic::from_report(
        &candidate.state_node_id,
        &candidate.workspace_id,
        &candidate.agent_id,
        candidate.state.status_label(),
        report,
    );

    let streak = current_status(state, &candidate.workspace_id)
        .await
        .filter(|s| s.phase != SelfHealPhase::Healed);
    let already_escalated = streak
        .as_ref()
        .is_some_and(|s| s.phase == SelfHealPhase::Exhausted);
    let attempts = streak.map_or(0, |s| s.attempts).saturating_add(1);
    // Whatever the previous prompt led to has now been judged. A prompt about this very state was
    // handed out by a daemon that was killed right after.
    let failed_state_id = candidate.state_node_id.as_str();
    close_prompt(state, &candidate.workspace_id, |open| {
        open.failed_state_id != failed_state_id
    })
    .await;

    let mut prompt_delivered = has_open_prompt(state, candidate).await;
    let phase = if attempts <= max_attempts {
        let prompt = format_self_heal_prompt(&diagnostic, attempts, max_attempts);
        if !superseded && !prompt_delivered {
            prompt_delivered =
                deliver_prompt(state, &diagnostic, attempts, max_attempts, &prompt).await;
        }
        if !has_direct_message(state, candidate) {
            post(
                state,
                &direct_channel(&candidate.agent_id),
                Some(&candidate.state_node_id),
                prompt,
            );
        }
        post(
            state,
            CHANNEL_GATE_EVENTS,
            Some(&candidate.state_node_id),
            format!(
                "{SELF_HEAL_TAG} routed {} diagnostics of checkpoint {} (workspace `{}`) to `{}` \
                 (attempt {attempts}/{max_attempts}, {}).",
                diagnostic.status,
                candidate.state_node_id,
                candidate.workspace_id,
                candidate.agent_id,
                if prompt_delivered {
                    "prompted live agent"
                } else {
                    "DM only"
                }
            ),
        );
        SelfHealPhase::AwaitingFix
    } else {
        if !already_escalated {
            escalate(state, &diagnostic, max_attempts).await;
        }
        SelfHealPhase::Exhausted
    };

    // Recorded last: whoever observes the new phase can rely on its messages being on the bus.
    record(
        state,
        SelfHealStatus {
            agent_id: candidate.agent_id.clone(),
            workspace_id: candidate.workspace_id.clone(),
            phase,
            attempts,
            max_attempts,
            last_failed_state_id: Some(candidate.state_node_id.clone()),
            last_diagnostic: Some(diagnostic),
            healed_state_id: None,
            prompt_delivered,
            updated_at_ms: now_ms(),
        },
    )
    .await;
}

async fn has_open_prompt(state: &DaemonState, candidate: &GateCandidateResult) -> bool {
    let open = state.open_prompts.read().await;
    open.get(&candidate.workspace_id)
        .is_some_and(|prompt| prompt.failed_state_id == candidate.state_node_id)
}

/// Whether the worker already has a self-heal DM about this rejection.
fn has_direct_message(state: &DaemonState, candidate: &GateCandidateResult) -> bool {
    let query = BusMessagesQuery {
        channel: Some(direct_channel(&candidate.agent_id)),
        since_id: None,
    };
    let messages = bus::read_messages(state, &query).unwrap_or_else(|err| {
        warn!(error = %err, "cannot check for an earlier self-heal message");
        Vec::new()
    });
    messages.iter().any(|message| {
        message.from_agent == SELF_HEAL_AGENT && message.state_node_id == candidate.state_node_id
    })
}

/// Lets a test kill `rlyd` between a stored rejection and the loop's reaction to it: with
/// [`KILL_TEST_ENV`] set, create the file it names and never go on. Not part of release builds.
#[cfg(debug_assertions)]
async fn pause_for_kill_test() {
    if let Some(marker) = std::env::var_os(KILL_TEST_ENV) {
        if let Err(err) = std::fs::write(&marker, "") {
            warn!(error = %err, "cannot create the kill-test marker");
        }
        std::future::pending::<()>().await;
    }
}

#[cfg(debug_assertions)]
pub const KILL_TEST_ENV: &str = "RELAY_TEST_PAUSE_BEFORE_SELF_HEAL";

#[cfg(not(debug_assertions))]
async fn pause_for_kill_test() {}

/// The loop stops prompting the worker; the Lead decides what happens next.
async fn escalate(state: &Arc<DaemonState>, diagnostic: &GateDiagnostic, max_attempts: u32) {
    let headline = format!(
        "{SELF_HEAL_TAG} EXHAUSTED: `{}` (workspace `{}`) is still failing the Shadow Gate after \
         {max_attempts} self-heal attempt(s); automatic prompting stopped.",
        diagnostic.agent_id, diagnostic.workspace_id
    );
    let state_id = Some(diagnostic.state_node_id.as_str());

    if let Some(lead) = lead_agent(state).await {
        let mut body = format!(
            "{headline}\nLast checkpoint: {} [{}]\nVerification command: `{}` (exit code {})\n\
             Summary: {}\n",
            diagnostic.state_node_id,
            diagnostic.status,
            diagnostic.command,
            diagnostic.exit_code,
            diagnostic.summary
        );
        if !diagnostic.excerpt.trim().is_empty() {
            body.push_str(&format!(
                "Diagnostics:\n{}\n",
                diagnostic.excerpt.trim_end()
            ));
        }
        body.push_str(
            "Intervene: advise the worker, escalate its compute (rly_team_control), or reassign \
             the task.",
        );
        post(state, &direct_channel(&lead), state_id, body);
    }
    post(state, CHANNEL_GATE_EVENTS, state_id, headline);
}

/// Lead of the active team, else any live Lead agent spawned ad hoc.
pub(crate) async fn lead_agent(state: &DaemonState) -> Option<String> {
    let team = state.active_team.read().await.clone();
    if let Some(name) = team {
        match load_team_blueprint(&state.repo_root, &name) {
            Ok(blueprint) => {
                if let Some(lead) = blueprint.agents.iter().find(|a| a.role == AgentRole::Lead) {
                    return Some(lead.name.clone());
                }
            }
            Err(err) => warn!(team = %name, error = %err, "cannot resolve the active team's lead"),
        }
    }
    state
        .runtime
        .list_agents()
        .await
        .into_iter()
        .find(|a| a.role == AgentRole::Lead && is_live(a))
        .map(|a| a.agent_id)
}

/// Close the loop for agents that cannot checkpoint themselves (no Relay MCP tools, sandboxed
/// shell): when `agent_id` successfully ends a turn while a self-heal prompt is open, submit its
/// workspace to the gate.
///
/// A turn that left the rejected tree unchanged keeps the prompt open for the next one. If the
/// agent submitted a checkpoint itself, that one decides how the loop continues.
pub async fn checkpoint_finished_turn(state: &Arc<DaemonState>, agent_id: &str) {
    let open: Vec<OpenPrompt> = state
        .open_prompts
        .read()
        .await
        .values()
        .filter(|prompt| prompt.agent_id == agent_id)
        .cloned()
        .collect();

    for prompt in open {
        let workspace_id = prompt.workspace_id.clone();
        let attempt = format!("{}/{}", prompt.attempt, prompt.max_attempts);
        let failed_state_id = prompt.failed_state_id.clone();
        let req = CheckpointApiRequest {
            workspace: workspace_id.clone(),
            summary: format!("self-heal fix (attempt {attempt}), auto-checkpointed by rlyd"),
            ready_for_gate: true,
            agent_id: Some(agent_id.to_string()),
            compute: None,
        };
        let recorded = state
            .blocking(move |state| state.checkpoint_fix(req, &failed_state_id))
            .await;
        match recorded {
            Ok(Some(node)) => {
                close_prompt(state, &workspace_id, |open| *open == prompt).await;
                post(
                    state,
                    CHANNEL_GATE_EVENTS,
                    Some(&node.id),
                    format!(
                        "{SELF_HEAL_TAG} `{agent_id}` finished its turn; rlyd auto-checkpointed \
                         workspace `{workspace_id}` as {} for the Shadow Gate (attempt {attempt}).",
                        node.id
                    ),
                );
            }
            Ok(None) => debug!(agent_id, workspace_id, "turn left nothing new to verify"),
            Err(err) => warn!(
                agent_id,
                workspace_id,
                error = %err,
                "self-heal auto-checkpoint failed"
            ),
        }
    }
}

async fn open_prompt(state: &DaemonState, prompt: OpenPrompt) {
    let mut open = state.open_prompts.write().await;
    save_row(
        state,
        DAEMON_NS_OPEN_PROMPTS,
        &prompt.workspace_id,
        Some(&prompt),
    );
    open.insert(prompt.workspace_id.clone(), prompt);
}

/// Close the open prompt of `workspace_id` if it is the one `matches` expects.
async fn close_prompt(
    state: &DaemonState,
    workspace_id: &str,
    matches: impl FnOnce(&OpenPrompt) -> bool,
) {
    let mut open = state.open_prompts.write().await;
    if open.get(workspace_id).is_some_and(matches) {
        open.remove(workspace_id);
        save_row::<OpenPrompt>(state, DAEMON_NS_OPEN_PROMPTS, workspace_id, None);
    }
}

/// A handoff replaces the agent's process, and with it the prompt it was working on: hand the
/// open diagnostic to the respawned agent so the loop does not stall. Nothing to do when a fix is
/// already waiting for its verdict.
pub async fn redeliver_after_handoff(state: &DaemonState, agent_id: &str) {
    let open = state
        .self_heal
        .read()
        .await
        .values()
        .find(|s| s.agent_id == agent_id && s.phase == SelfHealPhase::AwaitingFix)
        .cloned();
    if let Some(status) = open {
        redeliver(state, status).await;
    }
}

/// Prompt an agent that has just started with the diagnostics that no process of it has seen,
/// because it was not running when the gate rejected its checkpoint.
pub async fn deliver_missed(state: &DaemonState, agent: &RuntimeAgentInfo) {
    let missed = current_status(state, &agent.workspace_id)
        .await
        .filter(|s| s.agent_id == agent.agent_id && s.phase == SelfHealPhase::AwaitingFix)
        .filter(|s| !s.prompt_delivered);
    if let Some(status) = missed.filter(|_| is_live(agent)) {
        redeliver(state, status).await;
    }
}

async fn redeliver(state: &DaemonState, mut status: SelfHealStatus) {
    let agent_id = status.agent_id.as_str();
    let Some(diagnostic) = &status.last_diagnostic else {
        return;
    };
    let fix_submitted = state
        .has_ready_checkpoint_after(&status.workspace_id, &diagnostic.state_node_id)
        .unwrap_or_else(|err| {
            warn!(agent_id, error = %err, "cannot check for a submitted fix");
            false
        });
    if fix_submitted {
        return;
    }
    let (attempts, max_attempts) = (status.attempts, status.max_attempts);
    let prompt = format_self_heal_prompt(diagnostic, attempts, max_attempts);
    let delivered = deliver_prompt(state, diagnostic, attempts, max_attempts, &prompt).await;

    // A gate run may have moved the loop on while the prompt was being written.
    let superseded = current_status(state, &status.workspace_id)
        .await
        .is_none_or(|now| now != status);
    if !superseded {
        status.prompt_delivered = delivered;
        status.updated_at_ms = now_ms();
        record(state, status).await;
    }
}

pub async fn status(state: &DaemonState) -> SelfHealResponse {
    let gate = &state.config.gate;
    SelfHealResponse {
        auto_run: gate.auto_run,
        self_heal: gate.self_heal,
        max_attempts: gate.max_self_heal_attempts,
        agents: state.self_heal.read().await.values().cloned().collect(),
    }
}

/// Whether the loop of `workspace_id` has been given up, and handed to the Lead.
pub(crate) async fn is_exhausted(state: &DaemonState, workspace_id: &str) -> bool {
    let status = current_status(state, workspace_id).await;
    status.is_some_and(|status| status.phase == SelfHealPhase::Exhausted)
}

async fn current_status(state: &DaemonState, workspace_id: &str) -> Option<SelfHealStatus> {
    state.self_heal.read().await.get(workspace_id).cloned()
}

async fn record(state: &DaemonState, status: SelfHealStatus) {
    info!(
        agent_id = %status.agent_id,
        workspace = %status.workspace_id,
        phase = status.phase.as_str(),
        attempts = status.attempts,
        "self-heal state changed"
    );
    {
        let mut statuses = state.self_heal.write().await;
        // A healed loop has nothing to continue after a restart.
        let row = Some(&status).filter(|s| s.phase != SelfHealPhase::Healed);
        save_row(state, DAEMON_NS_SELF_HEAL, &status.workspace_id, row);
        statuses.insert(status.workspace_id.clone(), status.clone());
    }
    state.broadcast(DaemonEvent::SelfHeal { status });
}

/// Called with the lock of the in-memory map held, so rows are written in the order of changes.
/// A failing store costs the loop its memory across a restart, not the loop itself.
fn save_row<T: Serialize + ?Sized>(
    state: &DaemonState,
    namespace: &str,
    key: &str,
    row: Option<&T>,
) {
    let saved = match row {
        Some(row) => serde_json::to_string(row)
            .map_err(RlyError::from)
            .and_then(|json| state.store.put_daemon_state(namespace, key, &json)),
        None => state
            .store
            .delete_daemon_state(namespace, Some(key))
            .map(|_| ()),
    };
    if let Err(err) = saved {
        warn!(key, namespace, error = %err, "failed to save self-heal state");
    }
}

/// Continue the loops of previous daemons, and act on the verdicts that a killed one left
/// unanswered. Must run before anything can change their state.
pub async fn restore(state: &Arc<DaemonState>) -> Result<()> {
    let unrouted = state.blocking(unrouted_verdicts).await?;
    if state.config.gate.self_heal {
        restore_loops(state, &unrouted).await?;
    }
    if unrouted.is_empty() {
        return Ok(());
    }
    warn!(
        verdicts = unrouted.len(),
        "the previous daemon died during a gate run; acting on its verdicts now"
    );
    let mut processed = Vec::with_capacity(unrouted.len());
    for node in unrouted {
        let status = current_status(state, &node.workspace_id).await;
        // Killed after the loop was saved, right before the journal was.
        if status.is_some_and(|s| s.last_failed_state_id.as_ref() == Some(&node.id)) {
            continue;
        }
        processed.push(GateCandidateResult {
            state_node_id: node.id,
            workspace_id: node.workspace_id,
            agent_id: node.agent_id,
            state: node.verification,
            shadow_tree_sha: None,
            reverify_target: None,
        });
    }
    post_process(state, &processed).await;
    Ok(())
}

/// The journaled states that have been judged, in the order of their verdicts.
fn unrouted_verdicts(state: &DaemonState) -> Result<Vec<StateNode>> {
    let mut journaled: Vec<String> = Vec::new();
    for (key, json) in state.store.list_daemon_state(DAEMON_NS_GATE_RUN)? {
        match serde_json::from_str::<Vec<String>>(&json) {
            Ok(ids) => journaled.extend(ids),
            Err(err) => warn!(key, error = %err, "unreadable gate run journal"),
        }
    }
    let mut nodes = Vec::new();
    for id in &journaled {
        let Some(node) = state.store.get_state_node(id)? else {
            continue;
        };
        // The others are still queued, for the next run to judge.
        if !node.verification.is_pending_gate()
            && is_active(state, &node.workspace_id)?
            && !is_settled(state, &node, &journaled)?
        {
            nodes.push(node);
        }
    }
    if nodes.is_empty() {
        write_journal(state, &[]);
    }
    Ok(nodes)
}

/// Whether a later checkpoint of the workspace has passed a gate run without a daemon since.
fn is_settled(state: &DaemonState, node: &StateNode, journaled: &[String]) -> Result<bool> {
    let nodes = state.store.list_state_nodes(Some(&node.workspace_id))?;
    let mut later = nodes.iter().skip_while(|n| n.id != node.id).skip(1);
    Ok(later.any(|n| n.verification.is_integrated() && !journaled.contains(&n.id)))
}

fn is_active(state: &DaemonState, workspace_id: &str) -> Result<bool> {
    let workspace = state.store.get_workspace(workspace_id)?;
    Ok(workspace.is_some_and(|ws| ws.status != WorkspaceStatus::Archived))
}

/// Load the loops as they were before the `unrouted` verdicts.
async fn restore_loops(state: &Arc<DaemonState>, unrouted: &[StateNode]) -> Result<()> {
    let unrouted: Vec<String> = unrouted.iter().map(|node| node.id.clone()).collect();
    let (statuses, prompts) = state
        .blocking(move |state| {
            let statuses = load_rows(state, DAEMON_NS_SELF_HEAL, |id, s: &mut SelfHealStatus| {
                let failed = s.last_failed_state_id.clone().unwrap_or_default();
                let Some(failure) = latest_failure(state, id, &failed, &unrouted)? else {
                    return Ok(false);
                };
                if failure.id != failed {
                    s.last_diagnostic = diagnostic_of(&failure);
                    s.last_failed_state_id = Some(failure.id);
                }
                Ok(s.workspace_id == id)
            })?;
            let prompts = load_rows(state, DAEMON_NS_OPEN_PROMPTS, |id, p: &mut OpenPrompt| {
                let failure = latest_failure(state, id, &p.failed_state_id, &unrouted)?;
                let Some(failure) = failure else {
                    return Ok(false);
                };
                p.failed_state_id = failure.id;
                Ok(p.workspace_id == id)
            })?;
            Ok((statuses, prompts))
        })
        .await?;
    if !statuses.is_empty() {
        info!(workspaces = statuses.len(), "continuing self-heal loops");
    }
    *state.self_heal.write().await = statuses;
    *state.open_prompts.write().await = prompts;
    Ok(())
}

/// Rows of `namespace` by workspace id, brought up to date by `revive`. Those it has no use for
/// anymore are deleted, like those that cannot be read.
fn load_rows<T: DeserializeOwned>(
    state: &DaemonState,
    namespace: &str,
    revive: impl Fn(&str, &mut T) -> Result<bool>,
) -> Result<BTreeMap<String, T>> {
    let mut rows = BTreeMap::new();
    for (workspace_id, json) in state.store.list_daemon_state(namespace)? {
        let mut row: Option<T> = serde_json::from_str(&json)
            .inspect_err(|err| warn!(workspace_id, namespace, error = %err, "unreadable row"))
            .ok();
        let keep = match &mut row {
            Some(row) => revive(&workspace_id, row)?,
            None => false,
        };
        match row.filter(|_| keep) {
            Some(row) => {
                rows.insert(workspace_id, row);
            }
            None => {
                state
                    .store
                    .delete_daemon_state(namespace, Some(&workspace_id))?;
            }
        }
    }
    Ok(rows)
}

/// The rejected checkpoint a loop that stopped at `failed_state_id` has to continue from.
///
/// The gate may have run without a daemon since (`rly gate run`): a later rejection takes over,
/// and `None` means that there is nothing left to fix (integrated, or the workspace is gone).
/// Later verdicts among `unrouted` do not count yet.
fn latest_failure(
    state: &DaemonState,
    workspace_id: &str,
    failed_state_id: &str,
    unrouted: &[String],
) -> Result<Option<StateNode>> {
    if !is_active(state, workspace_id)? {
        return Ok(None);
    }
    let mut nodes = state.store.list_state_nodes(Some(workspace_id))?;
    let Some(start) = nodes.iter().position(|n| n.id == failed_state_id) else {
        return Ok(None);
    };
    let mut since = nodes.split_off(start);
    since.retain(|n| n.id == failed_state_id || !unrouted.contains(&n.id));
    if since.iter().any(|n| n.verification.is_integrated()) {
        return Ok(None);
    }
    let latest = since
        .iter()
        .rposition(|n| rejection_report(&n.verification).is_some())
        .unwrap_or(0);
    Ok(since.into_iter().nth(latest))
}

fn rejection_report(verification: &VerificationState) -> Option<&VerificationReport> {
    match verification {
        VerificationState::Failed(report) | VerificationState::Conflict(report) => Some(report),
        _ => None,
    }
}

fn diagnostic_of(node: &StateNode) -> Option<GateDiagnostic> {
    let report = rejection_report(&node.verification)?;
    Some(GateDiagnostic::from_report(
        &node.id,
        &node.workspace_id,
        &node.agent_id,
        node.verification.status_label(),
        report,
    ))
}

const DIRECT_CHANNEL_PREFIX: &str = "dm:";

pub(crate) fn direct_channel(agent_id: &str) -> String {
    format!("{DIRECT_CHANNEL_PREFIX}{agent_id}")
}

/// The agent whose direct channel `channel` is, if it is one.
pub(crate) fn direct_channel_agent(channel: &str) -> Option<&str> {
    channel.trim().strip_prefix(DIRECT_CHANNEL_PREFIX)
}

/// How many files a message about a sync names.
const MAX_SYNC_FILES: usize = 50;

/// Tell everybody on the channel of the gate, in one line, and `agents`, who work there and did not
/// ask for it, what a sync did to their files.
pub(crate) fn say_synced(
    state: &DaemonState,
    caller: &Caller,
    agents: &[&str],
    synced: &WorkspaceSyncResponse,
    state_id: &str,
) {
    let by = match caller.agent_id() {
        Some(agent_id) => format!("agent `{agent_id}`"),
        None => "the operator".to_string(),
    };
    let commit: String = synced.onto_commit.chars().take(10).collect();
    let what = format!(
        "the commits of branch `{}` (up to {commit}) into workspace `{}`",
        one_line(&synced.onto_branch),
        synced.workspace_name
    );
    let count = synced.conflict_files.len();
    let conflicts = match count {
        0 => "no conflicts".to_string(),
        _ => format!("{count} file(s) with conflicts to resolve"),
    };
    let line = format!("[sync] {by} brought {what}: state {state_id}, {conflicts}.");
    post(state, CHANNEL_GATE_EVENTS, None, line);

    let mut body = format!(
        "[sync] {by} brought {what}, where you work. The result is checkpoint {state_id}. \
         Files have changed: read a file again before you edit it."
    );
    if count > 0 {
        body.push_str(
            "\nThese files were changed on both sides. Resolve the conflict markers in them (a \
             file that is not text has one of the two versions) before your next checkpoint:",
        );
        for file in synced.conflict_files.iter().take(MAX_SYNC_FILES) {
            body.push_str(&format!("\n- {}", one_line(file)));
        }
        if count > MAX_SYNC_FILES {
            body.push_str(&format!("\n- and {} more", count - MAX_SYNC_FILES));
        }
    }
    for agent in agents {
        post(state, &direct_channel(agent), None, body.clone());
    }
}

/// Bus trouble must never abort gate post-processing.
fn post(state: &DaemonState, channel: &str, state_node_id: Option<&str>, body: String) {
    let sent = bus::post_message(
        state,
        BusSendRequest {
            channel: channel.to_string(),
            body,
            from_agent: Some(SELF_HEAL_AGENT.to_string()),
            state_node_id: state_node_id.map(str::to_string),
            pinned: false,
        },
    );
    if let Err(err) = sent {
        warn!(channel, error = %err, "failed to post self-heal message");
    }
}

/// `Failed` covers an errored turn of a process that is still running, so liveness is the pid.
fn is_live(agent: &RuntimeAgentInfo) -> bool {
    agent.pid.is_some() && agent.status != AgentStatus::Stopped
}

/// Best-effort delivery to a live agent's stdin; the DM is the durable copy.
async fn deliver_prompt(
    state: &DaemonState,
    diagnostic: &GateDiagnostic,
    attempt: u32,
    max_attempts: u32,
    prompt: &str,
) -> bool {
    let agent_id = diagnostic.agent_id.as_str();
    let workspace_id = diagnostic.workspace_id.as_str();
    let failed_state_id = diagnostic.state_node_id.as_str();
    match state.runtime.get_agent(agent_id).await {
        Some(agent) if is_live(&agent) => {}
        _ => {
            close_prompt(state, workspace_id, |p| {
                p.failed_state_id == failed_state_id
            })
            .await;
            return false;
        }
    }

    // Opened before the write, so that not even an instant answer can be missed.
    let prompt_record = OpenPrompt {
        agent_id: agent_id.to_string(),
        workspace_id: workspace_id.to_string(),
        failed_state_id: failed_state_id.to_string(),
        attempt,
        max_attempts,
    };
    open_prompt(state, prompt_record).await;

    // Spawned so that giving up on the wait cannot cut an NDJSON line in half.
    let runtime = state.runtime.clone();
    let (agent, text) = (agent_id.to_string(), prompt.to_string());
    let write = tokio::spawn(async move { runtime.send_prompt(&agent, &text).await });
    match tokio::time::timeout(PROMPT_DELIVERY_TIMEOUT, write).await {
        Ok(Ok(Ok(()))) => return true,
        Ok(Ok(Err(err))) => debug!(agent_id, error = %err, "self-heal prompt not delivered"),
        Ok(Err(err)) => warn!(agent_id, error = %err, "self-heal prompt task failed"),
        Err(_) => {
            // Stays open: the write completes once the agent reads its input again.
            warn!(
                agent_id,
                "agent is not reading stdin; self-heal prompt left pending"
            );
            return false;
        }
    }
    close_prompt(state, workspace_id, |p| {
        p.failed_state_id == failed_state_id
    })
    .await;
    false
}
