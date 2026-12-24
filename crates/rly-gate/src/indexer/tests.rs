use std::fs;
use std::path::Path;

use rly_core::{RlyError, SourceLanguage, SymbolDef, SymbolIndexer, SymbolKind};
use tempfile::TempDir;

use super::TreeSitterIndexer;

fn find_sym<'a>(symbols: &'a [SymbolDef], name: &str) -> &'a SymbolDef {
    symbols
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("expected symbol `{name}`, got: {:?}", symbol_names(symbols)))
}

fn symbol_names(symbols: &[SymbolDef]) -> Vec<&str> {
    symbols.iter().map(|s| s.name.as_str()).collect()
}

fn write_fixture(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

#[test]
fn rust_extracts_symbols_visibility_methods_and_imports() {
    let src = r#"use crate::auth::session::UserSession;
use crate::auth::tokens::{AccessToken, RefreshToken as RT};
use crate::utils::*;
use super::shared::{self, Config};
use std::collections::HashMap;

pub mod session;
mod internal_mod {
    pub fn nested_ignored() {}
}

pub struct AuthService {
    pub active: bool,
}

struct PrivateHelper;

pub enum Role {
    Admin,
    User,
}

pub trait Authenticator {
    fn verify(&self) -> bool;
}

pub type SessionId = String;

pub const MAX_SESSIONS: usize = 128;
static DEFAULT_TIMEOUT: u64 = 30;

pub fn create_service() -> AuthService {
    fn local_inner() {}
    AuthService { active: true }
}

fn private_fn() {}

impl AuthService {
    pub fn validate(&self, token: &str) -> bool {
        !token.is_empty()
    }

    fn reset(&mut self) {
        self.active = false;
    }
}

impl<T> GenericBox<T> {
    pub(crate) fn unwrap_val(self) {}
}
"#;

    let idx = TreeSitterIndexer::new()
        .index_source("src/auth/mod.rs", src)
        .unwrap();
    assert_eq!(idx.language, SourceLanguage::Rust);
    assert_eq!(idx.file_path, "src/auth/mod.rs");

    let s = &idx.symbols;
    assert_eq!(find_sym(s, "session").kind, SymbolKind::Module);
    assert!(find_sym(s, "session").exported);

    assert_eq!(find_sym(s, "internal_mod").kind, SymbolKind::Module);
    assert!(!find_sym(s, "internal_mod").exported);
    // Nested functions inside inline modules or functions are NOT top-level symbols.
    assert!(!s.iter().any(|sym| sym.name == "nested_ignored"));
    assert!(!s.iter().any(|sym| sym.name == "local_inner"));

    assert_eq!(find_sym(s, "AuthService").kind, SymbolKind::Struct);
    assert!(find_sym(s, "AuthService").exported);
    assert_eq!(find_sym(s, "PrivateHelper").kind, SymbolKind::Struct);
    assert!(!find_sym(s, "PrivateHelper").exported);

    assert_eq!(find_sym(s, "Role").kind, SymbolKind::Enum);
    assert!(find_sym(s, "Role").exported);
    assert_eq!(find_sym(s, "Authenticator").kind, SymbolKind::Trait);
    assert!(find_sym(s, "Authenticator").exported);
    assert_eq!(find_sym(s, "SessionId").kind, SymbolKind::TypeAlias);
    assert!(find_sym(s, "SessionId").exported);
    assert_eq!(find_sym(s, "MAX_SESSIONS").kind, SymbolKind::Const);
    assert!(find_sym(s, "MAX_SESSIONS").exported);
    assert_eq!(find_sym(s, "DEFAULT_TIMEOUT").kind, SymbolKind::Const);
    assert!(!find_sym(s, "DEFAULT_TIMEOUT").exported);

    assert_eq!(find_sym(s, "create_service").kind, SymbolKind::Function);
    assert!(find_sym(s, "create_service").exported);
    assert_eq!(find_sym(s, "private_fn").kind, SymbolKind::Function);
    assert!(!find_sym(s, "private_fn").exported);

    assert_eq!(
        find_sym(s, "AuthService::validate").kind,
        SymbolKind::Method
    );
    assert!(find_sym(s, "AuthService::validate").exported);
    assert_eq!(find_sym(s, "AuthService::reset").kind, SymbolKind::Method);
    assert!(!find_sym(s, "AuthService::reset").exported);
    assert_eq!(
        find_sym(s, "GenericBox::unwrap_val").kind,
        SymbolKind::Method
    );
    assert!(find_sym(s, "GenericBox::unwrap_val").exported);

    // Imports (unresolved in `index_source`).
    assert!(idx.imports.iter().all(|e| e.resolved_files.is_empty()));
    let u1 = idx
        .imports
        .iter()
        .find(|e| e.specifier == "crate::auth::session::UserSession")
        .unwrap();
    assert_eq!(u1.imported_names, vec!["UserSession"]);
    assert_eq!(u1.line, 1);

    let u2 = idx
        .imports
        .iter()
        .find(|e| e.specifier == "crate::auth::tokens")
        .unwrap();
    assert_eq!(u2.imported_names, vec!["AccessToken", "RefreshToken"]);

    let u3 = idx
        .imports
        .iter()
        .find(|e| e.specifier == "crate::utils::*")
        .unwrap();
    assert!(u3.imported_names.is_empty());

    let u4 = idx
        .imports
        .iter()
        .find(|e| e.specifier == "super::shared")
        .unwrap();
    assert!(u4.imported_names.is_empty(), "`self` imports whole module");

    assert!(idx
        .imports
        .iter()
        .any(|e| e.specifier == "mod session" && e.imported_names.is_empty()));
}

#[test]
fn typescript_and_tsx_extract_symbols_and_imports() {
    let ts_src = r#"import { UserSession, verifyToken as check } from './auth/session';
import type { Role } from './types';
import * as utils from './utils';
export { LegacyId } from './legacy';
export * from './reexport';

export interface SessionPayload {
    userId: string;
}

export type SessionId = string;

export enum Status {
    Active,
    Revoked,
}

export class SessionStore {
    public get(id: string): UserSession | null {
        return null;
    }

    private prune(): void {}
}

export function createStore(): SessionStore {
    return new SessionStore();
}

export const buildSession = (id: string) => ({ id });
export const MAX_TTL = 3600;
let mutableState = 0;

function internalHelper() {}
function deferredExportFn() {}
export { deferredExportFn };
"#;

    let idx = TreeSitterIndexer::new()
        .index_source("src/store.ts", ts_src)
        .unwrap();
    assert_eq!(idx.language, SourceLanguage::TypeScript);

    let s = &idx.symbols;
    assert_eq!(find_sym(s, "SessionPayload").kind, SymbolKind::Interface);
    assert!(find_sym(s, "SessionPayload").exported);
    assert_eq!(find_sym(s, "SessionId").kind, SymbolKind::TypeAlias);
    assert!(find_sym(s, "SessionId").exported);
    assert_eq!(find_sym(s, "Status").kind, SymbolKind::Enum);
    assert!(find_sym(s, "Status").exported);
    assert_eq!(find_sym(s, "SessionStore").kind, SymbolKind::Class);
    assert!(find_sym(s, "SessionStore").exported);
    assert_eq!(find_sym(s, "SessionStore.get").kind, SymbolKind::Method);
    assert!(find_sym(s, "SessionStore.get").exported);
    assert_eq!(find_sym(s, "SessionStore.prune").kind, SymbolKind::Method);
    assert!(!find_sym(s, "SessionStore.prune").exported);
    assert_eq!(find_sym(s, "createStore").kind, SymbolKind::Function);
    assert!(find_sym(s, "createStore").exported);
    assert_eq!(find_sym(s, "buildSession").kind, SymbolKind::Function);
    assert!(find_sym(s, "buildSession").exported);
    assert_eq!(find_sym(s, "MAX_TTL").kind, SymbolKind::Const);
    assert!(find_sym(s, "MAX_TTL").exported);
    assert_eq!(find_sym(s, "mutableState").kind, SymbolKind::Variable);
    assert!(!find_sym(s, "mutableState").exported);
    assert_eq!(find_sym(s, "internalHelper").kind, SymbolKind::Function);
    assert!(!find_sym(s, "internalHelper").exported);
    assert!(find_sym(s, "deferredExportFn").exported);

    let imp1 = idx
        .imports
        .iter()
        .find(|e| e.specifier == "./auth/session")
        .unwrap();
    assert_eq!(imp1.imported_names, vec!["UserSession", "verifyToken"]);
    let imp_ns = idx
        .imports
        .iter()
        .find(|e| e.specifier == "./utils")
        .unwrap();
    assert!(imp_ns.imported_names.is_empty());
    let reexp = idx
        .imports
        .iter()
        .find(|e| e.specifier == "./legacy")
        .unwrap();
    assert_eq!(reexp.imported_names, vec!["LegacyId"]);

    // TSX grammar with JSX tags.
    let tsx_src = r#"import { UserSession } from './auth/session';

export interface ButtonProps {
    label: string;
}

export const SessionBadge = ({ label }: ButtonProps) => {
    return <span className="badge">{label}</span>;
};

export default function App() {
    return <SessionBadge label="ok" />;
}
"#;
    let tsx_idx = TreeSitterIndexer::new()
        .index_source("src/App.tsx", tsx_src)
        .unwrap();
    assert_eq!(tsx_idx.language, SourceLanguage::Tsx);
    assert_eq!(
        find_sym(&tsx_idx.symbols, "ButtonProps").kind,
        SymbolKind::Interface
    );
    assert_eq!(
        find_sym(&tsx_idx.symbols, "SessionBadge").kind,
        SymbolKind::Function
    );
    assert!(find_sym(&tsx_idx.symbols, "SessionBadge").exported);
    assert_eq!(find_sym(&tsx_idx.symbols, "App").kind, SymbolKind::Function);
    assert!(find_sym(&tsx_idx.symbols, "App").exported);
}

#[test]
fn javascript_extracts_esm_and_commonjs_require() {
    let js_src = r#"const { UserSession, verify: check } = require('./auth/session');
const config = require('./config');
const DirectProp = require('./tokens').Token;

export class Checkout {
    run() {
        return true;
    }
}

export const computeTotal = (items) => items.length;
var legacyFlag = false;
"#;

    let idx = TreeSitterIndexer::new()
        .index_source("src/checkout.js", js_src)
        .unwrap();
    assert_eq!(idx.language, SourceLanguage::JavaScript);

    assert_eq!(find_sym(&idx.symbols, "Checkout").kind, SymbolKind::Class);
    assert_eq!(
        find_sym(&idx.symbols, "Checkout.run").kind,
        SymbolKind::Method
    );
    assert_eq!(
        find_sym(&idx.symbols, "computeTotal").kind,
        SymbolKind::Function
    );
    assert_eq!(
        find_sym(&idx.symbols, "legacyFlag").kind,
        SymbolKind::Variable
    );
    assert!(!find_sym(&idx.symbols, "legacyFlag").exported);

    let req1 = idx
        .imports
        .iter()
        .find(|e| e.specifier == "./auth/session")
        .unwrap();
    assert_eq!(req1.imported_names, vec!["UserSession", "verify"]);
    let req2 = idx
        .imports
        .iter()
        .find(|e| e.specifier == "./config")
        .unwrap();
    assert!(req2.imported_names.is_empty());
    let req3 = idx
        .imports
        .iter()
        .find(|e| e.specifier == "./tokens")
        .unwrap();
    assert_eq!(req3.imported_names, vec!["Token"]);
}

#[test]
fn python_extracts_symbols_decorators_visibility_and_imports() {
    let py_src = r#"import os
import pkg.utils as utils
from .session import UserSession, Token as Tok
from ..shared import *

MAX_RETRIES = 3
_internal_cache: dict = {}

@dataclass
class AuthManager:
    def validate(self, tok: str) -> bool:
        return bool(tok)

    def _secret(self) -> None:
        pass

def public_fn(x: int) -> int:
    def nested():
        return 1
    return x + nested()

async def _private_async():
    return None
"#;

    let idx = TreeSitterIndexer::new()
        .index_source("pkg/auth/manager.py", py_src)
        .unwrap();
    assert_eq!(idx.language, SourceLanguage::Python);

    let s = &idx.symbols;
    assert_eq!(find_sym(s, "MAX_RETRIES").kind, SymbolKind::Variable);
    assert!(find_sym(s, "MAX_RETRIES").exported);
    assert_eq!(find_sym(s, "_internal_cache").kind, SymbolKind::Variable);
    assert!(!find_sym(s, "_internal_cache").exported);

    let cls = find_sym(s, "AuthManager");
    assert_eq!(cls.kind, SymbolKind::Class);
    assert!(cls.exported);
    assert_eq!(cls.start_line, 9);

    assert_eq!(find_sym(s, "AuthManager.validate").kind, SymbolKind::Method);
    assert!(find_sym(s, "AuthManager.validate").exported);
    assert_eq!(find_sym(s, "AuthManager._secret").kind, SymbolKind::Method);
    assert!(!find_sym(s, "AuthManager._secret").exported);

    let pfn = find_sym(s, "public_fn");
    assert_eq!(pfn.kind, SymbolKind::Function);
    assert!(pfn.exported);
    assert_eq!(pfn.start_line, 17);
    assert_eq!(pfn.end_line, 20);
    assert!(!s.iter().any(|sym| sym.name == "nested"));

    assert_eq!(find_sym(s, "_private_async").kind, SymbolKind::Function);
    assert!(!find_sym(s, "_private_async").exported);

    let from_sess = idx
        .imports
        .iter()
        .find(|e| e.specifier == ".session")
        .unwrap();
    assert_eq!(from_sess.imported_names, vec!["UserSession", "Token"]);
    let star = idx
        .imports
        .iter()
        .find(|e| e.specifier == "..shared")
        .unwrap();
    assert!(star.imported_names.is_empty());
    assert!(idx.imports.iter().any(|e| e.specifier == "pkg.utils"));
}

#[test]
fn go_extracts_symbols_methods_types_and_imports() {
    let go_src = r#"package auth

import (
    "fmt"
    "example.com/app/internal/tokens"
)

type UserSession struct {
    ID string
}

type Verifier interface {
    Verify(tok string) bool
}

type SessionID string
type AliasSession = UserSession

const (
    MaxTTL = 60
    minTTL = 5
)

var DefaultStore = "memory"
var localCounter int

func NewSession(id string) *UserSession {
    return &UserSession{ID: id}
}

func helper() {}

func (s *UserSession) Validate(tok string) bool {
    return fmt.Sprint(tok) != ""
}

func (s UserSession) clear() {}
"#;

    let idx = TreeSitterIndexer::new()
        .index_source("internal/auth/session.go", go_src)
        .unwrap();
    assert_eq!(idx.language, SourceLanguage::Go);

    let s = &idx.symbols;
    assert_eq!(find_sym(s, "UserSession").kind, SymbolKind::Struct);
    assert!(find_sym(s, "UserSession").exported);
    assert_eq!(find_sym(s, "Verifier").kind, SymbolKind::Interface);
    assert!(find_sym(s, "Verifier").exported);
    assert_eq!(find_sym(s, "SessionID").kind, SymbolKind::TypeAlias);
    assert!(find_sym(s, "SessionID").exported);
    assert_eq!(find_sym(s, "AliasSession").kind, SymbolKind::TypeAlias);
    assert!(find_sym(s, "AliasSession").exported);

    assert_eq!(find_sym(s, "MaxTTL").kind, SymbolKind::Const);
    assert!(find_sym(s, "MaxTTL").exported);
    assert_eq!(find_sym(s, "minTTL").kind, SymbolKind::Const);
    assert!(!find_sym(s, "minTTL").exported);

    assert_eq!(find_sym(s, "DefaultStore").kind, SymbolKind::Variable);
    assert!(find_sym(s, "DefaultStore").exported);
    assert_eq!(find_sym(s, "localCounter").kind, SymbolKind::Variable);
    assert!(!find_sym(s, "localCounter").exported);

    assert_eq!(find_sym(s, "NewSession").kind, SymbolKind::Function);
    assert!(find_sym(s, "NewSession").exported);
    assert_eq!(find_sym(s, "helper").kind, SymbolKind::Function);
    assert!(!find_sym(s, "helper").exported);

    assert_eq!(find_sym(s, "UserSession.Validate").kind, SymbolKind::Method);
    assert!(find_sym(s, "UserSession.Validate").exported);
    assert_eq!(find_sym(s, "UserSession.clear").kind, SymbolKind::Method);
    assert!(!find_sym(s, "UserSession.clear").exported);

    assert_eq!(idx.imports.len(), 2);
    assert_eq!(idx.imports[0].specifier, "fmt");
    assert_eq!(idx.imports[1].specifier, "example.com/app/internal/tokens");
    assert!(idx.imports[1].imported_names.is_empty());
}

#[test]
fn content_hash_is_stable_across_reformatting_and_changes_on_signature_edit() {
    let idx = TreeSitterIndexer::new();
    let v1 = "pub fn authenticate(user: &str, token: &str) -> bool {\n    !user.is_empty() && !token.is_empty()\n}\n";
    let v1_reformatted = "pub fn authenticate(user: &str,   token: &str) -> bool {\r\n        !user.is_empty()\r\n        && !token.is_empty()\r\n}\r\n";
    let v2_sig_change = "pub fn authenticate(user: &str, token: &str, scope: &str) -> bool {\n    !user.is_empty() && !token.is_empty()\n}\n";

    let i1 = idx.index_source("src/auth.rs", v1).unwrap();
    let i1_fmt = idx.index_source("src/auth.rs", v1_reformatted).unwrap();
    let i2 = idx.index_source("src/auth.rs", v2_sig_change).unwrap();

    let h1 = &find_sym(&i1.symbols, "authenticate").content_hash;
    let h1_fmt = &find_sym(&i1_fmt.symbols, "authenticate").content_hash;
    let h2 = &find_sym(&i2.symbols, "authenticate").content_hash;

    assert_eq!(h1.len(), 16);
    assert!(h1.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(h1, h1_fmt);
    assert_ne!(h1, h2);
}

#[test]
fn import_resolution_works_for_ts_js_python_rust_and_go() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let idx = TreeSitterIndexer::new();

    // --- TypeScript / JS ---
    write_fixture(root, "src/auth/session.ts", "export class UserSession {}\n");
    write_fixture(
        root,
        "src/ui/index.tsx",
        "export const Button = () => <div />;\n",
    );
    write_fixture(root, "src/utils.js", "export function util() {}\n");
    write_fixture(
        root,
        "src/checkout.ts",
        "import { UserSession } from './auth/session';\n\
         import { Button } from './ui';\n\
         import { util } from './utils';\n\
         import { UserSession as S2 } from './auth/session.js';\n\
         import React from 'react';\n",
    );
    let ts_file = idx.index_file(root, "src/checkout.ts").unwrap().unwrap();
    assert_eq!(
        ts_file.imports[0].resolved_files,
        vec!["src/auth/session.ts"]
    );
    assert_eq!(ts_file.imports[1].resolved_files, vec!["src/ui/index.tsx"]);
    assert_eq!(ts_file.imports[2].resolved_files, vec!["src/utils.js"]);
    assert_eq!(
        ts_file.imports[3].resolved_files,
        vec!["src/auth/session.ts"]
    );
    assert!(ts_file.imports[4].resolved_files.is_empty());

    // --- Python ---
    write_fixture(root, "pyapp/__init__.py", "");
    write_fixture(root, "pyapp/auth/__init__.py", "AUTH_VER = 1\n");
    write_fixture(
        root,
        "pyapp/auth/session.py",
        "class UserSession:\n    pass\n",
    );
    write_fixture(root, "pyapp/shared/types.py", "class Id:\n    pass\n");
    write_fixture(
        root,
        "pyapp/auth/checkout.py",
        "from .session import UserSession\n\
         from ..shared.types import Id\n\
         import pyapp.auth\n\
         from . import session\n\
         import os\n",
    );
    let py_file = idx
        .index_file(root, "pyapp/auth/checkout.py")
        .unwrap()
        .unwrap();
    assert_eq!(
        py_file.imports[0].resolved_files,
        vec!["pyapp/auth/session.py"]
    );
    assert_eq!(py_file.imports[0].imported_names, vec!["UserSession"]);
    assert_eq!(
        py_file.imports[1].resolved_files,
        vec!["pyapp/shared/types.py"]
    );
    assert_eq!(
        py_file.imports[2].resolved_files,
        vec!["pyapp/auth/__init__.py"]
    );
    assert_eq!(
        py_file.imports[3].resolved_files,
        vec!["pyapp/auth/session.py"]
    );
    assert!(py_file.imports[3].imported_names.is_empty());
    assert!(py_file.imports[4].resolved_files.is_empty());

    // --- Rust (nested crate under `crates/demo/src`) ---
    write_fixture(
        root,
        "crates/demo/src/lib.rs",
        "pub mod auth;\npub struct RootCfg;\n",
    );
    write_fixture(
        root,
        "crates/demo/src/auth/mod.rs",
        "pub mod session;\npub mod nested;\n",
    );
    write_fixture(
        root,
        "crates/demo/src/auth/session.rs",
        "pub struct UserSession;\n",
    );
    write_fixture(
        root,
        "crates/demo/src/auth/nested/mod.rs",
        "pub fn deep() {}\n",
    );
    write_fixture(
        root,
        "crates/demo/src/auth/checkout.rs",
        "use crate::auth::session::UserSession;\n\
         use crate::auth::session;\n\
         use crate::auth::nested::deep;\n\
         use crate::RootCfg;\n\
         use super::session::UserSession as SuperSess;\n\
         use std::fmt;\n",
    );
    let rs_lib = idx
        .index_file(root, "crates/demo/src/lib.rs")
        .unwrap()
        .unwrap();
    assert_eq!(
        rs_lib.imports[0].resolved_files,
        vec!["crates/demo/src/auth/mod.rs"]
    );

    let rs_checkout = idx
        .index_file(root, "crates/demo/src/auth/checkout.rs")
        .unwrap()
        .unwrap();
    assert_eq!(
        rs_checkout.imports[0].resolved_files,
        vec!["crates/demo/src/auth/session.rs"]
    );
    assert_eq!(rs_checkout.imports[0].imported_names, vec!["UserSession"]);
    assert_eq!(
        rs_checkout.imports[1].resolved_files,
        vec!["crates/demo/src/auth/session.rs"]
    );
    assert!(
        rs_checkout.imports[1].imported_names.is_empty(),
        "module import clears imported_names"
    );
    assert_eq!(
        rs_checkout.imports[2].resolved_files,
        vec!["crates/demo/src/auth/nested/mod.rs"]
    );
    assert_eq!(rs_checkout.imports[2].imported_names, vec!["deep"]);
    assert_eq!(
        rs_checkout.imports[3].resolved_files,
        vec!["crates/demo/src/lib.rs"]
    );
    assert_eq!(rs_checkout.imports[3].imported_names, vec!["RootCfg"]);
    assert_eq!(
        rs_checkout.imports[4].resolved_files,
        vec!["crates/demo/src/auth/session.rs"]
    );
    assert!(rs_checkout.imports[5].resolved_files.is_empty());

    // --- Go (suffix-matched without go.mod, and with go.mod) ---
    write_fixture(
        root,
        "internal/auth/session.go",
        "package auth\ntype UserSession struct{}\n",
    );
    write_fixture(
        root,
        "internal/auth/token.go",
        "package auth\ntype Token struct{}\n",
    );
    write_fixture(
        root,
        "internal/auth/session_test.go",
        "package auth\nfunc TestSession() {}\n",
    );
    write_fixture(
        root,
        "cmd/server/main.go",
        "package main\nimport (\n\t\"fmt\"\n\t\"example.com/myrepo/internal/auth\"\n)\nfunc main() {}\n",
    );
    let go_main = idx.index_file(root, "cmd/server/main.go").unwrap().unwrap();
    assert!(go_main.imports[0].resolved_files.is_empty());
    assert_eq!(
        go_main.imports[1].resolved_files,
        vec!["internal/auth/session.go", "internal/auth/token.go"]
    );

    // With explicit `go.mod` matching the module path.
    write_fixture(root, "go.mod", "module example.com/myrepo\n\ngo 1.22\n");
    let go_main_mod = idx.index_file(root, "cmd/server/main.go").unwrap().unwrap();
    assert!(go_main_mod.imports[0].resolved_files.is_empty());
    assert_eq!(
        go_main_mod.imports[1].resolved_files,
        vec!["internal/auth/session.go", "internal/auth/token.go"]
    );
}

#[test]
fn syntax_errors_are_tolerated_and_unsupported_extensions_handled() {
    let idx = TreeSitterIndexer::new();

    // Unsupported extension.
    let err = idx.index_source("README.md", "# hello").unwrap_err();
    assert!(matches!(err, RlyError::InvalidArgument(_)));

    let dir = TempDir::new().unwrap();
    write_fixture(dir.path(), "README.md", "# hello");
    assert_eq!(idx.index_file(dir.path(), "README.md").unwrap(), None);
    assert_eq!(
        idx.index_file(dir.path(), "src/nonexistent.rs").unwrap(),
        None
    );

    // Broken syntax in Rust, TS, Python, Go never panics and salvages valid items.
    let broken_rs =
        "pub fn before_err() -> i32 { 1 }\npub fn broken( {\npub fn after_err() -> i32 { 2 }\n";
    let rs = idx.index_source("src/broken.rs", broken_rs).unwrap();
    assert!(rs.symbols.iter().any(|s| s.name == "before_err"));

    let broken_ts = "export function okOne() { return 1; }\nexport class Broken { (\nexport const okTwo = 42;\n";
    let ts = idx.index_source("src/broken.ts", broken_ts).unwrap();
    assert!(ts.symbols.iter().any(|s| s.name == "okOne"));

    let broken_py = "def good_py():\n    return 1\n\ndef bad_py(:\n    pass\n";
    let py = idx.index_source("src/broken.py", broken_py).unwrap();
    assert!(py.symbols.iter().any(|s| s.name == "good_py"));

    let broken_go = "package p\nfunc GoodGo() {}\nfunc BadGo( {\n";
    let go = idx.index_source("src/broken.go", broken_go).unwrap();
    assert!(go.symbols.iter().any(|s| s.name == "GoodGo"));
}

#[test]
fn index_workspace_skips_ignored_dirs_and_computes_importers() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    write_fixture(root, "src/auth/session.ts", "export class UserSession {}\n");
    write_fixture(
        root,
        "src/checkout.ts",
        "import { UserSession } from './auth/session';\nexport function checkout() {}\n",
    );
    write_fixture(root, "README.md", "ignored");
    // Files inside skipped directories must not be indexed.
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
        write_fixture(root, &format!("{skip}/ignored.ts"), "export const X = 1;\n");
    }

    let ws_idx = TreeSitterIndexer::new().index_workspace(root).unwrap();
    let keys: Vec<&str> = ws_idx.files.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["src/auth/session.ts", "src/checkout.ts"]);

    let importers = ws_idx.importers_of("src\\auth\\session.ts");
    assert_eq!(importers.len(), 1);
    assert_eq!(importers[0].file_path, "src/checkout.ts");
}

