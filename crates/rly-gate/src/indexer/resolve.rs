use std::fs;
use std::path::Path;

use rly_core::{normalize_rel_path, FileIndex, ImportEdge, SourceLanguage};

const TS_JS_EXTS: &[&str] = &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];

pub(super) fn resolve_imports(root: &Path, index: &mut FileIndex) {
    let from_file = index.file_path.clone();
    let old_imports = std::mem::take(&mut index.imports);
    let mut resolved = Vec::with_capacity(old_imports.len());

    match index.language {
        SourceLanguage::TypeScript | SourceLanguage::Tsx | SourceLanguage::JavaScript => {
            for mut edge in old_imports {
                if let Some(target) = resolve_ts_js(root, &from_file, &edge.specifier) {
                    edge.resolved_files = vec![target];
                }
                resolved.push(edge);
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
            let go_mod = read_go_module_path(root);
            for mut edge in old_imports {
                edge.resolved_files =
                    resolve_go(root, &from_file, &edge.specifier, go_mod.as_deref());
                resolved.push(edge);
            }
        }
    }

    index.imports = resolved;
}

// ---------------------------------------------------------------------------
// TypeScript / TSX / JavaScript resolution
// ---------------------------------------------------------------------------

fn resolve_ts_js(root: &Path, from_file: &str, specifier: &str) -> Option<String> {
    if !specifier.starts_with("./") && !specifier.starts_with("../") && specifier != "." && specifier != ".." {
        return None;
    }
    let from_dir = parent_rel(from_file);
    let base = join_normalize(from_dir, specifier)?;

    // 1. Exact file path (e.g. `./session.ts` or `./session.js`).
    if is_rel_file(root, &base) {
        return Some(base);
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
                if is_rel_file(root, &candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    // 3. Extension probing (`./session` -> `./session.ts`, ...).
    for ext in TS_JS_EXTS {
        let candidate = format!("{base}{ext}");
        if is_rel_file(root, &candidate) {
            return Some(candidate);
        }
    }

    // 4. Directory index probing (`./auth` -> `./auth/index.ts`, ...).
    for ext in TS_JS_EXTS {
        let candidate = if base.is_empty() {
            format!("index{ext}")
        } else {
            format!("{base}/index{ext}")
        };
        if is_rel_file(root, &candidate) {
            return Some(candidate);
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Python resolution
// ---------------------------------------------------------------------------

fn resolve_python(
    root: &Path,
    from_file: &str,
    mut edge: ImportEdge,
    out: &mut Vec<ImportEdge>,
) {
    let spec = edge.specifier.as_str();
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

    let rest_segs: Vec<&str> = rest.split('.').filter(|s| !s.is_empty()).collect();

    for base in &base_dirs {
        let mod_base = join_segments(base, &rest_segs);

        if rest_segs.is_empty() {
            // `from . import a, b` -> check submodules `<base>/<a>.py`, then `<base>/__init__.py`.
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
        if is_rel_file(root, &py_file) {
            edge.resolved_files = vec![py_file];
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
    if is_rel_file(root, &py_file) {
        return Some(py_file);
    }
    probe_python_init(root, mod_base)
}

fn probe_python_init(root: &Path, dir: &str) -> Option<String> {
    let init = if dir.is_empty() {
        "__init__.py".to_string()
    } else {
        format!("{dir}/__init__.py")
    };
    is_rel_file(root, &init).then_some(init)
}

// ---------------------------------------------------------------------------
// Rust resolution
// ---------------------------------------------------------------------------

fn resolve_rust(
    root: &Path,
    from_file: &str,
    mut edge: ImportEdge,
    out: &mut Vec<ImportEdge>,
) {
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
    if root.join("src").is_dir() {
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
    if is_rel_file(root, &rs_file) {
        return Some(rs_file);
    }
    let mod_file = format!("{rel}/mod.rs");
    if is_rel_file(root, &mod_file) {
        return Some(mod_file);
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
        if is_rel_file(root, &candidate) {
            return Some(candidate);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Go resolution
// ---------------------------------------------------------------------------

fn read_go_module_path(root: &Path) -> Option<String> {
    let content = fs::read_to_string(root.join("go.mod")).ok()?;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("module") {
            if rest.starts_with(char::is_whitespace) {
                let mod_path = rest.split_whitespace().next()?;
                if !mod_path.is_empty() {
                    return Some(mod_path.trim_matches('"').to_string());
                }
            }
        }
    }
    None
}

fn resolve_go(
    root: &Path,
    from_file: &str,
    specifier: &str,
    go_mod: Option<&str>,
) -> Vec<String> {
    if let Some(mod_path) = go_mod {
        if specifier == mod_path {
            return list_go_package_files(root, "", from_file);
        }
        if let Some(rel_dir) = specifier
            .strip_prefix(mod_path)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            return list_go_package_files(root, rel_dir, from_file);
        }
        // With an explicit `go.mod`, paths outside the module are external/stdlib.
        return Vec::new();
    }

    // No `go.mod`: suffix-match import path segments against directories under `root`, longest first.
    let parts: Vec<&str> = specifier.split('/').filter(|s| !s.is_empty()).collect();
    for start in 0..parts.len() {
        let candidate_dir = parts[start..].join("/");
        let files = list_go_package_files(root, &candidate_dir, from_file);
        if !files.is_empty() {
            return files;
        }
    }

    Vec::new()
}

fn list_go_package_files(root: &Path, rel_dir: &str, from_file: &str) -> Vec<String> {
    let dir_path = if rel_dir.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_dir)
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
        let rel = if rel_dir.is_empty() {
            name_str.to_string()
        } else {
            format!("{rel_dir}/{name_str}")
        };
        let norm = normalize_rel_path(&rel);
        if norm != from_file {
            files.push(norm);
        }
    }
    files.sort();
    files
}

// ---------------------------------------------------------------------------
// Path utilities (forward-slash normalized, never escaping `root`)
// ---------------------------------------------------------------------------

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

fn is_rel_file(root: &Path, rel: &str) -> bool {
    if rel.is_empty() {
        return false;
    }
    root.join(rel).is_file()
}
