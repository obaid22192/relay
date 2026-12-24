use rly_core::{StreamEvent, TokenUsage};
use serde_json::{json, Value};

/// Extract a string from the first matching key in a JSON object.
pub(crate) fn first_str<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = val.get(*key).and_then(Value::as_str) {
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

/// Extract a u64 from the first matching key in a JSON object.
pub(crate) fn first_u64(val: &Value, keys: &[&str]) -> Option<u64> {
    for key in keys {
        if let Some(n) = val.get(*key).and_then(Value::as_u64) {
            return Some(n);
        }
    }
    None
}

/// Extract an f64 from the first matching key in a JSON object.
pub(crate) fn first_f64(val: &Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(n) = val.get(*key).and_then(Value::as_f64) {
            return Some(n);
        }
    }
    None
}

/// Parse a `TokenUsage` structure from a `usage` object and/or enclosing envelope.
///
/// `context_window` is `0` when not reported. `context_used` is only filled from Claude's
/// `usage.iterations`, whose last message is a single model call; `StreamDecoder` derives it for
/// everything else.
pub(crate) fn parse_token_usage(usage_obj: Option<&Value>, top: &Value) -> Option<TokenUsage> {
    let primary = usage_obj.unwrap_or(top);

    let input_tokens = first_u64(
        primary,
        &[
            "input_tokens",
            "inputTokens",
            "prompt_tokens",
            "promptTokenCount",
        ],
    );
    let output_tokens = first_u64(
        primary,
        &[
            "output_tokens",
            "outputTokens",
            "completion_tokens",
            "candidatesTokenCount",
        ],
    );
    let cache_read_tokens = first_u64(
        primary,
        &[
            "cache_read_input_tokens",
            "cache_read_tokens",
            "cacheReadInputTokens",
            "cacheReadTokens",
            "cachedContentTokenCount",
            "cached_tokens",
        ],
    );
    let cache_write_tokens = first_u64(
        primary,
        &[
            "cache_creation_input_tokens",
            "cache_write_tokens",
            "cacheCreationInputTokens",
            "cacheWriteTokens",
        ],
    );
    let cost_usd = first_f64(primary, &["cost_usd", "total_cost_usd", "costUsd"])
        .or_else(|| first_f64(top, &["total_cost_usd", "cost_usd", "costUsd"]));

    let context_window = first_u64(primary, &["context_window", "contextWindow"])
        .or_else(|| first_u64(top, &["context_window", "contextWindow"]))
        .or_else(|| {
            top.get("modelUsage")
                .and_then(Value::as_object)
                .and_then(|models| {
                    models
                        .values()
                        .find_map(|entry| first_u64(entry, &["contextWindow", "context_window"]))
                })
        });

    let context_used = primary
        .get("iterations")
        .and_then(Value::as_array)
        .and_then(|calls| {
            calls
                .iter()
                .rfind(|call| first_str(call, &["type"]).is_none_or(|t| t == "message"))
        })
        .and_then(|call| parse_token_usage(Some(call), call))
        .map_or(0, |call| call.billed_tokens());

    let has_any = input_tokens.is_some()
        || output_tokens.is_some()
        || cache_read_tokens.is_some()
        || cache_write_tokens.is_some()
        || cost_usd.is_some();

    if !has_any {
        return None;
    }

    Some(TokenUsage {
        input_tokens: input_tokens.unwrap_or(0),
        output_tokens: output_tokens.unwrap_or(0),
        cache_read_tokens: cache_read_tokens.unwrap_or(0),
        cache_write_tokens: cache_write_tokens.unwrap_or(0),
        context_window: context_window.unwrap_or(0),
        cost_usd: cost_usd.unwrap_or(0.0),
        context_used,
    })
}

