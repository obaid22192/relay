pub mod client;
pub mod hook;
pub mod mcp;

pub use client::{read_daemon_lock, read_operator_lock, DaemonHttpClient, RequestError};
pub use hook::{
    agy_pre_edit_output, claude_pre_edit_output, hook_context_text, parse_hook_stdin_json,
    run_hook_post_edit, run_hook_pre_edit, run_hook_pre_edit_request, safe_allow_response,
    workspace_from_file_path, HookStdinPayload, HOOK_HTTP_TIMEOUT,
};
pub use mcp::{
    run_mcp_io, run_mcp_stdio, tool_definitions, McpServerConfig, MCP_PROTOCOL_VERSION,
    MCP_SERVER_NAME,
};
