//! Slice 3 shared contracts: Tier-1 heuristic soft leases (Tree-sitter symbol/import index),
//! `#ast-alerts` semantic alerts, and closed-loop Shadow Gate self-heal DTOs.
//!
//! All `file_path` values in this module are **workspace-relative with forward slashes**
//! (e.g. `src/auth/session.ts`), identical across agent workspaces, so leases acquired in one
//! workspace can be compared against edits prepared in another.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::types::{ConflictDetail, SemanticLease, VerificationReport};

/// `symbol_name` used for a whole-file lease (unsupported language or unparseable file).
pub const FILE_LEASE_SYMBOL: &str = "*";
/// `from_agent` used by `rlyd` when it posts soft-lease alerts on `#ast-alerts`.
pub const SOFT_LEASE_AGENT: &str = "soft-lease";
/// Prefix of every soft-lease collision message (spec Section 3.1).
pub const SEMANTIC_ALERT_PREFIX: &str = "SEMANTIC ALERT:";
/// Prefix of every self-heal prompt routed back to an offending worker.
pub const SELF_HEAL_PROMPT_PREFIX: &str = "SHADOW GATE FAILURE:";
/// Maximum characters of compiler/test output embedded in a routed diagnostic.
pub const MAX_GATE_DIAGNOSTIC_EXCERPT_CHARS: usize = 4096;

/// Normalize a path to the canonical lease form: forward slashes, and no `.` or empty part
/// (`./a//b/./c.rs/` is `a/b/c.rs`). `..` stays, and so do the slashes a path starts with.
///
/// The one normalizer: a lease, an index entry and an import are compared in this form, so two
/// spellings of one file must not come out differently anywhere.
pub fn normalize_rel_path(path: &str) -> String {
    let norm = path.trim().replace('\\', "/");
    let rest = norm.trim_start_matches('/');
    let root = &norm[..norm.len() - rest.len()];
    let parts: Vec<&str> = rest
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    format!("{root}{}", parts.join("/"))
}

/// Convert `path` (absolute or relative) into a normalized path relative to `root`.
/// Returns `None` when an absolute `path` is not located under `root`.
pub fn rel_path_under(root: &Path, path: &Path) -> Option<String> {
    if path.is_relative() {
        return Some(normalize_rel_path(&path.to_string_lossy()));
    }
    let strip = |p: &Path, r: &Path| -> Option<String> {
        p.strip_prefix(r)
            .ok()
            .map(|rel| normalize_rel_path(&rel.to_string_lossy()))
    };
    if let Some(rel) = strip(path, root) {
        return Some(rel);
    }
    // Windows: tolerate drive-letter case and `\\?\` extended-path prefixes.
    let clean = |p: &Path| -> String {
        let s = p.to_string_lossy().replace('\\', "/");
        let s = s.strip_prefix("//?/").unwrap_or(&s).to_string();
        if cfg!(windows) {
            s.to_ascii_lowercase()
        } else {
            s
        }
    };
    let (p, r) = (clean(path), clean(root));
    let r = r.trim_end_matches('/');
    let rest = p.strip_prefix(r)?;
    let rest = rest.strip_prefix('/')?;
    // Preserve original casing of the relative tail.
    let original = path.to_string_lossy().replace('\\', "/");
    let tail = &original[original.len() - rest.len()..];
    Some(normalize_rel_path(tail))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceLanguage {
    Rust,
    #[serde(rename = "typescript")]
    TypeScript,
    Tsx,
    #[serde(rename = "javascript")]
    JavaScript,
    Python,
    Go,
}

impl SourceLanguage {
    /// Detect the language from a file extension (`.rs`, `.ts`/`.mts`/`.cts`, `.tsx`,
    /// `.js`/`.jsx`/`.mjs`/`.cjs`, `.py`, `.go`). Returns `None` for unsupported files.
    ///
    /// The case of the extension does not count, except for Go where file names keep their
    /// case: Go's own tools take `x.go` and leave `x.GO` alone there, so Relay does too.
    pub fn from_path(path: &str) -> Option<Self> {
        let written = Path::new(path).extension()?.to_str()?;
        let ext = written.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "mts" | "cts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            "py" => Some(Self::Python),
            "go" if cfg!(windows) || written == "go" => Some(Self::Go),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Go => "go",
        }
    }
}

