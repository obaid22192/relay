use std::path::PathBuf;

use rly_core::{AgentRole, Result, RlyError};

#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub repo_root: PathBuf,
    pub agent_id: String,
    pub workspace_id: String,
    pub role: AgentRole,
}

pub async fn run_mcp_stdio(_config: McpServerConfig) -> Result<()> {
    Err(RlyError::Mcp(
        "run_mcp_stdio not yet implemented".to_string(),
    ))
}