#[test]
fn python_multiline_imports_and_go_grouped_decls_and_generics() {
    let idx = TreeSitterIndexer::new();

    let py_src = "from pkg.auth import (\n    UserSession,\n    Token as Tok,\n)\n";
    let py = idx.index_source("app/main.py", py_src).unwrap();
    assert_eq!(py.imports.len(), 1);
    assert_eq!(py.imports[0].specifier, "pkg.auth");
    assert_eq!(py.imports[0].imported_names, vec!["UserSession", "Token"]);

    let go_src = r#"package cache

type (
    Cache[T any] struct {
        data map[string]T
    }
    Reader interface {
        Read() error
    }
)

const First, second = 1, 2

func (c *Cache[T]) Get(key string) T {
    return c.data[key]
}
"#;
    let go = idx.index_source("cache/cache.go", go_src).unwrap();
    assert_eq!(find_sym(&go.symbols, "Cache").kind, SymbolKind::Struct);
    assert!(find_sym(&go.symbols, "Cache").exported);
    assert_eq!(find_sym(&go.symbols, "Reader").kind, SymbolKind::Interface);
    assert_eq!(find_sym(&go.symbols, "First").kind, SymbolKind::Const);
    assert!(find_sym(&go.symbols, "First").exported);
    assert_eq!(find_sym(&go.symbols, "second").kind, SymbolKind::Const);
    assert!(!find_sym(&go.symbols, "second").exported);
    assert_eq!(find_sym(&go.symbols, "Cache.Get").kind, SymbolKind::Method);
    assert!(find_sym(&go.symbols, "Cache.Get").exported);
}

