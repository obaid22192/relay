use std::path::{Path, PathBuf};
use std::sync::Arc;

use rly_core::{
    default_workspace_driver, ensure_relay_dirs, find_repo_root, load_config, new_ulid, now_ms,
    relay_db_path, relay_dir, workspaces_dir, write_default_config, AgentRole, ComputeProfile,
    GateRunOutcome, GateStatus, GitCliPlumbing, GitPlumbing, PromoteCompiler, PromoteRequest,
    PromoteResult, RelayConfig, Result, RlyError, ShadowGate, SqliteStateStore, StateNode,
    StateStore, VerificationState, WorkspaceDriver, WorkspaceEnv, WorkspaceRecord, WorkspaceStatus,
    RELAY_CONFIG_FILE, SHADOW_MAIN_REF,
};
use rly_gate::ShadowGateEngine;

use crate::cli::{
    CheckpointArgs, Cli, Commands, ForkArgs, GateCommand, InitArgs, LogArgs, PromoteArgs,
    RewindArgs, WsCommand, WsCreateArgs, WsEnvArgs,
};
use crate::format::{
    format_checkpoint, format_gate_run, format_gate_status, format_init, format_log,
    format_promote, format_rewind, format_workspace_created, format_workspace_env,
    format_workspace_list, to_pretty_json, InitOutput, RewindOutput,
};

pub fn dispatch(cli: Cli) -> Result<String> {
    let repo_root = resolve_repo_root(cli.repo.as_deref())?;
    let json = cli.json;

    match cli.command {
        Commands::Init(args) => cmd_init(&repo_root, &args, json),
        Commands::Ws(ws_args) => {
            require_initialized(&repo_root)?;
            let store = SqliteStateStore::open(&relay_db_path(&repo_root))?;
            let config = load_config(&repo_root)?;
            match ws_args.command {
                WsCommand::Create(args) => {
                    let git = GitCliPlumbing::new(&repo_root)?;
                    let driver = default_workspace_driver(&repo_root);
                    let ws =
                        ws_create_with(&repo_root, &args, &store, &git, driver.as_ref(), &config)?;
                    if json {
                        to_pretty_json(&ws)
                    } else {
                        Ok(format_workspace_created(&ws, None))
                    }
                }
                WsCommand::List => {
                    let workspaces = ws_list_with(&store)?;
                    if json {
                        to_pretty_json(&workspaces)
                    } else {
                        Ok(format_workspace_list(&workspaces))
                    }
                }
                WsCommand::Env(args) => {
                    let driver = default_workspace_driver(&repo_root);
                    let env = ws_env_with(&args, &store, driver.as_ref(), &config)?;
                    if json {
                        to_pretty_json(&env)
                    } else {
                        Ok(format_workspace_env(&env))
                    }
                }
            }
        }
        Commands::Checkpoint(args) => {
            require_initialized(&repo_root)?;
            let store = SqliteStateStore::open(&relay_db_path(&repo_root))?;
            let git = GitCliPlumbing::new(&repo_root)?;
            let node = checkpoint_with(&args, &store, &git)?;
            if json {
                to_pretty_json(&node)
            } else {
                Ok(format_checkpoint(&node))
            }
        }
        Commands::Rewind(args) => {
            require_initialized(&repo_root)?;
            let store = SqliteStateStore::open(&relay_db_path(&repo_root))?;
            let git = GitCliPlumbing::new(&repo_root)?;
            let out = rewind_with(&args, &store, &git)?;
            if json {
                to_pretty_json(&out)
            } else {
                Ok(format_rewind(&out))
            }
        }
        Commands::Fork(args) => {
            require_initialized(&repo_root)?;
            let store = SqliteStateStore::open(&relay_db_path(&repo_root))?;
            let git = GitCliPlumbing::new(&repo_root)?;
            let config = load_config(&repo_root)?;
            let driver = default_workspace_driver(&repo_root);
            let (ws, source_name) =
                fork_with(&repo_root, &args, &store, &git, driver.as_ref(), &config)?;
            if json {
                to_pretty_json(&ws)
            } else {
                Ok(format_workspace_created(&ws, Some(&source_name)))
            }
        }
        Commands::Gate(gate_args) => {
            require_initialized(&repo_root)?;
            let store: Arc<dyn StateStore> =
                Arc::new(SqliteStateStore::open(&relay_db_path(&repo_root))?);
            let git: Arc<dyn GitPlumbing> = Arc::new(GitCliPlumbing::new(&repo_root)?);
            let config = load_config(&repo_root)?;
            let engine = ShadowGateEngine::new(&repo_root, store, git, config);

            match gate_args.command {
                GateCommand::Run => {
                    let outcome = gate_run_with(&engine)?;
                    if json {
                        to_pretty_json(&outcome)
                    } else {
                        Ok(format_gate_run(&outcome))
                    }
                }
                GateCommand::Status => {
                    let status = gate_status_with(&engine)?;
                    if json {
                        to_pretty_json(&status)
                    } else {
                        Ok(format_gate_status(&status))
                    }
                }
            }
        }
        Commands::Log(args) => {
            require_initialized(&repo_root)?;
            let store = SqliteStateStore::open(&relay_db_path(&repo_root))?;
            let nodes = log_with(&args, &store)?;
            if json {
                to_pretty_json(&nodes)
            } else {
                Ok(format_log(&nodes))
            }
        }
        Commands::Promote(args) => {
            require_initialized(&repo_root)?;
            let store = Arc::new(SqliteStateStore::open(&relay_db_path(&repo_root))?);
            let git: Arc<dyn GitPlumbing> = Arc::new(GitCliPlumbing::new(&repo_root)?);
            let config = load_config(&repo_root)?;
            let store_dyn: Arc<dyn StateStore> = store.clone();
            let engine = ShadowGateEngine::new(&repo_root, store_dyn, git, config);

            let result = promote_with(&args, store.as_ref(), &engine)?;
            if json {
                to_pretty_json(&result)
            } else {
                Ok(format_promote(&result))
            }
        }
    }
}

