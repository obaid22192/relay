use std::collections::BTreeMap;
use std::future::Future;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rly_core::{
    daemon_lock_path, daemon_log_path, default_workspace_driver, ensure_relay_dirs,
    ensure_supported_git, find_repo_root, list_team_blueprints, load_config, load_team_blueprint,
    new_ulid, now_ms, relay_db_path, relay_dir, save_team_blueprint, workspaces_dir,
    write_default_config, AdapterMode, AgentMessage, AgentRole, AlertsQuery, ApiComputeRequest,
    ApiHandoffRequest, BusMessagesQuery, BusSendRequest, CheckpointApiRequest, ComputeProfile,
    ContextPolicy, DaemonLockInfo, EffortLevel, ForkApiRequest, GateRunOutcome, GateStatus,
    GitCliPlumbing, GitPlumbing, GovernanceMode, HandoffTrigger, HookPreEditRequest,
    HookPreEditResponse, LeaseReleaseRequest, LeaseTouchRequest, LeasesQuery, PendingApproval,
    PromoteApiRequest, PromoteCompiler, PromoteRequest, PromoteResult, RelayConfig,
    ResolveApprovalRequest, Result, RewindApiRequest, RlyError, ShadowGate, SpawnAgentRequest,
    SqliteStateStore, StateNode, StateStore, TeamAgentSpec, TeamBlueprint, TeamMeta, TeamUpRequest,
    VerificationState, WorkspaceDriver, WorkspaceEnv, WorkspaceRecord, WorkspaceStatus,
    WorkspaceSyncRequest, WorkspaceSyncResponse, CHANNEL_TEAM_DECISIONS, DEFAULT_DAEMON_HOST,
    ENV_AGENT_TOKEN, RELAY_CONFIG_FILE, ROUTE_UI, SHADOW_MAIN_REF,
};
use rly_daemon::DaemonConfig;
use rly_gate::{CheckoutRetry, ShadowGateEngine};
use rly_mcp::{
    agy_pre_edit_output, claude_pre_edit_output, parse_hook_stdin_json, run_hook_post_edit,
    run_hook_pre_edit_request, run_mcp_stdio, safe_allow_response, workspace_from_file_path,
    DaemonHttpClient, HookStdinPayload, McpServerConfig,
};
use rly_runtime::permission_mode_args;

use crate::browser::{self, RedirectFile, REDIRECT_LIFETIME};
use crate::cli::{
    AlertsArgs, ApprovalsArgs, ApprovalsCommand, AttachArgs, BusCommand, BusReadArgs, BusSendArgs,
    CheckpointArgs, Cli, Commands, ComputeArgs, DaemonCommand, ForkArgs, GateArgs, GateCommand,
    GateRunArgs, HandoffArgs, HookCommand, HookEditArgs, HookFormat, InitArgs, LeasesArgs,
    LeasesCommand, LeasesFilterArgs, LogArgs, McpCommand, McpServeArgs, PromoteArgs, RewindArgs,
    RunArgs, TeamCommand, TeamCreateArgs, TeamExportArgs, TuiArgs, UiArgs, UpArgs, WsCommand,
    WsCreateArgs, WsEnvArgs,
};
use crate::format::{
    explain_promote_refusal, format_agent_spawned, format_alerts, format_approval_answer,
    format_approvals, format_bus_message, format_bus_messages, format_checkpoint,
    format_daemon_status, format_daemon_stop, format_daemon_stopped, format_forget_reverify,
    format_gate_run, format_gate_status, format_handoff_outcome, format_hook_pre_edit, format_init,
    format_lease_release, format_lease_touch, format_leases, format_log, format_promote,
    format_rewind, format_self_heal, format_semantic_summary, format_sync, format_team_created,
    format_team_export, format_team_list, format_team_up, format_workspace_created,
    format_workspace_env, format_workspace_list, format_workspace_sync, to_pretty_json,
    AttachOutput, DaemonStopOutput, DaemonStoppedOutput, ForgetReverifyOutput, InitOutput,
    RewindOutput, SyncOutput, SyncResult, TeamCreateOutput, TeamExportOutput,
};
use crate::tui::{self, Theme};

/// How long a request may take before the command says what it is waiting for.
const SLOW_REQUEST: Duration = Duration::from_secs(3);
/// How long `rly daemon stop` waits for the end: a little more than all the limits together that
/// `rlyd` has for its own waits when it stops (60 s of them for closing the database).
const STOP_LIMIT: Duration = Duration::from_secs(120);
/// How long `rly up` waits for an `rlyd` that is closing already.
const PREDECESSOR_LIMIT: Duration = Duration::from_secs(30);
/// How long a new `rlyd` may take to serve. It waits about 20 s itself when the one before it has
/// the database locked.
const START_LIMIT: Duration = Duration::from_secs(30);
/// The same once it has ended: another `rly up` may have started the one that serves.
const START_LIMIT_ENDED: Duration = Duration::from_secs(5);