/// Flatten string or content-block array into plain text.
pub(crate) fn extract_content_text(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                match item {
                    Value::String(s) => parts.push(s.clone()),
                    Value::Object(map) => {
                        if let Some(text) = map.get("text").and_then(Value::as_str) {
                            parts.push(text.to_string());
                        } else if let Some(content) = map.get("content") {
                            let nested = extract_content_text(content);
                            if !nested.is_empty() {
                                parts.push(nested);
                            }
                        }
                    }
                    _ => {}
                }
            }
            parts.join("\n")
        }
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                text.to_string()
            } else if let Some(content) = map.get("content") {
                extract_content_text(content)
            } else {
                val.to_string()
            }
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Parse standard `stream-json` NDJSON envelopes shared by Claude Code and Antigravity CLI.
pub(crate) fn parse_stream_json_value(val: &Value, default_cli: &str) -> Option<StreamEvent> {
    let event_type = val.get("type").and_then(Value::as_str)?;
    let cli = first_str(val, &["cli"]).unwrap_or(default_cli).to_string();

    match event_type {
        "system" | "init" | "session_init" => {
            let subtype = val.get("subtype").and_then(Value::as_str);
            let session_id = first_str(
                val,
                &[
                    "session_id",
                    "sessionId",
                    "conversation_id",
                    "conversationId",
                ],
            );
            if event_type == "system" && subtype != Some("init") && session_id.is_none() {
                return None;
            }
            let session_id = session_id.unwrap_or("unknown").to_string();
            let model = first_str(val, &["model", "model_version", "modelVersion"])
                .map(ToString::to_string);
            Some(StreamEvent::SessionInit {
                session_id,
                model,
                cli,
            })
        }

        "assistant" => {
            if let Some(message) = val.get("message") {
                if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                    let mut texts = Vec::new();
                    let mut first_tool: Option<StreamEvent> = None;

                    for block in blocks {
                        let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
                        match block_type {
                            "text" => {
                                if let Some(t) = block.get("text").and_then(Value::as_str) {
                                    if !t.is_empty() {
                                        texts.push(t.to_string());
                                    }
                                }
                            }
                            "tool_use" | "tool_call" if first_tool.is_none() => {
                                let tool_name = first_str(block, &["name", "tool_name", "title"])
                                    .unwrap_or("unknown_tool")
                                    .to_string();
                                let tool_use_id =
                                    first_str(block, &["id", "tool_use_id", "toolCallId"])
                                        .map(ToString::to_string);
                                let input = block
                                    .get("input")
                                    .or_else(|| block.get("arguments"))
                                    .cloned()
                                    .unwrap_or_else(|| json!({}));
                                first_tool = Some(StreamEvent::ToolUse {
                                    tool_name,
                                    tool_use_id,
                                    input,
                                });
                            }
                            _ => {}
                        }
                    }

                    if !texts.is_empty() {
                        return Some(StreamEvent::AssistantText {
                            text: texts.join("\n"),
                            is_delta: false,
                        });
                    }
                    if let Some(tool_ev) = first_tool {
                        return Some(tool_ev);
                    }
                } else if let Some(text) = message.get("content").and_then(Value::as_str) {
                    return Some(StreamEvent::AssistantText {
                        text: text.to_string(),
                        is_delta: false,
                    });
                }
                // `message.usage` is one call's share of the closing `result`; `StreamDecoder`
                // reports it as a gauge.
            }

            if let Some(text) = first_str(val, &["text", "delta"]) {
                let is_delta = val
                    .get("is_delta")
                    .and_then(Value::as_bool)
                    .unwrap_or(val.get("delta").is_some());
                return Some(StreamEvent::AssistantText {
                    text: text.to_string(),
                    is_delta,
                });
            }
            if let Some(content) = val.get("content") {
                let text = extract_content_text(content);
                if !text.is_empty() {
                    return Some(StreamEvent::AssistantText {
                        text,
                        is_delta: false,
                    });
                }
            }
            None
        }

        "assistant_delta" | "content_block_delta" | "stream_event" => {
            let delta = val
                .get("delta")
                .or_else(|| val.get("event").and_then(|e| e.get("delta")));
            if let Some(d) = delta {
                if let Some(text) = first_str(d, &["text", "partial_json"]) {
                    return Some(StreamEvent::AssistantText {
                        text: text.to_string(),
                        is_delta: true,
                    });
                }
            }
            if let Some(text) = first_str(val, &["text"]) {
                return Some(StreamEvent::AssistantText {
                    text: text.to_string(),
                    is_delta: true,
                });
            }
            None
        }

        "tool_use" | "tool_call" => {
            let tool_name = first_str(val, &["name", "tool_name", "title"])
                .unwrap_or("unknown_tool")
                .to_string();
            let tool_use_id =
                first_str(val, &["id", "tool_use_id", "toolCallId"]).map(ToString::to_string);
            let input = val
                .get("input")
                .or_else(|| val.get("arguments"))
                .or_else(|| val.get("rawInput"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            Some(StreamEvent::ToolUse {
                tool_name,
                tool_use_id,
                input,
            })
        }

        "tool_result" => {
            let tool_use_id =
                first_str(val, &["tool_use_id", "id", "toolCallId"]).map(ToString::to_string);
            let content = val
                .get("content")
                .or_else(|| val.get("output"))
                .map(extract_content_text)
                .unwrap_or_default();
            let is_error = val
                .get("is_error")
                .or_else(|| val.get("isError"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(StreamEvent::ToolResult {
                tool_use_id,
                content,
                is_error,
            })
        }

        "user" => {
            // Claude stream-json emits tool_result blocks inside `"type": "user"` messages.
            let blocks = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)?;
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                    let tool_use_id = first_str(block, &["tool_use_id", "id", "toolCallId"])
                        .map(ToString::to_string);
                    let content = block
                        .get("content")
                        .map(extract_content_text)
                        .unwrap_or_default();
                    let is_error = block
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    return Some(StreamEvent::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    });
                }
            }
            None
        }

        "usage" | "cost" | "metrics" => {
            let usage_obj = val
                .get("usage")
                .or_else(|| val.get("usageMetadata"))
                .or_else(|| val.get("token_usage"));
            let usage = parse_token_usage(usage_obj, val)?;
            Some(StreamEvent::Usage { usage })
        }

        "result" | "turn_complete" => {
            let session_id = first_str(
                val,
                &[
                    "session_id",
                    "sessionId",
                    "conversation_id",
                    "conversationId",
                ],
            )
            .map(ToString::to_string);
            let result_text = first_str(val, &["result", "result_text", "text", "output"])
                .map(ToString::to_string);
            let usage_obj = val
                .get("usage")
                .or_else(|| val.get("usageMetadata"))
                .or_else(|| val.get("token_usage"));
            let usage = parse_token_usage(usage_obj, val);
            let subtype_is_error = val
                .get("subtype")
                .and_then(Value::as_str)
                .map(|s| s == "error" || s.starts_with("error_"))
                .unwrap_or(false);
            let is_error = val
                .get("is_error")
                .or_else(|| val.get("isError"))
                .and_then(Value::as_bool)
                .unwrap_or(subtype_is_error);

            Some(StreamEvent::TurnComplete {
                session_id,
                result_text,
                usage,
                is_error,
            })
        }

        "error" => {
            let message = val
                .get("error")
                .and_then(|e| {
                    e.as_str()
                        .or_else(|| e.get("message").and_then(Value::as_str))
                })
                .or_else(|| first_str(val, &["message", "detail"]))
                .unwrap_or("unknown stream error")
                .to_string();
            let recoverable = val
                .get("recoverable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(StreamEvent::Error {
                message,
                recoverable,
            })
        }

        _ => None,
    }
}
