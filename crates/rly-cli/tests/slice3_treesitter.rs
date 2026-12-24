mod common;

use std::collections::BTreeSet;

use common::write_file_utf8;
use rly_core::{RlyError, SourceLanguage, SymbolDef, SymbolIndexer, SymbolKind};
use rly_gate::TreeSitterIndexer;
use tempfile::TempDir;

fn find_sym<'a>(syms: &'a [SymbolDef], name: &str) -> &'a SymbolDef {
    syms.iter().find(|s| s.name == name).unwrap_or_else(|| {
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        panic!("expected symbol `{name}`, got: {names:?}");
    })
}

#[test]
fn treesitter_rust_symbols_methods_exported_spans_and_imports() {
    let idx = TreeSitterIndexer::new();
    assert!(idx.supports("src/auth/session.rs"));

    let src = r#"use crate::auth::token::Token;
use super::helpers::normalize;
pub mod submod;

pub struct UserSession {
    pub user_id: String,
    pub token: Token,
}

pub enum AuthError {
    Expired,
    Invalid,
}

pub trait SessionStore {
    fn load(&self, id: &str) -> Option<UserSession>;
}

pub type SessionId = String;

pub const MAX_TTL_SECS: u64 = 3600;
static INTERNAL_COUNTER: u64 = 0;

impl UserSession {
    pub fn is_valid(&self) -> bool {
        !self.user_id.is_empty()
    }

    fn internal_tag(&self) -> &str {
        &self.user_id
    }
}

pub fn create_session(user_id: &str) -> UserSession {
    UserSession {
        user_id: user_id.to_string(),
        token: Token::default(),
    }
}

fn private_helper() -> bool {
    true
}
"#;

    let file = idx
        .index_source("src/auth/session.rs", src)
        .expect("index Rust source");
    assert_eq!(file.language, SourceLanguage::Rust);
    assert_eq!(file.file_path, "src/auth/session.rs");

    let user_session = find_sym(&file.symbols, "UserSession");
    assert_eq!(user_session.kind, SymbolKind::Struct);
    assert!(user_session.exported);
    assert!(user_session.start_line >= 5 && user_session.end_line >= user_session.start_line);
    assert!(!user_session.content_hash.is_empty());

    let auth_err = find_sym(&file.symbols, "AuthError");
    assert_eq!(auth_err.kind, SymbolKind::Enum);
    assert!(auth_err.exported);

    let store_trait = find_sym(&file.symbols, "SessionStore");
    assert_eq!(store_trait.kind, SymbolKind::Trait);
    assert!(store_trait.exported);

    let alias = find_sym(&file.symbols, "SessionId");
    assert_eq!(alias.kind, SymbolKind::TypeAlias);
    assert!(alias.exported);

    let max_ttl = find_sym(&file.symbols, "MAX_TTL_SECS");
    assert_eq!(max_ttl.kind, SymbolKind::Const);
    assert!(max_ttl.exported);

    let internal_counter = find_sym(&file.symbols, "INTERNAL_COUNTER");
    assert!(!internal_counter.exported);

    let submod = find_sym(&file.symbols, "submod");
    assert_eq!(submod.kind, SymbolKind::Module);
    assert!(submod.exported);

    let method = find_sym(&file.symbols, "UserSession::is_valid");
    assert_eq!(method.kind, SymbolKind::Method);
    assert!(method.exported);

    let priv_method = find_sym(&file.symbols, "UserSession::internal_tag");
    assert_eq!(priv_method.kind, SymbolKind::Method);
    assert!(!priv_method.exported);

    let create_fn = find_sym(&file.symbols, "create_session");
    assert_eq!(create_fn.kind, SymbolKind::Function);
    assert!(create_fn.exported);

    let priv_fn = find_sym(&file.symbols, "private_helper");
    assert_eq!(priv_fn.kind, SymbolKind::Function);
    assert!(!priv_fn.exported);

    // Import edges: index_source leaves resolved_files empty
    assert!(
        file.imports
            .iter()
            .any(|e| e.specifier.contains("crate::auth::token")),
        "expected crate::auth::token import edge, got {:?}",
        file.imports
    );
    assert!(
        file.imports
            .iter()
            .any(|e| e.specifier.contains("super::helpers")),
        "expected super::helpers import edge, got {:?}",
        file.imports
    );
    for edge in &file.imports {
        assert!(
            edge.resolved_files.is_empty(),
            "index_source must leave resolved_files empty, got {:?}",
            edge
        );
        assert!(edge.line >= 1);
    }
}

