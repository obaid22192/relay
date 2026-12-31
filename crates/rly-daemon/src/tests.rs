use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use rly_core::{
    daemon_lock_path, new_ulid, now_ms, AgentMessage, AgentRole, AgentStatus, ApiComputeRequest,
    ApiErrorBody, BusSendRequest, ComputeEvent, ContextPolicy, DaemonEvent, DaemonLockInfo,
    DaemonStatusResponse, EffortLevel, GovernanceMode, HandoffBrief, HandoffOutcome,
    HandoffRequest, HandoffTrigger, HealthResponse, HookPreEditRequest, HookPreEditResponse,
    JsonRpcRequest, JsonRpcResponse, PendingApproval, ResolveApprovalRequest,
    ResolveApprovalResponse, Result, RlyError, RuntimeAgentInfo, SpawnAgentRequest, SpawnConfig,
    StateNode, StreamEvent, TeamControlRequest, TeamControlResponse, TelemetryIngestRequest,
    TelemetryIngestResponse, TokenUsage, VerificationState, CHANNEL_AST_ALERTS,
    CHANNEL_TEAM_DECISIONS, ROUTE_APPROVALS, ROUTE_BUS_MESSAGES, ROUTE_BUS_SEND, ROUTE_HEALTH,
    ROUTE_HOOK_PRE_EDIT, ROUTE_RPC, ROUTE_STATUS, ROUTE_TEAM_CONTROL,
};
use rly_runtime::Successor;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::{broadcast, Mutex, RwLock};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::lock::{read_live_daemon_lock, reap_stale_lock, write_lock_file};
use crate::state::{AgentPolicyRecord, RuntimeBackend};
use crate::{start_daemon, start_daemon_inner, DaemonConfig};

/// Deterministic in-process mock runtime for unit-testing autonomous/supervised handoffs,
/// stream event ingestion, and graceful shutdown without invoking external CLIs.
pub struct MockRuntime {
    pub agents: RwLock<BTreeMap<String, RuntimeAgentInfo>>,
    events_tx: broadcast::Sender<(String, StreamEvent)>,
    pub stop_all_called: AtomicBool,
    pub handoff_calls: RwLock<Vec<HandoffRequest>>,
    /// `(agent_id, prompt)` in delivery order.
    pub prompts: RwLock<Vec<(String, String)>>,
    /// Reported by an agent's old process right before a handoff replaces it.
    pub last_words: RwLock<Vec<StreamEvent>>,
    pub spawned: RwLock<Vec<SpawnConfig>>,
    /// How each handoff started the new process.
    pub respawned: RwLock<Vec<Successor>>,
    /// Hold it to keep handoffs and spawns from getting on.
    pub start_gate: Mutex<()>,
    /// While set, a handoff stops the agent and then fails with this text.
    pub handoff_error: RwLock<Option<String>>,
    /// While set, a handoff panics.
    pub handoff_panics: AtomicBool,
}

