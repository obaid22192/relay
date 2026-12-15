use rly_core::{AdapterMode, AgentAdapter, CommandSpec, Result, SpawnConfig, StreamEvent};
use serde_json::{json, Value};

use super::parse::{
    extract_content_text, first_str, parse_stream_json_value, parse_token_usage,
};

#[derive(Debug, Default, Clone)]
pub struct AntigravityAdapter;

impl AgentAdapter for AntigravityAdapter {
    fn cli_name(&self) -> &str {
        "agy"
    }

    fn mode(&self) -> AdapterMode {
        AdapterMode::StructuredStream
    }

    fn build_command(&self, config: &SpawnConfig) -> Result<CommandSpec> {
        let program = config
            .cli_binary_override
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "agy".to_string());

        let mut args = vec![
            "-p".to_string(),
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
        ];

        let model = config.compute.model.trim();
        if !model.is_empty() && model != "default" {
            args.push("--model".to_string());
            args.push(model.to_string());
        }

        args.push("--effort".to_string());
        args.push(config.compute.effort.to_string());

        if let Some(agy_mode) = &config.agy_mode {
            let trimmed = agy_mode.trim();
            if !trimmed.is_empty() {
                args.push("--mode".to_string());
                args.push(trimmed.to_string());
            }
        }

        if let Some(settings_path) = &config.settings_path {
            args.push("--settings".to_string());
            args.push(settings_path.to_string_lossy().into_owned());
        }

        if let Some(schema) = &config.json_schema {
            if !schema.trim().is_empty() {
                args.push("--json-schema".to_string());
                args.push(schema.clone());
            }
        }

        if let Some(sys_prompt) = &config.append_system_prompt {
            if !sys_prompt.trim().is_empty() {
                args.push("--append-system-prompt".to_string());
                args.push(sys_prompt.clone());
            }
        }

        if let Some(resume_id) = &config.resume_session_id {
            if !resume_id.trim().is_empty() {
                args.push("--resume".to_string());
                args.push(resume_id.clone());
            }
        }

        args.extend(config.extra_args.iter().cloned());

        let mut env = config.env.clone();
        env.entry("RLY_AGENT_ID".to_string())
            .or_insert_with(|| config.agent_id.clone());
        env.entry("RLY_WORKSPACE_ID".to_string())
            .or_insert_with(|| config.workspace_id.clone());
        env.entry("RLY_AGENT_ROLE".to_string())
            .or_insert_with(|| config.role.to_string());
        if let Some(sys_prompt) = &config.append_system_prompt {
            if !sys_prompt.trim().is_empty() {
                env.entry("RLY_HANDOFF_SYSTEM_PROMPT".to_string())
                    .or_insert_with(|| sys_prompt.clone());
            }
        }

        Ok(CommandSpec {
            program,
            args,
            cwd: config.workspace_path.clone(),
            env,
        })
    }

    fn parse_stream_line(&self, line: &str) -> Option<StreamEvent> {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            return None;
        }
        let val: Value = serde_json::from_str(trimmed).ok()?;

        // Support ACP (Agent Client Protocol / JSON-RPC 2.0) envelopes in addition to stream-json.
        if val.get("jsonrpc").and_then(Value::as_str) == Some("2.0") {
            return parse_acp_envelope(&val);
        }

        parse_stream_json_value(&val, "agy")
    }

    fn format_user_turn(&self, prompt: &str) -> Result<String> {
        let payload = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": prompt,
                    }
                ]
            }
        });
        Ok(serde_json::to_string(&payload)?)
    }
}

