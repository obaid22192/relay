//! Wave 5 operator routes and events, checked against the contract in `rly_core::api` through a
//! real `rlyd` process.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::daemon::{Daemon, Events};
use common::{
    resolve_workspace_path, resolve_workspace_record, run_git_ok, run_rly_json, run_rly_ok,
    write_file_utf8, TestRepo,
};
use reqwest::StatusCode;
use rly_core::{
    relay_db_path, AgentRole, ApiErrorBody, CheckpointApiRequest, CheckpointApiResponse,
    DaemonEvent, DaemonStatusResponse, DashboardSnapshot, ForkApiRequest, GateAutomationConfig,
    JsonRpcRequest, LeaseTouchRequest, LeaseTouchResponse, LeasesResponse, PromoteResult,
    RelayConfig, RewindApiRequest, SelfHealResponse, SemanticConfig, SemanticLease,
    SqliteStateStore, StateNode, StateStore, StatesResponse, VerificationConfig, VerificationState,
    WorkspaceRecord, DEFAULT_STATES_LIMIT, LIST_REPORT_TAIL_BYTES, ROUTE_CHECKPOINTS,
    ROUTE_DASHBOARD, ROUTE_FORK, ROUTE_GATE_HEAL, ROUTE_LEASES, ROUTE_LEASES_TOUCH, ROUTE_REWIND,
    ROUTE_RPC, ROUTE_STATES, ROUTE_STATUS, ROUTE_UI, ROUTE_WORKSPACES, RPC_DASHBOARD,
    RPC_STATES_LIST,
};
use serde_json::{json, Value};
use tempfile::TempDir;

/// A repository with workspaces `ws-a` and `ws-b`. Its verification command is steered by files
/// in the candidate tree: `HOLD_GATE` makes it wait for [`Fixture::release`], `VERIFY_FAIL` makes
/// it fail after writing far more than [`LIST_REPORT_TAIL_BYTES`] to both streams.
struct Fixture {
    repo: TestRepo,
    signals: TempDir,
}

impl Fixture {
    fn new(auto_run: bool) -> Self {
        let signals = tempfile::tempdir().expect("signal dir");
        common::open_to_the_gate(signals.path());
        let entered = signals.path().join("entered");
        let release = signals.path().join("release");
        let command = if cfg!(windows) {
            r".\verify.cmd"
        } else {
            "sh ./verify.sh"
        };
        let repo = TestRepo::new_rust_session_fixture(RelayConfig {
            verification: VerificationConfig {
                command: command.to_string(),
                timeout_secs: 90,
                max_parallel_verifiers: 1,
                sandbox: Default::default(),
            },
            semantic: SemanticConfig {
                enabled: true,
                watch_debounce_ms: 100,
                block_on_collision: false,
            },
            gate: GateAutomationConfig {
                auto_run,
                self_heal: false,
                max_self_heal_attempts: 3,
            },
            ..Default::default()
        });
        // Both scripts give up after about a minute, so a failed test cannot leave one running.
        if cfg!(windows) {
            let script = [
                "@echo off",
                "if not exist HOLD_GATE goto verdict",
                &format!("echo holding> \"{}\"", entered.display()),
                "set TRIES=0",
                ":wait",
                &format!("if exist \"{}\" goto verdict", release.display()),
                "set /a TRIES+=1",
                "if %TRIES% GTR 60 exit /b 3",
                "ping -n 2 127.0.0.1 >nul",
                "goto wait",
                ":verdict",
                "if not exist VERIFY_FAIL exit /b 0",
                "echo HEAD-MARKER-OUT",
                "for /L %%i in (1,1,300) do echo out-%%i-0123456789012345678901234567890123456789",
                "echo TAIL-MARKER-OUT",
                "echo HEAD-MARKER-ERR 1>&2",
                "for /L %%i in (1,1,300) do echo err-%%i-0123456789012345678901234567890123456789 1>&2",
                "echo TAIL-MARKER-ERR 1>&2",
                "exit /b 1",
                "",
            ]
            .join("\r\n");
            write_file_utf8(&repo.root.join("verify.cmd"), &script);
        } else {
            let script = format!(
                r#"if [ -f HOLD_GATE ]; then
    echo holding > "{entered}"
    tries=0
    while [ ! -f "{release}" ]; do
        tries=$((tries + 1))
        [ "$tries" -gt 600 ] && exit 3
        sleep 0.1
    done
fi
[ -f VERIFY_FAIL ] || exit 0
pad=0123456789012345678901234567890123456789
echo HEAD-MARKER-OUT
i=0; while [ $i -lt 300 ]; do i=$((i + 1)); echo "out-$i-$pad"; done
echo TAIL-MARKER-OUT
echo HEAD-MARKER-ERR >&2
i=0; while [ $i -lt 300 ]; do i=$((i + 1)); echo "err-$i-$pad" >&2; done
echo TAIL-MARKER-ERR >&2
exit 1
"#,
                entered = entered.display(),
                release = release.display(),
            );
            write_file_utf8(&repo.root.join("verify.sh"), &script);
        }
        run_git_ok(&repo.root, &["add", "-A"]);
        run_git_ok(&repo.root, &["commit", "-m", "test: verification script"]);
        run_rly_ok(&repo.root, &["init"]);
        for (ws, agent) in [("ws-a", "worker-a"), ("ws-b", "worker-b")] {
            run_rly_ok(
                &repo.root,
                &["ws", "create", ws, "--agent", agent, "--cli", "claude"],
            );
        }
        Self { repo, signals }
    }

