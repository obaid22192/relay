//! Ephemeral per-agent CLI configuration: MCP bridge plus `rly hook` wiring.
//!
//! Vendor differences (checked live against Claude Code 2.1.357 and `agy` 1.6.3):
//!
//! * **Claude Code** takes hooks, permissions and an `env` block from the `--settings` file, and MCP
//!   servers from `--mcp-config`. A hook with `args` is spawned directly; one without runs in `sh`,
//!   or on Windows in Git Bash, or in PowerShell when Git Bash is missing.
//! * **Antigravity** aborts at startup on unknown `--settings` keys (`unknown setting "hooks"`),
//!   and `hooks`, `mcpServers`, `env` and `relay` are all unknown. `AntigravityAdapter` therefore
//!   passes `--add-dir .relay/runtime/<agent>`, which makes `agy` load two things from there for
//!   this session only:
//!   * `.agents/hooks.json`. Hook commands run through `cmd /c` on Windows and `sh -c` elsewhere.
//!   * `.agents/plugins/relay/`, a plugin whose `mcp_config.json` starts the Relay MCP bridge. `agy`
//!     starts it outside its command sandbox, so it reaches `rlyd` on `127.0.0.1`.
//!
//! Whatever lies in that folder is loaded and run outside the sandbox, so it is emptied before
//! Relay writes it. Nothing in it has to outlive a session: every spawn and handoff writes all of
//! it anew.
//!
//! Headless sessions of both CLIs deny MCP tools without an allow rule, so `--settings` grants
//! Relay's own and nothing else. `agy` keeps the user's `deny` and `ask` rules then, but replaces
//! their `allow` rules, which are therefore repeated.
//!
//! The same file confines `agy` agents to their workspace (see `agy::is_confined`; checked live
//! against `agy` 1.6.3 on Windows 11). Its permission rules cannot say "outside the workspace",
//! because `deny` beats `allow` and the workspace is inside the repository, so confinement is made
//! of settings: `accept-edits` approves edits in the workspace only, the terminal sandbox holds
//! commands to it, and headless sessions refuse whatever would need approval. The user's
//! `command`, `write_file` and `unsandboxed` allow rules are not repeated then, as they would
//! open it again. One `command` rule with the exact verification command lets that command, and
//! nothing appended to it, run outside the sandbox (on Windows; elsewhere `agy` matches by
//! prefix).
//!
//! A confined agent could otherwise configure what runs outside its sandbox later, from its own
//! workspace: `agy` loads hooks, plugins and MCP servers from there, and so does a `claude` agent
//! that takes the workspace over (headless, it starts `.mcp.json` servers and settings hooks
//! without asking). `GUARDED_FOLDERS`, `.mcp.json` and the runtime folder are therefore
//! `deny write_file` targets. The terminal sandbox enforces such a rule only on what exists when a
//! command runs, and then also refuses to remove or rename it, so the missing ones are created
//! empty, `.mcp.json` as a folder too: Git does not see empty folders, and `claude` reads no
//! servers from one. Not guarded: a `.claude/skills` folder further down the workspace, which
//! `claude` loads once it works with files beside it.
//!
//! No agent may reach `rly_core::operator_dir`, where the daemon keeps the operator token. For
//! `agy`, `read_file` and `write_file` `deny` rules on it hold for the file tools and, in a
//! confined session, for the terminal sandbox too. Its default (checked against `agy` 1.6.4 on
//! Windows 11) already hides user files outside the workspace, but not the temporary folder, and
//! the user's `read_file` allow rules, which Relay repeats, would open both; `deny` beats them.
//! `claude` has no such sandbox here: its rules are best effort, see `claude_deny_rules`.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use rly_core::{runtime_dir, Result, SpawnConfig};
use serde_json::{json, Value};
use tracing::warn;

use super::agy::{is_confined, verification_command};

/// Claude Code tools that modify files.
const CLAUDE_EDIT_MATCHER: &str = "Edit|Write|MultiEdit|NotebookEdit";
/// Antigravity tools that modify files (current names first, then those of older releases).
const AGY_EDIT_MATCHER: &str =
    "write_file|edit_file|write_to_file|replace_file_content|multi_replace_file_content";
