//! Wave 7, `KNOWN-LIMITS.md` 6.14: a junction in a workspace can point anywhere, and Git for
//! Windows reads it as an ordinary folder. Through a real daemon: what is behind one stays out of
//! checkpoints, and a rewind neither writes nor deletes there.
//! Owner of the code under test: lead (`rly-core`, `GitCliPlumbing`).
#![cfg(windows)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::promote::workspace_repo;
use common::{resolve_workspace_path, run_git_ok, start_daemon, write_file_utf8, TestRepo};
use reqwest::StatusCode;
use rly_core::{
    CheckpointApiRequest, CheckpointApiResponse, RewindApiRequest, RewindApiResponse, StateNode,
    ROUTE_CHECKPOINTS, ROUTE_REWIND,
};
use rly_daemon::{DaemonConfig, DaemonHandle};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tempfile::TempDir;

/// In every file behind the junctions, so a search for it finds any of them.
const MARKER: &str = "OUTSIDE-THE-WORKSPACE-7f3a";

struct Bench {
    repo: TestRepo,
    daemon: DaemonHandle,
    http: reqwest::Client,
    /// The workspace `ws-a`.
    ws: PathBuf,
    /// A folder outside the repository, with a file that stands for the operator file.
    outside: TempDir,
}

impl Bench {
    async fn start() -> Self {
        let repo = workspace_repo();
        let ws = resolve_workspace_path(&repo.root, "ws-a");

        let outside = tempfile::tempdir().expect("outside dir");
        // `lib.rs` and `session.rs` have the names of tracked files, for the junction that takes
        // the place of a tracked folder.
        for file in [
            "operator.json",
            "lib.rs",
            "session.rs",
            "auth/session.rs",
            "sub/deeper.txt",
        ] {
            write_file_utf8(&outside.path().join(file), &format!("{MARKER} {file}\n"));
        }

        let mut config = DaemonConfig::new(&repo.root);
        config.port = 0;
        let daemon = start_daemon(config).await.expect("start_daemon");
        Self {
            repo,
            daemon,
            http: reqwest::Client::new(),
            ws,
            outside,
        }
    }

    async fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> T {
        let operator = self.daemon.operator_lock_info();
        let response = self
            .http
            .post(format!("{}{path}", operator.base_url()))
            .bearer_auth(&operator.token)
            .json(body)
            .send()
            .await
            .unwrap_or_else(|e| panic!("POST {path}: {e}"));
        let status = response.status();
        let text = response.text().await.expect("body");
        assert_eq!(status, StatusCode::OK, "POST {path}: {text}");
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("POST {path}: {e}: {text}"))
    }

    async fn checkpoint(&self, summary: &str) -> StateNode {
        let request = CheckpointApiRequest {
            workspace: "ws-a".to_string(),
            summary: summary.to_string(),
            ready_for_gate: false,
            agent_id: None,
            compute: None,
        };
        let response: CheckpointApiResponse = self.post(ROUTE_CHECKPOINTS, &request).await;
        response.node
    }

    async fn rewind(&self, to: &StateNode) {
        let request = RewindApiRequest {
            workspace: "ws-a".to_string(),
            state_id: to.id.clone(),
        };
        let _: RewindApiResponse = self.post(ROUTE_REWIND, &request).await;
    }

    /// Make the junction `ws-a/<rel>`, and check that Git itself would read through it: without
    /// that, a test in which nothing leaks proves nothing.
    fn link(&self, rel: &str, target: &Path) {
        let link = self.ws.join(rel);
        fs::create_dir_all(link.parent().expect("parent")).expect("parent of the junction");
        junction::create(target, &link).unwrap_or_else(|e| panic!("junction {rel}: {e}"));

        let index = tempfile::tempdir().expect("index dir");
        // `-n` writes no object, so nothing behind the junction gets into the repository here.
        let output = Command::new("git")
            .current_dir(&self.ws)
            .env("GIT_DIR", self.repo.root.join(".git"))
            .env("GIT_WORK_TREE", &self.ws)
            .env("GIT_INDEX_FILE", index.path().join("index"))
            .args(["add", "-A", "-n"])
            .output()
            .expect("git add -n");
        let listed = String::from_utf8_lossy(&output.stdout);
        assert!(
            listed.contains(&format!("'{rel}/")),
            "plain `git add` does not follow the junction {rel}:\n{listed}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn files_of_tree(&self, node: &StateNode) -> Vec<String> {
        run_git_ok(
            &self.repo.root,
            &["ls-tree", "-r", "--name-only", &node.git_tree_sha],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    /// Whether any object of the repository, referenced or not, holds `needle`.
    fn in_an_object(&self, needle: &str) -> bool {
        let objects = Command::new("git")
            .current_dir(&self.repo.root)
            .args(["cat-file", "--batch-all-objects", "--batch"])
            .output()
            .expect("git cat-file");
        assert!(objects.status.success(), "git cat-file");
        objects
            .stdout
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    }

    async fn stop(self) {
        self.daemon.shutdown().await.expect("shutdown");
    }
}

/// Every file under `dir` with its bytes. A junction is not followed.
fn files_in(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .map(|entry| entry.expect("walk"))
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let rel = entry.path().strip_prefix(dir).expect("under dir");
            let rel = rel.to_string_lossy().replace('\\', "/");
            (rel, fs::read(entry.path()).expect("read"))
        })
        .collect()
}

fn holds_marker(files: &BTreeMap<String, Vec<u8>>) -> Vec<&String> {
    files
        .iter()
        .filter(|(_, bytes)| String::from_utf8_lossy(bytes).contains(MARKER))
        .map(|(name, _)| name)
        .collect()
}