    fn root(&self) -> &Path {
        &self.repo.root
    }

    fn write(&self, ws: &str, file: &str, content: &str) {
        write_file_utf8(&resolve_workspace_path(self.root(), ws).join(file), content);
    }

    /// `rly checkpoint`, which goes through the daemon when one is live.
    fn checkpoint(&self, ws: &str, summary: &str, ready: bool) -> StateNode {
        let mut args = vec!["checkpoint", ws, "-m", summary, "--json"];
        if ready {
            args.push("--ready");
        }
        serde_json::from_value(run_rly_json(self.root(), &args)).expect("checkpoint node")
    }

    fn entered(&self) -> PathBuf {
        self.signals.path().join("entered")
    }

    fn release(&self) {
        fs::write(self.signals.path().join("release"), "go").expect("release the verification");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::write(self.signals.path().join("release"), "go");
    }
}

fn ids(nodes: &[StateNode]) -> Vec<&str> {
    nodes.iter().map(|n| n.id.as_str()).collect()
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .expect("a JSON object")
        .keys()
        .map(String::as_str)
        .collect()
}

/// Lease ids and times change when the watcher re-indexes a file; what is leased does not.
fn leased(leases: &[SemanticLease]) -> BTreeSet<(String, String, String, String)> {
    leases
        .iter()
        .map(|l| {
            (
                l.workspace_id.clone(),
                l.agent_id.clone(),
                l.file_path.clone(),
                l.symbol_name.clone(),
            )
        })
        .collect()
}

fn by_id(mut workspaces: Vec<WorkspaceRecord>) -> Vec<WorkspaceRecord> {
    workspaces.sort_by(|a, b| a.id.cmp(&b.id));
    workspaces
}

fn truncated(nodes: &[StateNode]) -> Vec<StateNode> {
    nodes
        .iter()
        .map(|n| n.with_truncated_report(LIST_REPORT_TAIL_BYTES))
        .collect()
}

