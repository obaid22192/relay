//! Tree-sitter exported-symbol & direct import-edge indexer (Rust, TS/TSX, JS, Python, Go).

mod go;
mod python;
mod resolve;
mod rust;
mod typescript;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use rly_core::{
    normalize_rel_path, FileIndex, Result, RlyError, SourceLanguage, SymbolDef, SymbolIndexer,
    SymbolKind, WorkspaceIndex,
};
use tree_sitter::{Language, Node, Parser};

/// Maximum file size indexed by Tree-sitter (4 MiB — matches the daemon's `MAX_LEASED_FILE_BYTES`).
pub const MAX_INDEXED_FILE_BYTES: u64 = 4 * 1024 * 1024;

const SKIP_DIRS: &[&str] = &[
    ".git",
    ".relay",
    "target",
    "node_modules",
    ".venv",
    "dist",
    "build",
    "__pycache__",
];

/// Strip a leading UTF-8 BOM (`\u{FEFF}`) if present so grammars parse from the first token.
pub(crate) fn strip_utf8_bom(text: &str) -> &str {
    text.strip_prefix('\u{FEFF}').unwrap_or(text)
}

/// Resolve the actual on-disk casing of `rel_path` under `root` when the file exists on disk
/// (important on case-insensitive filesystems such as Windows NTFS and macOS APFS).
pub(crate) fn canonicalize_existing_rel(root: &Path, rel_path: &str) -> Option<String> {
    resolve::existing_rel_file(root, rel_path)
}

/// Stateless Tree-sitter implementation of [`SymbolIndexer`].
#[derive(Debug, Clone, Copy, Default)]
pub struct TreeSitterIndexer;

impl TreeSitterIndexer {
    pub fn new() -> Self {
        Self
    }
}

impl SymbolIndexer for TreeSitterIndexer {
    fn index_source(&self, file_path: &str, source: &str) -> Result<FileIndex> {
        let norm_path = normalize_rel_path(file_path);
        let language = SourceLanguage::from_path(&norm_path).ok_or_else(|| {
            RlyError::InvalidArgument(format!(
                "unsupported source language for `{norm_path}`"
            ))
        })?;

        if source.len() as u64 > MAX_INDEXED_FILE_BYTES {
            return Ok(FileIndex {
                file_path: norm_path,
                language,
                symbols: Vec::new(),
                imports: Vec::new(),
            });
        }

        let source = strip_utf8_bom(source);

        let mut parser = Parser::new();
        let ts_lang = ts_language(language);
        parser.set_language(&ts_lang).map_err(|err| {
            RlyError::Config(format!(
                "failed to load tree-sitter grammar for {language}: {err}"
            ))
        })?;

        let Some(tree) = parser.parse(source, None) else {
            return Ok(FileIndex {
                file_path: norm_path,
                language,
                symbols: Vec::new(),
                imports: Vec::new(),
            });
        };

        let root = tree.root_node();
        let (symbols, imports) = match language {
            SourceLanguage::Rust => rust::extract(root, source, &norm_path),
            SourceLanguage::TypeScript | SourceLanguage::Tsx | SourceLanguage::JavaScript => {
                typescript::extract(root, source, &norm_path)
            }
            SourceLanguage::Python => python::extract(root, source, &norm_path),
            SourceLanguage::Go => go::extract(root, source, &norm_path),
        };

        Ok(FileIndex {
            file_path: norm_path,
            language,
            symbols,
            imports,
        })
    }

