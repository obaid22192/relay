use rly_core::{AdapterMode, AgentAdapter, CommandSpec, Result, RlyError, SpawnConfig, StreamEvent};

#[derive(Debug, Default, Clone)]
pub struct ClaudeAdapter;

impl AgentAdapter for ClaudeAdapter {
    fn cli_name(&self) -> &str {
        "claude"
    }

    fn mode(&self) -> AdapterMode {
        AdapterMode::StructuredStream
    }

    fn build_command(&self, _config: &SpawnConfig) -> Result<CommandSpec> {
        Err(RlyError::Runtime(
            "ClaudeAdapter::build_command not yet implemented".to_string(),
        ))
    }

    fn parse_stream_line(&self, _line: &str) -> Option<StreamEvent> {
        None
    }

    fn format_user_turn(&self, _prompt: &str) -> Result<String> {
        Err(RlyError::Runtime(
            "ClaudeAdapter::format_user_turn not yet implemented".to_string(),
        ))
    }
}

#[derive(Debug, Default, Clone)]
pub struct AntigravityAdapter;

impl AgentAdapter for AntigravityAdapter {
    fn cli_name(&self) -> &str {
        "agy"
    }

    fn mode(&self) -> AdapterMode {
        AdapterMode::StructuredStream
    }

    fn build_command(&self, _config: &SpawnConfig) -> Result<CommandSpec> {
        Err(RlyError::Runtime(
            "AntigravityAdapter::build_command not yet implemented".to_string(),
        ))
    }

    fn parse_stream_line(&self, _line: &str) -> Option<StreamEvent> {
        None
    }

    fn format_user_turn(&self, _prompt: &str) -> Result<String> {
        Err(RlyError::Runtime(
            "AntigravityAdapter::format_user_turn not yet implemented".to_string(),
        ))
    }
}

#[derive(Debug, Default, Clone)]
pub struct GenericPtyAdapter;

impl AgentAdapter for GenericPtyAdapter {
    fn cli_name(&self) -> &str {
        "pty"
    }

    fn mode(&self) -> AdapterMode {
        AdapterMode::InteractivePty
    }

    fn build_command(&self, _config: &SpawnConfig) -> Result<CommandSpec> {
        Err(RlyError::Runtime(
            "GenericPtyAdapter::build_command not yet implemented".to_string(),
        ))
    }

    fn parse_stream_line(&self, _line: &str) -> Option<StreamEvent> {
        None
    }

    fn format_user_turn(&self, _prompt: &str) -> Result<String> {
        Err(RlyError::Runtime(
            "GenericPtyAdapter::format_user_turn not yet implemented".to_string(),
        ))
    }
}

pub struct PtySession;

impl PtySession {
    pub fn spawn(_spec: &CommandSpec, _cols: u16, _rows: u16) -> Result<Self> {
        Err(RlyError::Runtime(
            "PtySession::spawn not yet implemented".to_string(),
        ))
    }

    pub fn write_input(&mut self, _data: &[u8]) -> Result<()> {
        Err(RlyError::Runtime(
            "PtySession::write_input not yet implemented".to_string(),
        ))
    }

    pub fn read_output(&mut self, _timeout_ms: u64) -> Result<String> {
        Err(RlyError::Runtime(
            "PtySession::read_output not yet implemented".to_string(),
        ))
    }

    pub fn terminate(&mut self) -> Result<()> {
        Ok(())
    }
}

pub fn adapter_for_cli(cli: &str) -> Box<dyn AgentAdapter> {
    match cli.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Box::new(ClaudeAdapter),
        "agy" | "antigravity" => Box::new(AntigravityAdapter),
        _ => Box::new(GenericPtyAdapter),
    }
}
