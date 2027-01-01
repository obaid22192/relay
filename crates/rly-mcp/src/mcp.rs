use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;

use rly_core::{
    AdapterMode, AgentRole, ApiComputeRequest, ApiHandoffRequest, BusMessagesQuery, BusSendRequest,
    CheckpointApiRequest, EffortLevel, ForkApiRequest, HandoffTrigger, JsonRpcResponse, Result,
    RewindApiRequest, RlyError, SpawnAgentRequest, TeamControlRequest, CHANNEL_TEAM_DECISIONS,
};
use rly_runtime::permission_mode_args;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::client::DaemonHttpClient;

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
pub const MCP_SERVER_NAME: &str = "rly-mcp";

#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub repo_root: PathBuf,
    pub agent_id: String,
    pub workspace_id: String,
    pub role: AgentRole,
}

#[derive(Debug, Deserialize)]
struct IncomingRpcMessage {
    #[serde(default)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

/// Run the newline-delimited JSON-RPC 2.0 MCP server over process stdin/stdout.
pub async fn run_mcp_stdio(config: McpServerConfig) -> Result<()> {
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    run_mcp_io(config, None, stdin, stdout).await
}

/// Testable MCP server loop taking arbitrary async reader/writer and an optional pre-bound client.
pub async fn run_mcp_io<R, W>(
    config: McpServerConfig,
    client: Option<DaemonHttpClient>,
    mut reader: R,
    mut writer: W,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line).await?;
        if bytes == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = handle_raw_line(&config, client.as_ref(), trimmed).await;
        if let Some(resp) = response {
            let encoded = serde_json::to_string(&resp)?;
            writer.write_all(encoded.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
    }
    Ok(())
}

async fn handle_raw_line(
    config: &McpServerConfig,
    prebound_client: Option<&DaemonHttpClient>,
    line: &str,
) -> Option<JsonRpcResponse> {
    let msg: IncomingRpcMessage = match serde_json::from_str(line) {
        Ok(parsed) => parsed,
        Err(err) => {
            return Some(JsonRpcResponse::err(
                Value::Null,
                -32700,
                format!("parse error: {err}"),
            ));
        }
    };

    if let Some(ref version) = msg.jsonrpc {
        if version != "2.0" {
            let id = msg.id.unwrap_or(Value::Null);
            return Some(JsonRpcResponse::err(
                id,
                -32600,
                format!("unsupported jsonrpc version `{version}`"),
            ));
        }
    }

    // Notifications (no id) do not receive a JSON-RPC response.
    if msg.method == "notifications/initialized" || msg.id.is_none() {
        return None;
    }

    let id = msg.id.unwrap_or(Value::Null);
    let response = match msg.method.as_str() {
        "initialize" => JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": MCP_SERVER_NAME,
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => JsonRpcResponse::ok(id, json!({})),
        "tools/list" => JsonRpcResponse::ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tools_call(config, prebound_client, id, msg.params).await,
        other => JsonRpcResponse::err(id, -32601, format!("method not found: {other}")),
    };

    Some(response)
}

pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "rly_checkpoint",
            "description": "Create a named AgentVCS StateNode for the current workspace and optionally submit it to the Shadow Merge Queue.",
            "inputSchema": {
                "type": "object",
                "required": ["summary"],
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": "Short intent summary describing the checkpoint."
                    },
                    "ready_for_gate": {
                        "type": "boolean",
                        "description": "If true, enqueue this StateNode for the Shadow Merge Queue."
                    }
                }
            }
        }),
        json!({
            "name": "rly_rewind",
            "description": "Restore the current workspace to a prior AgentVCS StateNode.",
            "inputSchema": {
                "type": "object",
                "required": ["state_id"],
                "properties": {
                    "state_id": {
                        "type": "string",
                        "description": "Target StateNode ID or unambiguous prefix."
                    }
                }
            }
        }),
        json!({
            "name": "rly_fork",
            "description": "Branch the current workspace into a new isolated hypothesis workspace.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Unique name for the forked workspace."
                    }
                }
            }
        }),
        json!({
            "name": "rly_bus_post",
            "description": "Send a direct message or post/pin a message on rly-bus (e.g. #team-decisions).",
            "inputSchema": {
                "type": "object",
                "required": ["target", "message"],
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Channel (e.g. #team-decisions) or target agent (formatted as dm:<target>)."
                    },
                    "message": {
                        "type": "string",
                        "description": "Message body to publish."
                    },
                    "pin_decision": {
                        "type": "boolean",
                        "description": "If true, pin the message as a #team-decisions invariant."
                    }
                }
            }
        }),
        json!({
            "name": "rly_bus_read",
            "description": "Read recent messages, #team-decisions, #ast-alerts, or #gate-events from rly-bus.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Optional channel filter (e.g. #team-decisions, #ast-alerts, dm:lead)."
                    },
                    "since_id": {
                        "type": "string",
                        "description": "Optional message ULID cursor to read messages after."
                    }
                }
            }
        }),
        json!({
            "name": "rly_handoff",
            "description": "Voluntarily trigger deterministic Checkpoint -> HandoffBrief -> Respawn for this agent.",
            "inputSchema": {
                "type": "object",
                "required": ["summary"],
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": "Summary of current progress and handoff context."
                    },
                    "ruled_out": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Dead-end approaches already ruled out."
                    },
                    "next_actions": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Immediate next actions for the freshly respawned agent."
                    }
                }
            }
        }),
        json!({
            "name": "rly_team_control",
            "description": "Lead-only team governance tool to spawn scoped workers, escalate compute/CLI, or pause an agent.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["spawn", "escalate", "pause"],
                        "description": "Team control action: spawn, escalate, or pause."
                    },
                    "target_agent_id": {
                        "type": "string",
                        "description": "Target agent ID (used for escalate or pause)."
                    },
                    "cli": {
                        "type": "string",
                        "enum": AGENT_CLIS,
                        "description": "Coding CLI to run. Other programs cannot be started with this tool."
                    },
                    "model": {
                        "type": "string",
                        "description": "Target model name."
                    },
                    "effort": {
                        "type": "string",
                        "enum": ["none", "low", "medium", "high", "xhigh", "max"],
                        "description": "Target reasoning effort level. Without it an escalated agent keeps the effort it has."
                    },
                    "name": {
                        "type": "string",
                        "description": "Agent name when action is spawn."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Initial prompt when action is spawn."
                    },
                    "permission_mode": {
                        "type": "string",
                        "enum": AGENT_PERMISSION_MODES,
                        "description": "Permission mode of the spawned agent, or of the target agent after an escalation (without it an escalated agent gets the mode of its team blueprint, else keeps its present one, if it has one). Without a mode a headless claude worker cannot edit files; accept-edits lets it edit its workspace. An agy worker can edit files in its workspace without it. Limited to these modes because an agent, not the user, chooses it here."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Reason for escalation or pause."
                    }
                }
            }
        }),
    ]
}

