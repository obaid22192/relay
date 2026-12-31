use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use rly_core::{normalize_rel_path, FileIndex, ImportEdge, SourceLanguage};
use tree_sitter::Parser;

use super::typescript::{self, TsReexportKind};
use super::{strip_utf8_bom, ts_language, MAX_INDEXED_FILE_BYTES};

const TS_JS_EXTS: &[&str] = &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];
const MAX_REEXPORT_DEPTH: usize = 8;
const MAX_REEXPORT_STEPS: usize = 64;
const GO_BUILD_HEADER_LIMIT: usize = 4096;

pub(super) fn resolve_imports(root: &Path, index: &mut FileIndex) {
    let from_file = index.file_path.clone();
    let old_imports = std::mem::take(&mut index.imports);
    let mut resolved = Vec::with_capacity(old_imports.len());

    match index.language {
        SourceLanguage::TypeScript | SourceLanguage::Tsx | SourceLanguage::JavaScript => {
            for edge in old_imports {
                resolve_ts_js_edge(root, &from_file, edge, &mut resolved);
            }
        }
        SourceLanguage::Python => {
            for edge in old_imports {
                resolve_python(root, &from_file, edge, &mut resolved);
            }
        }
        SourceLanguage::Rust => {
            for edge in old_imports {
                resolve_rust(root, &from_file, edge, &mut resolved);
            }
        }
        SourceLanguage::Go => {
            let go_mod = read_go_module_info(root, &from_file);
            for mut edge in old_imports {
                edge.resolved_files = resolve_go(
                    root,
                    &from_file,
                    &edge.specifier,
                    go_mod.as_ref().map(|(d, m)| (d.as_str(), m.as_str())),
                );
                resolved.push(edge);
            }
        }
    }

    index.imports = resolved;
}

// ---------------------------------------------------------------------------
// TypeScript / TSX / JavaScript resolution (including barrel re-exports)
// ---------------------------------------------------------------------------

fn resolve_ts_js_edge(
    root: &Path,
    from_file: &str,
    mut edge: ImportEdge,
    out: &mut Vec<ImportEdge>,
) {
    let Some(target) = resolve_ts_js(root, from_file, &edge.specifier) else {
        out.push(edge);
        return;
    };

    edge.resolved_files = vec![target.clone()];

    // Follow `export { ... } from '...'` / `export * from '...'` / `export * as ns from '...'`
    // re-exports (e.g. through `index.ts` barrel files) so consumers couple to the underlying
    // definition files as well as the barrel itself.
    let mut visiting = HashSet::new();
    visiting.insert(from_file.to_string());
    visiting.insert(target.clone());
    let mut steps = 0usize;

    let mut wildcard_targets: Vec<String> = Vec::new();
    let wanted = if edge.imported_names.is_empty() {
        None
    } else {
        Some(edge.imported_names.clone())
    };
    follow_ts_js_reexports(
        root,
        &target,
        wanted.as_deref(),
        0,
        &mut steps,
        &mut visiting,
        &mut edge,
        &mut wildcard_targets,
    );

    let companion_template = (!wildcard_targets.is_empty()).then(|| ImportEdge {
        from_file: edge.from_file.clone(),
        specifier: edge.specifier.clone(),
        imported_names: Vec::new(),
        resolved_files: wildcard_targets,
        line: edge.line,
    });

    out.push(edge);
    if let Some(companion) = companion_template {
        out.push(companion);
    }
}