/// Directory name of the ephemeral Antigravity plugin, and name of the MCP server inside it.
const RELAY_PLUGIN: &str = "relay";
/// Permission rule for every tool of the `relay` MCP server.
const CLAUDE_RELAY_TOOLS: &str = "mcp__relay__*";
/// The same for `agy`, which names a plugin's server `<plugin>_<server>`.
const AGY_RELAY_TOOLS: &str = "mcp(relay_relay/*)";
/// The workspace folders executable configuration is read from: `agy`'s customization folders,
/// `.gemini`, whose `config.json` can name one more, and Claude Code's `.claude`.
pub(super) const GUARDED_FOLDERS: [&str; 6] = [
    ".agents", ".agent", "_agents", "_agent", ".gemini", ".claude",
];
/// Claude Code's project MCP servers, a file at the workspace root.
pub(super) const MCP_JSON: &str = ".mcp.json";
/// `agy` permission actions whose `allow` rules would let a confined agent out.
const AGY_ESCAPING_ACTIONS: [&str; 3] = ["command(", "write_file(", "unsandboxed("];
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
/// `.agents/` (hooks and the MCP plugin) under `<repo_root>/.relay/runtime/<agent_id>/` without
/// ever mutating global user config.
pub fn materialize_ephemeral_configs(
    repo_root: &Path,
    config: &SpawnConfig,
) -> Result<EphemeralConfigFiles> {
    materialize(repo_root, config, rly_core::operator_dir())
}

/// [`materialize_ephemeral_configs`], with the folder the operator token is kept in given.
fn materialize(
    repo_root: &Path,
    config: &SpawnConfig,
    operator_dir: Result<PathBuf>,
) -> Result<EphemeralConfigFiles> {
    let operator_dirs = guarded_operator_dirs(operator_dir);
    let safe_agent = sanitize_agent_segment(&config.agent_id);
    let dir = runtime_dir(repo_root).join(safe_agent);
    create_empty_dir(&dir)?;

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
        let agents_dir = dir.join(".agents");
        let plugin_dir = agents_dir.join("plugins").join(RELAY_PLUGIN);
        fs::create_dir_all(&plugin_dir)?;
        let shell = if cfg!(windows) {
            Shell::Cmd
        } else {
            Shell::Posix
        };
        let hooks = agy_hooks_json(shell, &rly, repo_root, config);
        fs::write(
            agents_dir.join("hooks.json"),
            serde_json::to_string_pretty(&hooks)?,
        )?;
        let manifest = json!({ "name": RELAY_PLUGIN, "version": env!("CARGO_PKG_VERSION") });
        fs::write(
            plugin_dir.join("plugin.json"),
            serde_json::to_string_pretty(&manifest)?,
        )?;
        fs::write(
            plugin_dir.join("mcp_config.json"),
            serde_json::to_string_pretty(&mcp_json)?,
        )?;
        let confinement = if is_confined(&config.env) {
            Some(AgyConfinement {
                verification_command: verification_command(repo_root),
                read_only: protect_config_paths(&dir, &config.workspace_path)?,
            })
        } else {
            None
        };
        agy_settings_json(
            read_agy_user_settings().as_deref(),
            confinement.as_ref(),
            &operator_dirs,
        )
    } else {
        claude_settings_json(&rly, repo_root, config, &operator_dirs)
    };

    fs::write(&mcp_config_path, serde_json::to_string_pretty(&mcp_json)?)?;
    fs::write(
        &settings_path,
        serde_json::to_string_pretty(&settings_json)?,
    )?;

    Ok(EphemeralConfigFiles {
        dir,
        mcp_config_path,
        settings_path,
    })
}

