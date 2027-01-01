//! What each agent did last, for a page or a TUI that is opened later (`KNOWN-LIMITS.md` 9.5).
//! In memory only, so it starts empty with each `rlyd`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use rly_core::{now_ms, AgentActivity, StreamEvent};
use serde_json::Value;

use crate::leases::lock;

/// Events kept of each agent.
const EVENTS_KEPT: usize = 20;
/// Characters kept of each text. Its end, which is the part that page and TUI show.
const CHARS_KEPT: usize = 500;
/// Fields kept of the input of a tool.
const FIELDS_KEPT: usize = 20;
/// In the place of what was cut.
const CUT: &str = "…";

#[derive(Default)]
pub struct ActivityLog {
    by_agent: Mutex<BTreeMap<String, VecDeque<AgentActivity>>>,
}

impl ActivityLog {
    /// Keep `stream` as the newest event of `agent_id`. The pieces of a text that arrives bit by
    /// bit are kept as one: each can be a single word, and a few of them would push out the rest.
    pub fn record(&self, agent_id: &str, stream: &StreamEvent) {
        let mut by_agent = lock(&self.by_agent);
        let events = by_agent.entry(agent_id.to_string()).or_default();
        let at_ms = now_ms();
        if let (
            Some(AgentActivity {
                at_ms: last_at_ms,
                stream:
                    StreamEvent::AssistantText {
                        text,
                        is_delta: true,
                    },
                ..
            }),
            StreamEvent::AssistantText {
                text: more,
                is_delta: true,
            },
        ) = (events.back_mut(), stream)
        {
            text.push_str(more);
            *text = end_of(text);
            *last_at_ms = at_ms;
            return;
        }
        if events.len() == EVENTS_KEPT {
            events.pop_front();
        }
        events.push_back(AgentActivity {
            agent_id: agent_id.to_string(),
            at_ms,
            stream: shortened(stream),
        });
    }

    /// The events of one agent after those of another, each agent's oldest first.
    pub fn recent(&self) -> Vec<AgentActivity> {
        lock(&self.by_agent).values().flatten().cloned().collect()
    }
}

fn shortened(stream: &StreamEvent) -> StreamEvent {
    match stream {
        StreamEvent::AssistantText { text, is_delta } => StreamEvent::AssistantText {
            text: end_of(text),
            is_delta: *is_delta,
        },
        StreamEvent::ToolUse {
            tool_name,
            tool_use_id,
            input,
        } => StreamEvent::ToolUse {
            tool_name: tool_name.clone(),
            tool_use_id: tool_use_id.clone(),
            input: shortened_input(input),
        },
        StreamEvent::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => StreamEvent::ToolResult {
            tool_use_id: tool_use_id.clone(),
            content: end_of(content),
            is_error: *is_error,
        },
        StreamEvent::TurnComplete {
            session_id,
            result_text,
            usage,
            is_error,
        } => StreamEvent::TurnComplete {
            session_id: session_id.clone(),
            result_text: result_text.as_deref().map(end_of),
            usage: usage.clone(),
            is_error: *is_error,
        },
        StreamEvent::Error {
            message,
            recoverable,
        } => StreamEvent::Error {
            message: end_of(message),
            recoverable: *recoverable,
        },
        StreamEvent::SessionInit { .. }
        | StreamEvent::Usage { .. }
        | StreamEvent::Exited { .. } => stream.clone(),
    }
}

/// The input of a tool can hold whole files. What it works on is one of its own fields.
fn shortened_input(input: &Value) -> Value {
    let short = |value: &Value| match value {
        Value::String(text) => Value::String(end_of(text)),
        Value::Array(_) | Value::Object(_) => Value::String(CUT.to_string()),
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
    };
    match input {
        Value::Object(fields) => fields
            .iter()
            .take(FIELDS_KEPT)
            .map(|(name, value)| (end_of(name), short(value)))
            .collect(),
        other => short(other),
    }
}

/// `text`, or the last [`CHARS_KEPT`] characters of it after a [`CUT`].
fn end_of(text: &str) -> String {
    match text.char_indices().rev().nth(CHARS_KEPT - 1) {
        Some((start, _)) if start > 0 => format!("{CUT}{}", &text[start..]),
        _ => text.to_string(),
    }
}
