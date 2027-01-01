//! Wave 8, the Linux and macOS counterpart of `wave7_junction.rs` (`KNOWN-LIMITS.md` 6.14): a
//! symbolic link in a workspace can point anywhere. Through a real daemon: what is behind one stays
//! out of checkpoints, and a rewind or materialize removes the link and writes and deletes nothing
//! behind it.
//!
//! One difference from a junction: Git knows a symbolic link. A checkpoint stores the link itself
//! (mode 120000, the path it names), so a rewind to that checkpoint makes the link again.
//! Owner of the code under test: lead (`rly-core`, `GitCliPlumbing`).
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::promote::workspace_repo;
use common::{resolve_workspace_path, run_git_ok, start_daemon, write_file_utf8, TestRepo};
use reqwest::StatusCode;
use rly_core::{
    CheckpointApiRequest, CheckpointApiResponse, GitCliPlumbing, GitPlumbing, RewindApiRequest,
    RewindApiResponse, StateNode, ROUTE_CHECKPOINTS, ROUTE_REWIND,
};
use rly_daemon::{DaemonConfig, DaemonHandle};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tempfile::TempDir;

/// In every file behind the links, so a search for it finds any of them.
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
        // `lib.rs` and `session.rs` have the names of tracked files, for the link that takes the
        // place of a tracked folder.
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

    /// Make the link `ws-a/<rel>`, and check that a program reads through it to `target`: without
    /// that, a test in which nothing leaks proves nothing.
    fn link(&self, rel: &str, target: &Path) {
        let link = self.ws.join(rel);
        fs::create_dir_all(link.parent().expect("parent")).expect("parent of the link");
        symlink(target, &link).unwrap_or_else(|e| panic!("symlink {rel}: {e}"));
        let through = fs::read_dir(&link)
            .unwrap_or_else(|e| panic!("read through {rel}: {e}"))
            .count();
        assert!(through > 0, "nothing behind {rel}");
    }

    /// `(mode, path)` of every entry of the checkpoint's tree.
    fn entries_of_tree(&self, node: &StateNode) -> Vec<(String, String)> {
        run_git_ok(&self.repo.root, &["ls-tree", "-r", &node.git_tree_sha])
            .lines()
            .map(|line| {
                let (meta, path) = line.split_once('\t').expect("ls-tree line");
                let mode = meta.split(' ').next().expect("mode");
                (mode.to_string(), path.to_string())
            })
            .collect()
    }

    /// The link `rel` is in the checkpoint as a link, and nothing is under it.
    fn assert_stored_as_link(&self, node: &StateNode, rel: &str) {
        let entries = self.entries_of_tree(node);
        assert!(
            entries.contains(&("120000".to_string(), rel.to_string())),
            "{rel} is not a link in {entries:?}"
        );
        assert!(
            !entries
                .iter()
                .any(|(_, path)| path.starts_with(&format!("{rel}/"))),
            "behind {rel}: {entries:?}"
        );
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

/// Every file under `dir` with its bytes. A symbolic link is not followed and is no file.
fn files_in(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .map(|entry| entry.expect("walk"))
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let rel = entry.path().strip_prefix(dir).expect("under dir");
            let rel = rel.to_string_lossy().into_owned();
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

/// [`files_in`] as text, to compare a workspace with an earlier state of itself.
fn text_in(dir: &Path) -> BTreeMap<String, String> {
    files_in(dir)
        .into_iter()
        .map(|(name, bytes)| (name, String::from_utf8_lossy(&bytes).replace("\r\n", "\n")))
        .collect()
}

/// Whether there is anything at `path`, a link included.
fn present(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// The attack of 6.14: link, checkpoint, remove the link, rewind. What was behind it would then be
/// an ordinary file of the workspace, if the checkpoint had stored it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkpoint_does_not_store_what_is_behind_a_symlink() {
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

    let node = bench.checkpoint("with links").await;
    let entries = bench.entries_of_tree(&node);
    for own in ["kept.txt", "new/deep/real.txt", "src/lib.rs"] {
        assert!(
            entries.iter().any(|(_, path)| path == own),
            "{own} is not in {entries:?}"
        );
    }
    for (rel, _) in links {
        bench.assert_stored_as_link(&node, rel);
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
        assert!(is_link(&bench.ws.join(rel)), "{rel}");
        fs::remove_file(bench.ws.join(rel)).expect("remove the link");
    }

    bench.rewind(&node).await;

    // The links come back as links, and no file of the workspace holds what is behind them.
    for (rel, target) in links {
        let link = bench.ws.join(rel);
        assert!(is_link(&link), "{rel} is no link");
        assert_eq!(fs::read_link(&link).expect("read_link"), target, "{rel}");
    }
    let workspace = files_in(&bench.ws);
    assert!(workspace.contains_key("kept.txt"), "{:?}", workspace.keys());
    assert_eq!(holds_marker(&workspace), Vec::<&String>::new());
    assert_eq!(files_in(bench.outside.path()), outside);
    bench.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_to_the_base_deletes_nothing_behind_a_symlink() {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_symlink_in_the_place_of_a_tracked_folder_is_not_written_through() {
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
        bench.assert_stored_as_link(&node, folder);
        assert!(!bench.in_an_object(MARKER), "{folder}: stored as an object");
        assert_eq!(files_in(bench.outside.path()), outside, "{folder}");

        // To a tree that has the folder, with the link still in the way.
        bench.rewind(&base).await;
        assert_eq!(files_in(bench.outside.path()), outside, "{folder}");
        assert!(!is_link(&bench.ws.join(folder)), "{folder} is still a link");
        assert_eq!(text_in(&bench.ws), at_base, "{folder}");

        // To a tree that has the link where the folder is.
        bench.rewind(&node).await;
        assert_eq!(files_in(bench.outside.path()), outside, "{folder}");
        assert!(is_link(&bench.ws.join(folder)), "{folder} is no link");

        bench.rewind(&base).await;
        assert_eq!(files_in(bench.outside.path()), outside, "{folder}");
        assert_eq!(text_in(&bench.ws), at_base, "{folder}");
    }
    bench.stop().await;
}

/// The tree has a path where an ignored link now is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_does_not_reach_through_an_ignored_symlink_where_the_tree_has_a_path() {
    for tree_has_a_file_at_x in [false, true] {
        let bench = Bench::start().await;
        let outside = files_in(bench.outside.path());
        let x = bench.ws.join("x");

        if tree_has_a_file_at_x {
            write_file_utf8(&x, "a file\n");
        } else {
            write_file_utf8(&x.join("evil.txt"), "the agent's\n");
        }
        let with_x = bench.checkpoint("with x").await;

        if tree_has_a_file_at_x {
            fs::remove_file(&x).expect("remove x");
        } else {
            fs::remove_dir_all(&x).expect("remove x");
        }
        write_file_utf8(&bench.ws.join(".gitignore"), "x\ntarget/\n");
        bench.checkpoint("x is ignored").await;
        bench.link("x", bench.outside.path());

        bench.rewind(&with_x).await;

        assert_eq!(files_in(bench.outside.path()), outside);
        assert!(!is_link(&x), "x is still a link");
        if tree_has_a_file_at_x {
            assert_eq!(fs::read_to_string(&x).expect("x"), "a file\n");
        } else {
            assert!(x.join("evil.txt").is_file());
        }
        bench.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_materialize_removes_a_symlink_and_not_what_it_points_to() {
    let bench = Bench::start().await;
    let outside = files_in(bench.outside.path());
    let base = bench.checkpoint("the base").await;
    let at_base = text_in(&bench.ws);

    fs::remove_dir_all(bench.ws.join("src")).expect("remove the tracked folder");
    bench.link("src", bench.outside.path());
    bench.link("peek", bench.outside.path());

    let git = GitCliPlumbing::new(&bench.repo.root).expect("plumbing");
    git.materialize_tree("ws-a", &bench.ws, &base.git_tree_sha)
        .expect("materialize");

    assert_eq!(files_in(bench.outside.path()), outside);
    assert!(!is_link(&bench.ws.join("src")), "src is still a link");
    assert!(!present(&bench.ws.join("peek")), "peek survived");
    assert_eq!(text_in(&bench.ws), at_base);
    bench.stop().await;
}
