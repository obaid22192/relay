//! Wave 8, second half, round 4: `rly ws sync` through the daemon (`KNOWN-LIMITS.md` 2.5), and
//! `daemon.json` hidden from a verification command that is running already (6.21).

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::response::IntoResponse;
use axum::Extension;
use reqwest::StatusCode;
use rly_core::{
    needs_own_token, required_scope, Caller, DaemonEvent, JsonRpcRequest, StateNode, TokenScope,
    WorkspaceRecord, WorkspaceSyncResponse, CHANNEL_GATE_EVENTS, ROUTE_PROMOTE, ROUTE_REWIND,
    ROUTE_WORKSPACES_SYNC, RPC_ERROR_AGENT_TOKEN_REQUIRED, RPC_ERROR_OTHER_AGENT,
};
use serde_json::{json, Value};

use crate::routes::{call_method, sync_checkout, ROUTE_CHECKOUT_SYNC};
use crate::slice3_tests::{
    drain, eventually, gate_config, no_watcher, Fixture, CHECKOUT, SESSION, SESSION_TS_EDITED,
};
use crate::tests::run_git;
use crate::wave6_tests::{own, OPERATOR};
use crate::wave8_tests::HeldSnapshot;

impl Fixture {
    /// A person commits `text` as `file` on the branch that is checked out.
    fn commit(&self, file: &str, text: &str) {
        fs::write(self.repo.path().join(file), text).expect("write");
        run_git(self.repo.path(), &["add", file]);
        run_git(self.repo.path(), &["commit", "-m", "by a person"]);
    }

    fn read(&self, workspace: &str, file: &str) -> String {
        fs::read_to_string(self.path(workspace, file)).expect("read")
    }

    async fn synced(&self, caller: &Caller, workspace: &str) -> WorkspaceSyncResponse {
        let answer = self.call_sync(caller, workspace).await;
        serde_json::from_value(answer.expect("synced")).expect("WorkspaceSyncResponse")
    }

    /// What the route and the RPC method do once the token has opened them.
    async fn call_sync(&self, caller: &Caller, workspace: &str) -> Result<Value, (i32, String)> {
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(1),
            method: "workspaces.sync".to_string(),
            params: json!({ "workspace": workspace }),
        };
        call_method(self.state.clone(), caller.clone(), request).await
    }

    fn syncs_told_on(&self, channel: &str) -> Vec<String> {
        let messages = self.messages(channel).into_iter().map(|m| m.body);
        messages.filter(|body| body.starts_with("[sync]")).collect()
    }
}

