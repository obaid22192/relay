use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use rly_core::workspace::fallback::FallbackWorkspaceDriver;
use rly_core::{
    default_workspace_driver, AgentRole, ComputeProfile, EffortLevel, RelayConfig, WorkspaceConfig,
    WorkspaceDriver, WorkspaceDriverKind, WorkspaceRecord, WorkspaceStatus,
};

fn sample_workspace_record(path: PathBuf, kind: WorkspaceDriverKind) -> WorkspaceRecord {
    WorkspaceRecord {
        id: "ws_01TESTWORKSPACE00000001".to_string(),
        name: "ws-sample".to_string(),
        path,
        agent_id: "worker-alpha".to_string(),
        role: AgentRole::Worker,
        compute: ComputeProfile {
            cli: "claude".to_string(),
            model: "sonnet".to_string(),
            effort: EffortLevel::Medium,
        },
        base_tree_sha: "0000000000000000000000000000000000000000".to_string(),
        head_state_id: None,
        port_offset: 300,
        driver_kind: kind,
        status: WorkspaceStatus::Active,
        created_at_ms: 1_700_000_000_000,
    }
}

#[test]
fn workspace_driver_kind_display_fromstr_and_serde_roundtrip() {
    let variants = [
        (WorkspaceDriverKind::WindowsReFs, "windows_refs"),
        (
            WorkspaceDriverKind::WindowsNtfsFallback,
            "windows_ntfs_fallback",
        ),
        (WorkspaceDriverKind::MacOsApfs, "macos_apfs"),
        (WorkspaceDriverKind::LinuxReflink, "linux_reflink"),
        (WorkspaceDriverKind::PortableFallback, "portable_fallback"),
    ];

    for (kind, wire) in variants {
        assert_eq!(kind.to_string(), wire);
        assert_eq!(WorkspaceDriverKind::from_str(wire).unwrap(), kind);

        let padded = format!("  {}  ", wire.to_ascii_uppercase());
        assert_eq!(WorkspaceDriverKind::from_str(&padded).unwrap(), kind);

        let json = serde_json::to_string(&kind).expect("serialize WorkspaceDriverKind");
        assert_eq!(json, format!("\"{wire}\""));
        let parsed: WorkspaceDriverKind =
            serde_json::from_str(&json).expect("deserialize WorkspaceDriverKind");
        assert_eq!(parsed, kind);
    }

    assert!(WorkspaceDriverKind::from_str("unknown_fs_driver").is_err());
}

#[test]
fn cross_platform_driver_selection_matches_host_os() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let driver = default_workspace_driver(tmp.path());
    let kind = driver.kind();

    #[cfg(windows)]
    assert!(
        matches!(
            kind,
            WorkspaceDriverKind::WindowsReFs | WorkspaceDriverKind::WindowsNtfsFallback
        ),
        "unexpected Windows driver kind: {kind:?}"
    );

    #[cfg(target_os = "macos")]
    assert!(
        matches!(
            kind,
            WorkspaceDriverKind::MacOsApfs | WorkspaceDriverKind::PortableFallback
        ),
        "unexpected macOS driver kind: {kind:?}"
    );

    #[cfg(target_os = "linux")]
    assert!(
        matches!(
            kind,
            WorkspaceDriverKind::LinuxReflink | WorkspaceDriverKind::PortableFallback
        ),
        "unexpected Linux driver kind: {kind:?}"
    );

    let fallback = FallbackWorkspaceDriver::new();
    assert_eq!(fallback.kind(), WorkspaceDriverKind::PortableFallback);
}