#[allow(clippy::too_many_arguments)]
fn follow_ts_js_reexports(
    root: &Path,
    barrel_file: &str,
    wanted_names: Option<&[String]>,
    depth: usize,
    steps: &mut usize,
    visiting: &mut HashSet<String>,
    primary_edge: &mut ImportEdge,
    wildcard_targets: &mut Vec<String>,
) {
    if depth >= MAX_REEXPORT_DEPTH || *steps >= MAX_REEXPORT_STEPS {
        return;
    }
    *steps += 1;

    let Some(lang) = SourceLanguage::from_path(barrel_file) else {
        return;
    };
    if !matches!(
        lang,
        SourceLanguage::TypeScript | SourceLanguage::Tsx | SourceLanguage::JavaScript
    ) {
        return;
    }

    let full = join_rel(root, barrel_file);
    let Ok(meta) = fs::metadata(&full) else {
        return;
    };
    if !meta.is_file() || meta.len() > MAX_INDEXED_FILE_BYTES {
        return;
    }
    let Ok(bytes) = fs::read(&full) else {
        return;
    };
    let lossy = String::from_utf8_lossy(&bytes);
    let source = strip_utf8_bom(&lossy);

    // Fast pre-filter: avoid invoking Tree-sitter on ordinary files with no `export ... from`.
    if !source.contains("export") || !source.contains("from") {
        return;
    }

    let mut parser = Parser::new();
    if parser.set_language(&ts_language(lang)).is_err() {
        return;
    }
    let Some(tree) = parser.parse(source, None) else {
        return;
    };

    let reexports = typescript::extract_reexports(tree.root_node(), source);
    for reexp in reexports {
        if *steps >= MAX_REEXPORT_STEPS {
            break;
        }
        let Some(next_target) = resolve_ts_js(root, barrel_file, &reexp.specifier) else {
            continue;
        };

        match reexp.kind {
            TsReexportKind::Star => {
                if visiting.contains(&next_target) {
                    continue;
                }
                push_unique(&mut primary_edge.resolved_files, next_target.clone());
                visiting.insert(next_target.clone());
                follow_ts_js_reexports(
                    root,
                    &next_target,
                    wanted_names,
                    depth + 1,
                    steps,
                    visiting,
                    primary_edge,
                    wildcard_targets,
                );
                visiting.remove(&next_target);
            }
            TsReexportKind::Namespace(ns_name) => {
                let matches = wanted_names.is_none_or(|names| names.iter().any(|n| n == &ns_name));
                if !matches || visiting.contains(&next_target) {
                    continue;
                }
                visiting.insert(next_target.clone());
                if primary_edge.imported_names.is_empty() {
                    push_unique(&mut primary_edge.resolved_files, next_target.clone());
                    follow_ts_js_reexports(
                        root,
                        &next_target,
                        None,
                        depth + 1,
                        steps,
                        visiting,
                        primary_edge,
                        wildcard_targets,
                    );
                } else {
                    push_unique(wildcard_targets, next_target.clone());
                    collect_wildcard_reexports(
                        root,
                        &next_target,
                        depth + 1,
                        steps,
                        visiting,
                        wildcard_targets,
                    );
                }
                visiting.remove(&next_target);
            }
            TsReexportKind::Named(pairs) => {
                let matched_origs: Vec<String> = pairs
                    .into_iter()
                    .filter(|(_, alias)| {
                        wanted_names.is_none_or(|names| names.iter().any(|n| n == alias))
                    })
                    .map(|(orig, _)| orig)
                    .collect();

                if matched_origs.is_empty() || visiting.contains(&next_target) {
                    continue;
                }

                let includes_default = matched_origs.iter().any(|n| n == "default");
                if includes_default && !primary_edge.imported_names.is_empty() {
                    push_unique(wildcard_targets, next_target.clone());
                    visiting.insert(next_target.clone());
                    collect_wildcard_reexports(
                        root,
                        &next_target,
                        depth + 1,
                        steps,
                        visiting,
                        wildcard_targets,
                    );
                    visiting.remove(&next_target);
                    continue;
                }

                push_unique(&mut primary_edge.resolved_files, next_target.clone());
                if !primary_edge.imported_names.is_empty() {
                    for orig in &matched_origs {
                        push_unique(&mut primary_edge.imported_names, orig.clone());
                    }
                }
                let next_wanted =
                    (!primary_edge.imported_names.is_empty()).then_some(matched_origs);
                visiting.insert(next_target.clone());
                follow_ts_js_reexports(
                    root,
                    &next_target,
                    next_wanted.as_deref(),
                    depth + 1,
                    steps,
                    visiting,
                    primary_edge,
                    wildcard_targets,
                );
                visiting.remove(&next_target);
            }
        }
    }
}