// ---------------------------------------------------------------------------
// Wave 4 Hardening Tests
// ---------------------------------------------------------------------------

#[test]
fn utf8_bom_is_stripped_across_all_languages_and_go_mod() {
    let idx = TreeSitterIndexer::new();
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let rs_plain = "pub fn bom_rust() -> i32 { 1 }\n";
    let rs_bom = format!("\u{FEFF}{rs_plain}");
    let i_plain = idx.index_source("src/lib.rs", rs_plain).unwrap();
    let i_bom = idx.index_source("src/lib.rs", &rs_bom).unwrap();
    assert_eq!(
        find_sym(&i_bom.symbols, "bom_rust").content_hash,
        find_sym(&i_plain.symbols, "bom_rust").content_hash
    );
    assert_eq!(find_sym(&i_bom.symbols, "bom_rust").start_line, 1);
    assert!(find_sym(&i_bom.symbols, "bom_rust").exported);

    // Write actual raw UTF-8 BOM bytes (EF BB BF) to disk for all 5 languages + go.mod.
    let write_bom = |rel: &str, body: &str| {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(body.as_bytes());
        fs::write(full, bytes).unwrap();
    };

    write_bom("src/bom.rs", "use crate::other::Item;\npub struct BomRs;\n");
    write_bom(
        "src/bom.ts",
        "import { Foo } from './dep';\nexport function bomTs() { return 1; }\n",
    );
    write_bom(
        "src/bom.js",
        "const { x } = require('./dep');\nexport const bomJs = () => x;\n",
    );
    write_bom(
        "src/bom.py",
        "from .dep import Thing\ndef bom_py():\n    return 1\n",
    );
    write_bom("go.mod", "module example.com/bommod\n\ngo 1.22\n");
    write_bom("pkg/dep/dep.go", "package dep\nfunc DepFn() {}\n");
    write_bom(
        "pkg/main.go",
        "package main\nimport \"example.com/bommod/pkg/dep\"\nfunc BomGo() {}\n",
    );

    let rs_f = idx.index_file(root, "src/bom.rs").unwrap().unwrap();
    assert!(find_sym(&rs_f.symbols, "BomRs").exported);
    assert_eq!(rs_f.imports[0].specifier, "crate::other::Item");

    let ts_f = idx.index_file(root, "src/bom.ts").unwrap().unwrap();
    assert!(find_sym(&ts_f.symbols, "bomTs").exported);
    assert_eq!(ts_f.imports[0].specifier, "./dep");

    let js_f = idx.index_file(root, "src/bom.js").unwrap().unwrap();
    assert!(find_sym(&js_f.symbols, "bomJs").exported);
    assert_eq!(js_f.imports[0].specifier, "./dep");

    let py_f = idx.index_file(root, "src/bom.py").unwrap().unwrap();
    assert!(find_sym(&py_f.symbols, "bom_py").exported);
    assert_eq!(py_f.imports[0].specifier, ".dep");

    let go_f = idx.index_file(root, "pkg/main.go").unwrap().unwrap();
    assert!(find_sym(&go_f.symbols, "BomGo").exported);
    assert_eq!(go_f.imports[0].resolved_files, vec!["pkg/dep/dep.go"]);
}