pub async fn dispatch(cli: Cli) -> Result<String> {
    let json = cli.json;

    // `rly hook` must never fail a user session even outside a Git repository.
    if let Commands::Hook(hook_args) = cli.command {
        return match hook_args.command {
            HookCommand::PreEdit(args) => cmd_hook_pre_edit(cli.repo.as_deref(), &args, json).await,
            HookCommand::PostEdit(args) => {
                cmd_hook_post_edit(cli.repo.as_deref(), &args).await;
                Ok(String::new())
            }
        };
    }

    let repo_root = resolve_repo_root(cli.repo.as_deref())?;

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
                WsCommand::Sync(args) => {
                    let request = WorkspaceSyncRequest {
                        workspace: args.workspace,
                        onto: args.onto,
                    };
                    // A live daemon knows whose workspace it is, and keeps checkpoints out.
                    let synced = match DaemonHttpClient::caller_connect_if_live(&repo_root).await? {
                        Some(client) => {
                            let what = format!("sync workspace {}", request.workspace);
                            say_if_slow(&what, client.sync_workspace(&request)).await?
                        }
                        None => {
                            let git = GitCliPlumbing::new(&repo_root)?;
                            ws_sync_with(&request, &store, &git, &config)?
                        }
                    };
                    if json {
                        to_pretty_json(&synced)
                    } else {
                        Ok(format_workspace_sync(&synced))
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
            // A live daemon owns checkpoints: it gates ready ones and self-heals failures.
            let node = match DaemonHttpClient::caller_connect_if_live(&repo_root).await? {
                Some(client) => {
                    client
                        .checkpoint(&checkpoint_request(&args, &store)?)
                        .await?
                        .node
                }
                None => checkpoint_with(&args, &store, &GitCliPlumbing::new(&repo_root)?)?,
            };
            if json {
                to_pretty_json(&node)
            } else {
                Ok(format_checkpoint(&node))
            }
        }
        Commands::Rewind(args) => {
            require_initialized(&repo_root)?;
            let store = SqliteStateStore::open(&relay_db_path(&repo_root))?;
            // A live daemon knows whose workspace it is, and tells its clients about the change.
            let out = match DaemonHttpClient::caller_connect_if_live(&repo_root).await? {
                Some(client) => rewind_by_daemon(&args, &store, &client).await?,
                None => rewind_with(&args, &store, &GitCliPlumbing::new(&repo_root)?)?,
            };
            if json {
                to_pretty_json(&out)
            } else {
                Ok(format_rewind(&out))
            }
        }
        Commands::Fork(args) => {
            require_initialized(&repo_root)?;
            let store = SqliteStateStore::open(&relay_db_path(&repo_root))?;
            let (ws, source_name) =
                match DaemonHttpClient::caller_connect_if_live(&repo_root).await? {
                    Some(client) => fork_by_daemon(&args, &store, &client).await?,
                    None => {
                        let git = GitCliPlumbing::new(&repo_root)?;
                        let config = load_config(&repo_root)?;
                        let driver = default_workspace_driver(&repo_root);
                        fork_with(&repo_root, &args, &store, &git, driver.as_ref(), &config)?
                    }
                };
            if json {
                to_pretty_json(&ws)
            } else {
                Ok(format_workspace_created(&ws, Some(&source_name)))
            }
        }
        Commands::Gate(GateArgs {
            command: GateCommand::Heal,
        }) => cmd_gate_heal(&repo_root, json).await,
        Commands::Gate(GateArgs {
            command:
                GateCommand::Run(GateRunArgs {
                    forget_reverify: true,
                }),
        }) => {
            require_initialized(&repo_root)?;
            // The requests are in the store only, so a running daemon need not be asked.
            let store = SqliteStateStore::open(&relay_db_path(&repo_root))?;
            let forgotten = rly_gate::forget_reverify_requests(&store)?;
            if json {
                to_pretty_json(&ForgetReverifyOutput { forgotten })
            } else {
                Ok(format_forget_reverify(forgotten))
            }
        }
        Commands::Gate(gate_args) => {
            require_initialized(&repo_root)?;
            // A live daemon owns `.relay/shadow`; a second engine would compete for it.
            if matches!(gate_args.command, GateCommand::Run(_)) {
                let live = DaemonHttpClient::operator_connect_if_live(&repo_root).await?;
                if let Some(client) = live {
                    return render_gate_run(&client.gate_run().await?, json);
                }
            } else {
                let live = DaemonHttpClient::caller_connect_if_live(&repo_root).await?;
                if let Some(client) = live {
                    return render_gate_status(&client.gate_status().await?, json);
                }
            }
            let store: Arc<dyn StateStore> =
                Arc::new(SqliteStateStore::open(&relay_db_path(&repo_root))?);
            let git: Arc<dyn GitPlumbing> = Arc::new(GitCliPlumbing::new(&repo_root)?);
            let config = load_config(&repo_root)?;
            let engine = ShadowGateEngine::new(&repo_root, store, git, config);

            match gate_args.command {
                GateCommand::Run(_) => render_gate_run(&gate_run_with(&engine)?, json),
                GateCommand::Status => render_gate_status(&gate_status_with(&engine)?, json),
                GateCommand::Heal => unreachable!("handled above"),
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
            // A live daemon may be moving shadow-main, so it does the promote between gate runs.
            let result = match DaemonHttpClient::operator_connect_if_live(&repo_root).await? {
                Some(client) => client.promote(&promote_request(&args)).await,
                None => {
                    let store = Arc::new(SqliteStateStore::open(&relay_db_path(&repo_root))?);
                    let git: Arc<dyn GitPlumbing> = Arc::new(GitCliPlumbing::new(&repo_root)?);
                    let config = load_config(&repo_root)?;
                    let store_dyn: Arc<dyn StateStore> = store.clone();
                    let engine = ShadowGateEngine::new(&repo_root, store_dyn, git, config);
                    promote_with(&args, store.as_ref(), &engine)
                }
            }
            .map_err(explain_promote_refusal)?;
            if json {
                to_pretty_json(&result)
            } else {
                Ok(format_promote(&result))
            }
        }
        Commands::Sync => {
            require_initialized(&repo_root)?;
            let store = SqliteStateStore::open(&relay_db_path(&repo_root))?;
            let git = GitCliPlumbing::new(&repo_root)?;
            let out = sync_output(rly_gate::sync_checkout_again(&store, &git)?)?;
            if json {
                to_pretty_json(&out)
            } else {
                Ok(format_sync(&out))
            }
        }
        Commands::Up(args) => cmd_up(&repo_root, &args, json).await,
        Commands::Daemon(daemon_args) => cmd_daemon(&repo_root, daemon_args.command, json).await,
        Commands::Team(team_args) => match team_args.command {
            TeamCommand::List => cmd_team_list(&repo_root, json).await,
            TeamCommand::Create(args) => cmd_team_create(&repo_root, &args, json),
            TeamCommand::Export(args) => cmd_team_export(&repo_root, &args, json).await,
        },
        Commands::Run(args) => cmd_run(&repo_root, &args, json).await,
        Commands::Attach(args) => cmd_attach(&repo_root, &args, json).await,
        Commands::Tui(args) => cmd_tui(&repo_root, &args, json).await,
        Commands::Ui(args) => cmd_ui(&repo_root, &args, json).await,
        Commands::Handoff(args) => cmd_handoff(&repo_root, &args, json).await,
        Commands::Compute(args) => cmd_compute(&repo_root, &args, json).await,
        Commands::Approvals(args) => cmd_approvals(&repo_root, &args, json).await,
        Commands::Bus(bus_args) => match bus_args.command {
            BusCommand::Send(args) => cmd_bus_send(&repo_root, &args, json).await,
            BusCommand::Read(args) => cmd_bus_read(&repo_root, &args, json).await,
        },
        Commands::Mcp(mcp_args) => match mcp_args.command {
            McpCommand::Serve(args) => cmd_mcp_serve(&repo_root, &args).await,
        },
        Commands::Leases(args) => cmd_leases(&repo_root, args, json).await,
        Commands::Alerts(args) => cmd_alerts(&repo_root, &args, json).await,
        Commands::Hook(_) => unreachable!("handled above"),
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
    ensure_supported_git()?;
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

/// Where the new workspace `name` goes. Not into the folder of another one, which the store
/// does not see when the name is one that only the file system knows the folder by.
fn new_workspace_path(repo_root: &Path, store: &dyn StateStore, name: &str) -> Result<PathBuf> {
    let path = workspaces_dir(repo_root).join(name);
    match rly_core::workspace_in_folder(store, &path)? {
        Some(taken) => Err(RlyError::WorkspaceAlreadyExists(taken.name)),
        None => Ok(path),
    }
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
    let ws_path = new_workspace_path(repo_root, store, &args.name)?;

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

/// `rly ws sync` without a daemon.
fn ws_sync_with(
    request: &WorkspaceSyncRequest,
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    config: &RelayConfig,
) -> Result<WorkspaceSyncResponse> {
    let synced = rly_gate::sync_workspace(store, git, config, request)?;
    for left_out in git.checkpoint_left_out(&synced.workspace_id) {
        eprintln!("warning: left out of the checkpoint: {left_out}");
    }
    if let (Some(_), Some(ws)) = (&synced.state_id, store.get_workspace(&synced.workspace_id)?) {
        relink_dependencies(git, &ws.path, "sync");
    }
    Ok(synced)
}

/// Link the dependencies of a workspace again whose files were just written (`KNOWN-LIMITS.md`
/// 6.14 d). `what` wrote them, and is done either way.
fn relink_dependencies(git: &dyn GitPlumbing, workspace: &Path, what: &str) {
    let relinked = load_config(git.repo_root())
        .and_then(|config| rly_core::relink_dependencies(git.repo_root(), workspace, &config));
    if let Err(err) = relinked {
        eprintln!("warning: cannot link dependencies after the {what}: {err}");
    }
}

/// A checkout that stays behind is an error.
fn sync_output(retry: CheckoutRetry) -> Result<SyncOutput> {
    let (result, branch, commit) = match retry {
        CheckoutRetry::NothingPending => (SyncResult::NothingToDo, None, None),
        CheckoutRetry::Synced { branch, commit } => {
            (SyncResult::Synced, Some(branch), Some(commit))
        }
        CheckoutRetry::MovedOn { branch } => (SyncResult::MovedOn, Some(branch), None),
        CheckoutRetry::NotCheckedOut { branch } => {
            return Err(RlyError::InvalidArgument(format!(
                "the checkout that a promote left behind is that of `{branch}`, which is not \
                 checked out now. Nothing was changed. Next: `git switch {branch}`, then `rly \
                 sync` again"
            )))
        }
    };
    Ok(SyncOutput {
        result,
        branch,
        commit,
    })
}

fn render_gate_run(outcome: &GateRunOutcome, json: bool) -> Result<String> {
    if json {
        to_pretty_json(outcome)
    } else {
        Ok(format_gate_run(outcome))
    }
}

fn render_gate_status(status: &GateStatus, json: bool) -> Result<String> {
    if json {
        to_pretty_json(status)
    } else {
        Ok(format_gate_status(status))
    }
}

/// Daemon request equivalent to [`checkpoint_with`]. The API takes a whole compute profile, so
/// partial `--cli/--model/--effort` overrides are completed from the workspace record.
fn checkpoint_request(
    args: &CheckpointArgs,
    store: &dyn StateStore,
) -> Result<CheckpointApiRequest> {
    let compute = if args.cli.is_some() || args.model.is_some() || args.effort.is_some() {
        let ws = store
            .get_workspace(&args.ws)?
            .ok_or_else(|| RlyError::WorkspaceNotFound(args.ws.clone()))?;
        Some(ComputeProfile {
            cli: args.cli.clone().unwrap_or(ws.compute.cli),
            model: args.model.clone().unwrap_or(ws.compute.model),
            effort: args.effort.unwrap_or(ws.compute.effort),
        })
    } else {
        None
    };
    Ok(CheckpointApiRequest {
        workspace: args.ws.clone(),
        summary: args.message.clone(),
        ready_for_gate: args.ready,
        agent_id: args.agent.clone(),
        compute,
    })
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
    // `KNOWN-LIMITS.md` 6.14: the checkpoint is verified without these.
    for left_out in git.checkpoint_left_out(&ws.id) {
        eprintln!("warning: left out of the checkpoint: {left_out}");
    }
    let verification = if args.ready {
        VerificationState::Queued
    } else {
        VerificationState::Unverified
    };

    let node = StateNode {
        id: state_id,
        git_tree_sha,
        // The store takes the workspace's head as it is then.
        parents: Vec::new(),
        workspace_id: ws.id,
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

    store.append_state_node(&node)
}

/// The workspace that `args` name and the state it goes back to.
fn rewind_target(
    args: &RewindArgs,
    store: &dyn StateStore,
) -> Result<(WorkspaceRecord, StateNode)> {
    let ws = store
        .get_workspace(&args.ws)?
        .ok_or_else(|| RlyError::WorkspaceNotFound(args.ws.clone()))?;

    let node = store
        .get_state_node(&args.state_id)?
        .ok_or_else(|| RlyError::StateNodeNotFound(args.state_id.clone()))?;
    Ok((ws, node))
}

fn rewind_output(ws: WorkspaceRecord, node: StateNode) -> RewindOutput {
    RewindOutput {
        workspace_id: ws.id,
        workspace_name: ws.name,
        previous_head_state_id: ws.head_state_id,
        state_id: node.id,
        git_tree_sha: node.git_tree_sha,
        intent: node.intent,
    }
}

pub fn rewind_with(
    args: &RewindArgs,
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
) -> Result<RewindOutput> {
    let (ws, node) = rewind_target(args, store)?;
    git.rewind_tree(&ws.id, &ws.path, &node.git_tree_sha)?;
    relink_dependencies(git, &ws.path, "rewind");
    store.update_workspace_head(&ws.id, Some(&node.id))?;
    Ok(rewind_output(ws, node))
}

/// [`rewind_with`] through a running daemon. The store only fills in what its answer leaves out.
async fn rewind_by_daemon(
    args: &RewindArgs,
    store: &dyn StateStore,
    client: &DaemonHttpClient,
) -> Result<RewindOutput> {
    let (ws, node) = rewind_target(args, store)?;
    client
        .rewind(&RewindApiRequest {
            workspace: ws.id.clone(),
            state_id: node.id.clone(),
        })
        .await?;
    Ok(rewind_output(ws, node))
}

/// The workspace that `args` fork, if the new name can be used.
fn fork_source(args: &ForkArgs, store: &dyn StateStore) -> Result<WorkspaceRecord> {
    validate_workspace_name(&args.new_name)?;

    if store.get_workspace(&args.new_name)?.is_some() {
        return Err(RlyError::WorkspaceAlreadyExists(args.new_name.clone()));
    }

    store
        .get_workspace(&args.ws)?
        .ok_or_else(|| RlyError::WorkspaceNotFound(args.ws.clone()))
}

fn fork_compute(args: &ForkArgs, source: &WorkspaceRecord) -> ComputeProfile {
    let of_source = &source.compute;
    ComputeProfile {
        cli: args.cli.clone().unwrap_or_else(|| of_source.cli.clone()),
        model: args
            .model
            .clone()
            .unwrap_or_else(|| of_source.model.clone()),
        effort: args.effort.unwrap_or(of_source.effort),
    }
}

/// [`fork_with`] through a running daemon.
async fn fork_by_daemon(
    args: &ForkArgs,
    store: &dyn StateStore,
    client: &DaemonHttpClient,
) -> Result<(WorkspaceRecord, String)> {
    let source = fork_source(args, store)?;
    // Only a compute that was asked for is sent: an agent may need an approval for one.
    let other_compute = args.cli.is_some() || args.model.is_some() || args.effort.is_some();
    let forked = client
        .fork(&ForkApiRequest {
            workspace: source.id.clone(),
            new_name: args.new_name.clone(),
            agent_id: args.agent.clone(),
            role: args.role,
            compute: other_compute.then(|| fork_compute(args, &source)),
        })
        .await?;
    Ok((forked, source.name))
}

pub fn fork_with(
    repo_root: &Path,
    args: &ForkArgs,
    store: &dyn StateStore,
    git: &dyn GitPlumbing,
    driver: &dyn WorkspaceDriver,
    config: &RelayConfig,
) -> Result<(WorkspaceRecord, String)> {
    let source = fork_source(args, store)?;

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
    let new_path = new_workspace_path(repo_root, store, &args.new_name)?;

    driver.materialize(repo_root, &new_path, &tree_sha, git, config)?;

    let forked = WorkspaceRecord {
        id: args.new_name.clone(),
        name: args.new_name.clone(),
        path: new_path,
        agent_id: args.agent.clone().unwrap_or_else(|| args.new_name.clone()),
        role: args.role.unwrap_or(source.role),
        compute: fork_compute(args, &source),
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

/// Daemon request equivalent to [`promote_with`].
fn promote_request(args: &PromoteArgs) -> PromoteApiRequest {
    PromoteApiRequest {
        workspace: args.ws.clone(),
        target_branch: args.branch.clone(),
        team_blueprint: args.team.clone(),
        commit_message: args.message.clone(),
        allow_config_change: args.allow_config_change,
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
        allow_config_change: args.allow_config_change,
    };
    compiler.promote(&req)
}

// ---------------------------------------------------------------------------
// Slice 2 command implementations
// ---------------------------------------------------------------------------

/// Operator client for commands that only make sense against a live daemon.
async fn operator_client(repo_root: &Path) -> Result<DaemonHttpClient> {
    DaemonHttpClient::operator_connect_if_live(repo_root)
        .await?
        .ok_or_else(|| no_daemon(repo_root))
}

/// Like [`operator_client`], for commands that an agent may use too: in an agent's session it
/// holds that agent's own token.
async fn caller_client(repo_root: &Path) -> Result<DaemonHttpClient> {
    DaemonHttpClient::caller_connect_if_live(repo_root)
        .await?
        .ok_or_else(|| no_daemon(repo_root))
}

/// Wait for `request`, in which `rlyd` is to do `what`. When that takes a while, say so on stderr:
/// such a request may take minutes, and a silent command looks like one that hangs.
async fn say_if_slow<T>(what: &str, request: impl Future<Output = T>) -> T {
    let notice = format!("waiting for rlyd to {what} (this can take some minutes) ...");
    notice_if_slow(&notice, request).await
}

async fn notice_if_slow<T>(notice: &str, work: impl Future<Output = T>) -> T {
    let mut work = std::pin::pin!(work);
    if let Ok(done) = tokio::time::timeout(SLOW_REQUEST, work.as_mut()).await {
        return done;
    }
    eprintln!("{notice}");
    work.await
}

/// Where an `rlyd` says what it waits for.
const DAEMON_LOG_HINT: &str = "its log says what it waits for (.relay/rlyd.log, if `rly up` \
                               started it)";

/// Wait until the `rlyd` with process id `pid` has closed the database: then it removes
/// `.relay/daemon.json`, or has ended, or another one has written its own. `false` when that takes
/// longer than `limit`.
async fn daemon_closed(repo_root: &Path, pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        // Windows may refuse to read a file that is just being removed.
        if let Ok(lock) = rly_daemon::read_live_daemon_lock(repo_root) {
            if lock.is_none_or(|lock| lock.pid != pid) {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The second half of `rly daemon stop`, after `rlyd` has accepted the request.
async fn wait_for_stop(repo_root: &Path, pid: u32, limit: Duration) -> Result<()> {
    let notice =
        format!("waiting for rlyd (pid {pid}) to end its work and close the database; {DAEMON_LOG_HINT} ...");
    if notice_if_slow(&notice, daemon_closed(repo_root, pid, limit)).await {
        return Ok(());
    }
    Err(RlyError::Daemon(format!(
        "rlyd (pid {pid}) has accepted the stop, but is still closing after {} s; \
         {DAEMON_LOG_HINT}. Until it has ended, no other rlyd can start here",
        limit.as_secs()
    )))
}

/// The daemon for `rly up`, or `None` when one is to be started. One that is closing is waited
/// for: it does not listen any more, but still uses the database.
async fn daemon_for_up(repo_root: &Path, limit: Duration) -> Result<Option<DaemonHttpClient>> {
    let err = match DaemonHttpClient::operator_connect_if_live(repo_root).await {
        Err(err) => err,
        connected => return connected,
    };
    if !daemon_lock_path(repo_root).exists() {
        return Ok(None);
    }
    let Some(pid) = closing_daemon(repo_root)? else {
        return Err(err);
    };
    // At once: finding this out has taken some seconds already.
    eprintln!(
        "waiting for the rlyd before this one (pid {pid}) to close the database; {DAEMON_LOG_HINT} ..."
    );
    if daemon_closed(repo_root, pid, limit).await {
        return DaemonHttpClient::operator_connect_if_live(repo_root).await;
    }
    Err(RlyError::Daemon(format!(
        "the rlyd before this one (pid {pid}) does not listen any more, but is still there after \
         {} s, so nothing was started; {DAEMON_LOG_HINT}. Next: try again when it has ended. If \
         process {pid} is not rlyd, delete {}",
        limit.as_secs(),
        daemon_lock_path(repo_root).display()
    )))
}

/// The process id of an `rlyd` of this repository that lives and does not listen.
fn closing_daemon(repo_root: &Path) -> Result<Option<u32>> {
    let Some(lock) = rly_daemon::read_live_daemon_lock(repo_root)? else {
        return Ok(None);
    };
    // In a copy of a repository, `daemon.json` is of the daemon of the original.
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
    let ours = canonical(&lock.repo_root) == canonical(repo_root);
    let listens = rly_daemon::lock::other_daemon(repo_root)?.is_some();
    Ok((ours && !listens).then_some(lock.pid))
}

fn no_daemon(repo_root: &Path) -> RlyError {
    RlyError::Daemon(format!(
        "no rlyd is running for {}; start it with `rly daemon serve` or `rly up`",
        repo_root.display()
    ))
}

async fn cmd_leases(repo_root: &Path, args: LeasesArgs, json: bool) -> Result<String> {
    let LeasesArgs { command, filter } = args;
    let filter = match command {
        None => filter,
        Some(_) if filter != LeasesFilterArgs::default() => {
            return Err(RlyError::InvalidArgument(
                "put filters after the `rly leases` subcommand".to_string(),
            ));
        }
        Some(LeasesCommand::List(filter)) => filter,
        Some(LeasesCommand::Touch(touch)) => {
            let client = caller_client(repo_root).await?;
            let resp = client
                .lease_touch(&LeaseTouchRequest {
                    workspace: touch.workspace,
                    file_path: touch.file,
                })
                .await?;
            return if json {
                to_pretty_json(&resp)
            } else {
                Ok(format_lease_touch(&resp))
            };
        }
        Some(LeasesCommand::Release(release)) => {
            let client = caller_client(repo_root).await?;
            let resp = client
                .lease_release(&LeaseReleaseRequest {
                    workspace: release.workspace.clone(),
                    file_path: release.file,
                })
                .await?;
            return if json {
                to_pretty_json(&resp)
            } else {
                Ok(format_lease_release(&release.workspace, &resp))
            };
        }
    };

    let resp = caller_client(repo_root)
        .await?
        .leases(&LeasesQuery {
            workspace: filter.workspace,
            agent_id: filter.agent,
            file_path: filter.file,
        })
        .await?;
    if json {
        to_pretty_json(&resp)
    } else {
        Ok(format_leases(&resp.leases))
    }
}

async fn cmd_alerts(repo_root: &Path, args: &AlertsArgs, json: bool) -> Result<String> {
    let alerts = caller_client(repo_root)
        .await?
        .alerts(&AlertsQuery {
            agent_id: args.agent.clone(),
            since_id: args.since.clone(),
        })
        .await?;
    if json {
        to_pretty_json(&alerts)
    } else {
        Ok(format_alerts(&alerts))
    }
}

async fn cmd_gate_heal(repo_root: &Path, json: bool) -> Result<String> {
    let heal = caller_client(repo_root).await?.gate_heal().await?;
    if json {
        to_pretty_json(&heal)
    } else {
        Ok(format_self_heal(&heal))
    }
}

async fn cmd_up(repo_root: &Path, args: &UpArgs, json: bool) -> Result<String> {
    require_initialized(repo_root)?;
    // Validate blueprint exists before starting/calling daemon.
    let _blueprint = load_team_blueprint(repo_root, &args.team)?;

    if args.foreground {
        ensure_supported_git()?;
        let cfg = DaemonConfig {
            repo_root: repo_root.to_path_buf(),
            host: DEFAULT_DAEMON_HOST.to_string(),
            port: args.port,
            team: Some(args.team.clone()),
            operator_dir: None,
        };
        rly_daemon::run_daemon_forever(cfg).await?;
        return Ok(String::new());
    }

    let client = match daemon_for_up(repo_root, PREDECESSOR_LIMIT).await? {
        Some(c) => c,
        None => spawn_background_daemon_and_wait(repo_root, args.port).await?,
    };

    let resp = client
        .team_up(&TeamUpRequest {
            team_name: args.team.clone(),
            initial_objective: None,
            cli_binary_overrides: BTreeMap::new(),
            dry_run: args.dry_run,
        })
        .await?;

    if json {
        to_pretty_json(&resp)
    } else {
        Ok(format_team_up(&resp))
    }
}

async fn spawn_background_daemon_and_wait(repo_root: &Path, port: u16) -> Result<DaemonHttpClient> {
    // The background daemon's own error would go nowhere.
    ensure_supported_git()?;
    let current_exe = std::env::current_exe()?;
    let sibling_rlyd = current_exe.with_file_name(if cfg!(windows) { "rlyd.exe" } else { "rlyd" });

    let mut cmd = if sibling_rlyd.is_file() {
        let mut c = Command::new(&sibling_rlyd);
        c.arg("--repo")
            .arg(repo_root)
            .arg("--port")
            .arg(port.to_string());
        c
    } else {
        let mut c = Command::new(&current_exe);
        c.arg("--repo")
            .arg(repo_root)
            .arg("daemon")
            .arg("serve")
            .arg("--port")
            .arg(port.to_string());
        c
    };

    // It serves every agent, so it must not pass on the token of the one that started it.
    cmd.env_remove(ENV_AGENT_TOKEN)
        .stdin(std::process::Stdio::null());
    let log_path = daemon_log_path(repo_root);
    let log = open_daemon_log(&log_path);
    for stream in [Command::stdout, Command::stderr] {
        let to = log.as_ref().and_then(|file| file.try_clone().ok());
        stream(
            &mut cmd,
            to.map_or_else(std::process::Stdio::null, Into::into),
        );
    }
    // The terminal that `rly up` was typed in may close; `rlyd` stops on `SIGHUP`.
    rly_runtime::detach_from_terminal(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| RlyError::Daemon(format!("failed to launch background `rlyd`: {e}")))?;

    let started = async {
        let begun = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let ended = child.try_wait().ok().flatten();
            let last_error = match DaemonHttpClient::operator_connect_if_live(repo_root).await {
                Ok(Some(client)) => return Ok(client),
                Ok(None) => None,
                Err(err) => Some(err),
            };
            let limit = match ended {
                Some(_) => START_LIMIT_ENDED,
                None => START_LIMIT,
            };
            if begun.elapsed() >= limit {
                return Err((last_error, ended));
            }
        }
    };
    let notice = format!(
        "waiting for rlyd to start; its output is in {}",
        log_path.display()
    );
    let (last_error, ended) = match notice_if_slow(&notice, started).await {
        Ok(client) => return Ok(client),
        Err(failed) => failed,
    };

    // It runs, but this process cannot use it: that says more than the time that passed.
    Err(last_error.unwrap_or_else(|| {
        let see = match log {
            Some(_) => format!(". Its output is in {}", log_path.display()),
            None => String::new(),
        };
        RlyError::Daemon(match ended {
            Some(status) => format!("`rlyd` ended before it could serve ({status}){see}"),
            None => format!("timed out waiting for `rlyd` to become healthy on port {port}{see}"),
        })
    }))
}

/// A log is not worth more than this; the file before it is kept once, as `rlyd.log.old`.
const DAEMON_LOG_MAX_BYTES: u64 = 1024 * 1024;

/// The file a background `rlyd` appends its output to, for the user alone. `None` if it cannot
/// be had: the daemon starts all the same, with its output discarded as before.
fn open_daemon_log(path: &Path) -> Option<std::fs::File> {
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > DAEMON_LOG_MAX_BYTES) {
        let mut old = path.as_os_str().to_owned();
        old.push(".old");
        let _ = std::fs::rename(path, old);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    // What agents say and do is in it.
    rly_core::restrict_to_owner(path).ok()?;
    Some(file)
}

async fn cmd_daemon(repo_root: &Path, command: DaemonCommand, json: bool) -> Result<String> {
    match command {
        DaemonCommand::Status => {
            if let Some(client) = DaemonHttpClient::caller_connect_if_live(repo_root).await? {
                let status = client.status().await?;
                if json {
                    to_pretty_json(&status)
                } else {
                    // Best effort: an older daemon may lack the Slice 3 routes.
                    let leases = client.leases(&LeasesQuery::default()).await.ok();
                    let heal = client.gate_heal().await.ok();
                    let mut text = format_daemon_status(&status);
                    let summary = format_semantic_summary(leases.as_ref(), heal.as_ref());
                    if !summary.is_empty() {
                        text.push('\n');
                        text.push_str(&summary);
                    }
                    Ok(text)
                }
            } else {
                let out = DaemonStoppedOutput {
                    running: false,
                    repo_root: repo_root.to_path_buf(),
                    lock_path: daemon_lock_path(repo_root),
                };
                if json {
                    to_pretty_json(&out)
                } else {
                    Ok(format_daemon_stopped(&out))
                }
            }
        }
        DaemonCommand::Stop => {
            let client = operator_client(repo_root).await?;
            let lock = client.lock_info().clone();
            let _ = client.shutdown().await?;
            wait_for_stop(repo_root, lock.pid, STOP_LIMIT).await?;
            let out = DaemonStopOutput {
                stopped: true,
                pid: lock.pid,
                host: lock.host,
                port: lock.port,
            };
            if json {
                to_pretty_json(&out)
            } else {
                Ok(format_daemon_stop(&out))
            }
        }
        DaemonCommand::Serve(args) => {
            require_initialized(repo_root)?;
            ensure_supported_git()?;
            let cfg = DaemonConfig {
                repo_root: repo_root.to_path_buf(),
                host: args.host,
                port: args.port,
                team: args.team,
                operator_dir: None,
            };
            rly_daemon::run_daemon_forever(cfg).await?;
            Ok(String::new())
        }
    }
}

async fn cmd_team_list(repo_root: &Path, json: bool) -> Result<String> {
    let blueprints =
        if let Some(client) = DaemonHttpClient::operator_connect_if_live(repo_root).await? {
            client.teams_list().await?
        } else {
            list_team_blueprints(repo_root)?
        };
    if json {
        to_pretty_json(&blueprints)
    } else {
        Ok(format_team_list(&blueprints))
    }
}

fn cmd_team_create(repo_root: &Path, args: &TeamCreateArgs, json: bool) -> Result<String> {
    let out = team_create_local(repo_root, args)?;
    if json {
        to_pretty_json(&out)
    } else {
        Ok(format_team_created(&out))
    }
}

/// Heads every blueprint that `rly team create` writes.
const BLUEPRINT_NOTE: &str = "\
# A headless `claude` agent cannot edit files by default. To allow it, add this line to its
# [[agents]] table (values: accept-edits, auto, plan):
# permission_mode = \"accept-edits\"
# An `agy` agent can edit files without it, but only in its workspace. `auto` is ignored for `agy`
# unless relay.toml has `confine = false` under [agents.agy], or rlyd was started with
# RLY_AGY_CONFINE=off.
";

pub fn team_create_local(repo_root: &Path, args: &TeamCreateArgs) -> Result<TeamCreateOutput> {
    let trimmed = args.name.trim();
    if trimmed.is_empty() {
        return Err(RlyError::InvalidArgument(
            "team blueprint name cannot be empty".to_string(),
        ));
    }
    let slug = slugify_team_name(trimmed);
    let mode: GovernanceMode = args.mode.into();
    let description = args
        .description
        .clone()
        .unwrap_or_else(|| format!("Relay team blueprint `{trimmed}`"));

    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: trimmed.to_string(),
            description,
            mode,
        },
        agents: vec![
            TeamAgentSpec {
                permission_mode: None,
                name: "lead".to_string(),
                role: AgentRole::Lead,
                cli: "claude".to_string(),
                default_model: "opus".to_string(),
                default_effort: EffortLevel::High,
                can_spawn: true,
                can_adjust_compute: true,
                persistent: true,
                context_policy: Some(ContextPolicy {
                    warn_at: 0.70,
                    compact_at: 0.85,
                    strategy: "auto_handoff_respawn".to_string(),
                }),
            },
            TeamAgentSpec {
                permission_mode: None,
                name: "worker-1".to_string(),
                role: AgentRole::Worker,
                cli: "claude".to_string(),
                default_model: "sonnet".to_string(),
                default_effort: EffortLevel::Medium,
                can_spawn: false,
                can_adjust_compute: false,
                persistent: true,
                context_policy: Some(ContextPolicy {
                    warn_at: 0.70,
                    compact_at: 0.85,
                    strategy: "auto_handoff_respawn".to_string(),
                }),
            },
            TeamAgentSpec {
                permission_mode: None,
                name: "verifier-1".to_string(),
                role: AgentRole::Verifier,
                cli: "agy".to_string(),
                default_model: "gemini-4-neon-high".to_string(),
                default_effort: EffortLevel::High,
                can_spawn: false,
                can_adjust_compute: false,
                persistent: true,
                context_policy: None,
            },
        ],
    };

    let path = save_team_blueprint(repo_root, &slug, &blueprint)?;
    let toml = std::fs::read_to_string(&path)?;
    std::fs::write(&path, format!("{BLUEPRINT_NOTE}\n{toml}"))?;
    Ok(TeamCreateOutput { path, blueprint })
}

fn slugify_team_name(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "team".to_string()
    } else {
        trimmed
    }
}

async fn cmd_team_export(repo_root: &Path, args: &TeamExportArgs, json: bool) -> Result<String> {
    let blueprint =
        if let Some(client) = DaemonHttpClient::operator_connect_if_live(repo_root).await? {
            let teams = client.teams_list().await?;
            teams
                .into_iter()
                .find(|bp| bp.team.name.eq_ignore_ascii_case(&args.name))
                .map(Ok)
                .unwrap_or_else(|| load_team_blueprint(repo_root, &args.name))?
        } else {
            load_team_blueprint(repo_root, &args.name)?
        };

    let rendered = toml::to_string_pretty(&blueprint)?;
    if let Some(ref output_path) = args.output {
        if let Some(parent) = output_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(output_path, &rendered)?;
    }

    let out = TeamExportOutput {
        name: blueprint.team.name,
        output_path: args.output.clone(),
        toml: rendered,
    };

    if json {
        to_pretty_json(&out)
    } else {
        Ok(format_team_export(&out))
    }
}

async fn cmd_run(repo_root: &Path, args: &RunArgs, json: bool) -> Result<String> {
    require_initialized(repo_root)?;
    let extra_args = match &args.permission_mode {
        Some(mode) => permission_mode_args(&args.cli, mode)?,
        None => Vec::new(),
    };
    let client = operator_client(repo_root).await?;

    let name = args.name.clone().unwrap_or_else(|| {
        let short = &new_ulid()[..8].to_ascii_lowercase();
        format!("{}-{short}", args.cli)
    });

    let agent = client
        .spawn_agent(&SpawnAgentRequest {
            name,
            role: args.role,
            cli: args.cli.clone(),
            model: args.model.clone(),
            effort: args.effort,
            mode: AdapterMode::StructuredStream,
            prompt: Some(args.prompt.clone()),
            workspace_name: None,
            cli_binary_override: None,
            extra_args,
            env: BTreeMap::new(),
            dry_run: args.dry_run,
        })
        .await?;

    if json {
        to_pretty_json(&agent)
    } else {
        Ok(format_agent_spawned(&agent))
    }
}

pub fn build_attach_command(
    agent: &rly_core::RuntimeAgentInfo,
    force_resume: bool,
) -> (String, Vec<String>) {
    let program = agent.compute.cli.clone();
    let mut cmd_args = Vec::new();
    if let Some(ref session_id) = agent.session_id {
        if force_resume || !session_id.is_empty() {
            cmd_args.push("--resume".to_string());
            cmd_args.push(session_id.clone());
        }
    }
    (program, cmd_args)
}

async fn cmd_attach(repo_root: &Path, args: &AttachArgs, json: bool) -> Result<String> {
    let client = operator_client(repo_root).await?;
    let agent = client.get_agent(&args.agent_id).await?;
    let (program, cmd_args) = build_attach_command(&agent, args.resume);

    let out = AttachOutput {
        agent_id: agent.agent_id.clone(),
        workspace_id: agent.workspace_id.clone(),
        workspace_path: agent.workspace_path.clone(),
        cli: agent.compute.cli.clone(),
        model: agent.compute.model.clone(),
        session_id: agent.session_id.clone(),
        resume: args.resume || agent.session_id.is_some(),
        program: program.clone(),
        args: cmd_args.clone(),
    };

    if json {
        return to_pretty_json(&out);
    }

    let status = Command::new(&program)
        .args(&cmd_args)
        .current_dir(&agent.workspace_path)
        .env("RLY_AGENT_ID", &agent.agent_id)
        .env("RLY_WORKSPACE_ID", &agent.workspace_id)
        // The token of the agent that ran this command, if one did, is not this agent's.
        .env_remove(ENV_AGENT_TOKEN)
        .status()
        .map_err(|e| {
            RlyError::Runtime(format!(
                "failed to attach to `{}` using `{program}`: {e}",
                agent.agent_id
            ))
        })?;

    if !status.success() {
        return Err(RlyError::Runtime(format!(
            "attached session `{program}` exited with status {status}"
        )));
    }
    Ok(String::new())
}

/// Address of the web page. The token goes into the fragment, which browsers never send.
fn ui_url(lock: &DaemonLockInfo, with_token: bool) -> String {
    let page = format!("{}{ROUTE_UI}", lock.base_url());
    if !with_token {
        return page;
    }
    let token: String = lock
        .token
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect();
    format!("{page}#token={token}")
}

async fn cmd_ui(repo_root: &Path, args: &UiArgs, json: bool) -> Result<String> {
    let client = operator_client(repo_root).await?;
    let redirect_dir = browser::redirect_dir(client.operator_file());
    if let Some(dir) = &redirect_dir {
        browser::remove_leftovers(dir, REDIRECT_LIFETIME);
    }
    let url = ui_url(client.lock_info(), !args.no_token);
    let mut text = if json {
        to_pretty_json(&BTreeMap::from([("url", &url)]))?
    } else if args.no_token {
        url.clone()
    } else {
        format!(
            "{url}\nThis link carries the operator token, which gives full control of rlyd: do not \
             share it."
        )
    };
    if !args.open {
        return Ok(text);
    }
    if args.no_token {
        browser::open(&url)?;
        return Ok(text);
    }

    let redirect = redirect_dir.and_then(|dir| RedirectFile::create(&dir, &url).ok());
    let Some(redirect) = redirect else {
        browser::open(ui_url(client.lock_info(), false))?;
        if !json {
            text.push_str(
                "\nThe browser opens the page without the token, because other users could read it \
                 from the command line. Open the link above, or enter its token on the page.",
            );
        }
        return Ok(text);
    };
    browser::open(redirect.path())?;
    println!("{text}");
    if !json {
        println!(
            "Opening it in the browser. This command ends in {} s, when it deletes the temporary \
             file that leads the browser there.",
            REDIRECT_LIFETIME.as_secs()
        );
    }
    // Ctrl+C only shortens the wait: the file is deleted either way.
    tokio::select! {
        () = tokio::time::sleep(REDIRECT_LIFETIME) => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    Ok(String::new())
}

async fn cmd_tui(repo_root: &Path, args: &TuiArgs, json: bool) -> Result<String> {
    let client = operator_client(repo_root).await?;
    let theme = Theme {
        ascii: args.ascii,
        // https://no-color.org: any non-empty value.
        color: std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()),
    };
    if args.snapshot {
        let (frame, snapshot) =
            tui::snapshot(repo_root, client, theme, args.width, args.height).await?;
        return if json {
            to_pretty_json(&snapshot)
        } else {
            Ok(frame.trim_end_matches('\n').to_string())
        };
    }
    let root = repo_root.to_path_buf();
    let attach = move |runtime: &tokio::runtime::Handle, agent_id: &str| {
        let args = AttachArgs {
            agent_id: agent_id.to_string(),
            resume: false,
        };
        runtime.block_on(cmd_attach(&root, &args, false)).map(drop)
    };
    tui::run(repo_root.to_path_buf(), client, theme, attach).await?;
    Ok(String::new())
}

async fn cmd_handoff(repo_root: &Path, args: &HandoffArgs, json: bool) -> Result<String> {
    let client = caller_client(repo_root).await?;
    let trigger = if client.is_own_agent() {
        HandoffTrigger::AgentRequested
    } else {
        HandoffTrigger::UserRequested
    };
    let request = ApiHandoffRequest {
        pinned_objective: args.objective.clone(),
        summary: args.summary.clone(),
        ruled_out_paths: args.ruled_out.clone(),
        next_actions: args.next.clone(),
        trigger: Some(trigger),
        force: args.force,
    };
    let outcome = say_if_slow(
        &format!("hand off {}", args.agent_id),
        client.handoff_agent(&args.agent_id, &request),
    )
    .await?;

    if json {
        to_pretty_json(&outcome)
    } else {
        Ok(format_handoff_outcome(&outcome))
    }
}

async fn cmd_compute(repo_root: &Path, args: &ComputeArgs, json: bool) -> Result<String> {
    if let Some(mode) = &args.permission_mode {
        permission_mode_args(&args.cli, mode)?;
    }
    let client = operator_client(repo_root).await?;
    let request = ApiComputeRequest {
        cli: args.cli.clone(),
        model: args.model.clone(),
        effort: args.effort,
        summary: args.summary.clone(),
        ruled_out_paths: Vec::new(),
        next_actions: Vec::new(),
        cli_binary_override: None,
        force: args.force,
        permission_mode: args.permission_mode.clone(),
    };
    let outcome = say_if_slow(
        &format!("switch {} to {}/{}", args.agent_id, args.cli, args.model),
        client.compute_agent(&args.agent_id, &request),
    )
    .await?;

    if json {
        to_pretty_json(&outcome)
    } else {
        Ok(format_handoff_outcome(&outcome))
    }
}

/// Client for what only the operator may do and an agent may still try: with an agent's own token
/// in the environment the request is made in that agent's name, and `rlyd` refuses it.
async fn approvals_client(repo_root: &Path) -> Result<DaemonHttpClient> {
    if non_empty_env(ENV_AGENT_TOKEN).is_some() {
        caller_client(repo_root).await
    } else {
        operator_client(repo_root).await
    }
}

async fn cmd_approvals(repo_root: &Path, args: &ApprovalsArgs, json: bool) -> Result<String> {
    let client = approvals_client(repo_root).await?;
    // The answered ones are in it too.
    let known = client.list_approvals().await?;
    let (given, approve) = match &args.command {
        None => {
            let waiting: Vec<_> = known.into_iter().filter(|a| !a.resolved).collect();
            return if json {
                to_pretty_json(&waiting)
            } else {
                Ok(format_approvals(&waiting))
            };
        }
        Some(ApprovalsCommand::Approve(answer)) => (&answer.id, true),
        Some(ApprovalsCommand::Reject(answer)) => (&answer.id, false),
    };
    let id = &find_waiting_approval(&known, given)?.id;
    let what = match approve {
        true => format!("carry out what approval {id} asks for"),
        false => format!("reject approval {id}"),
    };
    let request = ResolveApprovalRequest { approve };
    let answer = say_if_slow(&what, client.resolve_approval(id, &request)).await?;
    if json {
        to_pretty_json(&answer)
    } else {
        Ok(format_approval_answer(&answer))
    }
}

/// The waiting approval that `given`, an id or the start of one, means.
fn find_waiting_approval<'a>(
    known: &'a [PendingApproval],
    given: &str,
) -> Result<&'a PendingApproval> {
    let given = given.trim().to_ascii_uppercase();
    let invalid = |why: String| Err(RlyError::InvalidArgument(why));
    if given.is_empty() {
        return invalid("give the id of an approval; `rly approvals` lists them".to_string());
    }
    let (answered, waiting): (Vec<_>, Vec<_>) = known
        .iter()
        .filter(|approval| approval.id.to_ascii_uppercase().starts_with(&given))
        .partition(|approval| approval.resolved);
    match (waiting.as_slice(), answered.as_slice()) {
        ([one], _) => Ok(one),
        ([], []) => invalid(format!(
            "no approval has the id `{given}`; `rly approvals` lists what waits"
        )),
        ([], [one]) => invalid(format!(
            "approval `{}` is already {}",
            one.id,
            if one.approved == Some(true) {
                "approved"
            } else {
                "rejected"
            }
        )),
        ([], _) => invalid(format!(
            "every approval that starts with `{given}` is already answered"
        )),
        (several, _) => {
            let ids: Vec<&str> = several
                .iter()
                .map(|approval| approval.id.as_str())
                .collect();
            invalid(format!(
                "`{given}` is the start of {} waiting approvals, give more of the id: {}",
                ids.len(),
                ids.join(", ")
            ))
        }
    }
}

async fn cmd_bus_send(repo_root: &Path, args: &BusSendArgs, json: bool) -> Result<String> {
    let pinned = args.pin || args.channel == CHANNEL_TEAM_DECISIONS;
    let msg = if let Some(client) = DaemonHttpClient::caller_connect_if_live(repo_root).await? {
        // The daemon refuses an agent's message without a sender: it would pass for the operator's.
        let from_agent = match &args.from {
            None if client.is_own_agent() => non_empty_env("RLY_AGENT_ID"),
            from => from.clone(),
        };
        client
            .bus_send(&BusSendRequest {
                channel: args.channel.clone(),
                body: args.message.clone(),
                from_agent,
                state_node_id: None,
                pinned,
            })
            .await?
    } else {
        require_initialized(repo_root)?;
        let store = SqliteStateStore::open(&relay_db_path(repo_root))?;
        bus_send_local(args, &store)?
    };

    if json {
        to_pretty_json(&msg)
    } else {
        Ok(format_bus_message(&msg))
    }
}

pub fn bus_send_local(args: &BusSendArgs, store: &dyn StateStore) -> Result<AgentMessage> {
    let pinned = args.pin || args.channel == CHANNEL_TEAM_DECISIONS;
    let msg = AgentMessage {
        id: new_ulid(),
        channel: args.channel.clone(),
        from_agent: args.from.clone().unwrap_or_else(|| "operator".to_string()),
        state_node_id: String::new(),
        pinned,
        body: args.message.clone(),
        timestamp_ms: now_ms(),
    };
    store.insert_message(&msg)?;
    Ok(msg)
}

async fn cmd_bus_read(repo_root: &Path, args: &BusReadArgs, json: bool) -> Result<String> {
    let messages = if let Some(client) = DaemonHttpClient::caller_connect_if_live(repo_root).await?
    {
        client
            .bus_messages(&BusMessagesQuery {
                channel: args.channel.clone(),
                since_id: args.since.clone(),
            })
            .await?
    } else {
        require_initialized(repo_root)?;
        let store = SqliteStateStore::open(&relay_db_path(repo_root))?;
        bus_read_local(args, &store)?
    };

    if json {
        to_pretty_json(&messages)
    } else {
        Ok(format_bus_messages(&messages))
    }
}

pub fn bus_read_local(args: &BusReadArgs, store: &dyn StateStore) -> Result<Vec<AgentMessage>> {
    store.list_messages_since(args.channel.as_deref(), args.since.as_deref())
}

async fn cmd_mcp_serve(repo_root: &Path, args: &McpServeArgs) -> Result<String> {
    let agent_id = args
        .agent
        .clone()
        .or_else(|| std::env::var("RLY_AGENT_ID").ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "mcp-agent".to_string());
    let workspace_id = args
        .workspace
        .clone()
        .or_else(|| std::env::var("RLY_WORKSPACE_ID").ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| agent_id.clone());
    let role = match args.role {
        Some(r) => r,
        None => std::env::var("RLY_AGENT_ROLE")
            .ok()
            .and_then(|s| AgentRole::from_str(&s).ok())
            .unwrap_or(AgentRole::Worker),
    };

    run_mcp_stdio(McpServerConfig {
        repo_root: repo_root.to_path_buf(),
        agent_id,
        workspace_id,
        role,
    })
    .await?;
    Ok(String::new())
}

const HOOK_STDIN_READ_TIMEOUT: Duration = Duration::from_millis(150);
/// Vendor formats and `post-edit` always get hook JSON on stdin, so tolerate a slow writer.
const HOOK_STDIN_VENDOR_READ_TIMEOUT: Duration = Duration::from_secs(1);

async fn read_optional_reader_with_timeout<R: Read + Send + 'static>(
    mut reader: R,
    timeout: Duration,
) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Use a detached std::thread (not tokio::task::spawn_blocking) so Tokio runtime
    // shutdown never blocks waiting on an inherited non-EOF stdin pipe.
    std::thread::spawn(move || {
        let mut buf = String::new();
        if reader.read_to_string(&mut buf).is_ok() {
            let _ = tx.send(buf);
        }
    });
    tokio::time::timeout(timeout, rx)
        .await
        .ok()
        .and_then(|res| res.ok())
}

async fn read_hook_payload(args: &HookEditArgs, timeout: Duration) -> HookStdinPayload {
    if std::io::stdin().is_terminal() || (args.agent.is_some() && args.file.is_some()) {
        return HookStdinPayload::default();
    }
    read_optional_reader_with_timeout(std::io::stdin(), timeout)
        .await
        .map(|raw| parse_hook_stdin_json(&raw))
        .unwrap_or_default()
}

/// `--repo`, else `RLY_REPO_ROOT` (exported by the ephemeral hook wiring), else discovery from
/// the current directory.
fn resolve_hook_repo_root(repo_arg: Option<&Path>, env_root: Option<&str>) -> Option<PathBuf> {
    if repo_arg.is_some() {
        return resolve_repo_root(repo_arg).ok();
    }
    env_root
        .and_then(|root| resolve_repo_root(Some(Path::new(root))).ok())
        .or_else(|| resolve_repo_root(None).ok())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.trim().is_empty())
}

/// Build the daemon request from flags, stdin hook JSON and `RLY_*` environment values.
fn build_hook_request(
    args: &HookEditArgs,
    payload: &HookStdinPayload,
    env_agent: Option<String>,
    env_workspace: Option<String>,
) -> HookPreEditRequest {
    // Claude Code's stdin `agent_id` names a vendor subagent, not a Relay agent, so the exported
    // Relay identity wins for the vendor formats.
    let agent = match args.format {
        HookFormat::Text | HookFormat::Json => payload.agent_id.clone().or(env_agent),
        HookFormat::Claude | HookFormat::Agy => env_agent.or_else(|| payload.agent_id.clone()),
    };
    let file_path = args.file.clone().or_else(|| payload.file_path.clone());
    let workspace = args
        .workspace
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or(env_workspace)
        .or_else(|| file_path.as_deref().and_then(workspace_from_file_path));
    HookPreEditRequest {
        agent_id: args
            .agent
            .clone()
            .or(agent)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "unknown".to_string()),
        file_path,
        tool_name: args.tool.clone().or_else(|| payload.tool_name.clone()),
        workspace,
        symbols: Vec::new(),
    }
}

