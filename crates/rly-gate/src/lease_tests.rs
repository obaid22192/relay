use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rly_core::{
    format_semantic_alert, AgentRole, ComputeProfile, LeaseCollisionKind, SqliteStateStore,
    SymbolIndexer, WorkspaceDriverKind, WorkspaceRecord, WorkspaceStatus, FILE_LEASE_SYMBOL,
};
use tempfile::TempDir;

use super::SoftLeaseEngine;
use crate::TreeSitterIndexer;

fn make_workspace(id: &str, agent_id: &str, path: PathBuf) -> WorkspaceRecord {
    WorkspaceRecord {
        id: id.to_string(),
        name: id.to_string(),
        path,
        agent_id: agent_id.to_string(),
        role: AgentRole::Worker,
        compute: ComputeProfile::default(),
        base_tree_sha: "0000000000000000000000000000000000000000".to_string(),
        head_state_id: None,
        port_offset: 100,
        driver_kind: WorkspaceDriverKind::WindowsNtfsFallback,
        status: WorkspaceStatus::Active,
        created_at_ms: 1_700_000_000_000,
    }
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

#[test]
fn changed_symbols_detects_added_modified_removed_and_none_base() {
    let idx = TreeSitterIndexer::new();
    let base = idx
        .index_source(
            "src/lib.rs",
            "pub fn keep() -> i32 { 1 }\npub fn edit() -> i32 { 2 }\npub fn drop_me() {}\n",
        )
        .unwrap();
    let curr = idx
        .index_source(
            "src/lib.rs",
            "pub fn keep() -> i32 { 1 }\npub fn edit() -> i32 { 99 }\npub fn added() {}\n",
        )
        .unwrap();

    let diff = SoftLeaseEngine::changed_symbols(Some(&base), Some(&curr));
    let names: Vec<&str> = diff.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["edit", "added", "drop_me"]);

    // With `base = None`, every symbol in `current` counts as changed.
    let all_new = SoftLeaseEngine::changed_symbols(None, Some(&curr));
    let new_names: Vec<&str> = all_new.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(new_names, vec!["keep", "edit", "added"]);

    // With `current = None`, every symbol in `base` counts as removed.
    let all_removed = SoftLeaseEngine::changed_symbols(Some(&base), None);
    let rem_names: Vec<&str> = all_removed.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(rem_names, vec!["keep", "edit", "drop_me"]);
}

#[test]
fn lease_lifecycle_acquire_preserve_ids_update_and_release_on_revert() {
    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let engine = SoftLeaseEngine::new(store);
    let ws = make_workspace("ws-auth", "worker-auth", PathBuf::from("ws-auth"));

    let base = "export interface UserSession {\n    id: string;\n}\n\nexport function helper() {\n    return 1;\n}\n";

    // 1. CRLF-only difference against LF base -> no leases acquired.
    let crlf_same = base.replace('\n', "\r\n");
    let leases = engine
        .record_file_change(&ws, "src\\auth\\session.ts", Some(base), Some(&crlf_same))
        .unwrap();
    assert!(leases.is_empty());
    assert!(engine.list_leases().unwrap().is_empty());

    // 2. Edit `UserSession` -> lease acquired with normalized forward-slash path and symbol_kind.
    let edit1 = "export interface UserSession {\n    id: string;\n    role: string;\n}\n\nexport function helper() {\n    return 1;\n}\n";
    let l1 = engine
        .record_file_change(&ws, "src\\auth\\session.ts", Some(base), Some(edit1))
        .unwrap();
    assert_eq!(l1.len(), 1);
    assert_eq!(l1[0].file_path, "src/auth/session.ts");
    assert_eq!(l1[0].symbol_name, "UserSession");
    assert_eq!(l1[0].symbol_kind, "interface");
    let saved_id = l1[0].id.clone();
    let saved_ts = l1[0].acquired_at_ms;

    // 3. Edit `helper` too while `UserSession` stays edited -> `UserSession` preserves id/acquired_at_ms.
    let edit2 = "export interface UserSession {\n    id: string;\n    role: string;\n    tenant: string;\n}\n\nexport function helper() {\n    return 2;\n}\n";
    let l2 = engine
        .record_file_change(&ws, "src/auth/session.ts", Some(base), Some(edit2))
        .unwrap();
    assert_eq!(l2.len(), 2);
    let us_lease = l2.iter().find(|l| l.symbol_name == "UserSession").unwrap();
    let helper_lease = l2.iter().find(|l| l.symbol_name == "helper").unwrap();
    assert_eq!(us_lease.id, saved_id);
    assert_eq!(us_lease.acquired_at_ms, saved_ts);
    assert_eq!(helper_lease.symbol_kind, "function");

    // 4. Revert back to base -> all leases on file released.
    let l3 = engine
        .record_file_change(&ws, "src/auth/session.ts", Some(base), Some(base))
        .unwrap();
    assert!(l3.is_empty());
    assert!(engine.list_leases().unwrap().is_empty());
}