fn parse_acp_envelope(val: &Value) -> Option<StreamEvent> {
    if let Some(err) = val.get("error") {
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("ACP error")
            .to_string();
        return Some(StreamEvent::Error {
            message,
            recoverable: false,
        });
    }

    if let Some(method) = val.get("method").and_then(Value::as_str) {
        let params = val.get("params").unwrap_or(&Value::Null);
        match method {
            "session/update" => {
                let update = params.get("update").unwrap_or(params);
                let kind = first_str(update, &["sessionUpdate", "type", "kind"])?;
                match kind {
                    "agent_message_chunk" | "agent_thought_chunk" | "assistant_delta" => {
                        let text = update
                            .get("content")
                            .map(extract_content_text)
                            .or_else(|| {
                                first_str(update, &["text", "delta"]).map(ToString::to_string)
                            })
                            .unwrap_or_default();
                        if text.is_empty() {
                            return None;
                        }
                        return Some(StreamEvent::AssistantText {
                            text,
                            is_delta: true,
                        });
                    }
                    "agent_message" | "assistant" => {
                        let text = update
                            .get("content")
                            .map(extract_content_text)
                            .or_else(|| first_str(update, &["text"]).map(ToString::to_string))
                            .unwrap_or_default();
                        if text.is_empty() {
                            return None;
                        }
                        return Some(StreamEvent::AssistantText {
                            text,
                            is_delta: false,
                        });
                    }
                    "tool_call" | "tool_use" => {
                        let tool_name = first_str(update, &["title", "name", "tool_name"])
                            .unwrap_or("unknown_tool")
                            .to_string();
                        let tool_use_id = first_str(update, &["toolCallId", "tool_use_id", "id"])
                            .map(ToString::to_string);
                        let input = update
                            .get("rawInput")
                            .or_else(|| update.get("input"))
                            .or_else(|| update.get("arguments"))
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        return Some(StreamEvent::ToolUse {
                            tool_name,
                            tool_use_id,
                            input,
                        });
                    }
                    "tool_call_update" | "tool_result" => {
                        let tool_use_id = first_str(update, &["toolCallId", "tool_use_id", "id"])
                            .map(ToString::to_string);
                        let content = update
                            .get("rawOutput")
                            .or_else(|| update.get("content"))
                            .or_else(|| update.get("output"))
                            .map(extract_content_text)
                            .unwrap_or_default();
                        let is_error = update
                            .get("is_error")
                            .or_else(|| update.get("isError"))
                            .and_then(Value::as_bool)
                            .unwrap_or_else(|| {
                                matches!(
                                    update.get("status").and_then(Value::as_str),
                                    Some("failed" | "error")
                                )
                            });
                        return Some(StreamEvent::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                        });
                    }
                    "usage_update" | "usage" => {
                        let usage = parse_token_usage(
                            update
                                .get("usage")
                                .or_else(|| update.get("usageMetadata")),
                            update,
                        )?;
                        return Some(StreamEvent::Usage { usage });
                    }
                    _ => return None,
                }
            }
            "session/init" | "session/created" => {
                let session_id = first_str(
                    params,
                    &["sessionId", "session_id", "conversationId", "conversation_id"],
                )
                .unwrap_or("unknown")
                .to_string();
                let model = first_str(params, &["model", "modelVersion"]).map(ToString::to_string);
                return Some(StreamEvent::SessionInit {
                    session_id,
                    model,
                    cli: "agy".to_string(),
                });
            }
            "session/usage" => {
                let usage = parse_token_usage(
                    params
                        .get("usage")
                        .or_else(|| params.get("usageMetadata")),
                    params,
                )?;
                return Some(StreamEvent::Usage { usage });
            }
            "session/prompt_complete" | "session/turn_complete" | "session/complete" => {
                let session_id = first_str(
                    params,
                    &["sessionId", "session_id", "conversationId", "conversation_id"],
                )
                .map(ToString::to_string);
                let result_text = first_str(params, &["text", "result", "result_text"])
                    .map(ToString::to_string);
                let usage = parse_token_usage(
                    params
                        .get("usage")
                        .or_else(|| params.get("usageMetadata")),
                    params,
                );
                let is_error = params
                    .get("is_error")
                    .or_else(|| params.get("isError"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                return Some(StreamEvent::TurnComplete {
                    session_id,
                    result_text,
                    usage,
                    is_error,
                });
            }
            "session/error" => {
                let message = first_str(params, &["message", "error"])
                    .unwrap_or("ACP session error")
                    .to_string();
                let recoverable = params
                    .get("recoverable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                return Some(StreamEvent::Error {
                    message,
                    recoverable,
                });
            }
            "tool/call" => {
                let tool_name = first_str(params, &["name", "title", "tool_name"])
                    .unwrap_or("unknown_tool")
                    .to_string();
                let tool_use_id =
                    first_str(params, &["toolCallId", "id"]).map(ToString::to_string);
                let input = params
                    .get("input")
                    .or_else(|| params.get("arguments"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                return Some(StreamEvent::ToolUse {
                    tool_name,
                    tool_use_id,
                    input,
                });
            }
            "tool/result" => {
                let tool_use_id =
                    first_str(params, &["toolCallId", "id"]).map(ToString::to_string);
                let content = params
                    .get("content")
                    .or_else(|| params.get("output"))
                    .map(extract_content_text)
                    .unwrap_or_default();
                let is_error = params
                    .get("is_error")
                    .or_else(|| params.get("isError"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                return Some(StreamEvent::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                });
            }
            _ => return None,
        }
    }

    if let Some(result) = val.get("result") {
        if first_str(result, &["stopReason", "stop_reason"]).is_some()
            || result.get("done").and_then(Value::as_bool) == Some(true)
        {
            let session_id = first_str(
                result,
                &["sessionId", "session_id", "conversationId", "conversation_id"],
            )
            .map(ToString::to_string);
            let result_text = first_str(result, &["text", "result", "output"])
                .map(ToString::to_string);
            let usage = parse_token_usage(
                result
                    .get("usage")
                    .or_else(|| result.get("usageMetadata")),
                result,
            );
            let is_error = matches!(
                first_str(result, &["stopReason", "stop_reason"]),
                Some("error" | "cancelled")
            ) || result
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return Some(StreamEvent::TurnComplete {
                session_id,
                result_text,
                usage,
                is_error,
            });
        }

        if let Some(session_id) = first_str(
            result,
            &["sessionId", "session_id", "conversationId", "conversation_id"],
        ) {
            let model = first_str(result, &["model", "modelVersion"]).map(ToString::to_string);
            return Some(StreamEvent::SessionInit {
                session_id: session_id.to_string(),
                model,
                cli: "agy".to_string(),
            });
        }

        if let Some(usage) = parse_token_usage(
            result
                .get("usage")
                .or_else(|| result.get("usageMetadata")),
            result,
        ) {
            return Some(StreamEvent::Usage { usage });
        }
    }

    None
}