fn collect_wildcard_reexports(
    root: &Path,
    barrel_file: &str,
    depth: usize,
    steps: &mut usize,
    visiting: &mut HashSet<String>,
    out_files: &mut Vec<String>,
) {
    if depth >= MAX_REEXPORT_DEPTH || *steps >= MAX_REEXPORT_STEPS {
        return;
    }
    *steps += 1;

    let Some(lang) = SourceLanguage::from_path(barrel_file) else {
        return;
    };
    if !matches!(
        lang,
        SourceLanguage::TypeScript | SourceLanguage::Tsx | SourceLanguage::JavaScript
    ) {
        return;
    }
    let full = join_rel(root, barrel_file);
    let Ok(meta) = fs::metadata(&full) else {
        return;
    };
    if !meta.is_file() || meta.len() > MAX_INDEXED_FILE_BYTES {
        return;
    }
    let Ok(bytes) = fs::read(&full) else {
        return;
    };
    let lossy = String::from_utf8_lossy(&bytes);
    let source = strip_utf8_bom(&lossy);
    if !source.contains("export") || !source.contains("from") {
        return;
    }

    let mut parser = Parser::new();
    if parser.set_language(&ts_language(lang)).is_err() {
        return;
    }
    let Some(tree) = parser.parse(source, None) else {
        return;
    };

    for reexp in typescript::extract_reexports(tree.root_node(), source) {
        if *steps >= MAX_REEXPORT_STEPS {
            break;
        }
        if let Some(next_target) = resolve_ts_js(root, barrel_file, &reexp.specifier) {
            if !visiting.contains(&next_target) {
                push_unique(out_files, next_target.clone());
                visiting.insert(next_target.clone());
                collect_wildcard_reexports(
                    root,
                    &next_target,
                    depth + 1,
                    steps,
                    visiting,
                    out_files,
                );
                visiting.remove(&next_target);
            }
        }
    }
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.iter().any(|existing| existing == &item) {
        list.push(item);
    }
}