impl MockRuntime {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(256);
        Self {
            agents: RwLock::new(BTreeMap::new()),
            events_tx,
            stop_all_called: AtomicBool::new(false),
            handoff_calls: RwLock::new(Vec::new()),
            prompts: RwLock::new(Vec::new()),
            last_words: RwLock::new(Vec::new()),
            spawned: RwLock::new(Vec::new()),
            respawned: RwLock::new(Vec::new()),
            start_gate: Mutex::new(()),
            handoff_error: RwLock::new(None),
            handoff_panics: AtomicBool::new(false),
        }
    }

    pub fn emit_stream(&self, agent_id: &str, event: StreamEvent) {
        let _ = self.events_tx.send((agent_id.to_string(), event));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(String, StreamEvent)> {
        self.events_tx.subscribe()
    }

    pub async fn spawn_agent(
        &self,
        config: SpawnConfig,
        _dry_run: bool,
    ) -> Result<RuntimeAgentInfo> {
        self.spawned.write().await.push(config.clone());
        drop(self.start_gate.lock().await);
        let info = RuntimeAgentInfo {
            agent_id: config.agent_id.clone(),
            workspace_id: config.workspace_id,
            workspace_path: config.workspace_path,
            role: config.role,
            compute: config.compute,
            mode: config.mode,
            status: AgentStatus::Running,
            pid: Some(4242),
            session_id: Some(format!("sess-{}", config.agent_id)),
            started_at_ms: now_ms(),
            handoff_count: 0,
            last_handoff_id: None,
            last_state_node_id: None,
        };
        self.agents
            .write()
            .await
            .insert(config.agent_id, info.clone());
        Ok(info)
    }

    pub async fn send_prompt(&self, agent_id: &str, prompt: &str) -> Result<()> {
        if self.agents.read().await.contains_key(agent_id) {
            self.prompts
                .write()
                .await
                .push((agent_id.to_string(), prompt.to_string()));
            Ok(())
        } else {
            Err(RlyError::AgentNotFound(agent_id.to_string()))
        }
    }

    pub async fn stop_agent(&self, agent_id: &str) -> Result<()> {
        let mut map = self.agents.write().await;
        let agent = map
            .get_mut(agent_id)
            .ok_or_else(|| RlyError::AgentNotFound(agent_id.to_string()))?;
        agent.status = AgentStatus::Stopped;
        agent.pid = None;
        Ok(())
    }

    pub async fn stop_all(&self) -> Result<()> {
        self.stop_all_called.store(true, Ordering::SeqCst);
        let mut map = self.agents.write().await;
        for agent in map.values_mut() {
            agent.status = AgentStatus::Stopped;
            agent.pid = None;
        }
        Ok(())
    }

    pub async fn get_agent(&self, agent_id: &str) -> Option<RuntimeAgentInfo> {
        self.agents.read().await.get(agent_id).cloned()
    }

    pub async fn list_agents(&self) -> Vec<RuntimeAgentInfo> {
        self.agents.read().await.values().cloned().collect()
    }

    pub async fn execute_handoff(
        &self,
        req: HandoffRequest,
        successor: Successor,
    ) -> Result<HandoffOutcome> {
        self.respawned.write().await.push(successor);
        self.handoff_calls.write().await.push(req.clone());
        drop(self.start_gate.lock().await);
        if self.handoff_panics.load(Ordering::SeqCst) {
            panic!("the mock handoff panics");
        }
        if let Some(error) = self.handoff_error.read().await.clone() {
            self.stop_agent(&req.agent_id).await?;
            return Err(RlyError::Runtime(error));
        }
        let last_words = std::mem::take(&mut *self.last_words.write().await);
        if !last_words.is_empty() {
            for event in last_words {
                self.emit_stream(&req.agent_id, event);
            }
            // Stopping and respawning a real process takes longer than reading its output.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        let mut map = self.agents.write().await;
        let agent = map
            .get_mut(&req.agent_id)
            .ok_or_else(|| RlyError::AgentNotFound(req.agent_id.clone()))?;

        let prev_compute = agent.compute.clone();
        let new_compute = req
            .target_compute
            .clone()
            .unwrap_or_else(|| prev_compute.clone());
        let handoff_id = new_ulid();
        let state_id = new_ulid();
        let new_pid = agent.pid.unwrap_or(4242) + 1;
        let new_session = format!("sess-{}-{}", req.agent_id, agent.handoff_count + 1);

        agent.compute = new_compute.clone();
        agent.status = AgentStatus::Running;
        agent.pid = Some(new_pid);
        agent.session_id = Some(new_session.clone());
        agent.handoff_count += 1;
        agent.last_handoff_id = Some(handoff_id.clone());
        agent.last_state_node_id = Some(state_id.clone());

        let brief = HandoffBrief {
            id: handoff_id.clone(),
            agent_id: req.agent_id.clone(),
            anchored_state_id: state_id.clone(),
            pinned_objective: req.pinned_objective,
            verified_progress: vec!["mock verified progress".to_string()],
            pinned_decisions: vec![],
            ruled_out_paths: req.ruled_out_paths,
            next_actions: req.next_actions,
            token_count: 64,
        };

        let anchored_state_node = StateNode {
            id: state_id.clone(),
            git_tree_sha: "0000000000000000000000000000000000000000".to_string(),
            parents: vec![],
            workspace_id: req.workspace_id.clone(),
            agent_id: req.agent_id.clone(),
            role: agent.role,
            compute: prev_compute.clone(),
            timestamp_ms: now_ms(),
            intent: req
                .summary
                .unwrap_or_else(|| format!("handoff ({})", req.trigger)),
            handoff_id: Some(handoff_id.clone()),
            ready_for_gate: false,
            touched_symbols: vec![],
            verification: VerificationState::Unverified,
        };

        let compute_event = ComputeEvent {
            id: new_ulid(),
            agent_id: req.agent_id,
            workspace_id: req.workspace_id,
            from_compute: prev_compute.clone(),
            to_compute: new_compute.clone(),
            trigger: req.trigger,
            handoff_id: Some(handoff_id),
            state_node_id: state_id,
            timestamp_ms: now_ms(),
        };

        Ok(HandoffOutcome {
            brief,
            anchored_state_node,
            previous_compute: prev_compute,
            new_compute,
            compute_event,
            respawned_pid: Some(new_pid),
            respawned_session_id: Some(new_session),
        })
    }
}

/// A repository in a temporary folder that has room beside it: see [`test_config`].
pub(crate) struct TestRepo {
    root: PathBuf,
    _folder: TempDir,
}

impl TestRepo {
    pub(crate) fn path(&self) -> &Path {
        &self.root
    }
}

pub(crate) fn init_test_git_repo() -> TestRepo {
    let folder = TempDir::new().expect("create tempdir");
    let repo = TestRepo {
        root: folder.path().join("repo"),
        _folder: folder,
    };
    let root = repo.path();
    fs::create_dir(root).expect("create the repository folder");

    run_git(root, &["init"]);
    // The tests compare file contents byte for byte, whatever the machine's Git is set to.
    run_git(root, &["config", "core.autocrlf", "false"]);
    run_git(root, &["config", "user.email", "test@relay.local"]);
    run_git(root, &["config", "user.name", "Relay Test"]);
    fs::write(root.join("README.md"), "# Relay Test Repo\n").expect("write README");
    run_git(root, &["add", "README.md"]);
    run_git(root, &["commit", "-m", "initial commit"]);

    repo
}

/// Any port, and an operator folder beside the [`TestRepo`] at `repo`, which goes away with it.
pub(crate) fn test_config(repo: &Path) -> DaemonConfig {
    DaemonConfig {
        port: 0,
        operator_dir: Some(repo.with_file_name("operator")),
        ..DaemonConfig::new(repo)
    }
}

pub(crate) fn run_git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn auth_enforces_401_vs_200_and_lockfile_cleanup() {
    let repo = init_test_git_repo();
    let cfg = test_config(repo.path());

    let handle = start_daemon(cfg).await.expect("start daemon");
    let lock = handle.lock_info().clone();

    assert_ne!(lock.port, 0, "ephemeral port must be recorded in lockfile");
    assert_eq!(lock.token.len(), 64, "32-byte hex token must be 64 chars");
    assert!(daemon_lock_path(repo.path()).exists());
    assert_eq!(
        read_live_daemon_lock(repo.path()).expect("read live lock"),
        Some(lock.clone())
    );

    let client = Client::new();

    // Unauthenticated /health -> 200 OK
    let health_res = client
        .get(format!("{}{}", lock.base_url(), ROUTE_HEALTH))
        .send()
        .await
        .expect("GET /health");
    assert_eq!(health_res.status(), StatusCode::OK);
    let health: HealthResponse = health_res.json().await.expect("parse HealthResponse");
    assert_eq!(health.status, "ok");
    assert_eq!(health.pid, lock.pid);

    // Missing token on /api/v1/status -> 401 JSON ApiErrorBody
    let no_auth_res = client
        .get(format!("{}{}", lock.base_url(), ROUTE_STATUS))
        .send()
        .await
        .expect("GET /api/v1/status no auth");
    assert_eq!(no_auth_res.status(), StatusCode::UNAUTHORIZED);
    let err_body: ApiErrorBody = no_auth_res.json().await.expect("parse ApiErrorBody");
    assert_eq!(err_body.code.as_deref(), Some("unauthorized"));

    // Wrong token on /api/v1/status -> 401
    let bad_auth_res = client
        .get(format!("{}{}", lock.base_url(), ROUTE_STATUS))
        .bearer_auth("wrong-token")
        .send()
        .await
        .expect("GET /api/v1/status bad auth");
    assert_eq!(bad_auth_res.status(), StatusCode::UNAUTHORIZED);

    // Wrong token on /rpc -> 401
    let bad_rpc_res = client
        .post(format!("{}{}", lock.base_url(), ROUTE_RPC))
        .bearer_auth("wrong-token")
        .json(&JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(1),
            method: "status".to_string(),
            params: json!({}),
        })
        .send()
        .await
        .expect("POST /rpc bad auth");
    assert_eq!(bad_rpc_res.status(), StatusCode::UNAUTHORIZED);

    // Missing token on /ws -> rejected
    let ws_err = connect_async(lock.ws_url()).await;
    assert!(ws_err.is_err(), "/ws without token must be rejected");

    // Valid Bearer token on /api/v1/status -> 200 OK
    let ok_res = client
        .get(format!("{}{}", lock.base_url(), ROUTE_STATUS))
        .bearer_auth(&lock.token)
        .send()
        .await
        .expect("GET /api/v1/status valid auth");
    assert_eq!(ok_res.status(), StatusCode::OK);
    let status: DaemonStatusResponse = ok_res.json().await.expect("parse DaemonStatusResponse");
    assert_eq!(status.port, lock.port);

    // Shutdown removes .relay/daemon.json
    handle.shutdown().await.expect("shutdown daemon");
    assert!(
        !daemon_lock_path(repo.path()).exists(),
        ".relay/daemon.json must be removed on shutdown"
    );
}