async fn handle_tools_call(
    config: &McpServerConfig,
    prebound_client: Option<&DaemonHttpClient>,
    id: Value,
    params: Value,
) -> JsonRpcResponse {
    let tool_name = match params.get("name").and_then(Value::as_str) {
        Some(name) if !name.trim().is_empty() => name,
        _ => return JsonRpcResponse::err(id, -32602, "missing required parameter `name`"),
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let result = dispatch_tool(config, prebound_client, tool_name, &args).await;
    match result {
        Ok(value) => {
            let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
            JsonRpcResponse::ok(
                id,
                json!({
                    "content": [
                        {
                            "type": "text",
                            "text": text
                        }
                    ],
                    "isError": false
                }),
            )
        }
        Err(err) => JsonRpcResponse::ok(
            id,
            json!({
                "content": [
                    {
                        "type": "text",
                        "text": err.to_string()
                    }
                ],
                "isError": true
            }),
        ),
    }
}

fn resolve_client(
    config: &McpServerConfig,
    prebound_client: Option<&DaemonHttpClient>,
) -> Result<DaemonHttpClient> {
    match prebound_client {
        Some(c) => Ok(c.clone()),
        None => DaemonHttpClient::from_repo_root(&config.repo_root),
    }
}

async fn dispatch_tool(
    config: &McpServerConfig,
    prebound_client: Option<&DaemonHttpClient>,
    tool_name: &str,
    args: &Value,
) -> Result<Value> {
    match tool_name {
        "rly_checkpoint" => {
            let summary = required_string(args, "summary")?;
            let ready_for_gate = args
                .get("ready_for_gate")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let client = resolve_client(config, prebound_client)?;
            let resp = client
                .checkpoint(&CheckpointApiRequest {
                    workspace: config.workspace_id.clone(),
                    summary,
                    ready_for_gate,
                    agent_id: Some(config.agent_id.clone()),
                    compute: None,
                })
                .await?;
            Ok(serde_json::to_value(resp)?)
        }
        "rly_rewind" => {
            let state_id = required_string(args, "state_id")?;
            let client = resolve_client(config, prebound_client)?;
            let resp = client
                .rewind(&RewindApiRequest {
                    workspace: config.workspace_id.clone(),
                    state_id,
                })
                .await?;
            Ok(serde_json::to_value(resp)?)
        }
        "rly_fork" => {
            let name = required_string(args, "name")?;
            let client = resolve_client(config, prebound_client)?;
            let resp = client
                .fork(&ForkApiRequest {
                    workspace: config.workspace_id.clone(),
                    new_name: name,
                    agent_id: None,
                    role: None,
                    compute: None,
                })
                .await?;
            Ok(serde_json::to_value(resp)?)
        }
        "rly_bus_post" => {
            let target = required_string(args, "target")?;
            let message = required_string(args, "message")?;
            let pin_decision = args
                .get("pin_decision")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let channel = normalize_bus_channel(&target, pin_decision);
            let pinned = pin_decision || channel == CHANNEL_TEAM_DECISIONS;
            let client = resolve_client(config, prebound_client)?;
            let resp = client
                .bus_send(&BusSendRequest {
                    channel,
                    body: message,
                    from_agent: Some(config.agent_id.clone()),
                    state_node_id: None,
                    pinned,
                })
                .await?;
            Ok(serde_json::to_value(resp)?)
        }
        "rly_bus_read" => {
            let channel = optional_string(args, "channel");
            let since_id = optional_string(args, "since_id");
            let client = resolve_client(config, prebound_client)?;
            let resp = client
                .bus_messages(&BusMessagesQuery { channel, since_id })
                .await?;
            Ok(serde_json::to_value(resp)?)
        }
        "rly_handoff" => {
            let summary = required_string(args, "summary")?;
            let ruled_out_paths = optional_string_array(args, "ruled_out")?;
            let next_actions = optional_string_array(args, "next_actions")?;
            let client = resolve_client(config, prebound_client)?;
            let resp = client
                .handoff_agent(
                    &config.agent_id,
                    &ApiHandoffRequest {
                        pinned_objective: None,
                        summary: Some(summary),
                        ruled_out_paths,
                        next_actions,
                        trigger: Some(HandoffTrigger::AgentRequested),
                        force: false,
                    },
                )
                .await?;
            Ok(serde_json::to_value(resp)?)
        }
        "rly_team_control" => {
            if config.role != AgentRole::Lead {
                return Err(RlyError::Mcp(format!(
                    "rly_team_control is Lead-only (caller `{}` has role `{}`)",
                    config.agent_id, config.role
                )));
            }
            let action = required_string(args, "action")?.to_ascii_lowercase();
            if !matches!(action.as_str(), "spawn" | "escalate" | "pause") {
                return Err(RlyError::InvalidArgument(format!(
                    "invalid rly_team_control action `{action}` (expected spawn|escalate|pause)"
                )));
            }

            let target_agent_id = optional_string(args, "target_agent_id");
            let cli = optional_string(args, "cli");
            if let Some(cli) = &cli {
                check_agent_cli(cli)?;
            }
            let model = optional_string(args, "model");
            let effort = match optional_string(args, "effort") {
                Some(raw) => Some(EffortLevel::from_str(&raw)?),
                None => None,
            };
            let name = optional_string(args, "name");
            let prompt = optional_string(args, "prompt");
            let reason = optional_string(args, "reason");
            let permission_mode = optional_string(args, "permission_mode");
            if let Some(mode) = &permission_mode {
                check_permission_mode(mode)?;
            }

            let spawn = if action == "spawn" {
                let worker_name = name.or_else(|| target_agent_id.clone()).ok_or_else(|| {
                    RlyError::InvalidArgument("rly_team_control spawn requires `name`".to_string())
                })?;
                let worker_cli = cli.clone().ok_or_else(|| {
                    RlyError::InvalidArgument("rly_team_control spawn requires `cli`".to_string())
                })?;
                let extra_args = match &permission_mode {
                    Some(mode) => permission_mode_args(&worker_cli, mode)?,
                    None => Vec::new(),
                };
                Some(SpawnAgentRequest {
                    name: worker_name,
                    role: Some(AgentRole::Worker),
                    cli: worker_cli,
                    model: model.clone(),
                    effort,
                    mode: AdapterMode::StructuredStream,
                    prompt,
                    workspace_name: None,
                    cli_binary_override: None,
                    extra_args,
                    env: BTreeMap::new(),
                    dry_run: false,
                })
            } else {
                None
            };

            let compute = if action == "escalate" {
                let target_cli = cli.ok_or_else(|| {
                    RlyError::InvalidArgument(
                        "rly_team_control escalate requires `cli`".to_string(),
                    )
                })?;
                let target_model = model.ok_or_else(|| {
                    RlyError::InvalidArgument(
                        "rly_team_control escalate requires `model`".to_string(),
                    )
                })?;
                Some(ApiComputeRequest {
                    cli: target_cli,
                    model: target_model,
                    effort,
                    summary: reason.clone(),
                    ruled_out_paths: Vec::new(),
                    next_actions: Vec::new(),
                    cli_binary_override: None,
                    force: false,
                    permission_mode,
                })
            } else {
                None
            };

            let client = resolve_client(config, prebound_client)?;
            let resp = client
                .team_control(&TeamControlRequest {
                    caller_agent_id: config.agent_id.clone(),
                    caller_role: config.role,
                    action,
                    target_agent_id,
                    spawn,
                    compute,
                    reason,
                })
                .await?;
            Ok(serde_json::to_value(resp)?)
        }
        other => Err(RlyError::Mcp(format!("unknown MCP tool `{other}`"))),
    }
}

/// CLIs a Lead agent may start. Relay runs any other name as a program of its own, outside every
/// confinement, so that choice is left to people.
const AGENT_CLIS: [&str; 4] = ["claude", "claude-code", "agy", "antigravity"];

fn check_agent_cli(cli: &str) -> Result<()> {
    if AGENT_CLIS.contains(&cli) {
        return Ok(());
    }
    Err(RlyError::InvalidArgument(format!(
        "`{cli}` cannot be started through rly_team_control (only {}); the user can start other \
         programs with `rly run --cli`",
        AGENT_CLIS.join(", ")
    )))
}

/// Permission modes a Lead agent may give to a worker, new or escalated. `auto` is left to people.
const AGENT_PERMISSION_MODES: [&str; 2] = ["accept-edits", "plan"];

fn check_permission_mode(mode: &str) -> Result<()> {
    if AGENT_PERMISSION_MODES.contains(&mode) {
        return Ok(());
    }
    Err(RlyError::InvalidArgument(format!(
        "permission mode `{mode}` cannot be set through rly_team_control (only {}); the user can \
         set other modes with `rly run --permission-mode`, `rly compute --permission-mode` or \
         `permission_mode` in the team blueprint",
        AGENT_PERMISSION_MODES.join(" and ")
    )))
}

fn normalize_bus_channel(target: &str, pin_decision: bool) -> String {
    let trimmed = target.trim();
    if trimmed.starts_with('#') || trimmed.starts_with("dm:") {
        trimmed.to_string()
    } else if pin_decision && (trimmed.is_empty() || trimmed.eq_ignore_ascii_case("team-decisions"))
    {
        CHANNEL_TEAM_DECISIONS.to_string()
    } else {
        format!("dm:{trimmed}")
    }
}

fn required_string(args: &Value, key: &str) -> Result<String> {
    match args.get(key).and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => Ok(s.to_string()),
        _ => Err(RlyError::InvalidArgument(format!(
            "missing required string argument `{key}`"
        ))),
    }
}