fn resolve_ts_js(root: &Path, from_file: &str, specifier: &str) -> Option<String> {
    if !specifier.starts_with("./")
        && !specifier.starts_with("../")
        && specifier != "."
        && specifier != ".."
    {
        return None;
    }
    let from_dir = parent_rel(from_file);
    let base = join_normalize(from_dir, specifier)?;

    // 1. Exact file path (e.g. `./session.ts` or `./session.js`).
    if let Some(found) = existing_rel_file(root, &base) {
        return Some(found);
    }

    // 2. TypeScript NodeNext/ESM convention: `./foo.js` -> `./foo.ts` / `./foo.tsx`.
    for (js_ext, ts_candidates) in [
        (".js", &[".ts", ".tsx"][..]),
        (".jsx", &[".tsx"][..]),
        (".mjs", &[".mts"][..]),
        (".cjs", &[".cts"][..]),
    ] {
        if let Some(stem) = base.strip_suffix(js_ext) {
            for ts_ext in ts_candidates {
                let candidate = format!("{stem}{ts_ext}");
                if let Some(found) = existing_rel_file(root, &candidate) {
                    return Some(found);
                }
            }
        }
    }

    // 3. Extension probing (`./session` -> `./session.ts`, ...).
    for ext in TS_JS_EXTS {
        let candidate = format!("{base}{ext}");
        if let Some(found) = existing_rel_file(root, &candidate) {
            return Some(found);
        }
    }

    // 4. Directory index probing (`./auth` -> `./auth/index.ts`, ...).
    for ext in TS_JS_EXTS {
        let candidate = if base.is_empty() {
            format!("index{ext}")
        } else {
            format!("{base}/index{ext}")
        };
        if let Some(found) = existing_rel_file(root, &candidate) {
            return Some(found);
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Python resolution
// ---------------------------------------------------------------------------

fn resolve_python(root: &Path, from_file: &str, mut edge: ImportEdge, out: &mut Vec<ImportEdge>) {
    let spec = edge.specifier.trim();
    let leading_dots = spec.bytes().take_while(|&b| b == b'.').count();

    let (base_dirs, rest) = if leading_dots > 0 {
        let mut dir_parts: Vec<&str> = split_non_empty(parent_rel(from_file));
        let ascend = leading_dots - 1;
        if ascend > dir_parts.len() {
            out.push(edge);
            return;
        }
        dir_parts.truncate(dir_parts.len() - ascend);
        (vec![dir_parts.join("/")], &spec[leading_dots..])
    } else {
        // Absolute dotted imports: probe workspace root first, then `src/` layout.
        (vec![String::new(), "src".to_string()], spec)
    };

    let rest_segs: Vec<&str> = rest
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    for base in &base_dirs {
        let mod_base = join_segments(base, &rest_segs);

        if rest_segs.is_empty() {
            // `from . import a, b` / `from .. import a, b` -> check submodules `<base>/<a>.py`,
            // then `<base>/__init__.py`.
            let mut sub_files = Vec::new();
            let mut sym_names = Vec::new();
            for name in &edge.imported_names {
                let child_base = join_segments(base, &[name.as_str()]);
                if let Some(sub) = probe_python_module(root, &child_base) {
                    sub_files.push(sub);
                } else {
                    sym_names.push(name.clone());
                }
            }
            if !sub_files.is_empty() {
                if sym_names.is_empty() {
                    edge.resolved_files = sub_files;
                    edge.imported_names.clear();
                    out.push(edge);
                    return;
                }
                let mut sub_edge = edge.clone();
                sub_edge.resolved_files = sub_files;
                sub_edge.imported_names.clear();
                out.push(sub_edge);

                if let Some(init_file) = probe_python_init(root, base) {
                    edge.resolved_files = vec![init_file];
                    edge.imported_names = sym_names;
                    out.push(edge);
                }
                return;
            }
            if let Some(init_file) = probe_python_init(root, base) {
                edge.resolved_files = vec![init_file];
                out.push(edge);
                return;
            }
            continue;
        }

        // Direct `.py` file match: `pkg/mod.py`.
        let py_file = format!("{mod_base}.py");
        if let Some(found) = existing_rel_file(root, &py_file) {
            edge.resolved_files = vec![found];
            out.push(edge);
            return;
        }

        // Package directory: `pkg/mod/__init__.py` or submodules `pkg/mod/<name>.py`.
        if !edge.imported_names.is_empty() {
            let mut sub_files = Vec::new();
            let mut sym_names = Vec::new();
            for name in &edge.imported_names {
                let child_base = join_segments(&mod_base, &[name.as_str()]);
                if let Some(sub) = probe_python_module(root, &child_base) {
                    sub_files.push(sub);
                } else {
                    sym_names.push(name.clone());
                }
            }
            if !sub_files.is_empty() {
                if sym_names.is_empty() {
                    edge.resolved_files = sub_files;
                    edge.imported_names.clear();
                    out.push(edge);
                    return;
                }
                let mut sub_edge = edge.clone();
                sub_edge.resolved_files = sub_files;
                sub_edge.imported_names.clear();
                out.push(sub_edge);

                if let Some(init_file) = probe_python_init(root, &mod_base) {
                    edge.resolved_files = vec![init_file];
                    edge.imported_names = sym_names;
                    out.push(edge);
                }
                return;
            }
        }

        if let Some(init_file) = probe_python_init(root, &mod_base) {
            edge.resolved_files = vec![init_file];
            out.push(edge);
            return;
        }
    }

    out.push(edge);
}

fn probe_python_module(root: &Path, mod_base: &str) -> Option<String> {
    if mod_base.is_empty() {
        return None;
    }
    let py_file = format!("{mod_base}.py");
    if let Some(found) = existing_rel_file(root, &py_file) {
        return Some(found);
    }
    probe_python_init(root, mod_base)
}

fn probe_python_init(root: &Path, dir: &str) -> Option<String> {
    let init = if dir.is_empty() {
        "__init__.py".to_string()
    } else {
        format!("{dir}/__init__.py")
    };
    existing_rel_file(root, &init)
}

// ---------------------------------------------------------------------------
// Rust resolution
// ---------------------------------------------------------------------------

fn resolve_rust(root: &Path, from_file: &str, mut edge: ImportEdge, out: &mut Vec<ImportEdge>) {
    // 1. `mod x;` external module declaration.
    if let Some(mod_name) = edge.specifier.strip_prefix("mod ") {
        let mod_name = mod_name.trim();
        let mut base = rust_module_path(from_file);
        base.push(mod_name.to_string());
        if let Some(file) = probe_rust_module(root, &base) {
            edge.resolved_files = vec![file];
        }
        out.push(edge);
        return;
    }

    // 2. `use` path starting with `crate::`, `self::`, or `super::`.
    let spec_clean = edge
        .specifier
        .strip_suffix("::*")
        .unwrap_or(edge.specifier.as_str());
    let segs: Vec<&str> = spec_clean.split("::").filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        out.push(edge);
        return;
    }

    let (base_dirs, tail): (Vec<Vec<String>>, &[&str]) = match segs[0] {
        "crate" => (rust_crate_src_dirs(root, from_file), &segs[1..]),
        "self" => (vec![rust_module_path(from_file)], &segs[1..]),
        "super" => {
            let super_count = segs.iter().take_while(|&&s| s == "super").count();
            let mut mod_path = rust_module_path(from_file);
            if super_count > mod_path.len() {
                out.push(edge);
                return;
            }
            mod_path.truncate(mod_path.len() - super_count);
            (vec![mod_path], &segs[super_count..])
        }
        _ => {
            // External crate (`std::...`, `serde::...`, etc.).
            out.push(edge);
            return;
        }
    };

    // Distinguish whether `edge.imported_names` came from a `{A, B}` list vs a single-path leaf.
    let is_brace_list = !edge.imported_names.is_empty()
        && !(edge.imported_names.len() == 1
            && segs.last().copied() == Some(edge.imported_names[0].as_str()));

    for base in &base_dirs {
        // Case A: brace list `use crate::auth::{session, UserSession};`
        if is_brace_list {
            let mut prefix_path = base.clone();
            prefix_path.extend(tail.iter().map(|s| (*s).to_string()));

            let mut sub_files = Vec::new();
            let mut sym_names = Vec::new();
            for name in &edge.imported_names {
                let mut child = prefix_path.clone();
                child.push(name.clone());
                if let Some(sub) = probe_rust_module(root, &child) {
                    sub_files.push(sub);
                } else {
                    sym_names.push(name.clone());
                }
            }

            if !sub_files.is_empty() {
                if sym_names.is_empty() {
                    edge.resolved_files = sub_files;
                    edge.imported_names.clear();
                    out.push(edge);
                    return;
                }
                let mut sub_edge = edge.clone();
                sub_edge.resolved_files = sub_files;
                sub_edge.imported_names.clear();
                out.push(sub_edge);

                if let Some((file, remaining)) = walk_down_rust_module(root, base, tail) {
                    edge.resolved_files = vec![file];
                    edge.imported_names = sym_names;
                    if let Some(&owner) = remaining.first() {
                        if !edge.imported_names.iter().any(|n| n == owner) {
                            edge.imported_names.push(owner.to_string());
                        }
                    }
                    out.push(edge);
                }
                return;
            }

            if let Some((file, remaining)) = walk_down_rust_module(root, base, tail) {
                edge.resolved_files = vec![file];
                if let Some(&owner) = remaining.first() {
                    if !edge.imported_names.iter().any(|n| n == owner) {
                        edge.imported_names.push(owner.to_string());
                    }
                }
                out.push(edge);
                return;
            }
            continue;
        }

        // Case B: single path (`use crate::a::b::Sym;`, `use crate::a::b;`, `use crate::a::*;`)
        if let Some((file, remaining)) = walk_down_rust_module(root, base, tail) {
            edge.resolved_files = vec![file];
            if remaining.is_empty() {
                // Entire path resolved to a module file (or wildcard) -> module-level import.
                edge.imported_names.clear();
            } else if remaining.len() == 1 {
                edge.imported_names = vec![remaining[0].to_string()];
            } else {
                // e.g. `use crate::auth::session::UserSession::new;`
                edge.imported_names = vec![
                    remaining[0].to_string(),
                    format!("{}::{}", remaining[0], remaining[1]),
                ];
            }
            out.push(edge);
            return;
        }
    }

    out.push(edge);
}

/// Walk down `tail` from longest prefix to empty (crate root `lib.rs`/`main.rs`) until a Rust
/// module file matches. Returns `(resolved_file, remaining_symbol_segments)`.
fn walk_down_rust_module<'a>(
    root: &Path,
    base: &[String],
    tail: &'a [&'a str],
) -> Option<(String, &'a [&'a str])> {
    for len in (1..=tail.len()).rev() {
        let mut candidate = base.to_vec();
        candidate.extend(tail[..len].iter().map(|s| (*s).to_string()));
        if let Some(file) = probe_rust_module(root, &candidate) {
            return Some((file, &tail[len..]));
        }
    }
    // Fall back to the base module file itself (`src/auth.rs`, `src/auth/mod.rs`, `src/lib.rs`, `src/main.rs`).
    if let Some(file) = probe_rust_module_or_root(root, base) {
        return Some((file, tail));
    }
    None
}

