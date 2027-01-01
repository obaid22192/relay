mod agy;
mod claude;
mod decoder;
mod ephemeral;
mod parse;
mod permission;
mod pty;

use std::collections::BTreeMap;

use rly_core::{AgentAdapter, SpawnConfig, ENV_AGENT_TOKEN};

pub(crate) use agy::{agy_system_prompt, fold_system_prompt};

pub(crate) use agy::with_repository_settings;
pub use agy::{confinement_of, AntigravityAdapter, AGY_CONFINE_ENV};
pub use claude::ClaudeAdapter;
pub(crate) use decoder::StreamDecoder;
pub use ephemeral::{materialize_ephemeral_configs, EphemeralConfigFiles};
pub(crate) use ephemeral::{quarantine_planted_config, Sweep, Swept};
pub use permission::{carry_extra_args, permission_mode_args};
pub use pty::{GenericPtyAdapter, PtySession};

/// Put the agent's own daemon token in the environment of its CLI process, which hands it on to
/// what the CLI starts. It replaces whatever the caller's `env` says: the token is the daemon's.
/// Without one there is none; what the process would inherit is removed where it is started
/// (`ManagedChild`, `PtySession`).
fn add_agent_token(env: &mut BTreeMap<String, String>, config: &SpawnConfig) {
    match &config.agent_token {
        Some(token) => env.insert(ENV_AGENT_TOKEN.to_string(), token.expose().to_string()),
        None => env.remove(ENV_AGENT_TOKEN),
    };
}

