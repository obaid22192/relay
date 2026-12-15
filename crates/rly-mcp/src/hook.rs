use std::path::Path;

use rly_core::{HookPreEditResponse, Result, RlyError};

pub async fn run_hook_pre_edit(
    _repo_root: &Path,
    _agent_id: &str,
    _file_path: Option<&str>,
    _tool_name: Option<&str>,
) -> Result<HookPreEditResponse> {
    Err(RlyError::Daemon(
        "run_hook_pre_edit not yet implemented".to_string(),
    ))
}
