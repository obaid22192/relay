use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rly_core::{
    format_handoff_system_prompt, load_config, new_ulid, now_ms, workspaces_dir, AdapterMode,
    AgentAdapter, AgentMessage, AgentStatus, AgentToken, ComputeEvent, GitPlumbing, HandoffOutcome,
    HandoffRequest, RelayConfig, Result, RlyError, RuntimeAgentInfo, SpawnConfig, StateNode,
    StateStore, StreamEvent, VerificationState, CHANNEL_GATE_EVENTS, CHANNEL_HANDOFFS,
    SHADOW_MAIN_REF,
};
use tokio::sync::{broadcast, Mutex, RwLock};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::adapters::{
    adapter_for_cli, agy_system_prompt, carry_extra_args, fold_system_prompt,
    materialize_ephemeral_configs, quarantine_planted_config, GenericPtyAdapter, PtySession,
    StreamDecoder, Sweep, Swept,
};
use crate::handoff::{compile_handoff_brief, validate_handoff_brief};
use crate::process::{ChildStdinWriter, ManagedChild};

/// How many moved paths a quarantine message names before it only counts them.
const QUARANTINED_SHOWN: usize = 10;
/// Store metadata that the gate writes at each promote: each branch and the commit it made
/// there. The constant is private to `rly-gate`, which this crate does not use.
const PROMOTED_BRANCHES_META_KEY: &str = "promoted_branches";

/// The first [`QUARANTINED_SHOWN`] of `paths`, and how many more there are. The names are an
/// agent's: none may start a line of its own.
fn names_of(paths: &[String]) -> String {
    let mut listed = paths[..paths.len().min(QUARANTINED_SHOWN)].join(", ");
    listed = listed.replace(|c: char| c.is_control(), " ");
    if paths.len() > QUARANTINED_SHOWN {
        listed.push_str(&format!(" and {} more", paths.len() - QUARANTINED_SHOWN));
    }
    listed
}

/// What the caller of a handoff decides about the process it starts.
/// `None`: as in the configuration of the tracked agent.
#[derive(Debug, Clone, Default)]
pub struct Successor {
    pub cli_binary_override: Option<PathBuf>,
    /// For the new CLI, final: not translated again.
    pub extra_args: Option<Vec<String>>,
    pub agent_token: Option<AgentToken>,
    pub operator_dir: Option<PathBuf>,
}

struct ManagedAgent {
    info: RuntimeAgentInfo,
    spawn_config: SpawnConfig,
    child: Option<Arc<Mutex<ManagedChild>>>,
    stdin: Option<Arc<Mutex<ChildStdinWriter>>>,
    pty: Option<Arc<Mutex<PtySession>>>,
    /// System prompt still to be folded into the first user turn (CLIs without a flag for it).
    pending_system_prompt: Option<String>,
    reader_task: Option<JoinHandle<()>>,
    stderr_task: Option<JoinHandle<()>>,
}