/// The states from the head of `ws` back to the first one.
fn history(fx: &Fixture, ws: &WorkspaceRecord) -> Vec<StateNode> {
    let mut history = Vec::new();
    let mut next = ws.head_state_id.clone();
    while let Some(id) = next {
        let node = fx.state.store.get_state_node(&id).expect("get");
        let node = node.expect("a state");
        assert!(node.parents.len() <= 1, "{node:?}");
        next = node.parents.first().cloned();
        history.push(node);
    }
    history
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_synced_workspace_is_verified_and_promoted_on_top_of_the_branch() {
    let fx = Fixture::start(no_watcher(gate_config(true, 3))).await;
    // A promote onto the checked-out branch wants a clean checkout.
    run_git(fx.repo.path(), &["add", "relay.toml"]);
    run_git(fx.repo.path(), &["commit", "-m", "set up Relay"]);
    fx.spawn("worker-1").await;
    fx.write("worker-1", "feature.txt", "begun\n");
    let before = fx.checkpoint("worker-1", false);
    fx.commit("limits.txt", "7\n");
    let base = fx.workspace("worker-1").base_tree_sha;
    let mut events = fx.state.events_tx.subscribe();

    let request = json!({ "workspace": "worker-1" });
    let (status, text) = fx
        .text_as(
            Some(&fx.token(OPERATOR)),
            "POST",
            ROUTE_WORKSPACES_SYNC,
            &request,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let synced: WorkspaceSyncResponse = serde_json::from_str(&text).expect("response");
    assert!(!synced.up_to_date && synced.conflict_files.is_empty());
    assert_eq!(fx.read("worker-1", "limits.txt"), "7\n");
    assert_eq!(fx.read("worker-1", "feature.txt"), "begun\n");

    // Recorded after the work so far, not queued, and everybody who watches hears of it.
    let ws = fx.workspace("worker-1");
    assert_ne!(ws.base_tree_sha, base);
    assert_eq!(ws.head_state_id, synced.state_id);
    let states = history(&fx, &ws);
    assert_eq!(states[1].id, before.id);
    assert!(!states[0].ready_for_gate);
    let events = drain(&mut events);
    let created = |event: &DaemonEvent| matches!(event, DaemonEvent::StateNodeCreated { node } if node.id == states[0].id);
    let moved = |event: &DaemonEvent| matches!(event, DaemonEvent::WorkspaceUpdated { workspace } if *workspace == ws);
    assert!(events.iter().any(created), "{events:?}");
    assert!(events.iter().any(moved), "{events:?}");

    let commit = &synced.onto_commit[..10];
    let told = fx.syncs_told_on(CHANNEL_GATE_EVENTS);
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].lines().count(), 1);
    for told in [&told[0], &fx.syncs_told_on("dm:worker-1")[0]] {
        for part in [synced.onto_branch.as_str(), commit, "the operator"] {
            assert!(told.contains(part), "{part}: {told}");
        }
    }

    // Nothing new: nothing happens, and nobody is told.
    assert!(fx.synced(OPERATOR, "worker-1").await.up_to_date);
    assert_eq!(fx.syncs_told_on(CHANNEL_GATE_EVENTS).len(), 1);

    fx.write("worker-1", "feature.txt", "done\n");
    let ready = fx.checkpoint("worker-1", true);
    eventually("the verdict", || async {
        let node = fx.state.store.get_state_node(&ready.id).expect("get");
        let verdict = node.expect("state").verification;
        verdict.is_integrated().then_some(())
    })
    .await;
    let token = fx.token(OPERATOR);
    let (status, text) = fx
        .text_as(Some(&token), "POST", ROUTE_PROMOTE, &json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    for (file, text) in [("limits.txt", "7\n"), ("feature.txt", "done\n")] {
        let path = fx.repo.path().join(file);
        assert_eq!(fs::read_to_string(path).expect(file), text);
    }
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_syncs_its_own_workspace_and_a_lead_any() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;
    fx.spawn_lead("lead-1", "claude").await;
    fx.commit("limits.txt", "7\n");

    for (caller, code) in [
        (own("worker-1"), RPC_ERROR_OTHER_AGENT),
        (Caller::Shared, RPC_ERROR_AGENT_TOKEN_REQUIRED),
    ] {
        let refused = fx.call_sync(&caller, "worker-2").await;
        let (found, error) = refused.expect_err("refused");
        assert_eq!(found, code, "{error}");
    }
    assert!(!fx.path("worker-2", "limits.txt").exists());

    // Its own, in the middle of its turn. It knows what it did.
    assert!(!fx.synced(&own("worker-1"), "worker-1").await.up_to_date);
    assert!(fx.path("worker-1", "limits.txt").exists());
    assert!(fx.syncs_told_on("dm:worker-1").is_empty());
    let told = fx.syncs_told_on(CHANNEL_GATE_EVENTS);
    assert!(told[0].contains("agent `worker-1`"), "{told:?}");

    assert!(!fx.synced(&own("lead-1"), "worker-2").await.up_to_date);
    let told = fx.syncs_told_on("dm:worker-2");
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("agent `lead-1`"), "{told:?}");
    fx.stop().await;
}

/// The same over the route, which the token has to open first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_token_of_an_agent_opens_the_sync_of_its_own_workspace_only() {
    assert_eq!(
        required_scope("POST", ROUTE_WORKSPACES_SYNC),
        TokenScope::Agent
    );
    assert!(needs_own_token("POST", ROUTE_WORKSPACES_SYNC));
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;
    fx.commit("limits.txt", "7\n");
    for (workspace, status, code) in [
        ("worker-2", StatusCode::FORBIDDEN, "other_agent"),
        ("nobody", StatusCode::NOT_FOUND, "workspace_not_found"),
        ("worker-1", StatusCode::OK, ""),
    ] {
        let request = json!({ "workspace": workspace });
        let answer = fx
            .post_as(&own("worker-1"), ROUTE_WORKSPACES_SYNC, &request)
            .await;
        assert_eq!((answer.0, answer.1.as_str()), (status, code), "{workspace}");
    }
    assert!(!fx.path("worker-2", "limits.txt").exists());

    // Its own has the commits now, as a checkpoint after the work so far.
    assert_eq!(fx.read("worker-1", "limits.txt"), "7\n");
    let states = history(&fx, &fx.workspace("worker-1"));
    assert!(states[0].intent.starts_with("sync:"), "{states:?}");
    assert!(fx.syncs_told_on("dm:worker-1").is_empty());
    fx.stop().await;
}