#[test]
fn crlf_only_files_preserve_spans_symbols_imports_and_hashes() {
    let idx = TreeSitterIndexer::new();

    let rs_lf = "pub struct Alpha {\n    pub x: i32,\n}\n\npub fn beta() -> i32 {\n    1\n}\n";
    let rs_crlf = rs_lf.replace('\n', "\r\n");
    let i_lf = idx.index_source("src/a.rs", rs_lf).unwrap();
    let i_crlf = idx.index_source("src/a.rs", &rs_crlf).unwrap();
    assert_eq!(find_sym(&i_crlf.symbols, "Alpha").start_line, 1);
    assert_eq!(find_sym(&i_crlf.symbols, "Alpha").end_line, 3);
    assert_eq!(find_sym(&i_crlf.symbols, "beta").start_line, 5);
    assert_eq!(find_sym(&i_crlf.symbols, "beta").end_line, 7);
    assert_eq!(
        find_sym(&i_crlf.symbols, "Alpha").content_hash,
        find_sym(&i_lf.symbols, "Alpha").content_hash
    );

    let py_crlf = "from ..shared import (\r\n    Session,\r\n)\r\n\r\n@decorator\r\ndef run(s):\r\n    return s\r\n";
    let py = idx.index_source("pkg/sub/a.py", py_crlf).unwrap();
    assert_eq!(py.imports[0].specifier, "..shared");
    assert_eq!(py.imports[0].imported_names, vec!["Session"]);
    let run = find_sym(&py.symbols, "run");
    assert_eq!(run.start_line, 5);
    assert_eq!(run.end_line, 7);

    let ts_crlf = "export interface Opts {\r\n    id: string;\r\n}\r\nexport const fn1 = () => 1;";
    let ts = idx.index_source("src/a.ts", ts_crlf).unwrap();
    assert_eq!(find_sym(&ts.symbols, "Opts").start_line, 1);
    assert_eq!(find_sym(&ts.symbols, "Opts").end_line, 3);
    assert_eq!(find_sym(&ts.symbols, "fn1").start_line, 4);
    assert_eq!(find_sym(&ts.symbols, "fn1").end_line, 4);

    let go_crlf =
        "//go:build linux\r\n\r\npackage p\r\n\r\nfunc Run() int {\r\n\treturn 1\r\n}\r\n";
    let go = idx.index_source("p/a.go", go_crlf).unwrap();
    assert_eq!(find_sym(&go.symbols, "Run").start_line, 5);
    assert_eq!(find_sym(&go.symbols, "Run").end_line, 7);
}