fn optional_string(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn optional_string_array(args: &Value, key: &str) -> Result<Vec<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item.as_str().ok_or_else(|| {
                    RlyError::InvalidArgument(format!(
                        "argument `{key}` must be an array of strings"
                    ))
                })?;
                out.push(s.to_string());
            }
            Ok(out)
        }
        Some(_) => Err(RlyError::InvalidArgument(format!(
            "argument `{key}` must be an array of strings"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rly_core::{AgentMessage, DaemonLockInfo};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_config(role: AgentRole) -> McpServerConfig {
        McpServerConfig {
            repo_root: PathBuf::from("/repo"),
            agent_id: "worker-1".to_string(),
            workspace_id: "ws-worker-1".to_string(),
            role,
        }
    }

    async fn run_session(
        config: McpServerConfig,
        client: Option<DaemonHttpClient>,
        input_lines: &[&str],
    ) -> Vec<JsonRpcResponse> {
        let joined = format!("{}\n", input_lines.join("\n"));
        let reader = BufReader::new(joined.as_bytes());
        let mut out = Vec::new();
        run_mcp_io(config, client, reader, &mut out)
            .await
            .expect("mcp loop");
        let text = String::from_utf8(out).unwrap();
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<JsonRpcResponse>(l).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn initialize_ping_notifications_and_tools_list() {
        let responses = run_session(
            test_config(AgentRole::Worker),
            None,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
            ],
        )
        .await;

        // Notification produces no response -> 3 responses total.
        assert_eq!(responses.len(), 3);

        let init = responses[0].result.as_ref().unwrap();
        assert_eq!(init["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(init["serverInfo"]["name"], MCP_SERVER_NAME);
        assert!(init["capabilities"]["tools"].is_object());

        assert_eq!(responses[1].id, json!(2));
        assert_eq!(responses[1].result, Some(json!({})));

        let tools = responses[2].result.as_ref().unwrap()["tools"]
            .as_array()
            .unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(
            names,
            vec![
                "rly_checkpoint",
                "rly_rewind",
                "rly_fork",
                "rly_bus_post",
                "rly_bus_read",
                "rly_handoff",
                "rly_team_control",
            ]
        );
    }

    #[tokio::test]
    async fn worker_cannot_call_rly_team_control() {
        let responses = run_session(
            test_config(AgentRole::Worker),
            None,
            &[
                r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"rly_team_control","arguments":{"action":"pause","target_agent_id":"worker-2"}}}"#,
            ],
        )
        .await;

        assert_eq!(responses.len(), 1);
        let res = responses[0].result.as_ref().unwrap();
        assert_eq!(res["isError"], true);
        let text = res["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Lead-only"));
    }

    /// A daemon that answers one request with `body` and yields the raw request text.
    async fn one_shot_daemon(body: String) -> (DaemonHttpClient, tokio::task::JoinHandle<String>) {
        one_shot_answer("200 OK", body).await
    }

    async fn one_shot_answer(
        status_line: &'static str,
        body: String,
    ) -> (DaemonHttpClient, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
            req
        });
        let client = DaemonHttpClient::from_lock(DaemonLockInfo {
            pid: 99,
            host: "127.0.0.1".to_string(),
            port,
            token: "mcp-secret".to_string(),
            repo_root: PathBuf::from("/repo"),
            started_at_ms: 1_700_000_000_000,
            version: "0.1.0".to_string(),
            operator_lock: None,
        });
        (client, server)
    }

    #[tokio::test]
    async fn spawn_turns_a_permission_mode_into_the_clis_own_arguments() {
        let spawn = |cli: &str, mode: &str| {
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "rly_team_control", "arguments": {
                    "action": "spawn", "name": "w", "cli": cli, "permission_mode": mode
                }}
            })
            .to_string()
        };

        let body = r#"{"action":"spawn","status":"ok"}"#.to_string();
        let (client, server) = one_shot_daemon(body).await;
        let request = spawn("claude", "accept-edits");
        let responses = run_session(test_config(AgentRole::Lead), Some(client), &[&request]).await;
        assert_eq!(responses[0].result.as_ref().unwrap()["isError"], false);
        let sent = server.await.unwrap();
        assert!(
            sent.contains(r#""extra_args":["--permission-mode","acceptEdits"]"#),
            "{sent}"
        );

        // `auto` is a mode the CLIs know, but not one for an agent to hand out. Both are rejected
        // before anything is sent: there is no daemon behind this session.
        for mode in ["auto", "bypassPermissions"] {
            let request = spawn("claude", mode);
            let responses = run_session(test_config(AgentRole::Lead), None, &[&request]).await;
            let result = responses[0].result.as_ref().unwrap();
            assert_eq!(result["isError"], true);
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(
                text.contains(&format!("`{mode}` cannot be set through rly_team_control"))
                    && text.contains("`rly run --permission-mode`")
                    && text.contains("team blueprint"),
                "{text}"
            );
        }

        let tools = tool_definitions();
        let control = tools.iter().find(|t| t["name"] == "rly_team_control");
        let schema = &control.unwrap()["inputSchema"]["properties"]["permission_mode"];
        assert_eq!(schema["enum"], json!(["accept-edits", "plan"]));
    }

    #[tokio::test]
    async fn escalate_passes_on_a_permission_mode_within_the_same_limit() {
        let escalate = |mode: Option<&str>| {
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "rly_team_control", "arguments": {
                    "action": "escalate", "target_agent_id": "w", "cli": "claude", "model": "m",
                    "permission_mode": mode
                }}
            })
            .to_string()
        };
        for (mode, sent_as) in [
            (Some("accept-edits"), r#""permission_mode":"accept-edits""#),
            (Some("plan"), r#""permission_mode":"plan""#),
            (None, r#""permission_mode":null"#),
        ] {
            let body = r#"{"action":"escalate","status":"ok"}"#.to_string();
            let (client, server) = one_shot_daemon(body).await;
            let lead = test_config(AgentRole::Lead);
            let responses = run_session(lead, Some(client), &[&escalate(mode)]).await;
            assert_eq!(responses[0].result.as_ref().unwrap()["isError"], false);
            let sent = server.await.unwrap();
            assert!(sent.contains(sent_as), "{sent}");
            // The bridge names its own agent as the one that asks.
            assert!(sent.contains(r#""caller_agent_id":"worker-1""#), "{sent}");
        }
        for mode in ["auto", "bypassPermissions"] {
            let lead = test_config(AgentRole::Lead);
            let responses = run_session(lead, None, &[&escalate(Some(mode))]).await;
            let result = responses[0].result.as_ref().unwrap();
            assert_eq!(result["isError"], true);
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(
                text.contains(&format!("`{mode}` cannot be set through rly_team_control"))
                    && text.contains("`rly compute --permission-mode`"),
                "{text}"
            );
        }
    }

    #[tokio::test]
    async fn a_token_refusal_is_a_tool_error_that_says_what_to_do() {
        for (code, part) in [
            (
                rly_core::API_CODE_AGENT_TOKEN_REQUIRED,
                "start the agent through rlyd",
            ),
            (rly_core::API_CODE_OTHER_AGENT, "only under its own name"),
        ] {
            let body = json!({ "error": "refused", "code": code }).to_string();
            let (client, _server) = one_shot_answer("403 Forbidden", body).await;
            let request = r##"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"rly_checkpoint","arguments":{"summary":"s"}}}"##;
            let worker = test_config(AgentRole::Worker);
            let responses = run_session(worker, Some(client), &[request]).await;
            let result = responses[0].result.as_ref().unwrap();
            assert_eq!(result["isError"], true);
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(
                text.contains(part) && text.contains("Do not retry"),
                "{text}"
            );
        }
    }

    #[tokio::test]
    async fn team_control_starts_only_agent_clis() {
        let call = |action: &str, cli: &str| {
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "rly_team_control", "arguments": {
                    "action": action, "name": "w", "target_agent_id": "w", "cli": cli, "model": "m"
                }}
            })
            .to_string()
        };
        // Rejected before anything is sent: there is no daemon behind this session.
        for action in ["spawn", "escalate"] {
            for cli in ["powershell", "pty", "agy.exe", "/bin/sh", "Claude"] {
                let request = call(action, cli);
                let responses = run_session(test_config(AgentRole::Lead), None, &[&request]).await;
                let result = responses[0].result.as_ref().unwrap();
                assert_eq!(result["isError"], true);
                let text = result["content"][0]["text"].as_str().unwrap();
                assert!(
                    text.contains(&format!("`{cli}` cannot be started through")),
                    "{action}: {text}"
                );
            }
            for cli in AGENT_CLIS {
                let body = json!({ "action": action, "status": "ok" }).to_string();
                let (client, server) = one_shot_daemon(body).await;
                let request = call(action, cli);
                let lead = test_config(AgentRole::Lead);
                let responses = run_session(lead, Some(client), &[&request]).await;
                assert_eq!(responses[0].result.as_ref().unwrap()["isError"], false);
                let sent = server.await.unwrap();
                assert!(sent.contains(&format!(r#""cli":"{cli}""#)), "{sent}");
            }
        }

        let tools = tool_definitions();
        let control = tools.iter().find(|t| t["name"] == "rly_team_control");
        let schema = &control.unwrap()["inputSchema"]["properties"]["cli"];
        assert_eq!(schema["enum"], json!(AGENT_CLIS));
    }

    #[tokio::test]
    async fn an_operator_only_refusal_tells_the_agent_to_ask_and_handoff_is_never_forced() {
        let body = serde_json::to_string(&rly_core::ApiErrorBody {
            error: "refused".to_string(),
            code: Some(rly_core::API_CODE_OPERATOR_REQUIRED.to_string()),
        })
        .unwrap();
        let (client, server) = one_shot_answer("403 Forbidden", body).await;
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            // `force` is not an argument of the tool, so it must not get through either.
            "params": { "name": "rly_handoff", "arguments": { "summary": "s", "force": true } }
        })
        .to_string();
        let worker = test_config(AgentRole::Worker);
        let responses = run_session(worker, Some(client), &[&request]).await;
        let result = responses[0].result.as_ref().unwrap();
        assert_eq!(result["isError"], true);
        let text = result["content"][0]["text"].as_str().unwrap();
        for part in [
            "/agents/worker-1/handoff",
            "Do not retry",
            "ask the operator",
        ] {
            assert!(text.contains(part), "{text}");
        }
        let sent = server.await.unwrap();
        assert!(sent.contains(r#""force":false"#), "{sent}");
    }

    /// The bridge and the hooks work without ever opening the operator file.
    #[test]
    fn the_bridge_holds_only_the_agent_token() {
        let dir = tempfile::tempdir().unwrap();
        let config = McpServerConfig {
            repo_root: dir.path().to_path_buf(),
            ..test_config(AgentRole::Lead)
        };
        let lock = DaemonLockInfo {
            pid: 99,
            host: "127.0.0.1".to_string(),
            port: 1,
            token: "agent".to_string(),
            repo_root: dir.path().to_path_buf(),
            started_at_ms: 0,
            version: "0".to_string(),
            operator_lock: Some(dir.path().join("not-readable.json")),
        };
        let path = rly_core::daemon_lock_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string(&lock).unwrap()).unwrap();
        let client = resolve_client(&config, None).unwrap();
        assert_eq!(client.lock_info().token, "agent");
    }

    #[tokio::test]
    async fn bus_post_forwards_to_daemon_client() {
        let msg = AgentMessage {
            id: "01JMSG00000000000000000001".to_string(),
            channel: "#team-decisions".to_string(),
            from_agent: "worker-1".to_string(),
            state_node_id: String::new(),
            pinned: true,
            body: "Use Zod v4".to_string(),
            timestamp_ms: 1_700_000_000_000,
        };
        let (client, server) = one_shot_daemon(serde_json::to_string(&msg).unwrap()).await;

        let responses = run_session(
            test_config(AgentRole::Lead),
            Some(client),
            &[
                r##"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"rly_bus_post","arguments":{"target":"#team-decisions","message":"Use Zod v4","pin_decision":true}}}"##,
            ],
        )
        .await;

        assert_eq!(responses.len(), 1);
        let res = responses[0].result.as_ref().unwrap();
        assert_eq!(res["isError"], false);
        assert!(res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Use Zod v4"));

        let raw_req = server.await.unwrap();
        assert!(raw_req.starts_with("POST /api/v1/bus/send HTTP/1.1"));
        assert!(raw_req.contains("Use Zod v4"));
    }

    #[test]
    fn normalize_bus_channel_formats_dms_and_channels() {
        assert_eq!(
            normalize_bus_channel("#team-decisions", true),
            "#team-decisions"
        );
        assert_eq!(normalize_bus_channel("dm:lead", false), "dm:lead");
        assert_eq!(normalize_bus_channel("worker-2", false), "dm:worker-2");
        assert_eq!(
            normalize_bus_channel("team-decisions", true),
            "#team-decisions"
        );
    }
}
