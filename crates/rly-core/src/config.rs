use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Result, RlyError};
use crate::git::ensure_git_info_excludes;
use crate::traits::{
    DAEMON_LOCK_FILE, DAEMON_LOG_FILE, INDEXES_SUBDIR, RELAY_CONFIG_FILE, RELAY_DB_FILE, RELAY_DIR,
    RUNTIME_SUBDIR, SHADOW_SUBDIR, TEAMS_SUBDIR, WORKSPACES_SUBDIR,
};
use crate::types::{RelayConfig, TeamBlueprint};
use crate::workspace::to_fs_path;

pub fn relay_dir(repo_root: &Path) -> PathBuf {
    repo_root.join(RELAY_DIR)
}

pub fn relay_db_path(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(RELAY_DB_FILE)
}

pub fn workspaces_dir(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(WORKSPACES_SUBDIR)
}

pub fn shadow_dir(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(SHADOW_SUBDIR)
}

pub fn daemon_lock_path(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(DAEMON_LOCK_FILE)
}

/// Where a `rlyd` that `rly up` starts in the background writes its log. A daemon in the
/// foreground (`rlyd`, `rly daemon serve`, `rly up --foreground`) writes to its terminal.
pub fn daemon_log_path(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(DAEMON_LOG_FILE)
}

/// Whether a repository-relative path (forward or back slashes) is configuration that Relay
/// itself reads: `relay.toml`, or a file in `.relay/teams/`. `.relay` and `.relay/teams`
/// themselves count too: as a single tree entry they are a symlink or a submodule, which would
/// move the blueprints somewhere else. So does a first segment that looks like a Windows short
/// name of either (`RELAY~1.TOM`). An agent that changes one changes
/// what the next `rlyd` runs, so promote treats them specially (`PromoteRequest`).
pub fn is_relay_config_path(rel_path: &str) -> bool {
    let normalized = rel_path.replace('\\', "/");
    let normalized = normalized.trim_start_matches("./");
    let teams_prefix = format!("{RELAY_DIR}/{TEAMS_SUBDIR}/");
    let lower = normalized.to_ascii_lowercase();
    let lower = lower.trim_end_matches('/');
    // Windows short names: `RELAY~1.TOM` is `relay.toml`, `RELAY~1` can be `.relay`.
    let first_segment = lower.split('/').next().unwrap_or_default();
    if first_segment.trim_start_matches('.').starts_with("relay~") {
        return true;
    }
    lower == RELAY_CONFIG_FILE
        || lower == RELAY_DIR
        || lower == teams_prefix.trim_end_matches('/')
        || lower.starts_with(&teams_prefix)
}

pub fn runtime_dir(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(RUNTIME_SUBDIR)
}

fn indexes_dir(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(INDEXES_SUBDIR)
}

pub fn teams_dir(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(TEAMS_SUBDIR)
}

pub fn find_repo_root(start: &Path) -> Result<PathBuf> {
    let abs_start = if start.is_absolute() {
        start.to_path_buf()
    } else {
        std::env::current_dir()?.join(start)
    };

    let initial_dir = if to_fs_path(&abs_start).is_file() {
        abs_start
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(abs_start.clone())
    } else {
        abs_start.clone()
    };

    for ancestor in initial_dir.ancestors() {
        let dot_git = ancestor.join(".git");
        if to_fs_path(&dot_git).exists() {
            return Ok(ancestor.to_path_buf());
        }
    }

    Err(RlyError::NotAGitRepo(start.to_path_buf()))
}

pub fn ensure_relay_dirs(repo_root: &Path) -> Result<()> {
    for dir in [
        relay_dir(repo_root),
        workspaces_dir(repo_root),
        shadow_dir(repo_root),
        indexes_dir(repo_root),
        teams_dir(repo_root),
    ] {
        fs::create_dir_all(to_fs_path(&dir))?;
    }

    if let Some(git_dir) = resolve_git_dir(repo_root) {
        ensure_git_info_excludes(&git_dir)?;
    }
    Ok(())
}

pub fn load_config(repo_root: &Path) -> Result<RelayConfig> {
    let config_path = repo_root.join(RELAY_CONFIG_FILE);
    let fs_path = to_fs_path(&config_path);
    if !fs_path.exists() {
        return Ok(RelayConfig::default());
    }

    let raw = fs::read_to_string(&fs_path)?;
    let config: RelayConfig = toml::from_str(&raw)?;
    if config.verification.max_parallel_verifiers == 0 {
        return Err(RlyError::Config(
            "verification.max_parallel_verifiers must be >= 1".to_string(),
        ));
    }
    Ok(config)
}