#[test]
fn treesitter_typescript_tsx_and_javascript_extraction() {
    let idx = TreeSitterIndexer::new();
    assert!(idx.supports("src/auth/session.ts"));
    assert!(idx.supports("src/ui/Banner.tsx"));
    assert!(idx.supports("src/legacy/cart.js"));

    let ts_src = r#"import { Token, parseToken } from "./token";
export { parseToken } from "./token";

export interface UserSession {
  userId: string;
  token: Token;
}

export type SessionKey = string;

export enum Role {
  Admin = "admin",
  Member = "member",
}

export class SessionManager {
  validate(session: UserSession): boolean {
    return Boolean(session.userId);
  }
}

export function createSession(userId: string, token: Token): UserSession {
  return { userId, token };
}

export const isAdmin = (role: Role): boolean => role === Role.Admin;

const localSecret = "hidden";
function localHelper(): number {
  return 1;
}
"#;

    let ts_file = idx
        .index_source("src/auth/session.ts", ts_src)
        .expect("index TS source");
    assert_eq!(ts_file.language, SourceLanguage::TypeScript);

    let iface = find_sym(&ts_file.symbols, "UserSession");
    assert_eq!(iface.kind, SymbolKind::Interface);
    assert!(iface.exported);

    let alias = find_sym(&ts_file.symbols, "SessionKey");
    assert_eq!(alias.kind, SymbolKind::TypeAlias);
    assert!(alias.exported);

    let role = find_sym(&ts_file.symbols, "Role");
    assert_eq!(role.kind, SymbolKind::Enum);
    assert!(role.exported);

    let cls = find_sym(&ts_file.symbols, "SessionManager");
    assert_eq!(cls.kind, SymbolKind::Class);
    assert!(cls.exported);

    let method = find_sym(&ts_file.symbols, "SessionManager.validate");
    assert_eq!(method.kind, SymbolKind::Method);

    let create_fn = find_sym(&ts_file.symbols, "createSession");
    assert_eq!(create_fn.kind, SymbolKind::Function);
    assert!(create_fn.exported);

    let arrow = find_sym(&ts_file.symbols, "isAdmin");
    assert_eq!(arrow.kind, SymbolKind::Function);
    assert!(arrow.exported);

    let local_secret = find_sym(&ts_file.symbols, "localSecret");
    assert!(!local_secret.exported);

    let local_helper = find_sym(&ts_file.symbols, "localHelper");
    assert_eq!(local_helper.kind, SymbolKind::Function);
    assert!(!local_helper.exported);

    let token_import = ts_file
        .imports
        .iter()
        .find(|e| e.specifier == "./token" && e.imported_names.iter().any(|n| n == "Token"))
        .unwrap_or_else(|| panic!("expected ./token import edge: {:?}", ts_file.imports));
    assert!(token_import
        .imported_names
        .contains(&"parseToken".to_string()));
    assert!(token_import.resolved_files.is_empty());

    // TSX
    let tsx_src = r#"import { UserSession } from "../auth/session";

export function SessionBanner({ session }: { session: UserSession }) {
  return <section className="banner">{session.userId}</section>;
}
"#;
    let tsx_file = idx
        .index_source("src/ui/Banner.tsx", tsx_src)
        .expect("index TSX source");
    assert_eq!(tsx_file.language, SourceLanguage::Tsx);
    let banner = find_sym(&tsx_file.symbols, "SessionBanner");
    assert_eq!(banner.kind, SymbolKind::Function);
    assert!(banner.exported);
    assert!(tsx_file
        .imports
        .iter()
        .any(|e| e.specifier == "../auth/session"
            && e.imported_names.contains(&"UserSession".to_string())));

    // JavaScript with require()
    let js_src = r#"const { formatPrice } = require("./price");

export class Cart {
  addItem(item) {
    return formatPrice(item);
  }
}

export function checkoutCart(cart) {
  return cart;
}

const internalCalc = (x) => x * 2;
"#;
    let js_file = idx
        .index_source("src/legacy/cart.js", js_src)
        .expect("index JS source");
    assert_eq!(js_file.language, SourceLanguage::JavaScript);
    assert_eq!(find_sym(&js_file.symbols, "Cart").kind, SymbolKind::Class);
    assert_eq!(
        find_sym(&js_file.symbols, "Cart.addItem").kind,
        SymbolKind::Method
    );
    assert_eq!(
        find_sym(&js_file.symbols, "checkoutCart").kind,
        SymbolKind::Function
    );
    assert!(!find_sym(&js_file.symbols, "internalCalc").exported);
    assert!(
        js_file.imports.iter().any(|e| e.specifier == "./price"),
        "expected require('./price') import edge, got {:?}",
        js_file.imports
    );
}