#[test]
fn stale_lock_reaping_removes_dead_pid_and_corrupt_lockfiles() {
    let repo = init_test_git_repo();

    // No lockfile -> reap returns false.
    assert!(!reap_stale_lock(repo.path()).expect("reap empty"));

    // Dead PID lockfile -> read_live_daemon_lock returns None, reap removes it.
    let stale = DaemonLockInfo {
        pid: 999_999_999,
        host: "127.0.0.1".to_string(),
        port: 7501,
        token: "deadbeef".to_string(),
        repo_root: repo.path().to_path_buf(),
        started_at_ms: now_ms(),
        version: "0.1.0".to_string(),
        operator_lock: None,
    };
    write_lock_file(repo.path(), &stale).expect("write stale lock");
    assert!(daemon_lock_path(repo.path()).exists());
    assert!(read_live_daemon_lock(repo.path())
        .expect("read stale lock")
        .is_none());
    assert!(reap_stale_lock(repo.path()).expect("reap dead pid"));
    assert!(!daemon_lock_path(repo.path()).exists());
    assert!(!reap_stale_lock(repo.path()).expect("reap second time"));

    // Corrupt JSON lockfile -> reap removes it.
    fs::write(daemon_lock_path(repo.path()), "{not valid json").expect("write corrupt lock");
    assert!(reap_stale_lock(repo.path()).expect("reap corrupt lock"));
    assert!(!daemon_lock_path(repo.path()).exists());

    // Live PID (current process) -> reap returns false and keeps lockfile.
    let live = DaemonLockInfo {
        pid: std::process::id(),
        ..stale
    };
    write_lock_file(repo.path(), &live).expect("write live lock");
    assert_eq!(
        read_live_daemon_lock(repo.path()).expect("read live"),
        Some(live)
    );
    assert!(!reap_stale_lock(repo.path()).expect("do not reap live pid"));
    assert!(daemon_lock_path(repo.path()).exists());
}