    fn index_file(&self, root: &Path, rel_path: &str) -> Result<Option<FileIndex>> {
        let norm_path = normalize_rel_path(rel_path);
        if norm_path.is_empty() || SourceLanguage::from_path(&norm_path).is_none() {
            return Ok(None);
        }
        let Some(clean_path) = resolve::clean_rel_path(&norm_path) else {
            return Ok(None);
        };

        let full_path = resolve::join_rel(root, &clean_path);
        let meta = match fs::metadata(&full_path) {
            Ok(meta) => meta,
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        if !meta.is_file() || meta.len() > MAX_INDEXED_FILE_BYTES {
            return Ok(None);
        }

        let canonical_rel =
            resolve::canonicalize_rel_casing(root, &clean_path).unwrap_or(clean_path);
        let bytes = match fs::read(&full_path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let source = String::from_utf8_lossy(&bytes);
        let mut index = self.index_source(&canonical_rel, &source)?;
        resolve::resolve_imports(root, &mut index);
        Ok(Some(index))
    }

    fn index_workspace(&self, root: &Path) -> Result<WorkspaceIndex> {
        let mut files = BTreeMap::new();
        if !root.is_dir() {
            return Ok(WorkspaceIndex { files });
        }
        walk_workspace(self, root, root, &mut files)?;
        Ok(WorkspaceIndex { files })
    }
}

fn walk_workspace(
    indexer: &TreeSitterIndexer,
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, FileIndex>,
) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    for entry_res in entries {
        let entry = entry_res?;
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        let ft = entry.file_type()?;

        if ft.is_dir() {
            if is_skip_dir(&name_str) {
                continue;
            }
            walk_workspace(indexer, root, &entry.path(), out)?;
        } else if ft.is_file() {
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel_str = normalize_rel_path(&rel.to_string_lossy());
            if SourceLanguage::from_path(&rel_str).is_none() {
                continue;
            }
            if let Some(file_idx) = indexer.index_file(root, &rel_str)? {
                out.insert(file_idx.file_path.clone(), file_idx);
            }
        }
    }

    Ok(())
}

fn is_skip_dir(name: &str) -> bool {
    SKIP_DIRS.iter().any(|ignored| {
        if cfg!(windows) {
            name.eq_ignore_ascii_case(ignored)
        } else {
            name == *ignored
        }
    })
}

pub(crate) fn ts_language(lang: SourceLanguage) -> Language {
    match lang {
        SourceLanguage::Rust => tree_sitter_rust::LANGUAGE.into(),
        SourceLanguage::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        SourceLanguage::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        SourceLanguage::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        SourceLanguage::Python => tree_sitter_python::LANGUAGE.into(),
        SourceLanguage::Go => tree_sitter_go::LANGUAGE.into(),
    }
}

/// Stable 64-bit FNV-1a hex digest of `text` with whitespace runs collapsed (CRLF/LF and
/// indentation insensitive).
pub(crate) fn content_hash(text: &str) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = OFFSET_BASIS;
    let mut first = true;
    for token in text.split_whitespace() {
        if !first {
            hash ^= u64::from(b' ');
            hash = hash.wrapping_mul(PRIME);
        }
        first = false;
        for byte in token.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
    }
    format!("{hash:016x}")
}

/// Safe UTF-8 slice for a Tree-sitter node.
pub(crate) fn node_text<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    if node.is_missing() {
        return None;
    }
    node.utf8_text(source.as_bytes()).ok()
}

/// 1-based inclusive `(start_line, end_line)` for `node`, ignoring trailing newlines that some
/// grammars (e.g. Python dedent blocks) attach to the end of a statement.
pub(crate) fn node_line_span(node: Node<'_>, source: &str) -> (u32, u32) {
    let start_line = node.start_position().row as u32 + 1;
    if let Some(text) = node_text(node, source) {
        let trimmed = text.trim_end_matches(['\r', '\n']);
        let newlines = trimmed.bytes().filter(|&b| b == b'\n').count() as u32;
        return (start_line, start_line + newlines);
    }
    let end_pos = node.end_position();
    let end_line = if end_pos.column == 0 && end_pos.row > node.start_position().row {
        end_pos.row as u32
    } else {
        end_pos.row as u32 + 1
    };
    (start_line, end_line.max(start_line))
}

/// Construct a [`SymbolDef`] from a span node and explicit hash source text.
pub(crate) fn make_symbol(
    name: String,
    kind: SymbolKind,
    file_path: &str,
    span_node: Node<'_>,
    source: &str,
    exported: bool,
    hash_source: &str,
) -> SymbolDef {
    let (start_line, end_line) = node_line_span(span_node, source);
    SymbolDef {
        name,
        kind,
        file_path: file_path.to_string(),
        start_line,
        end_line,
        exported,
        content_hash: content_hash(hash_source),
    }
}

/// Strip matching surrounding quotes (`"`, `'`, or `` ` ``) from a string literal.
pub(crate) fn unquote_string(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"')
            || (first == b'\'' && last == b'\'')
            || (first == b'`' && last == b'`')
        {
            return &trimmed[1..trimmed.len() - 1];
        }
    }
    trimmed
}
