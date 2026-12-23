//! Ephemeral per-agent CLI configuration: MCP bridge plus `rly hook` wiring.
//!
//! Vendor differences (checked live against Claude Code 2.1.357 and `agy` 1.6.3):
//!
//! * **Claude Code** takes hooks and an `env` block from the `--settings` file. Hook commands run
//!   in `sh`, or Git Bash on Windows (PowerShell when Git Bash is missing).
//! * **Antigravity** aborts at startup on unknown `--settings` keys (`unknown setting "hooks"`),
//!   and `hooks`, `mcpServers`, `env` and `relay` are all unknown. It loads hooks only from
//!   `<workspace folder>/.agents/hooks.json`, so they are written to
//!   `.relay/runtime/<agent>/.agents/hooks.json`, and `AntigravityAdapter` passes
//!   `--add-dir .relay/runtime/<agent>` to load it. Hook commands run through `cmd /c` on Windows and
//!   `sh -c` elsewhere.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use rly_core::{runtime_dir, Result, SpawnConfig};
use serde_json::{json, Value};

/// Claude Code tools that modify files.
const CLAUDE_EDIT_MATCHER: &str = "Edit|Write|MultiEdit|NotebookEdit";
/// Antigravity tools that modify files (current names first, then those of older releases).
const AGY_EDIT_MATCHER: &str =
    "write_file|edit_file|write_to_file|replace_file_content|multi_replace_file_content";
/// Seconds before the CLI abandons a hook; `rly hook` itself gives up on the daemon after ~2s.
const HOOK_TIMEOUT_SECS: u64 = 10;

/// Ephemeral per-agent configuration files materialized under `.relay/runtime/<agent_id>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EphemeralConfigFiles {
    pub dir: PathBuf,
    pub mcp_config_path: PathBuf,
    pub settings_path: PathBuf,
}

