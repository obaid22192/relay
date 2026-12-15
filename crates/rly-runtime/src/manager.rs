use std::path::PathBuf;
use std::sync::Arc;

use rly_core::{
    GitPlumbing, HandoffOutcome, HandoffRequest, Result, RlyError, RuntimeAgentInfo, SpawnConfig,
    StateStore, StreamEvent,
};
use tokio::sync::broadcast;

/// Manages spawned agent processes, stream-json event forwarding, and deterministic
/// `Checkpoint -> HandoffBrief -> Respawn` transitions.
pub struct RuntimeManager {
    _repo_root: PathBuf,
    _store: Arc<dyn StateStore>,
    _git: Arc<dyn GitPlumbing>,
    events_tx: broadcast::Sender<(String, StreamEvent)>,
}

impl RuntimeManager {
    pub fn new(
        repo_root: impl Into<PathBuf>,
        store: Arc<dyn StateStore>,
        git: Arc<dyn GitPlumbing>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(512);
        Self {
            _repo_root: repo_root.into(),
            _store: store,
            _git: git,
            events_tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(String, StreamEvent)> {
        self.events_tx.subscribe()
    }

    pub async fn spawn_agent(
        &self,
        _config: SpawnConfig,
        _dry_run: bool,
    ) -> Result<RuntimeAgentInfo> {
        Err(RlyError::Runtime(
            "RuntimeManager::spawn_agent not yet implemented".to_string(),
        ))
    }

    pub async fn send_prompt(&self, _agent_id: &str, _prompt: &str) -> Result<()> {
        Err(RlyError::Runtime(
            "RuntimeManager::send_prompt not yet implemented".to_string(),
        ))
    }

    pub async fn stop_agent(&self, _agent_id: &str) -> Result<()> {
        Err(RlyError::Runtime(
            "RuntimeManager::stop_agent not yet implemented".to_string(),
        ))
    }

    pub async fn stop_all(&self) -> Result<()> {
        Ok(())
    }

    pub async fn get_agent(&self, _agent_id: &str) -> Option<RuntimeAgentInfo> {
        None
    }

    pub async fn list_agents(&self) -> Vec<RuntimeAgentInfo> {
        Vec::new()
    }

    pub async fn execute_handoff(
        &self,
        _req: HandoffRequest,
        _cli_binary_override: Option<PathBuf>,
        _dry_run: bool,
    ) -> Result<HandoffOutcome> {
        Err(RlyError::Handoff(
            "RuntimeManager::execute_handoff not yet implemented".to_string(),
        ))
    }
}