#[test]
fn unsupported_and_comment_only_changes_acquire_whole_file_lease() {
    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let engine = SoftLeaseEngine::new(store);
    let ws = make_workspace("ws-cfg", "worker-cfg", PathBuf::from("ws-cfg"));

    // Unsupported extension -> whole-file `*` lease.
    let l_toml = engine
        .record_file_change(&ws, "config.toml", Some("a = 1\n"), Some("a = 2\n"))
        .unwrap();
    assert_eq!(l_toml.len(), 1);
    assert_eq!(l_toml[0].symbol_name, FILE_LEASE_SYMBOL);
    assert_eq!(l_toml[0].symbol_kind, "");

    // Supported extension with only comment/whitespace change -> whole-file `*` lease.
    let base_rs = "pub fn alpha() -> i32 { 1 }\n";
    let comment_rs = "// updated comment\npub fn alpha() -> i32 { 1 }\n";
    let l_rs = engine
        .record_file_change(&ws, "src/lib.rs", Some(base_rs), Some(comment_rs))
        .unwrap();
    assert_eq!(l_rs.len(), 1);
    assert_eq!(l_rs[0].symbol_name, FILE_LEASE_SYMBOL);
    assert_eq!(l_rs[0].symbol_kind, "");

    // release_workspace drops both leases.
    let released = engine.release_workspace(&ws.id).unwrap();
    assert_eq!(released, 2);
    assert!(engine.list_leases().unwrap().is_empty());
}

#[test]
fn check_edit_detects_all_three_collision_kinds_respects_imports_and_excludes_self() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let session_base = "export interface UserSession {\n    id: string;\n}\n\nexport interface AuditLog {\n    ts: number;\n}\n";
    let session_mod = "export interface UserSession {\n    id: string;\n    orgId: string;\n}\n\nexport interface AuditLog {\n    ts: number;\n    actor: string;\n}\n";
    let checkout_src = "import { UserSession } from './auth/session';\nexport function runCheckout(s: UserSession) { return s.id; }\n";
    let audit_src = "import { AuditLog } from './auth/session';\nexport function log(a: AuditLog) { return a.ts; }\n";
    let wildcard_src =
        "import * as auth from './auth/session';\nexport function dump() { return auth; }\n";
    let unrelated_src = "export function unrelated() { return 42; }\n";

    write_file(root, "src/auth/session.ts", session_mod);
    write_file(root, "src/checkout.ts", checkout_src);
    write_file(root, "src/audit.ts", audit_src);
    write_file(root, "src/wildcard.ts", wildcard_src);
    write_file(root, "src/unrelated.ts", unrelated_src);

    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let engine = SoftLeaseEngine::new(store);
    let ws_auth = make_workspace("ws-auth", "worker-auth", root.to_path_buf());

    engine
        .record_file_change(
            &ws_auth,
            "src/auth/session.ts",
            Some(session_base),
            Some(session_mod),
        )
        .unwrap();

    // 1. DirectSymbol + SameFile ordering & deduplication when `symbols = ["UserSession"]`.
    let same_with_sym = engine
        .check_edit(
            "worker-checkout",
            root,
            "src\\auth\\session.ts",
            &["UserSession".to_string()],
        )
        .unwrap();
    assert_eq!(same_with_sym.len(), 2);
    assert_eq!(same_with_sym[0].kind, LeaseCollisionKind::DirectSymbol);
    assert_eq!(same_with_sym[0].lease.symbol_name, "UserSession");
    assert_eq!(
        same_with_sym[0].message,
        "SEMANTIC ALERT: 'worker-auth' holds an active lease on 'UserSession' (modified in src/auth/session.ts). Check rly-bus or coordinate before editing."
    );
    assert_eq!(same_with_sym[1].kind, LeaseCollisionKind::SameFile);
    assert_eq!(same_with_sym[1].lease.symbol_name, "AuditLog");

    // 2. ImportCoupled with named import filtering: `checkout.ts` only imports `UserSession`.
    let coupled = engine
        .check_edit("worker-checkout", root, "src/checkout.ts", &[])
        .unwrap();
    assert_eq!(coupled.len(), 1);
    assert_eq!(coupled[0].kind, LeaseCollisionKind::ImportCoupled);
    assert_eq!(coupled[0].lease.symbol_name, "UserSession");
    assert_eq!(coupled[0].target_file, "src/checkout.ts");
    assert!(coupled[0].via_import.is_some());
    assert_eq!(
        coupled[0].message,
        format_semantic_alert("worker-auth", "UserSession", "src/auth/session.ts")
    );

    // 3. Namespace/wildcard import collides with every lease in the imported file.
    let wild = engine
        .check_edit("worker-checkout", root, "src/wildcard.ts", &[])
        .unwrap();
    assert_eq!(wild.len(), 2);
    assert!(wild
        .iter()
        .all(|c| c.kind == LeaseCollisionKind::ImportCoupled));

    // 4. Unrelated file has no collisions.
    let none = engine
        .check_edit("worker-checkout", root, "src/unrelated.ts", &[])
        .unwrap();
    assert!(none.is_empty());

    // 5. Self-collision exclusion: `worker-auth` never collides with its own leases.
    assert!(engine
        .check_edit(
            "worker-auth",
            root,
            "src/auth/session.ts",
            &["UserSession".to_string()]
        )
        .unwrap()
        .is_empty());
    assert!(engine
        .check_edit("worker-auth", root, "src/checkout.ts", &[])
        .unwrap()
        .is_empty());

    // 6. If only `UserSession` is modified (not `AuditLog`), `audit.ts` does NOT collide.
    let only_us = "export interface UserSession {\n    id: string;\n    orgId: string;\n}\n\nexport interface AuditLog {\n    ts: number;\n}\n";
    engine
        .record_file_change(
            &ws_auth,
            "src/auth/session.ts",
            Some(session_base),
            Some(only_us),
        )
        .unwrap();
    assert!(engine
        .check_edit("worker-checkout", root, "src/audit.ts", &[])
        .unwrap()
        .is_empty());
}

