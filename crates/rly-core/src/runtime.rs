use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::Result;
use crate::types::{AgentMessage, AgentRole, ComputeProfile, HandoffBrief, StateNode};

/// Maximum token budget for a compiled `HandoffBrief` (Relay spec Section 5).
pub const MAX_HANDOFF_BRIEF_TOKENS: usize = 4_000;

/// Default context window size used when a CLI does not report one explicitly.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterMode {
    #[default]
    StructuredStream,
    InteractivePty,
}

impl fmt::Display for AdapterMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AdapterMode::StructuredStream => write!(f, "structured_stream"),
            AdapterMode::InteractivePty => write!(f, "interactive_pty"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    #[default]
    Starting,
    Running,
    Idle,
    HandingOff,
    Stopped,
    Failed,
}

impl fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AgentStatus::Starting => write!(f, "starting"),
            AgentStatus::Running => write!(f, "running"),
            AgentStatus::Idle => write!(f, "idle"),
            AgentStatus::HandingOff => write!(f, "handing_off"),
            AgentStatus::Stopped => write!(f, "stopped"),
            AgentStatus::Failed => write!(f, "failed"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default = "default_context_window")]
    pub context_window: u64,
    #[serde(default)]
    pub cost_usd: f64,
}

fn default_context_window() -> u64 {
    DEFAULT_CONTEXT_WINDOW
}

impl Default for TokenUsage {
    fn default() -> Self {
        Self {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            context_window: DEFAULT_CONTEXT_WINDOW,
            cost_usd: 0.0,
        }
    }
}

