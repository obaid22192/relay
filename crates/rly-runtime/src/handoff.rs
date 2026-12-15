use rly_core::{HandoffBrief, HandoffRequest, Result, RlyError};

pub fn compile_handoff_brief(
    _req: &HandoffRequest,
    _anchored_state_id: &str,
    _verified_progress: Vec<String>,
    _pinned_decisions: Vec<String>,
) -> Result<HandoffBrief> {
    Err(RlyError::Handoff(
        "compile_handoff_brief not yet implemented".to_string(),
    ))
}

pub fn validate_handoff_brief(_brief: &HandoffBrief) -> Result<()> {
    Err(RlyError::Handoff(
        "validate_handoff_brief not yet implemented".to_string(),
    ))
}