pub fn resolve_repo_root(repo_arg: Option<&Path>) -> Result<PathBuf> {
    let start = match repo_arg {
        Some(path) if path.is_relative() => std::env::current_dir()?.join(path),
        Some(path) => path.to_path_buf(),
        None => std::env::current_dir()?,
    };
    find_repo_root(&start)
}

pub fn validate_workspace_name(name: &str) -> Result<()> {
    if name.is_empty() || name.trim() != name {
        return Err(RlyError::InvalidArgument(
            "workspace name must be non-empty without leading or trailing whitespace".to_string(),
        ));
    }
    if name == "." || name == ".." {
        return Err(RlyError::InvalidArgument(format!(
            "invalid workspace name `{name}`"
        )));
    }
    if name
        .chars()
        .any(|c| matches!(c, '/' | '\\' | ':' | '\0') || c.is_control())
    {
        return Err(RlyError::InvalidArgument(format!(
            "workspace name `{name}` contains invalid path characters"
        )));
    }
    Ok(())
}

fn require_initialized(repo_root: &Path) -> Result<()> {
    let db = relay_db_path(repo_root);
    if !db.exists() {
        return Err(RlyError::NotInitialized(repo_root.to_path_buf()));
    }
    Ok(())
}

fn cmd_init(repo_root: &Path, args: &InitArgs, json: bool) -> Result<String> {
    ensure_relay_dirs(repo_root)?;

    let db_path = relay_db_path(repo_root);
    let _store = SqliteStateStore::open(&db_path)?;

    let default_config_path = repo_root.join(RELAY_CONFIG_FILE);
    let (config_path, config_written, effective_config) =
        if !default_config_path.exists() || args.force {
            let mut cfg = RelayConfig::default();
            if let Some(ref cmd) = args.verify_cmd {
                cfg.verification.command = cmd.clone();
            }
            if args.force && default_config_path.exists() {
                std::fs::remove_file(&default_config_path)?;
            }
            let written_path = write_default_config(repo_root, &cfg)?;
            (written_path, true, cfg)
        } else {
            let existing = load_config(repo_root)?;
            (default_config_path, false, existing)
        };

    let git = GitCliPlumbing::new(repo_root)?;
    let shadow_main_tree_sha = init_shadow_main_ref(&git, args.force)?;

    let out = InitOutput {
        repo_root: repo_root.to_path_buf(),
        relay_dir: relay_dir(repo_root),
        db_path,
        config_path,
        config_written,
        shadow_main_ref: SHADOW_MAIN_REF.to_string(),
        shadow_main_tree_sha,
        verify_cmd: effective_config.verification.command,
    };

    if json {
        to_pretty_json(&out)
    } else {
        Ok(format_init(&out))
    }
}

pub fn init_shadow_main_ref(git: &dyn GitPlumbing, force: bool) -> Result<String> {
    if !force {
        if let Some(existing_sha) = git.resolve_ref(SHADOW_MAIN_REF)? {
            return Ok(existing_sha);
        }
    }
    let head_tree = git.head_tree_sha()?;
    git.update_ref(SHADOW_MAIN_REF, &head_tree)?;
    Ok(head_tree)
}

