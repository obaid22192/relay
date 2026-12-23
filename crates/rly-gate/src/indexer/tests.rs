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

    assert_eq!(find_sym(s, "AuthService::validate").kind, SymbolKind::Method);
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
    let imp_ns = idx.imports.iter().find(|e| e.specifier == "./utils").unwrap();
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

    assert_eq!(
        find_sym(s, "UserSession.Validate").kind,
        SymbolKind::Method
    );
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
    write_fixture(root, "src/ui/index.tsx", "export const Button = () => <div />;\n");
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
    assert_eq!(ts_file.imports[0].resolved_files, vec!["src/auth/session.ts"]);
    assert_eq!(ts_file.imports[1].resolved_files, vec!["src/ui/index.tsx"]);
    assert_eq!(ts_file.imports[2].resolved_files, vec!["src/utils.js"]);
    assert_eq!(ts_file.imports[3].resolved_files, vec!["src/auth/session.ts"]);
    assert!(ts_file.imports[4].resolved_files.is_empty());

    // --- Python ---
    write_fixture(root, "pyapp/__init__.py", "");
    write_fixture(root, "pyapp/auth/__init__.py", "AUTH_VER = 1\n");
    write_fixture(root, "pyapp/auth/session.py", "class UserSession:\n    pass\n");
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
    write_fixture(root, "crates/demo/src/lib.rs", "pub mod auth;\npub struct RootCfg;\n");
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
    let go_main = idx
        .index_file(root, "cmd/server/main.go")
        .unwrap()
        .unwrap();
    assert!(go_main.imports[0].resolved_files.is_empty());
    assert_eq!(
        go_main.imports[1].resolved_files,
        vec!["internal/auth/session.go", "internal/auth/token.go"]
    );

    // With explicit `go.mod` matching the module path.
    write_fixture(root, "go.mod", "module example.com/myrepo\n\ngo 1.22\n");
    let go_main_mod = idx
        .index_file(root, "cmd/server/main.go")
        .unwrap()
        .unwrap();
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
    assert_eq!(idx.index_file(dir.path(), "src/nonexistent.rs").unwrap(), None);

    // Broken syntax in Rust, TS, Python, Go never panics and salvages valid items.
    let broken_rs = "pub fn before_err() -> i32 { 1 }\npub fn broken( {\npub fn after_err() -> i32 { 2 }\n";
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