#[test]
fn files_over_four_mib_are_skipped_without_blowing_up() {
    use super::MAX_INDEXED_FILE_BYTES;

    let idx = TreeSitterIndexer::new();
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let limit = MAX_INDEXED_FILE_BYTES as usize;
    assert_eq!(limit, 4 * 1024 * 1024);

    // 1. `index_source` with > 4 MiB returns an empty FileIndex promptly (no panic/hang).
    let mut oversized = String::with_capacity(limit + 64);
    oversized.push_str("pub fn first() {}\n");
    oversized.push_str(&" ".repeat(limit));
    let over_idx = idx.index_source("src/generated.rs", &oversized).unwrap();
    assert_eq!(over_idx.file_path, "src/generated.rs");
    assert!(over_idx.symbols.is_empty());
    assert!(over_idx.imports.is_empty());

    // Unsupported extension still errors even when oversized.
    assert!(matches!(
        idx.index_source("blob.bin", &oversized),
        Err(RlyError::InvalidArgument(_))
    ));

    // 2. `index_file` and `index_workspace` skip files > 4 MiB while still indexing files <= 4 MiB.
    write_fixture(root, "src/normal.rs", "pub fn ok() {}\n");
    write_fixture(root, "src/huge.rs", &oversized);

    let mut at_limit = String::with_capacity(limit);
    let prefix = "pub fn exact_limit() {}\n// ";
    at_limit.push_str(prefix);
    at_limit.push_str(&"a".repeat(limit - prefix.len()));
    assert_eq!(at_limit.len(), limit);
    write_fixture(root, "src/exact.rs", &at_limit);

    assert_eq!(idx.index_file(root, "src/huge.rs").unwrap(), None);
    let exact = idx.index_file(root, "src/exact.rs").unwrap().unwrap();
    assert!(find_sym(&exact.symbols, "exact_limit").exported);

    let ws = idx.index_workspace(root).unwrap();
    assert!(ws.files.contains_key("src/normal.rs"));
    assert!(ws.files.contains_key("src/exact.rs"));
    assert!(!ws.files.contains_key("src/huge.rs"));
}