/// `KNOWN-LIMITS.md` 8.1: `src//auth/./session.ts` was another file than `src/auth/session.ts`
/// to a lease, so the agent that wrote the path that way was told of no collision.
#[test]
fn a_path_with_doubled_slashes_or_dots_is_the_same_file_to_a_lease() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let base = "export interface UserSession {\n    id: string;\n}\n";
    let changed = "export interface UserSession {\n    id: string;\n    orgId: string;\n}\n";
    write_file(root, "src/auth/session.ts", changed);

    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let engine = SoftLeaseEngine::new(store);
    let ws_auth = make_workspace("ws-auth", "worker-auth", root.to_path_buf());
    let recorded = engine
        .record_file_change(
            &ws_auth,
            "src//auth/./session.ts",
            Some(base),
            Some(changed),
        )
        .unwrap();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].file_path, "src/auth/session.ts");

    for spelling in [
        "src/auth/session.ts",
        "src//auth/session.ts",
        ".\\src\\.\\auth\\session.ts",
    ] {
        let found = engine
            .check_edit("worker-other", root, spelling, &["UserSession".to_string()])
            .unwrap();
        assert_eq!(found.len(), 1, "{spelling}: {found:?}");
        assert_eq!(
            found[0].kind,
            LeaseCollisionKind::DirectSymbol,
            "{spelling}"
        );
    }
}

#[test]
fn rust_impl_method_lease_collides_with_imported_owner_type() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let session_base =
        "pub struct UserSession { pub id: String }\nimpl UserSession {\n    pub fn validate(&self) -> bool { true }\n}\n";
    let session_mod =
        "pub struct UserSession { pub id: String }\nimpl UserSession {\n    pub fn validate(&self, tok: &str) -> bool { !tok.is_empty() }\n}\n";
    let checkout_rs =
        "use crate::auth::session::UserSession;\npub fn check(s: &UserSession) -> bool { s.validate(\"x\") }\n";

    write_file(root, "src/auth/session.rs", session_mod);
    write_file(root, "src/checkout.rs", checkout_rs);

    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let engine = SoftLeaseEngine::new(store);
    let ws_auth = make_workspace("ws-auth", "worker-auth", root.to_path_buf());

    let leases = engine
        .record_file_change(
            &ws_auth,
            "src/auth/session.rs",
            Some(session_base),
            Some(session_mod),
        )
        .unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].symbol_name, "UserSession::validate");

    let collisions = engine
        .check_edit("worker-checkout", root, "src/checkout.rs", &[])
        .unwrap();
    assert_eq!(collisions.len(), 1);
    assert_eq!(collisions[0].kind, LeaseCollisionKind::ImportCoupled);
    assert_eq!(collisions[0].lease.symbol_name, "UserSession::validate");
}