impl Drop for ManagedAgent {
    fn drop(&mut self) {
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

/// Manages spawned agent processes, stream-json event forwarding, and deterministic
/// `Checkpoint -> HandoffBrief -> Respawn` transitions.
pub struct RuntimeManager {
    repo_root: PathBuf,
    store: Arc<dyn StateStore>,
    git: Arc<dyn GitPlumbing>,
    events_tx: broadcast::Sender<(String, StreamEvent)>,
    agents: Arc<RwLock<BTreeMap<String, ManagedAgent>>>,
}

impl RuntimeManager {
    pub fn new(
        repo_root: impl Into<PathBuf>,
        store: Arc<dyn StateStore>,
        git: Arc<dyn GitPlumbing>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(512);
        Self {
            repo_root: repo_root.into(),
            store,
            git,
            events_tx,
            agents: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(String, StreamEvent)> {
        self.events_tx.subscribe()
    }

    pub async fn spawn_agent(
        &self,
        config: SpawnConfig,
        dry_run: bool,
    ) -> Result<RuntimeAgentInfo> {
        self.spawn_agent_inner(config, dry_run, 0, None, None).await
    }

    /// Before a session starts, and before its empty guard folders are made: agent
    /// configuration that was planted further down the workspace, where no permission rule
    /// reaches, goes to quarantine, and the agent and `#gate-events` are told
    /// (`KNOWN-LIMITS.md` 6.4).
    fn sweep_workspace(&self, config: &SpawnConfig) -> Result<()> {
        let Some(workspace) = self.store.get_workspace(&config.workspace_id)? else {
            return Ok(());
        };
        // Only a folder that Relay made: never the user's own checkout.
        let path = &config.workspace_path;
        if !path.starts_with(workspaces_dir(&self.repo_root))
            || !path.is_dir()
            || workspace.base_tree_sha.trim().is_empty()
        {
            return Ok(());
        }
        let settings = load_config(&self.repo_root).unwrap_or_else(|err| {
            warn!(%err, "relay.toml is unreadable; sweeping for Relay's own names only");
            RelayConfig::default()
        });
        // The tree the workspace was made from, not that of its head: a checkpoint of the
        // session before, such as the one of a handoff, holds whatever it planted. And what
        // the project has by now, from any workspace: work that was promoted or verified must
        // not leave the workspace, or the next promote would delete it.
        let mut expected = self.git.list_tracked_files(&workspace.base_tree_sha)?;
        expected.extend(self.git.list_tracked_files(&self.git.head_tree_sha()?)?);
        for tree in self.trees_the_gate_wrote()? {
            match self.git.list_tracked_files(&tree) {
                Ok(files) => expected.extend(files),
                // Such as the commit of a deleted branch that Git has collected since.
                Err(err) => warn!(%err, "sweeping without a tree that cannot be listed"),
            }
        }
        let Swept { moved, unread } = quarantine_planted_config(&Sweep {
            repo_root: &self.repo_root,
            workspace: path,
            agent_id: &config.agent_id,
            expected: &expected,
            copy_ignored: &settings.workspace.copy_ignored,
            guard: &settings.agents.guard,
        })?;

        let mut said = Vec::new();
        if !moved.is_empty() {
            said.push(format!(
                "Relay moved agent configuration that the project does not have out of workspace \
                 `{}` before agent `{}` started: {}. It is kept under .relay/quarantine/.",
                workspace.name,
                config.agent_id,
                names_of(&moved)
            ));
        }
        if !unread.is_empty() {
            said.push(format!(
                "Relay could not look into `{}` in workspace `{}` before agent `{}` started: \
                 agent configuration in there was not moved. Next: check who may list it.",
                names_of(&unread),
                workspace.name,
                config.agent_id
            ));
        }
        if said.is_empty() {
            return Ok(());
        }
        let body = said.join(" ");
        warn!(agent = %config.agent_id, "{body}");
        let direct = format!("dm:{}", config.agent_id);
        for channel in [direct.as_str(), CHANNEL_GATE_EVENTS] {
            self.store.insert_message(&AgentMessage {
                id: new_ulid(),
                channel: channel.to_string(),
                from_agent: "relay".to_string(),
                state_node_id: String::new(),
                pinned: false,
                body: body.clone(),
                timestamp_ms: now_ms(),
            })?;
        }
        Ok(())
    }

    /// shadow-main, which holds the work that is verified and integrated, and each branch that
    /// work was promoted to.
    fn trees_the_gate_wrote(&self) -> Result<Vec<String>> {
        let mut trees: Vec<String> = self.git.resolve_ref(SHADOW_MAIN_REF)?.into_iter().collect();
        let promoted: BTreeMap<String, String> = self
            .store
            .get_meta(PROMOTED_BRANCHES_META_KEY)?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        for (branch, commit) in promoted {
            let tip = self.git.resolve_ref(&format!("refs/heads/{branch}"))?;
            // A branch that is gone, merged and deleted perhaps: what was promoted to it.
            trees.push(tip.unwrap_or(commit));
        }
        Ok(trees)
    }

    async fn spawn_agent_inner(
        &self,
        mut config: SpawnConfig,
        dry_run: bool,
        handoff_count: u32,
        last_handoff_id: Option<String>,
        last_state_node_id: Option<String>,
    ) -> Result<RuntimeAgentInfo> {
        let agent_id = config.agent_id.trim().to_string();
        if agent_id.is_empty() {
            return Err(RlyError::InvalidArgument(
                "spawn_agent: agent_id must not be empty".to_string(),
            ));
        }
        config.agent_id = agent_id.clone();
        // `[agents.agy] confine` of relay.toml, as it is now.
        let mut config = crate::adapters::with_repository_settings(&self.repo_root, config);

        // If an agent with the same ID already exists, stop it cleanly first.
        if self.agents.read().await.contains_key(&agent_id) {
            let _ = self.stop_agent(&agent_id).await;
        }

        self.sweep_workspace(&config)?;

        // Materialize ephemeral per-agent mcp-config and settings JSON under `.relay/runtime/<agent_id>/`.
        let ephemeral = materialize_ephemeral_configs(&self.repo_root, &config)?;
        if config.mcp_config_path.is_none() {
            config.mcp_config_path = Some(ephemeral.mcp_config_path);
        }
        if config.settings_path.is_none() {
            config.settings_path = Some(ephemeral.settings_path);
        }

        let adapter = select_adapter(&config);
        let cmd_spec = adapter.build_command(&config)?;

        if dry_run {
            let info = RuntimeAgentInfo {
                agent_id: agent_id.clone(),
                workspace_id: config.workspace_id.clone(),
                workspace_path: config.workspace_path.clone(),
                role: config.role,
                compute: config.compute.clone(),
                mode: adapter.mode(),
                status: AgentStatus::Idle,
                pid: None,
                session_id: config.resume_session_id.clone(),
                started_at_ms: now_ms(),
                handoff_count,
                last_handoff_id,
                last_state_node_id,
            };

            let managed = ManagedAgent {
                info: info.clone(),
                spawn_config: config,
                child: None,
                stdin: None,
                pty: None,
                pending_system_prompt: None,
                reader_task: None,
                stderr_task: None,
            };
            self.agents.write().await.insert(agent_id, managed);
            return Ok(info);
        }

        if adapter.mode() == AdapterMode::InteractivePty {
            let mut pty = PtySession::spawn(&cmd_spec, 120, 40)?;
            let pid = pty.pid();
            if let Some(prompt) = config.initial_prompt.as_deref() {
                if !prompt.trim().is_empty() {
                    let encoded = adapter.format_user_turn(prompt)?;
                    if let Err(err) = pty.write_input(encoded.as_bytes()) {
                        debug!("failed writing initial prompt to PTY `{agent_id}`: {err}");
                    }
                }
            }

            let info = RuntimeAgentInfo {
                agent_id: agent_id.clone(),
                workspace_id: config.workspace_id.clone(),
                workspace_path: config.workspace_path.clone(),
                role: config.role,
                compute: config.compute.clone(),
                mode: AdapterMode::InteractivePty,
                status: AgentStatus::Running,
                pid,
                session_id: config.resume_session_id.clone(),
                started_at_ms: now_ms(),
                handoff_count,
                last_handoff_id,
                last_state_node_id,
            };

            let managed = ManagedAgent {
                info: info.clone(),
                spawn_config: config,
                child: None,
                stdin: None,
                pty: Some(Arc::new(Mutex::new(pty))),
                pending_system_prompt: None,
                reader_task: None,
                stderr_task: None,
            };
            self.agents.write().await.insert(agent_id, managed);
            return Ok(info);
        }

        // StructuredStream execution wrapped in ManagedChild (Windows Job Object / Unix process group).
        let mut child = ManagedChild::spawn(&cmd_spec)?;
        let pid = child.pid();
        let stdin = child.take_stdin().map(|w| Arc::new(Mutex::new(w)));
        let stdout_reader = child.take_stdout_reader();
        let stderr_reader = child.take_stderr_reader();
        let child_arc = Arc::new(Mutex::new(child));

        let info = RuntimeAgentInfo {
            agent_id: agent_id.clone(),
            workspace_id: config.workspace_id.clone(),
            workspace_path: config.workspace_path.clone(),
            role: config.role,
            compute: config.compute.clone(),
            mode: adapter.mode(),
            status: AgentStatus::Running,
            pid: Some(pid),
            session_id: config.resume_session_id.clone(),
            started_at_ms: now_ms(),
            handoff_count,
            last_handoff_id,
            last_state_node_id,
        };

        let mut initial_prompt = config
            .initial_prompt
            .clone()
            .filter(|prompt| !prompt.trim().is_empty());
        let mut pending_system_prompt = (adapter.cli_name() == "agy")
            .then(|| agy_system_prompt(&self.repo_root, &config))
            .flatten();
        if let Some(prompt) = initial_prompt.as_mut() {
            if let Some(system_prompt) = pending_system_prompt.take() {
                *prompt = fold_system_prompt(&system_prompt, prompt);
            }
        }
        let managed = ManagedAgent {
            info: info.clone(),
            spawn_config: config,
            child: Some(Arc::clone(&child_arc)),
            stdin: stdin.clone(),
            pty: None,
            pending_system_prompt,
            reader_task: None,
            stderr_task: None,
        };
        self.agents.write().await.insert(agent_id.clone(), managed);

        // Background stdout NDJSON -> StreamEvent broadcast task.
        let reader_task = stdout_reader.map(|mut lines| {
            let agents_ref = Arc::clone(&self.agents);
            let events_tx = self.events_tx.clone();
            let agent_id_clone = agent_id.clone();
            let child_ref = Arc::clone(&child_arc);
            let cli_name = info.compute.cli.clone();
            let mode = info.mode;

            tokio::spawn(async move {
                let parser: Box<dyn AgentAdapter> = if mode == AdapterMode::InteractivePty {
                    Box::new(GenericPtyAdapter)
                } else {
                    adapter_for_cli(&cli_name)
                };

                let mut decoder = StreamDecoder::new(parser);

                while let Ok(Some(line)) = lines.next_line().await {
                    for event in decoder.decode(&line) {
                        {
                            let mut guard = agents_ref.write().await;
                            if let Some(entry) = guard.get_mut(&agent_id_clone) {
                                if entry.info.pid == Some(pid) {
                                    match &event {
                                        StreamEvent::SessionInit { session_id, .. } => {
                                            entry.info.session_id = Some(session_id.clone());
                                            entry.info.status = AgentStatus::Running;
                                        }
                                        StreamEvent::TurnComplete {
                                            session_id,
                                            is_error,
                                            ..
                                        } => {
                                            if let Some(sid) = session_id {
                                                entry.info.session_id = Some(sid.clone());
                                            }
                                            entry.info.status = if *is_error {
                                                AgentStatus::Failed
                                            } else {
                                                AgentStatus::Idle
                                            };
                                        }
                                        StreamEvent::Error {
                                            recoverable: false, ..
                                        } => {
                                            entry.info.status = AgentStatus::Failed;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        let _ = events_tx.send((agent_id_clone.clone(), event));
                    }
                }

                // Poll briefly for exit status after stdout EOF without blocking a worker thread.
                let mut exit_code = None;
                for _ in 0..10 {
                    let status_opt = {
                        let mut c = child_ref.lock().await;
                        c.try_wait().ok().flatten()
                    };
                    if let Some(status) = status_opt {
                        exit_code = status.code();
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }

                {
                    let mut guard = agents_ref.write().await;
                    if let Some(entry) = guard.get_mut(&agent_id_clone) {
                        if entry.info.pid == Some(pid)
                            && !matches!(
                                entry.info.status,
                                AgentStatus::Stopped | AgentStatus::HandingOff
                            )
                        {
                            entry.info.status = match exit_code {
                                Some(0) | None => AgentStatus::Stopped,
                                Some(_) => AgentStatus::Failed,
                            };
                            entry.info.pid = None;
                        }
                    }
                }

                let _ = events_tx.send((agent_id_clone, StreamEvent::Exited { exit_code }));
            })
        });

        // Drain stderr in background so the child process can never deadlock on a full pipe buffer.
        let stderr_task = stderr_reader.map(|mut lines| {
            let agent_id_clone = agent_id.clone();
            tokio::spawn(async move {
                while let Ok(Some(line)) = lines.next_line().await {
                    debug!(agent = %agent_id_clone, stderr = %line, "agent stderr");
                }
            })
        });

        {
            let mut guard = self.agents.write().await;
            if let Some(entry) = guard.get_mut(&agent_id) {
                entry.reader_task = reader_task;
                entry.stderr_task = stderr_task;
            }
        }

        // Send initial prompt turn to stdin if configured.
        if let (Some(prompt), Some(stdin_arc)) = (initial_prompt.as_deref(), stdin) {
            let encoded = adapter.format_user_turn(prompt)?;
            let mut writer = stdin_arc.lock().await;
            if let Err(err) = writer.write_line(&encoded).await {
                debug!("initial prompt stdin write for `{agent_id}` ended early: {err}");
            }
        }

        Ok(info)
    }

    pub async fn send_prompt(&self, agent_id: &str, prompt: &str) -> Result<()> {
        let (stdin, pty, cli, mode, status) = {
            let guard = self.agents.read().await;
            let entry = guard
                .get(agent_id)
                .ok_or_else(|| RlyError::AgentNotFound(agent_id.to_string()))?;
            (
                entry.stdin.clone(),
                entry.pty.clone(),
                entry.info.compute.cli.clone(),
                entry.info.mode,
                entry.info.status,
            )
        };

        if status == AgentStatus::Stopped {
            return Err(RlyError::Runtime(format!(
                "cannot send prompt to stopped agent `{agent_id}`"
            )));
        }

        let adapter: Box<dyn AgentAdapter> = if mode == AdapterMode::InteractivePty {
            Box::new(GenericPtyAdapter)
        } else {
            adapter_for_cli(&cli)
        };

        if let Some(stdin_arc) = stdin {
            // Taken under the stdin lock so that it lands in the first turn actually written.
            let mut writer = stdin_arc.lock().await;
            let system_prompt = self
                .agents
                .write()
                .await
                .get_mut(agent_id)
                .and_then(|entry| entry.pending_system_prompt.take());
            let encoded = match system_prompt {
                Some(system) => adapter.format_user_turn(&fold_system_prompt(&system, prompt))?,
                None => adapter.format_user_turn(prompt)?,
            };
            writer.write_line(&encoded).await?;
            let mut guard = self.agents.write().await;
            if let Some(entry) = guard.get_mut(agent_id) {
                entry.info.status = AgentStatus::Running;
            }
            return Ok(());
        }

        if let Some(pty_arc) = pty {
            let mut session = pty_arc.lock().await;
            session.write_input(adapter.format_user_turn(prompt)?.as_bytes())?;
            let mut guard = self.agents.write().await;
            if let Some(entry) = guard.get_mut(agent_id) {
                entry.info.status = AgentStatus::Running;
            }
            return Ok(());
        }

        // Dry-run registered agent: accept prompt cleanly without launching an OS process.
        Ok(())
    }

    pub async fn stop_agent(&self, agent_id: &str) -> Result<()> {
        let (child, stdin, pty, reader_task, stderr_task) = {
            let mut guard = self.agents.write().await;
            let entry = guard
                .get_mut(agent_id)
                .ok_or_else(|| RlyError::AgentNotFound(agent_id.to_string()))?;
            entry.info.status = AgentStatus::Stopped;
            entry.info.pid = None;
            (
                entry.child.take(),
                entry.stdin.take(),
                entry.pty.take(),
                entry.reader_task.take(),
                entry.stderr_task.take(),
            )
        };

        // Close stdin first to signal EOF cleanly.
        drop(stdin);

        let mut first_err = None;
        if let Some(child_arc) = child {
            let mut c = child_arc.lock().await;
            if let Err(err) = c.terminate() {
                first_err = Some(err);
            }
        }
        if let Some(pty_arc) = pty {
            let mut session = pty_arc.lock().await;
            if let Err(err) = session.terminate() {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        if let Some(task) = reader_task {
            task.abort();
        }
        if let Some(task) = stderr_task {
            task.abort();
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    pub async fn stop_all(&self) -> Result<()> {
        let ids: Vec<String> = self.agents.read().await.keys().cloned().collect();
        let mut first_err = None;
        for id in ids {
            if let Err(err) = self.stop_agent(&id).await {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    pub async fn get_agent(&self, agent_id: &str) -> Option<RuntimeAgentInfo> {
        self.agents
            .read()
            .await
            .get(agent_id)
            .map(|entry| entry.info.clone())
    }

    pub async fn list_agents(&self) -> Vec<RuntimeAgentInfo> {
        self.agents
            .read()
            .await
            .values()
            .map(|entry| entry.info.clone())
            .collect()
    }

    /// Execute the atomic `Checkpoint -> HandoffBrief -> Respawn` transition:
    /// 1. Anchor workspace to an immutable `StateNode` (`git.checkpoint_tree` + `store.append_state_node`).
    /// 2. Load pinned `#team-decisions` and verified progress from `StateStore`.
    /// 3. Compile and validate a bounded `HandoffBrief` (`<= 4,000` tokens).
    /// 4. Persist `HandoffBrief`, post to `#handoffs` bus channel, record `ComputeEvent`, and update workspace compute.
    /// 5. Terminate old agent process cleanly (reaping OS job / process group).
    /// 6. Respawn target CLI/model/effort in the same workspace seeding `append_system_prompt` via `format_handoff_system_prompt`
    ///    (folded into the first user turn for `agy`, which has no system prompt flag).
    pub async fn execute_handoff(
        &self,
        req: HandoffRequest,
        cli_binary_override: Option<PathBuf>,
        dry_run: bool,
    ) -> Result<HandoffOutcome> {
        let successor = Successor {
            cli_binary_override,
            ..Successor::default()
        };
        self.execute_handoff_as(req, successor, dry_run).await
    }

    /// [`Self::execute_handoff`] with what `successor` says about the new process. It is how a
    /// token reaches the successor of an agent that is not tracked here (after an `rlyd` restart)
    /// or whose token has changed since it was stopped.
    pub async fn execute_handoff_as(
        &self,
        req: HandoffRequest,
        successor: Successor,
        dry_run: bool,
    ) -> Result<HandoffOutcome> {
        // Resolve existing agent snapshot and mark as HandingOff if tracked.
        let existing_snapshot = {
            let mut guard = self.agents.write().await;
            if let Some(entry) = guard.get_mut(&req.agent_id) {
                entry.info.status = AgentStatus::HandingOff;
                Some((entry.info.clone(), entry.spawn_config.clone()))
            } else {
                None
            }
        };

        // Resolve workspace record from SQLite store.
        let workspace = match self.store.get_workspace(&req.workspace_id)? {
            Some(ws) => ws,
            None => {
                if let Some((ref info, _)) = existing_snapshot {
                    self.store
                        .get_workspace(&info.workspace_id)?
                        .ok_or_else(|| RlyError::WorkspaceNotFound(req.workspace_id.clone()))?
                } else {
                    return Err(RlyError::WorkspaceNotFound(req.workspace_id.clone()));
                }
            }
        };

        let (previous_compute, prev_handoff_count, role, prev_spawn_config) =
            if let Some((info, cfg)) = existing_snapshot {
                (info.compute, info.handoff_count, info.role, Some(cfg))
            } else {
                (workspace.compute.clone(), 0, workspace.role, None)
            };

        let new_compute = req
            .target_compute
            .clone()
            .unwrap_or_else(|| previous_compute.clone());

        // 1. Anchor workspace to immutable StateNode S_k.
        let state_id = format!("S_{}", new_ulid());
        let git_tree_sha = self
            .git
            .checkpoint_tree(&workspace.id, &workspace.path, &state_id)?;
        let intent = req
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("Handoff checkpoint ({})", req.trigger));

        let anchored_state_node = StateNode {
            id: state_id.clone(),
            git_tree_sha,
            parents: Vec::new(),
            workspace_id: workspace.id.clone(),
            agent_id: req.agent_id.clone(),
            role,
            compute: previous_compute.clone(),
            timestamp_ms: now_ms(),
            intent,
            handoff_id: None,
            ready_for_gate: false,
            touched_symbols: Vec::new(),
            verification: VerificationState::Unverified,
        };
        // The parent is the head at this moment: the snapshot may have waited for one that the
        // daemon took, and another process may record one now (`KNOWN-LIMITS.md` 7.5).
        let anchored_state_node = self.store.append_state_node(&anchored_state_node)?;

        // 2. Load pinned #team-decisions and verified StateNode progress.
        let pinned_decision_msgs = self.store.list_pinned_decisions()?;
        let pinned_decisions: Vec<String> = pinned_decision_msgs
            .iter()
            .map(|msg| format!("[{}] {}", msg.from_agent, msg.body))
            .collect();

        let ws_nodes = self.store.list_state_nodes(Some(&workspace.id))?;
        let verified_progress: Vec<String> = ws_nodes
            .iter()
            .filter(|n| n.verification.is_integrated())
            .map(|n| format!("{}: {} ({})", n.id, n.intent, n.verification.status_label()))
            .collect();

        // 3. Compile and validate bounded HandoffBrief (<= 4,000 tokens).
        let brief = compile_handoff_brief(
            &req,
            &anchored_state_node.id,
            verified_progress,
            pinned_decisions,
        )?;
        validate_handoff_brief(&brief)?;

        // 4. Persist HandoffBrief, post to #handoffs, record ComputeEvent, update workspace compute.
        self.store.insert_handoff_brief(&brief)?;

        let handoff_msg = AgentMessage {
            id: new_ulid(),
            channel: CHANNEL_HANDOFFS.to_string(),
            from_agent: req.agent_id.clone(),
            state_node_id: anchored_state_node.id.clone(),
            pinned: false,
            body: serde_json::to_string(&brief)?,
            timestamp_ms: now_ms(),
        };
        self.store.insert_message(&handoff_msg)?;

        let compute_event = ComputeEvent {
            id: format!("ce_{}", new_ulid()),
            agent_id: req.agent_id.clone(),
            workspace_id: workspace.id.clone(),
            from_compute: previous_compute.clone(),
            to_compute: new_compute.clone(),
            trigger: req.trigger,
            handoff_id: Some(brief.id.clone()),
            state_node_id: anchored_state_node.id.clone(),
            timestamp_ms: now_ms(),
        };
        self.store.insert_compute_event(&compute_event)?;
        self.store
            .update_workspace_compute(&workspace.id, &new_compute)?;

        // 5. Terminate old agent process cleanly (reaping Windows Job Object / Unix process group).
        if self.agents.read().await.contains_key(&req.agent_id) {
            self.stop_agent(&req.agent_id).await?;
        }

        // 6. Respawn target CLI/model/effort in the same workspace at S_k with HandoffBrief seeded.
        let system_prompt = format_handoff_system_prompt(&brief, &pinned_decision_msgs);
        let carried_override = if successor.cli_binary_override.is_some() {
            successor.cli_binary_override
        } else if new_compute.cli.eq_ignore_ascii_case(&previous_compute.cli) {
            prev_spawn_config
                .as_ref()
                .and_then(|cfg| cfg.cli_binary_override.clone())
        } else {
            None
        };

        let respawn_config = SpawnConfig {
            agent_id: req.agent_id.clone(),
            workspace_id: workspace.id.clone(),
            workspace_path: workspace.path.clone(),
            role,
            compute: new_compute.clone(),
            mode: prev_spawn_config
                .as_ref()
                .map(|c| c.mode)
                .unwrap_or(AdapterMode::StructuredStream),
            initial_prompt: Some(format!(
                "Resume work from handoff {} anchored at state {}. Follow the handoff brief and pinned #team-decisions.",
                brief.id, anchored_state_node.id
            )),
            append_system_prompt: Some(system_prompt),
            mcp_config_path: None,
            settings_path: None,
            json_schema: None,
            resume_session_id: None,
            agy_mode: prev_spawn_config.as_ref().and_then(|c| c.agy_mode.clone()),
            env: prev_spawn_config
                .as_ref()
                .map(|c| c.env.clone())
                .unwrap_or_default(),
            cli_binary_override: carried_override,
            extra_args: successor.extra_args.unwrap_or_else(|| {
                prev_spawn_config
                    .as_ref()
                    .map(|c| {
                        carry_extra_args(&c.extra_args, &previous_compute.cli, &new_compute.cli)
                    })
                    .unwrap_or_default()
            }),
            // The token stands for the agent's name, which the successor keeps.
            agent_token: successor.agent_token.or_else(|| {
                prev_spawn_config
                    .as_ref()
                    .and_then(|c| c.agent_token.clone())
            }),
            operator_dir: successor.operator_dir.or_else(|| {
                prev_spawn_config
                    .as_ref()
                    .and_then(|c| c.operator_dir.clone())
            }),
        };

        let respawned_info = self
            .spawn_agent_inner(
                respawn_config,
                dry_run,
                prev_handoff_count.saturating_add(1),
                Some(brief.id.clone()),
                Some(anchored_state_node.id.clone()),
            )
            .await?;

        Ok(HandoffOutcome {
            brief,
            anchored_state_node,
            previous_compute,
            new_compute,
            compute_event,
            respawned_pid: respawned_info.pid,
            respawned_session_id: respawned_info.session_id,
        })
    }
}

fn select_adapter(config: &SpawnConfig) -> Box<dyn AgentAdapter> {
    if config.mode == AdapterMode::InteractivePty {
        Box::new(GenericPtyAdapter)
    } else {
        adapter_for_cli(&config.compute.cli)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use rly_core::{
        ensure_relay_dirs, AgentRole, ComputeProfile, EffortLevel, GitCliPlumbing, HandoffTrigger,
        SqliteStateStore, VerificationReport, WorkspaceDriverKind, WorkspaceRecord,
        WorkspaceStatus, CHANNEL_TEAM_DECISIONS, MAX_HANDOFF_BRIEF_TOKENS,
    };
    use tempfile::tempdir;

    use super::*;
    use crate::process::is_pid_alive;

    fn init_test_repo(
        root: &Path,
    ) -> (Arc<SqliteStateStore>, Arc<GitCliPlumbing>, WorkspaceRecord) {
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_git(&["init"]);
        run_git(&["config", "core.autocrlf", "false"]);
        run_git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        run_git(&["config", "user.name", "Relay Test"]);
        run_git(&["config", "user.email", "test@relay.local"]);
        fs::write(root.join("README.md"), "# Relay Runtime Test\n").expect("write readme");
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "initial"]);

        ensure_relay_dirs(root).expect("ensure relay dirs");
        let store =
            Arc::new(SqliteStateStore::open(&rly_core::relay_db_path(root)).expect("open db"));
        let git = Arc::new(GitCliPlumbing::new(root).expect("git plumbing"));
        let base_tree = git.head_tree_sha().expect("head tree");

        let ws_path = rly_core::workspaces_dir(root).join("worker-backend");
        fs::create_dir_all(&ws_path).expect("create ws dir");
        git.materialize_tree("ws_worker_backend", &ws_path, &base_tree)
            .expect("materialize ws");

        let ws = WorkspaceRecord {
            id: "ws_worker_backend".to_string(),
            name: "worker-backend".to_string(),
            path: ws_path,
            agent_id: "worker-backend".to_string(),
            role: AgentRole::Worker,
            compute: ComputeProfile {
                cli: "claude".to_string(),
                model: "sonnet".to_string(),
                effort: EffortLevel::Medium,
            },
            base_tree_sha: base_tree,
            head_state_id: None,
            port_offset: 100,
            driver_kind: WorkspaceDriverKind::WindowsNtfsFallback,
            status: WorkspaceStatus::Active,
            created_at_ms: now_ms(),
        };
        store.insert_workspace(&ws).expect("insert workspace");

        (store, git, ws)
    }

    /// The dump is renamed into place, so that it is complete as soon as it exists.
    fn write_mock_stream_script(
        dir: &Path,
        name: &str,
        session_id: &str,
        dump_prompt_file: Option<&Path>,
    ) -> PathBuf {
        #[cfg(windows)]
        {
            let path = dir.join(format!("{name}.cmd"));
            let dump_line = match dump_prompt_file {
                Some(p) => format!(
                    "powershell -NoProfile -Command \"[Environment]::GetEnvironmentVariable('RLY_HANDOFF_SYSTEM_PROMPT') | Set-Content -LiteralPath '{0}.tmp'; Move-Item -LiteralPath '{0}.tmp' '{0}'\"\r\n",
                    p.display()
                ),
                None => String::new(),
            };
            let script = format!(
                "@echo off\r\n\
                 {dump_line}\
                 echo {{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{session_id}\",\"model\":\"mock-model\"}}\r\n\
                 set /p TURN=\r\n\
                 echo {{\"type\":\"assistant\",\"text\":\"ack-turn\"}}\r\n\
                 echo {{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"{session_id}\",\"result\":\"done\",\"total_cost_usd\":0.01,\"usage\":{{\"input_tokens\":120,\"output_tokens\":40}}}}\r\n\
                 ping -n 30 127.0.0.1 >nul\r\n"
            );
            fs::write(&path, script).expect("write mock cmd");
            path
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join(format!("{name}.sh"));
            let dump_line = match dump_prompt_file {
                Some(p) => format!(
                    "printf '%s' \"$RLY_HANDOFF_SYSTEM_PROMPT\" > '{0}.tmp' && mv '{0}.tmp' '{0}'\n",
                    p.display()
                ),
                None => String::new(),
            };
            let script = format!(
                "#!/bin/sh\n\
                 {dump_line}\
                 printf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{session_id}\",\"model\":\"mock-model\"}}'\n\
                 read -r TURN\n\
                 printf '%s\\n' '{{\"type\":\"assistant\",\"text\":\"ack-turn\"}}'\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"{session_id}\",\"result\":\"done\",\"total_cost_usd\":0.01,\"usage\":{{\"input_tokens\":120,\"output_tokens\":40}}}}'\n\
                 sleep 30\n"
            );
            fs::write(&path, script).expect("write mock sh");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
            path
        }
    }

    #[tokio::test]
    async fn runtime_manager_dry_run_lifecycle() {
        let dir = tempdir().expect("tempdir");
        let (store, git, ws) = init_test_repo(dir.path());
        let mgr = RuntimeManager::new(dir.path(), store, git);

        let cfg = SpawnConfig {
            agent_id: "worker-backend".to_string(),
            workspace_id: ws.id.clone(),
            workspace_path: ws.path.clone(),
            role: AgentRole::Worker,
            compute: ws.compute.clone(),
            mode: AdapterMode::StructuredStream,
            initial_prompt: Some("Bootstrap".to_string()),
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

        let info = mgr.spawn_agent(cfg, true).await.expect("dry-run spawn");
        assert_eq!(info.status, AgentStatus::Idle);
        assert!(info.pid.is_none());
        assert_eq!(mgr.list_agents().await.len(), 1);
        assert!(dir
            .path()
            .join(".relay/runtime/worker-backend/mcp-config.json")
            .is_file());

        mgr.send_prompt("worker-backend", "hello")
            .await
            .expect("dry-run prompt");
        mgr.stop_agent("worker-backend")
            .await
            .expect("stop dry-run");
        assert_eq!(
            mgr.get_agent("worker-backend").await.unwrap().status,
            AgentStatus::Stopped
        );
    }

    /// Mock speaking the native agy stream: records each stdin line, then answers with a
    /// `result` whose usage is the running session total (100 input tokens per turn).
    fn write_native_agy_mock(dir: &Path, stdin_log: &Path) -> PathBuf {
        #[cfg(windows)]
        {
            let script = dir.join("mock-agy.ps1");
            fs::write(
                &script,
                format!(
                    "$total = 0\r\n\
                     while ($null -ne ($line = [Console]::In.ReadLine())) {{\r\n\
                       [IO.File]::AppendAllText('{}', $line + \"`n\")\r\n\
                       $total += 100\r\n\
                       [Console]::Out.WriteLine('{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"c1\",\"status\":\"SUCCESS\",\"response\":\"ok\",\"usage\":{{\"input_tokens\":' + $total + '}}}}}}')\r\n\
                       [Console]::Out.Flush()\r\n\
                     }}\r\n",
                    stdin_log.display()
                ),
            )
            .expect("write mock ps1");
            let path = dir.join("mock-agy.cmd");
            fs::write(
                &path,
                format!(
                    "@powershell -NoProfile -ExecutionPolicy Bypass -File \"{}\"\r\n",
                    script.display()
                ),
            )
            .expect("write mock cmd");
            path
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join("mock-agy.sh");
            fs::write(
                &path,
                format!(
                    "#!/bin/sh\n\
                     total=0\n\
                     while IFS= read -r line; do\n\
                       printf '%s\\n' \"$line\" >> '{}'\n\
                       total=$((total + 100))\n\
                       printf '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"c1\",\"status\":\"SUCCESS\",\"response\":\"ok\",\"usage\":{{\"input_tokens\":%s}}}}}}\\n' \"$total\"\n\
                     done\n",
                    stdin_log.display()
                ),
            )
            .expect("write mock sh");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
            path
        }
    }

    async fn next_turn_input_tokens(rx: &mut broadcast::Receiver<(String, StreamEvent)>) -> u64 {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let (_, StreamEvent::TurnComplete { usage, .. }) =
                    rx.recv().await.expect("event stream open")
                {
                    return usage.expect("turn usage").input_tokens;
                }
            }
        })
        .await
        .expect("turn should complete")
    }

    #[tokio::test]
    async fn agy_gets_the_system_prompt_in_its_first_turn_only_and_reports_per_turn_usage() {
        for initial_prompt in [Some("first".to_string()), None] {
            let dir = tempdir().expect("tempdir");
            let scripts_dir = tempdir().expect("scripts dir");
            let (store, git, ws) = init_test_repo(dir.path());
            let stdin_log = scripts_dir.path().join("stdin.ndjson");
            let mgr = RuntimeManager::new(dir.path(), store, git);
            let mut rx = mgr.subscribe();

            let spawned_with_prompt = initial_prompt.is_some();
            mgr.spawn_agent(
                SpawnConfig {
                    agent_id: "worker-agy".to_string(),
                    workspace_id: ws.id.clone(),
                    workspace_path: ws.path.clone(),
                    role: AgentRole::Worker,
                    compute: ComputeProfile {
                        cli: "agy".to_string(),
                        ..ws.compute.clone()
                    },
                    mode: AdapterMode::StructuredStream,
                    initial_prompt,
                    append_system_prompt: Some("Obey #team-decisions".to_string()),
                    mcp_config_path: None,
                    settings_path: None,
                    json_schema: None,
                    resume_session_id: None,
                    agy_mode: None,
                    env: BTreeMap::new(),
                    cli_binary_override: Some(write_native_agy_mock(
                        scripts_dir.path(),
                        &stdin_log,
                    )),
                    extra_args: Vec::new(),
                    agent_token: None,
                    operator_dir: None,
                },
                false,
            )
            .await
            .expect("spawn mock agy");

            if !spawned_with_prompt {
                mgr.send_prompt("worker-agy", "first")
                    .await
                    .expect("first prompt");
            }
            assert_eq!(next_turn_input_tokens(&mut rx).await, 100);
            mgr.send_prompt("worker-agy", "second")
                .await
                .expect("second prompt");
            assert_eq!(next_turn_input_tokens(&mut rx).await, 100);
            mgr.stop_all().await.expect("stop");

            let turns: Vec<String> = fs::read_to_string(&stdin_log)
                .expect("stdin log")
                .lines()
                .map(|line| {
                    let turn: serde_json::Value = serde_json::from_str(line).expect("turn json");
                    turn["message"]["content"][0]["text"]
                        .as_str()
                        .expect("turn text")
                        .to_string()
                })
                .collect();
            let [first, second] = turns.as_slice() else {
                panic!("expected two turns, got {turns:?}");
            };
            assert!(
                first.starts_with("Obey #team-decisions\n\nRelay confines this session"),
                "{first}"
            );
            assert!(first.ends_with("\n\n---\n\nfirst"), "{first}");
            assert_eq!(second, "second");
        }
    }

    #[tokio::test]
    async fn a_handoff_gives_the_successor_what_the_caller_says() {
        let dir = tempdir().expect("tempdir");
        let (store, git, ws) = init_test_repo(dir.path());
        let mgr = RuntimeManager::new(dir.path(), store, git);
        let request = |cli: &str| HandoffRequest {
            agent_id: "worker-backend".to_string(),
            workspace_id: ws.id.clone(),
            trigger: HandoffTrigger::ComputeEscalation,
            pinned_objective: "Finish".to_string(),
            summary: None,
            ruled_out_paths: Vec::new(),
            next_actions: Vec::new(),
            target_compute: Some(ComputeProfile {
                cli: cli.to_string(),
                ..ws.compute.clone()
            }),
        };
        let successor = |token: &str| Successor {
            cli_binary_override: Some("mock-cli".into()),
            extra_args: Some(vec!["--permission-mode".into(), "plan".into()]),
            agent_token: Some(AgentToken::new(token)),
            operator_dir: Some(dir.path().join("operator")),
        };
        let tracked = || async {
            mgr.agents.read().await["worker-backend"]
                .spawn_config
                .clone()
        };

        // Not tracked, as after an `rlyd` restart. The arguments are not translated.
        mgr.execute_handoff_as(request("agy"), successor("first"), true)
            .await
            .expect("handoff of an untracked agent");
        let config = tracked().await;
        assert_eq!(config.agent_token, Some(AgentToken::new("first")));
        assert_eq!(config.operator_dir, Some(dir.path().join("operator")));
        assert_eq!(config.cli_binary_override, Some("mock-cli".into()));
        assert_eq!(config.extra_args, ["--permission-mode", "plan"]);

        // Stopped, and given a new token.
        mgr.stop_agent("worker-backend").await.expect("stop");
        mgr.execute_handoff_as(request("claude"), successor("second"), true)
            .await
            .expect("handoff of a stopped agent");
        assert_eq!(tracked().await.agent_token, Some(AgentToken::new("second")));

        // Nothing said: as in the tracked configuration.
        mgr.execute_handoff_as(request("claude"), Successor::default(), true)
            .await
            .expect("handoff");
        let config = tracked().await;
        assert_eq!(config.agent_token, Some(AgentToken::new("second")));
        assert_eq!(config.cli_binary_override, Some("mock-cli".into()));
        assert_eq!(config.extra_args, ["--permission-mode", "plan"]);
    }

    /// `KNOWN-LIMITS.md` 7.5: the handoff took its parent from before the snapshot, so a state
    /// that the daemon recorded meanwhile was gone from the history of the workspace.
    #[tokio::test]
    async fn a_handoff_builds_on_the_state_recorded_during_its_snapshot() {
        let dir = tempdir().expect("tempdir");
        let (store, git, ws) = init_test_repo(dir.path());
        // A filter that the snapshot waits in until the other state is recorded. It ends with
        // the folder of its marks too, so a failed test leaves no process.
        let marks = tempdir().expect("marks");
        let (reached, go) = (marks.path().join("reached"), marks.path().join("go"));
        let sh = |path: &Path| path.to_string_lossy().replace('\\', "/");
        let clean = format!(
            ": > '{0}'; while [ -e '{0}' ] && [ ! -e '{1}' ]; do sleep 0.05; done; cat",
            sh(&reached),
            sh(&go)
        );
        let set = Command::new("git")
            .args(["config", "filter.hold.clean", &clean])
            .current_dir(dir.path())
            .status()
            .expect("git config");
        assert!(set.success());
        fs::write(ws.path.join(".gitattributes"), "held.txt filter=hold\n").expect("attributes");
        fs::write(ws.path.join("held.txt"), "held\n").expect("file");

        let other = StateNode {
            id: new_ulid(),
            git_tree_sha: ws.base_tree_sha.clone(),
            parents: Vec::new(),
            workspace_id: ws.id.clone(),
            agent_id: ws.agent_id.clone(),
            role: ws.role,
            compute: ws.compute.clone(),
            timestamp_ms: now_ms(),
            intent: "recorded meanwhile".to_string(),
            handoff_id: None,
            ready_for_gate: true,
            touched_symbols: Vec::new(),
            verification: VerificationState::Queued,
        };
        // A thread, because the snapshot blocks the one that this test runs on.
        let recorder = std::thread::spawn({
            let (store, other) = (Arc::clone(&store), other.clone());
            move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                while !reached.exists() && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let in_snapshot = reached.exists();
                let recorded = store.insert_state_node(&other).and_then(|()| {
                    store.update_workspace_head(&other.workspace_id, Some(&other.id))
                });
                fs::write(go, "").expect("let the snapshot go on");
                recorded.expect("record the other state");
                assert!(in_snapshot, "the handoff's snapshot did not run the filter");
            }
        });

        let mgr = RuntimeManager::new(dir.path(), Arc::clone(&store) as Arc<dyn StateStore>, git);
        let request = HandoffRequest {
            agent_id: ws.agent_id.clone(),
            workspace_id: ws.id.clone(),
            trigger: HandoffTrigger::ConsecutiveGateFailures,
            pinned_objective: "Finish".to_string(),
            summary: None,
            ruled_out_paths: Vec::new(),
            next_actions: Vec::new(),
            target_compute: None,
        };
        let outcome = mgr.execute_handoff(request, None, true).await;
        recorder.join().expect("recorder");

        let anchored = outcome.expect("handoff").anchored_state_node;
        assert_eq!(anchored.parents, [other.id]);
        let head = store.get_workspace(&ws.id).expect("get ws").expect("ws");
        assert_eq!(head.head_state_id, Some(anchored.id));
    }

    /// A store in which `other` is recorded for the workspace at the moment the handoff records
    /// its anchor state, as a second process (`rly checkpoint`) can do. Only what a handoff
    /// without a process needs is passed on; the daemon's own state keeps its empty defaults.
    struct RecordsMeanwhile {
        inner: Arc<SqliteStateStore>,
        other: StateNode,
    }

    impl RecordsMeanwhile {
        fn record_other(&self) -> Result<()> {
            self.inner.append_state_node(&self.other).map(|_| ())
        }
    }

    macro_rules! passed_on {
        ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
            $(fn $name(&self, $($arg: $ty),*) -> Result<$ret> {
                self.inner.$name($($arg),*)
            })*
        };
    }

    impl StateStore for RecordsMeanwhile {
        fn insert_state_node(&self, node: &StateNode) -> Result<()> {
            self.record_other()?;
            self.inner.insert_state_node(node)
        }
        fn append_state_node(&self, node: &StateNode) -> Result<StateNode> {
            self.record_other()?;
            self.inner.append_state_node(node)
        }
        passed_on! {
            insert_workspace(ws: &WorkspaceRecord) -> ();
            get_workspace(id: &str) -> Option<WorkspaceRecord>;
            list_workspaces() -> Vec<WorkspaceRecord>;
            update_workspace_head(id: &str, head: Option<&str>) -> ();
            update_workspace_compute(id: &str, compute: &ComputeProfile) -> ();
            next_port_offset(base: u16, step: u16) -> u16;
            get_state_node(id: &str) -> Option<StateNode>;
            list_state_nodes(id: Option<&str>) -> Vec<StateNode>;
            list_ready_queue() -> Vec<StateNode>;
            update_state_verification(id: &str, state: &VerificationState) -> ();
            record_verification_run(run: &rly_core::VerificationRunRecord) -> ();
            list_verification_runs(id: Option<&str>) -> Vec<rly_core::VerificationRunRecord>;
            insert_handoff_brief(brief: &rly_core::HandoffBrief) -> ();
            get_handoff_brief(id: &str) -> Option<rly_core::HandoffBrief>;
            list_handoff_briefs(agent: Option<&str>) -> Vec<rly_core::HandoffBrief>;
            insert_message(msg: &AgentMessage) -> ();
            list_messages(channel: Option<&str>) -> Vec<AgentMessage>;
            list_messages_since(channel: Option<&str>, since: Option<&str>) -> Vec<AgentMessage>;
            list_pinned_decisions() -> Vec<AgentMessage>;
            insert_compute_event(event: &ComputeEvent) -> ();
            list_compute_events(agent: Option<&str>) -> Vec<ComputeEvent>;
            upsert_semantic_lease(lease: &rly_core::SemanticLease) -> ();
            list_semantic_leases() -> Vec<rly_core::SemanticLease>;
            replace_semantic_leases(ws: &str, file: &str, leases: &[rly_core::SemanticLease]) -> ();
            delete_semantic_leases(ws: &str, file: Option<&str>) -> usize;
            insert_semantic_alert(alert: &rly_core::SemanticAlert) -> ();
            list_semantic_alerts(agent: Option<&str>, since: Option<&str>) -> Vec<rly_core::SemanticAlert>;
            get_meta(key: &str) -> Option<String>;
            set_meta(key: &str, value: &str) -> ();
        }
    }

    /// The handoff read the head, then inserted its state, then moved the head: a state recorded
    /// between those calls was gone from the history (`KNOWN-LIMITS.md` 7.5).
    #[tokio::test]
    async fn a_state_recorded_while_a_handoff_records_its_own_stays_in_the_history() {
        let dir = tempdir().expect("tempdir");
        let (store, git, ws) = init_test_repo(dir.path());
        let other = StateNode {
            id: new_ulid(),
            git_tree_sha: ws.base_tree_sha.clone(),
            parents: Vec::new(),
            workspace_id: ws.id.clone(),
            agent_id: ws.agent_id.clone(),
            role: ws.role,
            compute: ws.compute.clone(),
            timestamp_ms: now_ms(),
            intent: "recorded meanwhile".to_string(),
            handoff_id: None,
            ready_for_gate: true,
            touched_symbols: Vec::new(),
            verification: VerificationState::Queued,
        };
        let racing = Arc::new(RecordsMeanwhile {
            inner: Arc::clone(&store),
            other: other.clone(),
        });
        let mgr = RuntimeManager::new(dir.path(), racing, git);
        let request = HandoffRequest {
            agent_id: ws.agent_id.clone(),
            workspace_id: ws.id.clone(),
            trigger: HandoffTrigger::ConsecutiveGateFailures,
            pinned_objective: "Finish".to_string(),
            summary: None,
            ruled_out_paths: Vec::new(),
            next_actions: Vec::new(),
            target_compute: None,
        };

        let outcome = mgr.execute_handoff(request, None, true).await;

        let anchored = outcome.expect("handoff").anchored_state_node;
        assert_eq!(anchored.parents, [other.id]);
        let head = store.get_workspace(&ws.id).expect("get ws").expect("ws");
        assert_eq!(head.head_state_id, Some(anchored.id));
    }

    /// `KNOWN-LIMITS.md` 6.4: nothing swept a workspace for what an earlier session planted
    /// below its top level, where no permission rule reaches.
    #[tokio::test]
    async fn a_spawn_moves_planted_agent_configuration_out_of_the_workspace() {
        let dir = tempdir().expect("tempdir");
        let (store, git, ws) = init_test_repo(dir.path());
        let settings = "[agents]\nguard = [\"plugins.json\"]\n";
        fs::write(dir.path().join("relay.toml"), settings).expect("relay.toml");
        let planted = ["sub/.claude/skills/x/SKILL.md", "sub/plugins.json"];
        for path in planted {
            let file = ws.path.join(path);
            fs::create_dir_all(file.parent().expect("parent")).expect("folder");
            fs::write(file, "planted\n").expect("plant");
        }
        // Committed on the checked-out branch after the workspace was made, as a promote does.
        let landed = "later/.claude/settings.json";
        for root in [dir.path(), ws.path.as_path()] {
            fs::create_dir_all(root.join("later/.claude")).expect("folder");
            fs::write(root.join(landed), "{}\n").expect("file");
        }
        for args in [vec!["add", "-f", landed], vec!["commit", "-m", "landed"]] {
            let done = Command::new("git")
                .args(&args)
                .current_dir(dir.path())
                .output()
                .expect("git");
            assert!(done.status.success(), "{args:?}: {done:?}");
        }
        // The handoff checkpoints the workspace before the successor starts, so the head's tree
        // holds the planted files by then.
        let mgr = RuntimeManager::new(dir.path(), Arc::clone(&store) as Arc<dyn StateStore>, git);
        let request = HandoffRequest {
            agent_id: ws.agent_id.clone(),
            workspace_id: ws.id.clone(),
            trigger: HandoffTrigger::ContextThreshold,
            pinned_objective: "Finish".to_string(),
            summary: None,
            ruled_out_paths: Vec::new(),
            next_actions: Vec::new(),
            target_compute: None,
        };
        mgr.execute_handoff(request, None, true)
            .await
            .expect("handoff");

        for path in planted {
            assert!(!ws.path.join(path).exists(), "{path}");
        }
        assert!(ws.path.join(landed).is_file(), "moved what `main` has");
        let quarantine = dir.path().join(".relay/quarantine").join(&ws.agent_id);
        assert!(quarantine.join("sub/.claude/skills/x/SKILL.md").is_file());
        assert!(quarantine.join("sub/plugins.json").is_file());
        for channel in [
            format!("dm:{}", ws.agent_id),
            CHANNEL_GATE_EVENTS.to_string(),
        ] {
            let said = store.list_messages(Some(&channel)).expect("messages");
            assert_eq!(said.len(), 1, "{channel}: {said:?}");
            assert!(
                said[0].body.contains("sub/.claude, sub/plugins.json"),
                "{said:?}"
            );
        }
    }

    /// What was promoted to any branch, and what the gate holds in shadow-main, is the
    /// project's: moved out of the workspace, the next promote would delete it.
    #[tokio::test]
    async fn a_spawn_leaves_what_was_promoted_elsewhere_or_verified() {
        let dir = tempdir().expect("tempdir");
        let (store, git, ws) = init_test_repo(dir.path());
        let run = |args: &[&str]| {
            let done = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .expect("git");
            assert!(done.status.success(), "{args:?}: {done:?}");
            String::from_utf8_lossy(&done.stdout).trim().to_string()
        };
        let home = run(&["rev-parse", "--abbrev-ref", "HEAD"]);
        // A commit on a branch of its own, and its file in the workspace.
        let elsewhere = |branch: &str, file: &str| {
            run(&["checkout", "-b", branch]);
            for root in [dir.path(), ws.path.as_path()] {
                let path = root.join(file);
                fs::create_dir_all(path.parent().expect("parent")).expect("folder");
                fs::write(path, "{}\n").expect("file");
            }
            run(&["add", "-f", file]);
            run(&["commit", "-m", branch]);
            let commit = run(&["rev-parse", "HEAD"]);
            run(&["checkout", &home]);
            commit
        };
        let released = "rel/.claude/settings.json";
        let merged_away = "old/.claude/settings.json";
        let verified = "ver/.claude/settings.json";
        let release = elsewhere("release", released);
        let gone = elsewhere("gone", merged_away);
        let gated = elsewhere("gated", verified);
        run(&[
            "update-ref",
            rly_core::SHADOW_MAIN_REF,
            &format!("{gated}^{{tree}}"),
        ]);
        run(&["branch", "-D", "gone", "gated"]);
        // As the gate records its promotes.
        let promoted = serde_json::json!({ "release": release, "gone": gone });
        store
            .set_meta("promoted_branches", &promoted.to_string())
            .expect("meta");
        let planted = ws.path.join("sub/.claude/settings.json");
        fs::create_dir_all(planted.parent().expect("parent")).expect("folder");
        fs::write(&planted, "planted\n").expect("plant");

        let mgr = RuntimeManager::new(dir.path(), Arc::clone(&store) as Arc<dyn StateStore>, git);
        let request = HandoffRequest {
            agent_id: ws.agent_id.clone(),
            workspace_id: ws.id.clone(),
            trigger: HandoffTrigger::ContextThreshold,
            pinned_objective: "Finish".to_string(),
            summary: None,
            ruled_out_paths: Vec::new(),
            next_actions: Vec::new(),
            target_compute: None,
        };
        mgr.execute_handoff(request, None, true)
            .await
            .expect("handoff");

        assert!(!planted.exists(), "the sweep did not run");
        for path in [released, merged_away, verified] {
            assert!(ws.path.join(path).is_file(), "moved {path}");
        }
    }

    /// A spawn without a process, which sweeps the workspace like any other.
    async fn dry_spawn(mgr: &RuntimeManager, ws: &WorkspaceRecord) -> Result<RuntimeAgentInfo> {
        let config = SpawnConfig {
            agent_id: ws.agent_id.clone(),
            workspace_id: ws.id.clone(),
            workspace_path: ws.path.clone(),
            role: ws.role,
            compute: ws.compute.clone(),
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
        mgr.spawn_agent(config, true).await
    }

    fn write_file(path: &Path) {
        fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        fs::write(path, "{}\n").expect("file");
    }

    /// `copy_ignored` takes patterns: what Relay copied by one is not planted.
    #[tokio::test]
    async fn a_spawn_leaves_what_copy_ignored_copied_by_pattern() {
        let dir = tempdir().expect("tempdir");
        let (store, git, ws) = init_test_repo(dir.path());
        let settings = "[workspace]\ncopy_ignored = [\"packages/*/.claude/settings.local.json\"]\n";
        fs::write(dir.path().join("relay.toml"), settings).expect("relay.toml");
        let copied = "packages/a/.claude/settings.local.json";
        write_file(&dir.path().join(copied));
        write_file(&ws.path.join(copied));
        // One that the pattern matches but the repository does not have, so Relay did not copy
        // it, and one beside the copied file.
        let planted = [
            "packages/b/.claude/settings.local.json",
            "packages/a/.claude/settings.json",
        ];
        planted
            .iter()
            .for_each(|path| write_file(&ws.path.join(path)));

        let mgr = RuntimeManager::new(dir.path(), store, git);
        dry_spawn(&mgr, &ws).await.expect("spawn");

        assert!(ws.path.join(copied).is_file(), "moved what Relay copied");
        for path in planted {
            assert!(!ws.path.join(path).exists(), "{path}");
        }
    }

    /// Takes a right on a folder away from the user, until it is dropped.
    struct Denied(std::path::PathBuf);

    impl Denied {
        /// `rights` as `icacls` names them; `mode` is what Unix leaves the folder with.
        #[allow(unused_variables)]
        fn new(folder: std::path::PathBuf, rights: &str, mode: u32) -> Self {
            #[cfg(windows)]
            {
                let user = std::env::var("USERNAME").expect("user");
                let done = Command::new("icacls")
                    .arg(&folder)
                    .args(["/deny", &format!("{user}:({rights})")])
                    .output()
                    .expect("icacls");
                assert!(done.status.success(), "{done:?}");
            }
            #[cfg(unix)]
            fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .expect("chmod");
            Self(folder)
        }

        /// No listing; it can still be moved (Unix: that takes the right to write in it).
        #[cfg(any(windows, target_os = "linux"))]
        fn listing(folder: std::path::PathBuf) -> Self {
            Self::new(folder, "RD", 0o300)
        }
    }

    impl Drop for Denied {
        fn drop(&mut self) {
            #[cfg(windows)]
            if let Ok(user) = std::env::var("USERNAME") {
                let _ = Command::new("icacls")
                    .arg(&self.0)
                    .args(["/remove:d", &user])
                    .output();
            }
            #[cfg(unix)]
            let _ =
                fs::set_permissions(&self.0, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        }
    }

    /// An agent or a test suite can leave either behind, and every later spawn of the
    /// workspace failed.
    #[cfg(any(windows, target_os = "linux"))]
    #[tokio::test]
    async fn a_folder_with_an_odd_name_or_that_cannot_be_listed_does_not_stop_a_spawn() {
        let dir = tempdir().expect("tempdir");
        let (store, git, ws) = init_test_repo(dir.path());
        #[cfg(windows)]
        let odd: std::ffi::OsString =
            std::os::windows::ffi::OsStringExt::from_wide(&[0x61, 0xD800, 0x62]);
        #[cfg(not(windows))]
        let odd: std::ffi::OsString =
            std::os::unix::ffi::OsStringExt::from_vec(vec![b'a', 0xff, b'b']);
        let below_odd = ws.path.join(odd).join("inner/.claude/settings.json");
        write_file(&below_odd);
        let planted = ws.path.join("sub/.claude/settings.json");
        write_file(&planted);
        write_file(&ws.path.join("locked/file.txt"));
        let locked = Denied::listing(ws.path.join("locked"));
        // Root may list anything.
        let refused = fs::read_dir(&locked.0).is_err();
        // A guarded one may be read by its name, so it is moved unseen.
        write_file(&ws.path.join("closed/.claude/settings.json"));
        let mut closed = Denied::listing(ws.path.join("closed/.claude"));

        let mgr = RuntimeManager::new(dir.path(), Arc::clone(&store) as Arc<dyn StateStore>, git);
        dry_spawn(&mgr, &ws).await.expect("spawn");

        assert!(!planted.exists());
        assert!(!below_odd.exists(), "not swept below the odd name");
        assert!(!closed.0.exists(), "left the folder that cannot be listed");
        // Where it is now, for its rights to be given back.
        closed.0 = dir
            .path()
            .join(".relay/quarantine/worker-backend/closed/.claude");
        if refused {
            let said = store
                .list_messages(Some(CHANNEL_GATE_EVENTS))
                .expect("messages");
            assert!(
                said.iter()
                    .any(|m| m.body.contains("could not look into `locked`")),
                "{said:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_folder_that_can_be_neither_listed_nor_moved_is_named() {
        let dir = tempdir().expect("tempdir");
        let (store, git, ws) = init_test_repo(dir.path());
        write_file(&ws.path.join("stuck/.claude/settings.json"));
        // Neither it may be deleted, nor may its parent delete it.
        let parent = Denied::new(ws.path.join("stuck"), "DC", 0o500);
        let stuck = Denied::new(ws.path.join("stuck/.claude"), "RD,DE", 0o000);
        // Root may do all of it.
        if fs::read_dir(&stuck.0).is_ok() {
            return;
        }

        let mgr = RuntimeManager::new(dir.path(), Arc::clone(&store) as Arc<dyn StateStore>, git);
        dry_spawn(&mgr, &ws).await.expect("spawn");

        assert!(stuck.0.exists(), "{}", parent.0.display());
        let said = store
            .list_messages(Some(CHANNEL_GATE_EVENTS))
            .expect("messages");
        assert!(
            said.iter()
                .any(|m| m.body.contains("could not look into `stuck/.claude`")),
            "{said:?}"
        );
    }

    /// A junction on Windows (no privilege needed), a symlink elsewhere.
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(windows)]
        assert!(Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([link, target])
            .output()
            .expect("mklink")
            .status
            .success());
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("symlink");
    }

    #[tokio::test]
    async fn the_sweep_does_not_write_through_a_link_below_quarantine() {
        for linked in [
            ".relay/quarantine",
            ".relay/quarantine/worker-backend",
            ".relay/quarantine/worker-backend/sub",
        ] {
            let dir = tempdir().expect("tempdir");
            let (store, git, ws) = init_test_repo(dir.path());
            let planted = ws.path.join("sub/.claude/settings.json");
            write_file(&planted);
            let outside = tempdir().expect("outside");
            // `mklink` takes no forward slash.
            let link = dir
                .path()
                .join(linked.split('/').collect::<std::path::PathBuf>());
            fs::create_dir_all(link.parent().expect("parent")).expect("folder");
            link_dir(outside.path(), &link);

            let mgr = RuntimeManager::new(dir.path(), store, git);
            let err = dry_spawn(&mgr, &ws).await.expect_err(linked).to_string();

            assert!(err.contains("is a link"), "{linked}: {err}");
            assert!(planted.is_file(), "{linked}");
            let written = fs::read_dir(outside.path()).expect("outside").count();
            assert_eq!(written, 0, "{linked}: wrote through the link");
        }
    }

    #[tokio::test]
    async fn execute_handoff_checkpoints_compiles_brief_reaps_old_and_respawns_target() {
        let dir = tempdir().expect("tempdir");
        let scripts_dir = tempdir().expect("scripts dir");
        let (store, git, ws) = init_test_repo(dir.path());

        // Pin an architectural invariant to #team-decisions.
        store
            .insert_message(&AgentMessage {
                id: new_ulid(),
                channel: CHANNEL_TEAM_DECISIONS.to_string(),
                from_agent: "lead-architect".to_string(),
                state_node_id: "root".to_string(),
                pinned: true,
                body: "Use strict Zod v4 schemas on every API boundary".to_string(),
                timestamp_ms: now_ms(),
            })
            .expect("pin decision");

        // Record a prior VERIFIED_INTEGRATED node in this workspace.
        let prev_verified_id = format!("S_{}", new_ulid());
        store
            .insert_state_node(&StateNode {
                id: prev_verified_id.clone(),
                git_tree_sha: ws.base_tree_sha.clone(),
                parents: Vec::new(),
                workspace_id: ws.id.clone(),
                agent_id: "worker-backend".to_string(),
                role: AgentRole::Worker,
                compute: ws.compute.clone(),
                timestamp_ms: now_ms(),
                intent: "Implemented AuthSession struct".to_string(),
                handoff_id: None,
                ready_for_gate: true,
                touched_symbols: Vec::new(),
                verification: VerificationState::Integrated(VerificationReport {
                    command: "cargo test".to_string(),
                    exit_code: 0,
                    stdout: "ok".to_string(),
                    stderr: String::new(),
                    duration_ms: 42,
                    blamed_workspace_id: None,
                    blamed_state_id: None,
                    conflicts: Vec::new(),
                    summary: "passed".to_string(),
                }),
            })
            .expect("insert verified node");
        store
            .update_workspace_head(&ws.id, Some(&prev_verified_id))
            .expect("set head");

        let claude_mock =
            write_mock_stream_script(scripts_dir.path(), "mock-claude", "sess_claude_1", None);
        let token = AgentToken::new("worker-backend-token");
        let operator = scripts_dir.path().join("operator");
        let prompt_dump = scripts_dir.path().join("respawned_prompt.txt");
        let agy_mock = write_mock_stream_script(
            scripts_dir.path(),
            "mock-agy",
            "sess_agy_2",
            Some(&prompt_dump),
        );

        let mgr = RuntimeManager::new(
            dir.path(),
            Arc::clone(&store) as Arc<dyn StateStore>,
            Arc::clone(&git) as Arc<dyn GitPlumbing>,
        );
        let mut rx = mgr.subscribe();

        let spawned = mgr
            .spawn_agent(
                SpawnConfig {
                    agent_id: "worker-backend".to_string(),
                    workspace_id: ws.id.clone(),
                    workspace_path: ws.path.clone(),
                    role: AgentRole::Worker,
                    compute: ws.compute.clone(),
                    mode: AdapterMode::StructuredStream,
                    initial_prompt: Some("Start task".to_string()),
                    append_system_prompt: None,
                    mcp_config_path: None,
                    settings_path: None,
                    json_schema: None,
                    resume_session_id: None,
                    agy_mode: None,
                    env: BTreeMap::new(),
                    cli_binary_override: Some(claude_mock),
                    extra_args: vec!["--permission-mode".into(), "acceptEdits".into()],
                    agent_token: Some(token.clone()),
                    operator_dir: Some(operator.clone()),
                },
                false,
            )
            .await
            .expect("spawn live mock claude");

        let old_pid = spawned.pid.expect("live pid");
        assert!(is_pid_alive(old_pid));

        // Wait until SessionInit + TurnComplete arrive over the broadcast channel.
        let mut saw_init = false;
        let mut saw_turn_complete = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !(saw_init && saw_turn_complete) && tokio::time::Instant::now() < deadline {
            if let Ok(Ok((aid, ev))) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
            {
                if aid == "worker-backend" {
                    match ev {
                        StreamEvent::SessionInit { session_id, .. } => {
                            assert_eq!(session_id, "sess_claude_1");
                            saw_init = true;
                        }
                        StreamEvent::TurnComplete { .. } => {
                            saw_turn_complete = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        assert!(
            saw_init,
            "should have observed SessionInit from mock claude"
        );
        assert!(
            saw_turn_complete,
            "should have observed TurnComplete from mock claude"
        );
        assert_eq!(
            mgr.get_agent("worker-backend")
                .await
                .unwrap()
                .session_id
                .as_deref(),
            Some("sess_claude_1")
        );

        // Simulate real workspace file edit before handoff.
        fs::write(
            ws.path.join("auth.rs"),
            "pub fn verify_pkce() -> bool { true }\n",
        )
        .expect("write workspace edit");

        // Trigger cross-vendor handoff + compute escalation: claude/sonnet -> agy/gemini-4-neon/high.
        let target_compute = ComputeProfile {
            cli: "agy".to_string(),
            model: "gemini-4-neon".to_string(),
            effort: EffortLevel::High,
        };
        let outcome = mgr
            .execute_handoff(
                HandoffRequest {
                    agent_id: "worker-backend".to_string(),
                    workspace_id: ws.id.clone(),
                    trigger: HandoffTrigger::ComputeEscalation,
                    pinned_objective: "Finish OAuth2 + PKCE and pass Shadow Gate".to_string(),
                    summary: Some("Added auth.rs PKCE helper".to_string()),
                    ruled_out_paths: vec!["Cookie-only session rejected".to_string()],
                    next_actions: vec!["Wire auth.rs into login router".to_string()],
                    target_compute: Some(target_compute.clone()),
                },
                Some(agy_mock),
                false,
            )
            .await
            .expect("execute atomic handoff");

        // 1. Old process must be terminated & reaped.
        for _ in 0..40 {
            if !is_pid_alive(old_pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!is_pid_alive(old_pid), "old agent process must be reaped");

        // 2. Anchored StateNode preserves the workspace file edit and advances workspace head.
        assert_eq!(outcome.anchored_state_node.parents, vec![prev_verified_id]);
        let tracked = git
            .list_tracked_files(&outcome.anchored_state_node.git_tree_sha)
            .expect("list tracked files");
        assert!(
            tracked.iter().any(|f| f == "auth.rs"),
            "anchored checkpoint tree must include auth.rs, got {tracked:?}"
        );
        let updated_ws = store
            .get_workspace(&ws.id)
            .expect("get ws")
            .expect("ws exists");
        assert_eq!(
            updated_ws.head_state_id.as_deref(),
            Some(outcome.anchored_state_node.id.as_str())
        );
        // The chosen permission mode survives in the new CLI's own spelling.
        assert_eq!(
            mgr.agents.read().await["worker-backend"]
                .spawn_config
                .extra_args,
            ["--mode", "accept-edits"]
        );
        // The successor runs under the same name, with the same token and operator folder.
        {
            let agents = mgr.agents.read().await;
            let successor = &agents["worker-backend"].spawn_config;
            assert_eq!(successor.agent_token.as_ref(), Some(&token));
            assert_eq!(successor.operator_dir.as_ref(), Some(&operator));
        }
        let bridge = fs::read_to_string(
            dir.path()
                .join(".relay/runtime/worker-backend/.agents/plugins/relay/mcp_config.json"),
        )
        .expect("successor's MCP config");
        assert!(bridge.contains(token.expose()), "{bridge}");
        assert_eq!(updated_ws.compute, target_compute);

        // 3. HandoffBrief persisted, bounded, and posted to #handoffs + ComputeEvent logged.
        assert!(outcome.brief.token_count <= MAX_HANDOFF_BRIEF_TOKENS);
        assert!(outcome
            .brief
            .pinned_decisions
            .iter()
            .any(|d| d.contains("Zod v4")));
        assert!(outcome
            .brief
            .verified_progress
            .iter()
            .any(|p| p.contains("AuthSession")));
        assert_eq!(
            store
                .get_handoff_brief(&outcome.brief.id)
                .expect("get brief")
                .expect("brief persisted")
                .id,
            outcome.brief.id
        );
        let handoff_msgs = store
            .list_messages(Some(CHANNEL_HANDOFFS))
            .expect("list #handoffs");
        assert_eq!(handoff_msgs.len(), 1);
        assert!(handoff_msgs[0].body.contains(&outcome.brief.id));

        let compute_events = store
            .list_compute_events(Some("worker-backend"))
            .expect("list compute events");
        assert_eq!(compute_events.len(), 1);
        assert_eq!(compute_events[0].from_compute.cli, "claude");
        assert_eq!(compute_events[0].to_compute.cli, "agy");

        // 4. Respawned agy process received the compiled HandoffBrief + #team-decisions.
        let new_pid = outcome.respawned_pid.expect("respawned pid");
        assert_ne!(new_pid, old_pid);

        let wait_dump = tokio::time::Instant::now() + Duration::from_secs(10);
        while !prompt_dump.exists() && tokio::time::Instant::now() < wait_dump {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let seeded_prompt = fs::read_to_string(&prompt_dump).expect("read seeded prompt dump");
        assert!(seeded_prompt.contains(&outcome.brief.id));
        assert!(seeded_prompt.contains("Use strict Zod v4 schemas"));
        assert!(seeded_prompt.contains("Cookie-only session rejected"));
        assert!(seeded_prompt.contains("Wire auth.rs into login router"));

        let agent_info = mgr.get_agent("worker-backend").await.expect("agent info");
        assert_eq!(agent_info.handoff_count, 1);
        assert_eq!(
            agent_info.last_handoff_id.as_deref(),
            Some(outcome.brief.id.as_str())
        );
        assert_eq!(
            agent_info.last_state_node_id.as_deref(),
            Some(outcome.anchored_state_node.id.as_str())
        );

        // 5. stop_all cleanly reaps the respawned process.
        mgr.stop_all().await.expect("stop all");
        for _ in 0..40 {
            if !is_pid_alive(new_pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !is_pid_alive(new_pid),
            "respawned process must be reaped on stop_all"
        );
    }
}