impl fmt::Display for SourceLanguage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Struct,
    Enum,
    Trait,
    Class,
    Interface,
    TypeAlias,
    Const,
    Variable,
    Module,
}

impl SymbolKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Method => "method",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::TypeAlias => "type_alias",
            Self::Const => "const",
            Self::Variable => "variable",
            Self::Module => "module",
        }
    }
}

impl fmt::Display for SymbolKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A top-level / exported symbol definition found by the Tree-sitter indexer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolDef {
    pub name: String,
    pub kind: SymbolKind,
    pub file_path: String,
    /// 1-based inclusive line span of the whole definition.
    pub start_line: u32,
    pub end_line: u32,
    /// `pub` (Rust), `export` (TS/JS), no leading underscore (Python), capitalized (Go).
    pub exported: bool,
    /// Stable hex digest of the definition's source text with whitespace runs collapsed.
    /// Two indexes of the same symbol differ in `content_hash` iff the definition changed.
    pub content_hash: String,
}

/// A direct import / module edge declared by `from_file`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportEdge {
    pub from_file: String,
    /// Specifier exactly as written (`./session`, `crate::auth::session`, `pkg.mod`, `example.com/x/auth`).
    pub specifier: String,
    /// Names imported through this edge; empty for namespace/wildcard/module imports.
    #[serde(default)]
    pub imported_names: Vec<String>,
    /// Workspace-relative files this edge resolves to (1 file for Rust/TS/JS/Python, every
    /// `.go` file of the package directory for Go). Empty when unresolved/external or when the
    /// index was built from source text alone (`SymbolIndexer::index_source`).
    #[serde(default)]
    pub resolved_files: Vec<String>,
    /// 1-based line of the import statement.
    pub line: u32,
}

/// Symbol + import index of one source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIndex {
    pub file_path: String,
    pub language: SourceLanguage,
    pub symbols: Vec<SymbolDef>,
    pub imports: Vec<ImportEdge>,
}

/// Symbol + import index of a whole workspace, keyed by workspace-relative file path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceIndex {
    pub files: BTreeMap<String, FileIndex>,
}

impl WorkspaceIndex {
    /// Files that directly import `file_path` (1-hop reverse import edges).
    pub fn importers_of(&self, file_path: &str) -> Vec<&FileIndex> {
        let target = normalize_rel_path(file_path);
        self.files
            .values()
            .filter(|f| {
                f.file_path != target
                    && f.imports.iter().any(|e| e.resolved_files.contains(&target))
            })
            .collect()
    }
}

/// Tree-sitter exported-symbol & direct import-edge indexer (implemented in `rly-gate`).
pub trait SymbolIndexer: Send + Sync {
    /// Whether `file_path`'s extension maps to a supported [`SourceLanguage`].
    fn supports(&self, file_path: &str) -> bool {
        SourceLanguage::from_path(file_path).is_some()
    }

    /// Index in-memory `source` attributed to workspace-relative `file_path`.
    /// Import edges are returned with empty `resolved_files`.
    /// Errors with `RlyError::InvalidArgument` for unsupported extensions; syntax errors are
    /// tolerated (best-effort partial index).
    fn index_source(&self, file_path: &str, source: &str) -> Result<FileIndex>;

    /// Index `<root>/<rel_path>` and resolve its import edges against files under `root`.
    /// Returns `Ok(None)` when the file is missing or its language is unsupported.
    fn index_file(&self, root: &Path, rel_path: &str) -> Result<Option<FileIndex>>;