fn rust_module_path(from_file: &str) -> Vec<String> {
    let parts: Vec<&str> = split_non_empty(from_file);
    let Some((&file_name, dirs)) = parts.split_last() else {
        return Vec::new();
    };
    let mut path: Vec<String> = dirs.iter().map(|s| (*s).to_string()).collect();
    if !matches!(file_name, "lib.rs" | "main.rs" | "mod.rs") {
        let stem = file_name.strip_suffix(".rs").unwrap_or(file_name);
        if !stem.is_empty() {
            path.push(stem.to_string());
        }
    }
    path
}

fn rust_crate_src_dirs(root: &Path, from_file: &str) -> Vec<Vec<String>> {
    let dir_parts: Vec<&str> = split_non_empty(parent_rel(from_file));
    // Nearest ancestor named `src` (handles both `src/...` and `crates/foo/src/...`).
    if let Some(idx) = dir_parts.iter().rposition(|&p| p == "src") {
        return vec![dir_parts[..=idx].iter().map(|s| (*s).to_string()).collect()];
    }
    let mut dirs = vec![Vec::new()];
    if join_rel(root, "src").is_dir() {
        dirs.push(vec!["src".to_string()]);
    }
    dirs
}

fn probe_rust_module(root: &Path, segments: &[String]) -> Option<String> {
    if segments.is_empty() {
        return None;
    }
    let rel = segments.join("/");
    let rs_file = format!("{rel}.rs");
    if let Some(found) = existing_rel_file(root, &rs_file) {
        return Some(found);
    }
    let mod_file = format!("{rel}/mod.rs");
    if let Some(found) = existing_rel_file(root, &mod_file) {
        return Some(found);
    }
    None
}

