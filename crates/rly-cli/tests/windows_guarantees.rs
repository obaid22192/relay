mod common;

use std::path::PathBuf;

use common::{
    checkpoint_and_get_state, default_rust_fixture_config, extract_ws_env_vars,
    git_status_porcelain, read_file_utf8, resolve_workspace_path, run_git_ok, run_rly_json,
    run_rly_ok, write_file_utf8, FixtureOptions, TestRepo,
};

#[test]
fn long_paths_over_260_chars_checkpoint_and_rewind() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);
    run_rly_ok(
        &repo.root,
        &[
            "ws",
            "create",
            "ws-long",
            "--agent",
            "worker-long",
            "--cli",
            "claude",
        ],
    );

    let ws_path = resolve_workspace_path(&repo.root, "ws-long");

    // Construct a relative nested path deep enough that the full workspace path exceeds 260 chars.
    let mut deep_rel = PathBuf::from("src");
    for idx in 0..10 {
        deep_rel.push(format!("nested_segment_{idx:02}_0123456789abcdef"));
    }
    deep_rel.push("deep_module.rs");

    let deep_abs = ws_path.join(&deep_rel);
    assert!(
        deep_abs.as_os_str().len() > 260,
        "expected path > 260 chars, got {} chars: {}",
        deep_abs.as_os_str().len(),
        deep_abs.display()
    );

    let v1_content = "// long path v1\npub fn deep_value() -> u32 { 1 }\n";
    write_file_utf8(&deep_abs, v1_content);
    let state_v1 = checkpoint_and_get_state(
        &repo.root,
        "ws-long",
        "long path v1",
        false,
        Some("worker-long"),
        Some("claude"),
    );

    let v2_content = "// long path v2\npub fn deep_value() -> u32 { 2 }\n";
    write_file_utf8(&deep_abs, v2_content);
    let state_v2 = checkpoint_and_get_state(
        &repo.root,
        "ws-long",
        "long path v2",
        false,
        Some("worker-long"),
        Some("claude"),
    );
    assert_ne!(state_v1.git_tree_sha, state_v2.git_tree_sha);

    run_rly_ok(&repo.root, &["rewind", "ws-long", &state_v1.id]);
    assert_eq!(
        read_file_utf8(&deep_abs),
        v1_content,
        "rewinding >260-char path must restore v1 content"
    );

    assert!(
        git_status_porcelain(&repo.root).trim().is_empty(),
        "canonical git status must remain clean"
    );
}

#[test]
fn copy_ignored_copies_env_without_polluting_canonical_git() {
    let mut config = default_rust_fixture_config("cargo check");
    config.workspace.copy_ignored = vec![".env".to_string(), ".env.local".to_string()];

    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(config),
        extra_gitignore: vec![".env".to_string(), ".env.local".to_string()],
        ..Default::default()
    });

    // Write gitignored secrets into the canonical repo root after initial commit
    write_file_utf8(&repo.root.join(".env"), "RELAY_SECRET=dev_secret_123\n");
    write_file_utf8(&repo.root.join(".env.local"), "LOCAL_MODE=true\n");
    assert!(
        git_status_porcelain(&repo.root).trim().is_empty(),
        ".env files must be gitignored in canonical repo"
    );

    run_rly_ok(&repo.root, &["init"]);
    run_rly_ok(
        &repo.root,
        &[
            "ws",
            "create",
            "ws-env",
            "--agent",
            "worker-env",
            "--cli",
            "agy",
        ],
    );

    let ws_path = resolve_workspace_path(&repo.root, "ws-env");
    assert_eq!(
        read_file_utf8(&ws_path.join(".env")),
        "RELAY_SECRET=dev_secret_123\n"
    );
    assert_eq!(
        read_file_utf8(&ws_path.join(".env.local")),
        "LOCAL_MODE=true\n"
    );

    // Checkpointing must not leak ignored files into canonical git status or ls-files
    let _ = checkpoint_and_get_state(
        &repo.root,
        "ws-env",
        "checkpoint with copied ignored env",
        false,
        Some("worker-env"),
        Some("agy"),
    );

    assert!(git_status_porcelain(&repo.root).trim().is_empty());
    let tracked = run_git_ok(&repo.root, &["ls-files"]);
    assert!(
        !tracked
            .lines()
            .any(|l| l.trim() == ".env" || l.trim() == ".env.local"),
        "gitignored .env files must never become tracked in canonical git: {tracked}"
    );
}

