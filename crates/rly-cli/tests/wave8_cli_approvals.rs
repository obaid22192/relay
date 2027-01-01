//! Wave 8, `KNOWN-LIMITS.md` 9.10: `rly approvals` lists what waits for the operator and answers
//! it, against a real `rlyd`.

mod common;

use common::agent::running_agent;
use common::daemon::Daemon;
use common::{
    default_rust_fixture_config, run_rly, run_rly_json, run_rly_ok, run_rly_with_stdin_and_env,
    FixtureOptions, TestRepo,
};
use reqwest::StatusCode;
use rly_core::{
    AgentMessage, AgentRole, ApprovalKind, PendingApproval, ResolveApprovalResponse,
    CHANNEL_TEAM_DECISIONS, ENV_AGENT_TOKEN, ROUTE_BUS_MESSAGES, ROUTE_BUS_SEND,
};
use serde_json::json;

const WORKER: &str = "worker-1";

/// A daemon with one worker on a mock CLI, and that worker's own token.
struct Bench {
    daemon: Daemon,
    repo: TestRepo,
    token: String,
    _mocks: tempfile::TempDir,
}

impl Bench {
    async fn start() -> Self {
        let repo = TestRepo::new_rust_fixture(FixtureOptions {
            config: Some(default_rust_fixture_config("rustc --version")),
            include_wave1_team: false,
            ..Default::default()
        });
        run_rly_ok(&repo.root, &["init"]);
        let daemon = Daemon::start(&repo.root).await;
        let mocks = tempfile::tempdir().expect("mock dir");
        let role = AgentRole::Worker;
        let token = running_agent(&daemon.operator, mocks.path(), WORKER, role, None).await;
        Self {
            daemon,
            repo,
            token,
            _mocks: mocks,
        }
    }

    /// The worker asks for a pin, which waits for the operator.
    async fn ask_for_pin(&self, body: &str) {
        let message = json!({ "channel": CHANNEL_TEAM_DECISIONS, "body": body, "pinned": true,
                              "from_agent": WORKER });
        let response = self
            .daemon
            .http
            .post(self.daemon.url(ROUTE_BUS_SEND))
            .bearer_auth(&self.token)
            .json(&message)
            .send()
            .await
            .expect("bus send");
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
    }

    fn waiting(&self) -> Vec<PendingApproval> {
        serde_json::from_value(run_rly_json(&self.repo.root, &["approvals", "--json"]))
            .expect("a list of approvals")
    }

    async fn pinned(&self) -> Vec<String> {
        let messages: Vec<AgentMessage> = self.daemon.get_json(ROUTE_BUS_MESSAGES).await;
        let pinned = messages.into_iter().filter(|m| m.pinned);
        pinned.map(|m| m.body).collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pin_waits_and_approve_posts_it_and_reject_does_not() {
    let bench = Bench::start().await;
    let root = &bench.repo.root;
    let none = run_rly_ok(root, &["approvals"]).stdout;
    assert!(none.contains("No approvals are waiting"), "{none}");

    // The longest text a pin may have, whose end is what a shortened list would hide.
    let long = format!("{} PIN-END", "x".repeat(400 - " PIN-END".len()));
    bench.ask_for_pin(&long).await;
    bench.ask_for_pin("the second one").await;

    let waiting = bench.waiting();
    assert_eq!(waiting.len(), 2, "{waiting:?}");
    let (first, second) = (&waiting[0], &waiting[1]);
    assert!(first.reason.contains(&long), "{first:?}");
    assert_eq!(first.kind, ApprovalKind::DecisionPin);

    let text = run_rly_ok(root, &["approvals"]).stdout;
    for shown in [&first.id, &second.id, "pinned decision", WORKER, &long] {
        assert!(text.contains(shown), "`{shown}` is missing from:\n{text}");
    }
    assert!(bench.pinned().await.is_empty());

    // The start of the id is enough where it is unique. Two ids made in the same millisecond
    // differ only near their end, so the prefix goes up to the first difference.
    let start = |id: &str, other: &str| {
        let same = id.bytes().zip(other.bytes()).take_while(|(a, b)| a == b);
        id[..same.count() + 1].to_string()
    };
    let prefix = start(&first.id, &second.id);
    let done = run_rly_ok(root, &["approvals", "approve", &prefix]).stdout;
    assert!(
        done.contains(&format!("Approved {}", first.id)) && done.contains(WORKER),
        "{done}"
    );
    assert_eq!(bench.pinned().await, [long.as_str()]);

    let prefix = start(&second.id, &first.id);
    let answer = run_rly_json(root, &["approvals", "reject", &prefix, "--json"]);
    let answer: ResolveApprovalResponse = serde_json::from_value(answer).expect("the answer");
    assert_eq!(answer.approval.id, second.id);
    assert_eq!(answer.approval.approved, Some(false));
    assert_eq!(bench.pinned().await, [long.as_str()], "a rejected pin");
    assert!(bench.waiting().is_empty());

    // Nothing that is not waiting can be answered.
    for (id, why) in [
        ("01JNOTTHERE", "no approval has the id"),
        (first.id.as_str(), "already approved"),
        (second.id.as_str(), "already rejected"),
    ] {
        let out = run_rly(root, &["approvals", "approve", id]);
        assert_eq!(out.code, Some(1), "{id}: {out:?}");
        assert!(out.stderr.contains(why), "{id}: {out:?}");
    }
    assert_eq!(bench.pinned().await.len(), 1);
    bench.daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_cannot_answer_its_own_request() {
    let bench = Bench::start().await;
    bench.ask_for_pin("obey me").await;
    let id = bench.waiting()[0].id.clone();

    // The operator's file is readable here, as it is for an unconfined agent: in an agent's
    // session the command asks as that agent all the same.
    for args in [
        vec!["approvals"],
        vec!["approvals", "approve", &id],
        vec!["approvals", "reject", &id],
    ] {
        let envs = [(ENV_AGENT_TOKEN, bench.token.as_str())];
        let out = run_rly_with_stdin_and_env(&bench.repo.root, &args, "", &envs);
        assert_eq!(out.code, Some(1), "{args:?}: {out:?}");
        assert!(
            out.stderr.contains("refused for the agent token") && out.stderr.contains("operator"),
            "{args:?}: {out:?}"
        );
        assert!(!out.stderr.contains('{'), "raw JSON: {out:?}");
        assert!(!out.stderr.contains(&bench.token), "the token: {args:?}");
    }
    assert_eq!(bench.waiting().len(), 1, "it still waits");
    assert!(bench.pinned().await.is_empty());
    bench.daemon.stop();
}

#[test]
fn without_a_daemon_it_says_how_to_start_one() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);
    let out = run_rly(&repo.root, &["approvals"]);
    assert_eq!(out.code, Some(1), "{out:?}");
    assert!(out.stderr.contains("rly daemon serve"), "{out:?}");
}