pub fn ws_create_with(
    repo_root: &Path,
    args: &WsCreateArgs,
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    driver: &dyn WorkspaceDriver,
    config: &RelayConfig,
) -> Result<WorkspaceRecord> {
    validate_workspace_name(&args.name)?;

    if store.get_workspace(&args.name)?.is_some() {
        return Err(RlyError::WorkspaceAlreadyExists(args.name.clone()));
    }

    let port_offset = store.next_port_offset(
        config.workspace.port_offset_base,
        config.workspace.port_offset_step,
    )?;
    let base_tree_sha = git.head_tree_sha()?;
    let ws_path = workspaces_dir(repo_root).join(&args.name);

    driver.materialize(repo_root, &ws_path, &base_tree_sha, git, config)?;

    let defaults = ComputeProfile::default();
    let ws = WorkspaceRecord {
        id: args.name.clone(),
        name: args.name.clone(),
        path: ws_path,
        agent_id: args.agent.clone().unwrap_or_else(|| args.name.clone()),
        role: args.role.unwrap_or(AgentRole::Worker),
        compute: ComputeProfile {
            cli: args.cli.clone().unwrap_or(defaults.cli),
            model: args.model.clone().unwrap_or(defaults.model),
            effort: args.effort.unwrap_or(defaults.effort),
        },
        base_tree_sha,
        head_state_id: None,
        port_offset,
        driver_kind: driver.kind(),
        status: WorkspaceStatus::Active,
        created_at_ms: now_ms(),
    };

    store.insert_workspace(&ws)?;
    Ok(ws)
}

pub fn ws_list_with(store: &dyn StateStore) -> Result<Vec<WorkspaceRecord>> {
    store.list_workspaces()
}

pub fn ws_env_with(
    args: &WsEnvArgs,
    store: &dyn StateStore,
    driver: &dyn WorkspaceDriver,
    config: &RelayConfig,
) -> Result<WorkspaceEnv> {
    let ws = store
        .get_workspace(&args.name)?
        .ok_or_else(|| RlyError::WorkspaceNotFound(args.name.clone()))?;

    let mut env = driver.build_env(&ws, config);
    env.vars
        .entry("RLY_WORKSPACE_ID".to_string())
        .or_insert_with(|| ws.id.clone());
    env.vars
        .entry("RLY_PORT_OFFSET".to_string())
        .or_insert_with(|| ws.port_offset.to_string());
    for (k, v) in &config.workspace.shared_cache_env {
        env.vars.entry(k.clone()).or_insert_with(|| v.clone());
    }
    Ok(env)
}

pub fn checkpoint_with(
    args: &CheckpointArgs,
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
) -> Result<StateNode> {
    let ws = store
        .get_workspace(&args.ws)?
        .ok_or_else(|| RlyError::WorkspaceNotFound(args.ws.clone()))?;

    let state_id = new_ulid();
    let git_tree_sha = git.checkpoint_tree(&ws.id, &ws.path, &state_id)?;
    let parents: Vec<String> = ws.head_state_id.into_iter().collect();
    let verification = if args.ready {
        VerificationState::Queued
    } else {
        VerificationState::Unverified
    };

    let node = StateNode {
        id: state_id,
        git_tree_sha,
        parents,
        workspace_id: ws.id.clone(),
        agent_id: args.agent.clone().unwrap_or(ws.agent_id),
        role: ws.role,
        compute: ComputeProfile {
            cli: args.cli.clone().unwrap_or(ws.compute.cli),
            model: args.model.clone().unwrap_or(ws.compute.model),
            effort: args.effort.unwrap_or(ws.compute.effort),
        },
        timestamp_ms: now_ms(),
        intent: args.message.clone(),
        handoff_id: None,
        ready_for_gate: args.ready,
        touched_symbols: Vec::new(),
        verification,
    };

    store.insert_state_node(&node)?;
    store.update_workspace_head(&ws.id, Some(&node.id))?;
    Ok(node)
}

pub fn rewind_with(
    args: &RewindArgs,
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
) -> Result<RewindOutput> {
    let ws = store
        .get_workspace(&args.ws)?
        .ok_or_else(|| RlyError::WorkspaceNotFound(args.ws.clone()))?;

    let node = store
        .get_state_node(&args.state_id)?
        .ok_or_else(|| RlyError::StateNodeNotFound(args.state_id.clone()))?;

    git.rewind_tree(&ws.id, &ws.path, &node.git_tree_sha)?;
    store.update_workspace_head(&ws.id, Some(&node.id))?;

    Ok(RewindOutput {
        workspace_id: ws.id,
        workspace_name: ws.name,
        previous_head_state_id: ws.head_state_id,
        state_id: node.id,
        git_tree_sha: node.git_tree_sha,
        intent: node.intent,
    })
}

