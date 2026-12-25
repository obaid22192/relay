mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::start_daemon;
use common::{create_stdin_recording_mock_cli, run_rly_ok, FixtureOptions, TestRepo};
use reqwest::StatusCode;
use rly_core::{
    daemon_lock_path, runtime_dir, AdapterMode, AgentAdapter, AgentRole, ComputeProfile,
    EffortLevel, RuntimeAgentInfo, SpawnAgentRequest, SpawnConfig, ROUTE_AGENTS_SPAWN,
};
use rly_daemon::DaemonConfig;
use rly_runtime::{is_pid_alive, materialize_ephemeral_configs, AntigravityAdapter, ClaudeAdapter};
use serde_json::Value;
use tempfile::TempDir;

fn collect_hook_commands(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::Object(map) => {
            if let Some(cmd) = map.get("command").and_then(Value::as_str) {
                if let Some(args) = map.get("args").and_then(Value::as_array) {
                    let arg_strs: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
                    out.push(format!("{cmd} {}", arg_strs.join(" ")));
                } else {
                    out.push(cmd.to_string());
                }
            }
            for v in map.values() {
                collect_hook_commands(v, out);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_hook_commands(v, out);
            }
        }
        _ => {}
    }
}

fn assert_claude_settings_has_hooks(settings_json: &Value, agent_id: &str, workspace_id: &str) {
    let hooks = settings_json
        .get("hooks")
        .unwrap_or_else(|| panic!("Claude settings JSON missing `hooks`: {settings_json}"));

    let pre = hooks.get("PreToolUse").unwrap_or_else(|| {
        panic!("Claude settings JSON missing `hooks.PreToolUse`: {settings_json}")
    });
    let post = hooks.get("PostToolUse").unwrap_or_else(|| {
        panic!("Claude settings JSON missing `hooks.PostToolUse`: {settings_json}")
    });

    let mut pre_cmds = Vec::new();
    collect_hook_commands(pre, &mut pre_cmds);
    let pre_match = pre_cmds.iter().find(|cmd| {
        cmd.contains("hook pre-edit")
            && cmd.contains(agent_id)
            && cmd.contains(workspace_id)
            && cmd.contains("--format claude")
    });
    assert!(
        pre_match.is_some(),
        "Claude PreToolUse must invoke `rly hook pre-edit --format claude` with agent `{agent_id}` and workspace `{workspace_id}`; cmds={pre_cmds:?}\njson={settings_json}"
    );

    let mut post_cmds = Vec::new();
    collect_hook_commands(post, &mut post_cmds);
    let post_match = post_cmds.iter().find(|cmd| {
        cmd.contains("hook post-edit") && cmd.contains(agent_id) && cmd.contains(workspace_id)
    });
    assert!(
        post_match.is_some(),
        "Claude PostToolUse must invoke `rly hook post-edit` with agent `{agent_id}` and workspace `{workspace_id}`; cmds={post_cmds:?}\njson={settings_json}"
    );
    assert!(
        settings_json["env"]["RLY_REPO_ROOT"].as_str().is_some(),
        "Claude settings must export env.RLY_REPO_ROOT: {settings_json}"
    );
}

fn assert_agy_ephemeral_dir_has_hooks(settings_path: &Path, agent_id: &str, workspace_id: &str) {
    // Antigravity rejects unknown keys in `--settings`, so settings.json stays valid JSON
    // while hooks are materialized in `.relay/runtime/<agent>/.agents/hooks.json`
    // (or in settings.json if hooks are placed directly there).
    let settings_json: Value =
        serde_json::from_str(&fs::read_to_string(settings_path).expect("read agy settings.json"))
            .expect("parse agy settings.json");
    assert!(
        settings_json.is_object(),
        "agy settings.json must be a JSON object"
    );

    let hooks_path = settings_path
        .parent()
        .expect("settings parent dir")
        .join(".agents")
        .join("hooks.json");
    assert!(
        hooks_path.is_file(),
        "Antigravity ephemeral hooks file must exist at {}",
        hooks_path.display()
    );
    let hooks_json: Value = serde_json::from_str(
        &fs::read_to_string(&hooks_path).expect("read agy .agents/hooks.json"),
    )
    .expect("parse agy .agents/hooks.json");

    let relay_hooks = hooks_json
        .get("relay")
        .unwrap_or_else(|| panic!("agy hooks.json missing `relay` entry: {hooks_json}"));
    let pre = relay_hooks
        .get("PreToolUse")
        .unwrap_or_else(|| panic!("agy hooks.json missing `relay.PreToolUse`: {hooks_json}"));
    let post = relay_hooks
        .get("PostToolUse")
        .unwrap_or_else(|| panic!("agy hooks.json missing `relay.PostToolUse`: {hooks_json}"));

    let mut pre_cmds = Vec::new();
    collect_hook_commands(pre, &mut pre_cmds);
    assert!(
        pre_cmds.iter().any(|cmd| {
            cmd.contains("hook pre-edit")
                && cmd.contains(agent_id)
                && cmd.contains(workspace_id)
                && cmd.contains("RLY_REPO_ROOT")
        }),
        "agy PreToolUse must invoke `rly hook pre-edit` with agent `{agent_id}`, workspace `{workspace_id}`, and RLY_REPO_ROOT; cmds={pre_cmds:?}\njson={hooks_json}"
    );

    let mut post_cmds = Vec::new();
    collect_hook_commands(post, &mut post_cmds);
    assert!(
        post_cmds.iter().any(|cmd| {
            cmd.contains("hook post-edit")
                && cmd.contains(agent_id)
                && cmd.contains(workspace_id)
                && cmd.contains("RLY_REPO_ROOT")
        }),
        "agy PostToolUse must invoke `rly hook post-edit` with agent `{agent_id}`, workspace `{workspace_id}`, and RLY_REPO_ROOT; cmds={post_cmds:?}\njson={hooks_json}"
    );
}