    /// Index every supported source file under `root`, skipping `.git`, `.relay`, `target`,
    /// `node_modules`, `.venv`, `dist`, `build`, and `__pycache__`.
    fn index_workspace(&self, root: &Path) -> Result<WorkspaceIndex>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseCollisionKind {
    /// The edit targets the leased symbol itself (hook supplied matching symbol names).
    DirectSymbol,
    /// The edit targets the file that contains leased symbols.
    SameFile,
    /// The edit targets a file that directly imports the leased file (1-hop coupling).
    ImportCoupled,
}

impl LeaseCollisionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DirectSymbol => "direct_symbol",
            Self::SameFile => "same_file",
            Self::ImportCoupled => "import_coupled",
        }
    }
}

/// One soft-lease collision detected for a prospective edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseCollision {
    pub kind: LeaseCollisionKind,
    /// The lease held by another agent.
    pub lease: SemanticLease,
    /// Workspace-relative file the editing agent is about to modify.
    pub target_file: String,
    /// Import edge (in `target_file`) coupling it to the leased file, for `ImportCoupled`.
    #[serde(default)]
    pub via_import: Option<ImportEdge>,
    /// Canonical `SEMANTIC ALERT: ...` text ([`format_semantic_alert`]).
    pub message: String,
}

/// A delivered soft-lease alert (persisted in `semantic_alerts`, mirrored on `#ast-alerts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticAlert {
    pub id: String,
    pub kind: LeaseCollisionKind,
    pub lease_id: String,
    pub holder_agent_id: String,
    pub holder_workspace_id: String,
    /// Agent that was warned (the one preparing the colliding edit).
    pub target_agent_id: String,
    pub target_file: String,
    pub lease_file_path: String,
    pub symbol_name: String,
    pub message: String,
    pub timestamp_ms: u64,
}

/// Canonical soft-lease alert text (spec Section 3.1):
///
/// `SEMANTIC ALERT: 'worker-auth' holds an active lease on 'UserSession' (modified in
/// src/auth/session.ts). Check rly-bus or coordinate before editing.`
pub fn format_semantic_alert(
    holder_agent_id: &str,
    symbol_name: &str,
    lease_file_path: &str,
) -> String {
    format!(
        "{SEMANTIC_ALERT_PREFIX} '{holder_agent_id}' holds an active lease on '{symbol_name}' \
         (modified in {lease_file_path}). Check rly-bus or coordinate before editing."
    )
}

/// Compiler / test diagnostics for one quarantined Shadow Gate candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateDiagnostic {
    pub state_node_id: String,
    pub workspace_id: String,
    pub agent_id: String,
    /// `"FAILED"` or `"CONFLICT"` (`VerificationState::status_label`).
    pub status: String,
    pub command: String,
    pub exit_code: i32,
    pub summary: String,
    /// Tail of combined stderr + stdout, at most [`MAX_GATE_DIAGNOSTIC_EXCERPT_CHARS`] chars.
    pub excerpt: String,
    #[serde(default)]
    pub conflicts: Vec<ConflictDetail>,
}

impl GateDiagnostic {
    /// Build a diagnostic from a failed/conflicted verification report.
    pub fn from_report(
        state_node_id: &str,
        workspace_id: &str,
        agent_id: &str,
        status: &str,
        report: &VerificationReport,
    ) -> Self {
        let mut combined = String::new();
        if !report.stderr.trim().is_empty() {
            combined.push_str(report.stderr.trim_end());
        }
        if !report.stdout.trim().is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(report.stdout.trim_end());
        }
        let total = combined.chars().count();
        let excerpt = if total > MAX_GATE_DIAGNOSTIC_EXCERPT_CHARS {
            combined
                .chars()
                .skip(total - MAX_GATE_DIAGNOSTIC_EXCERPT_CHARS)
                .collect()
        } else {
            combined
        };
        Self {
            state_node_id: state_node_id.to_string(),
            workspace_id: workspace_id.to_string(),
            agent_id: agent_id.to_string(),
            status: status.to_string(),
            command: report.command.clone(),
            exit_code: report.exit_code,
            summary: report.summary.clone(),
            excerpt,
            conflicts: report.conflicts.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfHealPhase {
    /// Diagnostics were routed (`#gate-events`, `dm:<agent>`, live prompt); waiting for the
    /// worker's next `ready_for_gate` checkpoint.
    AwaitingFix,
    /// A later checkpoint from the same workspace was `VERIFIED_INTEGRATED`.
    Healed,
    /// `max_self_heal_attempts` consecutive failures; escalated to the Lead, loop stopped.
    Exhausted,
}

impl SelfHealPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AwaitingFix => "awaiting_fix",
            Self::Healed => "healed",
            Self::Exhausted => "exhausted",
        }
    }
}