fn probe_rust_module_or_root(root: &Path, segments: &[String]) -> Option<String> {
    if let Some(file) = probe_rust_module(root, segments) {
        return Some(file);
    }
    let prefix = segments.join("/");
    for root_file in ["lib.rs", "main.rs"] {
        let candidate = if prefix.is_empty() {
            root_file.to_string()
        } else {
            format!("{prefix}/{root_file}")
        };
        if let Some(found) = existing_rel_file(root, &candidate) {
            return Some(found);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Go resolution
// ---------------------------------------------------------------------------

/// Find the nearest `go.mod` walking up from `from_file` to `root`, returning
/// `(module_dir_rel, module_path)`.
fn read_go_module_info(root: &Path, from_file: &str) -> Option<(String, String)> {
    let mut parts: Vec<&str> = split_non_empty(parent_rel(from_file));
    loop {
        let dir_rel = parts.join("/");
        let mod_file = if dir_rel.is_empty() {
            root.join("go.mod")
        } else {
            join_rel(root, &dir_rel).join("go.mod")
        };
        if let Ok(raw) = fs::read_to_string(&mod_file) {
            let content = strip_utf8_bom(&raw);
            for line in content.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("module") {
                    if rest.starts_with(char::is_whitespace) {
                        let mod_path = rest.split_whitespace().next()?;
                        if !mod_path.is_empty() {
                            return Some((dir_rel, mod_path.trim_matches('"').to_string()));
                        }
                    }
                }
            }
        }
        if parts.is_empty() {
            break;
        }
        parts.pop();
    }
    None
}

fn resolve_go(
    root: &Path,
    from_file: &str,
    specifier: &str,
    go_mod: Option<(&str, &str)>,
) -> Vec<String> {
    if let Some((mod_dir, mod_path)) = go_mod {
        if specifier == mod_path {
            return list_go_package_files(root, mod_dir, from_file);
        }
        if let Some(sub_dir) = specifier
            .strip_prefix(mod_path)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            let Some(clean_sub) = clean_rel_path(sub_dir) else {
                return Vec::new();
            };
            let combined = if mod_dir.is_empty() {
                clean_sub
            } else {
                format!("{mod_dir}/{clean_sub}")
            };
            return list_go_package_files(root, &combined, from_file);
        }
        // With an explicit `go.mod`, paths outside the module are external/stdlib.
        return Vec::new();
    }

    // No `go.mod`: suffix-match import path segments against directories under `root`, longest first.
    let parts: Vec<&str> = specifier.split('/').filter(|s| !s.is_empty()).collect();
    for start in 0..parts.len() {
        let candidate_dir = parts[start..].join("/");
        let Some(clean_dir) = clean_rel_path(&candidate_dir) else {
            continue;
        };
        let files = list_go_package_files(root, &clean_dir, from_file);
        if !files.is_empty() {
            return files;
        }
    }

    Vec::new()
}

fn list_go_package_files(root: &Path, rel_dir: &str, from_file: &str) -> Vec<String> {
    let canonical_dir = if rel_dir.is_empty() {
        String::new()
    } else {
        let Some(dir) = existing_rel_dir(root, rel_dir) else {
            return Vec::new();
        };
        dir
    };

    let dir_path = if canonical_dir.is_empty() {
        root.to_path_buf()
    } else {
        join_rel(root, &canonical_dir)
    };
    if !dir_path.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&dir_path) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let lower = name_str.to_ascii_lowercase();
        if !lower.ends_with(".go") || lower.ends_with("_test.go") {
            continue;
        }
        if is_go_build_ignored(&entry.path()) {
            continue;
        }
        let rel = if canonical_dir.is_empty() {
            name_str.to_string()
        } else {
            format!("{canonical_dir}/{name_str}")
        };
        let norm = normalize_rel_path(&rel);
        if !same_rel_path(&norm, from_file) {
            files.push(norm);
        }
    }
    files.sort();
    files
}

