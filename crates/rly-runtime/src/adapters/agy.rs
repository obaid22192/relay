use std::collections::BTreeMap;
use std::path::Path;

use rly_core::{
    load_config, AdapterMode, AgentAdapter, AgyConfig, CommandSpec, Confinement, Result,
    SpawnConfig, StreamEvent,
};
use serde_json::{json, Value};
use tracing::warn;

use super::ephemeral::{GUARDED_FOLDERS, MCP_JSON};
use super::parse::{extract_content_text, first_str, parse_stream_json_value, parse_token_usage};

/// Environment variable that turns off the confinement of `agy` agents when it is `off`, set in
/// the spawn request or in the daemon's own environment. See [`is_confined`].
pub const AGY_CONFINE_ENV: &str = "RLY_AGY_CONFINE";

/// The value of [`AGY_CONFINE_ENV`] that [`with_repository_settings`] gives a spawn when
/// `relay.toml` turns confinement off, so that the next spawn can tell it from what the operator
/// set and ask `relay.toml` again.
const OFF_BY_RELAY_TOML: &str = "off-by-relay-toml";

#[derive(Debug, Default, Clone)]
pub struct AntigravityAdapter;

/// Whether Relay confines this `agy` agent to its workspace (the default).
///
/// Headless `agy` starts in its `auto` mode, which writes outside the workspace into any
/// version-controlled folder, the main checkout included, and approves its own requests to leave
/// the terminal sandbox. Confinement is `accept-edits` plus the sandbox, set in the session
/// settings by `materialize_ephemeral_configs`. It costs what the sandbox cannot do: commands
/// have no network, and some build tools fail in it (`link.exe` on Windows), so only the
/// project's verification command and what `[agents.agy] sandbox_exempt` names may leave it.
///
/// `env` is that of a spawn that went through [`with_repository_settings`], which is where
/// `[agents.agy] confine` of `relay.toml` comes in.
pub(crate) fn is_confined(env: &BTreeMap<String, String>) -> bool {
    confinement_env_on(env)
}

/// `[agents.agy]` of the repository. Unreadable: the defaults, which confine.
fn agy_config(repo_root: &Path) -> AgyConfig {
    match load_config(repo_root) {
        Ok(config) => config.agents.agy,
        Err(err) => {
            warn!(%err, "relay.toml is unreadable; agy agents are confined, with no command outside their sandbox");
            AgyConfig::default()
        }
    }
}

/// `config` as the repository's `relay.toml` wants an agent started now: with
/// [`AGY_CONFINE_ENV`] off when `[agents.agy] confine = false` and the spawn itself does not
/// say. Asked again at every start, so the answer of an earlier one is dropped first.
pub(crate) fn with_repository_settings(repo_root: &Path, mut config: SpawnConfig) -> SpawnConfig {
    if config.env.get(AGY_CONFINE_ENV).map(String::as_str) == Some(OFF_BY_RELAY_TOML) {
        config.env.remove(AGY_CONFINE_ENV);
    }
    if !config.env.contains_key(AGY_CONFINE_ENV) && !agy_config(repo_root).confine {
        config
            .env
            .insert(AGY_CONFINE_ENV.to_string(), OFF_BY_RELAY_TOML.to_string());
    }
    config
}

/// How confined an agent on `cli` in `mode` is, started in the repository at `repo_root` with
/// `env` (a `SpawnConfig::env`; the daemon's own environment and `[agents.agy] confine` are
/// read too). Only a headless `agy` is confined: a CLI in a terminal gets none of Relay's
/// settings (`KNOWN-LIMITS.md` 6.1 b).
pub fn confinement_of(
    repo_root: &Path,
    cli: &str,
    mode: AdapterMode,
    env: &BTreeMap<String, String>,
) -> Confinement {
    // The names under which `AntigravityAdapter`, and so its confinement, is picked.
    let agy = super::adapter_for_cli(cli).cli_name() == "agy";
    let headless = agy && mode == AdapterMode::StructuredStream;
    // What the spawn says goes before `relay.toml`, as in `with_repository_settings`.
    let on = match env.get(AGY_CONFINE_ENV).map(String::as_str) {
        Some(value) if value != OFF_BY_RELAY_TOML => confinement_env_on(env),
        _ => confinement_env_on(&BTreeMap::new()) && agy_config(repo_root).confine,
    };
    if headless && on {
        Confinement::Confined
    } else {
        Confinement::Unconfined
    }
}