/// Closed-loop self-heal state of one agent/workspace (kept by `rlyd`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfHealStatus {
    pub agent_id: String,
    pub workspace_id: String,
    pub phase: SelfHealPhase,
    /// Number of consecutive failed gate candidates in the current streak (1-based).
    /// Diagnostics are routed while `attempts <= max_attempts`; the failure that makes it
    /// `max_attempts + 1` flips the phase to `Exhausted` (no prompt, Lead escalation).
    pub attempts: u32,
    pub max_attempts: u32,
    #[serde(default)]
    pub last_failed_state_id: Option<String>,
    #[serde(default)]
    pub last_diagnostic: Option<GateDiagnostic>,
    #[serde(default)]
    pub healed_state_id: Option<String>,
    /// Whether the last diagnostic reached a live agent via `RuntimeManager::send_prompt`.
    #[serde(default)]
    pub prompt_delivered: bool,
    pub updated_at_ms: u64,
}

/// Canonical self-heal prompt / DM body routed to the offending worker.
pub fn format_self_heal_prompt(diag: &GateDiagnostic, attempt: u32, max_attempts: u32) -> String {
    let mut out = format!(
        "{SELF_HEAL_PROMPT_PREFIX} your checkpoint {} ({}) broke shadow-main [{}] \
         (self-heal attempt {attempt}/{max_attempts}).\n\
         Verification command: `{}` (exit code {})\n\
         Summary: {}\n",
        diag.state_node_id,
        diag.workspace_id,
        diag.status,
        diag.command,
        diag.exit_code,
        diag.summary
    );
    if !diag.conflicts.is_empty() {
        out.push_str("Conflicting files:\n");
        for c in &diag.conflicts {
            out.push_str(&format!("- {}: {}\n", c.file_path, c.message));
        }
    }
    if !diag.excerpt.trim().is_empty() {
        out.push_str("Diagnostics:\n");
        out.push_str(diag.excerpt.trim_end());
        out.push('\n');
    }
    out.push_str(
        "Fix the errors in your workspace. To re-enter the Shadow Gate, call the rly_checkpoint \
         MCP tool with ready_for_gate=true if you have it; otherwise just finish your turn and \
         rlyd will checkpoint your fix automatically (do not run shell commands for this).",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_detection_and_path_normalization() {
        assert_eq!(
            SourceLanguage::from_path("src/a.rs"),
            Some(SourceLanguage::Rust)
        );
        assert_eq!(
            SourceLanguage::from_path("a/b.TSX"),
            Some(SourceLanguage::Tsx)
        );
        assert_eq!(
            SourceLanguage::from_path("x.mjs"),
            Some(SourceLanguage::JavaScript)
        );
        assert_eq!(
            SourceLanguage::from_path("m.py"),
            Some(SourceLanguage::Python)
        );
        assert_eq!(SourceLanguage::from_path("m.go"), Some(SourceLanguage::Go));
        // `KNOWN-LIMITS.md` 1.8: not a Go file to Go where names keep their case.
        let upper = cfg!(windows).then_some(SourceLanguage::Go);
        assert_eq!(SourceLanguage::from_path("m.GO"), upper);
        assert_eq!(SourceLanguage::from_path("m.Go"), upper);
        assert_eq!(
            SourceLanguage::from_path("m.PY"),
            Some(SourceLanguage::Python)
        );
        assert_eq!(SourceLanguage::from_path("README.md"), None);
        assert_eq!(
            normalize_rel_path(".\\src\\auth\\session.ts"),
            "src/auth/session.ts"
        );
        assert_eq!(normalize_rel_path("./a/b.rs"), "a/b.rs");
        // `KNOWN-LIMITS.md` 8.1: these were left as written, and were another file to a lease.
        assert_eq!(normalize_rel_path("a//b/./c.rs"), "a/b/c.rs");
        assert_eq!(normalize_rel_path("././/a/b.rs/"), "a/b.rs");
        assert_eq!(normalize_rel_path(" a\\.\\b.rs "), "a/b.rs");
        assert_eq!(normalize_rel_path("../a/../b.rs"), "../a/../b.rs");
        assert_eq!(normalize_rel_path("/abs//x.rs"), "/abs/x.rs");
        assert_eq!(normalize_rel_path("//server/share/./x"), "//server/share/x");
        assert_eq!(normalize_rel_path("."), "");
        assert_eq!(normalize_rel_path(""), "");
    }

    #[test]
    fn rel_path_under_handles_relative_absolute_and_foreign_paths() {
        let root = std::env::temp_dir().join("rly-root");
        let inside = root.join("src").join("Auth.rs");
        assert_eq!(
            rel_path_under(&root, &inside).as_deref(),
            Some("src/Auth.rs")
        );
        assert_eq!(
            rel_path_under(&root, Path::new("src\\x.ts")).as_deref(),
            Some("src/x.ts")
        );
        let outside = std::env::temp_dir().join("rly-other").join("x.rs");
        assert_eq!(rel_path_under(&root, &outside), None);
    }

    #[test]
    fn semantic_alert_matches_spec_text() {
        assert_eq!(
            format_semantic_alert("worker-auth", "UserSession", "src/auth/session.ts"),
            "SEMANTIC ALERT: 'worker-auth' holds an active lease on 'UserSession' (modified in \
             src/auth/session.ts). Check rly-bus or coordinate before editing."
        );
    }

    #[test]
    fn importers_of_uses_resolved_edges() {
        let mut idx = WorkspaceIndex::default();
        idx.files.insert(
            "src/checkout.ts".into(),
            FileIndex {
                file_path: "src/checkout.ts".into(),
                language: SourceLanguage::TypeScript,
                symbols: vec![],
                imports: vec![ImportEdge {
                    from_file: "src/checkout.ts".into(),
                    specifier: "./auth/session".into(),
                    imported_names: vec!["UserSession".into()],
                    resolved_files: vec!["src/auth/session.ts".into()],
                    line: 1,
                }],
            },
        );
        let importers = idx.importers_of("src\\auth\\session.ts");
        assert_eq!(importers.len(), 1);
        assert_eq!(importers[0].file_path, "src/checkout.ts");
        assert!(idx.importers_of("src/other.ts").is_empty());
    }

    #[test]
    fn gate_diagnostic_truncates_and_prompt_is_actionable() {
        let report = VerificationReport {
            command: "cargo check".into(),
            exit_code: 101,
            stdout: String::new(),
            stderr: format!("{}error[E0061]: wrong args", "x".repeat(5000)),
            duration_ms: 5,
            blamed_workspace_id: Some("ws".into()),
            blamed_state_id: Some("S1".into()),
            conflicts: vec![],
            summary: "verification failed".into(),
        };
        let diag = GateDiagnostic::from_report("S1", "ws", "worker-a", "FAILED", &report);
        assert_eq!(
            diag.excerpt.chars().count(),
            MAX_GATE_DIAGNOSTIC_EXCERPT_CHARS
        );
        assert!(diag.excerpt.ends_with("error[E0061]: wrong args"));
        let prompt = format_self_heal_prompt(&diag, 1, 3);
        assert!(prompt.starts_with(SELF_HEAL_PROMPT_PREFIX));
        assert!(prompt.contains("attempt 1/3"));
        assert!(prompt.contains("error[E0061]"));
        assert!(prompt.contains("ready_for_gate=true"));
    }
}