/// Make `dir` an empty directory, dropping whatever an earlier session left in it. Links are
/// removed, never followed.
fn create_empty_dir(dir: &Path) -> Result<()> {
    if fs::symlink_metadata(dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
        remove_link(dir)?;
    }
    fs::create_dir_all(dir)?;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let kind = fs::symlink_metadata(&path)?.file_type();
        if kind.is_symlink() {
            remove_link(&path)?;
        } else if kind.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// A link to a directory needs `remove_dir` on Windows, any other one `remove_file`.
fn remove_link(path: &Path) -> std::io::Result<()> {
    fs::remove_dir(path).or_else(|_| fs::remove_file(path))
}

/// What a confined agent may not write: its runtime folder, and the places in its workspace that
/// configuration is loaded from, created here as empty folders when missing.
fn protect_config_paths(runtime: &Path, workspace: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = vec![runtime.to_path_buf()];
    for name in GUARDED_FOLDERS.into_iter().chain([MCP_JSON]) {
        let path = workspace.join(name);
        // A project's own `.mcp.json` stays as it is; the rule covers it.
        if workspace.is_dir() && !path.exists() {
            fs::create_dir(&path)?;
        }
        paths.push(path);
    }
    Ok(paths)
}

/// The names an agent could reach the operator folder by, which its rules have to cover. Empty
/// when there is no such folder to name; the agent starts anyway.
fn guarded_operator_dirs(resolved: Result<PathBuf>) -> Vec<PathBuf> {
    let dir = match resolved.and_then(|dir| Ok(std::path::absolute(dir)?)) {
        Ok(dir) => dir,
        Err(err) => {
            warn!(%err, "the operator token folder is unknown; the agent starts without a rule for it");
            return Vec::new();
        }
    };
    // `agy`'s sandbox enforces a rule only on what exists, and a daemon may write here later.
    if let Err(err) = create_private_dir(&dir) {
        warn!(%err, dir = %dir.display(), "cannot create the operator token folder");
    }
    let real = fs::canonicalize(&dir)
        .ok()
        .map(|real| PathBuf::from(plain_path(&real)))
        .filter(|real| *real != dir);
    std::iter::once(dir).chain(real).collect()
}

/// Create `dir` when it is missing, for the user only, as the daemon does.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn is_antigravity(cli: &str) -> bool {
    matches!(
        cli.trim().to_ascii_lowercase().as_str(),
        "agy" | "antigravity"
    )
}

/// The user's own `agy` settings, only ever read.
fn read_agy_user_settings() -> Option<String> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    let path = Path::new(&home).join(".gemini/antigravity-cli/settings.json");
    fs::read_to_string(path).ok()
}

/// How the session settings keep an `agy` agent in its workspace.
struct AgyConfinement {
    /// The one command it may run outside the terminal sandbox.
    verification_command: Option<String>,
    /// Paths it may not write, so it cannot configure what a later session runs.
    read_only: Vec<PathBuf>,
}

/// Session settings allowing Relay's MCP tools on top of the user's `allow` rules, keeping the
/// agent out of `operator_dirs`, and confining it when `confinement` is given.
fn agy_settings_json(
    user_settings: Option<&str>,
    confinement: Option<&AgyConfinement>,
    operator_dirs: &[PathBuf],
) -> Value {
    let user = user_settings.and_then(|text| {
        serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
            .map_err(|err| {
                warn!(
                    %err,
                    "agy settings.json is unreadable; its rules are not repeated for Relay agents"
                )
            })
            .ok()
    });
    let users_rules = |list: &str| -> Vec<Value> {
        user.as_ref()
            .and_then(|user| user["permissions"][list].as_array())
            .cloned()
            .unwrap_or_default()
    };

    let mut allow = vec![json!(AGY_RELAY_TOOLS)];
    if let Some(command) = confinement.and_then(|c| c.verification_command.as_ref()) {
        allow.push(json!(format!("command({command})")));
    }
    let kept = |rule: &Value| {
        confinement.is_none()
            || !rule.as_str().is_some_and(|rule| {
                AGY_ESCAPING_ACTIONS
                    .iter()
                    .any(|action| rule.trim_start().starts_with(action))
            })
    };
    allow.extend(users_rules("allow").into_iter().filter(|rule| kept(rule)));

    let mut settings = json!({ "permissions": { "allow": allow } });
    let rule = |action: &str, path: &Path| json!(format!("{action}({})", rule_path(path)));
    let mut deny: Vec<Value> = confinement
        .iter()
        .flat_map(|confinement| &confinement.read_only)
        .map(|path| rule("write_file", path))
        .collect();
    for dir in operator_dirs {
        deny.extend([rule("read_file", dir), rule("write_file", dir)]);
    }
    if !deny.is_empty() {
        // The user's `deny` rules are repeated in case the session's list replaces theirs.
        deny.extend(users_rules("deny"));
        settings["permissions"]["deny"] = json!(deny);
    }
    if confinement.is_some() {
        settings["agentMode"] = json!("accept-edits");
        settings["allowNonWorkspaceAccess"] = json!(false);
        settings["enableTerminalSandbox"] = json!(true);
        settings["toolPermission"] = json!("proceed-in-sandbox");
    }
    settings
}

/// A path as `agy`'s file rules take it, with forward slashes.
fn rule_path(path: &Path) -> String {
    let path = plain_path(path);
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path
    }
}