#[test]
fn coupled_workspaces_reports_same_file_and_both_import_directions() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();

    let session_base = "export interface UserSession { id: string; }\n";
    let session_mod = "export interface UserSession { id: string; role: string; }\n";
    let checkout_base =
        "import { UserSession } from './auth/session';\nexport function run(s: UserSession) { return s.id; }\n";
    let checkout_mod =
        "import { UserSession } from './auth/session';\nexport function run(s: UserSession) { return s.id + '!'; }\n";

    for root in [dir_a.path(), dir_b.path()] {
        write_file(root, "src/auth/session.ts", session_base);
        write_file(root, "src/checkout.ts", checkout_base);
    }
    write_file(dir_a.path(), "src/auth/session.ts", session_mod);
    write_file(dir_b.path(), "src/checkout.ts", checkout_mod);

    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let engine = SoftLeaseEngine::new(store);
    let ws_auth = make_workspace("ws-auth", "worker-auth", dir_a.path().to_path_buf());
    let ws_checkout = make_workspace("ws-checkout", "worker-checkout", dir_b.path().to_path_buf());

    // Worker B edits checkout.ts first.
    engine
        .record_file_change(
            &ws_checkout,
            "src/checkout.ts",
            Some(checkout_base),
            Some(checkout_mod),
        )
        .unwrap();

    // Worker A edits session.ts -> Direction 1: checkout.ts imports session.ts.
    engine
        .record_file_change(
            &ws_auth,
            "src/auth/session.ts",
            Some(session_base),
            Some(session_mod),
        )
        .unwrap();

    let dir1 = engine
        .coupled_workspaces(
            &ws_auth,
            "src/auth/session.ts",
            &[
                (ws_auth.clone(), dir_a.path().to_path_buf()),
                (ws_checkout.clone(), dir_b.path().to_path_buf()),
            ],
        )
        .unwrap();
    assert_eq!(dir1.len(), 1);
    assert_eq!(dir1[0].0.id, "ws-checkout");
    assert_eq!(dir1[0].1.kind, LeaseCollisionKind::ImportCoupled);
    assert_eq!(dir1[0].1.lease.symbol_name, "UserSession");
    assert_eq!(dir1[0].1.target_file, "src/checkout.ts");

    // Direction 2: checkout.ts imports session.ts (called from worker-checkout's perspective).
    let dir2 = engine
        .coupled_workspaces(
            &ws_checkout,
            "src/checkout.ts",
            &[(ws_auth.clone(), dir_a.path().to_path_buf())],
        )
        .unwrap();
    assert_eq!(dir2.len(), 1);
    assert_eq!(dir2[0].0.id, "ws-auth");
    assert_eq!(dir2[0].1.kind, LeaseCollisionKind::ImportCoupled);
    assert_eq!(dir2[0].1.lease.symbol_name, "run");
    assert_eq!(dir2[0].1.target_file, "src/auth/session.ts");

    // SameFile coupling: worker-checkout also edits session.ts.
    engine
        .record_file_change(
            &ws_checkout,
            "src/auth/session.ts",
            Some(session_base),
            Some("export interface UserSession { id: number; }\n"),
        )
        .unwrap();
    let same = engine
        .coupled_workspaces(
            &ws_auth,
            "src/auth/session.ts",
            &[(ws_checkout.clone(), dir_b.path().to_path_buf())],
        )
        .unwrap();
    assert!(same
        .iter()
        .any(|(w, c)| w.id == "ws-checkout" && c.kind == LeaseCollisionKind::SameFile));
}

