use std::collections::HashSet;
use std::sync::Arc;

use rly_core::{
    new_ulid, now_ms, AgentMessage, BusMessagesQuery, BusSendRequest, Caller, DaemonEvent,
    HookPreEditRequest, HookPreEditResponse, LeaseCollision, Result, RlyError, CHANNEL_AST_ALERTS,
    CHANNEL_TEAM_DECISIONS, SOFT_LEASE_AGENT,
};
use rly_gate::SHADOW_GATE_AGENT;
use tracing::warn;

use crate::leases;
use crate::selfheal::{direct_channel_agent, SELF_HEAL_AGENT};
use crate::state::DaemonState;
use crate::telemetry::CONTEXT_POLICY_AGENT;
use crate::text::{is_invisible, one_line};

const MAX_RECENT_AST_ALERTS: usize = 20;

/// How long a note that somebody posted to `#ast-alerts` is shown before every edit. After that,
/// only before edits of a file that it names.
const NOTE_SHOWN_MS: u64 = 30 * 60 * 1000;

/// Sender of a message that names none.
const OPERATOR: &str = "operator";

/// The senders that are not agents: the operator, and the parts of Relay that post on their own.
const RESERVED_SENDERS: [&str; 5] = [
    OPERATOR,
    CONTEXT_POLICY_AGENT,
    SELF_HEAL_AGENT,
    SOFT_LEASE_AGENT,
    SHADOW_GATE_AGENT,
];

/// Whether an agent may post as `sender`: not as one of [`RESERVED_SENDERS`], and not under a name
/// that looks like one where messages are shown, as `[sender] body`.
pub fn is_agent_sender(sender: &str) -> bool {
    let name = sender.trim();
    let unclear =
        |c: char| matches!(c, '[' | ']') || is_invisible(c) || (c.is_whitespace() && c != ' ');
    !name.is_empty()
        && !sender.contains(unclear)
        && !RESERVED_SENDERS
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

/// Whether `req` asks for a pinned message: one that Relay puts before every agent as a decision
/// it must obey (the prompt of a new process, a handoff brief, the context of an edit).
pub fn is_pin(req: &BusSendRequest) -> bool {
    req.pinned || req.channel.trim() == CHANNEL_TEAM_DECISIONS
}

/// Persist a message to `rly-bus` in `.relay/relay.db` and broadcast it to WebSocket subscribers.
///
/// What an agent sends goes through [`DaemonState::send_on_bus`], which holds its pins for the
/// operator.
///
/// Messages sent to `#team-decisions` are automatically pinned (`pinned = true`). A pinned message
/// is kept on one line: the runtime copies it into the system prompt of a handoff as it is, where a
/// second line could pass for a decision of its own.
pub fn post_message(state: &DaemonState, req: BusSendRequest) -> Result<AgentMessage> {
    let channel = req.channel.trim();
    if channel.is_empty() {
        return Err(RlyError::InvalidArgument(
            "bus message channel cannot be empty".to_string(),
        ));
    }
    let pinned = is_pin(&req);
    let body = if pinned {
        one_line(&req.body)
    } else {
        req.body.trim().to_string()
    };
    if body.is_empty() {
        return Err(RlyError::InvalidArgument(
            "bus message body cannot be empty".to_string(),
        ));
    }

    let msg = AgentMessage {
        id: new_ulid(),
        channel: channel.to_string(),
        from_agent: req
            .from_agent
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| OPERATOR.to_string()),
        state_node_id: req.state_node_id.unwrap_or_default(),
        pinned,
        body,
        timestamp_ms: now_ms(),
    };

    publish(state, msg.clone())?;
    Ok(msg)
}

/// Persist an already-built message and broadcast it to WebSocket subscribers.
pub(crate) fn publish(state: &DaemonState, message: AgentMessage) -> Result<()> {
    state.store.insert_message(&message)?;
    state.broadcast(DaemonEvent::BusMessage { message });
    Ok(())
}

/// Read persisted `rly-bus` messages, optionally filtered by channel and/or `since_id`.
pub fn read_messages(state: &DaemonState, query: &BusMessagesQuery) -> Result<Vec<AgentMessage>> {
    let channel = query
        .channel
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let since_id = query
        .since_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    state.store.list_messages_since(channel, since_id)
}

/// [`read_messages`] as `caller` may read them: no direct channel but its own
/// (`auth::check_bus_read`).
pub fn read_messages_for(
    state: &DaemonState,
    caller: &Caller,
    query: &BusMessagesQuery,
) -> Result<Vec<AgentMessage>> {
    let mut messages = read_messages(state, query)?;
    messages.retain(|message| {
        direct_channel_agent(&message.channel).is_none_or(|agent_id| caller.is(agent_id))
    });
    Ok(messages)
}

/// Handle `POST /api/v1/hook/pre-edit` / `hook.pre_edit`.
pub async fn pre_edit_hook(
    state: &Arc<DaemonState>,
    req: HookPreEditRequest,
) -> Result<HookPreEditResponse> {
    // An agent can be spawned into a workspace registered under another agent id; only the live
    // runtime knows that mapping.
    let agent = state.runtime.get_agent(req.agent_id.trim()).await;
    // `claude` reads the answer before its edit. `agy` cannot be told anything there: its hook
    // drops this answer, and asks again after the edit.
    let reader = agent
        .as_ref()
        .filter(|agent| agent.compute.cli.eq_ignore_ascii_case("claude"))
        .and_then(|agent| agent.pid);
    let hint = agent.map(|agent| agent.workspace_id);
    state
        .blocking(move |state| handle_pre_edit_hook(state, &req, hint.as_deref(), reader))
        .await
}