impl TokenUsage {
    /// Total prompt/context tokens currently occupying the context window.
    pub fn context_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
            .saturating_add(self.output_tokens)
    }

    /// Context window utilization ratio in `[0.0, +inf)`.
    pub fn utilization(&self) -> f64 {
        if self.context_window == 0 {
            0.0
        } else {
            self.context_tokens() as f64 / self.context_window as f64
        }
    }

    /// Accumulate incremental usage deltas into a running total.
    pub fn accumulate(&mut self, delta: &TokenUsage) {
        self.input_tokens = self.input_tokens.saturating_add(delta.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(delta.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(delta.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(delta.cache_write_tokens);
        if delta.context_window > 0 {
            self.context_window = delta.context_window;
        }
        self.cost_usd += delta.cost_usd;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamEvent {
    SessionInit {
        session_id: String,
        model: Option<String>,
        cli: String,
    },
    AssistantText {
        text: String,
        is_delta: bool,
    },
    ToolUse {
        tool_name: String,
        tool_use_id: Option<String>,
        input: Value,
    },
    ToolResult {
        tool_use_id: Option<String>,
        content: String,
        is_error: bool,
    },
    Usage {
        usage: TokenUsage,
    },
    TurnComplete {
        session_id: Option<String>,
        result_text: Option<String>,
        usage: Option<TokenUsage>,
        is_error: bool,
    },
    Error {
        message: String,
        recoverable: bool,
    },
    Exited {
        exit_code: Option<i32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnConfig {
    pub agent_id: String,
    pub workspace_id: String,
    pub workspace_path: PathBuf,
    pub role: AgentRole,
    pub compute: ComputeProfile,
    #[serde(default)]
    pub mode: AdapterMode,
    #[serde(default)]
    pub initial_prompt: Option<String>,
    #[serde(default)]
    pub append_system_prompt: Option<String>,
    #[serde(default)]
    pub mcp_config_path: Option<PathBuf>,
    #[serde(default)]
    pub settings_path: Option<PathBuf>,
    #[serde(default)]
    pub json_schema: Option<String>,
    #[serde(default)]
    pub resume_session_id: Option<String>,
    #[serde(default)]
    pub agy_mode: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional binary override (e.g., for testing adapters with mock stream-json scripts).
    #[serde(default)]
    pub cli_binary_override: Option<PathBuf>,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffTrigger {
    ContextThreshold,
    ConsecutiveGateFailures,
    AgentRequested,
    UserRequested,
    ComputeEscalation,
}

impl fmt::Display for HandoffTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HandoffTrigger::ContextThreshold => write!(f, "context_threshold"),
            HandoffTrigger::ConsecutiveGateFailures => write!(f, "consecutive_gate_failures"),
            HandoffTrigger::AgentRequested => write!(f, "agent_requested"),
            HandoffTrigger::UserRequested => write!(f, "user_requested"),
            HandoffTrigger::ComputeEscalation => write!(f, "compute_escalation"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffRequest {
    pub agent_id: String,
    pub workspace_id: String,
    pub trigger: HandoffTrigger,
    pub pinned_objective: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub ruled_out_paths: Vec<String>,
    #[serde(default)]
    pub next_actions: Vec<String>,
    #[serde(default)]
    pub target_compute: Option<ComputeProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeEvent {
    pub id: String,
    pub agent_id: String,
    pub workspace_id: String,
    pub from_compute: ComputeProfile,
    pub to_compute: ComputeProfile,
    pub trigger: HandoffTrigger,
    pub handoff_id: Option<String>,
    pub state_node_id: String,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffOutcome {
    pub brief: HandoffBrief,
    pub anchored_state_node: StateNode,
    pub previous_compute: ComputeProfile,
    pub new_compute: ComputeProfile,
    pub compute_event: ComputeEvent,
    pub respawned_pid: Option<u32>,
    pub respawned_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeAgentInfo {
    pub agent_id: String,
    pub workspace_id: String,
    pub workspace_path: PathBuf,
    pub role: AgentRole,
    pub compute: ComputeProfile,
    pub mode: AdapterMode,
    pub status: AgentStatus,
    pub pid: Option<u32>,
    pub session_id: Option<String>,
    pub started_at_ms: u64,
    pub handoff_count: u32,
    pub last_handoff_id: Option<String>,
    pub last_state_node_id: Option<String>,
}

/// Dual-mode CLI adapter contract implemented by `ClaudeAdapter`, `AntigravityAdapter`,
/// and `GenericPtyAdapter` in `rly-runtime`.
pub trait AgentAdapter: Send + Sync {
    /// Canonical CLI name (e.g., `"claude"`, `"agy"`, `"pty"`).
    fn cli_name(&self) -> &str;

    /// Execution mode used by this adapter.
    fn mode(&self) -> AdapterMode;

    /// Build the exact command, arguments, working directory, and environment for spawning.
    fn build_command(&self, config: &SpawnConfig) -> Result<CommandSpec>;

    /// Parse a single stdout line (NDJSON for structured adapters) into a `StreamEvent`.
    fn parse_stream_line(&self, line: &str) -> Option<StreamEvent>;

    /// Encode a user/daemon prompt turn for the adapter's stdin protocol.
    fn format_user_turn(&self, prompt: &str) -> Result<String>;
}

/// Deterministic approximate token estimator (~4 chars per token, minimum 1 for non-empty text).
pub fn estimate_tokens(text: &str) -> usize {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    trimmed.chars().count().div_ceil(4)
}

/// Estimate total token footprint of a `HandoffBrief`.
pub fn estimate_handoff_brief_tokens(brief: &HandoffBrief) -> usize {
    let mut total = estimate_tokens(&brief.id)
        + estimate_tokens(&brief.agent_id)
        + estimate_tokens(&brief.anchored_state_id)
        + estimate_tokens(&brief.pinned_objective);
    for item in &brief.verified_progress {
        total += estimate_tokens(item) + 2;
    }
    for item in &brief.pinned_decisions {
        total += estimate_tokens(item) + 2;
    }
    for item in &brief.ruled_out_paths {
        total += estimate_tokens(item) + 2;
    }
    for item in &brief.next_actions {
        total += estimate_tokens(item) + 2;
    }
    total
}

/// JSON Schema describing a valid `HandoffBrief` (used for validation and `agy --json-schema`).
pub fn handoff_brief_json_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "id",
            "agent_id",
            "anchored_state_id",
            "pinned_objective",
            "verified_progress",
            "pinned_decisions",
            "ruled_out_paths",
            "next_actions",
            "token_count"
        ],
        "properties": {
            "id": { "type": "string", "minLength": 1 },
            "agent_id": { "type": "string", "minLength": 1 },
            "anchored_state_id": { "type": "string", "minLength": 1 },
            "pinned_objective": { "type": "string", "minLength": 1 },
            "verified_progress": {
                "type": "array",
                "items": { "type": "string" }
            },
            "pinned_decisions": {
                "type": "array",
                "items": { "type": "string" }
            },
            "ruled_out_paths": {
                "type": "array",
                "items": { "type": "string" }
            },
            "next_actions": {
                "type": "array",
                "items": { "type": "string" }
            },
            "token_count": {
                "type": "integer",
                "minimum": 0,
                "maximum": MAX_HANDOFF_BRIEF_TOKENS
            }
        }
    })
}

/// Render a deterministic system-prompt seed from a `HandoffBrief` and pinned `#team-decisions`.
pub fn format_handoff_system_prompt(
    brief: &HandoffBrief,
    team_decisions: &[AgentMessage],
) -> String {
    let mut out = String::new();
    out.push_str("=== RELAY HANDOFF BRIEF ===\n");
    out.push_str(&format!("Handoff-Id: {}\n", brief.id));
    out.push_str(&format!("Agent-Id: {}\n", brief.agent_id));
    out.push_str(&format!("Anchored-State: {}\n", brief.anchored_state_id));
    out.push_str(&format!("Objective: {}\n", brief.pinned_objective));

    if !brief.verified_progress.is_empty() {
        out.push_str("\nVerified Progress:\n");
        for item in &brief.verified_progress {
            out.push_str(&format!("- {item}\n"));
        }
    }

    let mut decisions: Vec<String> = brief.pinned_decisions.clone();
    for msg in team_decisions {
        if !decisions.iter().any(|existing| existing.contains(&msg.body)) {
            decisions.push(format!("[{}] {}", msg.from_agent, msg.body));
        }
    }
    if !decisions.is_empty() {
        out.push_str("\nPinned #team-decisions (MUST OBEY):\n");
        for dec in &decisions {
            out.push_str(&format!("- {dec}\n"));
        }
    }

    if !brief.ruled_out_paths.is_empty() {
        out.push_str("\nRuled-Out Dead Ends (DO NOT REPEAT):\n");
        for dead_end in &brief.ruled_out_paths {
            out.push_str(&format!("- {dead_end}\n"));
        }
    }

    if !brief.next_actions.is_empty() {
        out.push_str("\nNext Immediate Actions:\n");
        for action in &brief.next_actions {
            out.push_str(&format!("- {action}\n"));
        }
    }

    out.push_str("=== END RELAY HANDOFF BRIEF ===");
    out
}
