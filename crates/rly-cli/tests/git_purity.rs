mod common;

use common::{
    checkpoint_and_get_state, git_branches, git_log_oneline, git_status_porcelain,
    list_state_nodes, read_file_utf8, resolve_workspace_path, run_git_ok, run_rly_ok,
    write_file_utf8, FixtureOptions, TestRepo,
};

#[test]
fn canonical_git_remains_unpolluted_across_agent_vcs_lifecycle() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: None,
        ignore_relay_toml: true,
        include_wave1_team: false,
        ..Default::default()
    });

    let initial_status = git_status_porcelain(&repo.root);
    assert!(
        initial_status.trim().is_empty(),
        "expected clean initial git status, got: {initial_status}"
    );
    let initial_branches = git_branches(&repo.root);
    assert_eq!(initial_branches, vec!["main".to_string()]);
    let initial_log = git_log_oneline(&repo.root);
    assert_eq!(initial_log.len(), 1);

    // 1. rly init
    run_rly_ok(&repo.root, &["init"]);
    assert!(
        git_status_porcelain(&repo.root).trim().is_empty(),
        "git status polluted after `rly init`"
    );
    assert_eq!(git_branches(&repo.root), initial_branches);
    assert_eq!(git_log_oneline(&repo.root), initial_log);

    // 2. rly ws create
    run_rly_ok(
        &repo.root,
        &[
            "ws", "create", "ws-alpha", "--agent", "worker-a", "--cli", "claude",
        ],
    );
    let ws_alpha = resolve_workspace_path(&repo.root, "ws-alpha");
    assert!(ws_alpha.exists(), "workspace directory should exist");

    // 3. Edit workspace file and verify canonical repo file is untouched
    let canonical_auth = read_file_utf8(&repo.root.join("src/auth.rs"));
    let v1_auth = format!("{canonical_auth}\n// v1 workspace edit\n");
    write_file_utf8(&ws_alpha.join("src/auth.rs"), &v1_auth);
    assert_eq!(
        read_file_utf8(&repo.root.join("src/auth.rs")),
        canonical_auth,
        "editing workspace file must not touch canonical working tree"
    );

    // 4. rly checkpoint (v1)
    let state_v1 = checkpoint_and_get_state(
        &repo.root,
        "ws-alpha",
        "v1 auth edit",
        false,
        Some("worker-a"),
        Some("claude"),
    );

    // Second edit + checkpoint (v2)
    let v2_auth = format!("{v1_auth}// v2 workspace edit\n");
    write_file_utf8(&ws_alpha.join("src/auth.rs"), &v2_auth);
    let state_v2 = checkpoint_and_get_state(
        &repo.root,
        "ws-alpha",
        "v2 auth edit",
        false,
        Some("worker-a"),
        Some("claude"),
    );
    assert_ne!(state_v1.id, state_v2.id);
    assert_ne!(state_v1.git_tree_sha, state_v2.git_tree_sha);

    // 5. rly rewind back to v1
    run_rly_ok(&repo.root, &["rewind", "ws-alpha", &state_v1.id]);
    let rewound_auth = read_file_utf8(&ws_alpha.join("src/auth.rs"));
    assert_eq!(
        rewound_auth, v1_auth,
        "rewind must restore exact v1 file contents"
    );

    // 6. rly fork
    run_rly_ok(&repo.root, &["fork", "ws-alpha", "ws-beta"]);
    let ws_beta = resolve_workspace_path(&repo.root, "ws-beta");
    assert!(ws_beta.exists(), "forked workspace directory should exist");
    assert_eq!(
        read_file_utf8(&ws_beta.join("src/auth.rs")),
        v1_auth,
        "forked workspace should inherit rewound v1 state"
    );

    // 7. rly log --json
    let nodes = list_state_nodes(&repo.root);
    assert!(
        nodes.iter().any(|n| n.id == state_v1.id) && nodes.iter().any(|n| n.id == state_v2.id),
        "rly log --json should include both checkpoints"
    );

    // Canonical Git purity assertions prior to promote
    let final_status = git_status_porcelain(&repo.root);
    assert!(
        final_status.trim().is_empty(),
        "canonical git status must remain empty prior to promote, got:\n{final_status}"
    );
    assert_eq!(
        git_branches(&repo.root),
        initial_branches,
        "canonical git branches must remain unchanged prior to promote"
    );
    assert_eq!(
        git_log_oneline(&repo.root),
        initial_log,
        "canonical git log must remain unchanged prior to promote"
    );

    // Hidden refs/relay/* plumbing refs should exist in .git without polluting git branch
    let hidden_refs = run_git_ok(&repo.root, &["for-each-ref", "refs/relay/"]);
    assert!(
        !hidden_refs.trim().is_empty(),
        "expected hidden refs under refs/relay/ for AgentVCS snapshots"
    );
}