fn render_hook_pre_edit(
    resp: &HookPreEditResponse,
    format: HookFormat,
    payload: &HookStdinPayload,
) -> Result<String> {
    let vendor_output = match format {
        HookFormat::Text => return Ok(format_hook_pre_edit(resp)),
        HookFormat::Json => return to_pretty_json(resp),
        HookFormat::Claude => claude_pre_edit_output(resp),
        HookFormat::Agy => agy_pre_edit_output(resp, payload),
    };
    Ok(vendor_output.map(|v| v.to_string()).unwrap_or_default())
}

async fn cmd_hook_pre_edit(
    repo_arg: Option<&Path>,
    args: &HookEditArgs,
    json: bool,
) -> Result<String> {
    let format = match args.format {
        HookFormat::Text if json => HookFormat::Json,
        other => other,
    };
    let stdin_timeout = match format {
        HookFormat::Text | HookFormat::Json => HOOK_STDIN_READ_TIMEOUT,
        HookFormat::Claude | HookFormat::Agy => HOOK_STDIN_VENDOR_READ_TIMEOUT,
    };
    let payload = read_hook_payload(args, stdin_timeout).await;
    let req = build_hook_request(
        args,
        &payload,
        non_empty_env("RLY_AGENT_ID"),
        non_empty_env("RLY_WORKSPACE_ID"),
    );
    let repo_root = resolve_hook_repo_root(repo_arg, non_empty_env("RLY_REPO_ROOT").as_deref());
    let resp = match repo_root {
        Some(root) => run_hook_pre_edit_request(&root, &req).await,
        None => safe_allow_response(),
    };
    render_hook_pre_edit(&resp, format, &payload)
}

