use rly_core::{
    new_ulid, now_ms, AgentMessage, BusMessagesQuery, BusSendRequest, DaemonEvent,
    HookPreEditRequest, HookPreEditResponse, Result, RlyError, CHANNEL_AST_ALERTS,
    CHANNEL_TEAM_DECISIONS,
};

use crate::state::DaemonState;

const MAX_RECENT_AST_ALERTS: usize = 20;

/// Persist a message to `rly-bus` in `.relay/relay.db` and broadcast it to WebSocket subscribers.
///
/// Messages sent to `#team-decisions` are automatically pinned (`pinned = true`).
pub fn post_message(state: &DaemonState, req: BusSendRequest) -> Result<AgentMessage> {
    let channel = req.channel.trim();
    if channel.is_empty() {
        return Err(RlyError::InvalidArgument(
            "bus message channel cannot be empty".to_string(),
        ));
    }
    let body = req.body.trim();
    if body.is_empty() {
        return Err(RlyError::InvalidArgument(
            "bus message body cannot be empty".to_string(),
        ));
    }

    let pinned = req.pinned || channel == CHANNEL_TEAM_DECISIONS;
    let msg = AgentMessage {
        id: new_ulid(),
        channel: channel.to_string(),
        from_agent: req
            .from_agent
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "operator".to_string()),
        state_node_id: req.state_node_id.unwrap_or_default(),
        pinned,
        body: body.to_string(),
        timestamp_ms: now_ms(),
    };

    state.store.insert_message(&msg)?;
    state.broadcast(DaemonEvent::BusMessage {
        message: msg.clone(),
    });
    Ok(msg)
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

/// Handle `POST /api/v1/hook/pre-edit`: return pinned `#team-decisions` and recent `#ast-alerts`
/// formatted into an injectable context block for ephemeral CLI hooks.
pub fn handle_pre_edit_hook(
    state: &DaemonState,
    req: &HookPreEditRequest,
) -> Result<HookPreEditResponse> {
    let team_decisions = state.store.list_pinned_decisions()?;
    let mut alerts = state.store.list_messages(Some(CHANNEL_AST_ALERTS))?;
    if alerts.len() > MAX_RECENT_AST_ALERTS {
        let start = alerts.len() - MAX_RECENT_AST_ALERTS;
        alerts = alerts.split_off(start);
    }

    let injected_context = format_pre_edit_context(req, &team_decisions, &alerts);

    Ok(HookPreEditResponse {
        allow: true,
        alerts,
        team_decisions,
        injected_context,
        collisions: Vec::new(),
    })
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
            out.push_str(&format!("- [{}] {}\n", dec.from_agent, dec.body));
        }
    }

    if !alerts.is_empty() {
        out.push_str("\nActive #ast-alerts:\n");
        for alert in alerts {
            out.push_str(&format!("- [{}] {}\n", alert.from_agent, alert.body));
        }
    }

    out.push_str("=== END RELAY PRE-EDIT CONTEXT ===");
    out
}
