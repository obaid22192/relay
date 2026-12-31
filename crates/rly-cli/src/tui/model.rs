//! Dashboard state: built from a `DashboardSnapshot`, kept current by `DaemonEvent`s.
//! No terminal, no network.

use std::collections::BTreeMap;
use std::time::Duration;

use rly_core::{
    AgentStatus, AgentTelemetry, ComputeProfile, DaemonEvent, DashboardSnapshot, EffortLevel,
    PendingApproval, RuntimeAgentInfo, SelfHealPhase, SelfHealStatus, SemanticAlert, StateNode,
    StreamEvent, TeamBlueprint, WorkspaceRecord,
};

use crate::format::restored_agents;

/// Context gauge thresholds of agents without a known context policy.
const DEFAULT_THRESHOLDS: (f64, f64) = (0.70, 0.85);
const ALERTS_KEPT: usize = 50;
const ACTIVITY_CHARS: usize = 300;

/// What one refetch brings back.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub snapshot: DashboardSnapshot,
    /// Alerts that are new since the previous fetch.
    pub alerts: Vec<SemanticAlert>,
    /// Present when the active team changed.
    pub team: Option<TeamBlueprint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    /// A single frame for `--snapshot`; there is no event stream.
    OneShot,
    Connecting,
    Live,
    Disconnected {
        /// Failed attempts in a row, counting the loss of the connection itself.
        attempt: u32,
    },
}

impl Connection {
    /// The state after the socket closed or could not be opened.
    pub fn lost(self) -> Self {
        match self {
            Self::Disconnected { attempt } => Self::Disconnected {
                attempt: attempt.saturating_add(1),
            },
            _ => Self::Disconnected { attempt: 1 },
        }
    }

