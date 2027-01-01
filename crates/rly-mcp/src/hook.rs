//! CLI hook shim shared by `rly hook pre-edit` and `rly hook post-edit`.
//!
//! Vendor contracts (checked against Claude Code 2.1.357 and `agy` 1.6.3):
//!
//! * **Claude Code** reads `hookSpecificOutput` JSON from a `PreToolUse` hook's stdout. Only
//!   `additionalContext` (next to the tool result) and the reason of a `deny` reach the model; the
//!   reason of an `allow` does not. `permissionDecision: "allow"` also skips the permission prompt,
//!   so Relay never sends it: a warning must not grant a permission.
//! * **Antigravity** (`hooks.json`) sends camelCase JSON (`toolCall.name`, `toolCall.args.Path`,
//!   `hookEventName`) and strictly parses `{"decision", "reason"}` from `PreToolUse`. It has no
//!   `additionalContext`: the model sees the reason of a `deny`, never that of an `allow`. Its
//!   `PostToolUse` event may return `overwriteResult`, so non-blocking alerts are delivered by also
//!   running `rly hook pre-edit --format agy` there, appending the context to the tool result.
//!
//! Every path fails open: no daemon, a stale lock, a timeout, or a daemon error allows the edit.

use std::path::Path;
use std::time::Duration;

use rly_core::{
    HookPreEditRequest, HookPreEditResponse, LeaseTouchRequest, Result, WORKSPACES_SUBDIR,
};
use serde_json::{json, Map, Value};

use crate::client::DaemonHttpClient;

/// Upper bound for one hook round-trip; past it the hook fails open.
pub const HOOK_HTTP_TIMEOUT: Duration = Duration::from_secs(2);

const FILE_KEYS: &[&str] = &[
    "file_path",
    "filePath",
    "notebook_path",
    "notebookPath",
    "path",
    "target_file",
    "targetFile",
    // Antigravity tool arguments are PascalCase.
    "Path",
    "TargetFile",
    "AbsolutePath",
];
const TOOL_INPUT_KEYS: &[&str] = &[
    "tool_input",
    "toolInput",
    "input",
    "arguments",
    "args",
    "params",
];

