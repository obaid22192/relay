pub mod client;
pub mod hook;
pub mod mcp;

pub use client::{read_daemon_lock, DaemonHttpClient};
pub use hook::{parse_hook_stdin_json, run_hook_pre_edit, safe_allow_response, HookStdinPayload};
pub use mcp::{
    run_mcp_io, run_mcp_stdio, tool_definitions, McpServerConfig, MCP_PROTOCOL_VERSION,
    MCP_SERVER_NAME,
};