#[test]
fn rust_visibility_modifiers_distinguish_pub_crate_super_in_and_pub_self() {
    let idx = TreeSitterIndexer::new();
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let src = r#"pub mod pub_sub;
pub(crate) mod crate_sub;

pub fn bare_pub() {}
pub(crate) fn crate_pub() {}
pub(super) fn super_pub() {}
pub(in crate::auth) fn in_path_pub() {}
pub(self) fn self_only() {}
pub(in self) fn in_self_only() {}
pub ( in   self ) fn spaced_self_only() {}
fn private_fn() {}

pub(crate) struct CrateStruct;
pub(self) struct SelfStruct;

impl CrateStruct {
    pub fn m_pub(&self) {}
    pub(crate) fn m_crate(&self) {}
    pub(self) fn m_self(&self) {}
    fn m_priv(&self) {}
}
"#;

    let file = idx.index_source("src/auth/mod.rs", src).unwrap();
    let s = &file.symbols;

    assert!(find_sym(s, "pub_sub").exported);
    assert!(find_sym(s, "crate_sub").exported);
    assert!(find_sym(s, "bare_pub").exported);
    assert!(find_sym(s, "crate_pub").exported);
    assert!(find_sym(s, "super_pub").exported);
    assert!(find_sym(s, "in_path_pub").exported);
    assert!(!find_sym(s, "self_only").exported);
    assert!(!find_sym(s, "in_self_only").exported);
    assert!(!find_sym(s, "spaced_self_only").exported);
    assert!(!find_sym(s, "private_fn").exported);
    assert!(find_sym(s, "CrateStruct").exported);
    assert!(!find_sym(s, "SelfStruct").exported);
    assert!(find_sym(s, "CrateStruct::m_pub").exported);
    assert!(find_sym(s, "CrateStruct::m_crate").exported);
    assert!(!find_sym(s, "CrateStruct::m_self").exported);
    assert!(!find_sym(s, "CrateStruct::m_priv").exported);

    // Changing `pub(crate)` to `pub` alters content_hash.
    let v_crate = idx
        .index_source("src/x.rs", "pub(crate) fn api() -> u32 { 1 }\n")
        .unwrap();
    let v_pub = idx
        .index_source("src/x.rs", "pub fn api() -> u32 { 1 }\n")
        .unwrap();
    assert_ne!(
        find_sym(&v_crate.symbols, "api").content_hash,
        find_sym(&v_pub.symbols, "api").content_hash
    );

    // `pub(crate) mod crate_sub;` resolves as a module import edge.
    write_fixture(root, "src/auth/mod.rs", "pub(crate) mod crate_sub;\n");
    write_fixture(root, "src/auth/crate_sub.rs", "pub(crate) fn helper() {}\n");
    let resolved = idx.index_file(root, "src/auth/mod.rs").unwrap().unwrap();
    assert_eq!(
        resolved.imports[0].resolved_files,
        vec!["src/auth/crate_sub.rs"]
    );
}

#[test]
fn typescript_local_aliased_exports_and_star_namespace_reexports() {
    let idx = TreeSitterIndexer::new();

    let v1 = r#"function internalFn() { return 1; }
class InternalSvc {
    public run() { return 1; }
    private secret() { return 2; }
}
const sameName = 42;
function defaultImpl() { return 0; }

export { internalFn as publicFn, InternalSvc as PublicSvc, sameName, defaultImpl as default };
export * from './star';
export * as nsHelpers from './helpers';
export { Orig as Renamed } from './re';
"#;

    let f1 = idx.index_source("src/mod.ts", v1).unwrap();
    let s = &f1.symbols;

    // Original local items are marked exported while private class methods remain non-exported.
    assert!(find_sym(s, "internalFn").exported);
    assert!(find_sym(s, "InternalSvc").exported);
    assert!(find_sym(s, "InternalSvc.run").exported);
    assert!(!find_sym(s, "InternalSvc.secret").exported);
    assert!(find_sym(s, "sameName").exported);
    assert!(find_sym(s, "defaultImpl").exported);

    // Exported aliases are emitted as exported symbols with matching kind.
    assert_eq!(find_sym(s, "publicFn").kind, SymbolKind::Function);
    assert!(find_sym(s, "publicFn").exported);
    assert_eq!(find_sym(s, "PublicSvc").kind, SymbolKind::Class);
    assert!(find_sym(s, "PublicSvc").exported);

    // Editing `internalFn` updates the hash of BOTH `internalFn` and its alias `publicFn`.
    let v2 = v1.replace("return 1;", "return 99;");
    let f2 = idx.index_source("src/mod.ts", &v2).unwrap();
    assert_ne!(
        find_sym(&f1.symbols, "publicFn").content_hash,
        find_sym(&f2.symbols, "publicFn").content_hash
    );

    // Re-export import edges extracted cleanly.
    let star_edge = f1.imports.iter().find(|e| e.specifier == "./star").unwrap();
    assert!(star_edge.imported_names.is_empty());
    let ns_edge = f1
        .imports
        .iter()
        .find(|e| e.specifier == "./helpers")
        .unwrap();
    assert!(ns_edge.imported_names.is_empty());
    let named_edge = f1.imports.iter().find(|e| e.specifier == "./re").unwrap();
    assert_eq!(named_edge.imported_names, vec!["Orig"]);
}