#[test]
fn file_creation_deletion_and_three_tier_collision_ordering() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let dep_base = "export interface Token { raw: string; }\n";
    let dep_mod = "export interface Token { raw: string; exp: number; }\n";
    let target_base = "import { Token } from './token';\nexport function alpha(t: Token) { return t.raw; }\nexport function beta() { return 1; }\n";
    let target_mod = "import { Token } from './token';\nexport function alpha(t: Token) { return t.raw + '!'; }\nexport function beta() { return 2; }\n";

    write_file(root, "src/token.ts", dep_mod);
    write_file(root, "src/service.ts", target_mod);

    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let engine = SoftLeaseEngine::new(store);
    let ws_a = make_workspace("ws-a", "worker-a", root.to_path_buf());
    let ws_b = make_workspace("ws-b", "worker-b", root.to_path_buf());

    // Worker A edits `service.ts` (alpha & beta); Worker B edits `token.ts` (Token).
    engine
        .record_file_change(&ws_a, "src/service.ts", Some(target_base), Some(target_mod))
        .unwrap();
    engine
        .record_file_change(&ws_b, "src/token.ts", Some(dep_base), Some(dep_mod))
        .unwrap();

    // Worker C prepares to edit `beta` in `service.ts`: expects DirectSymbol, SameFile, ImportCoupled.
    let collisions = engine
        .check_edit("worker-c", root, "src/service.ts", &["beta".to_string()])
        .unwrap();
    assert_eq!(collisions.len(), 3);
    assert_eq!(collisions[0].kind, LeaseCollisionKind::DirectSymbol);
    assert_eq!(collisions[0].lease.symbol_name, "beta");
    assert_eq!(collisions[1].kind, LeaseCollisionKind::SameFile);
    assert_eq!(collisions[1].lease.symbol_name, "alpha");
    assert_eq!(collisions[2].kind, LeaseCollisionKind::ImportCoupled);
    assert_eq!(collisions[2].lease.symbol_name, "Token");

    // Brand-new file creation (`base = None`) acquires leases on all new symbols.
    let created = engine
        .record_file_change(
            &ws_a,
            "src/new_mod.rs",
            None,
            Some("pub fn fresh() -> i32 { 1 }\n"),
        )
        .unwrap();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].symbol_name, "fresh");

    // Deleting a file (`current = None`) acquires leases on the removed symbols.
    let deleted = engine
        .record_file_change(&ws_b, "src/old_mod.rs", Some("pub struct Legacy;\n"), None)
        .unwrap();
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].symbol_name, "Legacy");
}

#[test]
fn soft_leases_detect_collisions_through_ts_index_barrel_and_aliased_exports() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let session_base =
        "function makeSession() { return 1; }\nexport { makeSession as UserSession };\n";
    let session_mod =
        "function makeSession() { return 2; }\nexport { makeSession as UserSession };\n";
    let barrel_src = "export { UserSession as AuthSession } from './session';\n";
    let checkout_src =
        "import { AuthSession } from './auth';\nexport const run = () => AuthSession();\n";

    write_file(root, "src/auth/session.ts", session_mod);
    write_file(root, "src/auth/index.ts", barrel_src);
    write_file(root, "src/checkout.ts", checkout_src);

    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let engine = SoftLeaseEngine::new(store);
    let ws_auth = make_workspace("ws-auth", "worker-auth", root.to_path_buf());

    let leases = engine
        .record_file_change(
            &ws_auth,
            "src/auth/session.ts",
            Some(session_base),
            Some(session_mod),
        )
        .unwrap();
    assert!(leases.iter().any(|l| l.symbol_name == "UserSession"));

    let collisions = engine
        .check_edit("worker-checkout", root, "src/checkout.ts", &[])
        .unwrap();
    assert_eq!(collisions.len(), 1);
    assert_eq!(collisions[0].kind, LeaseCollisionKind::ImportCoupled);
    assert_eq!(collisions[0].lease.symbol_name, "UserSession");
    assert_eq!(collisions[0].lease.file_path, "src/auth/session.ts");
}