/// The comment at the top of a new `relay.toml`: what the settings below do not say themselves.
const CONFIG_FILE_NOTES: &str = "\
# Relay configuration (relay.toml)
#
# [verification] command: the Shadow Gate runs it in a shell and waits for that shell. Whatever
# the command leaves running is stopped when the shell exits, so a command that needs
# background work must wait for it itself.
#
# [verification] timeout_secs: after the timeout Relay stops the command's processes and reads
# the rest of its output, so a run can take a few seconds longer than this.
";

pub fn write_default_config(repo_root: &Path, config: &RelayConfig) -> Result<PathBuf> {
    let config_path = repo_root.join(RELAY_CONFIG_FILE);
    let fs_path = to_fs_path(&config_path);
    if fs_path.exists() {
        return Ok(config_path);
    }

    if let Some(parent) = config_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(to_fs_path(parent))?;
        }
    }

    let rendered = toml::to_string_pretty(config)?;
    let body = format!("{CONFIG_FILE_NOTES}\n{rendered}");
    fs::write(&fs_path, body)?;
    Ok(config_path)
}

pub fn load_team_blueprint(repo_root: &Path, name: &str) -> Result<TeamBlueprint> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(RlyError::InvalidArgument(
            "team blueprint name cannot be empty".to_string(),
        ));
    }

    let mut search_dirs = vec![teams_dir(repo_root)];
    if let Some(user_dir) = user_teams_dir() {
        search_dirs.push(user_dir);
    }

    for dir in search_dirs {
        if let Some(blueprint) = find_blueprint_in_dir(&dir, trimmed)? {
            return Ok(blueprint);
        }
    }

    Err(RlyError::Config(format!(
        "team blueprint `{trimmed}` not found in {}",
        teams_dir(repo_root).display()
    )))
}

fn parse_team_blueprint(raw: &str) -> Result<TeamBlueprint> {
    let mut val: toml::Value = toml::from_str(raw)?;
    if let Some(agents) = val.get_mut("agents").and_then(toml::Value::as_array_mut) {
        for agent in agents {
            if let Some(effort) = agent.get_mut("default_effort") {
                if let Some(s) = effort.as_str() {
                    if s.eq_ignore_ascii_case("xhigh") {
                        *effort = toml::Value::String("x_high".to_string());
                    }
                }
            }
        }
    }
    let bp: TeamBlueprint = val.try_into()?;
    Ok(bp)
}

pub fn save_team_blueprint(
    repo_root: &Path,
    filename_stem: &str,
    blueprint: &TeamBlueprint,
) -> Result<PathBuf> {
    let stem = filename_stem.trim();
    if stem.is_empty() || stem.contains('/') || stem.contains('\\') || stem.contains("..") {
        return Err(RlyError::InvalidArgument(format!(
            "invalid team blueprint name `{filename_stem}`"
        )));
    }
    let dir = teams_dir(repo_root);
    fs::create_dir_all(to_fs_path(&dir))?;
    let file_name = if stem.to_ascii_lowercase().ends_with(".toml") {
        stem.to_string()
    } else {
        format!("{stem}.toml")
    };
    let path = dir.join(file_name);
    let rendered = toml::to_string_pretty(blueprint)?;
    fs::write(to_fs_path(&path), rendered)?;
    Ok(path)
}

pub fn list_team_blueprints(repo_root: &Path) -> Result<Vec<TeamBlueprint>> {
    let dir = teams_dir(repo_root);
    let fs_dir = to_fs_path(&dir);
    if !fs_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut files: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(&fs_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("toml"))
                .unwrap_or(false)
        {
            files.push(path);
        }
    }

    files.sort();

    let mut blueprints = Vec::with_capacity(files.len());
    for file in files {
        let raw = fs::read_to_string(&file)?;
        let bp = parse_team_blueprint(&raw)?;
        blueprints.push(bp);
    }
    Ok(blueprints)
}

