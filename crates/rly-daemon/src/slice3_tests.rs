//! Slice 3 daemon tests: soft leases, `#ast-alerts`, the workspace watcher, pre-edit collisions,
//! and the automated Shadow Gate with its closed self-heal loop.

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use reqwest::{Client, StatusCode};
use rly_core::{
    format_semantic_alert, save_team_blueprint, write_default_config, AgentMessage, AgentRole,
    BusMessagesQuery, BusSendRequest, CheckpointApiRequest, DaemonEvent, GateAutomationConfig,
    GovernanceMode, HookPreEditRequest, HookPreEditResponse, JsonRpcRequest, JsonRpcResponse,
    LeaseCollisionKind, LeaseReleaseRequest, LeaseReleaseResponse, LeaseTouchRequest,
    LeaseTouchResponse, LeasesResponse, RelayConfig, SelfHealPhase, SelfHealResponse,
    SelfHealStatus, SemanticAlert, SemanticConfig, SemanticLease, SpawnAgentRequest, StateNode,
    StreamEvent, TeamAgentSpec, TeamBlueprint, TeamMeta, TokenUsage, VerificationConfig,
    WorkspaceRecord, CHANNEL_AST_ALERTS, CHANNEL_GATE_EVENTS, CHANNEL_TEAM_DECISIONS,
    FILE_LEASE_SYMBOL, ROUTE_ALERTS, ROUTE_GATE_HEAL, ROUTE_GATE_RUN, ROUTE_HOOK_PRE_EDIT,
    ROUTE_LEASES, ROUTE_LEASES_RELEASE, ROUTE_LEASES_TOUCH, ROUTE_RPC, RPC_ALERTS_LIST,
    RPC_GATE_HEAL, RPC_LEASES_LIST, RPC_LEASES_RELEASE, RPC_LEASES_TOUCH, SELF_HEAL_PROMPT_PREFIX,
    SEMANTIC_ALERT_PREFIX, SOFT_LEASE_AGENT,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::json;
use tokio::sync::broadcast;

use crate::selfheal::{SELF_HEAL_AGENT, SELF_HEAL_TAG};
use crate::state::{DaemonState, RuntimeBackend};
use crate::tests::{init_test_git_repo, run_git, test_config, MockRuntime, TestRepo};
use crate::{bus, leases, start_daemon_inner, DaemonHandle};

const SESSION_TS: &str = "export interface UserSession {\n  userId: string;\n}\n\nexport function createSession(userId: string): UserSession {\n  return { userId };\n}\n";
pub(crate) const SESSION_TS_EDITED: &str = "export interface UserSession {\n  userId: string;\n  scope: string;\n}\n\nexport function createSession(userId: string): UserSession {\n  return { userId };\n}\n";
const CHECKOUT_TS: &str = "import { UserSession } from \"../auth/session\";\n\nexport function checkout(session: UserSession): string {\n  return session.userId;\n}\n";
pub(crate) const CHECKOUT_TS_EDITED: &str = "import { UserSession } from \"../auth/session\";\n\nexport function checkout(session: UserSession): string {\n  return \"order-\" + session.userId;\n}\n";

pub(crate) const SESSION: &str = "src/auth/session.ts";
pub(crate) const CHECKOUT: &str = "src/orders/checkout.ts";

const RED_ERROR: &str = "error: check.txt is not GREEN";

/// Passes only while `check.txt` contains `GREEN`.
pub(crate) fn green_check() -> String {
    if cfg!(windows) {
        format!("findstr GREEN check.txt >nul || (echo {RED_ERROR} 1>&2 & exit /b 1)")
    } else {
        format!("grep -q GREEN check.txt || {{ echo '{RED_ERROR}' >&2; exit 1; }}")
    }
}

pub(crate) fn lease_config() -> RelayConfig {
    RelayConfig {
        semantic: SemanticConfig {
            enabled: true,
            watch_debounce_ms: 60,
            block_on_collision: false,
        },
        gate: GateAutomationConfig {
            auto_run: false,
            ..Default::default()
        },
        ..Default::default()
    }
}

pub(crate) fn gate_config(auto_run: bool, max_self_heal_attempts: u32) -> RelayConfig {
    RelayConfig {
        verification: VerificationConfig {
            command: green_check(),
            timeout_secs: 60,
            ..Default::default()
        },
        gate: GateAutomationConfig {
            auto_run,
            self_heal: true,
            max_self_heal_attempts,
        },
        ..lease_config()
    }
}

pub(crate) struct Fixture {
    pub(crate) repo: TestRepo,
    pub(crate) mock: Arc<MockRuntime>,
    pub(crate) handle: DaemonHandle,
    pub(crate) state: Arc<DaemonState>,
    pub(crate) client: Client,
}

impl Fixture {
    pub(crate) async fn start(config: RelayConfig) -> Self {
        let repo = init_test_git_repo();
        for (file, text) in [
            (SESSION, SESSION_TS),
            (CHECKOUT, CHECKOUT_TS),
            ("check.txt", "GREEN\n"),
            ("notes.txt", "notes\n"),
        ] {
            let path = repo.path().join(file);
            fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
            fs::write(path, text).expect("write fixture");
        }
        run_git(repo.path(), &["add", "-A"]);
        run_git(repo.path(), &["commit", "-m", "fixture"]);
        write_default_config(repo.path(), &config).expect("write config");
        Self::start_in(repo).await
    }

    pub(crate) async fn start_in(repo: TestRepo) -> Self {
        let mock = Arc::new(MockRuntime::new());
        let cfg = test_config(repo.path());
        let handle = start_daemon_inner(cfg, Some(RuntimeBackend::Mock(Arc::clone(&mock))))
            .await
            .expect("start daemon");
        let state = handle.state();
        Self {
            repo,
            mock,
            handle,
            state,
            client: Client::new(),
        }
    }

    pub(crate) async fn spawn(&self, name: &str) -> WorkspaceRecord {
        self.spawn_in(name, name).await
    }

    pub(crate) async fn spawn_in(&self, name: &str, workspace: &str) -> WorkspaceRecord {
        self.state
            .spawn_agent(SpawnAgentRequest {
                name: name.to_string(),
                role: Some(AgentRole::Worker),
                cli: "claude".to_string(),
                model: None,
                effort: None,
                mode: Default::default(),
                prompt: Some("task".to_string()),
                workspace_name: (workspace != name).then(|| workspace.to_string()),
                cli_binary_override: None,
                extra_args: vec![],
                env: BTreeMap::new(),
                dry_run: true,
            })
            .await
            .expect("spawn agent");
        self.workspace(workspace)
    }

    pub(crate) fn workspace(&self, id: &str) -> WorkspaceRecord {
        self.state
            .store
            .get_workspace(id)
            .expect("get workspace")
            .expect("workspace exists")
    }

    pub(crate) fn path(&self, workspace: &str, rel: &str) -> PathBuf {
        self.workspace(workspace).path.join(rel)
    }

    pub(crate) fn write(&self, workspace: &str, rel: &str, text: &str) {
        let path = self.path(workspace, rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
        fs::write(path, text).expect("write workspace file");
    }

    /// Wait until the watcher has made `rel` leased (or not) in `workspace`.
    pub(crate) async fn wait_leased(&self, workspace: &str, rel: &str, expected: bool) {
        eventually(
            &format!("{workspace}/{rel} leased = {expected}"),
            || async {
                let held = self.leases_of(workspace).iter().any(|l| l.file_path == rel);
                (held == expected).then_some(())
            },
        )
        .await;
    }

    pub(crate) async fn get<T: DeserializeOwned>(&self, route: &str, query: &[(&str, &str)]) -> T {
        let lock = self.handle.operator_lock_info();
        let res = self
            .client
            .get(format!("{}{route}", lock.base_url()))
            .bearer_auth(&lock.token)
            .query(query)
            .send()
            .await
            .expect("GET");
        assert_eq!(res.status(), StatusCode::OK, "GET {route}");
        res.json().await.expect("parse response")
    }

    pub(crate) async fn post_raw<B: Serialize>(&self, route: &str, body: &B) -> reqwest::Response {
        let lock = self.handle.operator_lock_info();
        self.client
            .post(format!("{}{route}", lock.base_url()))
            .bearer_auth(&lock.token)
            .json(body)
            .send()
            .await
            .expect("POST")
    }

    pub(crate) async fn post<B: Serialize, T: DeserializeOwned>(&self, route: &str, body: &B) -> T {
        let res = self.post_raw(route, body).await;
        assert_eq!(res.status(), StatusCode::OK, "POST {route}");
        res.json().await.expect("parse response")
    }

    pub(crate) async fn rpc(&self, method: &str, params: serde_json::Value) -> JsonRpcResponse {
        self.post(
            ROUTE_RPC,
            &JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(1),
                method: method.to_string(),
                params,
            },
        )
        .await
    }

    pub(crate) async fn touch(&self, workspace: &str, file: &str) -> LeaseTouchResponse {
        self.post(
            ROUTE_LEASES_TOUCH,
            &LeaseTouchRequest {
                workspace: workspace.to_string(),
                file_path: file.to_string(),
            },
        )
        .await
    }

    pub(crate) async fn pre_edit(&self, agent: &str, file: Option<&str>) -> HookPreEditResponse {
        self.post(
            ROUTE_HOOK_PRE_EDIT,
            &HookPreEditRequest {
                agent_id: agent.to_string(),
                file_path: file.map(str::to_string),
                tool_name: Some("Edit".to_string()),
                workspace: None,
                symbols: vec![],
            },
        )
        .await
    }

    pub(crate) fn leases_of(&self, workspace: &str) -> Vec<SemanticLease> {
        let mut held = self.state.soft_leases.list_leases().expect("list leases");
        held.retain(|l| l.workspace_id == workspace);
        held
    }

    pub(crate) fn messages(&self, channel: &str) -> Vec<AgentMessage> {
        bus::read_messages(
            &self.state,
            &BusMessagesQuery {
                channel: Some(channel.to_string()),
                since_id: None,
            },
        )
        .expect("read messages")
    }

    pub(crate) fn self_heal_events(&self) -> Vec<String> {
        self.messages(CHANNEL_GATE_EVENTS)
            .into_iter()
            .filter(|m| m.from_agent == SELF_HEAL_AGENT)
            .map(|m| m.body)
            .collect()
    }

    pub(crate) fn checkpoint(&self, workspace: &str, ready: bool) -> StateNode {
        self.state
            .checkpoint(CheckpointApiRequest {
                workspace: workspace.to_string(),
                summary: "work".to_string(),
                ready_for_gate: ready,
                agent_id: None,
                compute: None,
            })
            .expect("checkpoint")
    }

    pub(crate) fn ready_checkpoints(&self, workspace: &str) -> Vec<StateNode> {
        let nodes = self.state.store.list_state_nodes(Some(workspace));
        let mut nodes = nodes.expect("list nodes");
        nodes.retain(|n| n.ready_for_gate);
        nodes
    }

    /// Emit a turn completion and wait until the daemon has fully handled it.
    pub(crate) async fn finish_turn(&self, agent: &str, is_error: bool, usage: Option<TokenUsage>) {
        let mut events = self.state.events_tx.subscribe();
        self.mock.emit_stream(
            agent,
            StreamEvent::TurnComplete {
                session_id: None,
                result_text: None,
                usage,
                is_error,
            },
        );
        // Stream events are handled one after the other.
        let marker = StreamEvent::AssistantText {
            text: "turn handled".to_string(),
            is_delta: false,
        };
        self.mock.emit_stream(agent, marker.clone());
        eventually("turn completion handled", || {
            let handled = drain(&mut events)
                .iter()
                .any(|e| matches!(e, DaemonEvent::AgentStream { stream, .. } if *stream == marker));
            async move { handled.then_some(()) }
        })
        .await;
    }

    pub(crate) async fn wait_for_phase(
        &self,
        workspace: &str,
        phase: SelfHealPhase,
    ) -> SelfHealStatus {
        eventually(&format!("{workspace} is {phase:?}"), || async {
            self.heal_status(workspace)
                .await
                .filter(|s| s.phase == phase)
        })
        .await
    }

    pub(crate) async fn heal_status(&self, workspace: &str) -> Option<SelfHealStatus> {
        let resp: SelfHealResponse = self.get(ROUTE_GATE_HEAL, &[]).await;
        resp.agents
            .into_iter()
            .find(|s| s.workspace_id == workspace)
    }

    /// Write `check.txt`, checkpoint it as ready, and wait until the loop reported on it.
    pub(crate) async fn submit(&self, workspace: &str, check: &str) -> SelfHealStatus {
        self.write(workspace, "check.txt", check);
        let node = self.checkpoint(workspace, true);
        eventually("self-heal status for the checkpoint", || async {
            self.heal_status(workspace).await.filter(|s| {
                [&s.last_failed_state_id, &s.healed_state_id]
                    .into_iter()
                    .any(|id| id.as_deref() == Some(node.id.as_str()))
            })
        })
        .await
    }

    pub(crate) async fn stop(self) -> TestRepo {
        // The daemon waits for whoever still uses its store.
        drop(self.state);
        self.handle.shutdown().await.expect("shutdown");
        self.repo
    }
}

pub(crate) async fn eventually<T, F, Fut>(what: &str, mut probe: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    for _ in 0..600 {
        if let Some(value) = probe().await {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

pub(crate) fn drain(events: &mut broadcast::Receiver<DaemonEvent>) -> Vec<DaemonEvent> {
    let mut out = Vec::new();
    loop {
        match events.try_recv() {
            Ok(event) => out.push(event),
            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(_) => return out,
        }
    }
}

pub(crate) async fn wait_for_gate_run(events: &mut broadcast::Receiver<DaemonEvent>) {
    eventually("gate run", || {
        let ran = drain(events)
            .iter()
            .any(|e| matches!(e, DaemonEvent::GateUpdate { .. }));
        async move { ran.then_some(()) }
    })
    .await;
}

fn symbols(leases: &[SemanticLease]) -> Vec<&str> {
    leases.iter().map(|l| l.symbol_name.as_str()).collect()
}

/// Config whose watcher is too slow to interfere with explicit touches.
pub(crate) fn no_watcher(mut config: RelayConfig) -> RelayConfig {
    config.semantic.watch_debounce_ms = 600_000;
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn touch_records_lists_and_releases_leases() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-auth").await;
    let mut events = fx.state.events_tx.subscribe();

    // Untouched file: nothing to lease, nothing to announce.
    assert!(fx.touch("worker-auth", SESSION).await.leases.is_empty());
    assert!(drain(&mut events).is_empty());

    // Line-ending churn is not an edit.
    fx.write("worker-auth", SESSION, &SESSION_TS.replace('\n', "\r\n"));
    assert!(fx.touch("worker-auth", SESSION).await.leases.is_empty());

    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    let absolute = fx.path("worker-auth", SESSION);
    let touched = fx.touch("worker-auth", &absolute.to_string_lossy()).await;
    assert_eq!(symbols(&touched.leases), ["UserSession"]);
    assert_eq!(touched.leases[0].file_path, SESSION);
    assert_eq!(touched.leases[0].agent_id, "worker-auth");
    assert!(touched.alerts.is_empty());
    assert!(matches!(
        drain(&mut events).as_slice(),
        [DaemonEvent::LeaseUpdated { workspace_id, file_path, leases, .. }]
            if workspace_id == "worker-auth" && file_path == SESSION && leases.len() == 1
    ));

    // An unchanged lease set keeps its ids and is not broadcast again.
    let again = fx.touch("worker-auth", SESSION).await;
    assert_eq!(again.leases, touched.leases);
    assert!(drain(&mut events).is_empty());

    // Unsupported languages fall back to a whole-file lease.
    fx.write("worker-auth", "notes.txt", "changed\n");
    let notes = fx.touch("worker-auth", "notes.txt").await;
    assert_eq!(symbols(&notes.leases), [FILE_LEASE_SYMBOL]);

    for (query, expected) in [
        (vec![], 2),
        (vec![("workspace", "worker-auth")], 2),
        (vec![("agent_id", "worker-auth"), ("file_path", SESSION)], 1),
        (vec![("agent_id", "somebody-else")], 0),
        (vec![("workspace", "missing")], 0),
    ] {
        let listed: LeasesResponse = fx.get(ROUTE_LEASES, &query).await;
        assert_eq!(listed.leases.len(), expected, "{query:?}");
    }

    // Reverting the file releases its lease; explicit release drops the rest.
    fx.write("worker-auth", SESSION, SESSION_TS);
    assert!(fx.touch("worker-auth", SESSION).await.leases.is_empty());
    let released: LeaseReleaseResponse = fx
        .post(
            ROUTE_LEASES_RELEASE,
            &LeaseReleaseRequest {
                workspace: "worker-auth".to_string(),
                file_path: None,
            },
        )
        .await;
    assert_eq!(released.released, 1);
    assert!(fx.leases_of("worker-auth").is_empty());

    // Ignored directories never lease; bad targets are client errors.
    fx.write("worker-auth", "target/out.rs", "fn x() {}\n");
    assert!(fx
        .touch("worker-auth", "target/out.rs")
        .await
        .leases
        .is_empty());
    for (workspace, file, status) in [
        ("missing", SESSION, StatusCode::NOT_FOUND),
        ("worker-auth", "../../../README.md", StatusCode::BAD_REQUEST),
        ("worker-auth", "src", StatusCode::BAD_REQUEST),
    ] {
        let res = fx
            .post_raw(
                ROUTE_LEASES_TOUCH,
                &LeaseTouchRequest {
                    workspace: workspace.to_string(),
                    file_path: file.to_string(),
                },
            )
            .await;
        assert_eq!(res.status(), status, "{workspace}/{file}");
    }

    // New routes sit behind bearer auth.
    let lock = fx.handle.lock_info();
    for route in [ROUTE_LEASES, ROUTE_ALERTS, ROUTE_GATE_HEAL] {
        let res = fx
            .client
            .get(format!("{}{route}", lock.base_url()))
            .send()
            .await
            .expect("GET");
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{route}");
    }
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coupled_touch_alerts_once_and_survives_restart() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-auth").await;
    fx.spawn("worker-checkout").await;

    // Nobody else has in-flight work: no alert.
    fx.write("worker-checkout", CHECKOUT, CHECKOUT_TS_EDITED);
    assert!(fx
        .touch("worker-checkout", CHECKOUT)
        .await
        .alerts
        .is_empty());

    let mut events = fx.state.events_tx.subscribe();
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    let touched = fx.touch("worker-auth", SESSION).await;
    let alert = touched
        .alerts
        .iter()
        .find(|a| a.target_agent_id == "worker-checkout")
        .expect("alert for the coupled worker")
        .clone();
    assert_eq!(alert.kind, LeaseCollisionKind::ImportCoupled);
    assert_eq!(alert.holder_agent_id, "worker-auth");
    assert_eq!(alert.target_file, CHECKOUT);
    assert_eq!(alert.lease_file_path, SESSION);
    assert_eq!(
        alert.message,
        format_semantic_alert("worker-auth", "UserSession", SESSION)
    );

    let broadcast = drain(&mut events);
    assert!(broadcast
        .iter()
        .any(|e| matches!(e, DaemonEvent::SemanticAlert { alert: a } if *a == alert)));
    assert!(broadcast
        .iter()
        .any(|e| matches!(e, DaemonEvent::BusMessage { message } if message.id == alert.id)));

    let posted = fx.messages(CHANNEL_AST_ALERTS);
    let message = posted.iter().find(|m| m.id == alert.id).expect("message");
    assert_eq!(message.from_agent, SOFT_LEASE_AGENT);
    assert_eq!(message.body, alert.message);

    let stored: Vec<SemanticAlert> = fx
        .get(ROUTE_ALERTS, &[("agent_id", "worker-checkout")])
        .await;
    assert_eq!(stored, vec![alert.clone()]);
    let later: Vec<SemanticAlert> = fx
        .get(
            ROUTE_ALERTS,
            &[("agent_id", "worker-checkout"), ("since_id", &alert.id)],
        )
        .await;
    assert!(later.is_empty());

    // The same collision again: still reported to the caller, never re-announced.
    let repeat = fx.touch("worker-auth", SESSION).await;
    assert_eq!(repeat.alerts, touched.alerts);
    assert!(drain(&mut events).is_empty());
    assert_eq!(fx.messages(CHANNEL_AST_ALERTS).len(), posted.len());

    // De-duplication outlives the daemon process.
    let fx = Fixture::start_in(fx.stop().await).await;
    let repeat = fx.touch("worker-auth", SESSION).await;
    assert!(repeat.alerts.iter().any(|a| a.id == alert.id));
    assert_eq!(fx.messages(CHANNEL_AST_ALERTS).len(), posted.len());
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_edit_reports_collisions_before_pinned_decisions() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-auth").await;
    fx.spawn("worker-checkout").await;
    for (channel, body, pinned) in [
        (CHANNEL_TEAM_DECISIONS, "Use strict TypeScript", true),
        (CHANNEL_AST_ALERTS, "manual note", false),
    ] {
        bus::post_message(
            &fx.state,
            BusSendRequest {
                channel: channel.to_string(),
                body: body.to_string(),
                from_agent: Some("lead".to_string()),
                state_node_id: None,
                pinned,
            },
        )
        .expect("post");
    }

    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    fx.touch("worker-auth", SESSION).await;
    let expected = format_semantic_alert("worker-auth", "UserSession", SESSION);

    let coupled = fx.pre_edit("worker-checkout", Some(CHECKOUT)).await;
    assert!(coupled.allow, "soft leases warn, they do not block");
    assert_eq!(coupled.collisions.len(), 1);
    assert_eq!(
        coupled.collisions[0].kind,
        LeaseCollisionKind::ImportCoupled
    );
    assert_eq!(coupled.injected_context.lines().next(), Some(&*expected));
    assert_eq!(coupled.injected_context.matches(&*expected).count(), 1);
    assert!(coupled.injected_context.contains("Use strict TypeScript"));
    assert!(coupled.injected_context.contains("manual note"));
    let bodies: Vec<&str> = coupled.alerts.iter().map(|m| m.body.as_str()).collect();
    assert_eq!(bodies, ["manual note", expected.as_str()]);

    // Asking again repeats the collision, not the alert.
    let absolute = fx.path("worker-checkout", CHECKOUT);
    let again = fx
        .pre_edit("worker-checkout", Some(&absolute.to_string_lossy()))
        .await;
    assert_eq!(again.collisions, coupled.collisions);
    let alerts: Vec<SemanticAlert> = fx.get(ROUTE_ALERTS, &[]).await;
    assert_eq!(alerts.len(), 1);

    // Editing the leased file itself is a same-file collision.
    let same_file = fx.pre_edit("worker-checkout", Some(SESSION)).await;
    assert_eq!(same_file.collisions[0].kind, LeaseCollisionKind::SameFile);

    // The holder and unrelated files are left alone; other agents' alerts are not shown.
    for (agent, file) in [("worker-auth", SESSION), ("worker-auth", "notes.txt")] {
        let clear = fx.pre_edit(agent, Some(file)).await;
        assert!(clear.allow && clear.collisions.is_empty(), "{agent} {file}");
        assert!(!clear.injected_context.contains(SEMANTIC_ALERT_PREFIX));
        assert_eq!(clear.alerts.len(), 1, "only the manual note");
    }

    // No file or no workspace: Slice 2 behaviour (all recent alerts).
    for (agent, file) in [("worker-checkout", None), ("stranger", Some(CHECKOUT))] {
        let plain = fx.pre_edit(agent, file).await;
        assert!(plain.allow && plain.collisions.is_empty());
        assert_eq!(plain.alerts.len(), 3);
        assert!(plain
            .injected_context
            .starts_with("=== RELAY PRE-EDIT CONTEXT ==="));
    }

    // Once the lease is gone its alert no longer is relevant.
    leases::release(
        &fx.state,
        &LeaseReleaseRequest {
            workspace: "worker-auth".to_string(),
            file_path: Some(SESSION.to_string()),
        },
    )
    .expect("release");
    let released = fx.pre_edit("worker-checkout", Some(CHECKOUT)).await;
    assert!(released.collisions.is_empty());
    assert_eq!(released.alerts.len(), 1);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_edit_block_mode_and_disabled_semantics() {
    let mut config = no_watcher(lease_config());
    config.semantic.block_on_collision = true;
    let fx = Fixture::start(config).await;
    fx.spawn("worker-auth").await;
    fx.spawn("worker-checkout").await;
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    fx.touch("worker-auth", SESSION).await;
    assert!(!fx.pre_edit("worker-checkout", Some(CHECKOUT)).await.allow);
    assert!(
        fx.pre_edit("worker-checkout", Some("notes.txt"))
            .await
            .allow
    );
    fx.stop().await;

    let mut config = lease_config();
    config.semantic.enabled = false;
    config.semantic.block_on_collision = true;
    let fx = Fixture::start(config).await;
    fx.spawn("worker-auth").await;
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    assert!(fx.touch("worker-auth", SESSION).await.leases.is_empty());
    assert!(fx.pre_edit("worker-auth", Some(SESSION)).await.allow);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_rpc_exposes_leases_alerts_and_heal() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    fx.spawn("worker-auth").await;
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);

    let target = json!({ "workspace": "worker-auth", "file_path": SESSION });
    let touched = fx.rpc(RPC_LEASES_TOUCH, target.clone()).await;
    let touched: LeaseTouchResponse =
        serde_json::from_value(touched.result.expect("touch result")).expect("parse");
    assert_eq!(symbols(&touched.leases), ["UserSession"]);

    // Omitted params select everything.
    let listed = fx.rpc(RPC_LEASES_LIST, serde_json::Value::Null).await;
    let listed: LeasesResponse =
        serde_json::from_value(listed.result.expect("list result")).expect("parse");
    assert_eq!(listed.leases, touched.leases);

    let alerts = fx.rpc(RPC_ALERTS_LIST, json!({})).await;
    assert_eq!(alerts.result, Some(json!([])));
    let heal = fx.rpc(RPC_GATE_HEAL, serde_json::Value::Null).await;
    assert_eq!(heal.result.expect("heal result")["max_attempts"], json!(3));

    let released = fx.rpc(RPC_LEASES_RELEASE, target).await;
    assert_eq!(released.result.expect("release result")["released"], 1);

    let invalid = fx.rpc(RPC_LEASES_TOUCH, json!({ "workspace": 7 })).await;
    assert_eq!(invalid.error.expect("invalid params").code, -32602);
    let missing = json!({ "workspace": "missing", "file_path": SESSION });
    let unknown = fx.rpc(RPC_LEASES_TOUCH, missing).await;
    assert_eq!(unknown.error.expect("unknown workspace").code, -32000);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_tracks_real_file_changes() {
    let fx = Fixture::start(lease_config()).await;
    fx.spawn("worker-auth").await;
    fx.spawn("worker-checkout").await;

    fx.write("worker-checkout", CHECKOUT, CHECKOUT_TS_EDITED);
    fx.wait_leased("worker-checkout", CHECKOUT, true).await;
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    fx.wait_leased("worker-auth", SESSION, true).await;
    eventually("watcher alert for the coupled worker", || async {
        fx.messages(CHANNEL_AST_ALERTS)
            .into_iter()
            .find(|m| m.body == format_semantic_alert("worker-auth", "UserSession", SESSION))
    })
    .await;

    // Materializing the workspaces themselves must not have leased anything.
    assert_eq!(fx.leases_of("worker-auth").len(), 1);
    assert_eq!(fx.leases_of("worker-checkout").len(), 1);

    // A directory renamed into place reports only itself on Windows.
    let staged = fx.path("worker-auth", "node_modules/staged");
    fs::create_dir_all(&staged).expect("create staged dir");
    fs::write(staged.join("extra.ts"), "export const extra = 1;\n").expect("write staged");
    fs::rename(&staged, fx.path("worker-auth", "src/extra")).expect("move into place");
    fx.wait_leased("worker-auth", "src/extra/extra.ts", true)
        .await;

    // Moving a tracked directory away changes every file it contained, leased or not.
    fs::rename(
        fx.path("worker-checkout", "src/auth"),
        fx.path("worker-checkout", "src/authn"),
    )
    .expect("move tracked dir");
    fx.wait_leased("worker-checkout", SESSION, true).await;
    fx.wait_leased("worker-checkout", "src/authn/session.ts", true)
        .await;
    fs::rename(
        fx.path("worker-checkout", "src/authn"),
        fx.path("worker-checkout", "src/auth"),
    )
    .expect("move it back");
    fx.wait_leased("worker-checkout", SESSION, false).await;
    fx.wait_leased("worker-checkout", "src/authn/session.ts", false)
        .await;

    // Deleting a tracked file is a change; restoring the original text releases the lease.
    fs::remove_file(fx.path("worker-auth", SESSION)).expect("delete");
    eventually("lease on the deleted symbols", || async {
        let held = fx.leases_of("worker-auth");
        held.iter()
            .any(|l| l.symbol_name == "createSession")
            .then_some(())
    })
    .await;
    fx.write("worker-auth", SESSION, SESSION_TS);
    fx.wait_leased("worker-auth", SESSION, false).await;

    // Edits made while no daemon runs are picked up on start.
    let repo = fx.stop().await;
    let offline = repo.path().join(".relay/workspaces/worker-auth/notes.txt");
    fs::write(offline, "offline edit\n").expect("offline edit");
    let fx = Fixture::start_in(repo).await;
    eventually("offline edit leased", || async {
        let held = fx.leases_of("worker-auth");
        held.iter()
            .any(|l| l.file_path == "notes.txt")
            .then_some(())
    })
    .await;
    fx.stop().await;
}

/// Replace a file the way `cp -p` or an archive tool does: new content, old timestamp.
fn write_backdated(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
    fs::write(path, text).expect("write");
    let file = fs::File::options().write(true).open(path).expect("open");
    file.set_modified(SystemTime::now() - Duration::from_secs(60))
        .expect("backdate");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_edits_in_a_new_workspace_are_leased_whatever_their_timestamps() {
    let fx = Fixture::start(lease_config()).await;
    // Timestamps older than the workspace record, as after a checkout on a busy machine.
    fx.spawn("worker-moves").await;
    write_backdated(&fx.path("worker-moves", SESSION), SESSION_TS);
    let from = fx.path("worker-moves", "src/auth");
    fs::rename(from, fx.path("worker-moves", "src/authn")).expect("move dir");
    fx.wait_leased("worker-moves", "src/authn/session.ts", true)
        .await;
    fx.wait_leased("worker-moves", SESSION, true).await;

    fx.spawn("worker-copies").await;
    write_backdated(&fx.path("worker-copies", "notes.txt"), "copied over\n");
    write_backdated(
        &fx.path("worker-copies", "src/new.ts"),
        "export const a = 1;\n",
    );
    fx.wait_leased("worker-copies", "notes.txt", true).await;
    fx.wait_leased("worker-copies", "src/new.ts", true).await;

    // The checkouts themselves leased nothing.
    assert_eq!(fx.leases_of("worker-copies").len(), 2);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_made_while_the_daemon_was_down_are_found_on_start() {
    let fx = Fixture::start(lease_config()).await;
    fx.spawn("worker-1").await;
    let repo = fx.stop().await;

    let ws = repo.path().join(".relay/workspaces/worker-1");
    write_backdated(&ws.join(SESSION), SESSION_TS);
    fs::rename(ws.join("src/auth"), ws.join("src/authn")).expect("move dir");
    fs::remove_file(ws.join("notes.txt")).expect("delete");
    fs::write(ws.join(CHECKOUT), CHECKOUT_TS_EDITED).expect("edit");

    let fx = Fixture::start_in(repo).await;
    for file in [SESSION, "src/authn/session.ts", "notes.txt", CHECKOUT] {
        fx.wait_leased("worker-1", file, true).await;
    }
    assert!(!fx
        .leases_of("worker-1")
        .iter()
        .any(|l| l.file_path == "check.txt"));
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_release_is_not_undone_by_the_watcher() {
    let mut config = lease_config();
    config.semantic.watch_debounce_ms = 400;
    let fx = Fixture::start(config).await;
    fx.spawn("worker-auth").await;

    // The write's own event is still inside the debounce window when the lease is released.
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    assert_eq!(fx.touch("worker-auth", SESSION).await.leases.len(), 1);
    let release = LeaseReleaseRequest {
        workspace: "worker-auth".to_string(),
        file_path: Some(SESSION.to_string()),
    };
    let released: LeaseReleaseResponse = fx.post(ROUTE_LEASES_RELEASE, &release).await;
    assert_eq!(released.released, 1);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(fx.leases_of("worker-auth").is_empty());

    // A new edit leases the file again.
    fx.write("worker-auth", SESSION, &format!("{SESSION_TS_EDITED}\n"));
    fx.write(
        "worker-auth",
        SESSION,
        &SESSION_TS_EDITED.replace("scope", "tenant"),
    );
    eventually("re-acquired lease", || async {
        (!fx.leases_of("worker-auth").is_empty()).then_some(())
    })
    .await;
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_pass_waiting_for_a_release_respects_it() {
    let fx = Fixture::start(no_watcher(lease_config())).await;
    let ws = fx.spawn("worker-auth").await;
    fx.write("worker-auth", SESSION, SESSION_TS_EDITED);
    fx.touch("worker-auth", SESSION).await;

    // The watcher gets to the file while a release is in progress.
    let pass = {
        let mut marks = leases::lock(&fx.state.lease_tracker.refresh);
        let (state, ws) = (Arc::clone(&fx.state), ws.clone());
        let pass = std::thread::spawn(move || leases::touch_observed(&state, &ws, SESSION));
        std::thread::sleep(Duration::from_millis(300));
        let released =
            leases::release_locked(&fx.state, &mut marks, &fx.workspace("worker-auth"), None);
        assert_eq!(released.expect("release"), 1);
        pass
    };
    pass.join().expect("join").expect("watcher pass");
    assert!(fx.leases_of("worker-auth").is_empty());
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_gate_prompts_worker_until_healed() {
    let fx = Fixture::start(gate_config(true, 3)).await;
    fx.spawn("worker-1").await;
    let mut events = fx.state.events_tx.subscribe();

    // Checkpoints that are not ready never trigger a run.
    fx.checkpoint("worker-1", false);

    let failed = fx.submit("worker-1", "RED\n").await;
    assert_eq!(failed.phase, SelfHealPhase::AwaitingFix);
    assert_eq!((failed.attempts, failed.max_attempts), (1, 3));
    assert!(failed.prompt_delivered);
    let diagnostic = failed.last_diagnostic.expect("diagnostic");
    assert_eq!(diagnostic.status, "FAILED");
    assert!(diagnostic.excerpt.contains(RED_ERROR), "{diagnostic:?}");
    // The lease comes from the file watcher, which can report after a fast gate run.
    fx.wait_leased("worker-1", "check.txt", true).await;

    let prompts = fx.mock.prompts.read().await.clone();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].0, "worker-1");
    assert!(prompts[0].1.starts_with(SELF_HEAL_PROMPT_PREFIX));
    assert!(prompts[0].1.contains(RED_ERROR));
    let dms = fx.messages("dm:worker-1");
    assert_eq!(dms.len(), 1);
    assert_eq!(dms[0].body, prompts[0].1);
    let summaries = fx.self_heal_events();
    assert_eq!(summaries.len(), 1);
    assert!(summaries[0].starts_with(SELF_HEAL_TAG));
    assert_eq!(
        fx.state.telemetry.read().await["worker-1"].consecutive_gate_failures,
        1
    );

    let healed = fx.submit("worker-1", "GREEN and fixed\n").await;
    assert_eq!(healed.phase, SelfHealPhase::Healed);
    assert_eq!(healed.attempts, 0);
    assert!(healed.healed_state_id.is_some());
    assert!(
        fx.leases_of("worker-1").is_empty(),
        "integrated work is released"
    );
    assert!(fx
        .self_heal_events()
        .last()
        .expect("notice")
        .contains("HEALED"));
    assert_eq!(
        fx.state.telemetry.read().await["worker-1"].consecutive_gate_failures,
        0
    );
    assert_eq!(fx.mock.prompts.read().await.len(), 1);

    let seen = drain(&mut events);
    let phases: Vec<SelfHealPhase> = seen
        .iter()
        .filter_map(|e| match e {
            DaemonEvent::SelfHeal { status } => Some(status.phase),
            _ => None,
        })
        .collect();
    assert_eq!(phases, [SelfHealPhase::AwaitingFix, SelfHealPhase::Healed]);
    let runs = seen
        .iter()
        .filter(|e| matches!(e, DaemonEvent::GateUpdate { .. }))
        .count();
    assert_eq!(runs, 2);

    // A green candidate without a failure streak is not a "heal", and a new streak starts at 1.
    fx.write("worker-1", "check.txt", "GREEN again\n");
    fx.checkpoint("worker-1", true);
    wait_for_gate_run(&mut events).await;
    assert_eq!(fx.submit("worker-1", "RED\n").await.attempts, 1);
    assert_eq!(fx.self_heal_events().len(), 3);
    fx.stop().await;
}

fn team_spec(name: &str, role: AgentRole) -> TeamAgentSpec {
    TeamAgentSpec {
        permission_mode: None,
        name: name.to_string(),
        role,
        cli: "claude".to_string(),
        default_model: "sonnet".to_string(),
        default_effort: rly_core::EffortLevel::Medium,
        can_spawn: false,
        can_adjust_compute: false,
        persistent: false,
        context_policy: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_loop_escalates_to_the_lead_once() {
    let fx = Fixture::start(gate_config(true, 1)).await;
    let blueprint = TeamBlueprint {
        team: TeamMeta {
            name: "squad".to_string(),
            description: "test".to_string(),
            mode: GovernanceMode::Autonomous,
        },
        agents: vec![
            team_spec("lead-architect", AgentRole::Lead),
            team_spec("worker-1", AgentRole::Worker),
        ],
    };
    save_team_blueprint(fx.repo.path(), "squad", &blueprint).expect("save blueprint");
    *fx.state.active_team.write().await = Some("squad".to_string());
    fx.spawn("worker-1").await;

    assert_eq!(
        fx.submit("worker-1", "RED 1\n").await.phase,
        SelfHealPhase::AwaitingFix
    );
    let exhausted = fx.submit("worker-1", "RED 2\n").await;
    assert_eq!(exhausted.phase, SelfHealPhase::Exhausted);
    assert_eq!(exhausted.attempts, 2);
    assert!(!exhausted.prompt_delivered);

    let escalations = fx.messages("dm:lead-architect");
    assert_eq!(escalations.len(), 1);
    for expected in ["worker-1", "EXHAUSTED", RED_ERROR] {
        assert!(escalations[0].body.contains(expected), "{expected}");
    }
    assert!(fx
        .self_heal_events()
        .last()
        .expect("event")
        .contains("EXHAUSTED"));

    // The escalated loop is out of rlyd's hands: finished turns are no longer submitted.
    fx.write("worker-1", "check.txt", "RED, still trying\n");
    fx.finish_turn("worker-1", false, None).await;
    assert_eq!(fx.ready_checkpoints("worker-1").len(), 2);

    // Further failures neither prompt the worker nor nag the Lead.
    let still = fx.submit("worker-1", "RED 3\n").await;
    assert_eq!((still.phase, still.attempts), (SelfHealPhase::Exhausted, 3));
    assert_eq!(fx.messages("dm:lead-architect").len(), 1);
    assert_eq!(fx.messages("dm:worker-1").len(), 1);
    assert_eq!(fx.mock.prompts.read().await.len(), 1);

    // Going green ends the escalation.
    let healed = fx.submit("worker-1", "GREEN at last\n").await;
    assert_eq!(healed.phase, SelfHealPhase::Healed);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_gate_run_feeds_the_same_loop() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    fx.spawn("worker-1").await;
    fx.state.stop_agent("worker-1").await.expect("stop agent");

    fx.write("worker-1", "check.txt", "RED\n");
    fx.checkpoint("worker-1", true);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fx.state.store.list_ready_queue().expect("queue").len(), 1);
    assert!(fx.heal_status("worker-1").await.is_none());

    let outcome: rly_core::GateRunOutcome = fx.post(ROUTE_GATE_RUN, &json!({})).await;
    assert_eq!(outcome.processed.len(), 1);
    // The response is only sent once diagnostics are routed; a stopped agent gets the DM only.
    let status = fx.heal_status("worker-1").await.expect("status");
    assert_eq!(status.phase, SelfHealPhase::AwaitingFix);
    assert!(!status.prompt_delivered);
    assert_eq!(fx.messages("dm:worker-1").len(), 1);
    assert!(fx.mock.prompts.read().await.is_empty());
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_heal_can_be_disabled_independently() {
    let mut config = gate_config(true, 3);
    config.gate.self_heal = false;
    let fx = Fixture::start(config).await;
    fx.spawn("worker-1").await;
    let mut events = fx.state.events_tx.subscribe();
    fx.write("worker-1", "check.txt", "RED\n");
    fx.checkpoint("worker-1", true);
    wait_for_gate_run(&mut events).await;
    // Taking the run lock waits for post-processing.
    drop(fx.state.gate_run_lock.lock().await);
    assert!(fx.heal_status("worker-1").await.is_none());
    fx.write("worker-1", "check.txt", "GREEN\n");
    fx.finish_turn("worker-1", false, None).await;
    assert_eq!(fx.ready_checkpoints("worker-1").len(), 1);
    assert!(fx.messages("dm:worker-1").is_empty());
    assert!(fx.mock.prompts.read().await.is_empty());
    fx.stop().await;
}

/// Let a verification command write into `dir`, a folder of a test outside the repository. On
/// Windows the gate runs the command at low integrity, which writes only where a folder is
/// labelled for it.
pub(crate) fn open_to_the_gate(dir: &Path) {
    if cfg!(windows) {
        let done = std::process::Command::new("icacls")
            .arg(dir)
            .args(["/setintegritylevel", "(OI)(CI)L"])
            .output()
            .expect("run icacls");
        assert!(done.status.success(), "icacls {}: {done:?}", dir.display());
    }
}

/// Passes, but not before `go` exists. Creates `started` first.
fn held_check(started: &Path, go: &Path) -> String {
    open_to_the_gate(started.parent().expect("parent"));
    let (started, go) = (started.display(), go.display());
    if cfg!(windows) {
        format!(
            "powershell -NoProfile -NonInteractive -Command \
             \"[IO.File]::WriteAllText('{started}', ''); \
             while (-not (Test-Path '{go}')) {{ Start-Sleep -Milliseconds 50 }}\""
        )
    } else {
        format!("sh -c ': > \"{started}\"; while [ ! -e \"{go}\" ]; do sleep 0.05; done'")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoints_during_a_run_collapse_into_one_follow_up() {
    let signals = tempfile::tempdir().expect("tempdir");
    let (started, go) = (signals.path().join("started"), signals.path().join("go"));
    let mut config = gate_config(true, 3);
    config.verification.command = held_check(&started, &go);
    let fx = Fixture::start(config).await;
    let mut events = fx.state.events_tx.subscribe();
    for worker in ["worker-1", "worker-2", "worker-3"] {
        fx.spawn(worker).await;
    }

    // The first checkpoint is being verified while the others arrive.
    fx.write("worker-1", "one.txt", "1\n");
    fx.checkpoint("worker-1", true);
    eventually("the run in flight", || async {
        started.exists().then_some(())
    })
    .await;
    for worker in ["worker-2", "worker-3"] {
        fx.write(worker, &format!("{worker}.txt"), "x\n");
        fx.checkpoint(worker, true);
        fx.checkpoint(worker, true);
    }
    std::fs::write(&go, "").expect("release the check");

    let mut new_runs = || {
        drain(&mut events)
            .iter()
            .filter(|e| matches!(e, DaemonEvent::GateUpdate { .. }))
            .count()
    };
    let mut runs = 0;
    eventually("the run in flight and its follow-up", || {
        runs += new_runs();
        let both = runs >= 2;
        async move { both.then_some(()) }
    })
    .await;
    // Time for a third one to show up.
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    drop(fx.state.gate_run_lock.lock().await);
    runs += new_runs();
    assert_eq!(runs, 2, "one run in flight plus exactly one follow-up");
    let queue = fx.state.store.list_ready_queue().expect("queue");
    assert!(queue.is_empty());
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_after_repeated_failures_redelivers_the_diagnostic() {
    let fx = Fixture::start(gate_config(true, 3)).await;
    fx.spawn("worker-1").await;
    fx.submit("worker-1", "RED 1\n").await;
    fx.submit("worker-1", "RED 2\n").await;
    assert_eq!(fx.mock.prompts.read().await.len(), 2);

    // The end of the agent's next turn trips the Slice 2 "2 consecutive gate failures" handoff.
    fx.finish_turn("worker-1", false, Some(small_usage())).await;
    eventually("prompt for the respawned agent", || async {
        (fx.mock.prompts.read().await.len() == 3).then_some(())
    })
    .await;
    assert_eq!(fx.mock.handoff_calls.read().await.len(), 1);
    let prompts = fx.mock.prompts.read().await.clone();
    assert_eq!(prompts[2], prompts[1], "same open diagnostic, new process");
    let status = fx.heal_status("worker-1").await.expect("status");
    assert_eq!(
        (status.phase, status.attempts),
        (SelfHealPhase::AwaitingFix, 2)
    );
    fx.stop().await;
}

pub(crate) fn small_usage() -> TokenUsage {
    TokenUsage {
        input_tokens: 10,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        context_window: 200_000,
        cost_usd: 0.0,
        context_used: 0,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_turn_is_auto_checkpointed_until_healed() {
    let fx = Fixture::start(gate_config(true, 3)).await;
    fx.spawn("worker-1").await;

    // Without an open self-heal prompt a finished turn is just a finished turn.
    fx.write("worker-1", "check.txt", "RED 1\n");
    fx.finish_turn("worker-1", false, None).await;
    assert!(fx.ready_checkpoints("worker-1").is_empty());
    fx.submit("worker-1", "RED 1\n").await;

    // A failed turn, or another agent's turn, submits nothing.
    fx.write("worker-1", "check.txt", "RED 2\n");
    fx.finish_turn("worker-1", true, None).await;
    fx.finish_turn("somebody-else", false, None).await;
    assert_eq!(fx.ready_checkpoints("worker-1").len(), 1);

    // One checkpoint per prompt, however many turns end before the verdict.
    let in_flight = fx.state.gate_run_lock.lock().await;
    fx.finish_turn("worker-1", false, None).await;
    fx.write("worker-1", "check.txt", "RED 3\n");
    fx.finish_turn("worker-1", false, None).await;
    let nodes = fx.ready_checkpoints("worker-1");
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[1].parents, [nodes[0].id.clone()]);
    assert_eq!(nodes[1].agent_id, "worker-1");
    let note = fx.self_heal_events().pop().expect("note");
    assert!(note.starts_with(SELF_HEAL_TAG) && note.contains("auto-checkpointed"));
    assert!(note.contains(&nodes[1].id));
    drop(in_flight);

    // The incomplete fix fails, which opens a new prompt; the next turn gets it right.
    eventually("second prompt", || async {
        let status = fx.heal_status("worker-1").await?;
        (status.attempts == 2).then_some(())
    })
    .await;
    assert_eq!(fx.mock.prompts.read().await.len(), 2);
    fx.write("worker-1", "check.txt", "GREEN and fixed\n");
    fx.finish_turn("worker-1", false, None).await;
    let healed = fx.wait_for_phase("worker-1", SelfHealPhase::Healed).await;
    let nodes = fx.ready_checkpoints("worker-1");
    assert_eq!(nodes.len(), 3);
    assert_eq!(healed.healed_state_id.as_ref(), Some(&nodes[2].id));

    // The loop is closed.
    fx.write("worker-1", "check.txt", "GREEN, next task\n");
    fx.finish_turn("worker-1", false, None).await;
    assert_eq!(fx.ready_checkpoints("worker-1").len(), 3);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchanged_tree_is_not_auto_checkpointed() {
    let fx = Fixture::start(gate_config(true, 3)).await;
    fx.spawn("worker-1").await;
    fx.submit("worker-1", "RED\n").await;

    fx.finish_turn("worker-1", false, None).await;
    assert_eq!(fx.ready_checkpoints("worker-1").len(), 1);
    let refs = std::process::Command::new("git")
        .current_dir(fx.repo.path())
        .args(["for-each-ref", "refs/relay/nodes"])
        .output()
        .expect("git for-each-ref");
    let refs = String::from_utf8_lossy(&refs.stdout).into_owned();
    assert_eq!(refs.lines().count(), 1, "probe ref left behind: {refs}");

    // The prompt stays open: the turn that brings the fix is still submitted.
    fx.write("worker-1", "check.txt", "GREEN and fixed\n");
    fx.finish_turn("worker-1", false, None).await;
    fx.wait_for_phase("worker-1", SelfHealPhase::Healed).await;
    assert_eq!(fx.ready_checkpoints("worker-1").len(), 2);
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_own_checkpoint_is_not_doubled() {
    let fx = Fixture::start(gate_config(true, 3)).await;
    fx.spawn("worker-1").await;
    fx.submit("worker-1", "RED\n").await;

    let in_flight = fx.state.gate_run_lock.lock().await;
    fx.write("worker-1", "check.txt", "GREEN and fixed\n");
    let own = fx.checkpoint("worker-1", true);
    fx.write("worker-1", "notes.txt", "edited after the checkpoint\n");
    fx.finish_turn("worker-1", false, None).await;
    assert_eq!(fx.ready_checkpoints("worker-1").len(), 2);
    drop(in_flight);

    let healed = fx.wait_for_phase("worker-1", SelfHealPhase::Healed).await;
    assert_eq!(healed.healed_state_id, Some(own.id));
    fx.finish_turn("worker-1", false, None).await;
    assert_eq!(fx.ready_checkpoints("worker-1").len(), 2);
    assert!(!fx
        .self_heal_events()
        .iter()
        .any(|m| m.contains("auto-checkpointed")));
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_fix_is_submitted_before_a_handoff_replaces_the_agent() {
    let fx = Fixture::start(gate_config(true, 3)).await;
    fx.spawn("worker-1").await;
    fx.submit("worker-1", "RED 1\n").await;
    fx.submit("worker-1", "RED 2\n").await;

    // `agy` reports usage with the end of the turn, which also trips the 2-failure handoff.
    let in_flight = fx.state.gate_run_lock.lock().await;
    fx.write("worker-1", "check.txt", "GREEN and fixed\n");
    fx.finish_turn("worker-1", false, Some(small_usage())).await;
    assert_eq!(fx.mock.handoff_calls.read().await.len(), 1);
    assert_eq!(fx.ready_checkpoints("worker-1").len(), 3);
    drop(in_flight);

    fx.wait_for_phase("worker-1", SelfHealPhase::Healed).await;
    let prompts = fx.mock.prompts.read().await.len();
    assert_eq!(prompts, 2, "a submitted fix is not requested again");
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_left_behind_by_an_aborted_run_is_retried() {
    let fx = Fixture::start(gate_config(true, 3)).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;

    let in_flight = fx.state.gate_run_lock.lock().await;
    fx.write("worker-1", "one.txt", "1\n");
    let good = fx.checkpoint("worker-1", true);
    let broken = StateNode {
        id: rly_core::new_ulid(),
        git_tree_sha: "1234567890123456789012345678901234567890".to_string(),
        workspace_id: "worker-2".to_string(),
        agent_id: "worker-2".to_string(),
        parents: vec![],
        timestamp_ms: good.timestamp_ms + 1,
        ..good.clone()
    };
    let store = &fx.state.store;
    store.insert_state_node(&broken).expect("insert node");
    drop(in_flight);

    // The first run integrates worker-1 and says that it could not run the broken candidate.
    // The runs after it are tried again, and finally reported, as any run that ends in an error.
    eventually("reported gate error", || async {
        fx.self_heal_events()
            .into_iter()
            .find(|m| m.contains("could not complete"))
    })
    .await;
    let good = store.get_state_node(&good.id).expect("get").expect("node");
    assert!(good.verification.is_integrated());
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integration_releases_only_what_landed() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", SESSION, SESSION_TS_EDITED);
    fx.write("worker-1", "notes.txt", "part of the checkpoint\n");
    fx.touch("worker-1", SESSION).await;
    fx.touch("worker-1", "notes.txt").await;
    fx.checkpoint("worker-1", true);
    // Still being edited when the gate integrates the checkpoint.
    fx.write("worker-1", "notes.txt", "newer than the checkpoint\n");

    let _: rly_core::GateRunOutcome = fx.post(ROUTE_GATE_RUN, &json!({})).await;
    let held = fx.leases_of("worker-1");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].file_path, "notes.txt");

    // Touching integrated code again (e.g. a late watcher event) does not re-lease it.
    assert!(fx.touch("worker-1", SESSION).await.leases.is_empty());
    fx.stop().await;
}