#[test]
fn soft_leases_handle_bom_crlf_oversized_python_parent_and_go_test_coupling() {
    use crate::MAX_INDEXED_FILE_BYTES;

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let engine = SoftLeaseEngine::new(store);
    let ws_a = make_workspace("ws-a", "worker-a", root.to_path_buf());

    // 1. UTF-8 BOM + CRLF: editing only the second symbol leases only the second symbol.
    let base_bom = "\u{FEFF}pub fn keep() -> i32 { 1 }\r\npub fn edit() -> i32 { 2 }\r\n";
    let curr_bom = "\u{FEFF}pub fn keep() -> i32 { 1 }\r\npub fn edit() -> i32 { 9 }\r\n";
    let bom_leases = engine
        .record_file_change(&ws_a, "src/bom.rs", Some(base_bom), Some(curr_bom))
        .unwrap();
    assert_eq!(bom_leases.len(), 1);
    assert_eq!(bom_leases[0].symbol_name, "edit");

    // 2. Oversized (> 4 MiB) source falls back to whole-file `*` lease without blowing up.
    let big_base = format!(
        "pub fn f() {{}}\n// {}",
        "a".repeat(MAX_INDEXED_FILE_BYTES as usize)
    );
    let big_curr = format!(
        "pub fn f() {{}}\n// {}",
        "b".repeat(MAX_INDEXED_FILE_BYTES as usize)
    );
    let big_leases = engine
        .record_file_change(&ws_a, "src/big.rs", Some(&big_base), Some(&big_curr))
        .unwrap();
    assert_eq!(big_leases.len(), 1);
    assert_eq!(big_leases[0].symbol_name, FILE_LEASE_SYMBOL);

    // 3. Python `from ..models import UserSession` triggers ImportCoupled collision.
    write_file(root, "pkg/models.py", "class UserSession:\n    x = 2\n");
    write_file(
        root,
        "pkg/sub/worker.py",
        "from ..models import UserSession\ndef run():\n    return UserSession\n",
    );
    engine
        .record_file_change(
            &ws_a,
            "pkg/models.py",
            Some("class UserSession:\n    x = 1\n"),
            Some("class UserSession:\n    x = 2\n"),
        )
        .unwrap();
    let py_hits = engine
        .check_edit("worker-b", root, "pkg/sub/worker.py", &[])
        .unwrap();
    assert_eq!(py_hits.len(), 1);
    assert_eq!(py_hits[0].kind, LeaseCollisionKind::ImportCoupled);
    assert_eq!(py_hits[0].lease.symbol_name, "UserSession");

    // 4. Go `_test.go` importing package under test collides when package file is leased.
    write_file(root, "go.mod", "module example.com/testapp\n\ngo 1.22\n");
    write_file(
        root,
        "auth/session.go",
        "package auth\ntype Session struct{ V int }\n",
    );
    write_file(
        root,
        "auth/session_test.go",
        "package auth_test\nimport \"example.com/testapp/auth\"\nfunc TestS() { _ = auth.Session{} }\n",
    );
    engine
        .record_file_change(
            &ws_a,
            "auth/session.go",
            Some("package auth\ntype Session struct{ V string }\n"),
            Some("package auth\ntype Session struct{ V int }\n"),
        )
        .unwrap();
    let go_hits = engine
        .check_edit("worker-b", root, "auth/session_test.go", &[])
        .unwrap();
    assert_eq!(go_hits.len(), 1);
    assert_eq!(go_hits[0].kind, LeaseCollisionKind::ImportCoupled);
    assert_eq!(go_hits[0].lease.symbol_name, "Session");
}

#[test]
fn soft_leases_match_case_folded_paths_on_case_insensitive_fs() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    write_file(
        root,
        "src/Auth/Session.ts",
        "export interface UserSession { id: string; role: string; }\n",
    );
    write_file(
        root,
        "src/checkout.ts",
        "import { UserSession } from './auth/session';\nexport const fn1 = (s: UserSession) => s.id;\n",
    );

    if !root.join("src/auth/session.ts").is_file() {
        // Case-sensitive filesystem: mismatched case must not collide.
        return;
    }

    let store = Arc::new(SqliteStateStore::open_in_memory().unwrap());
    let engine = SoftLeaseEngine::new(store);
    let ws_a = make_workspace("ws-a", "worker-a", root.to_path_buf());

    engine
        .record_file_change(
            &ws_a,
            "src/Auth/Session.ts",
            Some("export interface UserSession { id: string; }\n"),
            Some("export interface UserSession { id: string; role: string; }\n"),
        )
        .unwrap();

    // Direct/SameFile edit queried with lowercase path collides with `src/Auth/Session.ts`.
    let direct = engine
        .check_edit(
            "worker-b",
            root,
            "src/auth/session.ts",
            &["UserSession".to_string()],
        )
        .unwrap();
    assert_eq!(direct.len(), 1);
    assert_eq!(direct[0].kind, LeaseCollisionKind::DirectSymbol);

    // ImportCoupled through lowercase import `./auth/session` resolves to `src/Auth/Session.ts`.
    let coupled = engine
        .check_edit("worker-b", root, "src/checkout.ts", &[])
        .unwrap();
    assert_eq!(coupled.len(), 1);
    assert_eq!(coupled[0].kind, LeaseCollisionKind::ImportCoupled);
    assert_eq!(coupled[0].lease.symbol_name, "UserSession");
}