fn find_blueprint_in_dir(dir: &Path, name: &str) -> Result<Option<TeamBlueprint>> {
    let fs_dir = to_fs_path(dir);
    if !fs_dir.is_dir() {
        return Ok(None);
    }

    // Direct filename match (only if name contains no path separators or traversal).
    if !name.contains('/') && !name.contains('\\') && !name.contains("..") {
        let filename = if name.to_ascii_lowercase().ends_with(".toml") {
            name.to_string()
        } else {
            format!("{name}.toml")
        };
        let candidate = dir.join(&filename);
        let fs_candidate = to_fs_path(&candidate);
        if fs_candidate.is_file() {
            let raw = fs::read_to_string(&fs_candidate)?;
            let bp = parse_team_blueprint(&raw)?;
            return Ok(Some(bp));
        }
    }

    // Fallback: scan *.toml and match `[team].name` (case-insensitive) or stem.
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(&fs_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("toml"))
                .unwrap_or(false)
        {
            files.push(path);
        }
    }
    files.sort();

    for file in files {
        let raw = fs::read_to_string(&file)?;
        let bp = parse_team_blueprint(&raw)?;
        let stem_matches = file
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.eq_ignore_ascii_case(name))
            .unwrap_or(false);
        if stem_matches || bp.team.name.eq_ignore_ascii_case(name) {
            return Ok(Some(bp));
        }
    }

    Ok(None)
}

fn user_teams_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(|app_data| PathBuf::from(app_data).join("relay").join(TEAMS_SUBDIR))
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return Some(PathBuf::from(xdg).join("relay").join(TEAMS_SUBDIR));
            }
        }
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("relay")
                .join(TEAMS_SUBDIR)
        })
    }
}

pub(crate) fn ensure_repo_git_excludes(repo_root: &Path) -> Result<()> {
    if let Some(git_dir) = resolve_git_dir(repo_root) {
        ensure_git_info_excludes(&git_dir)?;
    }
    Ok(())
}

fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    let fs_dot_git = to_fs_path(&dot_git);
    if fs_dot_git.is_dir() {
        return Some(dot_git);
    }
    if fs_dot_git.is_file() {
        let content = fs::read_to_string(&fs_dot_git).ok()?;
        let rest = content.trim().strip_prefix("gitdir:")?.trim();
        let target = PathBuf::from(rest);
        if target.is_absolute() {
            return Some(target);
        }
        return Some(repo_root.join(target));
    }
    None
}

#[cfg(test)]
mod config_path_tests {
    use super::is_relay_config_path;