/// Sanitize an agent ID for safe use as a single directory name under `.relay/runtime/`.
fn sanitize_agent_segment(agent_id: &str) -> String {
    let cleaned: String = agent_id
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "agent".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Write ephemeral per-agent `mcp-config.json`, `settings.json` and (Antigravity only)
/// `.agents/hooks.json` under
/// `<repo_root>/.relay/runtime/<agent_id>/` without ever mutating global user config.
pub fn materialize_ephemeral_configs(
    repo_root: &Path,
    config: &SpawnConfig,
) -> Result<EphemeralConfigFiles> {
    let safe_agent = sanitize_agent_segment(&config.agent_id);
    let dir = runtime_dir(repo_root).join(safe_agent);
    fs::create_dir_all(&dir)?;

    let mcp_config_path = dir.join("mcp-config.json");
    let settings_path = dir.join("settings.json");

    let rly = resolve_rly_binary();
    let mcp_json = json!({
        "mcpServers": {
            "relay": {
                // Spawned directly, without a shell: a plain native path, never quoted.
                "command": plain_path(&rly),
                "args": [
                    "mcp",
                    "serve",
                    "--agent",
                    config.agent_id,
                    "--workspace",
                    config.workspace_id,
                    "--role",
                    config.role.to_string(),
                ],
                "env": {
                    "RLY_REPO_ROOT": repo_root.to_string_lossy(),
                    "RLY_AGENT_ID": config.agent_id,
                    "RLY_WORKSPACE_ID": config.workspace_id,
                    "RLY_AGENT_ROLE": config.role.to_string(),
                }
            }
        }
    });

    let settings_json = if is_antigravity(&config.compute.cli) {
        let hooks_dir = dir.join(".agents");
        fs::create_dir_all(&hooks_dir)?;
        let shell = if cfg!(windows) { Shell::Cmd } else { Shell::Posix };
        let hooks = agy_hooks_json(shell, &rly, repo_root, config);
        fs::write(
            hooks_dir.join("hooks.json"),
            serde_json::to_string_pretty(&hooks)?,
        )?;
        json!({})
    } else {
        claude_settings_json(&rly, repo_root, config)
    };

    fs::write(&mcp_config_path, serde_json::to_string_pretty(&mcp_json)?)?;
    fs::write(&settings_path, serde_json::to_string_pretty(&settings_json)?)?;

    Ok(EphemeralConfigFiles {
        dir,
        mcp_config_path,
        settings_path,
    })
}

fn is_antigravity(cli: &str) -> bool {
    matches!(
        cli.trim().to_ascii_lowercase().as_str(),
        "agy" | "antigravity"
    )
}

fn claude_settings_json(rly: &Path, repo_root: &Path, config: &SpawnConfig) -> Value {
    let hook = |event: &str| {
        json!([{
            "matcher": CLAUDE_EDIT_MATCHER,
            "hooks": [{
                "type": "command",
                "command": hook_command(Shell::Posix, rly, event, "claude", config),
                "timeout": HOOK_TIMEOUT_SECS,
            }]
        }])
    };
    json!({
        "env": {
            "RLY_REPO_ROOT": plain_path(repo_root),
            "RLY_AGENT_ID": config.agent_id,
            "RLY_WORKSPACE_ID": config.workspace_id,
        },
        "hooks": {
            "PreToolUse": hook("pre-edit"),
            "PostToolUse": hook("post-edit"),
        },
        "mcpServers": {
            "relay": {
                "command": plain_path(rly),
                "args": [
                    "mcp",
                    "serve",
                    "--agent",
                    config.agent_id,
                    "--workspace",
                    config.workspace_id,
                    "--role",
                    config.role.to_string(),
                ]
            }
        },
        "relay": {
            "ephemeral": true,
            "agent_id": config.agent_id,
            "workspace_id": config.workspace_id,
            "role": config.role.to_string(),
            "cli": config.compute.cli,
            "model": config.compute.model,
            "effort": config.compute.effort.to_string(),
        }
    })
}

/// Antigravity `hooks.json`: named hook -> event -> matcher groups.
///
/// `agy` never shows the model the reason of an allowed `PreToolUse` call, so `pre-edit` also runs
/// after the edit, where its context can be appended to the tool result.
fn agy_hooks_json(shell: Shell, rly: &Path, repo_root: &Path, config: &SpawnConfig) -> Value {
    let handler = |event: &str| {
        let hook = hook_command(shell, rly, event, "agy", config);
        json!({
            "type": "command",
            "command": format!("{}{hook}", repo_root_prefix(shell, repo_root)),
            "timeout": HOOK_TIMEOUT_SECS,
        })
    };
    json!({
        "relay": {
            "PreToolUse": [{
                "matcher": AGY_EDIT_MATCHER,
                "hooks": [handler("pre-edit")],
            }],
            "PostToolUse": [{
                "matcher": AGY_EDIT_MATCHER,
                "hooks": [handler("post-edit"), handler("pre-edit")],
            }],
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shell {
    /// `sh`, Bash and Git Bash.
    Posix,
    /// Windows `cmd /c`.
    Cmd,
}

impl Shell {
    /// Quote one argument, leaving plain words bare. `None` when it cannot be passed safely.
    fn quote(self, arg: &str) -> Option<String> {
        let plain = |c: char| {
            c.is_ascii_alphanumeric()
                || "_-./:".contains(c)
                || (self == Shell::Cmd && c == '\\')
        };
        if !arg.is_empty() && arg.chars().all(plain) {
            return Some(arg.to_string());
        }
        match self {
            Shell::Posix => Some(format!("'{}'", arg.replace('\'', r"'\''"))),
            // cmd.exe cannot escape `"` or `%` inside a quoted argument.
            Shell::Cmd if arg.contains(['"', '%', '\r', '\n']) => None,
            Shell::Cmd => Some(format!("\"{arg}\"")),
        }
    }
}

/// `<rly> hook <event> --agent <id> --workspace <id> --format <format>` for `shell`.
fn hook_command(
    shell: Shell,
    rly: &Path,
    event: &str,
    format: &str,
    config: &SpawnConfig,
) -> String {
    let mut command = format!("{} hook {event}", render_program(shell, rly));
    for (flag, value) in [
        ("--agent", &config.agent_id),
        ("--workspace", &config.workspace_id),
    ] {
        // An unquotable id is left out: `rly hook` then reads it from `RLY_AGENT_ID` /
        // `RLY_WORKSPACE_ID`, which the adapters export to the agent process.
        if let Some(quoted) = shell.quote(value) {
            command.push_str(&format!(" {flag} {quoted}"));
        }
    }
    command.push_str(&format!(" --format {format}"));
    command
}

/// Export `RLY_REPO_ROOT` for the command that follows. On Windows the leading `set` also stops
/// `cmd /c` from stripping quotes off a command line that would otherwise start with one.
fn repo_root_prefix(shell: Shell, repo_root: &Path) -> String {
    let root = plain_path(repo_root);
    match shell {
        Shell::Cmd => format!("set \"RLY_REPO_ROOT={root}\"&& "),
        Shell::Posix => format!(
            "RLY_REPO_ROOT={} ",
            shell.quote(&root).unwrap_or_default()
        ),
    }
}

/// Render the `rly` program for `shell`, quoting only its directory (`'C:/My Tools'/rly`) and
/// dropping a Windows `.exe` suffix, which every shell resolves by itself. A path without special
/// characters stays unquoted and therefore also runs under PowerShell.
fn render_program(shell: Shell, rly: &Path) -> String {
    let mut path = plain_path(rly);
    if cfg!(windows) {
        if path.to_ascii_lowercase().ends_with(".exe") {
            path.truncate(path.len() - 4);
        }
        path = match shell {
            Shell::Posix => path.replace('\\', "/"),
            Shell::Cmd => path.replace('/', "\\"),
        };
    }
    let split = path.rfind(['/', '\\']).map_or(0, |idx| idx + 1);
    let (dir, name) = path.split_at(split);
    let quote = |part: &str| shell.quote(part).unwrap_or_else(|| part.to_string());
    if dir.len() <= 1 {
        return format!("{dir}{}", quote(name));
    }
    let (dir, separator) = dir.split_at(dir.len() - 1);
    format!("{}{separator}{}", quote(dir), quote(name))
}

/// Path text without the Windows `\\?\` verbatim prefix, which shells do not understand.
fn plain_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_string(),
        _ => text.into_owned(),
    }
}

/// `RLY_BIN` override, else the `rly` next to the current executable, else the one on `PATH`,
/// else the bare name.
fn resolve_rly_binary() -> PathBuf {
    resolve_rly_binary_from(
        std::env::var_os("RLY_BIN").as_deref(),
        std::env::current_exe().ok().as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
}

fn resolve_rly_binary_from(
    override_bin: Option<&OsStr>,
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
) -> PathBuf {
    if let Some(bin) = override_bin.filter(|bin| !bin.is_empty()) {
        return PathBuf::from(bin);
    }
    let name = if cfg!(windows) { "rly.exe" } else { "rly" };
    let sibling = current_exe.map(|exe| exe.with_file_name(name));
    let on_path = path_var
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name));
    sibling
        .into_iter()
        .chain(on_path)
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from("rly"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rly_core::{AdapterMode, AgentRole, ComputeProfile, EffortLevel};
    use tempfile::tempdir;

    use super::*;

    fn spawn_config(cli: &str, agent: &str) -> SpawnConfig {
        SpawnConfig {
            agent_id: agent.to_string(),
            workspace_id: "ws-auth".to_string(),
            workspace_path: PathBuf::from("/repo/.relay/workspaces/ws-auth"),
            role: AgentRole::Worker,
            compute: ComputeProfile {
                cli: cli.to_string(),
                model: "default".to_string(),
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
        }
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn claude_settings_wire_pre_and_post_edit_hooks() {
        let repo = tempdir().unwrap();
        let files =
            materialize_ephemeral_configs(repo.path(), &spawn_config("claude", "worker-auth"))
                .unwrap();
        let settings = read_json(&files.settings_path);
        for (event, hook) in [("PreToolUse", "pre-edit"), ("PostToolUse", "post-edit")] {
            let group = &settings["hooks"][event][0];
            assert_eq!(group["matcher"], CLAUDE_EDIT_MATCHER);
            let command = group["hooks"][0]["command"].as_str().unwrap();
            assert!(
                command.ends_with(&format!(
                    "rly hook {hook} --agent worker-auth --workspace ws-auth --format claude"
                )),
                "{command}"
            );
        }
        assert_eq!(settings["env"]["RLY_REPO_ROOT"], plain_path(repo.path()));
        assert_eq!(settings["env"]["RLY_AGENT_ID"], "worker-auth");
        assert!(!files.dir.join(".agents").exists());
    }

    #[test]
    fn agy_gets_hooks_json_and_settings_without_unknown_keys() {
        for cli in ["agy", "Antigravity"] {
            let repo = tempdir().unwrap();
            let files =
                materialize_ephemeral_configs(repo.path(), &spawn_config(cli, "worker-auth"))
                    .unwrap();
            // Any key agy does not know makes it exit before the session starts.
            assert_eq!(read_json(&files.settings_path), json!({}));

            let hooks = read_json(&files.dir.join(".agents").join("hooks.json"));
            let commands = |event: &str| -> Vec<String> {
                let group = &hooks["relay"][event][0];
                assert_eq!(group["matcher"], AGY_EDIT_MATCHER);
                group["hooks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|h| h["command"].as_str().unwrap().to_string())
                    .collect()
            };
            let args = "--agent worker-auth --workspace ws-auth --format agy";
            let pre = commands("PreToolUse");
            assert_eq!(pre.len(), 1);
            assert!(pre[0].contains("RLY_REPO_ROOT="), "{}", pre[0]);
            assert!(pre[0].ends_with(&format!("rly hook pre-edit {args}")));
            let post = commands("PostToolUse");
            assert!(post[0].ends_with(&format!("rly hook post-edit {args}")));
            assert!(post[1].ends_with(&format!("rly hook pre-edit {args}")));
        }
    }

    #[test]
    fn hook_commands_quote_hostile_ids() {
        let rly = Path::new("rly");
        let hostile = spawn_config("claude", "a'; rm -rf $HOME #");
        assert_eq!(
            hook_command(Shell::Posix, rly, "pre-edit", "claude", &hostile),
            r"rly hook pre-edit --agent 'a'\''; rm -rf $HOME #' --workspace ws-auth --format claude"
        );
        let ampersand = spawn_config("agy", "a & calc");
        assert_eq!(
            hook_command(Shell::Cmd, rly, "pre-edit", "agy", &ampersand),
            r#"rly hook pre-edit --agent "a & calc" --workspace ws-auth --format agy"#
        );
        // Unquotable for cmd.exe: dropped in favour of RLY_AGENT_ID.
        let breakout = spawn_config("agy", "a\" & calc & \"");
        assert_eq!(
            hook_command(Shell::Cmd, rly, "pre-edit", "agy", &breakout),
            "rly hook pre-edit --workspace ws-auth --format agy"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_program_paths_are_quoted_per_shell() {
        let spaced = Path::new(r"\\?\C:\My Tools\rly.exe");
        assert_eq!(render_program(Shell::Posix, spaced), "'C:/My Tools'/rly");
        assert_eq!(render_program(Shell::Cmd, spaced), r#""C:\My Tools"\rly"#);
        let plain = Path::new(r"C:\tools\rly.exe");
        assert_eq!(render_program(Shell::Posix, plain), "C:/tools/rly");
        assert_eq!(render_program(Shell::Cmd, plain), r"C:\tools\rly");
        assert_eq!(
            repo_root_prefix(Shell::Cmd, Path::new(r"\\?\C:\my repo")),
            r#"set "RLY_REPO_ROOT=C:\my repo"&& "#
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_program_paths_are_quoted() {
        let spaced = Path::new("/opt/my tools/rly");
        assert_eq!(render_program(Shell::Posix, spaced), "'/opt/my tools'/rly");
        assert_eq!(render_program(Shell::Posix, Path::new("/rly")), "/rly");
        assert_eq!(
            repo_root_prefix(Shell::Posix, Path::new("/my repo")),
            "RLY_REPO_ROOT='/my repo' "
        );
    }

    #[test]
    fn rly_binary_resolution_order() {
        let name = if cfg!(windows) { "rly.exe" } else { "rly" };
        let sibling_dir = tempdir().unwrap();
        let path_dir = tempdir().unwrap();
        let exe = sibling_dir.path().join("rlyd");
        let path_var = path_dir.path().as_os_str();
        let resolve =
            |bin: Option<&str>| resolve_rly_binary_from(bin.map(OsStr::new), Some(&exe), Some(path_var));

        assert_eq!(resolve(None), PathBuf::from("rly"));
        fs::write(path_dir.path().join(name), "").unwrap();
        assert_eq!(resolve(None), path_dir.path().join(name));
        fs::write(sibling_dir.path().join(name), "").unwrap();
        assert_eq!(resolve(Some("")), sibling_dir.path().join(name));
        assert_eq!(resolve(Some("/custom/rly")), PathBuf::from("/custom/rly"));
    }
}
