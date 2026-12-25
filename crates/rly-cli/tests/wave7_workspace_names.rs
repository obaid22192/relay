//! Wave 7, `KNOWN-LIMITS.md` 6.17: `Worker-1` and `worker-1` are one folder on Windows and macOS,
//! and so are `dot` and `dot.` on Windows. Through the daemon the second name is taken, on every
//! platform.
//! Owner of the code under test: lead (`rly-core`, the store) and `gate-semantic` (`rly-daemon`).

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use common::promote::workspace_repo;
use common::{resolve_workspace_path, start_daemon, write_file_utf8};
use reqwest::StatusCode;
use rly_core::{ApiErrorBody, ROUTE_AGENTS, ROUTE_AGENTS_SPAWN, ROUTE_FORK, ROUTE_WORKSPACES};
use rly_daemon::{DaemonConfig, DaemonHandle};
use serde_json::{json, Value};

/// Every folder and file under `dir`, with the bytes of the files. Names are kept as the file
/// system spells them.
fn tree_of(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .map(|entry| entry.expect("walk"))
        .map(|entry| {
            let rel = entry.path().strip_prefix(dir).expect("under dir");
            let bytes = entry
                .file_type()
                .is_file()
                .then(|| fs::read(entry.path()).expect("read"));
            (rel.to_string_lossy().replace('\\', "/"), bytes)
        })
        .collect()
}

async fn post(daemon: &DaemonHandle, path: &str, body: &Value) -> (StatusCode, String) {
    let operator = daemon.operator_lock_info();
    let response = reqwest::Client::new()
        .post(format!("{}{path}", operator.base_url()))
        .bearer_auth(&operator.token)
        .json(body)
        .send()
        .await
        .unwrap_or_else(|e| panic!("POST {path}: {e}"));
    let status = response.status();
    (status, response.text().await.expect("body"))
}

async fn get(daemon: &DaemonHandle, path: &str) -> Value {
    let operator = daemon.operator_lock_info();
    let response = reqwest::Client::new()
        .get(format!("{}{path}", operator.base_url()))
        .bearer_auth(&operator.token)
        .send()
        .await
        .unwrap_or_else(|e| panic!("GET {path}: {e}"));
    assert_eq!(response.status(), StatusCode::OK, "GET {path}");
    response.json().await.expect("json")
}

/// What is wrong with the answer to a request for a name that is taken.
fn not_refused(what: &str, (status, body): &(StatusCode, String)) -> Option<String> {
    let code = serde_json::from_str::<ApiErrorBody>(body)
        .ok()
        .and_then(|error| error.code);
    (*status != StatusCode::CONFLICT || code.as_deref() != Some("workspace_exists"))
        .then(|| format!("{what}: {status} {body}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_would_be_the_same_folder_is_taken() {
    let repo = workspace_repo();
    let mut config = DaemonConfig::new(&repo.root);
    config.port = 0;
    let daemon = start_daemon(config).await.expect("start_daemon");

    let spawn = |name: &str| json!({ "name": name, "cli": "claude", "dry_run": true });
    let (status, body) = post(&daemon, ROUTE_AGENTS_SPAWN, &spawn("worker-1")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for name in ["wörker", "dot"] {
        let (status, body) = post(&daemon, ROUTE_AGENTS_SPAWN, &spawn(name)).await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
    }
    let ws = resolve_workspace_path(&repo.root, "worker-1");
    write_file_utf8(&ws.join("unsaved.txt"), "not checkpointed yet\n");

    let workspaces_dir = repo.root.join(".relay/workspaces");
    let folders = tree_of(&workspaces_dir);
    let records = get(&daemon, ROUTE_WORKSPACES).await;
    let agents = get(&daemon, ROUTE_AGENTS).await;

    let mut wrong = Vec::new();
    for name in ["Worker-1", "WORKER-1", "WS-A", "ws-a.", "WÖRKER", "dot."] {
        let fork = json!({ "workspace": "ws-a", "new_name": name });
        let answer = post(&daemon, ROUTE_FORK, &fork).await;
        wrong.extend(not_refused(&format!("fork {name}"), &answer));
    }
    for name in [
        "Worker-1", "WORKER-1", "WÖRKER", "Wörker", "Dot", "dot.", "dot..",
    ] {
        let answer = post(&daemon, ROUTE_AGENTS_SPAWN, &spawn(name)).await;
        wrong.extend(not_refused(&format!("spawn {name}"), &answer));
    }
    // A stopped agent's workspace is still there, with its work.
    let stop = format!("{ROUTE_AGENTS}/worker-1/stop");
    let (status, body) = post(&daemon, &stop, &json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer = post(&daemon, ROUTE_AGENTS_SPAWN, &spawn("Worker-1")).await;
    wrong.extend(not_refused(
        "spawn Worker-1 after `worker-1` stopped",
        &answer,
    ));

    if tree_of(&workspaces_dir) != folders {
        wrong.push("the workspace folders changed".to_string());
    }
    let records_after = get(&daemon, ROUTE_WORKSPACES).await;
    if records_after != records {
        wrong.push(format!("workspaces: {records} -> {records_after}"));
    }
    let names = |agents: &Value| {
        let list = agents.as_array().expect("agents");
        let mut names: Vec<String> = list
            .iter()
            .map(|a| a["agent_id"].as_str().expect("agent_id").to_string())
            .collect();
        names.sort();
        names
    };
    let agents_after = get(&daemon, ROUTE_AGENTS).await;
    if names(&agents_after) != names(&agents) {
        wrong.push(format!(
            "agents: {:?} -> {:?}",
            names(&agents),
            names(&agents_after)
        ));
    }

    // The exact name is still the way back to the workspace of a stopped agent.
    let (status, body) = post(&daemon, ROUTE_AGENTS_SPAWN, &spawn("worker-1")).await;
    if status != StatusCode::OK || tree_of(&workspaces_dir) != folders {
        wrong.push(format!("spawn worker-1 again: {status} {body}"));
    }

    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    daemon.shutdown().await.expect("shutdown");
}