pub fn fork_with(
    repo_root: &Path,
    args: &ForkArgs,
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    driver: &dyn WorkspaceDriver,
    config: &RelayConfig,
) -> Result<(WorkspaceRecord, String)> {
    validate_workspace_name(&args.new_name)?;

    if store.get_workspace(&args.new_name)?.is_some() {
        return Err(RlyError::WorkspaceAlreadyExists(args.new_name.clone()));
    }

    let source = store
        .get_workspace(&args.ws)?
        .ok_or_else(|| RlyError::WorkspaceNotFound(args.ws.clone()))?;

    let tree_sha = match source.head_state_id.as_deref() {
        Some(head_id) => {
            let head_node = store
                .get_state_node(head_id)?
                .ok_or_else(|| RlyError::StateNodeNotFound(head_id.to_string()))?;
            head_node.git_tree_sha
        }
        None => source.base_tree_sha.clone(),
    };

    let port_offset = store.next_port_offset(
        config.workspace.port_offset_base,
        config.workspace.port_offset_step,
    )?;
    let new_path = workspaces_dir(repo_root).join(&args.new_name);

    driver.materialize(repo_root, &new_path, &tree_sha, git, config)?;

    let forked = WorkspaceRecord {
        id: args.new_name.clone(),
        name: args.new_name.clone(),
        path: new_path,
        agent_id: args.agent.clone().unwrap_or_else(|| args.new_name.clone()),
        role: args.role.unwrap_or(source.role),
        compute: ComputeProfile {
            cli: args.cli.clone().unwrap_or_else(|| source.compute.cli.clone()),
            model: args
                .model
                .clone()
                .unwrap_or_else(|| source.compute.model.clone()),
            effort: args.effort.unwrap_or(source.compute.effort),
        },
        base_tree_sha: tree_sha,
        head_state_id: source.head_state_id.clone(),
        port_offset,
        driver_kind: driver.kind(),
        status: WorkspaceStatus::Forked,
        created_at_ms: now_ms(),
    };

    store.insert_workspace(&forked)?;
    Ok((forked, source.name))
}

pub fn gate_run_with(gate: &dyn ShadowGate) -> Result<GateRunOutcome> {
    gate.run_queue()
}

pub fn gate_status_with(gate: &dyn ShadowGate) -> Result<GateStatus> {
    gate.status()
}

pub fn log_with(args: &LogArgs, store: &dyn StateStore) -> Result<Vec<StateNode>> {
    match args.ws.as_deref() {
        Some(ws_arg) => {
            let ws = store
                .get_workspace(ws_arg)?
                .ok_or_else(|| RlyError::WorkspaceNotFound(ws_arg.to_string()))?;
            store.list_state_nodes(Some(&ws.id))
        }
        None => store.list_state_nodes(None),
    }
}

