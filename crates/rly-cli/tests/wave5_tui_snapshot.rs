//! `rly tui --snapshot` against a real `rlyd`: one frame, printed as plain text. Asserts on the
//! facts an operator needs to see, not on the layout.

mod common;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::daemon::Daemon;
use common::{
    fast_rust_verify_cmd, resolve_workspace_path, rly_bin, run_rly_json, run_rly_ok,
    write_file_utf8, TestRepo,
};
use rly_core::{
    save_team_blueprint, AgentRole, ContextPolicy, EffortLevel, GateAutomationConfig,
    GovernanceMode, RelayConfig, StateNode, TeamAgentSpec, TeamBlueprint, TeamMeta, TeamUpRequest,
    TeamUpResponse, VerificationConfig, ROUTE_TEAMS_UP,
};

const SIZES: [(&str, &str); 2] = [("120", "40"), ("80", "24")];

fn repo() -> TestRepo {
    let repo = TestRepo::new_rust_session_fixture(RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
        },
        gate: GateAutomationConfig {
            auto_run: false,
            self_heal: false,
            max_self_heal_attempts: 3,
        },
        ..Default::default()
    });
    run_rly_ok(&repo.root, &["init"]);
    repo
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// `rly tui <args>` with no terminal. It must end by itself.
fn tui(root: &Path, args: &[&str]) -> Run {
    let out = tempfile::NamedTempFile::new().expect("stdout file");
    let err = tempfile::NamedTempFile::new().expect("stderr file");
    let mut child = Command::new(rly_bin())
        .arg("tui")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out.reopen().expect("stdout")))
        .stderr(Stdio::from(err.reopen().expect("stderr")))
        .spawn()
        .expect("spawn rly tui");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("`rly tui {args:?}` did not exit");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    Run {
        code: status.code(),
        stdout: std::fs::read_to_string(out.path()).unwrap_or_default(),
        stderr: std::fs::read_to_string(err.path()).unwrap_or_default(),
    }
}

/// One frame of the given size.
fn snapshot(root: &Path, (width, height): (&str, &str)) -> String {
    let run = tui(root, &["--snapshot", "--width", width, "--height", height]);
    assert_eq!(run.code, Some(0), "{width}x{height}: {}", run.stderr);
    let frame = run.stdout;
    assert!(
        !frame.contains('\u{1b}'),
        "{width}x{height}: a snapshot is plain text:\n{frame:?}"
    );
    let columns: usize = width.parse().expect("width");
    let rows: usize = height.parse().expect("height");
    let lines: Vec<&str> = frame.lines().collect();
    assert!(
        lines.len() <= rows && lines.iter().all(|l| l.chars().count() <= columns),
        "{width}x{height}: the frame does not fit:\n{frame}"
    );
    frame
}

/// The short form `rly log` uses. Anything shorter is only the time, which states made within a
/// second of each other share.
fn shows_state(frame: &str, id: &str) -> bool {
    frame.contains(&id[..12])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_of_an_empty_daemon_says_so() {
    let repo = repo();
    let daemon = Daemon::start(&repo.root).await;
    for size in SIZES {
        let frame = snapshot(&repo.root, size);
        let lower = frame.to_lowercase();
        assert!(lower.contains("no agent"), "{size:?}:\n{frame}");
    }

    // The default size is 120x40.
    let run = tui(&repo.root, &["--snapshot"]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.lines().any(|l| l.chars().count() > 80),
        "{}",
        run.stdout
    );
    daemon.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_shows_agents_states_and_verification() {
    let repo = repo();
    let agent = |name: &str, cli: &str, model: &str| TeamAgentSpec {
        name: name.to_string(),
        role: AgentRole::Worker,
        cli: cli.to_string(),
        default_model: model.to_string(),
        default_effort: EffortLevel::Low,
        can_spawn: false,
        can_adjust_compute: false,
        persistent: false,
        context_policy: Some(ContextPolicy {
            warn_at: 0.90,
            compact_at: 0.95,
            strategy: "manual".to_string(),
        }),
        permission_mode: None,
    };
    save_team_blueprint(
        &repo.root,
        "w5-tui",
        &TeamBlueprint {
            team: TeamMeta {
                name: "w5-tui".to_string(),
                description: "Wave 5 QA".to_string(),
                mode: GovernanceMode::Autonomous,
            },
            agents: vec![
                agent("ada", "claude", "sonnet"),
                agent("bob", "agy", "gemini-4-neon-low"),
            ],
        },
    )
    .expect("save blueprint");

    let daemon = Daemon::start(&repo.root).await;
    let team: TeamUpResponse = daemon
        .post_json(
            ROUTE_TEAMS_UP,
            &TeamUpRequest {
                team_name: "w5-tui".to_string(),
                initial_objective: None,
                cli_binary_overrides: Default::default(),
                // Registers the agents and their workspaces; no CLI is started.
                dry_run: true,
            },
        )
        .await;
    let workspace = |name: &str| {
        team.agents
            .iter()
            .find(|a| a.agent_id == name)
            .unwrap_or_else(|| panic!("no agent {name}"))
            .workspace_id
            .clone()
    };
    let checkpoint = |ws: &str, file: &str, content: &str, summary: &str| -> StateNode {
        write_file_utf8(&resolve_workspace_path(&repo.root, ws).join(file), content);
        serde_json::from_value(run_rly_json(
            &repo.root,
            &["checkpoint", ws, "-m", summary, "--ready", "--json"],
        ))
        .expect("state node")
    };
    let ada = workspace("ada");
    let bob = workspace("bob");

    let integrated = checkpoint(&ada, "ONE.md", "one\n", "first note");
    run_rly_ok(&repo.root, &["gate", "run"]);
    let failed = checkpoint(&bob, "src/unrelated.rs", "pub const = ;\n", "syntax error");
    run_rly_ok(&repo.root, &["gate", "run"]);
    let queued = checkpoint(&ada, "TWO.md", "two\n", "second note");

    for size in SIZES {
        let frame = snapshot(&repo.root, size);
        for text in ["ada", "bob", "QUEUED", "FAILED"] {
            assert!(frame.contains(text), "{size:?} must show {text}:\n{frame}");
        }
        for (what, node) in [("queued", &queued), ("failed", &failed)] {
            assert!(
                shows_state(&frame, &node.id),
                "{size:?} must show the {what} state {}:\n{frame}",
                node.id
            );
        }
    }
    let wide = snapshot(&repo.root, SIZES[0]);
    assert!(wide.contains("VERIFIED_INTEGRATED"), "{wide}");
    assert!(
        shows_state(&wide, &integrated.id),
        "{}:\n{wide}",
        integrated.id
    );

    daemon.stop();
}

#[test]
fn without_a_daemon_tui_says_how_to_start_one() {
    let repo = repo();
    for args in [&["--snapshot"][..], &[]] {
        let run = tui(&repo.root, args);
        let message = format!("{}{}", run.stdout, run.stderr);
        assert_ne!(run.code, Some(0), "{args:?}: {message}");
        assert!(message.contains("rly daemon serve"), "{args:?}: {message}");
        assert_eq!(message.trim().lines().count(), 1, "{args:?}: {message}");
    }
}