fn confinement_env_on(env: &BTreeMap<String, String>) -> bool {
    let value = env
        .get(AGY_CONFINE_ENV)
        .cloned()
        .or_else(|| std::env::var(AGY_CONFINE_ENV).ok());
    !value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | OFF_BY_RELAY_TOML
        )
    })
}

/// Characters that make a `command(...)` rule something else than one literal command: wildcards
/// and the rule's own parentheses; chains and pipes, which `agy` matches part by part; and shell
/// expansions and redirects, through which an agent could change what the line does.
const RULE_SPECIALS: &[char] = &[
    '*', '?', '(', ')', ';', '&', '|', '<', '>', '$', '`', '{', '}', '\r', '\n',
];

/// `command` if a rule can name it literally.
fn literal_command(command: &str, what: &str) -> Option<String> {
    let command = command.trim();
    if command.contains(RULE_SPECIALS) || command.starts_with("regex:") {
        warn!(
            %command,
            "no agy rule can name this {what} literally; agy agents will run it inside their sandbox"
        );
        return None;
    }
    Some(command.to_string()).filter(|command| !command.is_empty())
}

/// The commands a confined agent may run outside its sandbox: the `[verification] command` of
/// the repository, then what `[agents.agy] sandbox_exempt` names. Only those a rule can name
/// literally.
pub(crate) fn unsandboxed_commands(repo_root: &Path) -> Vec<String> {
    let config = match load_config(repo_root) {
        Ok(config) => config,
        Err(err) => {
            warn!(%err, "relay.toml is unreadable; agy may not run the verification command outside its sandbox");
            return Vec::new();
        }
    };
    let mut commands: Vec<String> =
        literal_command(&config.verification.command, "verification command")
            .into_iter()
            .collect();
    for command in &config.agents.agy.sandbox_exempt {
        let command = literal_command(command, "`sandbox_exempt` command");
        commands.extend(command.filter(|command| !commands.contains(command)));
    }
    commands
}

/// What goes in front of an `agy` agent's first turn, as `agy` has no system prompt flag.
pub(crate) fn agy_system_prompt(repo_root: &Path, config: &SpawnConfig) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(prompt) = &config.append_system_prompt {
        if !prompt.trim().is_empty() {
            parts.push(prompt.trim_end().to_string());
        }
    }
    if is_confined(&config.env) {
        // Headless `agy` ends the turn without a reply on the first refusal, so say up front.
        let mut note = format!(
            "Relay confines this session to your workspace `{}`. Write files only inside it; its \
             `{}` folders and `{MCP_JSON}` are read-only. Do not ask for more permissions or to \
             bypass the sandbox: a refused action ends your turn without a reply. Terminal \
             commands run in a sandbox without network access.",
            config.workspace_path.display(),
            GUARDED_FOLDERS.join("`, `")
        );
        match unsandboxed_commands(repo_root).as_slice() {
            [] => {}
            [command] => note.push_str(&format!(
                " One exception: you may run `{command}` with BypassSandbox set to true, exactly \
                 as written, with nothing added to it."
            )),
            commands => note.push_str(&format!(
                " The exceptions: you may run each of these with BypassSandbox set to true, \
                 exactly as written, with nothing added to it: `{}`.",
                commands.join("`, `")
            )),
        }
        parts.push(note);
    }
    Some(parts.join("\n\n")).filter(|text| !text.is_empty())
}