fn wait_for_settings_arg(args_log: &Path, timeout: Duration) -> PathBuf {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(content) = fs::read_to_string(args_log) {
            let lines: Vec<&str> = content
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            for pair in lines.windows(2) {
                if pair[0] == "--settings" {
                    return PathBuf::from(pair[1]);
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for `--settings <path>` in {}; current contents:\n{}",
            args_log.display(),
            fs::read_to_string(args_log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn ephemeral_configs_for_claude_and_agy_contain_pre_and_post_hooks_and_stay_sandboxed() {
    let temp = TempDir::new().expect("tempdir");
    let repo_root = temp.path();

    let claude_cfg = SpawnConfig {
        agent_id: "worker-claude".to_string(),
        workspace_id: "ws-claude".to_string(),
        workspace_path: repo_root.join(".relay/workspaces/ws-claude"),
        role: AgentRole::Worker,
        compute: ComputeProfile {
            cli: "claude".to_string(),
            model: "sonnet".to_string(),
            effort: EffortLevel::Medium,
        },
        mode: AdapterMode::StructuredStream,
        initial_prompt: None,
        append_system_prompt: None,
        mcp_config_path: None,
        settings_path: None,
        json_schema: None,
        resume_session_id: None,
        agy_mode: None,
        env: BTreeMap::new(),
        cli_binary_override: None,
        extra_args: Vec::new(),
        agent_token: None,
        operator_dir: None,
    };

    let agy_cfg = SpawnConfig {
        agent_id: "worker-agy".to_string(),
        workspace_id: "ws-agy".to_string(),
        workspace_path: repo_root.join(".relay/workspaces/ws-agy"),
        role: AgentRole::Worker,
        compute: ComputeProfile {
            cli: "agy".to_string(),
            model: "gemini-4-neon-high".to_string(),
            effort: EffortLevel::High,
        },
        mode: AdapterMode::StructuredStream,
        initial_prompt: None,
        append_system_prompt: None,
        mcp_config_path: None,
        settings_path: None,
        json_schema: None,
        resume_session_id: None,
        agy_mode: None,
        env: BTreeMap::new(),
        cli_binary_override: None,
        extra_args: Vec::new(),
        agent_token: None,
        operator_dir: None,
    };

    let claude_files =
        materialize_ephemeral_configs(repo_root, &claude_cfg).expect("materialize claude configs");
    let agy_files =
        materialize_ephemeral_configs(repo_root, &agy_cfg).expect("materialize agy configs");

    // Verify all files live strictly under .relay/runtime/<agent>/
    let expected_claude_dir = runtime_dir(repo_root).join("worker-claude");
    let expected_agy_dir = runtime_dir(repo_root).join("worker-agy");
    assert_eq!(claude_files.dir, expected_claude_dir);
    assert_eq!(agy_files.dir, expected_agy_dir);
    assert!(claude_files.settings_path.starts_with(&expected_claude_dir));
    assert!(claude_files
        .mcp_config_path
        .starts_with(&expected_claude_dir));
    assert!(agy_files.settings_path.starts_with(&expected_agy_dir));
    assert!(agy_files.mcp_config_path.starts_with(&expected_agy_dir));

    // Nothing written anywhere else in repo_root outside .relay/runtime/<agent>/
    let runtime_root = runtime_dir(repo_root);
    for entry in walkdir::WalkDir::new(repo_root)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() {
            let p = entry.path();
            assert!(
                p.starts_with(&expected_claude_dir) || p.starts_with(&expected_agy_dir),
                "unexpected file written outside .relay/runtime/<agent>/: {} (runtime_root={})",
                p.display(),
                runtime_root.display()
            );
        }
    }

    // Validate Claude settings JSON
    let claude_settings: Value = serde_json::from_str(
        &fs::read_to_string(&claude_files.settings_path).expect("read claude settings"),
    )
    .expect("parse claude settings JSON");
    assert_claude_settings_has_hooks(&claude_settings, "worker-claude", "ws-claude");

    // Validate Agy ephemeral settings + .agents/hooks.json
    assert_agy_ephemeral_dir_has_hooks(&agy_files.settings_path, "worker-agy", "ws-agy");

    // Verify adapters pass `--settings <that file>`
    let mut claude_spawn = claude_cfg;
    claude_spawn.settings_path = Some(claude_files.settings_path.clone());
    claude_spawn.mcp_config_path = Some(claude_files.mcp_config_path.clone());
    let claude_cmd = ClaudeAdapter
        .build_command(&claude_spawn)
        .expect("ClaudeAdapter::build_command");
    let claude_pos = claude_cmd
        .args
        .iter()
        .position(|a| a == "--settings")
        .expect("ClaudeAdapter must pass --settings");
    assert_eq!(
        PathBuf::from(&claude_cmd.args[claude_pos + 1]),
        claude_files.settings_path
    );

    let mut agy_spawn = agy_cfg;
    agy_spawn.settings_path = Some(agy_files.settings_path.clone());
    agy_spawn.mcp_config_path = Some(agy_files.mcp_config_path.clone());
    let agy_cmd = AntigravityAdapter
        .build_command(&agy_spawn)
        .expect("AntigravityAdapter::build_command");
    let agy_pos = agy_cmd
        .args
        .iter()
        .position(|a| a == "--settings")
        .expect("AntigravityAdapter must pass --settings");
    assert_eq!(
        PathBuf::from(&agy_cmd.args[agy_pos + 1]),
        agy_files.settings_path
    );
    let agy_add_dir_pos = agy_cmd
        .args
        .iter()
        .position(|a| a == "--add-dir")
        .expect("AntigravityAdapter must pass --add-dir for ephemeral .agents/hooks.json");
    assert_eq!(
        PathBuf::from(&agy_cmd.args[agy_add_dir_pos + 1]),
        agy_files.dir
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mock_cli_spawned_via_rlyd_receives_ephemeral_settings_with_hooks() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);

    let mock_dir = TempDir::new().expect("mock dir");
    let claude_args_log = mock_dir.path().join("claude_args.log");
    let claude_stdin_log = mock_dir.path().join("claude_stdin.log");
    let mock_claude = create_stdin_recording_mock_cli(
        mock_dir.path(),
        "ephemeral_claude",
        "claude",
        &claude_args_log,
        &claude_stdin_log,
    );

    let agy_args_log = mock_dir.path().join("agy_args.log");
    let agy_stdin_log = mock_dir.path().join("agy_stdin.log");
    let mock_agy = create_stdin_recording_mock_cli(
        mock_dir.path(),
        "ephemeral_agy",
        "agy",
        &agy_args_log,
        &agy_stdin_log,
    );

    let mut cfg = DaemonConfig::new(&repo.root);
    cfg.port = 0;
    let handle = start_daemon(cfg).await.expect("start_daemon");
    let lock = handle.lock_info().clone();
    let operator = common::operator_lock(&lock);
    let base = lock.base_url();
    let client = reqwest::Client::new();

    // 1. Spawn mock claude agent via rlyd
    let claude_resp = client
        .post(format!("{base}{ROUTE_AGENTS_SPAWN}"))
        .bearer_auth(&operator.token)
        .json(&SpawnAgentRequest {
            name: "hook-claude".to_string(),
            role: Some(AgentRole::Worker),
            cli: "claude".to_string(),
            model: Some("sonnet".to_string()),
            effort: Some(EffortLevel::Medium),
            mode: AdapterMode::StructuredStream,
            prompt: None,
            workspace_name: Some("ws-hook-claude".to_string()),
            cli_binary_override: Some(mock_claude),
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            dry_run: false,
        })
        .send()
        .await
        .expect("spawn mock claude");
    assert_eq!(claude_resp.status(), StatusCode::OK);
    let claude_info: RuntimeAgentInfo = claude_resp.json().await.expect("parse claude info");

    // 2. Spawn mock agy agent via rlyd
    let agy_resp = client
        .post(format!("{base}{ROUTE_AGENTS_SPAWN}"))
        .bearer_auth(&operator.token)
        .json(&SpawnAgentRequest {
            name: "hook-agy".to_string(),
            role: Some(AgentRole::Worker),
            cli: "agy".to_string(),
            model: Some("gemini-4-neon-high".to_string()),
            effort: Some(EffortLevel::High),
            mode: AdapterMode::StructuredStream,
            prompt: None,
            workspace_name: Some("ws-hook-agy".to_string()),
            cli_binary_override: Some(mock_agy),
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            dry_run: false,
        })
        .send()
        .await
        .expect("spawn mock agy");
    assert_eq!(agy_resp.status(), StatusCode::OK);
    let agy_info: RuntimeAgentInfo = agy_resp.json().await.expect("parse agy info");

    // Verify both spawned CLIs actually received `--settings <ephemeral file>` containing hooks
    let claude_settings_path = wait_for_settings_arg(&claude_args_log, Duration::from_secs(10));
    assert!(
        claude_settings_path.starts_with(runtime_dir(&repo.root).join("hook-claude")),
        "claude --settings path must be inside .relay/runtime/hook-claude/: {}",
        claude_settings_path.display()
    );
    let claude_settings_json: Value = serde_json::from_str(
        &fs::read_to_string(&claude_settings_path).expect("read spawned claude settings"),
    )
    .expect("parse spawned claude settings");
    assert_claude_settings_has_hooks(
        &claude_settings_json,
        "hook-claude",
        &claude_info.workspace_id,
    );

    let agy_settings_path = wait_for_settings_arg(&agy_args_log, Duration::from_secs(10));
    assert!(
        agy_settings_path.starts_with(runtime_dir(&repo.root).join("hook-agy")),
        "agy --settings path must be inside .relay/runtime/hook-agy/: {}",
        agy_settings_path.display()
    );
    assert_agy_ephemeral_dir_has_hooks(&agy_settings_path, "hook-agy", &agy_info.workspace_id);

    let pids: Vec<u32> = [claude_info.pid, agy_info.pid]
        .into_iter()
        .flatten()
        .collect();
    handle.shutdown().await.expect("shutdown daemon");
    assert!(!daemon_lock_path(&repo.root).exists());

    let reap_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < reap_deadline {
        if pids.iter().all(|&pid| !is_pid_alive(pid)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "orphan mock processes still alive after shutdown: {:?}",
        pids.into_iter()
            .filter(|&p| is_pid_alive(p))
            .collect::<Vec<_>>()
    );
}

#[test]
fn claude_ephemeral_hooks_use_args_vector_form_when_values_contain_spaces() {
    let temp = TempDir::new().expect("tempdir");
    let repo_with_space = temp.path().join("my relay repo");
    fs::create_dir_all(&repo_with_space).expect("create repo dir with space");

    let cfg = SpawnConfig {
        agent_id: "worker claude".to_string(),
        workspace_id: "ws claude".to_string(),
        workspace_path: repo_with_space.join(".relay/workspaces/ws claude"),
        role: AgentRole::Worker,
        compute: ComputeProfile {
            cli: "claude".to_string(),
            model: "sonnet".to_string(),
            effort: EffortLevel::Medium,
        },
        mode: AdapterMode::StructuredStream,
        initial_prompt: None,
        append_system_prompt: None,
        mcp_config_path: None,
        settings_path: None,
        json_schema: None,
        resume_session_id: None,
        agy_mode: None,
        env: BTreeMap::new(),
        cli_binary_override: None,
        extra_args: Vec::new(),
        agent_token: None,
        operator_dir: None,
    };

    let files =
        materialize_ephemeral_configs(&repo_with_space, &cfg).expect("materialize claude configs");
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(&files.settings_path).expect("read settings"))
            .expect("parse settings");

    // Both PreToolUse and PostToolUse must use the shell-free `args` array form!
    for event in ["PreToolUse", "PostToolUse"] {
        let hook = &settings["hooks"][event][0]["hooks"][0];
        let args = hook["args"]
            .as_array()
            .unwrap_or_else(|| panic!("expected `args` array on {event} hook: {hook}"));
        let arg_strs: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
        assert!(
            arg_strs.contains(&"worker claude") && arg_strs.contains(&"ws claude"),
            "expected agent/workspace in args vector for {event}: {arg_strs:?}"
        );
    }
    assert_claude_settings_has_hooks(&settings, "worker claude", "ws claude");
}