async fn cmd_hook_post_edit(repo_arg: Option<&Path>, args: &HookEditArgs) {
    let payload = read_hook_payload(args, HOOK_STDIN_VENDOR_READ_TIMEOUT).await;
    let req = build_hook_request(
        args,
        &payload,
        non_empty_env("RLY_AGENT_ID"),
        non_empty_env("RLY_WORKSPACE_ID"),
    );
    let Some(file_path) = req.file_path else {
        return;
    };
    // Relay names an agent's workspace after the agent unless told otherwise.
    let workspace = req.workspace.unwrap_or(req.agent_id);
    if let Some(root) = resolve_hook_repo_root(repo_arg, non_empty_env("RLY_REPO_ROOT").as_deref())
    {
        run_hook_post_edit(&root, &workspace, &file_path).await;
    }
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

    /// `daemon.json` of a daemon with process id `pid`, in a new repository folder.
    fn with_daemon_json(pid: u32) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let path = daemon_lock_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lock = DaemonLockInfo {
            pid,
            host: DEFAULT_DAEMON_HOST.to_string(),
            port: 1,
            token: "t".to_string(),
            repo_root: dir.path().to_path_buf(),
            started_at_ms: 1,
            version: "0".to_string(),
            operator_lock: None,
        };
        std::fs::write(path, serde_json::to_string(&lock).unwrap()).unwrap();
        dir
    }

    #[tokio::test]
    async fn a_stop_that_does_not_end_names_the_process() {
        let pid = std::process::id();
        let dir = with_daemon_json(pid);
        let limit = Duration::from_millis(200);
        let err = wait_for_stop(dir.path(), pid, limit).await.unwrap_err();
        let said = err.to_string();
        assert!(said.contains(&format!("(pid {pid})")), "{said}");
        assert!(said.contains("still closing"), "{said}");

        // Another daemon has written its own.
        wait_for_stop(dir.path(), pid + 1, limit).await.unwrap();
        std::fs::remove_file(daemon_lock_path(dir.path())).unwrap();
        wait_for_stop(dir.path(), pid, limit).await.unwrap();
    }

    #[tokio::test]
    async fn rly_up_starts_nothing_beside_a_daemon_that_does_not_end() {
        let pid = std::process::id();
        let dir = with_daemon_json(pid);
        let found = daemon_for_up(dir.path(), Duration::from_millis(200)).await;
        let said = found.expect_err("refused").to_string();
        assert!(said.contains(&format!("(pid {pid})")), "{said}");
        assert!(said.contains("nothing was started"), "{said}");

        // In a copy of a repository, it is not for us to wait for.
        let copy = tempfile::tempdir().unwrap();
        let path = daemon_lock_path(copy.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::copy(daemon_lock_path(dir.path()), path).unwrap();
        assert_eq!(closing_daemon(copy.path()).unwrap(), None);
        assert_eq!(closing_daemon(dir.path()).unwrap(), Some(pid));
    }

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
                _ => Err(rly_core::ambiguous_state_node(
                    id_or_prefix,
                    matches.iter().map(|node| node.id.as_str()),
                )),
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

        fn replace_semantic_leases(
            &self,
            _workspace_id: &str,
            _file_path: &str,
            _leases: &[SemanticLease],
        ) -> Result<()> {
            Ok(())
        }

        fn delete_semantic_leases(
            &self,
            _workspace_id: &str,
            _file_path: Option<&str>,
        ) -> Result<usize> {
            Ok(0)
        }

        fn insert_semantic_alert(&self, _alert: &rly_core::SemanticAlert) -> Result<()> {
            Ok(())
        }

        fn list_semantic_alerts(
            &self,
            _target_agent_id: Option<&str>,
            _since_id: Option<&str>,
        ) -> Result<Vec<rly_core::SemanticAlert>> {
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
        /// Runs while the next checkpoint writes its tree.
        during_checkpoint: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl MockGit {
        fn new(root: PathBuf, head_tree: &str) -> Self {
            Self {
                root,
                head_tree: head_tree.to_string(),
                refs: Mutex::new(BTreeMap::new()),
                rewound_trees: Mutex::new(Vec::new()),
                checkpoint_counter: Mutex::new(0),
                during_checkpoint: Mutex::new(None),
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
            if let Some(meanwhile) = self.during_checkpoint.lock().unwrap().take() {
                meanwhile();
            }
            let mut c = self.checkpoint_counter.lock().unwrap();
            *c += 1;
            Ok(format!("tree{c:036}"))
        }

        fn rewind_tree(&self, workspace_id: &str, _work_tree: &Path, tree_sha: &str) -> Result<()> {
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
                run_error: None,
                shadow_base_notes: Vec::new(),
                reverifications: Vec::new(),
            })
        }

        fn run_queue(&self) -> Result<GateRunOutcome> {
            Ok(GateRunOutcome {
                processed: Vec::new(),
                shadow_main_tree_sha: "headtree0000".to_string(),
                not_run: Vec::new(),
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

    #[tokio::test]
    async fn checkpoint_gate_and_promote_use_the_live_daemon_and_fall_back_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for args in [
            &["init", "-q"][..],
            &["symbolic-ref", "HEAD", "refs/heads/main"],
            &["config", "user.name", "Relay Test"],
            &["config", "user.email", "test@relay.local"],
            &["commit", "-q", "--allow-empty", "-m", "initial"],
        ] {
            assert!(Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .unwrap()
                .success());
        }
        let rly = |args: &[&str]| {
            let argv = ["rly", "--json", "--repo", root.to_str().unwrap()]
                .iter()
                .chain(args)
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            async move { dispatch(<Cli as clap::Parser>::try_parse_from(argv).unwrap()).await }
        };
        rly(&["init"]).await.unwrap();
        rly(&[
            "ws", "create", "ws-a", "--cli", "claude", "--model", "sonnet",
        ])
        .await
        .unwrap();
        // Only the gate's own verdict matters here, so verify with a command that always passes.
        let mut config = load_config(root).unwrap();
        config.verification.command = "git --version".to_string();
        std::fs::write(
            root.join(RELAY_CONFIG_FILE),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();

        let checkpoint = |ready: bool| {
            let mut args = vec!["checkpoint", "ws-a", "-m", "step", "--model", "opus"];
            if ready {
                args.push("--ready");
            }
            let run = rly(&args);
            async move { serde_json::from_str::<StateNode>(&run.await.unwrap()).unwrap() }
        };

        let mut daemon_cfg = DaemonConfig::new(root);
        daemon_cfg.port = 0;
        let operator_dir = tempfile::tempdir().unwrap();
        daemon_cfg.operator_dir = Some(operator_dir.path().to_path_buf());
        let daemon = rly_daemon::start_daemon(daemon_cfg).await.unwrap();
        let node = checkpoint(true).await;
        // Overrides are completed from the workspace record.
        assert_eq!(node.compute.cli, "claude");
        assert_eq!(node.compute.model, "opus");
        // Nobody runs the gate here: only a checkpoint made through the daemon triggers it.
        let integrated = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let status: GateStatus =
                    serde_json::from_str(&rly(&["gate", "status"]).await.unwrap()).unwrap();
                if status.integrated_nodes.iter().any(|n| n.id == node.id) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        let outcome: GateRunOutcome =
            serde_json::from_str(&rly(&["gate", "run"]).await.unwrap()).unwrap();
        let unknown_live = rly(&["promote", "--ws", "nope"]).await;
        let promoted = rly(&["promote", "--ws", "ws-a", "--branch", "release"]).await;
        let promoted_again = rly(&["promote", "--branch", "release"]).await;
        daemon.shutdown().await.unwrap();
        integrated.expect("ready checkpoint should be gated by the daemon");
        assert!(outcome.processed.is_empty());
        // Only the daemon's answer names its route.
        let unknown_live = unknown_live.unwrap_err().to_string();
        assert!(unknown_live.contains("/api/v1/promote"), "{unknown_live}");
        assert!(
            unknown_live.contains("Workspace not found: nope"),
            "{unknown_live}"
        );
        let promoted: PromoteResult = serde_json::from_str(&promoted.unwrap()).unwrap();
        assert_eq!(promoted.branch, "release");
        assert_eq!(promoted.promoted_state_ids, std::slice::from_ref(&node.id));
        let promoted_again = promoted_again.unwrap_err().to_string();
        assert!(
            promoted_again.contains("Nothing to promote"),
            "{promoted_again}"
        );

        let direct = checkpoint(true).await;
        assert_eq!(direct.parents, [node.id]);
        let outcome: GateRunOutcome =
            serde_json::from_str(&rly(&["gate", "run"]).await.unwrap()).unwrap();
        assert_eq!(outcome.processed.len(), 1);
        assert_eq!(outcome.processed[0].state_node_id, direct.id);
        assert!(matches!(
            rly(&["promote", "--ws", "nope"]).await,
            Err(RlyError::WorkspaceNotFound(_))
        ));
        let promoted: PromoteResult =
            serde_json::from_str(&rly(&["promote", "--branch", "release"]).await.unwrap()).unwrap();
        assert_eq!(promoted.promoted_state_ids, [direct.id]);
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
        assert_eq!(
            env.vars.get("RLY_WORKSPACE_ID").map(String::as_str),
            Some("ws-a")
        );
        assert_eq!(
            env.vars.get("RLY_PORT_OFFSET").map(String::as_str),
            Some("100")
        );
        assert_eq!(
            env.vars.get("SCCACHE_DIR").map(String::as_str),
            Some("/cache")
        );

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
        // Two ids minted in the same millisecond share their timestamp prefix, so take a
        // prefix long enough to tell n1 from n2 (at least 12 characters).
        let common = n1
            .id
            .chars()
            .zip(n2.id.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let prefix = &n1.id[..(common + 1).max(12).min(n1.id.len())];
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
            store
                .get_workspace("ws-a")
                .unwrap()
                .unwrap()
                .head_state_id
                .as_deref(),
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
                allow_config_change: false,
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

    /// Writing the tree takes long enough for another `rly checkpoint` of the same workspace.
    #[test]
    fn two_checkpoints_at_the_same_time_follow_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.db");
        let store = SqliteStateStore::open(&path).unwrap();
        let git = MockGit::new(PathBuf::from("/repo"), "headtree");
        let create = WsCreateArgs {
            name: "ws-a".to_string(),
            agent: None,
            cli: None,
            model: None,
            effort: None,
            role: None,
        };
        let config = RelayConfig::default();
        let repo = Path::new("/repo");
        ws_create_with(repo, &create, &store, &git, &MockDriver::default(), &config).unwrap();
        let args = |message: &str| CheckpointArgs {
            ws: "ws-a".to_string(),
            message: message.to_string(),
            ready: false,
            agent: None,
            cli: None,
            model: None,
            effort: None,
        };

        let other = args("the other one");
        *git.during_checkpoint.lock().unwrap() = Some(Box::new(move || {
            let store = SqliteStateStore::open(&path).unwrap();
            let git = MockGit::new(PathBuf::from("/repo"), "headtree");
            checkpoint_with(&other, &store, &git).unwrap();
        }));
        let node = checkpoint_with(&args("this one"), &store, &git).unwrap();

        let states = store.list_state_nodes(Some("ws-a")).unwrap();
        let other = states.iter().find(|n| n.intent == "the other one").unwrap();
        assert!(other.parents.is_empty());
        assert_eq!(node.parents, std::slice::from_ref(&other.id), "a fork");
        assert_eq!(store.get_state_node(&node.id).unwrap(), Some(node.clone()));
        let head = store.get_workspace("ws-a").unwrap().unwrap().head_state_id;
        assert_eq!(head, Some(node.id));
    }

    #[test]
    fn allow_config_change_reaches_the_daemon_and_the_direct_promote() {
        use clap::Parser;
        for (line, allowed) in [
            ("rly promote", false),
            ("rly promote --allow-config-change", true),
        ] {
            let Commands::Promote(args) = Cli::parse_from(line.split(' ')).command else {
                panic!("not a promote: {line}");
            };
            assert_eq!(promote_request(&args).allow_config_change, allowed);

            let gate = MockGate {
                last_promote_req: Mutex::new(None),
            };
            promote_with(&args, &MockStore::default(), &gate).unwrap();
            let sent = gate.last_promote_req.lock().unwrap().clone().unwrap();
            assert_eq!(sent.allow_config_change, allowed);
        }
    }

    #[test]
    fn the_page_sends_its_token_only_as_the_agreed_subprotocol() {
        let page = include_str!("../../rly-daemon/ui/index.html");
        for (name, value) in [
            ("WS_PROTOCOL", rly_core::WS_PROTOCOL),
            ("WS_BEARER_PREFIX", rly_core::WS_BEARER_PROTOCOL_PREFIX),
        ] {
            assert!(page.contains(&format!("const {name} = \"{value}\";")));
        }
        assert!(!page.contains("?token="));
    }

    /// A daemon that gives one answer and yields the request it got.
    async fn one_answer(
        status: &'static str,
        body: String,
    ) -> (DaemonHttpClient, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = DaemonHttpClient::from_lock(DaemonLockInfo {
            pid: 1,
            host: "127.0.0.1".to_string(),
            port: listener.local_addr().unwrap().port(),
            token: "tok".to_string(),
            repo_root: PathBuf::from("/repo"),
            started_at_ms: 0,
            version: "0".to_string(),
            operator_lock: None,
        });
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 8192];
            let n = socket.read(&mut request).await.unwrap();
            let answer = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(answer.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request[..n]).to_string()
        });
        (client, server)
    }

    #[tokio::test]
    async fn rewind_and_fork_through_a_daemon_look_the_same_and_leave_the_store_to_it() {
        use clap::Parser;
        let parse = |line: &str| Cli::parse_from(line.split(' ')).command;
        let repo = PathBuf::from("/repo");
        let store = MockStore::default();
        let git = MockGit::new(repo.clone(), "base000011112222333344445555666677778888");
        let driver = MockDriver::default();
        let config = RelayConfig::default();
        let Commands::Ws(create) = parse("rly ws create ws-a --cli agy --model m1 --effort low")
        else {
            panic!("not a ws command");
        };
        let WsCommand::Create(create) = create.command else {
            panic!("not a create");
        };
        ws_create_with(&repo, &create, &store, &git, &driver, &config).unwrap();
        let mut states = Vec::new();
        for message in ["one", "two"] {
            let Commands::Checkpoint(args) = parse(&format!("rly checkpoint ws-a -m {message}"))
            else {
                panic!("not a checkpoint");
            };
            states.push(checkpoint_with(&args, &store, &git).unwrap().id);
        }
        let head = || store.get_workspace("ws-a").unwrap().unwrap().head_state_id;

        let Commands::Rewind(rewind) = parse(&format!("rly rewind ws-a {}", states[0])) else {
            panic!("not a rewind");
        };
        let refusal = r#"{"error":"why","code":"other_agent"}"#.to_string();
        let (client, _server) = one_answer("403 Forbidden", refusal.clone()).await;
        let err = rewind_by_daemon(&rewind, &store, &client)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("only under its own name"), "{err}");

        let done = format!(
            r#"{{"workspace_id":"ws-a","workspace_name":"ws-a","target_state_id":"{}","target_tree_sha":"t"}}"#,
            states[0]
        );
        let (client, server) = one_answer("200 OK", done).await;
        let by_daemon = rewind_by_daemon(&rewind, &store, &client).await.unwrap();
        let sent = server.await.unwrap();
        assert!(sent.starts_with("POST /api/v1/rewind "), "{sent}");
        let body = format!(r#"{{"workspace":"ws-a","state_id":"{}"}}"#, states[0]);
        assert!(sent.ends_with(&body), "{sent}");
        assert_eq!(head().as_ref(), Some(&states[1]));
        assert_eq!(by_daemon, rewind_with(&rewind, &store, &git).unwrap());
        assert_eq!(head().as_ref(), Some(&states[0]));

        let source = store.get_workspace("ws-a").unwrap().unwrap();
        for (options, expected) in [
            ("", r#""agent_id":null,"role":null,"compute":null}"#),
            (
                " --agent x --role verifier --model m2",
                r#""agent_id":"x","role":"verifier","compute":{"cli":"agy","model":"m2","effort":"low"}}"#,
            ),
        ] {
            let Commands::Fork(fork) = parse(&format!("rly fork ws-a ws-b{options}")) else {
                panic!("not a fork");
            };
            let answer = serde_json::to_string(&source).unwrap();
            let (client, server) = one_answer("200 OK", answer).await;
            let forked = fork_by_daemon(&fork, &store, &client).await.unwrap();
            assert_eq!(forked, (source.clone(), "ws-a".to_string()));
            let sent = server.await.unwrap();
            assert!(sent.starts_with("POST /api/v1/fork "), "{sent}");
            let names = r#"{"workspace":"ws-a","new_name":"ws-b","#;
            assert!(sent.ends_with(&format!("{names}{expected}")), "{sent}");
            assert!(store.get_workspace("ws-b").unwrap().is_none());
        }
        let Commands::Fork(taken) = parse("rly fork ws-a ws-a") else {
            panic!("not a fork");
        };
        let (client, _server) = one_answer("403 Forbidden", refusal).await;
        let err = fork_by_daemon(&taken, &store, &client).await.unwrap_err();
        assert!(matches!(err, RlyError::WorkspaceAlreadyExists(_)), "{err}");
    }

    /// `KNOWN-LIMITS.md` 6.17: without a daemon, a name that only the file system knows another
    /// workspace's folder by (a short name on Windows) was laid out over that workspace.
    #[test]
    fn a_name_that_means_the_folder_of_another_workspace_is_taken_without_a_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().to_path_buf();
        let store = MockStore::default();
        let git = MockGit::new(repo.clone(), "base000011112222333344445555666677778888");
        let driver = MockDriver::default();
        let config = RelayConfig::default();
        let create = |name: &str| WsCreateArgs {
            name: name.to_string(),
            agent: None,
            cli: None,
            model: None,
            effort: None,
            role: None,
        };
        let first = ws_create_with(&repo, &create("worker-1"), &store, &git, &driver, &config);
        let first = first.unwrap();
        std::fs::create_dir_all(&first.path).unwrap();
        // Another name for the same folder, as a short name is on Windows.
        let alias = first.path.with_file_name("alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&first.path, &alias).unwrap();
        #[cfg(windows)]
        junction::create(&first.path, &alias).unwrap();

        let made = ws_create_with(&repo, &create("alias"), &store, &git, &driver, &config);
        assert!(
            matches!(&made, Err(RlyError::WorkspaceAlreadyExists(name)) if name == "worker-1"),
            "{made:?}"
        );
        let fork = ForkArgs {
            ws: "worker-1".to_string(),
            new_name: "alias".to_string(),
            agent: None,
            cli: None,
            model: None,
            effort: None,
            role: None,
        };
        let forked = fork_with(&repo, &fork, &store, &git, &driver, &config);
        assert!(
            matches!(&forked, Err(RlyError::WorkspaceAlreadyExists(name)) if name == "worker-1"),
            "{forked:?}"
        );
        // Nothing was laid out in the folder, and the store has the one workspace.
        assert_eq!(driver.materialized.lock().unwrap().len(), 1);
        assert_eq!(store.list_workspaces().unwrap(), [first]);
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

    #[test]
    fn team_create_list_and_export_work_offline() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        ensure_relay_dirs(repo).unwrap();

        let created = team_create_local(
            repo,
            &TeamCreateArgs {
                name: "Alpha Squad".to_string(),
                mode: crate::cli::GovernanceModeArg::Supervised,
                description: Some("Supervised feature team".to_string()),
            },
        )
        .unwrap();

        assert!(created.path.is_file());
        assert_eq!(created.blueprint.team.name, "Alpha Squad");
        assert_eq!(created.blueprint.team.mode, GovernanceMode::Supervised);
        assert_eq!(created.blueprint.agents.len(), 3);

        let listed = list_team_blueprints(repo).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].team.name, "Alpha Squad");

        let loaded = load_team_blueprint(repo, "alpha-squad").unwrap();
        assert_eq!(loaded.team.description, "Supervised feature team");

        // The permission mode is explained but not switched on.
        let toml = std::fs::read_to_string(&created.path).unwrap();
        assert!(
            toml.contains("\n# permission_mode = \"accept-edits\"\n"),
            "{toml}"
        );
        assert!(loaded.agents.iter().all(|a| a.permission_mode.is_none()));
    }

    #[test]
    fn ui_url_carries_the_token_in_the_fragment_only_when_asked() {
        let lock = DaemonLockInfo {
            pid: 1,
            host: "127.0.0.1".to_string(),
            port: 7501,
            token: "ab-1_2.C&d#%".to_string(),
            repo_root: PathBuf::from("/repo"),
            started_at_ms: 0,
            version: "0".to_string(),
            operator_lock: None,
        };
        assert_eq!(ui_url(&lock, false), "http://127.0.0.1:7501/ui");
        assert_eq!(
            ui_url(&lock, true),
            "http://127.0.0.1:7501/ui#token=ab-1_2.C%26d%23%25"
        );
    }

    /// The page is served by rlyd; this is the client side of it.
    #[test]
    fn the_page_keeps_the_token_in_memory_only() {
        let page = include_str!("../../rly-daemon/ui/index.html");
        for storage in [
            "sessionStorage",
            "localStorage",
            "indexedDB",
            "document.cookie",
        ] {
            assert!(!page.contains(storage), "{storage}");
        }
    }

    #[tokio::test]
    async fn tui_without_a_daemon_says_how_to_start_one() {
        let dir = tempfile::tempdir().unwrap();
        let args = TuiArgs {
            snapshot: true,
            width: 80,
            height: 24,
            ascii: false,
        };
        let err = cmd_tui(dir.path(), &args, false).await.unwrap_err();
        let err = err.to_string();
        assert!(err.contains("start it with `rly daemon serve`"), "{err}");
        assert_eq!(err.lines().count(), 1);

        // Fails before a browser is opened.
        let args = UiArgs {
            no_token: false,
            open: true,
        };
        let ui_err = cmd_ui(dir.path(), &args, false).await.unwrap_err();
        assert_eq!(ui_err.to_string(), err);
    }

    #[test]
    fn an_approval_is_found_by_the_start_of_its_id_if_that_is_unique_among_the_waiting() {
        let approval = |id: &str, approved: Option<bool>| PendingApproval {
            id: id.to_string(),
            kind: rly_core::ApprovalKind::DecisionPin,
            agent_id: "worker-1".to_string(),
            reason: String::new(),
            requested_compute: None,
            trigger: None,
            created_at_ms: 0,
            resolved: approved.is_some(),
            approved,
        };
        let known = [
            approval("01JAA1", None),
            approval("01JAA2", Some(true)),
            approval("01JAB1", None),
            approval("01JB", Some(false)),
        ];
        let found = |given: &str| {
            find_waiting_approval(&known, given)
                .map(|approval| approval.id.clone())
                .map_err(|err| err.to_string())
        };
        assert_eq!(found("01JAA1").unwrap(), "01JAA1");
        assert_eq!(
            found("01jaa").unwrap(),
            "01JAA1",
            "an answered one is not meant"
        );
        let several = found("01JA").unwrap_err();
        assert!(several.contains("01JAA1, 01JAB1"), "{several}");
        assert!(found("01JAA2").unwrap_err().contains("already approved"));
        assert!(found("01JB").unwrap_err().contains("already rejected"));
        assert!(found("nope")
            .unwrap_err()
            .contains("no approval has the id"));
        assert!(found(" ").is_err(), "nothing given means no approval");
    }

    #[test]
    fn bus_send_and_read_local_fallback_pins_team_decisions() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("relay.db");
        let store = SqliteStateStore::open(&db_path).unwrap();

        let dec = bus_send_local(
            &BusSendArgs {
                channel: CHANNEL_TEAM_DECISIONS.to_string(),
                message: "Use Zod v4 everywhere".to_string(),
                from: Some("lead".to_string()),
                pin: false,
            },
            &store,
        )
        .unwrap();
        assert!(dec.pinned);
        assert_eq!(dec.from_agent, "lead");

        let dm = bus_send_local(
            &BusSendArgs {
                channel: "dm:worker-1".to_string(),
                message: "Check auth tests".to_string(),
                from: None,
                pin: false,
            },
            &store,
        )
        .unwrap();
        assert!(!dm.pinned);
        assert_eq!(dm.from_agent, "operator");

        let only_decisions = bus_read_local(
            &BusReadArgs {
                channel: Some(CHANNEL_TEAM_DECISIONS.to_string()),
                since: None,
            },
            &store,
        )
        .unwrap();
        assert_eq!(only_decisions.len(), 1);
        assert_eq!(only_decisions[0].body, "Use Zod v4 everywhere");

        let all = bus_read_local(
            &BusReadArgs {
                channel: None,
                since: None,
            },
            &store,
        )
        .unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn build_attach_command_uses_resume_when_session_present() {
        let agent = rly_core::RuntimeAgentInfo {
            agent_id: "worker-1".to_string(),
            workspace_id: "ws-worker-1".to_string(),
            workspace_path: PathBuf::from("/repo/.relay/workspaces/ws-worker-1"),
            role: AgentRole::Worker,
            compute: ComputeProfile {
                cli: "claude".to_string(),
                model: "sonnet".to_string(),
                effort: EffortLevel::Medium,
            },
            mode: AdapterMode::StructuredStream,
            status: rly_core::AgentStatus::Running,
            pid: Some(1234),
            session_id: Some("sess-abc".to_string()),
            started_at_ms: 1_700_000_000_000,
            handoff_count: 0,
            last_handoff_id: None,
            last_state_node_id: None,
        };

        let (prog, args) = build_attach_command(&agent, true);
        assert_eq!(prog, "claude");
        assert_eq!(args, vec!["--resume", "sess-abc"]);
    }

    #[tokio::test]
    async fn daemon_status_returns_not_running_when_no_lock() {
        let dir = tempfile::tempdir().unwrap();
        let text = cmd_daemon(dir.path(), DaemonCommand::Status, false)
            .await
            .unwrap();
        assert!(text.contains("not running"));

        let json_out = cmd_daemon(dir.path(), DaemonCommand::Status, true)
            .await
            .unwrap();
        let parsed: DaemonStoppedOutput = serde_json::from_str(&json_out).unwrap();
        assert!(!parsed.running);
    }

    #[tokio::test]
    async fn hook_stdin_reader_parses_fast_pipe_and_times_out_on_blocking_pipe() {
        let fast = std::io::Cursor::new(
            br#"{"tool_name":"Edit","tool_input":{"file_path":"src/main.rs"}}"#.to_vec(),
        );
        let raw = read_optional_reader_with_timeout(fast, HOOK_STDIN_READ_TIMEOUT)
            .await
            .expect("fast piped JSON should be read");
        let parsed = parse_hook_stdin_json(&raw);
        assert_eq!(parsed.tool_name.as_deref(), Some("Edit"));
        assert_eq!(parsed.file_path.as_deref(), Some("src/main.rs"));

        struct BlockingReader;
        impl Read for BlockingReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_secs(5));
                Ok(0)
            }
        }

        let timed_out =
            read_optional_reader_with_timeout(BlockingReader, Duration::from_millis(50)).await;
        assert!(timed_out.is_none());
    }

    fn hook_args(format: HookFormat) -> HookEditArgs {
        HookEditArgs {
            file: None,
            agent: None,
            workspace: None,
            tool: None,
            format,
        }
    }

    #[test]
    fn hook_request_resolves_identity_from_flags_env_and_path() {
        let payload = parse_hook_stdin_json(
            r#"{"agent_id":"subagent-7","tool_name":"Write","tool_input":{"file_path":"/r/.relay/workspaces/ws-a/src/x.ts"}}"#,
        );
        let env = || Some("worker-a".to_string());

        let req = build_hook_request(&hook_args(HookFormat::Claude), &payload, env(), None);
        assert_eq!(req.agent_id, "worker-a");
        assert_eq!(req.workspace.as_deref(), Some("ws-a"));
        assert_eq!(req.tool_name.as_deref(), Some("Write"));

        // Slice 2 precedence is unchanged for text output.
        let req = build_hook_request(&hook_args(HookFormat::Text), &payload, env(), None);
        assert_eq!(req.agent_id, "subagent-7");

        let explicit = HookEditArgs {
            agent: Some("flag-agent".to_string()),
            workspace: Some("flag-ws".to_string()),
            file: Some("src/y.ts".to_string()),
            ..hook_args(HookFormat::Claude)
        };
        let req = build_hook_request(&explicit, &payload, env(), Some("env-ws".to_string()));
        assert_eq!(req.agent_id, "flag-agent");
        assert_eq!(req.workspace.as_deref(), Some("flag-ws"));
        assert_eq!(req.file_path.as_deref(), Some("src/y.ts"));

        let none = HookStdinPayload::default();
        let req = build_hook_request(&hook_args(HookFormat::Agy), &none, None, None);
        assert_eq!(req.agent_id, "unknown");
        assert_eq!(req.workspace, None);
    }

    #[test]
    fn hook_formats_render_nothing_to_report_as_empty_except_json() {
        let resp = safe_allow_response();
        let payload = HookStdinPayload::default();
        for format in [HookFormat::Text, HookFormat::Claude, HookFormat::Agy] {
            assert_eq!(render_hook_pre_edit(&resp, format, &payload).unwrap(), "");
        }
        let json = render_hook_pre_edit(&resp, HookFormat::Json, &payload).unwrap();
        assert_eq!(
            serde_json::from_str::<HookPreEditResponse>(&json).unwrap(),
            resp
        );
    }

    #[test]
    fn hook_repo_root_prefers_flag_then_env() {
        let flag = tempfile::tempdir().unwrap();
        let env = tempfile::tempdir().unwrap();
        for dir in [&flag, &env] {
            std::fs::create_dir(dir.path().join(".git")).unwrap();
        }
        let env_root = env.path().to_str();
        assert_eq!(
            resolve_hook_repo_root(Some(flag.path()), env_root).as_deref(),
            Some(flag.path())
        );
        assert_eq!(
            resolve_hook_repo_root(None, env_root).as_deref(),
            Some(env.path())
        );
    }

    #[tokio::test]
    async fn slice3_commands_require_a_live_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let list = LeasesArgs {
            command: None,
            filter: LeasesFilterArgs::default(),
        };
        let alerts = AlertsArgs {
            agent: None,
            since: None,
        };
        for err in [
            cmd_leases(dir.path(), list, false).await.unwrap_err(),
            cmd_alerts(dir.path(), &alerts, true).await.unwrap_err(),
            cmd_gate_heal(dir.path(), false).await.unwrap_err(),
        ] {
            assert!(err.to_string().contains("no rlyd is running"), "{err}");
        }

        let misplaced = LeasesArgs {
            command: Some(LeasesCommand::List(LeasesFilterArgs::default())),
            filter: LeasesFilterArgs {
                agent: Some("a".to_string()),
                ..Default::default()
            },
        };
        assert!(matches!(
            cmd_leases(dir.path(), misplaced, false).await,
            Err(RlyError::InvalidArgument(_))
        ));
    }
}