#[test]
fn build_env_enforces_isolation_and_shared_cache_policy_guards() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let drivers: Vec<Box<dyn WorkspaceDriver>> = vec![
        default_workspace_driver(tmp.path()),
        Box::new(FallbackWorkspaceDriver::new()),
    ];

    let mut shared_cache_env = BTreeMap::new();
    shared_cache_env.insert("RUSTC_WRAPPER".to_string(), "sccache".to_string());
    shared_cache_env.insert("PNPM_STORE_DIR".to_string(), "/cache/pnpm".to_string());
    // Policy guard: user-supplied shared_cache_env must NOT spoof workspace isolation vars
    shared_cache_env.insert("RLY_WORKSPACE_ID".to_string(), "spoofed-id".to_string());
    shared_cache_env.insert("RLY_PORT_OFFSET".to_string(), "9999".to_string());

    let config = RelayConfig {
        workspace: WorkspaceConfig {
            shared_cache_env,
            ..Default::default()
        },
        ..Default::default()
    };

    for driver in drivers {
        let ws = sample_workspace_record(tmp.path().join("ws-sample"), driver.kind());
        let env = driver.build_env(&ws, &config);

        assert_eq!(env.workspace_id, ws.id);
        assert_eq!(env.port_offset, 300);
        assert_eq!(
            env.vars.get("RLY_WORKSPACE_ID").map(String::as_str),
            Some(ws.id.as_str()),
            "RLY_WORKSPACE_ID must not be overridden by shared_cache_env"
        );
        assert_eq!(
            env.vars.get("RLY_PORT_OFFSET").map(String::as_str),
            Some("300"),
            "RLY_PORT_OFFSET must not be overridden by shared_cache_env"
        );
        assert_eq!(
            env.vars.get("RUSTC_WRAPPER").map(String::as_str),
            Some("sccache")
        );
        assert_eq!(
            env.vars.get("PNPM_STORE_DIR").map(String::as_str),
            Some("/cache/pnpm")
        );
    }
}

#[test]
fn copy_ignored_files_handles_nested_and_normalized_paths_safely() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let repo_root = tmp.path().join("repo");
    let outside_secret = tmp.path().join("outside.env");
    fs::create_dir_all(repo_root.join("config")).unwrap();
    fs::write(repo_root.join(".env"), "ROOT_ENV=1\n").unwrap();
    fs::write(repo_root.join("config").join("local.env"), "NESTED_ENV=2\n").unwrap();
    fs::write(&outside_secret, "DO_NOT_COPY=1\n").unwrap();

    let drivers: Vec<(&str, Box<dyn WorkspaceDriver>)> = vec![
        ("default", default_workspace_driver(&repo_root)),
        ("fallback", Box::new(FallbackWorkspaceDriver::new())),
    ];

    for (label, driver) in drivers {
        let ws_dir = tmp.path().join(format!("ws_{label}"));
        fs::create_dir_all(&ws_dir).unwrap();

        let copied = driver
            .copy_ignored_files(
                &repo_root,
                &ws_dir,
                &[
                    ".env".to_string(),
                    "./config/local.env".to_string(),
                    "missing.env".to_string(),
                ],
            )
            .unwrap_or_else(|e| panic!("{label} copy_ignored_files failed: {e}"));

        assert!(
            copied.len() >= 2,
            "{label} expected at least 2 copied ignored files, got {:?}",
            copied
        );
        assert_eq!(fs::read_to_string(ws_dir.join(".env")).unwrap(), "ROOT_ENV=1\n");
        assert_eq!(
            fs::read_to_string(ws_dir.join("config").join("local.env")).unwrap(),
            "NESTED_ENV=2\n"
        );

        // Separator normalization check (Windows backslash / Unix forward slash)
        let ws_norm = tmp.path().join(format!("ws_norm_{label}"));
        fs::create_dir_all(&ws_norm).unwrap();
        let _ = driver
            .copy_ignored_files(&repo_root, &ws_norm, &[r"config\local.env".to_string()])
            .unwrap_or_else(|e| panic!("{label} normalized copy_ignored_files failed: {e}"));
        assert_eq!(
            fs::read_to_string(ws_norm.join("config").join("local.env")).unwrap(),
            "NESTED_ENV=2\n"
        );

        // Path traversal guard: `../outside.env` must never copy outside repo_root or escape ws_dir
        let nested_ws = tmp.path().join(format!("ws_guard_{label}")).join("inner");
        fs::create_dir_all(&nested_ws).unwrap();
        let traversal_res = driver.copy_ignored_files(
            &repo_root,
            &nested_ws,
            &["../outside.env".to_string()],
        );
        if let Ok(paths) = traversal_res {
            assert!(
                paths.is_empty(),
                "{label} traversal pattern should be rejected or skipped, copied {:?}",
                paths
            );
        }
        assert!(
            !nested_ws.parent().unwrap().join("outside.env").exists(),
            "{label} traversal pattern wrote outside workspace directory"
        );
    }
}