/// Extracted fields from optional Claude Code / Antigravity hook JSON piped on stdin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookStdinPayload {
    pub agent_id: Option<String>,
    pub tool_name: Option<String>,
    pub file_path: Option<String>,
    /// `PreToolUse` / `PostToolUse`, when the CLI reports it.
    pub event_name: Option<String>,
    /// Original tool result (Antigravity `PostToolUse` only).
    pub tool_result: Option<String>,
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

    let tool_call = val.get("toolCall").or_else(|| val.get("tool_call"));
    let scopes = || std::iter::once(&val).chain(tool_call);

    HookStdinPayload {
        agent_id: first_string(&val, &["agent_id", "agentId"]),
        tool_name: first_string(&val, &["tool_name", "toolName", "tool"])
            .or_else(|| tool_call.and_then(|call| first_string(call, &["name"]))),
        file_path: first_string(&val, FILE_KEYS).or_else(|| {
            scopes().find_map(|scope| {
                TOOL_INPUT_KEYS
                    .iter()
                    .filter_map(|key| scope.get(*key))
                    .find_map(|input| first_string(input, FILE_KEYS))
            })
        }),
        event_name: first_string(&val, &["hook_event_name", "hookEventName"]),
        tool_result: val
            .get("result")
            .and_then(Value::as_str)
            .map(ToString::to_string),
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
/// Fails open: without a live, responsive daemon this returns [`safe_allow_response`] so hooks
/// never break user sessions.
pub async fn run_hook_pre_edit(
    repo_root: &Path,
    agent_id: &str,
    file_path: Option<&str>,
    tool_name: Option<&str>,
) -> Result<HookPreEditResponse> {
    Ok(run_hook_pre_edit_request(
        repo_root,
        &HookPreEditRequest {
            agent_id: agent_id.to_string(),
            file_path: file_path.map(ToString::to_string),
            tool_name: tool_name.map(ToString::to_string),
            workspace: None,
            symbols: Vec::new(),
        },
    )
    .await)
}

/// [`run_hook_pre_edit`] with a full request (explicit workspace / symbols). Never fails.
pub async fn run_hook_pre_edit_request(
    repo_root: &Path,
    req: &HookPreEditRequest,
) -> HookPreEditResponse {
    let result = match hook_client(repo_root) {
        Ok(client) => client.hook_pre_edit(req).await,
        Err(err) => Err(err),
    };
    result.unwrap_or_else(|err| {
        tracing::debug!(%err, "pre-edit hook failed open");
        safe_allow_response()
    })
}

/// Execute `rly hook post-edit`: refresh soft leases for a file that was just edited.
/// Best effort; returns whether the daemon recorded the touch.
pub async fn run_hook_post_edit(repo_root: &Path, workspace: &str, file_path: &str) -> bool {
    let result = match hook_client(repo_root) {
        Ok(client) => {
            client
                .lease_touch(&LeaseTouchRequest {
                    workspace: workspace.to_string(),
                    file_path: file_path.to_string(),
                })
                .await
        }
        Err(err) => Err(err),
    };
    match result {
        Ok(_) => true,
        Err(err) => {
            tracing::debug!(%err, "post-edit hook skipped");
            false
        }
    }
}

fn hook_client(repo_root: &Path) -> Result<DaemonHttpClient> {
    DaemonHttpClient::from_repo_root_with_timeout(repo_root, HOOK_HTTP_TIMEOUT)
}

/// Workspace directory name of a file located under `.relay/workspaces/<name>/`.
pub fn workspace_from_file_path(file_path: &str) -> Option<String> {
    let normalized = file_path.replace('\\', "/");
    let marker = format!("/.relay/{WORKSPACES_SUBDIR}/");
    let (_, rest) = normalized.split_once(&marker)?;
    let (name, file) = rest.split_once('/')?;
    (!name.is_empty() && !file.is_empty()).then(|| name.to_string())
}

/// Human-readable text: the daemon's `injected_context`, or a rendering of the structured fields
/// when it is empty. Of an edit that may happen, the lease warnings are not in that rendering: the
/// daemon leaves out what it has said before (`KNOWN-LIMITS.md` 4.4), and only the fields still
/// have it.
pub fn hook_context_text(resp: &HookPreEditResponse) -> String {
    let injected = resp.injected_context.trim();
    if !injected.is_empty() {
        return injected.to_string();
    }
    let (mut lines, alerts) = if resp.allow {
        (Vec::new(), &[][..])
    } else {
        let collisions = resp.collisions.iter().map(|c| c.message.clone());
        (collisions.collect(), resp.alerts.as_slice())
    };
    for (title, messages) in [
        ("#ast-alerts:", alerts),
        ("#team-decisions:", resp.team_decisions.as_slice()),
    ] {
        if !messages.is_empty() {
            lines.push(title.to_string());
            lines.extend(
                messages
                    .iter()
                    .map(|m| format!("- [{}] {}", m.from_agent, m.body)),
            );
        }
    }
    lines.join("\n").trim().to_string()
}

fn deny_reason(context: &str) -> String {
    let notice = "Edit blocked by Relay: another agent holds a soft lease on this code \
                  ([semantic] block_on_collision = true).";
    if context.is_empty() {
        notice.to_string()
    } else {
        format!("{notice}\n{context}")
    }
}

fn collision_reason(resp: &HookPreEditResponse) -> String {
    let messages: Vec<&str> = resp.collisions.iter().map(|c| c.message.as_str()).collect();
    messages.join("\n")
}

/// Text pushed into the model's context: exactly what the daemon chose to inject for this edit.
/// An empty text with collisions means that the agent has read those warnings already; only an
/// edit that is refused must always say why. Alert history (`alerts`) is never repeated here.
fn model_context(resp: &HookPreEditResponse) -> String {
    match resp.injected_context.trim() {
        "" if !resp.allow => collision_reason(resp),
        injected => injected.to_string(),
    }
}

/// Render the Claude Code `PreToolUse` hook output. `None` when there is nothing to report.
///
/// A warning is only `additionalContext`; whether the edit may happen stays with Claude Code.
pub fn claude_pre_edit_output(resp: &HookPreEditResponse) -> Option<Value> {
    let context = model_context(resp);
    if resp.allow && context.is_empty() {
        return None;
    }
    let mut output = Map::new();
    output.insert("hookEventName".to_string(), json!("PreToolUse"));
    if resp.allow {
        output.insert("additionalContext".to_string(), json!(context));
    } else {
        output.insert("permissionDecision".to_string(), json!("deny"));
        output.insert(
            "permissionDecisionReason".to_string(),
            json!(deny_reason(&context)),
        );
    }
    Some(json!({ "hookSpecificOutput": output }))
}

/// Render the Antigravity hook output for the event named in `payload` (`PreToolUse` when absent).
/// `None` when there is nothing to report, which before an edit is everything but a block: the
/// `PostToolUse` run delivers the warning.
pub fn agy_pre_edit_output(
    resp: &HookPreEditResponse,
    payload: &HookStdinPayload,
) -> Option<Value> {
    let context = model_context(resp);
    if payload.event_name.as_deref() == Some("PostToolUse") {
        // `overwriteResult` replaces the result, so only use it when the original is known.
        let original = payload.tool_result.as_deref()?;
        if context.is_empty() {
            return None;
        }
        return Some(json!({ "overwriteResult": format!("{original}\n\n{context}") }));
    }
    (!resp.allow).then(|| json!({ "decision": "deny", "reason": deny_reason(&context) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    use rly_core::{
        daemon_lock_path, AgentMessage, DaemonLockInfo, LeaseCollision, LeaseCollisionKind,
        SemanticLease,
    };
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
            operator_lock: None,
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
        let claude =
            r#"{"tool_name":"Edit","tool_input":{"file_path":"crates/rly-cli/src/main.rs"}}"#;
        let parsed = parse_hook_stdin_json(claude);
        assert_eq!(parsed.tool_name.as_deref(), Some("Edit"));
        assert_eq!(
            parsed.file_path.as_deref(),
            Some("crates/rly-cli/src/main.rs")
        );

        let agy =
            r#"{"agent_id":"worker-2","toolName":"write_file","arguments":{"path":"src/lib.rs"}}"#;
        let parsed2 = parse_hook_stdin_json(agy);
        assert_eq!(parsed2.agent_id.as_deref(), Some("worker-2"));
        assert_eq!(parsed2.tool_name.as_deref(), Some("write_file"));
        assert_eq!(parsed2.file_path.as_deref(), Some("src/lib.rs"));

        // Invalid or empty stdin never panics.
        assert_eq!(parse_hook_stdin_json(""), HookStdinPayload::default());
        assert_eq!(
            parse_hook_stdin_json("not json"),
            HookStdinPayload::default()
        );
    }

    #[test]
    fn parses_notebook_and_agy_tool_call_payloads() {
        let notebook = r#"{"hook_event_name":"PreToolUse","tool_name":"NotebookEdit","tool_input":{"notebook_path":"/w/a.ipynb"}}"#;
        let parsed = parse_hook_stdin_json(notebook);
        assert_eq!(parsed.file_path.as_deref(), Some("/w/a.ipynb"));
        assert_eq!(parsed.event_name.as_deref(), Some("PreToolUse"));

        // Captured from agy 1.6.3 (trimmed).
        let agy = r#"{"cwd":"C:\\w","error":"","hookEventName":"PostToolUse","result":"Created file.","stepIdx":2,"toolCall":{"args":{"Content":"hi","Overwrite":true,"Path":"C:\\w\\hello.txt"},"id":"call_1","name":"write_file"}}"#;
        let parsed = parse_hook_stdin_json(agy);
        assert_eq!(parsed.tool_name.as_deref(), Some("write_file"));
        assert_eq!(parsed.file_path.as_deref(), Some("C:\\w\\hello.txt"));
        assert_eq!(parsed.event_name.as_deref(), Some("PostToolUse"));
        assert_eq!(parsed.tool_result.as_deref(), Some("Created file."));
    }

    const ALERT: &str = "SEMANTIC ALERT: 'worker-auth' holds an active lease on 'UserSession'";

    fn collision_response(allow: bool) -> HookPreEditResponse {
        HookPreEditResponse {
            allow,
            injected_context: format!("{ALERT}\nPinned #team-decisions"),
            collisions: vec![LeaseCollision {
                kind: LeaseCollisionKind::SameFile,
                lease: SemanticLease {
                    id: "01JLEASE".to_string(),
                    workspace_id: "ws-auth".to_string(),
                    agent_id: "worker-auth".to_string(),
                    file_path: "src/auth/session.ts".to_string(),
                    symbol_name: "UserSession".to_string(),
                    symbol_kind: "interface".to_string(),
                    acquired_at_ms: 1,
                },
                target_file: "src/auth/session.ts".to_string(),
                via_import: None,
                message: ALERT.to_string(),
            }],
            ..safe_allow_response()
        }
    }

    fn decisions_only_response() -> HookPreEditResponse {
        HookPreEditResponse {
            injected_context: "Pinned #team-decisions".to_string(),
            ..safe_allow_response()
        }
    }

    #[test]
    fn claude_output_delivers_context_and_decisions() {
        assert_eq!(claude_pre_edit_output(&safe_allow_response()), None);

        let warned = claude_pre_edit_output(&collision_response(true)).unwrap();
        let out = &warned["hookSpecificOutput"];
        assert_eq!(out["hookEventName"], "PreToolUse");
        assert!(out.get("permissionDecision").is_none());
        assert!(out.get("permissionDecisionReason").is_none());
        assert_eq!(
            out["additionalContext"],
            format!("{ALERT}\nPinned #team-decisions")
        );

        let blocked = claude_pre_edit_output(&collision_response(false)).unwrap();
        let out = &blocked["hookSpecificOutput"];
        assert_eq!(out["permissionDecision"], "deny");
        assert!(out["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .contains(ALERT));
    }

    #[test]
    fn context_without_collision_never_auto_approves_the_edit() {
        let resp = decisions_only_response();
        let claude = claude_pre_edit_output(&resp).unwrap();
        let out = &claude["hookSpecificOutput"];
        assert_eq!(out["additionalContext"], "Pinned #team-decisions");
        assert!(out.get("permissionDecision").is_none());
        assert_eq!(
            agy_pre_edit_output(&resp, &HookStdinPayload::default()),
            None
        );
    }

    #[test]
    fn alert_history_alone_is_not_pushed_to_the_model() {
        let resp = HookPreEditResponse {
            alerts: vec![AgentMessage {
                id: "01JMSG".to_string(),
                channel: "#ast-alerts".to_string(),
                from_agent: "soft-lease".to_string(),
                state_node_id: String::new(),
                pinned: false,
                body: ALERT.to_string(),
                timestamp_ms: 1,
            }],
            ..safe_allow_response()
        };
        let post = HookStdinPayload {
            event_name: Some("PostToolUse".to_string()),
            tool_result: Some("ok".to_string()),
            ..Default::default()
        };
        assert_eq!(claude_pre_edit_output(&resp), None);
        assert_eq!(agy_pre_edit_output(&resp, &post), None);
        assert_eq!(hook_context_text(&resp), "");
        let refused = HookPreEditResponse {
            allow: false,
            ..resp
        };
        assert!(hook_context_text(&refused).contains(ALERT));
    }

    /// `KNOWN-LIMITS.md` 4.4: the daemon warns of a lease once, and says so by injecting nothing
    /// the next time. The collision itself is still in its answer.
    #[test]
    fn a_warning_the_daemon_does_not_repeat_is_not_made_up_from_the_collisions() {
        let post = HookStdinPayload {
            event_name: Some("PostToolUse".to_string()),
            tool_result: Some("ok".to_string()),
            ..Default::default()
        };
        let silent = |allow: bool| HookPreEditResponse {
            injected_context: String::new(),
            ..collision_response(allow)
        };
        assert_eq!(claude_pre_edit_output(&silent(true)), None);
        assert_eq!(agy_pre_edit_output(&silent(true), &post), None);
        assert_eq!(hook_context_text(&silent(true)), "");

        // A refused edit says why, whatever was said before.
        let claude = claude_pre_edit_output(&silent(false)).unwrap();
        let reason = &claude["hookSpecificOutput"]["permissionDecisionReason"];
        assert!(reason.as_str().unwrap().contains(ALERT));
        let agy = agy_pre_edit_output(&silent(false), &HookStdinPayload::default()).unwrap();
        assert!(agy["reason"].as_str().unwrap().contains(ALERT));
        assert_eq!(hook_context_text(&silent(false)), ALERT);
    }

    #[test]
    fn agy_output_follows_the_hook_event() {
        let pre = HookStdinPayload {
            event_name: Some("PreToolUse".to_string()),
            ..Default::default()
        };
        assert_eq!(agy_pre_edit_output(&safe_allow_response(), &pre), None);
        // A warning grants nothing; the `PostToolUse` run below delivers it.
        assert_eq!(agy_pre_edit_output(&collision_response(true), &pre), None);
        let denied = agy_pre_edit_output(&collision_response(false), &pre).unwrap();
        assert_eq!(denied["decision"], "deny");
        assert!(denied["reason"].as_str().unwrap().contains(ALERT));

        let post = HookStdinPayload {
            event_name: Some("PostToolUse".to_string()),
            tool_result: Some("Created file.".to_string()),
            ..Default::default()
        };
        assert_eq!(
            agy_pre_edit_output(&collision_response(true), &post),
            Some(json!({
                "overwriteResult": format!("Created file.\n\n{ALERT}\nPinned #team-decisions")
            }))
        );
        assert_eq!(agy_pre_edit_output(&safe_allow_response(), &post), None);
        // Never clobber a result we were not given.
        let unknown = HookStdinPayload {
            tool_result: None,
            ..post
        };
        assert_eq!(
            agy_pre_edit_output(&collision_response(true), &unknown),
            None
        );
    }

    #[test]
    fn workspace_is_derived_from_relay_workspace_paths() {
        assert_eq!(
            workspace_from_file_path("C:\\repo\\.relay\\workspaces\\ws-a\\src\\x.ts").as_deref(),
            Some("ws-a")
        );
        assert_eq!(
            workspace_from_file_path("/repo/.relay/workspaces/ws-a/x.ts").as_deref(),
            Some("ws-a")
        );
        assert_eq!(workspace_from_file_path("/repo/src/x.ts"), None);
        assert_eq!(workspace_from_file_path("src/x.ts"), None);
    }

    fn write_lock(repo: &Path, port: u16) {
        let lock_path = daemon_lock_path(repo);
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let lock = DaemonLockInfo {
            pid: 1234,
            host: "127.0.0.1".to_string(),
            port,
            token: "hook-tok".to_string(),
            repo_root: repo.to_path_buf(),
            started_at_ms: 1,
            version: "0.1.0".to_string(),
            operator_lock: None,
        };
        fs::write(&lock_path, serde_json::to_string(&lock).unwrap()).unwrap();
    }

    #[tokio::test]
    async fn hooks_fail_open_on_corrupt_stale_and_hung_daemons() {
        let dir = tempdir().unwrap();
        assert!(!run_hook_post_edit(dir.path(), "ws", "a.rs").await);

        // Hung daemon: accepts connections (kernel backlog) but never answers.
        let hung = TcpListener::bind("127.0.0.1:0").await.unwrap();
        write_lock(dir.path(), hung.local_addr().unwrap().port());
        let started = std::time::Instant::now();
        let (pre, post) = tokio::join!(
            run_hook_pre_edit(dir.path(), "w", Some("a.rs"), None),
            run_hook_post_edit(dir.path(), "ws", "a.rs"),
        );
        assert_eq!(pre.unwrap(), safe_allow_response());
        assert!(!post);
        assert!(started.elapsed() < HOOK_HTTP_TIMEOUT * 3);

        // Stale lock: nothing listens on the recorded port any more.
        drop(hung);
        let pre = run_hook_pre_edit(dir.path(), "w", Some("a.rs"), None).await;
        assert_eq!(pre.unwrap(), safe_allow_response());

        fs::write(daemon_lock_path(dir.path()), "{ not json").unwrap();
        let pre = run_hook_pre_edit(dir.path(), "w", Some("a.rs"), None).await;
        assert_eq!(pre.unwrap(), safe_allow_response());
    }
}