#[test]
fn deterministic_workspace_id_and_distinct_port_offsets() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);

    run_rly_ok(
        &repo.root,
        &[
            "ws", "create", "ws-one", "--agent", "worker-1", "--cli", "claude",
        ],
    );
    run_rly_ok(
        &repo.root,
        &[
            "ws", "create", "ws-two", "--agent", "worker-2", "--cli", "agy",
        ],
    );

    let env1_first = run_rly_json(&repo.root, &["ws", "env", "ws-one", "--json"]);
    let env1_second = run_rly_json(&repo.root, &["ws", "env", "ws-one", "--json"]);
    let env2 = run_rly_json(&repo.root, &["ws", "env", "ws-two", "--json"]);

    let (id1_a, port1_a) = extract_ws_env_vars(&env1_first);
    let (id1_b, port1_b) = extract_ws_env_vars(&env1_second);
    let (id2, port2) = extract_ws_env_vars(&env2);

    assert!(!id1_a.is_empty(), "RLY_WORKSPACE_ID must not be empty");
    assert_eq!(id1_a, id1_b, "RLY_WORKSPACE_ID must be deterministic");
    assert_eq!(port1_a, port1_b, "RLY_PORT_OFFSET must be deterministic");

    assert!(!id2.is_empty());
    assert_ne!(id1_a, id2, "distinct workspaces must have distinct IDs");

    let offset1: u16 = port1_a
        .parse()
        .unwrap_or_else(|e| panic!("RLY_PORT_OFFSET must be u16 (`{port1_a}`): {e}"));
    let offset2: u16 = port2
        .parse()
        .unwrap_or_else(|e| panic!("RLY_PORT_OFFSET must be u16 (`{port2}`): {e}"));
    assert_ne!(
        offset1, offset2,
        "parallel workspaces must receive distinct RLY_PORT_OFFSET values"
    );
}

#[cfg(windows)]
#[test]
fn non_admin_ntfs_directory_junction_creation_and_verification() {
    let mut config = default_rust_fixture_config("cargo check");
    config.workspace.link_dependencies = vec!["node_modules".to_string()];

    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(config),
        extra_gitignore: vec!["node_modules/".to_string()],
        ..Default::default()
    });

    // Populate shared dependency directory in canonical repo root (gitignored)
    write_file_utf8(
        &repo.root.join("node_modules/fake-pkg/index.js"),
        "module.exports = 42;\n",
    );

    run_rly_ok(&repo.root, &["init"]);
    run_rly_ok(
        &repo.root,
        &[
            "ws",
            "create",
            "ws-junc",
            "--agent",
            "worker-junc",
            "--cli",
            "claude",
        ],
    );

    let ws_path = resolve_workspace_path(&repo.root, "ws-junc");
    let ws_node_modules = ws_path.join("node_modules");

    assert!(
        junction::exists(&ws_node_modules).unwrap_or_else(|e| panic!(
            "junction::exists failed for {}: {e}",
            ws_node_modules.display()
        )),
        "expected NTFS Directory Junction at {}",
        ws_node_modules.display()
    );
    assert_eq!(
        read_file_utf8(&ws_node_modules.join("fake-pkg/index.js")),
        "module.exports = 42;\n",
        "files inside linked dependency junction must be readable"
    );

    // Also verify WorkspaceDriver::link_dependency directly without elevation
    let driver = rly_core::default_workspace_driver(&repo.root);
    let direct_target = repo.root.join(".relay").join("direct_junction_test");
    driver
        .link_dependency(&repo.root.join("node_modules"), &direct_target)
        .expect("WorkspaceDriver::link_dependency should succeed without Admin on NTFS");
    assert!(
        junction::exists(&direct_target).expect("junction::exists on direct target"),
        "direct link_dependency target must be an NTFS Directory Junction"
    );
}