/// `rly sync` beside a daemon: it waits for the gate as a promote does, and is for the operator and
/// a Lead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkout_left_behind_is_synced_between_gate_runs() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    run_git(fx.repo.path(), &["add", "relay.toml"]);
    run_git(fx.repo.path(), &["commit", "-m", "set up Relay"]);
    fx.spawn("worker-1").await;
    fx.spawn_lead("lead-1", "claude").await;
    fx.write("worker-1", "notes.txt", "promoted\n");
    fx.checkpoint("worker-1", true);
    fx.state.gate_run().await.expect("gate run");
    let in_checkout = || fs::read_to_string(fx.repo.path().join("notes.txt")).expect("read");
    let ask = |caller: Caller| {
        let state = Arc::clone(&fx.state);
        async move {
            let answer = sync_checkout(State(state), Extension(caller)).await;
            let response = answer.into_response();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 10_000).await;
            let body: Value = serde_json::from_slice(&body.expect("body")).expect("json");
            (status, body)
        }
    };

    // Another Git command has the index when the promote wants to bring the checkout up.
    let index_lock = fx.repo.path().join(".git").join("index.lock");
    fs::write(&index_lock, "").expect("lock the index");
    let left = fx.post_as(OPERATOR, ROUTE_PROMOTE, &json!({})).await;
    let behind = (StatusCode::CONFLICT, "checkout_not_synced".to_string());
    assert_eq!(left, behind);
    let again = fx.post_as(OPERATOR, ROUTE_CHECKOUT_SYNC, &json!({})).await;
    assert_eq!(again, behind);
    fs::remove_file(&index_lock).expect("unlock the index");
    assert_eq!(in_checkout(), "notes\n");

    for caller in [own("worker-1"), Caller::Shared] {
        let (status, body) = ask(caller).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    assert_eq!(in_checkout(), "notes\n");

    let gate_run = fx.state.gate_run_lock.lock().await;
    let asked = tokio::spawn(ask(own("lead-1")));
    // Too little time could only hide a fault, not make this fail.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!asked.is_finished(), "it did not wait for the gate");
    assert_eq!(in_checkout(), "notes\n");
    drop(gate_run);
    let (status, body) = asked.await.expect("join");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"], "synced");
    assert!(body["branch"].is_string() && body["commit"].is_string());
    assert_eq!(in_checkout(), "promoted\n");

    let token = fx.token(OPERATOR);
    let (status, text) = fx
        .text_as(Some(&token), "POST", ROUTE_CHECKOUT_SYNC, &Value::Null)
        .await;
    let nothing = r#"{"result":"nothing_to_do","branch":null,"commit":null}"#;
    assert_eq!((status, text.as_str()), (StatusCode::OK, nothing));
    fx.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conflict_is_told_to_the_agent_whose_files_have_the_markers() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", "notes.txt", "by the agent\n");
    fx.commit("notes.txt", "by a person\n");

    // Not over edits that no checkpoint has.
    let request = json!({ "workspace": "worker-1" });
    let answer = fx.post_as(OPERATOR, ROUTE_WORKSPACES_SYNC, &request).await;
    let dirty = (StatusCode::CONFLICT, "dirty_working_tree");
    assert_eq!((answer.0, answer.1.as_str()), dirty);
    assert!(fx.syncs_told_on(CHANNEL_GATE_EVENTS).is_empty());

    fx.checkpoint("worker-1", false);
    let synced = fx.synced(OPERATOR, "worker-1").await;
    assert_eq!(synced.conflict_files, ["notes.txt"]);
    assert!(fx.read("worker-1", "notes.txt").contains("<<<<<<<"));
    let told = fx.syncs_told_on("dm:worker-1");
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].ends_with("\n- notes.txt"), "{told:?}");
    let told = fx.syncs_told_on(CHANNEL_GATE_EVENTS);
    assert!(told[0].contains("1 file(s) with conflicts"), "{told:?}");
    fx.stop().await;
}