fn assert_truncated(what: &str, nodes: &[StateNode], id: &str) {
    let node = nodes
        .iter()
        .find(|n| n.id == id)
        .unwrap_or_else(|| panic!("{what}: no node {id}"));
    let report = node
        .verification
        .report()
        .expect("report of a failed state");
    for (stream, text, tag) in [
        ("stdout", &report.stdout, "OUT"),
        ("stderr", &report.stderr, "ERR"),
    ] {
        assert!(
            text.len() <= LIST_REPORT_TAIL_BYTES + 100,
            "{what}: {stream} is {} bytes",
            text.len()
        );
        assert!(
            text.contains(&format!("TAIL-MARKER-{tag}")),
            "{what}: {stream} lost its tail: {text}"
        );
        assert!(
            !text.contains(&format!("HEAD-MARKER-{tag}")),
            "{what}: {stream} still has its head"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashboard_agrees_with_the_detail_routes_and_truncates_reports() {
    let fx = Fixture::new(false);
    let daemon = Daemon::start(fx.root()).await;

    fx.write("ws-a", "FEATURE.md", "first\n");
    let integrated = fx.checkpoint("ws-a", "first feature", true);
    run_rly_ok(fx.root(), &["gate", "run"]);

    fx.write("ws-b", "VERIFY_FAIL", "yes\n");
    let failed = fx.checkpoint("ws-b", "breaks verification", true);
    run_rly_ok(fx.root(), &["gate", "run"]);

    fx.write(
        "ws-a",
        "src/auth/session.rs",
        "pub struct UserSession {\n    pub user_id: String,\n    pub token: String,\n    \
         pub scope: String,\n}\n\npub fn verify_session(session: &UserSession) -> bool {\n    \
         !session.user_id.is_empty()\n}\n",
    );
    let queued = fx.checkpoint("ws-a", "queued change", true);
    let touched: LeaseTouchResponse = daemon
        .post_json(
            ROUTE_LEASES_TOUCH,
            &LeaseTouchRequest {
                workspace: "ws-a".to_string(),
                file_path: "src/auth/session.rs".to_string(),
            },
        )
        .await;
    assert!(!touched.leases.is_empty(), "the fixture must hold a lease");

    let before_ms = daemon.operator.started_at_ms;
    // The file watcher records leases some time after a file is written, so the dashboard is
    // only compared with `/leases` once both files are leased and the list reads the same before
    // and after it. Nothing else read here changes by itself: no agent runs, and no gate run or
    // self-heal starts on its own.
    let mut tries = 0;
    let (raw, leases): (Value, LeasesResponse) = loop {
        let first: LeasesResponse = daemon.get_json(ROUTE_LEASES).await;
        let raw: Value = daemon.get_json(ROUTE_DASHBOARD).await;
        let then: LeasesResponse = daemon.get_json(ROUTE_LEASES).await;
        let held = |ws: &str, file: &str| {
            first
                .leases
                .iter()
                .any(|l| l.workspace_id == ws && l.file_path == file)
        };
        if held("ws-a", "src/auth/session.rs")
            && held("ws-b", "VERIFY_FAIL")
            && leased(&first.leases) == leased(&then.leases)
        {
            break (raw, then);
        }
        tries += 1;
        assert!(
            tries < 100,
            "leases not settled: {:?} then {:?}",
            first.leases,
            then.leases
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(
        keys(&raw),
        BTreeSet::from([
            "gate_activity",
            "generated_at_ms",
            "leases",
            "nodes",
            "nodes_total",
            "promote_target_branch",
            "recent_activity",
            "recent_alerts",
            "self_heal",
            "status",
            "workspaces",
        ])
    );
    let dash: DashboardSnapshot = serde_json::from_value(raw).expect("DashboardSnapshot");
    let status: DaemonStatusResponse = daemon.get_json(ROUTE_STATUS).await;
    let heal: SelfHealResponse = daemon.get_json(ROUTE_GATE_HEAL).await;
    let states: StatesResponse = daemon.get_json(ROUTE_STATES).await;
    let workspaces: Vec<WorkspaceRecord> = daemon.get_json(ROUTE_WORKSPACES).await;

    assert!(dash.generated_at_ms >= before_ms);
    assert_eq!(dash.promote_target_branch, "main");
    assert!(!dash.gate_activity.running, "{:?}", dash.gate_activity);
    assert!(dash.gate_activity.state_ids.is_empty());
    assert_eq!(dash.self_heal, heal);
    assert!(!dash.leases.is_empty());
    assert_eq!(leased(&dash.leases), leased(&leases.leases));

    // The list: oldest first, the same in the dashboard and in `/states`.
    assert_eq!(ids(&dash.nodes), [&integrated.id, &failed.id, &queued.id]);
    assert_eq!(dash.nodes_total, 3);
    assert_eq!(states.total, 3);
    assert_eq!(dash.nodes, states.nodes);
    assert!(dash.nodes[0].verification.is_integrated());
    assert!(matches!(
        dash.nodes[1].verification,
        VerificationState::Failed(_)
    ));
    assert!(dash.nodes[2].verification.is_pending_gate());

    // `status` is what `/status` returns, with the reports of its gate nodes cut down.
    let mut expected = status.clone();
    expected.gate.queued_nodes = truncated(&status.gate.queued_nodes);
    expected.gate.integrated_nodes = truncated(&status.gate.integrated_nodes);
    expected.gate.failed_nodes = truncated(&status.gate.failed_nodes);
    expected.gate.conflict_nodes = truncated(&status.gate.conflict_nodes);
    assert_eq!(dash.status, expected);
    assert_eq!(ids(&dash.status.gate.queued_nodes), [&queued.id]);
    assert_eq!(ids(&dash.status.gate.integrated_nodes), [&integrated.id]);
    assert_eq!(ids(&dash.status.gate.failed_nodes), [&failed.id]);

    let workspaces = by_id(workspaces);
    assert_eq!(by_id(dash.workspaces.clone()), workspaces);
    let heads: Vec<(&str, Option<&str>)> = workspaces
        .iter()
        .map(|w| (w.name.as_str(), w.head_state_id.as_deref()))
        .collect();
    assert_eq!(
        heads,
        [
            ("ws-a", Some(queued.id.as_str())),
            ("ws-b", Some(failed.id.as_str()))
        ]
    );

    // Reports are cut in every list and complete for the single state.
    assert_truncated("dashboard.nodes", &dash.nodes, &failed.id);
    assert_truncated(
        "dashboard.status.gate.failed_nodes",
        &dash.status.gate.failed_nodes,
        &failed.id,
    );
    assert_truncated("/states", &states.nodes, &failed.id);
    let full: StateNode = daemon
        .get_json(&format!("{ROUTE_STATES}/{}", failed.id))
        .await;
    let report = full.verification.report().expect("report");
    assert!(
        report.stdout.len() > LIST_REPORT_TAIL_BYTES
            && report.stdout.contains("HEAD-MARKER-OUT")
            && report.stdout.contains("TAIL-MARKER-OUT"),
        "single state must carry the whole stdout, got {} bytes",
        report.stdout.len()
    );
    assert!(
        report.stderr.len() > LIST_REPORT_TAIL_BYTES
            && report.stderr.contains("HEAD-MARKER-ERR")
            && report.stderr.contains("TAIL-MARKER-ERR"),
        "single state must carry the whole stderr, got {} bytes",
        report.stderr.len()
    );

    // JSON-RPC mirrors.
    // The file watcher can add a lease between two snapshots, so the leases are compared with a
    // fresh list, a few times over.
    let mut tries = 0;
    let mut via_rpc: DashboardSnapshot = loop {
        let rpc = daemon.rpc(RPC_DASHBOARD, Value::Null).await;
        assert_eq!(rpc.error, None);
        let via_rpc: DashboardSnapshot =
            serde_json::from_value(rpc.result.expect("result")).expect("RPC DashboardSnapshot");
        let now: LeasesResponse = daemon.get_json(ROUTE_LEASES).await;
        if leased(&via_rpc.leases) == leased(&now.leases) {
            break via_rpc;
        }
        tries += 1;
        assert!(tries < 50, "{:?} != {:?}", via_rpc.leases, now.leases);
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    via_rpc.generated_at_ms = dash.generated_at_ms;
    via_rpc.leases = dash.leases.clone();
    via_rpc.workspaces = by_id(via_rpc.workspaces);
    let mut rest = dash.clone();
    rest.workspaces = by_id(rest.workspaces);
    assert_eq!(via_rpc, rest);

    let rpc = daemon.rpc(RPC_STATES_LIST, json!({})).await;
    assert_eq!(rpc.error, None);
    let via_rpc: StatesResponse =
        serde_json::from_value(rpc.result.expect("result")).expect("RPC StatesResponse");
    assert_eq!(via_rpc, states);

    daemon.stop();
}

/// Insert state nodes straight into the store: the routes only read them, and 205 checkpoints
/// would take minutes.
fn seed_states(root: &Path, count: usize) -> Vec<StateNode> {
    let store = SqliteStateStore::open(&relay_db_path(root)).expect("open store");
    let template = resolve_workspace_record(root, "ws-b").expect("ws-b");
    // A workspace whose id differs from its name, so the filter is tried with both.
    let named = WorkspaceRecord {
        id: "01QAWORKSPACE0000000000000".to_string(),
        name: "ws-named".to_string(),
        port_offset: 900,
        ..template.clone()
    };
    store.insert_workspace(&named).expect("insert workspace");

    let tree = run_git_ok(root, &["rev-parse", "HEAD^{tree}"])
        .trim()
        .to_string();
    let nodes: Vec<StateNode> = (0..count)
        .map(|i| StateNode {
            id: if i == 7 {
                "01ZZUNIQUE0000000000000007".to_string()
            } else {
                format!("01QA{i:022}")
            },
            git_tree_sha: tree.clone(),
            parents: Vec::new(),
            workspace_id: if i % 4 == 0 {
                "ws-a".to_string()
            } else {
                named.id.clone()
            },
            agent_id: "worker-a".to_string(),
            role: AgentRole::Worker,
            compute: template.compute.clone(),
            timestamp_ms: 1_700_000_000_000 + i as u64,
            intent: format!("seeded {i}"),
            handoff_id: None,
            ready_for_gate: false,
            touched_symbols: Vec::new(),
            verification: VerificationState::Unverified,
        })
        .collect();
    // Newest first, so that the order of insertion is not the order asked for.
    for node in nodes.iter().rev() {
        store.insert_state_node(node).expect("insert state");
    }
    nodes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn states_route_limits_filters_orders_and_looks_up() {
    let fx = Fixture::new(false);
    let count = DEFAULT_STATES_LIMIT + 5;
    let seeded = seed_states(fx.root(), count);
    let all = ids(&seeded);
    let in_a: Vec<&str> = ids(&seeded)
        .into_iter()
        .zip(&seeded)
        .filter(|(_, n)| n.workspace_id == "ws-a")
        .map(|(id, _)| id)
        .collect();
    let daemon = Daemon::start(fx.root()).await;

    let list = |query: &'static str| {
        let path = format!("{ROUTE_STATES}{query}");
        let daemon = &daemon;
        async move { daemon.get_json::<StatesResponse>(&path).await }
    };

    let default = list("").await;
    assert_eq!(default.total, count);
    assert_eq!(ids(&default.nodes), all[count - DEFAULT_STATES_LIMIT..]);

    let everything = list("?limit=0").await;
    assert_eq!(everything.total, count);
    assert_eq!(ids(&everything.nodes), all);

    let newest = list("?limit=1").await;
    assert_eq!(newest.total, count);
    assert_eq!(ids(&newest.nodes), all[count - 1..]);

    let by_name = list("?workspace=ws-named&limit=0").await;
    let by_workspace_id = list("?workspace=01QAWORKSPACE0000000000000&limit=0").await;
    assert_eq!(by_name, by_workspace_id);
    assert_eq!(by_name.total, count - in_a.len());
    assert!(by_name
        .nodes
        .iter()
        .all(|n| n.workspace_id == "01QAWORKSPACE0000000000000"));

    // The limit applies after the filter, and `total` counts before the limit.
    let filtered = list("?workspace=ws-a&limit=10").await;
    assert_eq!(filtered.total, in_a.len());
    assert_eq!(ids(&filtered.nodes), in_a[in_a.len() - 10..]);

    let rpc = daemon
        .rpc(RPC_STATES_LIST, json!({ "workspace": "ws-a", "limit": 10 }))
        .await;
    assert_eq!(rpc.error, None);
    let via_rpc: StatesResponse =
        serde_json::from_value(rpc.result.expect("result")).expect("RPC StatesResponse");
    assert_eq!(via_rpc, filtered);
    let rpc = daemon
        .rpc(RPC_STATES_LIST, json!({ "workspace": "ws-nope" }))
        .await;
    assert!(rpc.error.is_some(), "unknown workspace over RPC: {rpc:?}");

    let dash: DashboardSnapshot = daemon.get_json(ROUTE_DASHBOARD).await;
    assert_eq!(dash.nodes_total, count);
    assert_eq!(dash.nodes, default.nodes);

    let lookup = |id: &str| {
        let path = format!("{ROUTE_STATES}/{id}");
        let daemon = &daemon;
        async move { daemon.get(&path).await }
    };
    for id in [seeded[7].id.as_str(), "01ZZUNIQ"] {
        let resp = lookup(id).await;
        assert_eq!(resp.status(), StatusCode::OK, "lookup {id}");
        let node: StateNode = resp.json().await.expect("StateNode");
        assert_eq!(node, seeded[7], "lookup {id}");
    }
    for (path, status, code) in [
        (
            format!("{ROUTE_STATES}/01NOSUCHSTATE"),
            StatusCode::NOT_FOUND,
            "state_node_not_found",
        ),
        // Ambiguous: every other seeded id starts like this.
        (format!("{ROUTE_STATES}/01QA"), StatusCode::BAD_REQUEST, ""),
        (
            format!("{ROUTE_STATES}?workspace=ws-nope"),
            StatusCode::NOT_FOUND,
            "workspace_not_found",
        ),
    ] {
        let resp = daemon.get(&path).await;
        assert_eq!(resp.status(), status, "GET {path}");
        let body: ApiErrorBody = resp.json().await.expect("ApiErrorBody");
        assert!(!body.error.is_empty(), "GET {path}");
        if !code.is_empty() {
            assert_eq!(body.code.as_deref(), Some(code), "GET {path}: {body:?}");
        }
    }

    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_delivers_checkpoint_gate_fork_rewind_and_promote_events() {
    let fx = Fixture::new(false);
    let daemon = Daemon::start(fx.root()).await;
    let mut events = Events::connect(&daemon).await;

    // A checkpoint through the API that is not queued for the gate.
    fx.write("ws-a", "ONE.md", "one\n");
    let first: CheckpointApiResponse = daemon
        .post_json(
            ROUTE_CHECKPOINTS,
            &CheckpointApiRequest {
                workspace: "ws-a".to_string(),
                summary: "draft".to_string(),
                ready_for_gate: false,
                agent_id: None,
                compute: None,
            },
        )
        .await;
    events
        .until(
            "StateNodeCreated for the API checkpoint",
            |e| matches!(e, DaemonEvent::StateNodeCreated { node } if *node == first.node),
        )
        .await;

    // And one through the CLI.
    fx.write("ws-a", "TWO.md", "two\n");
    let ready = fx.checkpoint("ws-a", "ready", true);
    events
        .until(
            "StateNodeCreated for `rly checkpoint`",
            |e| matches!(e, DaemonEvent::StateNodeCreated { node } if node.id == ready.id),
        )
        .await;

    run_rly_ok(fx.root(), &["gate", "run"]);
    let seen = events
        .until("GateUpdate", |e| {
            matches!(e, DaemonEvent::GateUpdate { .. })
        })
        .await;
    let started = seen.iter().find_map(|e| match e {
        DaemonEvent::GateRunStarted {
            state_ids,
            started_at_ms,
        } => Some((state_ids.clone(), *started_at_ms)),
        _ => None,
    });
    let (state_ids, started_at_ms) =
        started.unwrap_or_else(|| panic!("GateRunStarted must precede GateUpdate: {seen:#?}"));
    assert_eq!(state_ids, std::slice::from_ref(&ready.id));
    assert!(started_at_ms >= daemon.operator.started_at_ms);

    let resp = daemon
        .post(
            ROUTE_FORK,
            &ForkApiRequest {
                workspace: "ws-a".to_string(),
                new_name: "ws-fork".to_string(),
                agent_id: None,
                role: None,
                compute: None,
            },
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK, "fork");
    events
        .until("WorkspaceUpdated for the fork", |e| {
            matches!(e, DaemonEvent::WorkspaceUpdated { workspace } if workspace.name == "ws-fork")
        })
        .await;

    let resp = daemon
        .post(
            ROUTE_REWIND,
            &RewindApiRequest {
                workspace: "ws-a".to_string(),
                state_id: first.node.id.clone(),
            },
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK, "rewind");
    let seen = events
        .until("WorkspaceUpdated for the rewind", |e| {
            matches!(e, DaemonEvent::WorkspaceUpdated { workspace } if workspace.name == "ws-a")
        })
        .await;
    let workspaces: Vec<WorkspaceRecord> = daemon.get_json(ROUTE_WORKSPACES).await;
    let Some(DaemonEvent::WorkspaceUpdated { workspace }) = seen.last() else {
        unreachable!("`until` ends with the match");
    };
    assert!(
        workspaces.contains(workspace),
        "the event must carry the record as it is after the rewind: {workspace:?} not in \
         {workspaces:?}"
    );

    let promoted: PromoteResult = serde_json::from_value(run_rly_json(
        fx.root(),
        &["promote", "--branch", "release", "--json"],
    ))
    .expect("PromoteResult");
    events
        .until(
            "Promoted",
            |e| matches!(e, DaemonEvent::Promoted { result } if *result == promoted),
        )
        .await;

    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_activity_is_reported_while_an_automatic_run_verifies() {
    let fx = Fixture::new(true);
    let daemon = Daemon::start(fx.root()).await;
    let mut events = Events::connect(&daemon).await;

    fx.write("ws-a", "HOLD_GATE", "hold\n");
    let node = fx.checkpoint("ws-a", "slow verification", true);

    let deadline = Instant::now() + Duration::from_secs(30);
    while !fx.entered().exists() {
        assert!(
            Instant::now() < deadline,
            "the automatic verification never started\n{}",
            daemon.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The routes must answer while the verification is still running.
    let dash: DashboardSnapshot = tokio::time::timeout(
        Duration::from_secs(10),
        daemon.get_json::<DashboardSnapshot>(ROUTE_DASHBOARD),
    )
    .await
    .expect("the dashboard must not wait for the gate run");
    assert!(dash.gate_activity.running, "{:?}", dash.gate_activity);
    assert_eq!(dash.gate_activity.state_ids, std::slice::from_ref(&node.id));
    let started_at_ms = dash
        .gate_activity
        .started_at_ms
        .expect("started_at_ms of the run in progress");

    let seen = events
        .until("GateRunStarted", |e| {
            matches!(e, DaemonEvent::GateRunStarted { .. })
        })
        .await;
    assert_eq!(
        seen.last(),
        Some(&DaemonEvent::GateRunStarted {
            state_ids: vec![node.id.clone()],
            started_at_ms,
        })
    );

    fx.release();
    events
        .until("GateUpdate", |e| {
            matches!(e, DaemonEvent::GateUpdate { .. })
        })
        .await;
    // Clients refetch on `GateUpdate`, so the run must be over by the time they see it.
    let dash: DashboardSnapshot = daemon.get_json(ROUTE_DASHBOARD).await;
    assert!(!dash.gate_activity.running, "{:?}", dash.gate_activity);
    assert!(dash.gate_activity.state_ids.is_empty());
    assert!(
        dash.nodes[0].verification.is_integrated(),
        "{:?}",
        dash.nodes
    );

    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_routes_need_the_token_and_the_ui_page_does_not() {
    let fx = Fixture::new(false);
    fx.write("ws-a", "ONE.md", "one\n");
    let node = fx.checkpoint("ws-a", "one", false);
    let daemon = Daemon::start(fx.root()).await;
    let anonymous = reqwest::Client::new();

    let routes = [
        ROUTE_DASHBOARD.to_string(),
        ROUTE_STATES.to_string(),
        format!("{ROUTE_STATES}?workspace=ws-nope"),
        format!("{ROUTE_STATES}/{}", node.id),
        ROUTE_WORKSPACES.to_string(),
    ];
    for path in &routes {
        let resp = anonymous.get(daemon.url(path)).send().await.expect("GET");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}, no token");
        let resp = anonymous
            .get(daemon.url(path))
            .bearer_auth("not-the-token")
            .send()
            .await
            .expect("GET");
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{path}, wrong token"
        );
    }
    for method in [RPC_DASHBOARD, RPC_STATES_LIST] {
        let resp = anonymous
            .post(daemon.url(ROUTE_RPC))
            .json(&JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(1),
                method: method.to_string(),
                params: Value::Null,
            })
            .send()
            .await
            .expect("POST /rpc");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "rpc {method}");
    }
    assert!(
        tokio_tungstenite::connect_async(daemon.operator.ws_url())
            .await
            .is_err(),
        "/ws must refuse a subscriber without a token"
    );

    for path in [ROUTE_UI.to_string(), format!("{ROUTE_UI}/")] {
        let resp = anonymous.get(daemon.url(&path)).send().await.expect("GET");
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .unwrap_or_else(|| panic!("{path}: no {name} header"))
                .to_str()
                .expect("ascii header")
                .to_ascii_lowercase()
        };
        assert_eq!(header("content-type"), "text/html; charset=utf-8");
        assert_eq!(header("cache-control"), "no-store");
        assert_eq!(header("x-content-type-options"), "nosniff");
        assert_eq!(header("referrer-policy"), "no-referrer");
        assert_eq!(header("x-frame-options"), "deny");
        let policy = header("content-security-policy");
        let directives: BTreeSet<&str> = policy
            .split(';')
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .collect();
        assert_eq!(
            directives,
            BTreeSet::from([
                "default-src 'none'",
                "script-src 'unsafe-inline'",
                "style-src 'unsafe-inline'",
                "connect-src 'self'",
                "base-uri 'none'",
                "form-action 'none'",
            ]),
            "{path}: {policy}"
        );
        let body = resp.text().await.expect("page body");
        assert!(
            body.to_ascii_lowercase().contains("<html"),
            "{path}: {body}"
        );
        assert!(
            !body.contains(&daemon.operator.token) && !body.contains(&daemon.agent.token),
            "{path}: the page holds a daemon token"
        );
    }

    daemon.stop();
}
