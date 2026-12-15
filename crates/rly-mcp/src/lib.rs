pub mod client;
pub mod hook;
pub mod mcp;

pub use client::DaemonHttpClient;
pub use hook::run_hook_pre_edit;
pub use mcp::{run_mcp_stdio, McpServerConfig};