#[test]
fn typescript_reexports_through_index_ts_barrels_and_cycles() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let idx = TreeSitterIndexer::new();

    write_fixture(
        root,
        "src/auth/session.ts",
        "export class UserSession { id = ''; }\n",
    );
    write_fixture(
        root,
        "src/auth/audit.ts",
        "export class AuditLog { ts = 0; }\n",
    );
    write_fixture(
        root,
        "src/auth/helpers.ts",
        "export function hashToken(t: string) { return t; }\n",
    );
    write_fixture(
        root,
        "src/auth/store.ts",
        "export default class DefaultStore {}\n",
    );
    write_fixture(
        root,
        "src/auth/index.ts",
        "export { UserSession } from './session';\n\
         export { UserSession as AuthSession } from './session';\n\
         export { AuditLog } from './audit';\n\
         export * as helpers from './helpers';\n\
         export { default as SessionStore } from './store';\n",
    );
    write_fixture(
        root,
        "src/star/index.ts",
        "export * from '../auth/session';\nexport * from '../auth/audit';\n",
    );
    // Nested barrel: src/index.ts -> src/auth/index.ts -> src/auth/session.ts
    write_fixture(root, "src/index.ts", "export * from './auth';\n");

    // 1. Named import through `index.ts` follows only the matching re-export target.
    write_fixture(
        root,
        "src/consumer_named.ts",
        "import { UserSession } from './auth';\nexport const x = UserSession;\n",
    );
    let named = idx
        .index_file(root, "src/consumer_named.ts")
        .unwrap()
        .unwrap();
    assert_eq!(
        named.imports[0].resolved_files,
        vec!["src/auth/index.ts", "src/auth/session.ts"]
    );
    assert!(!named.imports[0]
        .resolved_files
        .contains(&"src/auth/audit.ts".to_string()));

    // 2. Aliased re-export (`UserSession as AuthSession`) records original symbol name too.
    write_fixture(
        root,
        "src/consumer_alias.ts",
        "import { AuthSession } from './auth';\nexport const y = AuthSession;\n",
    );
    let aliased = idx
        .index_file(root, "src/consumer_alias.ts")
        .unwrap()
        .unwrap();
    assert_eq!(
        aliased.imports[0].resolved_files,
        vec!["src/auth/index.ts", "src/auth/session.ts"]
    );
    assert!(aliased.imports[0]
        .imported_names
        .contains(&"UserSession".to_string()));

    // 3. `export * from` barrel resolves through both star targets while keeping named filter.
    write_fixture(
        root,
        "src/consumer_star.ts",
        "import { UserSession } from './star';\nexport const z = UserSession;\n",
    );
    let star = idx
        .index_file(root, "src/consumer_star.ts")
        .unwrap()
        .unwrap();
    assert!(star.imports[0]
        .resolved_files
        .contains(&"src/star/index.ts".to_string()));
    assert!(star.imports[0]
        .resolved_files
        .contains(&"src/auth/session.ts".to_string()));
    assert_eq!(star.imports[0].imported_names, vec!["UserSession"]);

    // 4. `export * as helpers` and `export { default as SessionStore }` add wildcard companion edges.
    write_fixture(
        root,
        "src/consumer_ns_default.ts",
        "import { helpers, SessionStore } from './auth';\nexport const w = [helpers, SessionStore];\n",
    );
    let ns_def = idx
        .index_file(root, "src/consumer_ns_default.ts")
        .unwrap()
        .unwrap();
    let all_resolved: Vec<&str> = ns_def
        .imports
        .iter()
        .flat_map(|e| e.resolved_files.iter().map(String::as_str))
        .collect();
    assert!(all_resolved.contains(&"src/auth/helpers.ts"));
    assert!(all_resolved.contains(&"src/auth/store.ts"));

    // 5. Nested two-hop barrel (`src/index.ts` -> `src/auth/index.ts` -> `src/auth/session.ts`).
    write_fixture(
        root,
        "src/consumer_nested.ts",
        "import { UserSession } from '.';\nexport const n = UserSession;\n",
    );
    let nested = idx
        .index_file(root, "src/consumer_nested.ts")
        .unwrap()
        .unwrap();
    assert!(nested.imports[0]
        .resolved_files
        .contains(&"src/auth/session.ts".to_string()));

    // 6. Cyclic barrels (`cyc_a/index.ts` <-> `cyc_b/index.ts`) terminate cleanly.
    write_fixture(root, "src/cyc_a/index.ts", "export * from '../cyc_b';\n");
    write_fixture(root, "src/cyc_b/index.ts", "export * from '../cyc_a';\n");
    write_fixture(
        root,
        "src/consumer_cycle.ts",
        "import { Anything } from './cyc_a';\nexport const c = Anything;\n",
    );
    let cyc = idx
        .index_file(root, "src/consumer_cycle.ts")
        .unwrap()
        .unwrap();
    assert_eq!(
        cyc.imports[0].resolved_files,
        vec!["src/cyc_a/index.ts", "src/cyc_b/index.ts"]
    );
}

