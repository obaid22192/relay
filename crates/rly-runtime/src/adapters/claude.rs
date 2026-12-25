use rly_core::{
    AdapterMode, AgentAdapter, CommandSpec, EffortLevel, Result, SpawnConfig, StreamEvent,
};
use serde_json::{json, Value};

use super::parse::parse_stream_json_value;

#[derive(Debug, Default, Clone)]
pub struct ClaudeAdapter;

impl AgentAdapter for ClaudeAdapter {
    fn cli_name(&self) -> &str {
        "claude"
    }

    fn mode(&self) -> AdapterMode {
        AdapterMode::StructuredStream
    }

    fn build_command(&self, config: &SpawnConfig) -> Result<CommandSpec> {
        let program = config
            .cli_binary_override
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "claude".to_string());

        let mut args = vec![
            "-p".to_string(),
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            // Without it `claude -p` refuses `--output-format stream-json` and exits 1.
            "--verbose".to_string(),
        ];

        let model = config.compute.model.trim();
        if !model.is_empty() && model != "default" {
            args.push("--model".to_string());
            args.push(model.to_string());
        }

        if config.compute.effort != EffortLevel::None {
            args.push("--effort".to_string());
            args.push(config.compute.effort.to_string());
        }

        if let Some(mcp_path) = &config.mcp_config_path {
            args.push("--mcp-config".to_string());
            args.push(mcp_path.to_string_lossy().into_owned());
        }

        if let Some(settings_path) = &config.settings_path {
            args.push("--settings".to_string());
            args.push(settings_path.to_string_lossy().into_owned());
        }

        if let Some(sys_prompt) = &config.append_system_prompt {
            if !sys_prompt.trim().is_empty() {
                args.push("--append-system-prompt".to_string());
                args.push(sys_prompt.clone());
            }
        }

        if let Some(schema) = &config.json_schema {
            if !schema.trim().is_empty() {
                args.push("--json-schema".to_string());
                args.push(schema.clone());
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
        parse_stream_json_value(&val, "claude")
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