/// Claude Code `deny` rules for the operator folder. Best effort, as `claude` is not sandboxed:
///
/// * `Read` and `Edit` rules cover its file tools and the file commands it recognizes in Bash
///   (`cat`, `head`, redirects and the like).
/// * The `Bash` and `PowerShell` rules refuse a command line that names the folder's last two
///   parts (`relay/operator` by default), however it spells what is in front of them.
///
/// A program that opens the file itself (`python`, a build script), or a command line that puts
/// the path together at run time, gets past both.
fn claude_deny_rules(operator_dirs: &[PathBuf]) -> Vec<String> {
    let mut rules = Vec::new();
    for dir in operator_dirs {
        // `//` starts an absolute path; a Windows drive is written `//c/...`.
        let path = rule_path(dir);
        let absolute = match path.split_once(':') {
            Some((drive, rest)) if cfg!(windows) && drive.len() == 1 => {
                format!("{}{rest}", drive.to_ascii_lowercase())
            }
            _ => path.trim_start_matches('/').to_string(),
        };
        let absolute = absolute.trim_end_matches('/');
        rules.extend(["Read", "Edit"].map(|tool| format!("{tool}(//{absolute}/**)")));

        let names: Vec<_> = dir
            .components()
            .filter_map(|part| match part {
                std::path::Component::Normal(name) => Some(name.to_string_lossy()),
                _ => None,
            })
            .collect();
        // A single name, like `tmp`, would refuse far too much.
        let [.., parent, name] = names.as_slice() else {
            continue;
        };
        let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
        for tool in ["Bash", "PowerShell"] {
            for separator in separators {
                rules.push(format!("{tool}(*{parent}{separator}{name}*)"));
            }
        }
    }
    // The two names of one folder share their last parts.
    let mut seen = std::collections::HashSet::new();
    rules.retain(|rule| seen.insert(rule.clone()));
    rules
}

fn claude_settings_json(
    rly: &Path,
    repo_root: &Path,
    config: &SpawnConfig,
    operator_dirs: &[PathBuf],
) -> Value {
    let hook = |event: &str| {
        json!([{
            "matcher": CLAUDE_EDIT_MATCHER,
            "hooks": [claude_hook(rly, event, config)]
        }])
    };
    let mut settings = json!({
        "env": {
            "RLY_REPO_ROOT": plain_path(repo_root),
            "RLY_AGENT_ID": config.agent_id,
            "RLY_WORKSPACE_ID": config.workspace_id,
        },
        "permissions": { "allow": [CLAUDE_RELAY_TOOLS] },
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
    });
    let deny = claude_deny_rules(operator_dirs);
    if !deny.is_empty() {
        settings["permissions"]["deny"] = json!(deny);
    }
    settings
}