    #[test]
    fn relay_config_paths_are_recognised() {
        for path in [
            "relay.toml",
            "./relay.toml",
            "Relay.TOML",
            ".relay/teams/squad.toml",
            ".relay\\teams\\squad.toml",
            ".relay/teams/nested/x",
            ".relay",
            ".relay/teams",
            ".relay/teams/",
            "RELAY~1.TOM",
            "relay~2/teams/x.toml",
            ".RELAY~1/teams/x.toml",
        ] {
            assert!(is_relay_config_path(path), "{path}");
        }
        for path in [
            "src/relay.toml",
            "relay.toml.bak",
            ".relay/relay.db",
            ".relay/teamsx/a.toml",
            "crates/relay.toml/x",
            "src/RELAY~1.TOM",
            "relay-notes.md",
            "",
        ] {
            assert!(!is_relay_config_path(path), "{path}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AgentRole, EffortLevel, GovernanceMode};
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    #[test]
    fn find_repo_root_walks_up_from_nested_directory_and_file() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("my-repo");
        let nested = repo.join(".relay/workspaces/ws1/src");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("main.rs");
        fs::write(&file, "fn main() {}").unwrap();

        assert_eq!(find_repo_root(&nested).unwrap(), repo);
        assert_eq!(find_repo_root(&file).unwrap(), repo);

        let non_repo = tempdir().unwrap();
        assert!(matches!(
            find_repo_root(non_repo.path()),
            Err(RlyError::NotAGitRepo(_))
        ));
    }

    #[test]
    fn ensure_relay_dirs_creates_structure_and_git_excludes() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        fs::create_dir_all(repo.join(".git/info")).unwrap();

        ensure_relay_dirs(repo).unwrap();
        assert!(relay_dir(repo).is_dir());
        assert!(workspaces_dir(repo).is_dir());
        assert!(shadow_dir(repo).is_dir());
        assert!(relay_dir(repo).join(INDEXES_SUBDIR).is_dir());
        assert!(relay_dir(repo).join(TEAMS_SUBDIR).is_dir());

        let exclude = fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
        assert!(exclude.contains("/.relay/workspaces/"));
        assert!(exclude.contains("/.relay/shadow/"));
        assert!(exclude.contains("/.relay/indexes/"));
        assert!(exclude.contains("/.relay/relay.db"));

        // Second call is idempotent and does not duplicate lines.
        ensure_relay_dirs(repo).unwrap();
        let exclude2 = fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
        assert_eq!(exclude, exclude2);
    }

    #[test]
    fn load_and_write_default_config_roundtrip_and_non_destructive() {
        let dir = tempdir().unwrap();
        let repo = dir.path();

        // Missing relay.toml returns default.
        assert_eq!(load_config(repo).unwrap(), RelayConfig::default());

        let mut custom = RelayConfig::default();
        custom.verification.command = "cargo check --workspace".to_string();
        custom.verification.timeout_secs = 120;
        custom.workspace.copy_ignored = vec![".env".to_string(), ".env.local".to_string()];
        custom.workspace.link_dependencies = vec!["node_modules".to_string()];
        custom.workspace.port_offset_base = 200;
        custom.workspace.port_offset_step = 50;
        let mut cache_env = BTreeMap::new();
        cache_env.insert("SCCACHE_DIR".to_string(), "/tmp/sccache".to_string());
        custom.workspace.shared_cache_env = cache_env;
        custom.git.default_branch = Some("main".to_string());

        let written_path = write_default_config(repo, &custom).unwrap();
        assert_eq!(written_path, repo.join(RELAY_CONFIG_FILE));
        assert_eq!(load_config(repo).unwrap(), custom);

        // The two things the settings do not say themselves (`KNOWN-LIMITS.md` 3.2, 3.3).
        let written = fs::read_to_string(to_fs_path(&written_path)).unwrap();
        assert!(
            written.contains("stopped when the shell exits"),
            "{written}"
        );
        assert!(written.contains("a few seconds longer"), "{written}");

        // Calling write_default_config again must NOT overwrite existing relay.toml.
        write_default_config(repo, &RelayConfig::default()).unwrap();
        assert_eq!(load_config(repo).unwrap(), custom);
    }

    #[test]
    fn load_and_list_team_blueprints_from_repo_and_wave1_fixture() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        ensure_relay_dirs(repo).unwrap();

        assert!(list_team_blueprints(repo).unwrap().is_empty());

        let sample_toml = r#"
[team]
name = "Feature Squad"
description = "Test team"
mode = "autonomous"

[[agents]]
name = "lead-1"
role = "lead"
cli = "agy"
default_model = "gemini-4-neon-high"
default_effort = "high"
can_spawn = true
can_adjust_compute = true
persistent = true
"#;
        fs::write(repo.join(".relay/teams/feature-squad.toml"), sample_toml).unwrap();

        let listed = list_team_blueprints(repo).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].team.name, "Feature Squad");
        assert_eq!(listed[0].team.mode, GovernanceMode::Autonomous);
        assert_eq!(listed[0].agents[0].role, AgentRole::Lead);
        assert_eq!(listed[0].agents[0].default_effort, EffortLevel::High);

        // Load by stem, by filename, and by team.name.
        assert_eq!(
            load_team_blueprint(repo, "feature-squad")
                .unwrap()
                .team
                .name,
            "Feature Squad"
        );
        assert_eq!(
            load_team_blueprint(repo, "feature-squad.toml")
                .unwrap()
                .team
                .name,
            "Feature Squad"
        );
        assert_eq!(
            load_team_blueprint(repo, "Feature Squad")
                .unwrap()
                .team
                .name,
            "Feature Squad"
        );
        assert!(matches!(
            load_team_blueprint(repo, "does-not-exist"),
            Err(RlyError::Config(_))
        ));

        // Verify the actual repository's `.relay/teams/relay-wave1.toml` loads cleanly.
        let workspace_repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        if workspace_repo
            .join(".relay/teams/relay-wave1.toml")
            .exists()
        {
            let wave1 = load_team_blueprint(workspace_repo, "relay-wave1").unwrap();
            assert_eq!(wave1.team.name, "Relay Wave 1 Squad");
            assert!(wave1.agents.len() >= 5);
        }
    }
}