pub fn adapter_for_cli(cli: &str) -> Box<dyn AgentAdapter> {
    match cli.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Box::new(ClaudeAdapter),
        "agy" | "antigravity" => Box::new(AntigravityAdapter),
        _ => Box::new(GenericPtyAdapter),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use rly_core::{
        AdapterMode, AgentRole, AgentToken, CommandSpec, ComputeProfile, EffortLevel, SpawnConfig,
        StreamEvent, ENV_AGENT_TOKEN,
    };
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    fn sample_spawn_config(cli: &str, model: &str, effort: EffortLevel) -> SpawnConfig {
        SpawnConfig {
            agent_id: "worker-backend".to_string(),
            workspace_id: "ws_01".to_string(),
            workspace_path: PathBuf::from("/repo/.relay/workspaces/worker-backend"),
            role: AgentRole::Worker,
            compute: ComputeProfile {
                cli: cli.to_string(),
                model: model.to_string(),
                effort,
            },
            mode: AdapterMode::StructuredStream,
            initial_prompt: None,
            append_system_prompt: Some("Follow #team-decisions".to_string()),
            mcp_config_path: Some(PathBuf::from(
                "/repo/.relay/runtime/worker-backend/mcp-config.json",
            )),
            settings_path: Some(PathBuf::from(
                "/repo/.relay/runtime/worker-backend/settings.json",
            )),
            json_schema: Some(r#"{"type":"object"}"#.to_string()),
            resume_session_id: Some("sess_42".to_string()),
            agy_mode: Some("auto".to_string()),
            env: BTreeMap::new(),
            cli_binary_override: None,
            extra_args: vec!["--extra-flag".to_string()],
            agent_token: None,
            operator_dir: None,
        }
    }

    #[test]
    fn every_adapter_gives_the_cli_the_agents_own_token() {
        for cli in ["claude", "agy", "custom-cli"] {
            let adapter = adapter_for_cli(cli);
            let mut cfg = sample_spawn_config(cli, "default", EffortLevel::Medium);
            let env = adapter.build_command(&cfg).expect("build").env;
            assert!(!env.contains_key(ENV_AGENT_TOKEN), "{cli}: {env:?}");

            // One that came along in the request is not the agent's, and the daemon's wins.
            cfg.env
                .insert(ENV_AGENT_TOKEN.to_string(), "stale".to_string());
            let env = adapter.build_command(&cfg).expect("build").env;
            assert!(!env.contains_key(ENV_AGENT_TOKEN), "{cli}: {env:?}");
            cfg.agent_token = Some(AgentToken::new("own-token-1"));
            let spec = adapter.build_command(&cfg).expect("build");
            assert_eq!(spec.env[ENV_AGENT_TOKEN], "own-token-1", "{cli}");
            assert!(
                !spec.args.iter().any(|arg| arg.contains("own-token-1")),
                "{cli}: {:?}",
                spec.args
            );
        }
    }

    #[test]
    fn adapter_registry_maps_known_and_fallback_clis() {
        assert_eq!(adapter_for_cli("claude").cli_name(), "claude");
        assert_eq!(adapter_for_cli("Claude-Code").cli_name(), "claude");
        assert_eq!(adapter_for_cli("agy").cli_name(), "agy");
        assert_eq!(adapter_for_cli("antigravity").cli_name(), "agy");
        let fallback = adapter_for_cli("custom-cli");
        assert_eq!(fallback.cli_name(), "pty");
        assert_eq!(fallback.mode(), AdapterMode::InteractivePty);
    }

    #[test]
    fn claude_adapter_builds_expected_command_and_override() {
        let adapter = ClaudeAdapter;
        let mut cfg = sample_spawn_config("claude", "sonnet", EffortLevel::High);
        let spec = adapter.build_command(&cfg).expect("build claude command");

        assert_eq!(spec.program, "claude");
        assert_eq!(
            &spec.args[..6],
            &[
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                // claude 2.1.357 exits 1 without it.
                "--verbose"
            ]
        );
        assert!(spec.args.windows(2).any(|w| w == ["--model", "sonnet"]));
        assert!(spec.args.windows(2).any(|w| w == ["--effort", "high"]));
        assert!(spec
            .args
            .windows(2)
            .any(|w| { w[0] == "--mcp-config" && w[1].contains("mcp-config.json") }));
        assert!(spec
            .args
            .windows(2)
            .any(|w| { w[0] == "--settings" && w[1].contains("settings.json") }));
        assert!(spec
            .args
            .windows(2)
            .any(|w| w == ["--append-system-prompt", "Follow #team-decisions"]));
        assert!(spec.args.windows(2).any(|w| w == ["--resume", "sess_42"]));
        assert!(spec.args.contains(&"--extra-flag".to_string()));
        assert_eq!(
            spec.env.get("RLY_AGENT_ID").map(String::as_str),
            Some("worker-backend")
        );

        // Verify cli_binary_override and EffortLevel::None omission.
        cfg.cli_binary_override = Some(PathBuf::from("/opt/mock-claude"));
        cfg.compute.effort = EffortLevel::None;
        let spec2 = adapter.build_command(&cfg).expect("override build");
        assert_eq!(spec2.program, "/opt/mock-claude");
        assert!(!spec2.args.iter().any(|a| a == "--effort"));
    }

    #[test]
    fn agy_adapter_builds_expected_command_and_override() {
        let adapter = AntigravityAdapter;
        let mut cfg = sample_spawn_config("agy", "gemini-4-neon", EffortLevel::XHigh);
        let spec = adapter.build_command(&cfg).expect("build agy command");

        assert_eq!(spec.program, "agy");
        assert_eq!(
            &spec.args[..4],
            &[
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json"
            ]
        );
        // Both make agy 1.6.3 exit 2 at startup.
        for rejected in ["-p", "--append-system-prompt"] {
            assert!(!spec.args.iter().any(|a| a == rejected), "{rejected}");
        }
        assert!(spec
            .args
            .windows(2)
            .any(|w| w == ["--model", "gemini-4-neon"]));
        assert!(spec.args.windows(2).any(|w| w == ["--effort", "xhigh"]));
        // Confined by default: the sandbox is on and `auto`, which would leave it, is dropped.
        assert!(spec.args.contains(&"--sandbox".to_string()));
        assert!(!spec.args.contains(&"auto".to_string()), "{:?}", spec.args);

        let mut unconfined = cfg.clone();
        unconfined
            .env
            .insert(AGY_CONFINE_ENV.to_string(), "off".to_string());
        let args = adapter.build_command(&unconfined).expect("build").args;
        assert!(args.windows(2).any(|w| w == ["--mode", "auto"]));
        assert!(!args.contains(&"--sandbox".to_string()));

        let mut chosen = cfg.clone();
        chosen.agy_mode = None;
        chosen.extra_args = [
            "--mode",
            "plan",
            "--mode=auto",
            "--dangerously-skip-permissions",
        ]
        .map(String::from)
        .to_vec();
        let args = adapter.build_command(&chosen).expect("build").args;
        assert!(args.windows(2).any(|w| w == ["--mode", "plan"]));
        assert!(
            !args
                .iter()
                .any(|a| a.contains("auto") || a.contains("dangerously")),
            "{args:?}"
        );
        assert!(spec
            .args
            .windows(2)
            .any(|w| w[0] == "--settings" && w[1].contains("settings.json")));
        // Without this folder agy never loads the ephemeral `.agents/hooks.json`.
        assert!(spec
            .args
            .windows(2)
            .any(|w| w == ["--add-dir", "/repo/.relay/runtime/worker-backend"]));
        assert!(spec
            .args
            .windows(2)
            .any(|w| w == ["--json-schema", r#"{"type":"object"}"#]));
        assert!(spec.args.windows(2).any(|w| w == ["--resume", "sess_42"]));
        assert!(spec.args.contains(&"--extra-flag".to_string()));

        cfg.cli_binary_override = Some(PathBuf::from("/opt/mock-agy"));
        cfg.settings_path = None;
        let spec2 = adapter.build_command(&cfg).expect("override build");
        assert_eq!(spec2.program, "/opt/mock-agy");
        assert!(!spec2
            .args
            .iter()
            .any(|a| a == "--settings" || a == "--add-dir"));
    }

    #[test]
    fn claude_adapter_parses_stream_json_ndjson_events() {
        let adapter = ClaudeAdapter;

        // 1. system/init
        let ev = adapter
            .parse_stream_line(
                r#"{"type":"system","subtype":"init","session_id":"s_123","model":"claude-sonnet-4-5"}"#,
            )
            .expect("session init");
        assert_eq!(
            ev,
            StreamEvent::SessionInit {
                session_id: "s_123".to_string(),
                model: Some("claude-sonnet-4-5".to_string()),
                cli: "claude".to_string(),
            }
        );

        // 2. assistant text
        let ev = adapter
            .parse_stream_line(
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Working on it"}]}}"#,
            )
            .expect("assistant text");
        assert_eq!(
            ev,
            StreamEvent::AssistantText {
                text: "Working on it".to_string(),
                is_delta: false,
            }
        );

        // 3. tool_use inside assistant content
        let ev = adapter
            .parse_stream_line(
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu_1","name":"Edit","input":{"file":"src/lib.rs"}}]}}"#,
            )
            .expect("tool use");
        assert_eq!(
            ev,
            StreamEvent::ToolUse {
                tool_name: "Edit".to_string(),
                tool_use_id: Some("tu_1".to_string()),
                input: json!({"file": "src/lib.rs"}),
            }
        );

        // 4. tool_result inside Claude user envelope
        let ev = adapter
            .parse_stream_line(
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu_1","content":"ok","is_error":false}]}}"#,
            )
            .expect("tool result");
        assert_eq!(
            ev,
            StreamEvent::ToolResult {
                tool_use_id: Some("tu_1".to_string()),
                content: "ok".to_string(),
                is_error: false,
            }
        );

        // 5. usage/cost
        let ev = adapter
            .parse_stream_line(
                r#"{"type":"usage","usage":{"input_tokens":1000,"output_tokens":250,"cache_read_input_tokens":4000,"cache_creation_input_tokens":100},"total_cost_usd":0.025}"#,
            )
            .expect("usage event");
        match ev {
            StreamEvent::Usage { usage } => {
                assert_eq!(usage.input_tokens, 1000);
                assert_eq!(usage.output_tokens, 250);
                assert_eq!(usage.cache_read_tokens, 4000);
                assert_eq!(usage.cache_write_tokens, 100);
                assert!((usage.cost_usd - 0.025).abs() < 1e-9);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // 6. result / turn_complete with modelUsage context window
        let ev = adapter
            .parse_stream_line(
                r#"{"type":"result","subtype":"success","is_error":false,"result":"All green","session_id":"s_123","total_cost_usd":0.05,"usage":{"input_tokens":2000,"output_tokens":400},"modelUsage":{"claude-sonnet-4-5":{"contextWindow":250000}}}"#,
            )
            .expect("turn complete");
        match ev {
            StreamEvent::TurnComplete {
                session_id,
                result_text,
                usage,
                is_error,
            } => {
                assert_eq!(session_id.as_deref(), Some("s_123"));
                assert_eq!(result_text.as_deref(), Some("All green"));
                assert!(!is_error);
                let u = usage.expect("usage attached");
                assert_eq!(u.context_window, 250_000);
                assert!((u.cost_usd - 0.05).abs() < 1e-9);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // 7. error
        let ev = adapter
            .parse_stream_line(
                r#"{"type":"error","error":{"message":"rate limit"},"recoverable":true}"#,
            )
            .expect("error event");
        assert_eq!(
            ev,
            StreamEvent::Error {
                message: "rate limit".to_string(),
                recoverable: true,
            }
        );

        // 8. non-JSON noise ignored
        assert!(adapter.parse_stream_line("   ").is_none());
        assert!(adapter.parse_stream_line("plain log line").is_none());

        // 9. user turn encoding
        let turn = adapter.format_user_turn("Fix tests").expect("turn json");
        let parsed: serde_json::Value = serde_json::from_str(&turn).expect("valid json");
        assert_eq!(parsed["type"], "user");
        assert_eq!(parsed["message"]["content"][0]["text"], "Fix tests");
    }

    #[test]
    fn agy_adapter_encodes_event_user_turns() {
        let line = AntigravityAdapter
            .format_user_turn("Do it")
            .expect("encode");
        let turn: serde_json::Value = serde_json::from_str(&line).expect("json");
        assert_eq!(turn["event"], "user");
        assert!(turn.get("type").is_none());
        assert_eq!(turn["message"]["role"], "user");
        assert_eq!(turn["message"]["content"][0]["text"], "Do it");
    }

    /// Lines captured from `agy` 1.6.3 (ids and paths shortened).
    #[test]
    fn agy_adapter_parses_native_event_stream() {
        let parse = |line: &str| AntigravityAdapter.parse_stream_line(line);

        assert_eq!(
            parse(
                r#"{"event":"init","conversation_id":"c1","init":{"model":"gemini-4-neon-low","cwd":"C:\\w","tools":["edit_file"],"permission_mode":"request-review"}}"#
            ),
            Some(StreamEvent::SessionInit {
                session_id: "c1".to_string(),
                model: Some("gemini-4-neon-low".to_string()),
                cli: "agy".to_string(),
            })
        );
        assert_eq!(
            parse(
                r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":6,"state":"ACTIVE","step_type":"agent_response","text_delta":" done"}}"#
            ),
            Some(StreamEvent::AssistantText {
                text: " done".to_string(),
                is_delta: true,
            })
        );
        assert_eq!(
            parse(
                r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"a.txt"}}}}"#
            ),
            Some(StreamEvent::ToolUse {
                tool_name: "read_file".to_string(),
                tool_use_id: Some("2".to_string()),
                input: serde_json::json!({"Path": "a.txt"}),
            })
        );
        assert_eq!(
            parse(
                r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"read_file","duration_seconds":0.3,"tool_info":{"name":"read_file","parameters":{"Path":"a.txt"},"output":"1 lines, 6 bytes"}}}"#
            ),
            Some(StreamEvent::ToolResult {
                tool_use_id: Some("2".to_string()),
                content: "1 lines, 6 bytes".to_string(),
                is_error: false,
            })
        );
        assert_eq!(
            parse(
                r#"{"event":"step_update","step_update":{"step_index":5,"state":"ERROR","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{},"error":{"type":"TOOL_ERROR","message":"file does not exist"}}}}"#
            ),
            Some(StreamEvent::ToolResult {
                tool_use_id: Some("5".to_string()),
                content: "file does not exist".to_string(),
                is_error: true,
            })
        );
        // Nothing to report on their own; `StreamDecoder` turns the step's usage into a gauge.
        for silent in [
            r#"{"event":"step_update","step_update":{"step_index":0,"state":"DONE","step_type":"user_input"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":9,"output_tokens":1}}}"#,
        ] {
            assert_eq!(parse(silent), None);
        }

        match parse(
            r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"ok\n","num_turns":1,"usage":{"input_tokens":19853,"output_tokens":556,"thinking_tokens":305,"cache_read_tokens":25984,"total_tokens":20409}}}"#,
        ) {
            Some(StreamEvent::TurnComplete {
                session_id,
                result_text,
                usage,
                is_error,
            }) => {
                assert_eq!(session_id.as_deref(), Some("c1"));
                assert_eq!(result_text.as_deref(), Some("ok\n"));
                assert!(!is_error);
                let usage = usage.expect("usage");
                assert_eq!(
                    (
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cache_read_tokens
                    ),
                    (19853, 556, 25984)
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match parse(
            r#"{"event":"result","result":{"conversation_id":"c1","status":"ERROR","response":"","error":"quota exceeded","finished_reason":"error"}}"#,
        ) {
            Some(StreamEvent::TurnComplete {
                result_text,
                is_error,
                ..
            }) => {
                assert_eq!(result_text.as_deref(), Some("quota exceeded"));
                assert!(is_error);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn agy_adapter_parses_stream_json_and_acp_envelopes() {
        let adapter = AntigravityAdapter;

        // Stream-json with conversation_id + Gemini usageMetadata
        let init = adapter
            .parse_stream_line(
                r#"{"type":"system","subtype":"init","conversation_id":"conv_77","model":"gemini-4-neon"}"#,
            )
            .expect("agy stream-json init");
        assert_eq!(
            init,
            StreamEvent::SessionInit {
                session_id: "conv_77".to_string(),
                model: Some("gemini-4-neon".to_string()),
                cli: "agy".to_string(),
            }
        );

        let usage_ev = adapter
            .parse_stream_line(
                r#"{"type":"usage","usageMetadata":{"promptTokenCount":500,"candidatesTokenCount":120,"cachedContentTokenCount":300},"contextWindow":1000000}"#,
            )
            .expect("agy usageMetadata");
        match usage_ev {
            StreamEvent::Usage { usage } => {
                assert_eq!(usage.input_tokens, 500);
                assert_eq!(usage.output_tokens, 120);
                assert_eq!(usage.cache_read_tokens, 300);
                assert_eq!(usage.context_window, 1_000_000);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // ACP JSON-RPC 2.0 session init response
        let acp_init = adapter
            .parse_stream_line(
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"acp_sess_9","model":"gemini-4-neon"}}"#,
            )
            .expect("acp init");
        assert_eq!(
            acp_init,
            StreamEvent::SessionInit {
                session_id: "acp_sess_9".to_string(),
                model: Some("gemini-4-neon".to_string()),
                cli: "agy".to_string(),
            }
        );

        // ACP session/update delta
        let acp_chunk = adapter
            .parse_stream_line(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp_sess_9","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Patching..."}}}}"#,
            )
            .expect("acp chunk");
        assert_eq!(
            acp_chunk,
            StreamEvent::AssistantText {
                text: "Patching...".to_string(),
                is_delta: true,
            }
        );

        // ACP tool_call + tool_call_update
        let acp_tool = adapter
            .parse_stream_line(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","title":"write_file","rawInput":{"path":"a.rs"}}}}"#,
            )
            .expect("acp tool call");
        assert_eq!(
            acp_tool,
            StreamEvent::ToolUse {
                tool_name: "write_file".to_string(),
                tool_use_id: Some("tc_1".to_string()),
                input: json!({"path": "a.rs"}),
            }
        );

        let acp_tool_res = adapter
            .parse_stream_line(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","status":"completed","rawOutput":"written"}}}"#,
            )
            .expect("acp tool result");
        assert_eq!(
            acp_tool_res,
            StreamEvent::ToolResult {
                tool_use_id: Some("tc_1".to_string()),
                content: "written".to_string(),
                is_error: false,
            }
        );

        // ACP turn complete response
        let acp_done = adapter
            .parse_stream_line(
                r#"{"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn","sessionId":"acp_sess_9","text":"Done","usage":{"inputTokens":800,"outputTokens":200}}}"#,
            )
            .expect("acp turn complete");
        match acp_done {
            StreamEvent::TurnComplete {
                session_id,
                result_text,
                usage,
                is_error,
            } => {
                assert_eq!(session_id.as_deref(), Some("acp_sess_9"));
                assert_eq!(result_text.as_deref(), Some("Done"));
                assert!(!is_error);
                assert_eq!(usage.expect("usage").input_tokens, 800);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // ACP JSON-RPC error
        let acp_err = adapter
            .parse_stream_line(
                r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32000,"message":"auth expired"}}"#,
            )
            .expect("acp error");
        assert_eq!(
            acp_err,
            StreamEvent::Error {
                message: "auth expired".to_string(),
                recoverable: false,
            }
        );
    }

    #[test]
    fn materialize_ephemeral_configs_writes_under_relay_runtime_only() {
        let dir = tempdir().expect("tempdir");
        let cfg = sample_spawn_config("claude", "sonnet", EffortLevel::Medium);
        let files = materialize_ephemeral_configs(dir.path(), &cfg).expect("materialize");

        let expected_dir = dir
            .path()
            .join(".relay")
            .join("runtime")
            .join("worker-backend");
        assert_eq!(files.dir, expected_dir);
        assert!(files.mcp_config_path.is_file());
        assert!(files.settings_path.is_file());

        let mcp_val: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&files.mcp_config_path).expect("read mcp"),
        )
        .expect("parse mcp json");
        // Absolute when `rly` can be resolved, the bare name otherwise.
        let mcp_command = mcp_val["mcpServers"]["relay"]["command"]
            .as_str()
            .expect("mcp command");
        let mcp_path = std::path::Path::new(mcp_command);
        assert!(
            mcp_command == "rly" || (mcp_path.is_absolute() && mcp_path.is_file()),
            "unexpected MCP command: {mcp_command}"
        );
        assert_eq!(
            mcp_val["mcpServers"]["relay"]["env"]["RLY_AGENT_ID"],
            "worker-backend"
        );

        let settings_val: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&files.settings_path).expect("read settings"),
        )
        .expect("parse settings json");
        assert_eq!(settings_val["relay"]["ephemeral"], true);
        assert_eq!(settings_val["mcpServers"]["relay"]["command"], mcp_command);
        assert!(
            settings_val["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("rly hook pre-edit --agent worker-backend")
        );
    }

    #[test]
    fn pty_session_spawns_and_captures_output() {
        #[cfg(windows)]
        let spec = CommandSpec {
            program: "cmd.exe".to_string(),
            args: vec!["/C".to_string(), "echo RELAY_PTY_OK".to_string()],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
        };

        #[cfg(unix)]
        let spec = CommandSpec {
            program: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "echo RELAY_PTY_OK".to_string()],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
        };

        let mut session = PtySession::spawn(&spec, 80, 24).expect("spawn pty");
        let output = session.read_output(3000).expect("read pty output");
        assert!(
            output.contains("RELAY_PTY_OK"),
            "expected PTY output to contain marker, got: {output:?}"
        );
        session.terminate().expect("terminate pty");
    }
}