/// Whichever comes first, the other one builds on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sync_and_a_checkpoint_at_the_same_time_leave_one_line_of_history() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", ".gitattributes", "held.txt filter=hold\n");
    fx.checkpoint("worker-1", false);

    let checkpoint = || {
        let state = Arc::clone(&fx.state);
        let request = serde_json::from_value(json!({ "workspace": "worker-1", "summary": "s" }));
        let request = request.expect("checkpoint request");
        tokio::task::spawn_blocking(move || state.checkpoint(request).expect("checkpoint"))
    };
    let sync = || {
        let state = Arc::clone(&fx.state);
        let request = serde_json::from_value(json!({ "workspace": "worker-1" }));
        let request = request.expect("sync request");
        tokio::spawn(async move { state.sync_workspace(OPERATOR, request).await })
    };

    // A checkpoint is under way when the sync comes.
    fx.commit("one.txt", "1\n");
    fx.write("worker-1", "held.txt", "work\n");
    let held = HeldSnapshot::new(fx.repo.path());
    let first = checkpoint();
    held.reached().await;
    let second = sync();
    // Too little time could only hide a fault, not make this fail.
    tokio::time::sleep(Duration::from_millis(500)).await;
    held.release();
    let first = first.await.expect("join");
    let synced = second.await.expect("join").expect("sync");
    let states = history(&fx, &fx.workspace("worker-1"));
    assert_eq!(Some(&states[0].id), synced.state_id.as_ref());
    assert_eq!(states[1].id, first.id);
    assert_eq!(fx.read("worker-1", "held.txt"), "work\n");
    assert_eq!(fx.read("worker-1", "one.txt"), "1\n");

    // A sync is under way when the checkpoint comes: it looks for edits with a snapshot.
    fx.commit("two.txt", "2\n");
    fs::remove_file(fx.path("worker-1", "held.txt")).expect("remove");
    fx.checkpoint("worker-1", false);
    let held = HeldSnapshot::new(fx.repo.path());
    fx.write("worker-1", "held.txt", "more\n");
    let first = sync();
    held.reached().await;
    let second = checkpoint();
    tokio::time::sleep(Duration::from_millis(500)).await;
    held.release();
    // It saw the edit that the checkpoint after it holds, and left everything alone.
    let refused = first.await.expect("join").expect_err("dirty").to_string();
    assert!(refused.contains("no checkpoint holds"), "{refused}");
    let second = second.await.expect("join");
    let synced = fx.synced(OPERATOR, "worker-1").await;
    let states = history(&fx, &fx.workspace("worker-1"));
    assert_eq!(Some(&states[0].id), synced.state_id.as_ref());
    assert_eq!(states[1].id, second.id);
    let all = fx.state.store.list_state_nodes(Some("worker-1"));
    assert_eq!(all.expect("states").len(), states.len());
    fx.stop().await;
}

/// The watcher sees the files of the branch appear. They are not the agent's work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_sync_brings_in_is_leased_to_nobody() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    fx.spawn("worker-1").await;
    fx.spawn("worker-2").await;
    let checkout = fx.read("worker-2", CHECKOUT);
    fx.write(
        "worker-2",
        CHECKOUT,
        &format!("{checkout}\nexport const mine = 1;\n"),
    );
    fx.wait_leased("worker-2", CHECKOUT, true).await;
    fx.commit(SESSION, SESSION_TS_EDITED);

    fx.synced(OPERATOR, "worker-1").await;
    assert_eq!(fx.read("worker-1", SESSION), SESSION_TS_EDITED);
    // A file of its own, written after it: when that is leased, the watcher is past the sync.
    fx.write("worker-1", "src/own.ts", "export const own = 1;\n");
    fx.wait_leased("worker-1", "src/own.ts", true).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let leased: Vec<String> = fx
        .leases_of("worker-1")
        .into_iter()
        .map(|lease| lease.file_path)
        .collect();
    assert!(!leased.iter().any(|file| file == SESSION), "{leased:?}");
    let alerts = fx.state.store.list_semantic_alerts(None, None);
    assert_eq!(alerts.expect("alerts").len(), 0);
    fx.stop().await;
}