/// Returns `true` when a Go file carries a standalone `//go:build ignore` or `// +build ignore`
/// build constraint before its `package` clause (Go's convention for standalone generators/scripts
/// that are not part of the importable package).
fn is_go_build_ignored(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut buf = [0u8; GO_BUILD_HEADER_LIMIT];
    let Ok(n) = file.read(&mut buf) else {
        return false;
    };
    let lossy = String::from_utf8_lossy(&buf[..n]);
    let header = strip_utf8_bom(&lossy);

    let mut in_block_comment = false;
    for line in header.lines() {
        let trimmed = line.trim();
        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("/*") {
            if !trimmed.contains("*/") {
                in_block_comment = true;
            }
            continue;
        }
        if let Some(expr) = trimmed.strip_prefix("//go:build") {
            if expr.starts_with(char::is_whitespace) && expr.trim() == "ignore" {
                return true;
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("//") {
            let after_slashes = rest.trim_start();
            if let Some(expr) = after_slashes.strip_prefix("+build") {
                if expr.starts_with(char::is_whitespace) {
                    let tags: Vec<&str> = expr.split_whitespace().collect();
                    if tags == ["ignore"] {
                        return true;
                    }
                }
            }
            continue;
        }
        // Reached `package ...` or another non-comment token: build constraints only precede it.
        break;
    }
    false
}

// ---------------------------------------------------------------------------
// Path utilities (forward-slash normalized, never escaping `root`)
// ---------------------------------------------------------------------------

pub(super) fn same_rel_path(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Normalize a forward-slash relative path, resolving `.` and `..` without allowing escapes
/// outside `root`, leading `/`, or Windows drive prefixes (`C:...`).
pub(super) fn clean_rel_path(rel: &str) -> Option<String> {
    // Slashes, `.` and empty parts as everywhere else; what is added here is `..` and the
    // refusal of a path that is not relative.
    let norm = normalize_rel_path(rel);
    if norm.is_empty() || norm.starts_with('/') {
        return None;
    }
    let bytes = norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    let mut stack: Vec<&str> = Vec::new();
    for seg in norm.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            other => stack.push(other),
        }
    }
    (!stack.is_empty()).then(|| stack.join("/"))
}

/// Join a forward-slash relative path onto `root` component-by-component so native separators are
/// always used (safe on Unix and on Windows verbatim `\\?\` paths alike).
pub(super) fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        out.push(seg);
    }
    out
}