/// One Claude Code hook. Unquoted words mean the same to `sh`, Git Bash and PowerShell; no quoting
/// does, so anything else is passed as an argument vector and never sees a shell.
fn claude_hook(rly: &Path, event: &str, config: &SpawnConfig) -> Value {
    let args = [
        "hook",
        event,
        "--agent",
        &config.agent_id,
        "--workspace",
        &config.workspace_id,
        "--format",
        "claude",
    ];
    let program = shell_program(Shell::Posix, rly);
    let words = || std::iter::once(program.as_str()).chain(args);
    if words().all(|word| Shell::Posix.is_plain(word)) {
        return json!({
            "type": "command",
            "command": words().collect::<Vec<_>>().join(" "),
            "timeout": HOOK_TIMEOUT_SECS,
        });
    }
    json!({
        "type": "command",
        "command": plain_path(rly),
        "args": args,
        "timeout": HOOK_TIMEOUT_SECS,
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
    /// Whether `arg` needs no quoting.
    fn is_plain(self, arg: &str) -> bool {
        !arg.is_empty()
            && arg.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || "_-./:".contains(c)
                    || (self == Shell::Cmd && c == '\\')
            })
    }

    /// Quote one argument, leaving plain words bare. `None` when it cannot be passed safely.
    fn quote(self, arg: &str) -> Option<String> {
        if self.is_plain(arg) {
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
        Shell::Posix => format!("RLY_REPO_ROOT={} ", shell.quote(&root).unwrap_or_default()),
    }
}

/// The `rly` program in `shell`'s path style, without the `.exe` suffix that every shell adds
/// by itself.
fn shell_program(shell: Shell, rly: &Path) -> String {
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
    path
}

/// Render the `rly` program for `shell`, quoting only its directory (`'/my tools'/rly`).
fn render_program(shell: Shell, rly: &Path) -> String {
    let path = shell_program(shell, rly);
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

    use rly_core::{
        AdapterMode, AgentRole, ComputeProfile, EffortLevel, GitCliPlumbing, GitPlumbing,
    };
    use tempfile::tempdir;

    use super::super::agy::agy_system_prompt;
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
        let files = materialize(
            repo.path(),
            &spawn_config("claude", "worker-auth"),
            Err(rly_core::RlyError::Auth("no operator folder".to_string())),
        )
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
        assert_eq!(
            settings["permissions"],
            json!({ "allow": ["mcp__relay__*"] })
        );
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
            let settings = read_json(&files.settings_path);
            let mut keys: Vec<_> = settings.as_object().unwrap().keys().collect();
            keys.sort();
            assert_eq!(
                keys,
                [
                    "agentMode",
                    "allowNonWorkspaceAccess",
                    "enableTerminalSandbox",
                    "permissions",
                    "toolPermission"
                ]
            );
            assert_eq!(settings["permissions"]["allow"][0], AGY_RELAY_TOOLS);

            let plugin = files.dir.join(".agents").join("plugins").join("relay");
            assert_eq!(read_json(&plugin.join("plugin.json"))["name"], "relay");
            assert_eq!(
                read_json(&plugin.join("mcp_config.json")),
                read_json(&files.mcp_config_path)
            );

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
    fn agy_session_rules_keep_the_users_allow_rules() {
        let allow =
            |user: Option<&str>| agy_settings_json(user, None, &[])["permissions"]["allow"].clone();
        assert_eq!(allow(None), json!([AGY_RELAY_TOOLS]));
        // With a BOM, as Windows editors write it. `deny` survives in agy itself.
        let user = "\u{feff}{\"model\":\"x\",\"permissions\":{\"allow\":[\"command(ls)\"],\"deny\":[\"command(rm)\"]}}";
        assert_eq!(allow(Some(user)), json!([AGY_RELAY_TOOLS, "command(ls)"]));
        assert_eq!(allow(Some("{ // comment")), json!([AGY_RELAY_TOOLS]));
    }

    #[test]
    fn confined_agy_settings_drop_the_allow_rules_that_would_open_the_sandbox() {
        let user = r#"{"permissions":{"allow":["command(*)","write_file(*)"," unsandboxed(*)","read_url(docs.rs)"],
            "deny":["command(rm)"]},
            "toolPermission":"always-proceed","allowNonWorkspaceAccess":true}"#;
        let confinement = AgyConfinement {
            verification_command: Some("cargo check".to_string()),
            read_only: vec![PathBuf::from("/repo/.relay/runtime/w1")],
        };
        assert_eq!(
            agy_settings_json(Some(user), Some(&confinement), &[]),
            json!({
                "agentMode": "accept-edits",
                "allowNonWorkspaceAccess": false,
                "enableTerminalSandbox": true,
                "toolPermission": "proceed-in-sandbox",
                "permissions": {
                    "allow": [AGY_RELAY_TOOLS, "command(cargo check)", "read_url(docs.rs)"],
                    "deny": ["write_file(/repo/.relay/runtime/w1)", "command(rm)"],
                },
            })
        );
    }

    #[test]
    fn agy_confinement_reads_the_verification_command_and_can_be_turned_off() {
        let repo = tempdir().unwrap();
        fs::write(
            repo.path().join("relay.toml"),
            "[verification]\ncommand = \"make check\"\n",
        )
        .unwrap();
        let settings = |config: &SpawnConfig| {
            let files = materialize_ephemeral_configs(repo.path(), config).unwrap();
            read_json(&files.settings_path)
        };

        let mut config = spawn_config("agy", "worker-auth");
        assert!(settings(&config)["permissions"]["allow"]
            .as_array()
            .unwrap()
            .contains(&json!("command(make check)")));

        config
            .env
            .insert("RLY_AGY_CONFINE".to_string(), "off".to_string());
        let unconfined = settings(&config);
        assert_eq!(unconfined.as_object().unwrap().len(), 1, "{unconfined}");
        assert!(!unconfined.to_string().contains("make check"));
    }

    #[test]
    fn whatever_was_planted_in_the_runtime_folder_is_gone_at_the_next_spawn() {
        let repo = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("kept.txt"), "x").unwrap();
        for cli in ["agy", "claude"] {
            let config = spawn_config(cli, cli);
            let dir = materialize_ephemeral_configs(repo.path(), &config)
                .unwrap()
                .dir;
            let plugin = dir.join(".agents").join("plugins").join("planted");
            fs::create_dir_all(&plugin).unwrap();
            fs::write(plugin.join("mcp_config.json"), "{}").unwrap();
            fs::write(dir.join(".agents").join("plugins.json"), "{}").unwrap();
            fs::write(dir.join("planted.json"), "{}").unwrap();
            link_dir(outside.path(), &dir.join("link"));

            materialize_ephemeral_configs(repo.path(), &config).unwrap();

            assert!(!plugin.exists());
            assert!(!dir.join(".agents").join("plugins.json").exists());
            assert!(!dir.join("planted.json").exists());
            assert!(!dir.join("link").exists());
            assert!(dir.join("settings.json").is_file());
            assert!(outside.path().join("kept.txt").is_file(), "followed a link");
        }
    }

    /// A junction on Windows (no privilege needed), a symlink elsewhere.
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap()
            .status
            .success());
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn confined_agy_cannot_write_where_a_later_session_loads_configuration_from() {
        let repo = tempdir().unwrap();
        let workspace = repo.path().join(".relay").join("workspaces").join("w1");
        fs::create_dir_all(workspace.join(".agents").join("skills")).unwrap();
        let mut config = spawn_config("agy", "w1");
        config.workspace_path = workspace.clone();

        let files = materialize_ephemeral_configs(repo.path(), &config).unwrap();

        let expected: Vec<Value> = std::iter::once(files.dir.clone())
            .chain(
                GUARDED_FOLDERS
                    .iter()
                    .chain([&MCP_JSON])
                    .map(|name| workspace.join(name)),
            )
            .map(|path| json!(format!("write_file({})", rule_path(&path))))
            .collect();
        let deny = read_json(&files.settings_path)["permissions"]["deny"].clone();
        // The user's own `deny` rules follow Relay's.
        assert_eq!(deny.as_array().unwrap()[..expected.len()], expected[..]);
        for name in GUARDED_FOLDERS.into_iter().chain([MCP_JSON]) {
            assert!(workspace.join(name).is_dir(), "{name} is missing");
        }
        let note = agy_system_prompt(repo.path(), &config).unwrap();
        for name in GUARDED_FOLDERS.into_iter().chain([MCP_JSON]) {
            assert!(note.contains(&format!("`{name}`")), "{name}: {note}");
        }
        // What the project keeps there stays.
        assert!(workspace.join(".agents").join("skills").is_dir());

        config
            .env
            .insert("RLY_AGY_CONFINE".to_string(), "off".to_string());
        let files = materialize_ephemeral_configs(repo.path(), &config).unwrap();
        let settings = read_json(&files.settings_path);
        let unconfined = settings["permissions"]["deny"].to_string();
        assert!(!unconfined.contains("/w1/"), "{unconfined}");
    }

    #[test]
    fn agy_sessions_are_denied_the_operator_folder() {
        let repo = tempdir().unwrap();
        let home = tempdir().unwrap();
        // Not there yet: the sandbox enforces a rule only on what exists.
        let operator = home.path().join("relay").join("operator");
        for confine in ["on", "off"] {
            let mut config = spawn_config("agy", "w1");
            config
                .env
                .insert("RLY_AGY_CONFINE".to_string(), confine.to_string());
            let files = materialize(repo.path(), &config, Ok(operator.clone())).unwrap();
            assert!(operator.is_dir());
            let deny = read_json(&files.settings_path)["permissions"]["deny"].clone();
            for action in ["read_file", "write_file"] {
                let rule = json!(format!("{action}({})", rule_path(&operator)));
                assert!(
                    deny.as_array().unwrap().contains(&rule),
                    "{confine} {rule}: {deny}"
                );
            }
            // The agent token next to the repository stays readable for hooks and MCP.
            let daemon = rule_path(&rly_core::daemon_lock_path(repo.path()));
            assert!(!deny.to_string().contains(&daemon), "{deny}");
        }
    }

    #[test]
    fn the_users_allow_rules_cannot_open_the_operator_folder() {
        let user = r#"{"permissions":{"allow":["read_file(*)"],"deny":["command(rm)"]}}"#;
        let dir = PathBuf::from("/state/relay/operator");
        let settings = agy_settings_json(Some(user), None, &[dir]);
        assert_eq!(
            settings,
            json!({ "permissions": {
                "allow": [AGY_RELAY_TOOLS, "read_file(*)"],
                "deny": [
                    "read_file(/state/relay/operator)",
                    "write_file(/state/relay/operator)",
                    "command(rm)",
                ],
            } })
        );
    }

    #[test]
    fn claude_sessions_are_denied_the_operator_folder() {
        let (dir, path, commands): (_, _, &[&str]) = if cfg!(windows) {
            (
                r"C:\Users\op\AppData\Local\relay\operator",
                "//c/Users/op/AppData/Local/relay/operator/**",
                &["*relay/operator*", r"*relay\operator*"],
            )
        } else {
            (
                "/home/op/.local/state/relay/operator",
                "//home/op/.local/state/relay/operator/**",
                &["*relay/operator*"],
            )
        };
        let mut expected = vec![format!("Read({path})"), format!("Edit({path})")];
        for tool in ["Bash", "PowerShell"] {
            expected.extend(commands.iter().map(|command| format!("{tool}({command})")));
        }
        // The same folder under a second name adds no second copy of the command rules.
        let dirs = [PathBuf::from(dir), PathBuf::from(dir)];
        assert_eq!(claude_deny_rules(&dirs), expected);

        // One name alone would refuse every command that mentions it.
        let shallow = if cfg!(windows) { r"C:\op" } else { "/op" };
        assert_eq!(claude_deny_rules(&[PathBuf::from(shallow)]).len(), 2);

        let repo = tempdir().unwrap();
        let home = tempdir().unwrap();
        let operator = home.path().join("relay").join("operator");
        let config = spawn_config("claude", "worker-auth");
        let files = materialize(repo.path(), &config, Ok(operator.clone())).unwrap();
        assert_eq!(
            read_json(&files.settings_path)["permissions"],
            json!({
                "allow": [CLAUDE_RELAY_TOOLS],
                "deny": claude_deny_rules(&guarded_operator_dirs(Ok(operator))),
            })
        );
    }

    #[test]
    fn nothing_from_the_operator_folder_reaches_an_agent() {
        let repo = tempdir().unwrap();
        let home = tempdir().unwrap();
        let operator = home.path().join("relay").join("operator");
        fs::create_dir_all(&operator).unwrap();
        let secret = "operator-token-7f3a9c";
        fs::write(
            operator.join("rlyd-1-1.json"),
            format!(r#"{{"token":"{secret}"}}"#),
        )
        .unwrap();
        for cli in ["claude", "agy"] {
            let mut config = spawn_config(cli, cli);
            let files = materialize(repo.path(), &config, Ok(operator.clone())).unwrap();
            config.settings_path = Some(files.settings_path.clone());
            config.mcp_config_path = Some(files.mcp_config_path.clone());
            let command = crate::adapter_for_cli(cli).build_command(&config).unwrap();
            assert!(!format!("{command:?}").contains(secret), "{command:?}");
            for path in files_under(&files.dir) {
                let text = fs::read_to_string(&path).unwrap();
                assert!(!text.contains(secret), "{}: {text}", path.display());
            }
        }
    }

    fn files_under(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .flat_map(|path| {
                if path.is_dir() {
                    files_under(&path)
                } else {
                    vec![path]
                }
            })
            .collect()
    }

    #[test]
    fn a_projects_mcp_json_is_left_alone_and_a_rewind_replaces_the_placeholder() {
        let repo = tempdir().unwrap();
        let root = repo.path();
        let git_in = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .unwrap();
            assert!(status.success(), "{args:?}");
        };
        git_in(&["init", "-q"]);
        let git = GitCliPlumbing::new(root).unwrap();
        let workspace = root.join(".relay").join("workspaces").join("w1");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join(MCP_JSON), "{}").unwrap();
        let with_file = git.checkpoint_tree("w1", &workspace, "S1").unwrap();
        fs::remove_file(workspace.join(MCP_JSON)).unwrap();
        fs::write(workspace.join("a.txt"), "a").unwrap();
        let without = git.checkpoint_tree("w1", &workspace, "S2").unwrap();

        let mut config = spawn_config("agy", "w1");
        config.workspace_path = workspace.clone();
        materialize_ephemeral_configs(root, &config).unwrap();
        assert!(workspace.join(MCP_JSON).is_dir());
        // Empty folders are no part of the work.
        let checkpoint = git.checkpoint_tree("w1", &workspace, "S3").unwrap();
        assert_eq!(checkpoint, without);

        git.rewind_tree("w1", &workspace, &with_file).unwrap();
        assert_eq!(fs::read_to_string(workspace.join(MCP_JSON)).unwrap(), "{}");
        materialize_ephemeral_configs(root, &config).unwrap();
        assert_eq!(fs::read_to_string(workspace.join(MCP_JSON)).unwrap(), "{}");
    }

    #[test]
    fn no_command_rule_for_a_verification_command_it_cannot_name_literally() {
        let repo = tempdir().unwrap();
        let rules = |command: &str| {
            let toml = format!("[verification]\ncommand = '{command}'\n");
            fs::write(repo.path().join("relay.toml"), toml).unwrap();
            let config = spawn_config("agy", "worker-auth");
            let files = materialize_ephemeral_configs(repo.path(), &config).unwrap();
            read_json(&files.settings_path)["permissions"]["allow"].to_string()
        };
        assert!(rules("pytest -q tests/unit").contains("command(pytest -q tests/unit)"));
        for command in [
            "pytest tests/*",
            "pytest tests/test_?.py",
            "node -e run()",
            "npm run build && npm test",
            "cargo test | tee log",
            "cargo test; echo done",
            "make $TARGETS",
            "regex:cargo .*",
        ] {
            let allow = rules(command);
            assert!(!allow.contains("command("), "{command}: {allow}");
        }
    }

    #[test]
    fn claude_hooks_use_a_shell_only_for_plain_words() {
        let plain = spawn_config("claude", "worker-auth");
        let hook = claude_hook(Path::new("/opt/rly"), "pre-edit", &plain);
        assert_eq!(
            hook["command"],
            "/opt/rly hook pre-edit --agent worker-auth --workspace ws-auth --format claude"
        );
        assert!(hook.get("args").is_none());

        let hostile = "a'; rm -rf $HOME #";
        for (rly, agent) in [("/my tools/rly", "worker-auth"), ("/opt/rly", hostile)] {
            let hook = claude_hook(Path::new(rly), "post-edit", &spawn_config("claude", agent));
            assert_eq!(hook["command"], rly);
            assert_eq!(
                hook["args"],
                json!([
                    "hook",
                    "post-edit",
                    "--agent",
                    agent,
                    "--workspace",
                    "ws-auth",
                    "--format",
                    "claude"
                ])
            );
        }
    }

    /// Runs the hook the way Claude Code does on a Windows machine without Git Bash.
    #[cfg(windows)]
    #[test]
    fn claude_hooks_run_without_git_bash() {
        use std::process::Command;

        let root = tempdir().unwrap();
        for dir in ["plain", "with space"] {
            let dir = root.path().join(dir);
            fs::create_dir_all(&dir).unwrap();
            let rly = dir.join("rly.cmd");
            fs::write(&rly, "@echo %*\r\n").unwrap();
            let hook = claude_hook(&rly, "pre-edit", &spawn_config("claude", "worker-auth"));
            let command = hook["command"].as_str().unwrap();
            let output = match hook["args"].as_array() {
                Some(args) => Command::new(command)
                    .args(args.iter().map(|arg| arg.as_str().unwrap()))
                    .output(),
                None => Command::new("powershell")
                    .args(["-NoProfile", "-NonInteractive", "-Command", command])
                    .output(),
            }
            .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                "hook pre-edit --agent worker-auth --workspace ws-auth --format claude",
                "{hook}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn hook_commands_quote_hostile_ids() {
        let rly = Path::new("rly");
        let hostile = spawn_config("agy", "a'; rm -rf $HOME #");
        assert_eq!(
            hook_command(Shell::Posix, rly, "pre-edit", "agy", &hostile),
            r"rly hook pre-edit --agent 'a'\''; rm -rf $HOME #' --workspace ws-auth --format agy"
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
        let resolve = |bin: Option<&str>| {
            resolve_rly_binary_from(bin.map(OsStr::new), Some(&exe), Some(path_var))
        };

        assert_eq!(resolve(None), PathBuf::from("rly"));
        fs::write(path_dir.path().join(name), "").unwrap();
        assert_eq!(resolve(None), path_dir.path().join(name));
        fs::write(sibling_dir.path().join(name), "").unwrap();
        assert_eq!(resolve(Some("")), sibling_dir.path().join(name));
        assert_eq!(resolve(Some("/custom/rly")), PathBuf::from("/custom/rly"));
    }
}