impl Fixture {
    /// Once the watcher is past everything that happened before this call: what of
    /// `workspace` is leased.
    async fn leased_by_now(&self, workspace: &str) -> Vec<String> {
        // A new file of its own: it is seen after them.
        self.write(workspace, "src/last.ts", "export const last = 1;\n");
        self.wait_leased(workspace, "src/last.ts", true).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let leases = self.leases_of(workspace).into_iter();
        leases.map(|lease| lease.file_path).collect()
    }
}

/// The base was the tree of the last integrated state, which the branch's commits are not in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_sync_after_an_integrated_state_brings_in_is_leased_to_nobody() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", "src/own.ts", "export const own = 1;\n");
    fx.checkpoint("worker-1", true);
    let run = fx.state.gate_run().await.expect("gate run");
    assert!(run.processed[0].state.is_integrated());
    fx.commit(SESSION, SESSION_TS_EDITED);

    fx.synced(OPERATOR, "worker-1").await;
    assert_eq!(fx.read("worker-1", SESSION), SESSION_TS_EDITED);
    let leased = fx.leased_by_now("worker-1").await;
    assert!(!leased.iter().any(|file| file == SESSION), "{leased:?}");
    fx.stop().await;
}

/// The base was that of the sync, which the files do not have any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_to_before_a_sync_leases_nothing_of_the_branch() {
    let fx = Fixture::start(gate_config(false, 3)).await;
    fx.spawn("worker-1").await;
    let session = fx.read("worker-1", SESSION);
    fx.write("worker-1", "src/own.ts", "export const own = 1;\n");
    let before = fx.checkpoint("worker-1", false);
    fx.commit(SESSION, SESSION_TS_EDITED);
    fx.synced(OPERATOR, "worker-1").await;

    let rewind = json!({ "workspace": "worker-1", "state_id": before.id });
    let answer = fx.post_as(&own("worker-1"), ROUTE_REWIND, &rewind).await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    assert_eq!(fx.read("worker-1", SESSION), session);
    let leased = fx.leased_by_now("worker-1").await;
    assert!(!leased.iter().any(|file| file == SESSION), "{leased:?}");
    // Its own work from before the sync still is.
    assert!(leased.iter().any(|file| file == "src/own.ts"), "{leased:?}");
    fx.stop().await;
}

/// A rewind to before the sync takes the branch's commits out of the files again, and another
/// sync brings them back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_can_be_rewound_to_before_a_sync_and_synced_again() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    fx.spawn("worker-1").await;
    fx.write("worker-1", "feature.txt", "begun\n");
    let before = fx.checkpoint("worker-1", false);
    fx.commit("limits.txt", "7\n");
    fx.synced(OPERATOR, "worker-1").await;
    let rewind = json!({ "workspace": "worker-1", "state_id": before.id });
    let answer = fx.post_as(&own("worker-1"), ROUTE_REWIND, &rewind).await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    assert!(!fx.path("worker-1", "limits.txt").exists());
    assert!(!fx.synced(OPERATOR, "worker-1").await.up_to_date);
    assert_eq!(fx.read("worker-1", "limits.txt"), "7\n");
    fx.stop().await;
}

/// `KNOWN-LIMITS.md` 6.21: a gate run hides the `daemon.json` that is there when it starts.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_json_has_its_label_when_the_daemon_has_started() {
    let fx = Fixture::start(no_watcher(gate_config(false, 3))).await;
    let file = rly_core::daemon_lock_path(fx.repo.path());
    let output = std::process::Command::new("icacls").arg(&file).output();
    let shown = String::from_utf8_lossy(&output.expect("icacls").stdout).into_owned();
    println!("{shown}");
    let label = shown.lines().find(|line| line.contains("Mandatory"));
    let label = label.unwrap_or_else(|| panic!("no label: {shown}"));
    assert!(label.contains("NR"), "it can still be read: {label}");
    // The daemon and its clients read it as before.
    assert!(crate::read_live_daemon_lock(fx.repo.path())
        .expect("read")
        .is_some());
    fx.stop().await;
}
