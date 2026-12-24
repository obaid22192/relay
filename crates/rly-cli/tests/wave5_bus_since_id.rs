//! Asking the bus for what came after a message (`since_id`) returns everything sent after it. The
//! MCP `rly_bus_read` tool and `GET /api/v1/bus/messages?since_id=` rest on that.
//!
//! Owner of the code under test: lead (`rly-core`: `new_ulid` and `list_messages_since`).

use rly_core::{new_ulid, now_ms, AgentMessage, SqliteStateStore, StateStore};

const CHANNEL: &str = "#qa";
const MESSAGES: usize = 500;

fn send(store: &SqliteStateStore, body: usize) -> String {
    let message = AgentMessage {
        // The ids and times the daemon gives a message.
        id: new_ulid(),
        channel: CHANNEL.to_string(),
        from_agent: "qa".to_string(),
        state_node_id: String::new(),
        pinned: false,
        body: body.to_string(),
        timestamp_ms: now_ms(),
    };
    store.insert_message(&message).expect("insert message");
    message.id
}

#[test]
fn a_reader_that_asks_for_what_came_after_a_message_misses_nothing() {
    let store = SqliteStateStore::open_in_memory().expect("store");
    let mut last = send(&store, 0);
    let mut missed = 0;
    for body in 1..=MESSAGES {
        let next = send(&store, body);
        let after = store
            .list_messages_since(Some(CHANNEL), Some(&last))
            .expect("list");
        if !after.iter().any(|message| message.id == next) {
            missed += 1;
        }
        last = next;
    }
    assert_eq!(
        missed, 0,
        "{missed} of {MESSAGES} messages are not returned after the one sent just before them"
    );
}
