use std::path::Path;

use rly_core::{daemon_lock_path, HookPreEditRequest, HookPreEditResponse, Result};
use serde_json::Value;

use crate::client::DaemonHttpClient;

/// Extracted fields from optional Claude Code / Antigravity hook JSON piped on stdin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookStdinPayload {
    pub agent_id: Option<String>,
    pub tool_name: Option<String>,
    pub file_path: Option<String>,
}

/// Safe fallback response returned when `rlyd` is not running so CLI hooks never break user sessions.
pub fn safe_allow_response() -> HookPreEditResponse {
    HookPreEditResponse {
        allow: true,
        alerts: Vec::new(),
        team_decisions: Vec::new(),
        injected_context: String::new(),
        collisions: Vec::new(),
    }
}

/// Parse optional Claude Code / Antigravity PreToolUse hook JSON from stdin.
/// Never fails on empty or malformed input; extracts best-effort `tool_name`, `file_path`, and `agent_id`.
pub fn parse_hook_stdin_json(raw: &str) -> HookStdinPayload {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return HookStdinPayload::default();
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return HookStdinPayload::default();
    };

    let agent_id = first_string(&val, &["agent_id", "agentId"]);
    let tool_name = first_string(&val, &["tool_name", "toolName", "tool"]);

    let file_path = first_string(
        &val,
        &["file_path", "filePath", "path", "target_file", "targetFile"],
    )
    .or_else(|| {
        for container_key in ["tool_input", "toolInput", "input", "arguments", "params"] {
            if let Some(obj) = val.get(container_key) {
                if let Some(found) = first_string(
                    obj,
                    &["file_path", "filePath", "path", "target_file", "targetFile"],
                ) {
                    return Some(found);
                }
            }
        }
        None
    });

    HookStdinPayload {
        agent_id,
        tool_name,
        file_path,
    }
}

fn first_string(val: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = val.get(*key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Execute the ephemeral `rly hook pre-edit` check against `rlyd`.
///
/// If no `.relay/daemon.json` lock exists, returns a safe `allow = true` empty response so
/// hooks never break user sessions outside an active Relay daemon.
pub async fn run_hook_pre_edit(
    repo_root: &Path,
    agent_id: &str,
    file_path: Option<&str>,
    tool_name: Option<&str>,
) -> Result<HookPreEditResponse> {
    if !daemon_lock_path(repo_root).is_file() {
        return Ok(safe_allow_response());
    }

    let client = DaemonHttpClient::from_repo_root(repo_root)?;
    let req = HookPreEditRequest {
        agent_id: agent_id.to_string(),
        file_path: file_path.map(ToString::to_string),
        tool_name: tool_name.map(ToString::to_string),
        workspace: None,
        symbols: Vec::new(),
    };
    client.hook_pre_edit(&req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    use rly_core::{AgentMessage, DaemonLockInfo};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn returns_safe_allow_when_no_daemon_lock_exists() {
        let dir = tempdir().unwrap();
        let resp = run_hook_pre_edit(dir.path(), "worker-1", Some("src/lib.rs"), Some("Edit"))
            .await
            .unwrap();
        assert!(resp.allow);
        assert!(resp.alerts.is_empty());
        assert!(resp.team_decisions.is_empty());
        assert!(resp.injected_context.is_empty());
    }

    #[tokio::test]
    async fn calls_daemon_when_lock_exists() {
        let dir = tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();

            let resp_body = serde_json::to_string(&HookPreEditResponse {
                allow: true,
                alerts: Vec::new(),
                team_decisions: vec![AgentMessage {
                    id: "01JDEC00000000000000000001".to_string(),
                    channel: "#team-decisions".to_string(),
                    from_agent: "lead".to_string(),
                    state_node_id: String::new(),
                    pinned: true,
                    body: "Never mutate global config".to_string(),
                    timestamp_ms: 1_700_000_000_000,
                }],
                injected_context: "Pinned #team-decisions:\n- Never mutate global config"
                    .to_string(),
                collisions: Vec::new(),
            })
            .unwrap();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            socket.write_all(http.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
            req
        });

        let lock_path = daemon_lock_path(dir.path());
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let lock = DaemonLockInfo {
            pid: 1234,
            host: "127.0.0.1".to_string(),
            port,
            token: "hook-tok".to_string(),
            repo_root: PathBuf::from(dir.path()),
            started_at_ms: 1_700_000_000_000,
            version: "0.1.0".to_string(),
        };
        fs::write(&lock_path, serde_json::to_string(&lock).unwrap()).unwrap();

        let resp = run_hook_pre_edit(dir.path(), "worker-1", Some("src/main.rs"), Some("Edit"))
            .await
            .unwrap();
        assert!(resp.allow);
        assert_eq!(resp.team_decisions.len(), 1);
        assert!(resp.injected_context.contains("Never mutate global config"));

        let raw_req = server.await.unwrap();
        assert!(raw_req.starts_with("POST /api/v1/hook/pre-edit HTTP/1.1"));
        assert!(raw_req.contains("src/main.rs"));
    }

    #[test]
    fn parses_claude_and_antigravity_hook_stdin_json() {
        let claude = r#"{"tool_name":"Edit","tool_input":{"file_path":"crates/rly-cli/src/main.rs"}}"#;
        let parsed = parse_hook_stdin_json(claude);
        assert_eq!(parsed.tool_name.as_deref(), Some("Edit"));
        assert_eq!(
            parsed.file_path.as_deref(),
            Some("crates/rly-cli/src/main.rs")
        );

        let agy = r#"{"agent_id":"worker-2","toolName":"write_file","arguments":{"path":"src/lib.rs"}}"#;
        let parsed2 = parse_hook_stdin_json(agy);
        assert_eq!(parsed2.agent_id.as_deref(), Some("worker-2"));
        assert_eq!(parsed2.tool_name.as_deref(), Some("write_file"));
        assert_eq!(parsed2.file_path.as_deref(), Some("src/lib.rs"));

        // Invalid or empty stdin never panics.
        assert_eq!(parse_hook_stdin_json(""), HookStdinPayload::default());
        assert_eq!(parse_hook_stdin_json("not json"), HookStdinPayload::default());
    }
}