#[test]
fn treesitter_python_and_go_extraction() {
    let idx = TreeSitterIndexer::new();

    // Python
    let py_src = r#"from .session import UserSession
import pkg.helpers

DEFAULT_TTL = 60
_INTERNAL_SEED = 42

class CheckoutService:
    def process(self, session):
        return session

def create_checkout(user_id):
    return user_id

def _internal_helper():
    return None
"#;
    let py_file = idx
        .index_source("pkg/checkout.py", py_src)
        .expect("index Python source");
    assert_eq!(py_file.language, SourceLanguage::Python);

    let cls = find_sym(&py_file.symbols, "CheckoutService");
    assert_eq!(cls.kind, SymbolKind::Class);
    assert!(cls.exported);

    let method = find_sym(&py_file.symbols, "CheckoutService.process");
    assert_eq!(method.kind, SymbolKind::Method);
    assert!(method.exported);

    let pub_fn = find_sym(&py_file.symbols, "create_checkout");
    assert_eq!(pub_fn.kind, SymbolKind::Function);
    assert!(pub_fn.exported);

    let priv_fn = find_sym(&py_file.symbols, "_internal_helper");
    assert_eq!(priv_fn.kind, SymbolKind::Function);
    assert!(!priv_fn.exported);

    let pub_var = find_sym(&py_file.symbols, "DEFAULT_TTL");
    assert_eq!(pub_var.kind, SymbolKind::Variable);
    assert!(pub_var.exported);

    let priv_var = find_sym(&py_file.symbols, "_INTERNAL_SEED");
    assert!(!priv_var.exported);

    assert!(
        py_file
            .imports
            .iter()
            .any(|e| e.specifier.contains("session")
                && e.imported_names.contains(&"UserSession".to_string())),
        "expected relative Python import edge, got {:?}",
        py_file.imports
    );
    assert!(
        py_file
            .imports
            .iter()
            .any(|e| e.specifier.contains("pkg.helpers")),
        "expected dotted Python import edge, got {:?}",
        py_file.imports
    );

    // Go
    let go_src = r#"package checkout

import (
	"example.com/relay/auth"
)

type UserSession struct {
	UserID string
}

type TokenStore interface {
	Load(id string) bool
}

type TokenID string

const MaxRetries = 3
var defaultTimeout = 5

func NewSession(id string) *UserSession {
	return &UserSession{UserID: id}
}

func (s *UserSession) IsValid() bool {
	return s.UserID != ""
}

func privateCheck() bool {
	return auth.Check()
}
"#;
    let go_file = idx
        .index_source("checkout/service.go", go_src)
        .expect("index Go source");
    assert_eq!(go_file.language, SourceLanguage::Go);

    let s = find_sym(&go_file.symbols, "UserSession");
    assert_eq!(s.kind, SymbolKind::Struct);
    assert!(s.exported);

    let iface = find_sym(&go_file.symbols, "TokenStore");
    assert_eq!(iface.kind, SymbolKind::Interface);
    assert!(iface.exported);

    let alias = find_sym(&go_file.symbols, "TokenID");
    assert_eq!(alias.kind, SymbolKind::TypeAlias);
    assert!(alias.exported);

    let c = find_sym(&go_file.symbols, "MaxRetries");
    assert_eq!(c.kind, SymbolKind::Const);
    assert!(c.exported);

    let v = find_sym(&go_file.symbols, "defaultTimeout");
    assert_eq!(v.kind, SymbolKind::Variable);
    assert!(!v.exported);

    let f = find_sym(&go_file.symbols, "NewSession");
    assert_eq!(f.kind, SymbolKind::Function);
    assert!(f.exported);

    let m = find_sym(&go_file.symbols, "UserSession.IsValid");
    assert_eq!(m.kind, SymbolKind::Method);
    assert!(m.exported);

    let p = find_sym(&go_file.symbols, "privateCheck");
    assert_eq!(p.kind, SymbolKind::Function);
    assert!(!p.exported);

    assert!(
        go_file
            .imports
            .iter()
            .any(|e| e.specifier == "example.com/relay/auth"),
        "expected Go import edge, got {:?}",
        go_file.imports
    );
}

