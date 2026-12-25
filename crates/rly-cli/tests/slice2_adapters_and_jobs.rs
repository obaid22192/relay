use std::collections::BTreeMap;
#[cfg(windows)]
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rly_core::{
    AdapterMode, AgentAdapter, AgentRole, CommandSpec, ComputeProfile, EffortLevel, SpawnConfig,
    StreamEvent,
};
use rly_runtime::{
    adapter_for_cli, AntigravityAdapter, ClaudeAdapter, GenericPtyAdapter, PtySession,
};
#[cfg(windows)]
use rly_runtime::{is_pid_alive, ManagedChild};
use tempfile::TempDir;

fn sample_spawn_config(cli: &str, model: &str, effort: EffortLevel) -> SpawnConfig {
    SpawnConfig {
        agent_id: "worker-1".to_string(),
        workspace_id: "ws-1".to_string(),
        workspace_path: PathBuf::from("."),
        role: AgentRole::Worker,
        compute: ComputeProfile {
            cli: cli.to_string(),
            model: model.to_string(),
            effort,
        },
        mode: AdapterMode::StructuredStream,
        initial_prompt: Some("Implement OAuth2 PKCE".to_string()),
        append_system_prompt: Some("Obey #team-decisions".to_string()),
        mcp_config_path: Some(PathBuf::from(".relay/runtime/worker-1/mcp.json")),
        settings_path: Some(PathBuf::from(".relay/runtime/worker-1/settings.json")),
        json_schema: Some(r#"{"type":"object"}"#.to_string()),
        resume_session_id: Some("sess_prev_001".to_string()),
        agy_mode: Some("agentic".to_string()),
        env: BTreeMap::new(),
        cli_binary_override: None,
        extra_args: Vec::new(),
        agent_token: None,
        operator_dir: None,
    }
}

fn assert_has_flag_value(args: &[String], flag: &str, expected: &str) {
    let pos = args
        .iter()
        .position(|a| a == flag)
        .unwrap_or_else(|| panic!("missing flag `{flag}` in args: {args:?}"));
    let actual = args
        .get(pos + 1)
        .unwrap_or_else(|| panic!("flag `{flag}` missing value in args: {args:?}"));
    assert_eq!(actual, expected, "unexpected value for `{flag}`");
}

#[test]
fn claude_adapter_build_command_and_ndjson_parsing() {
    let adapter = ClaudeAdapter;
    assert_eq!(adapter.cli_name(), "claude");
    assert_eq!(adapter.mode(), AdapterMode::StructuredStream);
    assert_eq!(adapter_for_cli("claude").cli_name(), "claude");

    let cfg = sample_spawn_config("claude", "sonnet", EffortLevel::Medium);
    let spec = adapter.build_command(&cfg).expect("Claude build_command");
    assert_eq!(spec.program, "claude");
    assert!(spec.args.contains(&"-p".to_string()));
    assert_has_flag_value(&spec.args, "--input-format", "stream-json");
    assert_has_flag_value(&spec.args, "--output-format", "stream-json");
    assert_has_flag_value(&spec.args, "--model", "sonnet");
    assert_has_flag_value(&spec.args, "--effort", "medium");
    assert_has_flag_value(
        &spec.args,
        "--mcp-config",
        ".relay/runtime/worker-1/mcp.json",
    );
    assert_has_flag_value(
        &spec.args,
        "--settings",
        ".relay/runtime/worker-1/settings.json",
    );
    assert_has_flag_value(&spec.args, "--append-system-prompt", "Obey #team-decisions");
    assert_has_flag_value(&spec.args, "--resume", "sess_prev_001");

    // 1. Session init
    let init_line =
        r#"{"type":"system","subtype":"init","session_id":"sess_abc","model":"claude-sonnet-4"}"#;
    match adapter.parse_stream_line(init_line) {
        Some(StreamEvent::SessionInit {
            session_id,
            model,
            cli,
        }) => {
            assert_eq!(session_id, "sess_abc");
            assert_eq!(model.as_deref(), Some("claude-sonnet-4"));
            assert_eq!(cli, "claude");
        }
        other => panic!("expected SessionInit, got {other:?}"),
    }

    // 2. Assistant text
    let text_line =
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Working on auth"}]}}"#;
    match adapter.parse_stream_line(text_line) {
        Some(StreamEvent::AssistantText { text, .. }) => {
            assert!(text.contains("Working on auth"));
        }
        other => panic!("expected AssistantText, got {other:?}"),
    }

    // 3. Tool use
    let tool_line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu_1","name":"Edit","input":{"file_path":"src/auth.rs"}}]}}"#;
    match adapter.parse_stream_line(tool_line) {
        Some(StreamEvent::ToolUse {
            tool_name,
            tool_use_id,
            input,
        }) => {
            assert_eq!(tool_name, "Edit");
            assert_eq!(tool_use_id.as_deref(), Some("tu_1"));
            assert_eq!(input["file_path"], "src/auth.rs");
        }
        other => panic!("expected ToolUse, got {other:?}"),
    }

    // 4. Usage event
    let usage_line = r#"{"type":"usage","usage":{"input_tokens":1000,"output_tokens":250,"cache_read_input_tokens":400,"cache_creation_input_tokens":100},"cost_usd":0.015}"#;
    match adapter.parse_stream_line(usage_line) {
        Some(StreamEvent::Usage { usage }) => {
            assert_eq!(usage.input_tokens, 1000);
            assert_eq!(usage.output_tokens, 250);
            assert_eq!(usage.cache_read_tokens, 400);
            assert_eq!(usage.cache_write_tokens, 100);
            assert!((usage.cost_usd - 0.015).abs() < 1e-6);
        }
        other => panic!("expected Usage, got {other:?}"),
    }

    // 5. Turn complete with usage + cost
    let result_line = r#"{"type":"result","subtype":"success","session_id":"sess_abc","result":"All done","is_error":false,"total_cost_usd":0.042,"usage":{"input_tokens":2000,"output_tokens":500,"cache_read_input_tokens":800,"cache_creation_input_tokens":200}}"#;
    match adapter.parse_stream_line(result_line) {
        Some(StreamEvent::TurnComplete {
            session_id,
            result_text,
            usage,
            is_error,
        }) => {
            assert_eq!(session_id.as_deref(), Some("sess_abc"));
            assert_eq!(result_text.as_deref(), Some("All done"));
            assert!(!is_error);
            let u = usage.expect("TurnComplete should carry TokenUsage");
            assert_eq!(u.input_tokens, 2000);
            assert_eq!(u.output_tokens, 500);
            assert_eq!(u.cache_read_tokens, 800);
            assert_eq!(u.cache_write_tokens, 200);
            assert!((u.cost_usd - 0.042).abs() < 1e-6);
        }
        other => panic!("expected TurnComplete, got {other:?}"),
    }

    // 6. Error event
    let err_line = r#"{"type":"error","error":{"message":"context window exceeded"}}"#;
    match adapter.parse_stream_line(err_line) {
        Some(StreamEvent::Error { message, .. }) => {
            assert!(message.contains("context window exceeded"));
        }
        other => panic!("expected Error, got {other:?}"),
    }
}

#[test]
fn antigravity_adapter_build_command_and_ndjson_parsing() {
    let adapter = AntigravityAdapter;
    assert_eq!(adapter.cli_name(), "agy");
    assert_eq!(adapter.mode(), AdapterMode::StructuredStream);
    assert_eq!(adapter_for_cli("agy").cli_name(), "agy");

    let cfg = sample_spawn_config("agy", "gemini-4-neon-high", EffortLevel::High);
    let spec = adapter
        .build_command(&cfg)
        .expect("Antigravity build_command");
    assert_eq!(spec.program, "agy");
    assert!(
        !spec.args.contains(&"-p".to_string()),
        "agy 1.6.3 must NOT pass -p (it takes a value and swallows the next flag): {:?}",
        spec.args
    );
    assert!(
        !spec.args.contains(&"--append-system-prompt".to_string()),
        "agy has no --append-system-prompt flag (system prompt is folded into the first user turn): {:?}",
        spec.args
    );
    assert_has_flag_value(&spec.args, "--input-format", "stream-json");
    assert_has_flag_value(&spec.args, "--output-format", "stream-json");
    assert_has_flag_value(&spec.args, "--model", "gemini-4-neon-high");
    assert_has_flag_value(&spec.args, "--effort", "high");
    assert_has_flag_value(
        &spec.args,
        "--settings",
        ".relay/runtime/worker-1/settings.json",
    );
    assert_has_flag_value(&spec.args, "--add-dir", ".relay/runtime/worker-1");
    assert_has_flag_value(&spec.args, "--json-schema", r#"{"type":"object"}"#);
    assert_has_flag_value(&spec.args, "--resume", "sess_prev_001");
    assert_eq!(
        spec.env
            .get("RLY_HANDOFF_SYSTEM_PROMPT")
            .map(String::as_str),
        Some("Obey #team-decisions")
    );

    // Real agy 1.6.3 stdin user turn envelope uses `event: "user"`
    let turn_json: serde_json::Value = serde_json::from_str(
        &adapter
            .format_user_turn("Check auth session")
            .expect("format_user_turn"),
    )
    .expect("valid user turn JSON");
    assert_eq!(turn_json["event"], "user");
    assert_eq!(turn_json["message"]["role"], "user");
    assert_eq!(
        turn_json["message"]["content"][0]["text"],
        "Check auth session"
    );

    // Real agy 1.6.3 `init` event
    let init_line =
        r#"{"event":"init","conversation_id":"conv_999","init":{"model":"gemini-4-neon-high"}}"#;
    match adapter.parse_stream_line(init_line) {
        Some(StreamEvent::SessionInit {
            session_id,
            model,
            cli,
        }) => {
            assert_eq!(session_id, "conv_999");
            assert_eq!(model.as_deref(), Some("gemini-4-neon-high"));
            assert_eq!(cli, "agy");
        }
        other => panic!("expected SessionInit, got {other:?}"),
    }

    // Real agy 1.6.3 `step_update` agent_response text_delta event
    let text_line = r#"{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"Verified schema"}}"#;
    match adapter.parse_stream_line(text_line) {
        Some(StreamEvent::AssistantText { text, is_delta }) => {
            assert_eq!(text, "Verified schema");
            assert!(is_delta);
        }
        other => panic!("expected AssistantText, got {other:?}"),
    }

    // Real agy 1.6.3 `step_update` tool ACTIVE + DONE events
    let tool_active = r#"{"event":"step_update","step_update":{"step_type":"tool","step_index":3,"state":"ACTIVE","tool_name":"edit_file","tool_info":{"parameters":{"Path":"src/auth.rs"}}}}"#;
    match adapter.parse_stream_line(tool_active) {
        Some(StreamEvent::ToolUse {
            tool_name,
            tool_use_id,
            input,
        }) => {
            assert_eq!(tool_name, "edit_file");
            assert_eq!(tool_use_id.as_deref(), Some("3"));
            assert_eq!(input["Path"], "src/auth.rs");
        }
        other => panic!("expected ToolUse, got {other:?}"),
    }

    let tool_done = r#"{"event":"step_update","step_update":{"step_type":"tool","step_index":3,"state":"DONE","tool_name":"edit_file","tool_info":{"output":"Edited"}}}"#;
    match adapter.parse_stream_line(tool_done) {
        Some(StreamEvent::ToolResult {
            tool_use_id,
            content,
            is_error,
        }) => {
            assert_eq!(tool_use_id.as_deref(), Some("3"));
            assert_eq!(content, "Edited");
            assert!(!is_error);
        }
        other => panic!("expected ToolResult, got {other:?}"),
    }

    // Real agy 1.6.3 `result` event with status, response, and usage
    let result_line = r#"{"event":"result","result":{"conversation_id":"conv_999","status":"SUCCESS","response":"Handoff complete","usage":{"input_tokens":900,"output_tokens":150,"cache_read_tokens":300,"cache_write_tokens":50}}}"#;
    match adapter.parse_stream_line(result_line) {
        Some(StreamEvent::TurnComplete {
            session_id,
            result_text,
            usage,
            is_error,
        }) => {
            assert_eq!(session_id.as_deref(), Some("conv_999"));
            assert_eq!(result_text.as_deref(), Some("Handoff complete"));
            assert!(!is_error);
            let u = usage.expect("usage");
            assert_eq!(u.input_tokens, 900);
            assert_eq!(u.output_tokens, 150);
            assert_eq!(u.cache_read_tokens, 300);
            assert_eq!(u.cache_write_tokens, 50);
        }
        other => panic!("expected TurnComplete, got {other:?}"),
    }

    // Real agy 1.6.3 `result` ERROR event
    let err_result_line = r#"{"event":"result","result":{"conversation_id":"conv_999","status":"ERROR","error":{"message":"context limit"}}}"#;
    match adapter.parse_stream_line(err_result_line) {
        Some(StreamEvent::TurnComplete {
            result_text,
            is_error,
            ..
        }) => {
            assert!(is_error);
            assert_eq!(result_text.as_deref(), Some("context limit"));
        }
        other => panic!("expected error TurnComplete, got {other:?}"),
    }
}

#[cfg(windows)]
#[test]
fn windows_job_object_terminates_parent_and_detached_grandchild() {
    let temp = TempDir::new().expect("tempdir");
    let pid_file = temp.path().join("grandchild.pid");
    let pid_file_str = pid_file.to_string_lossy().replace('\'', "''");

    let ps_script = format!(
        "$p = Start-Process powershell -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 120' -WindowStyle Hidden -PassThru; \
         [System.IO.File]::WriteAllText('{pid_file_str}', $p.Id.ToString()); \
         Start-Sleep -Seconds 120"
    );

    let spec = CommandSpec {
        program: "powershell".to_string(),
        args: vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            ps_script,
        ],
        cwd: temp.path().to_path_buf(),
        env: BTreeMap::new(),
    };

    let mut child = ManagedChild::spawn(&spec).expect("spawn parent inside Windows Job Object");
    let parent_pid = child.pid();
    assert!(
        is_pid_alive(parent_pid),
        "parent PID {parent_pid} must be alive right after spawn"
    );

    // Wait up to 10s for the parent PowerShell process to spawn the detached grandchild and write its PID
    let deadline = Instant::now() + Duration::from_secs(10);
    let grandchild_pid: u32 = loop {
        if let Ok(contents) = fs::read_to_string(&pid_file) {
            if let Ok(pid) = contents.trim().parse::<u32>() {
                break pid;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for grandchild PID file at {}",
            pid_file.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    };

    assert!(
        is_pid_alive(grandchild_pid),
        "grandchild PID {grandchild_pid} must be alive before terminate()"
    );

    // Terminate ManagedChild (and its Job Object)
    child.terminate().expect("terminate ManagedChild");

    // Both parent and detached grandchild must be dead within 5s
    let reap_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < reap_deadline {
        if !is_pid_alive(parent_pid) && !is_pid_alive(grandchild_pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    panic!(
        "Job Object failed to reap process tree: parent_alive={} ({}), grandchild_alive={} ({})",
        is_pid_alive(parent_pid),
        parent_pid,
        is_pid_alive(grandchild_pid),
        grandchild_pid
    );
}

#[cfg(windows)]
#[test]
fn windows_job_object_drop_cleans_up_process_tree() {
    let temp = TempDir::new().expect("tempdir");
    let pid_file = temp.path().join("drop_grandchild.pid");
    let pid_file_str = pid_file.to_string_lossy().replace('\'', "''");

    let ps_script = format!(
        "$p = Start-Process powershell -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 120' -WindowStyle Hidden -PassThru; \
         [System.IO.File]::WriteAllText('{pid_file_str}', $p.Id.ToString()); \
         Start-Sleep -Seconds 120"
    );

    let spec = CommandSpec {
        program: "powershell".to_string(),
        args: vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            ps_script,
        ],
        cwd: temp.path().to_path_buf(),
        env: BTreeMap::new(),
    };

    let child = ManagedChild::spawn(&spec).expect("spawn parent inside Job Object");
    let parent_pid = child.pid();

    let deadline = Instant::now() + Duration::from_secs(10);
    let grandchild_pid: u32 = loop {
        if let Ok(contents) = fs::read_to_string(&pid_file) {
            if let Ok(pid) = contents.trim().parse::<u32>() {
                break pid;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for PID file");
        std::thread::sleep(Duration::from_millis(50));
    };

    assert!(is_pid_alive(parent_pid));
    assert!(is_pid_alive(grandchild_pid));

    // Dropping ManagedChild must close the Job Object handle (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
    drop(child);

    let reap_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < reap_deadline {
        if !is_pid_alive(parent_pid) && !is_pid_alive(grandchild_pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    panic!(
        "Dropping ManagedChild failed to reap process tree: parent_alive={} ({}), grandchild_alive={} ({})",
        is_pid_alive(parent_pid),
        parent_pid,
        is_pid_alive(grandchild_pid),
        grandchild_pid
    );
}

#[test]
fn generic_pty_adapter_executes_and_captures_output() {
    let adapter = GenericPtyAdapter;
    assert_eq!(adapter.mode(), AdapterMode::InteractivePty);

    let temp = TempDir::new().expect("tempdir");

    #[cfg(windows)]
    let spec = CommandSpec {
        program: "cmd.exe".to_string(),
        args: vec![],
        cwd: temp.path().to_path_buf(),
        env: BTreeMap::new(),
    };
    #[cfg(not(windows))]
    let spec = CommandSpec {
        program: "sh".to_string(),
        args: vec![],
        cwd: temp.path().to_path_buf(),
        env: BTreeMap::new(),
    };

    let mut pty = PtySession::spawn(&spec, 80, 24).expect("spawn PtySession");

    #[cfg(windows)]
    pty.write_input(b"echo RELAY_PTY_CAPTURE_OK\r\nexit\r\n")
        .expect("write_input to ConPTY");
    #[cfg(not(windows))]
    pty.write_input(b"echo RELAY_PTY_CAPTURE_OK\nexit\n")
        .expect("write_input to POSIX PTY");

    let mut captured = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(chunk) = pty.read_output(200) {
            captured.push_str(&chunk);
            if captured.contains("RELAY_PTY_CAPTURE_OK") {
                break;
            }
        }
    }

    pty.terminate().expect("terminate PtySession");
    assert!(
        captured.contains("RELAY_PTY_CAPTURE_OK"),
        "expected PTY output to contain RELAY_PTY_CAPTURE_OK, got:\n{captured}"
    );
}