/// Check the prospective edit against other agents' soft leases and render the injectable context
/// block: `SEMANTIC ALERT` lines for its collisions, then pinned `#team-decisions` and those
/// recent `#ast-alerts` that the collisions do not already say.
///
/// `reader`: the process that will read the block, if that is known. It gets each warning once,
/// unless the edit is refused (`KNOWN-LIMITS.md` 4.4). The lists beside the block are complete.
fn handle_pre_edit_hook(
    state: &DaemonState,
    req: &HookPreEditRequest,
    workspace_hint: Option<&str>,
    reader: Option<u32>,
) -> Result<HookPreEditResponse> {
    // Leases are advisory: a failing index must never fail the agent's edit.
    let edit = leases::check_prospective_edit(state, req, workspace_hint).unwrap_or_else(|err| {
        warn!(agent_id = %req.agent_id, error = %err, "pre-edit lease check failed");
        None
    });

    let collides = edit.as_ref().is_some_and(|e| !e.collisions.is_empty());
    let allow = !state.config.semantic.block_on_collision || !collides;
    let reader = reader.filter(|_| allow);
    let is_news = |warning: String| {
        let tracker = &state.lease_tracker;
        reader.is_none_or(|pid| tracker.is_news(req.agent_id.trim(), pid, warning))
    };

    let team_decisions = state.store.list_pinned_decisions()?;
    let mut alerts = state.store.list_messages(Some(CHANNEL_AST_ALERTS))?;
    let file = edit.as_ref().map(|e| e.file_path.as_str());
    let file = file.or(req.file_path.as_deref());
    alerts.retain(|m| {
        m.from_agent == SOFT_LEASE_AGENT
            || now_ms().saturating_sub(m.timestamp_ms) < NOTE_SHOWN_MS
            || file.is_some_and(|file| names_file(&m.body, file))
    });
    let mut context_alerts = None;
    if let Some(edit) = &edit {
        // The agent's alerts about other files would only be noise.
        let ids = leases::alert_message_ids(state, &edit.target_agent_id, &edit.file_path)?;
        alerts.retain(|m| !ids.generated.contains(&m.id) || ids.active_for_edit.contains(&m.id));
        // Collisions are rendered on their own. The holder of a lease has none when it edits the
        // leased file: only its alert tells it about the other agent's coupled change.
        let mut said: HashSet<&str> = edit.collisions.iter().map(|c| c.message.as_str()).collect();
        let mut unsaid: Vec<AgentMessage> = alerts
            .iter()
            .filter(|m| {
                !ids.generated.contains(&m.id) || (said.insert(&m.body) && is_news(m.id.clone()))
            })
            .cloned()
            .collect();
        keep_most_recent(&mut unsaid);
        context_alerts = Some(unsaid);
    }
    keep_most_recent(&mut alerts);

    let context = format_pre_edit_context(
        req,
        &team_decisions,
        context_alerts.as_deref().unwrap_or(&alerts),
    );
    let collisions = edit.map(|e| e.collisions).unwrap_or_default();
    let warnings: Vec<&LeaseCollision> = collisions
        .iter()
        .filter(|collision| is_news(leases::warning_key(collision)))
        .collect();

    Ok(HookPreEditResponse {
        allow,
        alerts,
        team_decisions,
        injected_context: prepend_collisions(&warnings, context),
        collisions,
    })
}

fn keep_most_recent(alerts: &mut Vec<AgentMessage>) {
    let excess = alerts.len().saturating_sub(MAX_RECENT_AST_ALERTS);
    alerts.drain(..excess);
}

/// Whether `text` names `file`: by its path, or by the end of it from a folder or file name on.
fn names_file(text: &str, file: &str) -> bool {
    let plain = |path: &str| path.replace('\\', "/").to_lowercase();
    let file = plain(file.trim());
    let file = format!("/{}", file.trim_start_matches("./").trim_start_matches('/'));
    plain(text)
        .split(|c: char| c.is_whitespace() || "`'\"()[]{}<>,;:|*".contains(c))
        .map(|word| {
            word.trim_start_matches("./")
                .trim_end_matches(['.', '!', '?'])
        })
        .filter(|word| !word.is_empty())
        .any(|word| file.ends_with(&format!("/{word}")) || word.ends_with(&file))
}

fn prepend_collisions(collisions: &[&LeaseCollision], context: String) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(collisions.len());
    for collision in collisions {
        let line = one_line(&collision.message);
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    match (lines.is_empty(), context.is_empty()) {
        (true, _) => context,
        (false, true) => lines.join("\n"),
        (false, false) => format!("{}\n\n{context}", lines.join("\n")),
    }
}

/// `message` as agents are shown it: one line, so that no part of it looks like another message.
pub fn message_line(message: &AgentMessage) -> String {
    let sender = one_line(&message.from_agent).replace(['[', ']'], "");
    format!("- [{sender}] {}\n", one_line(&message.body))
}

fn format_pre_edit_context(
    req: &HookPreEditRequest,
    team_decisions: &[AgentMessage],
    alerts: &[AgentMessage],
) -> String {
    if team_decisions.is_empty() && alerts.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    out.push_str("=== RELAY PRE-EDIT CONTEXT ===\n");
    if let Some(ref file) = req.file_path {
        if !file.trim().is_empty() {
            out.push_str(&format!("Target-File: {}\n", file.trim()));
        }
    }

    if !team_decisions.is_empty() {
        out.push_str("\nPinned #team-decisions (MUST OBEY):\n");
        for dec in team_decisions {
            out.push_str(&message_line(dec));
        }
    }

    if !alerts.is_empty() {
        out.push_str("\nActive #ast-alerts:\n");
        for alert in alerts {
            out.push_str(&message_line(alert));
        }
    }

    out.push_str("=== END RELAY PRE-EDIT CONTEXT ===");
    out
}
