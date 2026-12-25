//! The agents' own tokens (`rly_core::auth`, "One token per agent").
//!
//! A token belongs to an agent's name, from when its process is started until it has none any more:
//! see `DaemonState::starting` and `DaemonState::forget_if_ended`. They are kept in memory only, as
//! no agent outlives its daemon.

use std::collections::BTreeMap;
use std::sync::Mutex;

use rly_core::AgentToken;

use crate::auth::constant_time_eq;
use crate::leases::lock;
use crate::lock::generate_bearer_token;

/// Tokens by agent id.
#[derive(Default)]
pub struct AgentTokens(Mutex<BTreeMap<String, AgentToken>>);

impl AgentTokens {
    pub fn get(&self, agent_id: &str) -> Option<AgentToken> {
        lock(&self.0).get(agent_id).cloned()
    }

    /// A new token for `agent_id`. One that the name had is not known any more.
    pub fn issue(&self, agent_id: &str) -> AgentToken {
        let token = AgentToken::new(generate_bearer_token());
        lock(&self.0).insert(agent_id.to_string(), token.clone());
        token
    }

    /// The token of `agent_id`, which gets a new process: an agent keeps its token.
    pub fn keep_or_issue(&self, agent_id: &str) -> AgentToken {
        self.get(agent_id).unwrap_or_else(|| self.issue(agent_id))
    }

    pub fn forget(&self, agent_id: &str) {
        lock(&self.0).remove(agent_id);
    }

    /// Whose token `candidate` is. Compares it with every one, so that the time taken tells nothing.
    pub fn holder(&self, candidate: &[u8]) -> Option<String> {
        let mut holder = None;
        for (agent_id, token) in lock(&self.0).iter() {
            if constant_time_eq(token.expose().as_bytes(), candidate) {
                holder = Some(agent_id.clone());
            }
        }
        holder
    }
}