#[tokio::test]
async fn bus_auto_pin_ws_broadcast_since_id_and_pre_edit_hook() {
    let repo = init_test_git_repo();
    let cfg = test_config(repo.path());

    let handle = start_daemon(cfg).await.expect("start daemon");
    let lock = handle.operator_lock_info().clone();
    let client = Client::new();

    let mut request = lock.ws_url().into_client_request().expect("ws request");
    let bearer = format!("Bearer {}", lock.token).parse().expect("header");
    request.headers_mut().insert("authorization", bearer);
    let (mut ws_stream, _) = connect_async(request).await.expect("connect ws");

    // Send a #team-decisions message (pinned=false in request, must auto-pin!).
    let decision_msg: AgentMessage = client
        .post(format!("{}{}", lock.base_url(), ROUTE_BUS_SEND))
        .bearer_auth(&lock.token)
        .json(&BusSendRequest {
            channel: CHANNEL_TEAM_DECISIONS.to_string(),
            body: "Use Zod v4 at all API boundaries".to_string(),
            from_agent: Some("lead-1".to_string()),
            state_node_id: None,
            pinned: false,
        })
        .send()
        .await
        .expect("POST /api/v1/bus/send")
        .json()
        .await
        .expect("parse AgentMessage");

    assert!(
        decision_msg.pinned,
        "#team-decisions messages must be auto-pinned"
    );

    // Verify WebSocket received DaemonEvent::BusMessage.
    let frame = tokio::time::timeout(Duration::from_secs(3), ws_stream.next())
        .await
        .expect("ws recv timeout")
        .expect("ws stream item")
        .expect("ws frame ok");
    let text = match frame {
        WsMessage::Text(t) => t,
        other => panic!("expected text WS frame, got {other:?}"),
    };
    let ws_event: DaemonEvent = serde_json::from_str(&text).expect("parse DaemonEvent");
    match ws_event {
        DaemonEvent::BusMessage { message } => {
            assert_eq!(message.id, decision_msg.id);
            assert!(message.pinned);
            assert_eq!(message.body, "Use Zod v4 at all API boundaries");
        }
        other => panic!("expected BusMessage event, got {other:?}"),
    }

    // Send an #ast-alerts message.
    let alert_msg: AgentMessage = client
        .post(format!("{}{}", lock.base_url(), ROUTE_BUS_SEND))
        .bearer_auth(&lock.token)
        .json(&BusSendRequest {
            channel: CHANNEL_AST_ALERTS.to_string(),
            body: "Soft-lease collision on CheckoutSession::validate".to_string(),
            from_agent: Some("rly-gate".to_string()),
            state_node_id: None,
            pinned: false,
        })
        .send()
        .await
        .expect("POST #ast-alerts")
        .json()
        .await
        .expect("parse alert AgentMessage");

    // Test since_id filtering.
    let since_msgs: Vec<AgentMessage> = client
        .get(format!(
            "{}{}?since_id={}",
            lock.base_url(),
            ROUTE_BUS_MESSAGES,
            decision_msg.id
        ))
        .bearer_auth(&lock.token)
        .send()
        .await
        .expect("GET /api/v1/bus/messages?since_id=...")
        .json()
        .await
        .expect("parse filtered messages");
    assert_eq!(since_msgs.len(), 1);
    assert_eq!(since_msgs[0].id, alert_msg.id);

    // Test /api/v1/hook/pre-edit injects both #team-decisions and #ast-alerts.
    let hook_resp: HookPreEditResponse = client
        .post(format!("{}{}", lock.base_url(), ROUTE_HOOK_PRE_EDIT))
        .bearer_auth(&lock.token)
        .json(&HookPreEditRequest {
            agent_id: "worker-1".to_string(),
            file_path: Some("src/checkout.rs".to_string()),
            tool_name: Some("Edit".to_string()),
            workspace: None,
            symbols: Vec::new(),
        })
        .send()
        .await
        .expect("POST /api/v1/hook/pre-edit")
        .json()
        .await
        .expect("parse HookPreEditResponse");
    assert!(hook_resp.allow);
    assert_eq!(hook_resp.team_decisions.len(), 1);
    assert_eq!(hook_resp.alerts.len(), 1);
    assert!(hook_resp
        .injected_context
        .contains("Use Zod v4 at all API boundaries"));
    assert!(hook_resp
        .injected_context
        .contains("CheckoutSession::validate"));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn json_rpc_dispatches_methods_and_errors() {
    let repo = init_test_git_repo();
    let cfg = test_config(repo.path());

    let handle = start_daemon(cfg).await.expect("start daemon");
    let lock = handle.operator_lock_info().clone();
    let client = Client::new();
    let rpc_url = format!("{}{}", lock.base_url(), ROUTE_RPC);

    // status
    let status_rpc: JsonRpcResponse = client
        .post(&rpc_url)
        .bearer_auth(&lock.token)
        .json(&JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!("req-1"),
            method: "status".to_string(),
            params: json!({}),
        })
        .send()
        .await
        .expect("rpc status")
        .json()
        .await
        .expect("parse rpc status");
    assert!(status_rpc.error.is_none());
    assert_eq!(status_rpc.id, json!("req-1"));
    assert_eq!(
        status_rpc.result.as_ref().unwrap()["port"].as_u64(),
        Some(lock.port as u64)
    );

    // bus.send + bus.messages
    let send_rpc: JsonRpcResponse = client
        .post(&rpc_url)
        .bearer_auth(&lock.token)
        .json(&JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(2),
            method: "bus.send".to_string(),
            params: json!({
                "channel": "#team-decisions",
                "body": "Prefer deterministic builds",
                "from_agent": "lead-rpc"
            }),
        })
        .send()
        .await
        .expect("rpc bus.send")
        .json()
        .await
        .expect("parse rpc bus.send");
    assert!(send_rpc.error.is_none());
    assert_eq!(send_rpc.result.as_ref().unwrap()["pinned"], json!(true));

    let list_rpc: JsonRpcResponse = client
        .post(&rpc_url)
        .bearer_auth(&lock.token)
        .json(&JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(3),
            method: "bus.messages".to_string(),
            params: json!({ "channel": "#team-decisions" }),
        })
        .send()
        .await
        .expect("rpc bus.messages")
        .json()
        .await
        .expect("parse rpc bus.messages");
    assert!(list_rpc.error.is_none());
    assert_eq!(
        list_rpc.result.as_ref().unwrap().as_array().unwrap().len(),
        1
    );

    // Unknown method -> -32601
    let unknown_rpc: JsonRpcResponse = client
        .post(&rpc_url)
        .bearer_auth(&lock.token)
        .json(&JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(4),
            method: "does.not.exist".to_string(),
            params: json!({}),
        })
        .send()
        .await
        .expect("rpc unknown")
        .json()
        .await
        .expect("parse rpc unknown");
    assert_eq!(unknown_rpc.error.as_ref().map(|e| e.code), Some(-32601));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn autonomous_and_supervised_telemetry_approvals_and_team_control() {
    let repo = init_test_git_repo();
    let mock = Arc::new(MockRuntime::new());
    let cfg = test_config(repo.path());

    let handle = start_daemon_inner(cfg, Some(RuntimeBackend::Mock(Arc::clone(&mock))))
        .await
        .expect("start daemon with mock runtime");
    let lock = handle.operator_lock_info().clone();
    let state = handle.state();
    let client = Client::new();

    // Spawn worker-1 via API.
    let worker: RuntimeAgentInfo = client
        .post(format!("{}/api/v1/agents/spawn", lock.base_url()))
        .bearer_auth(&lock.token)
        .json(&SpawnAgentRequest {
            name: "worker-1".to_string(),
            role: Some(AgentRole::Worker),
            cli: "claude".to_string(),
            model: Some("sonnet".to_string()),
            effort: Some(EffortLevel::Medium),
            mode: Default::default(),
            prompt: Some("Build auth flow".to_string()),
            workspace_name: None,
            cli_binary_override: None,
            extra_args: vec![],
            env: BTreeMap::new(),
            dry_run: true,
        })
        .send()
        .await
        .expect("spawn worker-1")
        .json()
        .await
        .expect("parse RuntimeAgentInfo");
    assert_eq!(worker.agent_id, "worker-1");

    // Configure ContextPolicy: warn_at = 0.70, compact_at = 0.80, auto_handoff_respawn.
    state.agent_policies.write().await.insert(
        "worker-1".to_string(),
        AgentPolicyRecord {
            context_policy: Some(ContextPolicy {
                warn_at: 0.70,
                compact_at: 0.80,
                strategy: "auto_handoff_respawn".to_string(),
            }),
            pinned_objective: "Build auth flow".to_string(),
            cli_binary_override: None,
            extra_args: vec![],
            env: BTreeMap::new(),
            permission_mode: None,
            dry_run: true,
        },
    );

    // 1) Autonomous mode: crossing compact_at triggers automatic handoff immediately.
    let auto_resp: TelemetryIngestResponse = client
        .post(format!(
            "{}/api/v1/agents/worker-1/telemetry",
            lock.base_url()
        ))
        .bearer_auth(&lock.token)
        .json(&TelemetryIngestRequest {
            usage: Some(TokenUsage {
                input_tokens: 170_000,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                context_window: 200_000,
                cost_usd: 0.42,
                context_used: 0,
            }),
            gate_failed: None,
            summary: Some("Context pressure high".to_string()),
        })
        .send()
        .await
        .expect("POST telemetry autonomous")
        .json()
        .await
        .expect("parse TelemetryIngestResponse");

    assert!(
        auto_resp.handoff.is_some(),
        "autonomous mode + auto_handoff_respawn must trigger handoff automatically"
    );
    assert!(auto_resp.pending_approval.is_none());
    assert_eq!(auto_resp.telemetry.handoff_count, 1);
    assert_eq!(auto_resp.telemetry.utilization, 0.0);

    // 2) Autonomous mode: 2 consecutive gate failures trigger ConsecutiveGateFailures handoff.
    let fail1: TelemetryIngestResponse = client
        .post(format!(
            "{}/api/v1/agents/worker-1/telemetry",
            lock.base_url()
        ))
        .bearer_auth(&lock.token)
        .json(&TelemetryIngestRequest {
            usage: None,
            gate_failed: Some(true),
            summary: None,
        })
        .send()
        .await
        .expect("gate fail 1")
        .json()
        .await
        .expect("parse gate fail 1");
    assert!(fail1.handoff.is_none());
    assert_eq!(fail1.telemetry.consecutive_gate_failures, 1);

    let fail2: TelemetryIngestResponse = client
        .post(format!(
            "{}/api/v1/agents/worker-1/telemetry",
            lock.base_url()
        ))
        .bearer_auth(&lock.token)
        .json(&TelemetryIngestRequest {
            usage: None,
            gate_failed: Some(true),
            summary: None,
        })
        .send()
        .await
        .expect("gate fail 2")
        .json()
        .await
        .expect("parse gate fail 2");
    assert!(fail2.handoff.is_some());
    assert_eq!(
        fail2.handoff.as_ref().unwrap().compute_event.trigger,
        HandoffTrigger::ConsecutiveGateFailures
    );
    assert_eq!(fail2.telemetry.handoff_count, 2);

    // 3) Supervised mode: crossing compact_at creates PendingApproval instead of auto-executing.
    *state.governance_mode.write().await = GovernanceMode::Supervised;

    let sup_resp: TelemetryIngestResponse = client
        .post(format!(
            "{}/api/v1/agents/worker-1/telemetry",
            lock.base_url()
        ))
        .bearer_auth(&lock.token)
        .json(&TelemetryIngestRequest {
            usage: Some(TokenUsage {
                input_tokens: 180_000,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                context_window: 200_000,
                cost_usd: 0.50,
                context_used: 0,
            }),
            gate_failed: None,
            summary: Some("Supervised context limit".to_string()),
        })
        .send()
        .await
        .expect("POST telemetry supervised")
        .json()
        .await
        .expect("parse supervised TelemetryIngestResponse");

    assert!(sup_resp.handoff.is_none());
    let approval = sup_resp
        .pending_approval
        .expect("supervised mode must return PendingApproval");
    assert!(!approval.resolved);

    // Listed in GET /api/v1/approvals
    let approvals: Vec<PendingApproval> = client
        .get(format!("{}{}", lock.base_url(), ROUTE_APPROVALS))
        .bearer_auth(&lock.token)
        .send()
        .await
        .expect("GET approvals")
        .json()
        .await
        .expect("parse approvals");
    assert!(approvals.iter().any(|a| a.id == approval.id));

    // Resolve with approve=true -> executes deferred handoff!
    let resolved: ResolveApprovalResponse = client
        .post(format!(
            "{}/api/v1/approvals/{}/resolve",
            lock.base_url(),
            approval.id
        ))
        .bearer_auth(&lock.token)
        .json(&ResolveApprovalRequest { approve: true })
        .send()
        .await
        .expect("POST resolve approval")
        .json()
        .await
        .expect("parse ResolveApprovalResponse");
    assert!(resolved.approval.resolved);
    assert_eq!(resolved.approval.approved, Some(true));
    assert!(
        resolved.handoff.is_some(),
        "approving pending handoff must execute deferred handoff"
    );

    // 4) Runtime stream listener updates telemetry from StreamEvent::SessionInit & Usage.
    mock.emit_stream(
        "worker-1",
        StreamEvent::SessionInit {
            session_id: "live-session-99".to_string(),
            model: Some("sonnet".to_string()),
            cli: "claude".to_string(),
        },
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    {
        let tel_guard = state.telemetry.read().await;
        let tel = tel_guard.get("worker-1").expect("worker-1 telemetry");
        assert_eq!(tel.session_id.as_deref(), Some("live-session-99"));
    }

    // 5) /api/v1/team/control enforces caller_role == Lead.
    let worker_denied = client
        .post(format!("{}{}", lock.base_url(), ROUTE_TEAM_CONTROL))
        .bearer_auth(&lock.token)
        .json(&TeamControlRequest {
            caller_agent_id: "worker-1".to_string(),
            caller_role: AgentRole::Worker,
            action: "pause".to_string(),
            target_agent_id: Some("worker-1".to_string()),
            spawn: None,
            compute: None,
            reason: None,
        })
        .send()
        .await
        .expect("POST team/control as worker");
    assert_eq!(worker_denied.status(), StatusCode::FORBIDDEN);

    // Switch back to autonomous so Lead escalate executes immediately.
    *state.governance_mode.write().await = GovernanceMode::Autonomous;
    let lead_escalate: TeamControlResponse = client
        .post(format!("{}{}", lock.base_url(), ROUTE_TEAM_CONTROL))
        .bearer_auth(&lock.token)
        .json(&TeamControlRequest {
            caller_agent_id: "lead-1".to_string(),
            caller_role: AgentRole::Lead,
            action: "escalate".to_string(),
            target_agent_id: Some("worker-1".to_string()),
            spawn: None,
            compute: Some(ApiComputeRequest {
                cli: "agy".to_string(),
                model: "gemini-4-neon-high".to_string(),
                effort: Some(EffortLevel::High),
                summary: Some("Escalate to agy".to_string()),
                ruled_out_paths: vec![],
                next_actions: vec!["Fix race condition".to_string()],
                cli_binary_override: None,
                force: true,
                permission_mode: None,
            }),
            reason: None,
        })
        .send()
        .await
        .expect("POST team/control escalate as lead")
        .json()
        .await
        .expect("parse TeamControlResponse");
    assert_eq!(lead_escalate.status, "escalated");
    assert_eq!(
        lead_escalate.handoff.as_ref().unwrap().new_compute.cli,
        "agy"
    );

    // Graceful shutdown reaps managed agents and deletes lockfile.
    handle.shutdown().await.expect("shutdown");
    assert!(
        mock.stop_all_called.load(Ordering::SeqCst),
        "shutdown must stop all managed agents"
    );
    assert!(!daemon_lock_path(repo.path()).exists());
}
