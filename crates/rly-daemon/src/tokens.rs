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

#[derive(Default)]
struct Issued {
    /// By agent id, each with its number.
    tokens: BTreeMap<String, (AgentToken, u64)>,
    count: u64,
}

/// Tokens by agent id.
#[derive(Default)]
pub struct AgentTokens(Mutex<Issued>);

impl AgentTokens {
    pub fn get(&self, agent_id: &str) -> Option<AgentToken> {
        let issued = lock(&self.0);
        issued.tokens.get(agent_id).map(|(token, _)| token.clone())
    }

    /// Which of the tokens this daemon has issued `agent_id` holds now. A name is not enough to
    /// say who asked for something: a later agent can have it (`KNOWN-LIMITS.md` 6.15 c).
    pub fn number(&self, agent_id: &str) -> Option<u64> {
        let issued = lock(&self.0);
        issued.tokens.get(agent_id).map(|(_, number)| *number)
    }

    /// A new token for `agent_id`. One that the name had is not known any more.
    pub fn issue(&self, agent_id: &str) -> AgentToken {
        let token = AgentToken::new(generate_bearer_token());
        let mut issued = lock(&self.0);
        issued.count += 1;
        let entry = (token.clone(), issued.count);
        issued.tokens.insert(agent_id.to_string(), entry);
        token
    }

    /// The token of `agent_id`, which gets a new process: an agent keeps its token.
    pub fn keep_or_issue(&self, agent_id: &str) -> AgentToken {
        self.get(agent_id).unwrap_or_else(|| self.issue(agent_id))
    }

    pub fn forget(&self, agent_id: &str) {
        lock(&self.0).tokens.remove(agent_id);
    }

    /// Whose token `candidate` is. Compares it with every one, so that the time taken tells nothing.
    pub fn holder(&self, candidate: &[u8]) -> Option<String> {
        let mut holder = None;
        for (agent_id, (token, _)) in &lock(&self.0).tokens {
            if constant_time_eq(token.expose().as_bytes(), candidate) {
                holder = Some(agent_id.clone());
            }
        }
        holder
    }
}