#[test]
fn python_relative_imports_with_double_and_triple_dots() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let idx = TreeSitterIndexer::new();

    write_fixture(root, "app/__init__.py", "APP_VERSION = '1'\n");
    write_fixture(
        root,
        "app/common.py",
        "def shared_helper():\n    return 1\n",
    );
    write_fixture(root, "app/core/__init__.py", "CORE_FLAG = True\n");
    write_fixture(root, "app/core/models.py", "class UserSession:\n    pass\n");
    write_fixture(root, "app/core/sub/__init__.py", "");
    write_fixture(
        root,
        "app/core/sub/worker.py",
        "from .. import models, CORE_FLAG\n\
         from ..models import UserSession\n\
         from .. models import UserSession as SpacedSession\n\
         from .. import *\n\
         from ...common import shared_helper\n\
         from .....too_far import Missing\n",
    );

    let worker = idx
        .index_file(root, "app/core/sub/worker.py")
        .unwrap()
        .unwrap();

    // `from .. import models, CORE_FLAG` splits into submodule + parent __init__.py symbol.
    assert!(worker.imports.iter().any(|e| {
        e.specifier == ".."
            && e.resolved_files == vec!["app/core/models.py"]
            && e.imported_names.is_empty()
    }));
    assert!(worker.imports.iter().any(|e| {
        e.specifier == ".."
            && e.resolved_files == vec!["app/core/__init__.py"]
            && e.imported_names == vec!["CORE_FLAG"]
    }));

    // `from ..models import UserSession`
    assert!(worker.imports.iter().any(|e| {
        e.specifier == "..models"
            && e.resolved_files == vec!["app/core/models.py"]
            && e.imported_names == vec!["UserSession"]
    }));

    // `from .. models import UserSession as SpacedSession` (space after `..`)
    assert!(worker.imports.iter().any(|e| {
        e.specifier == ".. models"
            && e.resolved_files == vec!["app/core/models.py"]
            && e.imported_names == vec!["UserSession"]
    }));

    // `from .. import *` -> parent `__init__.py`
    assert!(worker.imports.iter().any(|e| {
        e.specifier == ".."
            && e.resolved_files == vec!["app/core/__init__.py"]
            && e.imported_names.is_empty()
    }));

    // `from ...common import shared_helper` (3 dots ascending 2 packages)
    assert!(worker.imports.iter().any(|e| {
        e.specifier == "...common"
            && e.resolved_files == vec!["app/common.py"]
            && e.imported_names == vec!["shared_helper"]
    }));

    // Too many dots: safely stays unresolved without escaping `root`.
    let too_far = worker
        .imports
        .iter()
        .find(|e| e.specifier == ".....too_far")
        .unwrap();
    assert!(too_far.resolved_files.is_empty());
}

#[test]
fn go_build_tags_ignore_tag_test_files_and_nested_go_mod() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let idx = TreeSitterIndexer::new();

    write_fixture(
        root,
        "services/api/go.mod",
        "module example.com/api\n\ngo 1.22\n",
    );
    write_fixture(
        root,
        "services/api/auth/session.go",
        "package auth\n\ntype UserSession struct{ ID string }\n",
    );
    write_fixture(
        root,
        "services/api/auth/platform_linux.go",
        "//go:build linux && amd64\n// +build linux,amd64\n\npackage auth\n\nfunc PlatformCheck() bool { return true }\n",
    );
    write_fixture(
        root,
        "services/api/auth/gen_ignore.go",
        "//go:build ignore\n\npackage main\n\nfunc main() {}\n",
    );
    write_fixture(
        root,
        "services/api/auth/gen_legacy_ignore.go",
        "// +build ignore\n\npackage main\n\nfunc legacyGen() {}\n",
    );
    write_fixture(
        root,
        "services/api/auth/session_test.go",
        "package auth_test\n\nimport \"example.com/api/auth\"\n\nfunc TestSession() { _ = auth.UserSession{} }\n",
    );
    write_fixture(
        root,
        "services/api/cmd/main.go",
        "package main\n\nimport (\n\t\"example.com/api/auth\"\n\t\"example.com/api/../../outside\"\n)\n\nfunc main() {}\n",
    );

    // Build-tagged file itself parses symbols cleanly.
    let linux_f = idx
        .index_file(root, "services/api/auth/platform_linux.go")
        .unwrap()
        .unwrap();
    assert!(find_sym(&linux_f.symbols, "PlatformCheck").exported);

    // Ignored generator file itself can still be indexed directly.
    let gen_f = idx
        .index_file(root, "services/api/auth/gen_ignore.go")
        .unwrap()
        .unwrap();
    assert_eq!(find_sym(&gen_f.symbols, "main").kind, SymbolKind::Function);

    // Importing `example.com/api/auth` includes normal + platform-tagged files,
    // and excludes `_test.go` and `//go:build ignore` / `// +build ignore` files!
    let main_f = idx
        .index_file(root, "services/api/cmd/main.go")
        .unwrap()
        .unwrap();
    assert_eq!(
        main_f.imports[0].resolved_files,
        vec![
            "services/api/auth/platform_linux.go",
            "services/api/auth/session.go",
        ]
    );
    // Traversal import path never escapes root.
    assert!(main_f.imports[1].resolved_files.is_empty());

    // External `_test.go` file resolves its import of the package under test (excluding itself).
    let test_f = idx
        .index_file(root, "services/api/auth/session_test.go")
        .unwrap()
        .unwrap();
    assert_eq!(
        test_f.imports[0].resolved_files,
        vec![
            "services/api/auth/platform_linux.go",
            "services/api/auth/session.go",
        ]
    );
}

#[test]
fn path_resolution_canonicalizes_case_on_case_insensitive_fs_and_rejects_traversal() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let idx = TreeSitterIndexer::new();

    write_fixture(
        root,
        "src/Auth/Session.ts",
        "export class UserSession { id = '1'; }\n",
    );
    write_fixture(
        root,
        "src/checkout.ts",
        "import { UserSession } from './auth/session';\nexport const s = UserSession;\n",
    );

    // Detect at runtime whether this temp directory resides on a case-insensitive filesystem.
    let is_case_insensitive_fs = root.join("src/auth/session.ts").is_file();

    let checkout = idx.index_file(root, "src/checkout.ts").unwrap().unwrap();
    if is_case_insensitive_fs {
        assert_eq!(
            checkout.imports[0].resolved_files,
            vec!["src/Auth/Session.ts"],
            "case-insensitive FS must resolve import to canonical on-disk casing"
        );
        // WorkspaceIndex::importers_of matches canonical on-disk key.
        let ws = idx.index_workspace(root).unwrap();
        let importers: Vec<&str> = ws
            .importers_of("src/Auth/Session.ts")
            .into_iter()
            .map(|f| f.file_path.as_str())
            .collect();
        assert_eq!(importers, vec!["src/checkout.ts"]);

        // `index_file` with folded casing also canonicalizes `file_path`.
        let direct = idx
            .index_file(root, "src/auth/session.ts")
            .unwrap()
            .unwrap();
        assert_eq!(direct.file_path, "src/Auth/Session.ts");
    } else {
        assert!(
            checkout.imports[0].resolved_files.is_empty(),
            "case-sensitive FS must not falsely resolve mismatched casing"
        );
    }

    // Canonicalized root (which uses `\\?\` verbatim prefix on Windows) works cleanly.
    let canonical_root = fs::canonicalize(root).unwrap();
    let via_canon = idx
        .index_file(&canonical_root, "src/Auth/Session.ts")
        .unwrap()
        .unwrap();
    assert_eq!(via_canon.file_path, "src/Auth/Session.ts");

    // Path traversal / absolute paths are rejected cleanly.
    assert_eq!(idx.index_file(root, "../outside.rs").unwrap(), None);
    assert_eq!(idx.index_file(root, "/etc/passwd.rs").unwrap(), None);
    assert_eq!(idx.index_file(root, "C:/Windows/test.rs").unwrap(), None);
}