#[test]
fn treesitter_import_resolution_and_workspace_skip_dirs() {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    // Rust files
    write_file_utf8(&root.join("src/auth/mod.rs"), "pub mod session;\n");
    write_file_utf8(
        &root.join("src/auth/session.rs"),
        "pub struct UserSession { pub id: String }\n",
    );
    write_file_utf8(
        &root.join("src/checkout.rs"),
        "use crate::auth::session::UserSession;\npub fn run(_s: UserSession) {}\n",
    );

    // TypeScript files (including /index.ts probing)
    write_file_utf8(
        &root.join("web/auth/session.ts"),
        "export interface UserSession { userId: string }\n",
    );
    write_file_utf8(
        &root.join("web/models/index.ts"),
        "export type OrderId = string;\n",
    );
    write_file_utf8(
        &root.join("web/checkout.ts"),
        "import { UserSession } from './auth/session';\nimport { OrderId } from './models';\nexport function run(s: UserSession, o: OrderId) { return [s, o]; }\n",
    );

    // Python files (relative + package __init__.py)
    write_file_utf8(&root.join("pypkg/__init__.py"), "");
    write_file_utf8(
        &root.join("pypkg/session.py"),
        "class UserSession:\n    pass\n",
    );
    write_file_utf8(
        &root.join("pypkg/models/__init__.py"),
        "class Order:\n    pass\n",
    );
    write_file_utf8(
        &root.join("pypkg/checkout.py"),
        "from .session import UserSession\nimport pypkg.models\ndef run(): pass\n",
    );

    // Go files (non-test vs *_test.go)
    write_file_utf8(
        &root.join("goapp/auth/session.go"),
        "package auth\ntype UserSession struct{}\n",
    );
    write_file_utf8(
        &root.join("goapp/auth/session_test.go"),
        "package auth\nfunc TestSession() {}\n",
    );
    write_file_utf8(
        &root.join("goapp/checkout/service.go"),
        "package checkout\nimport \"example.com/demo/goapp/auth\"\nfunc Run() {}\n",
    );

    // Ignored directories that index_workspace MUST skip
    for skip in [
        ".git",
        ".relay",
        "target",
        "node_modules",
        ".venv",
        "dist",
        "build",
        "__pycache__",
    ] {
        write_file_utf8(
            &root.join(skip).join("ignored.rs"),
            "pub fn should_not_be_indexed() {}\n",
        );
    }

    let idx = TreeSitterIndexer::new();
    let ws = idx.index_workspace(root).expect("index_workspace");

    // Verify skipped directories were excluded
    for path in ws.files.keys() {
        for skip in [
            ".git/",
            ".relay/",
            "target/",
            "node_modules/",
            ".venv/",
            "dist/",
            "build/",
            "__pycache__/",
        ] {
            assert!(
                !path.starts_with(skip),
                "index_workspace must skip `{skip}`, but indexed `{path}`"
            );
        }
    }

    // Rust resolution
    let rs_importers: BTreeSet<&str> = ws
        .importers_of("src/auth/session.rs")
        .into_iter()
        .map(|f| f.file_path.as_str())
        .collect();
    assert!(
        rs_importers.contains("src/checkout.rs"),
        "expected src/checkout.rs to import src/auth/session.rs; importers={rs_importers:?}; checkout imports={:?}",
        ws.files.get("src/checkout.rs").map(|f| &f.imports)
    );
    assert!(
        rs_importers.contains("src/auth/mod.rs"),
        "expected src/auth/mod.rs (`pub mod session;`) to import src/auth/session.rs; importers={rs_importers:?}"
    );

    // TypeScript resolution (file + index.ts)
    let ts_session_importers: Vec<&str> = ws
        .importers_of("web/auth/session.ts")
        .into_iter()
        .map(|f| f.file_path.as_str())
        .collect();
    assert_eq!(ts_session_importers, vec!["web/checkout.ts"]);

    let ts_models_importers: Vec<&str> = ws
        .importers_of("web/models/index.ts")
        .into_iter()
        .map(|f| f.file_path.as_str())
        .collect();
    assert_eq!(ts_models_importers, vec!["web/checkout.ts"]);

    // Python resolution
    let py_session_importers: Vec<&str> = ws
        .importers_of("pypkg/session.py")
        .into_iter()
        .map(|f| f.file_path.as_str())
        .collect();
    assert_eq!(py_session_importers, vec!["pypkg/checkout.py"]);

    let py_models_importers: Vec<&str> = ws
        .importers_of("pypkg/models/__init__.py")
        .into_iter()
        .map(|f| f.file_path.as_str())
        .collect();
    assert_eq!(py_models_importers, vec!["pypkg/checkout.py"]);

    // Go resolution: resolves to non-test .go file, NOT *_test.go
    let go_checkout = idx
        .index_file(root, "goapp/checkout/service.go")
        .expect("index Go file")
        .expect("Go file exists");
    let go_edge = go_checkout
        .imports
        .iter()
        .find(|e| e.specifier == "example.com/demo/goapp/auth")
        .expect("Go auth import edge");
    assert!(
        go_edge
            .resolved_files
            .contains(&"goapp/auth/session.go".to_string()),
        "Go import must resolve to goapp/auth/session.go, got {:?}",
        go_edge.resolved_files
    );
    assert!(
        !go_edge
            .resolved_files
            .iter()
            .any(|p| p.ends_with("_test.go")),
        "Go import must exclude *_test.go files, got {:?}",
        go_edge.resolved_files
    );
}