/// Recover the actual on-disk casing of each component of `rel` under `root`.
///
/// Exact matches are always preferred over case-insensitive matches, so case-sensitive Unix
/// filesystems with sibling `Foo.ts` and `foo.ts` never conflate the two, while case-insensitive
/// filesystems (Windows NTFS, macOS APFS, WSL `/mnt/c`) return the true on-disk spelling.
pub(super) fn canonicalize_rel_casing(root: &Path, rel: &str) -> Option<String> {
    let mut cur_dir = root.to_path_buf();
    let mut resolved_parts = Vec::new();

    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        let entries = fs::read_dir(&cur_dir).ok()?;
        let mut exact: Option<String> = None;
        let mut folded: Option<String> = None;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == seg {
                exact = Some(name_str.into_owned());
                break;
            }
            if folded.is_none() && name_str.eq_ignore_ascii_case(seg) {
                folded = Some(name_str.into_owned());
            }
        }
        let matched = exact.or(folded)?;
        cur_dir.push(&matched);
        resolved_parts.push(matched);
    }

    (!resolved_parts.is_empty()).then(|| resolved_parts.join("/"))
}

/// Check that `rel` points to an existing file under `root` and return its canonical on-disk
/// relative path (matching the filesystem's actual casing).
pub(super) fn existing_rel_file(root: &Path, rel: &str) -> Option<String> {
    let clean = clean_rel_path(rel)?;
    if !join_rel(root, &clean).is_file() {
        return None;
    }
    canonicalize_rel_casing(root, &clean).or(Some(clean))
}

fn existing_rel_dir(root: &Path, rel: &str) -> Option<String> {
    let clean = clean_rel_path(rel)?;
    if !join_rel(root, &clean).is_dir() {
        return None;
    }
    canonicalize_rel_casing(root, &clean).or(Some(clean))
}

fn parent_rel(rel_file: &str) -> &str {
    match rel_file.rfind('/') {
        Some(idx) => &rel_file[..idx],
        None => "",
    }
}

fn split_non_empty(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

fn join_segments(base: &str, segs: &[&str]) -> String {
    let mut parts: Vec<&str> = split_non_empty(base);
    parts.extend(segs.iter().copied().filter(|s| !s.is_empty()));
    parts.join("/")
}

fn join_normalize(base_dir: &str, rel_spec: &str) -> Option<String> {
    let mut stack: Vec<&str> = split_non_empty(base_dir);
    let normalized = rel_spec.replace('\\', "/");
    for seg in normalized.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            other => stack.push(other),
        }
    }
    Some(stack.join("/"))
}