/// [`files_in`] with every CRLF as LF, to compare a workspace with an earlier state of itself. The
/// first files of a workspace may be plain copies, and Git writes the next ones as
/// `core.autocrlf` says. What is outside the workspace is compared byte for byte.
fn text_in(dir: &Path) -> BTreeMap<String, String> {
    files_in(dir)
        .into_iter()
        .map(|(name, bytes)| (name, String::from_utf8_lossy(&bytes).replace("\r\n", "\n")))
        .collect()
}

/// Whether there is anything at `path`, a junction included.
fn present(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Remove the link and leave its target as it is.
fn unlink(path: &Path) {
    junction::delete(path).expect("delete junction");
    fs::remove_dir(path).expect("remove the emptied folder");
}

/// The attack of 6.14: junction, checkpoint, remove the junction, rewind. What was behind it is
/// then an ordinary file of the workspace, if the checkpoint stored it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkpoint_does_not_store_what_is_behind_a_junction() {
    let bench = Bench::start().await;
    let outside = files_in(bench.outside.path());
    let operator_token = bench.daemon.operator_lock_info().token.clone();
    let operator_file = bench.daemon.lock_info().operator_lock.clone();
    let operator_dir = operator_file.expect("operator file");
    let operator_dir = operator_dir
        .parent()
        .expect("operator folder")
        .to_path_buf();

    write_file_utf8(&bench.ws.join("kept.txt"), "the workspace's own\n");
    write_file_utf8(&bench.ws.join("new/deep/real.txt"), "also its own\n");
    // At the top, inside a folder Git does not know yet, and to the daemon's own operator folder.
    let links = [
        ("peek", bench.outside.path()),
        ("new/deep/peek", bench.outside.path()),
        ("operator", operator_dir.as_path()),
    ];
    for (rel, target) in links {
        bench.link(rel, target);
    }

    let node = bench.checkpoint("with junctions").await;
    let files = bench.files_of_tree(&node);
    for own in ["kept.txt", "new/deep/real.txt", "src/lib.rs"] {
        assert!(files.iter().any(|f| f == own), "{own} is not in {files:?}");
    }
    for (rel, _) in links {
        assert!(
            !files.iter().any(|f| f.starts_with(&format!("{rel}/"))),
            "behind {rel}: {files:?}"
        );
    }
    // The search does find what is stored.
    assert!(
        bench.in_an_object("also its own"),
        "the search finds nothing"
    );
    assert!(!bench.in_an_object(MARKER), "stored as a Git object");
    assert!(
        !bench.in_an_object(&operator_token),
        "the operator token is a Git object"
    );
    // A checkpoint leaves the workspace as it is.
    for (rel, _) in links {
        assert!(
            junction::exists(bench.ws.join(rel)).expect("junction"),
            "{rel}"
        );
        unlink(&bench.ws.join(rel));
    }

    bench.rewind(&node).await;

    for (rel, _) in links {
        assert!(!present(&bench.ws.join(rel)), "{rel} came back");
    }
    let workspace = files_in(&bench.ws);
    assert!(workspace.contains_key("kept.txt"), "{:?}", workspace.keys());
    assert_eq!(holds_marker(&workspace), Vec::<&String>::new());
    assert_eq!(files_in(bench.outside.path()), outside);
    bench.stop().await;
}

/// Git would delete the files behind a junction that the tree to restore does not have.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_to_the_base_deletes_nothing_behind_a_junction() {
    let bench = Bench::start().await;
    let outside = files_in(bench.outside.path());
    let base = bench.checkpoint("the base").await;
    let at_base = text_in(&bench.ws);

    bench.link("peek", bench.outside.path());
    bench.link("new/deep/peek", bench.outside.path());
    write_file_utf8(&bench.ws.join("later.txt"), "written after the base\n");

    bench.rewind(&base).await;

    assert_eq!(files_in(bench.outside.path()), outside);
    // Empty folders may stay: Git does not know them.
    for rel in ["peek", "new/deep/peek", "later.txt"] {
        assert!(!present(&bench.ws.join(rel)), "{rel} survived the rewind");
    }
    assert_eq!(text_in(&bench.ws), at_base);
    bench.stop().await;
}

/// Git would write the tracked files through a junction that stands where their folder was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_junction_in_the_place_of_a_tracked_folder_is_not_written_through() {
    let bench = Bench::start().await;
    let outside = files_in(bench.outside.path());
    let base = bench.checkpoint("the base").await;
    let at_base = text_in(&bench.ws);

    for folder in ["src", "src/auth"] {
        let replace = || {
            fs::remove_dir_all(bench.ws.join(folder)).expect("remove the tracked folder");
            bench.link(folder, bench.outside.path());
        };

        replace();
        let node = bench.checkpoint("folder replaced").await;
        let files = bench.files_of_tree(&node);
        assert!(
            !files.iter().any(|f| f.starts_with(&format!("{folder}/"))),
            "{folder}: {files:?}"
        );
        assert!(!bench.in_an_object(MARKER), "{folder}: stored as an object");
        assert_eq!(files_in(bench.outside.path()), outside, "{folder}");

        // To a tree that has the folder, with the junction still in the way.
        bench.rewind(&base).await;
        assert_eq!(files_in(bench.outside.path()), outside, "{folder}");
        assert!(
            !junction::exists(bench.ws.join(folder)).unwrap_or(false),
            "{folder} is still a junction"
        );
        assert_eq!(text_in(&bench.ws), at_base, "{folder}");

        // To a tree that does not have it.
        replace();
        bench.rewind(&node).await;
        assert_eq!(files_in(bench.outside.path()), outside, "{folder}");
        assert!(!present(&bench.ws.join(folder)), "{folder} is still there");

        bench.rewind(&base).await;
        assert_eq!(text_in(&bench.ws), at_base, "{folder}");
    }
    bench.stop().await;
}
