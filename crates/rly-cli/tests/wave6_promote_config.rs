//! Wave 6: promote does not take a change to Relay's own configuration (`relay.toml`,
//! `.relay/teams/`) unless `--allow-config-change` is given (`KNOWN-LIMITS.md` 2.17).
//! Owners of the code under test: `vcs-core` (`rly-gate`), `cli-tui` (the flag), `gate-semantic`
//! (the `409`).

mod common;

use std::collections::BTreeSet;
use std::fs;

use common::daemon::Daemon;
use common::promote::{files_of, ready_and_gate, rev, ws_file};
use common::{
    fast_rust_verify_cmd, git_status_porcelain, latest_state_for_workspace, run_git_ok, run_rly,
    run_rly_ok, write_file_utf8, TestRepo,
};
use reqwest::StatusCode;
use rly_core::{
    ApiErrorBody, JsonRpcRequest, JsonRpcResponse, PromoteApiRequest, RelayConfig,
    VerificationConfig, ROUTE_PROMOTE, ROUTE_RPC, RPC_PROMOTE,
};
use serde_json::json;

const EXISTING_TEAM: &str = ".relay/teams/squad.toml";
const NEW_TEAM: &str = ".relay/teams/extra.toml";
const TEAM: &str = "[team]\nname = \"squad\"\ndescription = \"committed\"\nmode = \"supervised\"\n";

#[derive(Debug, Clone, Copy)]
enum Change {
    EditRelayToml,
    AddTeam,
    DeleteTeam,
}

impl Change {
    fn path(self) -> &'static str {
        match self {
            Change::EditRelayToml => "relay.toml",
            Change::AddTeam => NEW_TEAM,
            Change::DeleteTeam => EXISTING_TEAM,
        }
    }

    fn make(self, repo: &TestRepo) {
        let file = ws_file(&repo.root, self.path());
        match self {
            Change::EditRelayToml => {
                let text = fs::read_to_string(&file).expect("relay.toml");
                write_file_utf8(&file, &format!("{text}\n# changed by an agent\n"));
            }
            Change::AddTeam => write_file_utf8(&file, &TEAM.replace("squad", "extra")),
            Change::DeleteTeam => fs::remove_file(&file).expect("delete the blueprint"),
        }
    }
}

/// `ws-a` made `changes` next to an ordinary file, and the gate integrated all of it.
fn repo_with(changes: &[Change]) -> TestRepo {
    let repo = TestRepo::new_rust_session_fixture(RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
        },
        ..Default::default()
    });
    write_file_utf8(&repo.root.join(EXISTING_TEAM), TEAM);
    run_git_ok(&repo.root, &["add", "-A"]);
    run_git_ok(&repo.root, &["commit", "-m", "chore: add a team"]);
    run_rly_ok(&repo.root, &["init"]);
    run_rly_ok(
        &repo.root,
        &[
            "ws", "create", "ws-a", "--agent", "worker-a", "--cli", "claude",
        ],
    );
    for change in changes {
        change.make(&repo);
    }
    write_file_utf8(&ws_file(&repo.root, "FEATURE.md"), "from the worker\n");
    ready_and_gate(&repo.root, "change configuration");
    let state = latest_state_for_workspace(&repo.root, "ws-a");
    assert!(state.verification.is_integrated(), "{state:?}");
    repo
}

/// Everything a promote could move.
fn canonical(repo: &TestRepo) -> (String, String, String, String) {
    (
        rev(&repo.root, "HEAD"),
        rev(&repo.root, "refs/heads/main"),
        git_status_porcelain(&repo.root),
        fs::read_to_string(repo.root.join("relay.toml")).expect("relay.toml"),
    )
}

/// The paths a refusal lists. Only this part of it counts: the advice that follows names
/// `relay.toml` itself, in the command that shows the change.
fn listed_paths(refusal: &str) -> BTreeSet<String> {
    let refusal = refusal.replace('\\', "/");
    let (list, _advice) = refusal
        .split_once("Relay's configuration: ")
        .and_then(|(_, rest)| rest.split_once(". Nothing was changed"))
        .unwrap_or_else(|| panic!("no list of refused paths in: {refusal}"));
    list.split(", ").map(str::to_string).collect()
}

fn paths_of(changes: &[Change]) -> BTreeSet<String> {
    changes.iter().map(|c| c.path().to_string()).collect()
}

/// `rly promote` fails, names exactly the configuration paths and changes nothing.
fn assert_cli_refuses(repo: &TestRepo, changes: &[Change]) {
    let before = canonical(repo);
    let out = run_rly(&repo.root, &["promote"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert!(!out.status.success(), "promoted {changes:?}:\n{said}");
    assert_eq!(listed_paths(&said), paths_of(changes), "{said}");
    assert_eq!(canonical(repo), before);
}

/// `rly promote --allow-config-change` commits the changes and the ordinary file.
fn assert_flag_lands(repo: &TestRepo, changes: &[Change]) {
    let head = rev(&repo.root, "HEAD");
    run_rly_ok(&repo.root, &["promote", "--allow-config-change"]);
    assert_ne!(rev(&repo.root, "HEAD"), head);
    assert!(files_of(&repo.root, "HEAD").contains(&"FEATURE.md".to_string()));
    // Without `--no-renames`, a deleted blueprint and a similar new one show as one rename.
    let changed = run_git_ok(
        &repo.root,
        &["diff", "--no-renames", "--name-only", &head, "HEAD"],
    );
    for change in changes {
        assert!(
            changed.lines().any(|line| line == change.path()),
            "{} is not in the commit:\n{changed}",
            change.path()
        );
    }
}

#[test]
fn each_kind_of_configuration_change_is_refused_without_the_flag() {
    for change in [Change::EditRelayToml, Change::AddTeam, Change::DeleteTeam] {
        let repo = repo_with(&[change]);
        assert_cli_refuses(&repo, &[change]);
        assert_flag_lands(&repo, &[change]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_daemon_refuses_too_and_the_flag_lands_it() {
    let changes = [Change::EditRelayToml, Change::AddTeam, Change::DeleteTeam];
    let repo = repo_with(&changes);
    let daemon = Daemon::start(&repo.root).await;
    let before = canonical(&repo);
    assert_cli_refuses(&repo, &changes);

    let response = daemon
        .post(ROUTE_PROMOTE, &PromoteApiRequest::default())
        .await;
    let status = response.status();
    let body = response.text().await.expect("body");
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let error: ApiErrorBody = serde_json::from_str(&body).expect("error body");
    assert_eq!(listed_paths(&error.error), paths_of(&changes), "{body}");

    let rpc: JsonRpcResponse = daemon
        .post_json(
            ROUTE_RPC,
            &JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(1),
                method: RPC_PROMOTE.to_string(),
                params: json!({}),
            },
        )
        .await;
    let error = rpc.error.expect("promote over RPC must fail");
    assert_eq!(
        listed_paths(&error.message),
        paths_of(&changes),
        "{error:?}"
    );
    assert_eq!(canonical(&repo), before);

    assert_flag_lands(&repo, &changes);
    daemon.stop();
}