    /// Wait before the next attempt: 0.5 s doubling up to 10 s.
    pub fn retry_delay(self) -> Duration {
        match self {
            Self::Disconnected { attempt } => {
                let doublings = attempt.saturating_sub(1).min(5);
                Duration::from_millis(500 << doublings).min(Duration::from_secs(10))
            }
            _ => Duration::ZERO,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Agents,
    Dag,
    Gate,
    Approvals,
}

impl Panel {
    const ALL: [Self; 4] = [Self::Agents, Self::Dag, Self::Gate, Self::Approvals];

    pub fn next(self) -> Self {
        self.step(1)
    }

    pub fn previous(self) -> Self {
        self.step(Self::ALL.len() - 1)
    }

    fn step(self, by: usize) -> Self {
        let at = Self::ALL.iter().position(|p| *p == self).unwrap_or(0);
        Self::ALL[(at + by) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    pub text: String,
    pub at_ms: u64,
    /// More text of the same message may follow.
    streaming: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub text: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputeForm {
    pub agent_id: String,
    pub cli: String,
    pub model: String,
    pub effort: EffortLevel,
    /// 0 = CLI, 1 = model, 2 = effort.
    pub field: usize,
}

pub const EFFORTS: [EffortLevel; 6] = [
    EffortLevel::None,
    EffortLevel::Low,
    EffortLevel::Medium,
    EffortLevel::High,
    EffortLevel::XHigh,
    EffortLevel::Max,
];

/// A change the operator asked for, not sent before it is confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Handoff {
        agent_id: String,
    },
    Compute {
        agent_id: String,
        compute: ComputeProfile,
    },
    /// `workspace` is the id and name; everything verified when omitted.
    Promote {
        workspace: Option<(String, String)>,
        /// The branch the operator was shown, which may no longer be the daemon's default.
        target_branch: String,
    },
    GateRun,
    Resolve {
        approval_id: String,
        agent_id: String,
        approve: bool,
    },
}

impl Action {
    /// Imperative description, e.g. for "<description>?" and "<description>: done".
    pub fn describe(&self) -> String {
        match self {
            Self::Handoff { agent_id } => {
                format!("Hand off {agent_id} (checkpoint, brief, restart)")
            }
            Self::Compute { agent_id, compute } => format!(
                "Restart {agent_id} on {}/{} [{}]",
                compute.cli, compute.model, compute.effort
            ),
            Self::Promote {
                workspace: None,
                target_branch,
            } => format!("Promote everything verified to {target_branch}"),
            Self::Promote {
                workspace: Some((_, name)),
                target_branch,
            } => format!("Promote workspace {name} to {target_branch}"),
            Self::GateRun => "Run the Shadow Gate".to_string(),
            Self::Resolve {
                approval_id,
                agent_id,
                approve,
            } => format!(
                "{} request {} of {agent_id}",
                if *approve { "Approve" } else { "Reject" },
                crate::format::short_id(approval_id)
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modal {
    Help,
    /// Full-screen detail of the selected row, scrolled down by this many lines.
    Detail {
        scroll: usize,
    },
    Confirm(Action),
    /// Promote one workspace (id, name) or everything.
    PromoteScope {
        workspace: (String, String),
        target_branch: String,
    },
    Compute(ComputeForm),
}

/// A row of the agents panel.
#[derive(Debug, Clone, Copy)]
pub enum AgentRow<'a> {
    Known(&'a RuntimeAgentInfo),
    /// Not started since `rlyd` was: only its stored totals are known.
    Restored(&'a AgentTelemetry),
}

impl<'a> AgentRow<'a> {
    pub fn id(self) -> &'a String {
        match self {
            Self::Known(agent) => &agent.agent_id,
            Self::Restored(telemetry) => &telemetry.agent_id,
        }
    }

    pub fn workspace_id(self) -> &'a str {
        match self {
            Self::Known(agent) => &agent.workspace_id,
            Self::Restored(telemetry) => &telemetry.workspace_id,
        }
    }

    pub fn compute(self) -> &'a ComputeProfile {
        match self {
            Self::Known(agent) => &agent.compute,
            Self::Restored(telemetry) => &telemetry.compute,
        }
    }

    pub fn status(self) -> AgentStatus {
        match self {
            Self::Known(agent) => agent.status,
            Self::Restored(_) => AgentStatus::Stopped,
        }
    }
}

/// The row the detail pane describes.
#[derive(Debug, Clone, Copy)]
pub enum Selected<'a> {
    Agent(AgentRow<'a>),
    State(&'a StateNode),
    Approval(&'a PendingApproval),
    Nothing,
}

#[derive(Debug, Clone)]
pub struct Model {
    pub snapshot: DashboardSnapshot,
    /// Oldest first.
    pub alerts: Vec<SemanticAlert>,
    pub activity: BTreeMap<String, Activity>,
    thresholds: BTreeMap<String, (f64, f64)>,
    pub connection: Connection,
    pub focus: Panel,
    selected_agent: Option<String>,
    selected_state: Option<String>,
    selected_gate_state: Option<String>,
    selected_approval: Option<String>,
    /// The last fully fetched state (its report is not shortened).
    pub full_state: Option<StateNode>,
    pub modal: Option<Modal>,
    /// Enter does not confirm before this many milliseconds (second value) have passed since the
    /// given time.
    pub enter_guard: (u64, u64),
    pub message: Option<Message>,
    /// Actions sent to the daemon and not answered yet.
    pub in_flight: Vec<Action>,
    pub now_ms: u64,
}

impl Model {
    pub fn new(fetched: Fetched, connection: Connection, now_ms: u64) -> Self {
        let mut model = Self {
            snapshot: fetched.snapshot.clone(),
            alerts: Vec::new(),
            activity: BTreeMap::new(),
            thresholds: BTreeMap::new(),
            connection,
            focus: Panel::Agents,
            selected_agent: None,
            selected_state: None,
            selected_gate_state: None,
            selected_approval: None,
            full_state: None,
            modal: None,
            enter_guard: (0, 0),
            message: None,
            in_flight: Vec::new(),
            now_ms,
        };
        model.apply_fetched(fetched);
        model
    }

    pub fn apply_fetched(&mut self, fetched: Fetched) {
        let previous = std::mem::replace(&mut self.snapshot, fetched.snapshot);
        // Telemetry events are applied without a refetch, so one may be newer than a snapshot
        // that was already on its way.
        for old in previous.status.telemetry {
            if let Some(new) = self.telemetry_mut(&old.agent_id) {
                if old.updated_at_ms > new.updated_at_ms {
                    *new = old;
                }
            }
        }
        for alert in fetched.alerts {
            self.add_alert(alert);
        }
        if let Some(team) = fetched.team {
            self.thresholds = team
                .agents
                .into_iter()
                .filter_map(|spec| {
                    let policy = spec.context_policy?;
                    let ratio = |value: f32| f64::from(value);
                    Some((spec.name, (ratio(policy.warn_at), ratio(policy.compact_at))))
                })
                .collect();
        }
    }

    /// Apply one event. Returns whether the snapshot has to be fetched again to show its effect.
    pub fn apply_event(&mut self, event: DaemonEvent) -> bool {
        match event {
            DaemonEvent::AgentStream { agent_id, stream } => {
                self.record_activity(agent_id, stream);
                false
            }
            // Carries everything that is shown of it.
            DaemonEvent::TelemetryUpdate { telemetry } => {
                let status = telemetry.status;
                let agent = self
                    .snapshot
                    .status
                    .agents
                    .iter_mut()
                    .find(|a| a.agent_id == telemetry.agent_id);
                let Some(agent) = agent else {
                    return true;
                };
                agent.status = status;
                match self.telemetry_mut(&telemetry.agent_id) {
                    Some(known) => {
                        *known = telemetry;
                        false
                    }
                    None => true,
                }
            }
            DaemonEvent::SemanticAlert { alert } => {
                self.add_alert(alert);
                false
            }
            DaemonEvent::BusMessage { .. } => false,
            DaemonEvent::GateRunStarted {
                state_ids,
                started_at_ms,
            } => {
                let activity = &mut self.snapshot.gate_activity;
                activity.running = true;
                activity.started_at_ms = Some(started_at_ms);
                activity.state_ids = state_ids;
                true
            }
            DaemonEvent::GateUpdate { .. } => {
                self.snapshot.gate_activity = Default::default();
                true
            }
            DaemonEvent::ApprovalRequired { approval } => {
                let pending = &mut self.snapshot.status.pending_approvals;
                match pending.iter_mut().find(|known| known.id == approval.id) {
                    // Sent again with the error when an approved action failed.
                    Some(known) => *known = approval,
                    None => pending.push(approval),
                }
                true
            }
            DaemonEvent::ApprovalResolved { approval } => {
                self.snapshot
                    .status
                    .pending_approvals
                    .retain(|known| known.id != approval.id);
                true
            }
            DaemonEvent::SelfHeal { status } => {
                let agents = &mut self.snapshot.self_heal.agents;
                agents.retain(|known| known.agent_id != status.agent_id);
                agents.push(status);
                true
            }
            DaemonEvent::StateNodeCreated { node } => {
                if self.node(&node.id).is_none() {
                    self.snapshot.nodes.push(node);
                    self.snapshot.nodes_total += 1;
                }
                true
            }
            DaemonEvent::WorkspaceUpdated { workspace } => {
                let known = &mut self.snapshot.workspaces;
                match known.iter_mut().find(|w| w.id == workspace.id) {
                    Some(old) => *old = workspace,
                    None => known.push(workspace),
                }
                true
            }
            DaemonEvent::HandoffCompleted { .. }
            | DaemonEvent::LeaseUpdated { .. }
            | DaemonEvent::Promoted { .. } => true,
            DaemonEvent::DaemonShuttingDown { pid } => {
                self.message = Some(Message {
                    text: format!("rlyd (pid {pid}) is shutting down"),
                    is_error: true,
                });
                false
            }
        }
    }

    fn telemetry_mut(&mut self, agent_id: &str) -> Option<&mut AgentTelemetry> {
        self.snapshot
            .status
            .telemetry
            .iter_mut()
            .find(|t| t.agent_id == agent_id)
    }

    fn add_alert(&mut self, alert: SemanticAlert) {
        if let Err(at) = self.alerts.binary_search_by(|a| a.id.cmp(&alert.id)) {
            self.alerts.insert(at, alert);
        }
        let surplus = self.alerts.len().saturating_sub(ALERTS_KEPT);
        self.alerts.drain(..surplus);
    }

    fn record_activity(&mut self, agent_id: String, stream: StreamEvent) {
        let mut streaming = false;
        let text = match stream {
            StreamEvent::AssistantText { text, is_delta } => {
                streaming = is_delta;
                match self.activity.get(&agent_id) {
                    Some(last) if is_delta && last.streaming => format!("{}{text}", last.text),
                    _ => text,
                }
            }
            StreamEvent::ToolUse {
                tool_name, input, ..
            } => {
                let target = ["file_path", "path", "command", "pattern", "TargetFile"]
                    .iter()
                    .find_map(|key| input.get(key)?.as_str());
                match target {
                    Some(target) => format!("tool {tool_name}: {target}"),
                    None => format!("tool {tool_name}"),
                }
            }
            StreamEvent::ToolResult {
                content,
                is_error: true,
                ..
            } => format!("tool failed: {content}"),
            StreamEvent::TurnComplete {
                result_text,
                is_error,
                ..
            } => {
                let outcome = if is_error { "turn failed" } else { "turn done" };
                match result_text {
                    Some(text) => format!("{outcome}: {text}"),
                    None => outcome.to_string(),
                }
            }
            StreamEvent::SessionInit { .. } => "session started".to_string(),
            StreamEvent::Error { message, .. } => format!("error: {message}"),
            StreamEvent::Exited { exit_code } => match exit_code {
                Some(code) => format!("exited with code {code}"),
                None => "exited".to_string(),
            },
            StreamEvent::ToolResult { .. } | StreamEvent::Usage { .. } => return,
        };
        // Of a long message the newest part says what the agent is doing now.
        let surplus = text.chars().count().saturating_sub(ACTIVITY_CHARS);
        self.activity.insert(
            agent_id,
            Activity {
                text: text.chars().skip(surplus).collect(),
                at_ms: self.now_ms,
                streaming,
            },
        );
    }

    // --- Lookups ---------------------------------------------------------------------------

    pub fn node(&self, id: &str) -> Option<&StateNode> {
        self.snapshot.nodes.iter().find(|n| n.id == id)
    }

    pub fn telemetry(&self, agent_id: &str) -> Option<&AgentTelemetry> {
        self.snapshot
            .status
            .telemetry
            .iter()
            .find(|t| t.agent_id == agent_id)
    }

    /// The agents of the runtime, then those `rlyd` only remembers.
    pub fn agent_rows(&self) -> Vec<AgentRow<'_>> {
        let status = &self.snapshot.status;
        let known = status.agents.iter().map(AgentRow::Known);
        let restored = restored_agents(status).map(AgentRow::Restored);
        known.chain(restored).collect()
    }

    pub fn workspace(&self, id: &str) -> Option<&WorkspaceRecord> {
        self.snapshot.workspaces.iter().find(|w| w.id == id)
    }

    /// Handoffs of the agent over all runs of `rlyd`; the runtime's own count starts at 0 again.
    pub fn handoffs(&self, row: AgentRow) -> u32 {
        match (self.telemetry(row.id()), row) {
            (Some(telemetry), _) | (None, AgentRow::Restored(telemetry)) => telemetry.handoff_count,
            (None, AgentRow::Known(agent)) => agent.handoff_count,
        }
    }

    /// `(warn, compact)` as fractions of the context window.
    pub fn thresholds(&self, agent_id: &str) -> (f64, f64) {
        self.thresholds
            .get(agent_id)
            .copied()
            .unwrap_or(DEFAULT_THRESHOLDS)
    }

    /// The agent's self-heal loop unless it ended well.
    pub fn open_self_heal(&self, agent_id: &str) -> Option<&SelfHealStatus> {
        self.snapshot
            .self_heal
            .agents
            .iter()
            .find(|h| h.agent_id == agent_id && h.phase != SelfHealPhase::Healed)
    }

    pub fn workspace_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.workspace(id).map_or(id, |w| w.name.as_str())
    }

    pub fn approvals(&self) -> Vec<&PendingApproval> {
        let pending = &self.snapshot.status.pending_approvals;
        pending.iter().filter(|a| !a.resolved).collect()
    }

    /// Selectable rows of the gate panel: the queue in order, then the newest failures and the
    /// newest conflicts.
    pub fn gate_rows(&self) -> Vec<&StateNode> {
        let gate = &self.snapshot.status.gate;
        let mut failed: Vec<_> = gate.failed_nodes.iter().collect();
        let mut conflicts: Vec<_> = gate.conflict_nodes.iter().collect();
        for group in [&mut failed, &mut conflicts] {
            group.sort_by_key(|n| std::cmp::Reverse(n.timestamp_ms));
        }
        let queue = gate.queued_nodes.iter();
        queue.chain(failed).chain(conflicts).collect()
    }

    // --- Selection -------------------------------------------------------------------------

    pub fn agent_index(&self) -> usize {
        let rows = self.agent_rows();
        position(rows.iter().map(|r| r.id()), self.selected_agent.as_ref())
    }

    /// Index into the DAG rows, newest first.
    pub fn state_index(&self) -> usize {
        let ids = self.snapshot.nodes.iter().rev().map(|n| &n.id);
        position(ids, self.selected_state.as_ref())
    }

    pub fn gate_index(&self) -> usize {
        let rows = self.gate_rows();
        position(
            rows.iter().map(|n| &n.id),
            self.selected_gate_state.as_ref(),
        )
    }

    pub fn approval_index(&self) -> usize {
        let rows = self.approvals();
        position(rows.iter().map(|a| &a.id), self.selected_approval.as_ref())
    }

    pub fn selected_agent(&self) -> Option<AgentRow<'_>> {
        self.agent_rows().get(self.agent_index()).copied()
    }

    pub fn selected_approval(&self) -> Option<&PendingApproval> {
        self.approvals().get(self.approval_index()).copied()
    }

    /// The row the focused panel points at.
    pub fn selected(&self) -> Selected<'_> {
        match self.focus {
            Panel::Agents => self.selected_agent().map(Selected::Agent),
            Panel::Dag => self
                .snapshot
                .nodes
                .iter()
                .rev()
                .nth(self.state_index())
                .map(Selected::State),
            Panel::Gate => self
                .gate_rows()
                .get(self.gate_index())
                .copied()
                .map(Selected::State),
            Panel::Approvals => self.selected_approval().map(Selected::Approval),
        }
        .unwrap_or(Selected::Nothing)
    }

    /// Move the focused panel's selection. The selection sticks to the row, not to its position,
    /// except on the newest state: there the DAG keeps following new ones.
    pub fn move_selection(&mut self, by: isize) {
        fn pick<'a>(
            ids: impl Iterator<Item = &'a String>,
            at: usize,
            by: isize,
        ) -> (usize, Option<String>) {
            let ids: Vec<_> = ids.collect();
            let to = at
                .saturating_add_signed(by)
                .min(ids.len().saturating_sub(1));
            (to, ids.get(to).map(|id| (*id).clone()))
        }
        match self.focus {
            Panel::Agents => {
                let rows = self.agent_rows();
                let picked = pick(rows.iter().map(|r| r.id()), self.agent_index(), by).1;
                self.selected_agent = picked;
            }
            Panel::Dag => {
                let ids = self.snapshot.nodes.iter().rev().map(|n| &n.id);
                let (to, id) = pick(ids, self.state_index(), by);
                self.selected_state = id.filter(|_| to > 0);
            }
            Panel::Gate => {
                let rows = self.gate_rows();
                let picked = pick(rows.iter().map(|n| &n.id), self.gate_index(), by).1;
                self.selected_gate_state = picked;
            }
            Panel::Approvals => {
                let rows = self.approvals();
                let picked = pick(rows.iter().map(|a| &a.id), self.approval_index(), by).1;
                self.selected_approval = picked;
            }
        }
    }
}

fn position<'a>(mut ids: impl Iterator<Item = &'a String>, wanted: Option<&String>) -> usize {
    wanted
        .and_then(|wanted| ids.position(|id| id == wanted))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fixture::{alert, busy_model, empty_snapshot, fetched, node, NOW_MS};
    use rly_core::{AgentStatus, ContextPolicy, GateRunOutcome, PromoteResult, VerificationState};
    use serde_json::json;

    fn stream(agent_id: &str, stream: StreamEvent) -> DaemonEvent {
        DaemonEvent::AgentStream {
            agent_id: agent_id.to_string(),
            stream,
        }
    }

    #[test]
    fn agent_stream_feeds_the_activity_line_without_a_refetch() {
        let mut model = busy_model();
        let delta = |text: &str| StreamEvent::AssistantText {
            text: text.to_string(),
            is_delta: true,
        };
        assert!(!model.apply_event(stream("worker-a", delta("Reading "))));
        assert!(!model.apply_event(stream("worker-a", delta("the session code"))));
        assert_eq!(model.activity["worker-a"].text, "Reading the session code");

        let tool = StreamEvent::ToolUse {
            tool_name: "Edit".to_string(),
            tool_use_id: None,
            input: json!({ "file_path": "src/auth.rs" }),
        };
        assert!(!model.apply_event(stream("worker-a", tool)));
        assert_eq!(model.activity["worker-a"].text, "tool Edit: src/auth.rs");

        // A new message does not continue the one before the tool call.
        model.apply_event(stream("worker-a", delta("Done")));
        assert_eq!(model.activity["worker-a"].text, "Done");

        model.apply_event(stream("worker-a", delta(&"x".repeat(1000))));
        assert_eq!(
            model.activity["worker-a"].text.chars().count(),
            ACTIVITY_CHARS
        );
    }

    #[test]
    fn telemetry_updates_in_place_and_survives_an_older_snapshot() {
        let mut model = busy_model();
        let before = model.snapshot.clone();
        let mut telemetry = model.telemetry("worker-a").unwrap().clone();
        telemetry.utilization = 0.91;
        telemetry.status = AgentStatus::Idle;
        telemetry.updated_at_ms += 10;
        assert!(!model.apply_event(DaemonEvent::TelemetryUpdate {
            telemetry: telemetry.clone()
        }));
        assert_eq!(model.telemetry("worker-a").unwrap().utilization, 0.91);
        assert_eq!(
            model.selected_agent().unwrap().status(),
            AgentStatus::Idle,
            "the agent row follows"
        );

        model.apply_fetched(fetched(before));
        assert_eq!(model.telemetry("worker-a").unwrap().utilization, 0.91);

        telemetry.agent_id = "someone-new".to_string();
        assert!(model.apply_event(DaemonEvent::TelemetryUpdate { telemetry }));
    }

    #[test]
    fn gate_events_switch_the_activity_and_ask_for_a_refetch() {
        let mut model = busy_model();
        assert!(model.apply_event(DaemonEvent::GateRunStarted {
            state_ids: vec!["s1".to_string()],
            started_at_ms: 5,
        }));
        let activity = &model.snapshot.gate_activity;
        assert!(activity.running);
        assert_eq!(activity.started_at_ms, Some(5));
        assert_eq!(activity.state_ids, ["s1"]);

        assert!(model.apply_event(DaemonEvent::GateUpdate {
            outcome: GateRunOutcome {
                processed: Vec::new(),
                shadow_main_tree_sha: "t".to_string(),
                not_run: Vec::new(),
            },
        }));
        assert!(!model.snapshot.gate_activity.running);
    }

    #[test]
    fn approvals_states_workspaces_and_self_heal_show_up_at_once() {
        let mut model = busy_model();
        let mut approval = model.approvals()[0].clone();
        assert!(model.apply_event(DaemonEvent::ApprovalResolved {
            approval: approval.clone()
        }));
        assert!(model.approvals().is_empty());
        approval.id = "01JAPPROVAL2".to_string();
        for _ in 0..2 {
            assert!(model.apply_event(DaemonEvent::ApprovalRequired {
                approval: approval.clone()
            }));
        }
        assert_eq!(model.approvals().len(), 1);
        let mut failed = approval.clone();
        failed.reason.push_str("\n[Relay] approved, but it failed");
        model.apply_event(DaemonEvent::ApprovalRequired { approval: failed });
        assert_eq!(model.approvals().len(), 1);
        assert!(model.approvals()[0].reason.ends_with("it failed"));

        let total = model.snapshot.nodes_total;
        let created = node("01JNEWSTATE", "ws-a", &[]);
        for _ in 0..2 {
            assert!(model.apply_event(DaemonEvent::StateNodeCreated {
                node: created.clone()
            }));
        }
        assert_eq!(model.snapshot.nodes_total, total + 1);

        let mut workspace = model.snapshot.workspaces[0].clone();
        workspace.name = "renamed".to_string();
        assert!(model.apply_event(DaemonEvent::WorkspaceUpdated {
            workspace: workspace.clone()
        }));
        assert_eq!(model.workspace_name(&workspace.id), "renamed");

        let mut heal = model.open_self_heal("worker-b").unwrap().clone();
        heal.phase = SelfHealPhase::Healed;
        assert!(model.apply_event(DaemonEvent::SelfHeal { status: heal }));
        assert!(model.open_self_heal("worker-b").is_none());
    }

    #[test]
    fn remaining_events_only_refetch_or_only_report() {
        let mut model = busy_model();
        assert!(model.apply_event(DaemonEvent::Promoted {
            result: PromoteResult {
                commit_sha: "c".to_string(),
                branch: "main".to_string(),
                tree_sha: "t".to_string(),
                promoted_state_ids: Vec::new(),
                trailers: Vec::new(),
            },
        }));
        assert!(model.apply_event(DaemonEvent::LeaseUpdated {
            workspace_id: "ws-a".to_string(),
            agent_id: "worker-a".to_string(),
            file_path: "a.rs".to_string(),
            leases: Vec::new(),
        }));
        assert!(!model.apply_event(DaemonEvent::DaemonShuttingDown { pid: 7 }));
        assert!(model.message.unwrap().text.contains("shutting down"));
    }

    #[test]
    fn alerts_are_kept_once_in_order_and_bounded() {
        let mut model = Model::new(fetched(empty_snapshot()), Connection::Live, NOW_MS);
        assert!(!model.apply_event(DaemonEvent::SemanticAlert { alert: alert("b") }));
        // The refetch brings the event's alert again, and one the event stream missed.
        let mut again = fetched(empty_snapshot());
        again.alerts = vec![alert("a"), alert("b")];
        model.apply_fetched(again);
        let ids =
            |model: &Model| -> Vec<String> { model.alerts.iter().map(|a| a.id.clone()).collect() };
        assert_eq!(ids(&model), ["a", "b"]);
        for n in 0..ALERTS_KEPT {
            model.apply_event(DaemonEvent::SemanticAlert {
                alert: alert(&format!("c{n:03}")),
            });
        }
        assert_eq!(model.alerts.len(), ALERTS_KEPT);
        assert_eq!(ids(&model)[0], "c000");
    }

    #[test]
    fn thresholds_come_from_the_active_blueprint() {
        let mut model = busy_model();
        assert_eq!(model.thresholds("worker-a"), (0.70, 0.85));
        let mut update = fetched(model.snapshot.clone());
        update.team = Some(
            serde_json::from_value(json!({
                "team": { "name": "squad", "mode": "autonomous" },
                "agents": [{
                    "name": "worker-a", "role": "worker", "cli": "claude",
                    "default_model": "haiku", "default_effort": "low",
                    "context_policy": ContextPolicy {
                        warn_at: 0.5, compact_at: 0.75, strategy: String::new(),
                    }
                }]
            }))
            .unwrap(),
        );
        model.apply_fetched(update);
        assert_eq!(model.thresholds("worker-a"), (0.5, 0.75));
        assert_eq!(model.thresholds("worker-b"), (0.70, 0.85));
    }

    #[test]
    fn connection_backs_off_until_it_is_live_again() {
        let mut connection = Connection::Live;
        let mut delays = Vec::new();
        for _ in 0..7 {
            connection = connection.lost();
            delays.push(connection.retry_delay().as_millis());
        }
        assert_eq!(delays, [500, 1000, 2000, 4000, 8000, 10_000, 10_000]);
        assert_eq!(connection, Connection::Disconnected { attempt: 7 });
        assert_eq!(
            Connection::Live.lost(),
            Connection::Disconnected { attempt: 1 },
            "a connection that worked starts over"
        );
        assert_eq!(Connection::Connecting.lost().retry_delay().as_millis(), 500);
    }

    #[test]
    fn selection_sticks_to_the_row_and_the_top_of_the_dag_follows_new_states() {
        let mut model = busy_model();
        model.focus = Panel::Dag;
        let push = |model: &mut Model, id: &str| {
            model.apply_event(DaemonEvent::StateNodeCreated {
                node: node(id, "ws-a", &[]),
            });
        };
        push(&mut model, "01JZ1");
        let selected = |model: &Model| match model.selected() {
            Selected::State(node) => node.id.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(selected(&model), "01JZ1");

        model.move_selection(1);
        let held = selected(&model);
        push(&mut model, "01JZ2");
        assert_eq!(selected(&model), held);

        model.move_selection(-100);
        push(&mut model, "01JZ3");
        assert_eq!(selected(&model), "01JZ3");
        model.move_selection(10_000);
        assert_eq!(selected(&model), model.snapshot.nodes[0].id);
    }

    #[test]
    fn selection_on_an_empty_daemon_is_nothing() {
        let mut model = Model::new(fetched(empty_snapshot()), Connection::Live, NOW_MS);
        for _ in 0..4 {
            model.move_selection(1);
            assert!(matches!(model.selected(), Selected::Nothing));
            model.focus = model.focus.next();
        }
        assert_eq!(model.focus, Panel::Agents);
        assert_eq!(model.focus.previous(), Panel::Approvals);
    }

    #[test]
    fn gate_rows_are_the_queue_then_the_newest_failures() {
        let mut model = busy_model();
        let gate = &mut model.snapshot.status.gate;
        let mut older = gate.failed_nodes[0].clone();
        older.id = "01JOLDFAIL".to_string();
        older.timestamp_ms -= 1000;
        gate.failed_nodes.insert(0, older);
        let rows = model.gate_rows();
        assert_eq!(rows[0].verification, VerificationState::Queued);
        assert_eq!(rows.last().unwrap().id, "01JOLDFAIL");
    }
}