#[test]
fn treesitter_content_hash_stability_syntax_errors_and_unsupported_extensions() {
    let idx = TreeSitterIndexer::new();

    // 1. Whitespace / indentation / CRLF stability vs signature change
    let lf_src = "pub fn verify(a: &str) -> bool {\n    !a.is_empty()\n}\n\npub fn untouched() -> u32 {\n    7\n}\n";
    let crlf_reformatted =
        "pub   fn   verify(a: &str) -> bool {\r\n        !a.is_empty()\r\n}\r\n\r\npub fn untouched() -> u32 {\r\n  7\r\n}\r\n";
    let sig_changed = "pub fn verify(a: &str, scope: &str) -> bool {\n    !a.is_empty() && !scope.is_empty()\n}\n\npub fn untouched() -> u32 {\n    7\n}\n";

    let idx_lf = idx.index_source("src/lib.rs", lf_src).expect("lf");
    let idx_crlf = idx
        .index_source("src/lib.rs", crlf_reformatted)
        .expect("crlf");
    let idx_changed = idx
        .index_source("src/lib.rs", sig_changed)
        .expect("changed");

    assert_eq!(
        find_sym(&idx_lf.symbols, "verify").content_hash,
        find_sym(&idx_crlf.symbols, "verify").content_hash,
        "content_hash must be invariant to whitespace/CRLF reformatting"
    );
    assert_ne!(
        find_sym(&idx_lf.symbols, "verify").content_hash,
        find_sym(&idx_changed.symbols, "verify").content_hash,
        "content_hash must change when a symbol signature/body changes"
    );
    assert_eq!(
        find_sym(&idx_lf.symbols, "untouched").content_hash,
        find_sym(&idx_changed.symbols, "untouched").content_hash,
        "editing one symbol must not alter untouched sibling content_hash"
    );

    // 2. Syntax-error tolerance (best-effort partial index, never panic)
    let broken_rs = "pub fn good_fn() -> u32 { 1 }\npub fn broken_fn( {\n";
    let partial_rs = idx
        .index_source("src/broken.rs", broken_rs)
        .expect("syntax errors must not fail index_source");
    assert!(
        partial_rs.symbols.iter().any(|s| s.name == "good_fn"),
        "best-effort partial index should recover valid sibling symbols, got {:?}",
        partial_rs.symbols
    );

    let broken_ts = "export function okFn() { return 1; }\nexport interface Broken { x: \n";
    let partial_ts = idx
        .index_source("src/broken.ts", broken_ts)
        .expect("TS syntax errors must not fail index_source");
    assert!(
        partial_ts.symbols.iter().any(|s| s.name == "okFn"),
        "best-effort TS partial index should recover okFn, got {:?}",
        partial_ts.symbols
    );

    // 3. Unsupported extensions & missing files
    assert!(!idx.supports("README.md"));
    assert!(!idx.supports("Cargo.toml"));

    let err = idx
        .index_source("README.md", "# Relay\n")
        .expect_err("unsupported extension must return Err(InvalidArgument)");
    assert!(
        matches!(err, RlyError::InvalidArgument(_)),
        "expected RlyError::InvalidArgument, got {err:?}"
    );

    let dir = TempDir::new().expect("tempdir");
    write_file_utf8(&dir.path().join("README.md"), "# Relay\n");
    assert_eq!(
        idx.index_file(dir.path(), "README.md")
            .expect("unsupported index_file"),
        None
    );
    assert_eq!(
        idx.index_file(dir.path(), "src/missing.rs")
            .expect("missing index_file"),
        None
    );
}