pub fn promote_with(
    args: &PromoteArgs,
    store: &dyn StateStore,
    compiler: &dyn PromoteCompiler,
) -> Result<PromoteResult> {
    let workspace_id = match args.ws.as_deref() {
        Some(ws_arg) => {
            let ws = store
                .get_workspace(ws_arg)?
                .ok_or_else(|| RlyError::WorkspaceNotFound(ws_arg.to_string()))?;
            Some(ws.id)
        }
        None => None,
    };

    let req = PromoteRequest {
        target_branch: args.branch.clone(),
        team_blueprint: args.team.clone(),
        commit_message: args.message.clone(),
        workspace_id,
    };
    compiler.promote(&req)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use rly_core::{
        AgentMessage, ComputeEvent, EffortLevel, HandoffBrief, MergeTreeOutcome, SemanticLease,
        VerificationRunRecord, WorkspaceDriverKind,
    };

    #[derive(Default)]
    struct MockStore {
        workspaces: Mutex<Vec<WorkspaceRecord>>,
        nodes: Mutex<Vec<StateNode>>,
        meta: Mutex<BTreeMap<String, String>>,
    }

    impl StateStore for MockStore {
        fn insert_workspace(&self, ws: &WorkspaceRecord) -> Result<()> {
            self.workspaces.lock().unwrap().push(ws.clone());
            Ok(())
        }

        fn get_workspace(&self, id_or_name: &str) -> Result<Option<WorkspaceRecord>> {
            Ok(self
                .workspaces
                .lock()
                .unwrap()
                .iter()
                .find(|w| w.id == id_or_name || w.name == id_or_name)
                .cloned())
        }

        fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>> {
            Ok(self.workspaces.lock().unwrap().clone())
        }

        fn update_workspace_head(
            &self,
            workspace_id: &str,
            head_state_id: Option<&str>,
        ) -> Result<()> {
            let mut list = self.workspaces.lock().unwrap();
            let ws = list
                .iter_mut()
                .find(|w| w.id == workspace_id)
                .ok_or_else(|| RlyError::WorkspaceNotFound(workspace_id.to_string()))?;
            ws.head_state_id = head_state_id.map(ToString::to_string);
            Ok(())
        }

        fn update_workspace_compute(
            &self,
            workspace_id: &str,
            compute: &ComputeProfile,
        ) -> Result<()> {
            let mut list = self.workspaces.lock().unwrap();
            let ws = list
                .iter_mut()
                .find(|w| w.id == workspace_id || w.name == workspace_id)
                .ok_or_else(|| RlyError::WorkspaceNotFound(workspace_id.to_string()))?;
            ws.compute = compute.clone();
            Ok(())
        }

        fn next_port_offset(&self, base: u16, step: u16) -> Result<u16> {
            let list = self.workspaces.lock().unwrap();
            let max = list.iter().map(|w| w.port_offset).max();
            Ok(match max {
                Some(m) => m + step,
                None => base,
            })
        }

        fn insert_state_node(&self, node: &StateNode) -> Result<()> {
            self.nodes.lock().unwrap().push(node.clone());
            Ok(())
        }

        fn get_state_node(&self, id_or_prefix: &str) -> Result<Option<StateNode>> {
            let matches: Vec<StateNode> = self
                .nodes
                .lock()
                .unwrap()
                .iter()
                .filter(|n| n.id == id_or_prefix || n.id.starts_with(id_or_prefix))
                .cloned()
                .collect();
            match matches.len() {
                0 => Ok(None),
                1 => Ok(Some(matches[0].clone())),
                _ => Err(RlyError::AmbiguousStateNode(id_or_prefix.to_string())),
            }
        }

        fn list_state_nodes(&self, workspace_id: Option<&str>) -> Result<Vec<StateNode>> {
            let list = self.nodes.lock().unwrap();
            Ok(match workspace_id {
                Some(ws) => list
                    .iter()
                    .filter(|n| n.workspace_id == ws)
                    .cloned()
                    .collect(),
                None => list.clone(),
            })
        }

        fn list_ready_queue(&self) -> Result<Vec<StateNode>> {
            Ok(self
                .nodes
                .lock()
                .unwrap()
                .iter()
                .filter(|n| n.ready_for_gate && n.verification.is_pending_gate())
                .cloned()
                .collect())
        }

        fn update_state_verification(
            &self,
            state_id: &str,
            state: &VerificationState,
        ) -> Result<()> {
            let mut list = self.nodes.lock().unwrap();
            let node = list
                .iter_mut()
                .find(|n| n.id == state_id)
                .ok_or_else(|| RlyError::StateNodeNotFound(state_id.to_string()))?;
            node.verification = state.clone();
            Ok(())
        }

        fn record_verification_run(&self, _run: &VerificationRunRecord) -> Result<()> {
            Ok(())
        }

        fn list_verification_runs(
            &self,
            _state_id: Option<&str>,
        ) -> Result<Vec<VerificationRunRecord>> {
            Ok(Vec::new())
        }

        fn insert_handoff_brief(&self, _brief: &HandoffBrief) -> Result<()> {
            Ok(())
        }

        fn get_handoff_brief(&self, _id: &str) -> Result<Option<HandoffBrief>> {
            Ok(None)
        }

        fn list_handoff_briefs(&self, _agent_id: Option<&str>) -> Result<Vec<HandoffBrief>> {
            Ok(Vec::new())
        }

        fn insert_message(&self, _msg: &AgentMessage) -> Result<()> {
            Ok(())
        }

        fn list_messages(&self, _channel: Option<&str>) -> Result<Vec<AgentMessage>> {
            Ok(Vec::new())
        }

        fn list_messages_since(
            &self,
            _channel: Option<&str>,
            _since_id: Option<&str>,
        ) -> Result<Vec<AgentMessage>> {
            Ok(Vec::new())
        }

        fn list_pinned_decisions(&self) -> Result<Vec<AgentMessage>> {
            Ok(Vec::new())
        }

        fn insert_compute_event(&self, _event: &ComputeEvent) -> Result<()> {
            Ok(())
        }

        fn list_compute_events(&self, _agent_id: Option<&str>) -> Result<Vec<ComputeEvent>> {
            Ok(Vec::new())
        }

        fn upsert_semantic_lease(&self, _lease: &SemanticLease) -> Result<()> {
            Ok(())
        }

        fn list_semantic_leases(&self) -> Result<Vec<SemanticLease>> {
            Ok(Vec::new())
        }

        fn get_meta(&self, key: &str) -> Result<Option<String>> {
            Ok(self.meta.lock().unwrap().get(key).cloned())
        }

        fn set_meta(&self, key: &str, value: &str) -> Result<()> {
            self.meta
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
            Ok(())
        }
    }

    struct MockGit {
        root: PathBuf,
        head_tree: String,
        refs: Mutex<BTreeMap<String, String>>,
        rewound_trees: Mutex<Vec<(String, String)>>,
        checkpoint_counter: Mutex<u32>,
    }

    impl MockGit {
        fn new(root: PathBuf, head_tree: &str) -> Self {
            Self {
                root,
                head_tree: head_tree.to_string(),
                refs: Mutex::new(BTreeMap::new()),
                rewound_trees: Mutex::new(Vec::new()),
                checkpoint_counter: Mutex::new(0),
            }
        }
    }

    impl GitPlumbing for MockGit {
        fn repo_root(&self) -> &Path {
            &self.root
        }

        fn head_commit_sha(&self) -> Result<String> {
            Ok("commit0000000000000000000000000000000000".to_string())
        }

        fn head_tree_sha(&self) -> Result<String> {
            Ok(self.head_tree.clone())
        }

        fn current_branch(&self) -> Result<String> {
            Ok("main".to_string())
        }

        fn is_working_tree_clean(&self) -> Result<bool> {
            Ok(true)
        }

        fn resolve_ref(&self, ref_name: &str) -> Result<Option<String>> {
            Ok(self.refs.lock().unwrap().get(ref_name).cloned())
        }

        fn update_ref(&self, ref_name: &str, object_sha: &str) -> Result<()> {
            self.refs
                .lock()
                .unwrap()
                .insert(ref_name.to_string(), object_sha.to_string());
            Ok(())
        }

        fn delete_ref(&self, ref_name: &str) -> Result<()> {
            self.refs.lock().unwrap().remove(ref_name);
            Ok(())
        }

        fn list_tracked_files(&self, _tree_sha: &str) -> Result<Vec<String>> {
            Ok(Vec::new())
        }

        fn checkpoint_tree(
            &self,
            _workspace_id: &str,
            _work_tree: &Path,
            _state_id: &str,
        ) -> Result<String> {
            let mut c = self.checkpoint_counter.lock().unwrap();
            *c += 1;
            Ok(format!("tree{c:036}"))
        }

        fn rewind_tree(
            &self,
            workspace_id: &str,
            _work_tree: &Path,
            tree_sha: &str,
        ) -> Result<()> {
            self.rewound_trees
                .lock()
                .unwrap()
                .push((workspace_id.to_string(), tree_sha.to_string()));
            Ok(())
        }

        fn materialize_tree(
            &self,
            _index_id: &str,
            _work_tree: &Path,
            _tree_sha: &str,
        ) -> Result<()> {
            Ok(())
        }

        fn merge_trees_in_memory(
            &self,
            _base_tree: &str,
            _ours_tree: &str,
            _theirs_tree: &str,
        ) -> Result<MergeTreeOutcome> {
            Ok(MergeTreeOutcome::Clean {
                tree_sha: self.head_tree.clone(),
            })
        }

        fn commit_tree(
            &self,
            _tree_sha: &str,
            _parents: &[String],
            _message: &str,
        ) -> Result<String> {
            Ok("newcommit0000000000000000000000000000000".to_string())
        }

        fn sync_head_worktree(&self, _tree_sha: &str) -> Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct MockDriver {
        materialized: Mutex<Vec<(PathBuf, String)>>,
    }

    impl WorkspaceDriver for MockDriver {
        fn kind(&self) -> WorkspaceDriverKind {
            WorkspaceDriverKind::PortableFallback
        }

        fn materialize(
            &self,
            _repo_root: &Path,
            workspace_path: &Path,
            tree_sha: &str,
            _git: &dyn GitPlumbing,
            _config: &RelayConfig,
        ) -> Result<()> {
            self.materialized
                .lock()
                .unwrap()
                .push((workspace_path.to_path_buf(), tree_sha.to_string()));
            Ok(())
        }

        fn link_dependency(&self, _source_dir: &Path, _target_dir: &Path) -> Result<()> {
            Ok(())
        }

        fn copy_ignored_files(
            &self,
            _repo_root: &Path,
            _workspace_path: &Path,
            _patterns: &[String],
        ) -> Result<Vec<PathBuf>> {
            Ok(Vec::new())
        }

        fn build_env(&self, workspace: &WorkspaceRecord, config: &RelayConfig) -> WorkspaceEnv {
            let mut vars = config.workspace.shared_cache_env.clone();
            vars.insert("RLY_WORKSPACE_ID".to_string(), workspace.id.clone());
            vars.insert(
                "RLY_PORT_OFFSET".to_string(),
                workspace.port_offset.to_string(),
            );
            WorkspaceEnv {
                workspace_id: workspace.id.clone(),
                port_offset: workspace.port_offset,
                vars,
            }
        }
    }

    struct MockGate {
        last_promote_req: Mutex<Option<PromoteRequest>>,
    }

    impl ShadowGate for MockGate {
        fn ensure_shadow_workspace(&self) -> Result<PathBuf> {
            Ok(PathBuf::from("/repo/.relay/shadow"))
        }

        fn status(&self) -> Result<GateStatus> {
            Ok(GateStatus {
                shadow_main_tree_sha: Some("headtree0000".to_string()),
                shadow_workspace_path: PathBuf::from("/repo/.relay/shadow"),
                queued_nodes: Vec::new(),
                integrated_nodes: Vec::new(),
                failed_nodes: Vec::new(),
                conflict_nodes: Vec::new(),
            })
        }

        fn run_queue(&self) -> Result<GateRunOutcome> {
            Ok(GateRunOutcome {
                processed: Vec::new(),
                shadow_main_tree_sha: "headtree0000".to_string(),
            })
        }
    }

    impl PromoteCompiler for MockGate {
        fn promote(&self, req: &PromoteRequest) -> Result<PromoteResult> {
            *self.last_promote_req.lock().unwrap() = Some(req.clone());
            Ok(PromoteResult {
                commit_sha: "abcdef0123456789".to_string(),
                branch: req
                    .target_branch
                    .clone()
                    .unwrap_or_else(|| "main".to_string()),
                tree_sha: "1122334455667788".to_string(),
                promoted_state_ids: vec!["01JSTATE".to_string()],
                trailers: vec![("Agent-Id".to_string(), "ws-a".to_string())],
            })
        }
    }

    #[test]
    fn validate_workspace_name_rejects_bad_inputs() {
        assert!(validate_workspace_name("ws-good_1").is_ok());
        assert!(validate_workspace_name("").is_err());
        assert!(validate_workspace_name(" ws").is_err());
        assert!(validate_workspace_name("..").is_err());
        assert!(validate_workspace_name("a/b").is_err());
        assert!(validate_workspace_name("a\\b").is_err());
        assert!(validate_workspace_name("C:foo").is_err());
    }

    #[test]
    fn init_shadow_main_ref_preserves_existing_unless_forced() {
        let git = MockGit::new(PathBuf::from("/repo"), "headtree1111");
        let sha1 = init_shadow_main_ref(&git, false).expect("initial init");
        assert_eq!(sha1, "headtree1111");

        git.update_ref(SHADOW_MAIN_REF, "advanced2222").unwrap();
        let sha2 = init_shadow_main_ref(&git, false).expect("non-force keeps existing");
        assert_eq!(sha2, "advanced2222");

        let sha3 = init_shadow_main_ref(&git, true).expect("force resets to HEAD");
        assert_eq!(sha3, "headtree1111");
    }

    #[test]
    fn lifecycle_ws_checkpoint_rewind_fork_log_promote() {
        let repo = PathBuf::from("/repo");
        let store = MockStore::default();
        let git = MockGit::new(repo.clone(), "headtree00000000000000000000000000000000");
        let driver = MockDriver::default();
        let mut config = RelayConfig::default();
        config
            .workspace
            .shared_cache_env
            .insert("SCCACHE_DIR".to_string(), "/cache".to_string());

        // Create workspace
        let create_args = WsCreateArgs {
            name: "ws-a".to_string(),
            agent: Some("agent-a".to_string()),
            cli: Some("claude".to_string()),
            model: Some("sonnet".to_string()),
            effort: Some(EffortLevel::High),
            role: Some(AgentRole::Worker),
        };
        let ws = ws_create_with(&repo, &create_args, &store, &git, &driver, &config).unwrap();
        assert_eq!(ws.port_offset, 100);
        assert_eq!(ws.base_tree_sha, "headtree00000000000000000000000000000000");

        // Reject duplicate workspace name
        let dup = ws_create_with(&repo, &create_args, &store, &git, &driver, &config);
        assert!(matches!(dup, Err(RlyError::WorkspaceAlreadyExists(_))));

        // Workspace env
        let env = ws_env_with(
            &WsEnvArgs {
                name: "ws-a".to_string(),
            },
            &store,
            &driver,
            &config,
        )
        .unwrap();
        assert_eq!(env.vars.get("RLY_WORKSPACE_ID").map(String::as_str), Some("ws-a"));
        assert_eq!(env.vars.get("RLY_PORT_OFFSET").map(String::as_str), Some("100"));
        assert_eq!(env.vars.get("SCCACHE_DIR").map(String::as_str), Some("/cache"));

        // Checkpoint 1 (unverified)
        let n1 = checkpoint_with(
            &CheckpointArgs {
                ws: "ws-a".to_string(),
                message: "step 1".to_string(),
                ready: false,
                agent: None,
                cli: None,
                model: None,
                effort: None,
            },
            &store,
            &git,
        )
        .unwrap();
        assert!(n1.parents.is_empty());
        assert_eq!(n1.verification, VerificationState::Unverified);

        // Checkpoint 2 (ready -> Queued, parent = n1)
        let n2 = checkpoint_with(
            &CheckpointArgs {
                ws: "ws-a".to_string(),
                message: "step 2".to_string(),
                ready: true,
                agent: None,
                cli: Some("agy".to_string()),
                model: None,
                effort: None,
            },
            &store,
            &git,
        )
        .unwrap();
        assert_eq!(n2.parents, vec![n1.id.clone()]);
        assert_eq!(n2.verification, VerificationState::Queued);
        assert_eq!(n2.compute.cli, "agy");

        // Fork ws-a -> ws-b (should materialize at n2.git_tree_sha and allocate port 200)
        let (forked, src_name) = fork_with(
            &repo,
            &ForkArgs {
                ws: "ws-a".to_string(),
                new_name: "ws-b".to_string(),
                agent: None,
                cli: None,
                model: None,
                effort: None,
                role: None,
            },
            &store,
            &git,
            &driver,
            &config,
        )
        .unwrap();
        assert_eq!(src_name, "ws-a");
        assert_eq!(forked.port_offset, 200);
        assert_eq!(forked.base_tree_sha, n2.git_tree_sha);
        assert_eq!(forked.head_state_id.as_deref(), Some(n2.id.as_str()));
        assert_eq!(forked.status, WorkspaceStatus::Forked);

        // Rewind ws-a back to n1 using prefix
        let prefix = &n1.id[..12];
        let rw = rewind_with(
            &RewindArgs {
                ws: "ws-a".to_string(),
                state_id: prefix.to_string(),
            },
            &store,
            &git,
        )
        .unwrap();
        assert_eq!(rw.state_id, n1.id);
        assert_eq!(rw.previous_head_state_id.as_deref(), Some(n2.id.as_str()));
        assert_eq!(
            store.get_workspace("ws-a").unwrap().unwrap().head_state_id.as_deref(),
            Some(n1.id.as_str())
        );

        // Log filtered by ws-a
        let logged = log_with(
            &LogArgs {
                ws: Some("ws-a".to_string()),
            },
            &store,
        )
        .unwrap();
        assert_eq!(logged.len(), 2);

        // Promote with --ws ws-a resolves workspace_id cleanly
        let gate = MockGate {
            last_promote_req: Mutex::new(None),
        };
        let promoted = promote_with(
            &PromoteArgs {
                branch: Some("main".to_string()),
                team: Some("relay-wave1".to_string()),
                message: Some("feat: verified".to_string()),
                ws: Some("ws-a".to_string()),
            },
            &store,
            &gate,
        )
        .unwrap();
        assert_eq!(promoted.branch, "main");
        let captured = gate.last_promote_req.lock().unwrap().clone().unwrap();
        assert_eq!(captured.workspace_id.as_deref(), Some("ws-a"));
        assert_eq!(captured.team_blueprint.as_deref(), Some("relay-wave1"));

        // Gate run & status
        let run_out = gate_run_with(&gate).unwrap();
        assert_eq!(run_out.shadow_main_tree_sha, "headtree0000");
        let status_out = gate_status_with(&gate).unwrap();
        assert_eq!(
            status_out.shadow_main_tree_sha.as_deref(),
            Some("headtree0000")
        );
    }

    #[test]
    fn fork_without_head_uses_base_tree_and_rejects_duplicate() {
        let repo = PathBuf::from("/repo");
        let store = MockStore::default();
        let git = MockGit::new(repo.clone(), "base000011112222333344445555666677778888");
        let driver = MockDriver::default();
        let config = RelayConfig::default();

        ws_create_with(
            &repo,
            &WsCreateArgs {
                name: "ws-root".to_string(),
                agent: None,
                cli: None,
                model: None,
                effort: None,
                role: None,
            },
            &store,
            &git,
            &driver,
            &config,
        )
        .unwrap();

        let (forked, _) = fork_with(
            &repo,
            &ForkArgs {
                ws: "ws-root".to_string(),
                new_name: "ws-child".to_string(),
                agent: Some("child-agent".to_string()),
                cli: Some("claude".to_string()),
                model: None,
                effort: None,
                role: None,
            },
            &store,
            &git,
            &driver,
            &config,
        )
        .unwrap();
        assert_eq!(
            forked.base_tree_sha,
            "base000011112222333344445555666677778888"
        );
        assert!(forked.head_state_id.is_none());
        assert_eq!(forked.agent_id, "child-agent");
        assert_eq!(forked.compute.cli, "claude");
        assert_eq!(forked.port_offset, 200);

        // Duplicate fork name rejected
        let dup = fork_with(
            &repo,
            &ForkArgs {
                ws: "ws-root".to_string(),
                new_name: "ws-child".to_string(),
                agent: None,
                cli: None,
                model: None,
                effort: None,
                role: None,
            },
            &store,
            &git,
            &driver,
            &config,
        );
        assert!(matches!(dup, Err(RlyError::WorkspaceAlreadyExists(_))));

        // Missing workspace/state errors
        assert!(matches!(
            log_with(
                &LogArgs {
                    ws: Some("missing".to_string())
                },
                &store
            ),
            Err(RlyError::WorkspaceNotFound(_))
        ));
        assert!(matches!(
            rewind_with(
                &RewindArgs {
                    ws: "ws-root".to_string(),
                    state_id: "01JNOPE".to_string()
                },
                &store,
                &git
            ),
            Err(RlyError::StateNodeNotFound(_))
        ));
    }
}