/// Drop the options with which `agy` would undo confinement: approve by itself what it refuses,
/// or turn the sandbox off.
fn without_self_approval(args: &[String]) -> Vec<String> {
    let mut kept = Vec::with_capacity(args.len());
    let mut rest = args.iter().peekable();
    while let Some(arg) = rest.next() {
        // `-x`, `--x` and `--x=value` are one option.
        let (name, value) = match arg.strip_prefix('-') {
            Some(option) => {
                let option = option.strip_prefix('-').unwrap_or(option);
                match option.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (option, None),
                }
            }
            None => ("", None),
        };
        let off = value.is_some_and(|value| {
            matches!(value.to_ascii_lowercase().as_str(), "false" | "f" | "0")
        });
        let dropped = match name {
            "dangerously-skip-permissions" => !off,
            "sandbox" => off,
            "mode" => match value {
                Some(value) => value == "auto",
                None => rest.next_if(|value| value.as_str() == "auto").is_some(),
            },
            _ => false,
        };
        if dropped {
            warn!(option = %arg, "a confined agy agent does not get this option; set {AGY_CONFINE_ENV}=off to allow it");
        } else {
            kept.push(arg.clone());
        }
    }
    kept
}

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

        // No `-p`: it takes a value, so it would swallow the next flag as the prompt. Streaming
        // input already selects print mode.
        let mut args = vec![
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

        let confined = is_confined(&config.env);
        if confined {
            args.push("--sandbox".to_string());
        }

        if let Some(settings_path) = &config.settings_path {
            args.push("--settings".to_string());
            args.push(settings_path.to_string_lossy().into_owned());

            // `agy` rejects a `hooks` settings key and only loads `.agents/hooks.json` from its
            // workspace folders, so register the runtime dir holding the ephemeral one.
            if let Some(runtime_dir) = settings_path.parent().filter(|p| !p.as_os_str().is_empty())
            {
                args.push("--add-dir".to_string());
                args.push(runtime_dir.to_string_lossy().into_owned());
            }
        }

        if let Some(schema) = &config.json_schema {
            if !schema.trim().is_empty() {
                args.push("--json-schema".to_string());
                args.push(schema.clone());
            }
        }

        // `agy` has no system prompt flag: `RuntimeManager` folds `append_system_prompt` into the
        // first user turn (see `fold_system_prompt`).

        if let Some(resume_id) = &config.resume_session_id {
            if !resume_id.trim().is_empty() {
                args.push("--resume".to_string());
                args.push(resume_id.clone());
            }
        }

        args.extend(config.extra_args.iter().cloned());
        if confined {
            args = without_self_approval(&args);
        }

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

        super::add_agent_token(&mut env, config);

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

        if let Some(event) = val.get("event").and_then(Value::as_str) {
            return parse_agy_event(event, &val);
        }

        // Claude-style `type` envelopes.
        parse_stream_json_value(&val, "agy")
    }

    fn format_user_turn(&self, prompt: &str) -> Result<String> {
        let payload = json!({
            "event": "user",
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

/// Prepend `system_prompt` to the first user turn of a CLI without a system prompt flag.
pub(crate) fn fold_system_prompt(system_prompt: &str, prompt: &str) -> String {
    format!("{}\n\n---\n\n{prompt}", system_prompt.trim_end())
}

/// Parse the native `agy` stream: `{"event":"<name>","<name>":{...}}`.
fn parse_agy_event(event: &str, val: &Value) -> Option<StreamEvent> {
    let body = val.get(event)?;
    match event {
        "init" => Some(StreamEvent::SessionInit {
            session_id: first_str(val, &["conversation_id"])
                .or_else(|| first_str(body, &["conversation_id"]))
                .unwrap_or("unknown")
                .to_string(),
            model: first_str(body, &["model"]).map(ToString::to_string),
            cli: "agy".to_string(),
        }),
        "step_update" => parse_agy_step(body),
        "result" => Some(StreamEvent::TurnComplete {
            session_id: first_str(body, &["conversation_id"]).map(ToString::to_string),
            result_text: result_text(body),
            usage: body
                .get("usage")
                .and_then(|usage| parse_token_usage(Some(usage), body)),
            is_error: first_str(body, &["status"]) != Some("SUCCESS"),
        }),
        _ => None,
    }
}

/// The reply, plus what was refused: a refused action ends a headless turn with status
/// `SUCCESS` and no reply, which would otherwise look like a turn that had nothing to say.
fn result_text(body: &Value) -> Option<String> {
    let reply = first_str(body, &["response"])
        .map(ToString::to_string)
        .or_else(|| body.get("error").map(error_text));
    let denied: Vec<&str> = body
        .get("denied_actions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|action| first_str(action, &["action"]))
        .collect();
    if denied.is_empty() {
        return reply;
    }
    let refused = format!(
        "agy refused permission for `{}` and ended the turn.",
        denied.join("`, `")
    );
    Some(match reply.filter(|text| !text.trim().is_empty()) {
        Some(text) => format!("{text}\n\n{refused}"),
        None => refused,
    })
}

/// Per-step `usage` is left to `StreamDecoder`.
fn parse_agy_step(step: &Value) -> Option<StreamEvent> {
    match first_str(step, &["step_type"])? {
        "agent_response" => {
            // Whitespace-only deltas matter when the text is reassembled.
            first_str(step, &["text_delta"]).map(|text| StreamEvent::AssistantText {
                text: text.to_string(),
                is_delta: true,
            })
        }
        "tool" => {
            let info = step.get("tool_info").unwrap_or(&Value::Null);
            let tool_use_id = step
                .get("step_index")
                .and_then(Value::as_u64)
                .map(|index| index.to_string());
            match first_str(step, &["state"])? {
                "ACTIVE" => Some(StreamEvent::ToolUse {
                    tool_name: first_str(step, &["tool_name"])
                        .or_else(|| first_str(info, &["name"]))
                        .unwrap_or("unknown_tool")
                        .to_string(),
                    tool_use_id,
                    input: info.get("parameters").cloned().unwrap_or_else(|| json!({})),
                }),
                state @ ("DONE" | "ERROR") => Some(StreamEvent::ToolResult {
                    tool_use_id,
                    content: info
                        .get("error")
                        .map(error_text)
                        .or_else(|| info.get("output").map(extract_content_text))
                        .unwrap_or_default(),
                    is_error: state == "ERROR",
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

fn error_text(error: &Value) -> String {
    first_str(error, &["message"])
        .map(ToString::to_string)
        .unwrap_or_else(|| extract_content_text(error))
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
                            update.get("usage").or_else(|| update.get("usageMetadata")),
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
                    &[
                        "sessionId",
                        "session_id",
                        "conversationId",
                        "conversation_id",
                    ],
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
                    params.get("usage").or_else(|| params.get("usageMetadata")),
                    params,
                )?;
                return Some(StreamEvent::Usage { usage });
            }
            "session/prompt_complete" | "session/turn_complete" | "session/complete" => {
                let session_id = first_str(
                    params,
                    &[
                        "sessionId",
                        "session_id",
                        "conversationId",
                        "conversation_id",
                    ],
                )
                .map(ToString::to_string);
                let result_text =
                    first_str(params, &["text", "result", "result_text"]).map(ToString::to_string);
                let usage = parse_token_usage(
                    params.get("usage").or_else(|| params.get("usageMetadata")),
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
                let tool_use_id = first_str(params, &["toolCallId", "id"]).map(ToString::to_string);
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
                let tool_use_id = first_str(params, &["toolCallId", "id"]).map(ToString::to_string);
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
                &[
                    "sessionId",
                    "session_id",
                    "conversationId",
                    "conversation_id",
                ],
            )
            .map(ToString::to_string);
            let result_text =
                first_str(result, &["text", "result", "output"]).map(ToString::to_string);
            let usage = parse_token_usage(
                result.get("usage").or_else(|| result.get("usageMetadata")),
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
            &[
                "sessionId",
                "session_id",
                "conversationId",
                "conversation_id",
            ],
        ) {
            let model = first_str(result, &["model", "modelVersion"]).map(ToString::to_string);
            return Some(StreamEvent::SessionInit {
                session_id: session_id.to_string(),
                model,
                cli: "agy".to_string(),
            });
        }

        if let Some(usage) = parse_token_usage(
            result.get("usage").or_else(|| result.get("usageMetadata")),
            result,
        ) {
            return Some(StreamEvent::Usage { usage });
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use rly_core::{AgentRole, ComputeProfile, EffortLevel};

    use super::super::adapter_for_cli;
    use super::*;

    fn config(cli: &str, mode: AdapterMode, confine: &str) -> SpawnConfig {
        SpawnConfig {
            agent_id: "w1".to_string(),
            workspace_id: "ws-1".to_string(),
            workspace_path: "/repo/.relay/workspaces/w1".into(),
            role: AgentRole::Worker,
            compute: ComputeProfile {
                cli: cli.to_string(),
                model: "default".to_string(),
                effort: EffortLevel::Medium,
            },
            mode,
            initial_prompt: None,
            append_system_prompt: None,
            mcp_config_path: None,
            settings_path: None,
            json_schema: None,
            resume_session_id: None,
            agy_mode: None,
            env: BTreeMap::from([(AGY_CONFINE_ENV.to_string(), confine.to_string())]),
            cli_binary_override: None,
            extra_args: Vec::new(),
            agent_token: None,
            operator_dir: None,
        }
    }

    /// `KNOWN-LIMITS.md` 6.3: the opt-out was only an environment variable of the daemon.
    #[test]
    fn relay_toml_turns_confinement_off_and_a_later_start_asks_it_again() {
        use AdapterMode::StructuredStream;

        let repo = tempfile::tempdir().unwrap();
        let set = |confine: &str| {
            let toml = format!("[agents.agy]\nconfine = {confine}\n");
            std::fs::write(repo.path().join("relay.toml"), toml).unwrap();
        };
        let sandboxed = |config: &SpawnConfig| {
            let args = AntigravityAdapter.build_command(config).unwrap().args;
            args.iter().any(|arg| arg == "--sandbox")
        };
        let of = |config: &SpawnConfig| {
            confinement_of(repo.path(), "agy", StructuredStream, &config.env)
        };
        let mut asked = config("agy", StructuredStream, "on");
        asked.env.clear();

        // No relay.toml, and one that does not say: confined.
        let started = with_repository_settings(repo.path(), asked.clone());
        assert!(sandboxed(&started) && of(&asked) == Confinement::Confined);
        std::fs::write(repo.path().join("relay.toml"), "[verification]\n").unwrap();
        let started = with_repository_settings(repo.path(), asked.clone());
        assert!(sandboxed(&started) && of(&asked) == Confinement::Confined);

        set("false");
        let started = with_repository_settings(repo.path(), asked.clone());
        assert!(!sandboxed(&started), "{:?}", started.env);
        // The daemon asks with what the spawn request says, and gets the same answer.
        assert_eq!(of(&asked), Confinement::Unconfined);
        assert_eq!(of(&started), Confinement::Unconfined);

        // A handoff starts the successor from the settings of the process before it.
        set("true");
        let successor = with_repository_settings(repo.path(), started.clone());
        assert!(sandboxed(&successor), "{:?}", successor.env);
        assert_eq!(of(&started), Confinement::Confined);

        // What the operator sets for one spawn stands, whatever relay.toml says.
        let off = config("agy", StructuredStream, "off");
        let started = with_repository_settings(repo.path(), off.clone());
        assert_eq!(started.env, off.env);
        assert!(!sandboxed(&started) && of(&off) == Confinement::Unconfined);
        // Only `agy` is confined at all.
        let claude = confinement_of(repo.path(), "claude", StructuredStream, &asked.env);
        assert_eq!(claude, Confinement::Unconfined);
    }

    #[test]
    fn only_a_headless_agy_with_confinement_on_is_confined() {
        use AdapterMode::{InteractivePty, StructuredStream};

        for cli in [
            "agy",
            "AGY",
            " Antigravity ",
            "claude",
            "claude-code",
            "pty",
            "bash",
        ] {
            for mode in [StructuredStream, InteractivePty] {
                for confine in ["on", "off", " OFF ", "0", "false"] {
                    let config = config(cli, mode, confine);
                    // As `RuntimeManager` picks the adapter; only a confined command has the
                    // sandbox.
                    let sandboxed = mode == StructuredStream
                        && adapter_for_cli(cli)
                            .build_command(&config)
                            .unwrap()
                            .args
                            .iter()
                            .any(|arg| arg == "--sandbox");
                    let expected = if sandboxed {
                        Confinement::Confined
                    } else {
                        Confinement::Unconfined
                    };
                    assert_eq!(
                        confinement_of(Path::new("no-such-repository"), cli, mode, &config.env),
                        expected,
                        "{cli} {mode:?} {confine}"
                    );
                    let agy = ["agy", "AGY", " Antigravity "].contains(&cli);
                    assert_eq!(
                        sandboxed,
                        agy && mode == StructuredStream && confine == "on"
                    );
                }
            }
        }
    }

    #[test]
    fn no_spelling_of_an_option_undoes_confinement() {
        let mut config = config("agy", AdapterMode::StructuredStream, "on");
        let undoing = [
            "--mode=auto",
            "-mode=auto",
            "-mode",
            "auto",
            "--dangerously-skip-permissions",
            "-dangerously-skip-permissions",
            "--dangerously-skip-permissions=true",
            "--sandbox=false",
            "-sandbox=0",
        ];
        let harmless = [
            "--mode",
            "plan",
            "--mode=accept-edits",
            "--dangerously-skip-permissions=false",
            "--sandbox=true",
            "auto",
        ];
        config.extra_args = undoing
            .iter()
            .chain(&harmless)
            .map(|a| a.to_string())
            .collect();
        let args = AntigravityAdapter.build_command(&config).unwrap().args;
        let kept = &args[args.len() - harmless.len()..];
        assert_eq!(kept, harmless);
        for option in undoing.iter().filter(|option| **option != "auto") {
            assert!(!args.iter().any(|arg| arg == option), "{option}: {args:?}");
        }
    }
}
