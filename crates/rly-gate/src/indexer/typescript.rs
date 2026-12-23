use std::collections::HashSet;

use rly_core::{ImportEdge, SymbolDef, SymbolKind};
use tree_sitter::Node;

use super::{make_symbol, node_text, unquote_string};

/// Re-export edge extracted from a TypeScript / JavaScript barrel file (`export ... from '...'`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TsReexport {
    pub specifier: String,
    pub kind: TsReexportKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TsReexportKind {
    /// `export * from './x'`
    Star,
    /// `export * as ns from './x'`
    Namespace(String),
    /// `export { A, B as C, default as D } from './x'` as `(original_name, exported_alias)` pairs.
    Named(Vec<(String, String)>),
}

struct DeferredAlias<'a> {
    local_name: String,
    exported_alias: String,
    stmt_node: Node<'a>,
}

pub(super) fn extract(
    root: Node<'_>,
    source: &str,
    file_path: &str,
) -> (Vec<SymbolDef>, Vec<ImportEdge>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    let mut deferred_exports: HashSet<String> = HashSet::new();
    let mut deferred_aliases: Vec<DeferredAlias<'_>> = Vec::new();
    let mut private_methods: HashSet<String> = HashSet::new();

    visit_top_level(
        root,
        source,
        file_path,
        &mut symbols,
        &mut imports,
        &mut deferred_exports,
        &mut deferred_aliases,
        &mut private_methods,
    );

    if !deferred_exports.is_empty() {
        for sym in &mut symbols {
            if deferred_exports.contains(&sym.name) {
                sym.exported = true;
            } else if let Some((owner, method)) = sym.name.split_once('.') {
                if deferred_exports.contains(owner)
                    && !method.starts_with('#')
                    && !private_methods.contains(&sym.name)
                {
                    sym.exported = true;
                }
            }
        }
    }

    // Emit exported alias symbols for local `export { local as Alias }` statements so consumers
    // importing `{ Alias }` match leases when `local` or the export clause changes.
    for alias in deferred_aliases {
        if alias.exported_alias == alias.local_name || alias.exported_alias == "default" {
            continue;
        }
        if symbols
            .iter()
            .any(|s| s.name == alias.exported_alias && s.exported)
        {
            continue;
        }
        let target_sym = symbols.iter().find(|s| s.name == alias.local_name);
        let kind = target_sym.map_or(SymbolKind::Variable, |s| s.kind);
        let hash_source = match target_sym {
            Some(sym) => format!(
                "{} export {} as {}",
                sym.content_hash, alias.local_name, alias.exported_alias
            ),
            None => format!("export {} as {}", alias.local_name, alias.exported_alias),
        };
        symbols.push(make_symbol(
            alias.exported_alias,
            kind,
            file_path,
            alias.stmt_node,
            source,
            true,
            &hash_source,
        ));
    }

    (symbols, imports)
}

/// Extract all `export ... from '...'` re-export directives from a parsed TS/JS module.
pub(super) fn extract_reexports(root: Node<'_>, source: &str) -> Vec<TsReexport> {
    let mut out = Vec::new();
    collect_reexports(root, source, &mut out);
    out
}

fn collect_reexports(parent: Node<'_>, source: &str, out: &mut Vec<TsReexport>) {
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        if child.is_missing() {
            continue;
        }
        match child.kind() {
            "export_statement" => {
                if let Some(reexp) = parse_reexport_statement(child, source) {
                    out.push(reexp);
                }
            }
            "ERROR" => collect_reexports(child, source, out),
            _ => {}
        }
    }
}

fn parse_reexport_statement(node: Node<'_>, source: &str) -> Option<TsReexport> {
    let src_node = node.child_by_field_name("source")?;
    let specifier = unquote_string(node_text(src_node, source)?).to_string();
    if specifier.is_empty() {
        return None;
    }

    let pairs = extract_export_clause_pairs(node, source);
    if !pairs.is_empty() {
        return Some(TsReexport {
            specifier,
            kind: TsReexportKind::Named(pairs),
        });
    }

    // Distinguish `export * as ns from './x'` from `export * from './x'`.
    if let Some(ns_name) = extract_namespace_export_name(node, source) {
        return Some(TsReexport {
            specifier,
            kind: TsReexportKind::Namespace(ns_name),
        });
    }

    Some(TsReexport {
        specifier,
        kind: TsReexportKind::Star,
    })
}

fn extract_namespace_export_name(export_stmt: Node<'_>, source: &str) -> Option<String> {
    let mut cursor = export_stmt.walk();
    for child in export_stmt.children(&mut cursor) {
        if child.kind() == "namespace_export" {
            let mut inner = child.walk();
            for part in child.named_children(&mut inner) {
                if let Some(raw) = node_text(part, source) {
                    let name = unquote_string(raw).trim();
                    if !name.is_empty() {
                        return Some(name.to_string());
                    }
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn visit_top_level<'a>(
    parent: Node<'a>,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
    imports: &mut Vec<ImportEdge>,
    deferred_exports: &mut HashSet<String>,
    deferred_aliases: &mut Vec<DeferredAlias<'a>>,
    private_methods: &mut HashSet<String>,
) {
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        if child.is_missing() {
            continue;
        }
        match child.kind() {
            "export_statement" => {
                extract_export_statement(
                    child,
                    source,
                    file_path,
                    symbols,
                    imports,
                    deferred_exports,
                    deferred_aliases,
                    private_methods,
                );
            }
            "import_statement" => {
                extract_import_statement(child, source, file_path, imports);
            }
            "expression_statement" => {
                extract_expression_requires(child, source, file_path, imports);
            }
            "ERROR" => {
                visit_top_level(
                    child,
                    source,
                    file_path,
                    symbols,
                    imports,
                    deferred_exports,
                    deferred_aliases,
                    private_methods,
                );
            }
            _ => {
                extract_declaration(
                    child,
                    child,
                    false,
                    source,
                    file_path,
                    symbols,
                    imports,
                    private_methods,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_export_statement<'a>(
    node: Node<'a>,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
    imports: &mut Vec<ImportEdge>,
    deferred_exports: &mut HashSet<String>,
    deferred_aliases: &mut Vec<DeferredAlias<'a>>,
    private_methods: &mut HashSet<String>,
) {
    // Re-export with `from '...'`: `export { A, B as C } from './x'`, `export * from './x'`,
    // `export * as ns from './x'`.
    if let Some(src_node) = node.child_by_field_name("source") {
        if let Some(raw) = node_text(src_node, source) {
            let specifier = unquote_string(raw).to_string();
            if !specifier.is_empty() {
                let imported_names = extract_export_clause_pairs(node, source)
                    .into_iter()
                    .map(|(orig, _)| orig)
                    .collect();
                imports.push(ImportEdge {
                    from_file: file_path.to_string(),
                    specifier,
                    imported_names,
                    resolved_files: Vec::new(),
                    line: node.start_position().row as u32 + 1,
                });
            }
        }
        return;
    }

    // Exported declaration: `export function ...`, `export default class ...`, `export const ...`.
    if let Some(decl) = node.child_by_field_name("declaration") {
        extract_declaration(
            decl,
            node,
            true,
            source,
            file_path,
            symbols,
            imports,
            private_methods,
        );
        return;
    }

    // `export default <expr>;`
    if let Some(val) = node.child_by_field_name("value") {
        let unwrapped = unwrap_expression(val);
        match unwrapped.kind() {
            "identifier" => {
                if let Some(name) = node_text(unwrapped, source).map(str::trim) {
                    if !name.is_empty() {
                        deferred_exports.insert(name.to_string());
                    }
                }
            }
            "function_expression" | "generator_function" | "arrow_function" => {
                let name = unwrapped
                    .child_by_field_name("name")
                    .and_then(|n| node_text(n, source))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default");
                if let Some(text) = node_text(node, source) {
                    symbols.push(make_symbol(
                        name.to_string(),
                        SymbolKind::Function,
                        file_path,
                        node,
                        source,
                        true,
                        text,
                    ));
                }
            }
            "class" => {
                let name = unwrapped
                    .child_by_field_name("name")
                    .and_then(|n| node_text(n, source))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default");
                if let Some(text) = node_text(node, source) {
                    symbols.push(make_symbol(
                        name.to_string(),
                        SymbolKind::Class,
                        file_path,
                        node,
                        source,
                        true,
                        text,
                    ));
                    extract_class_methods(
                        unwrapped,
                        name,
                        true,
                        source,
                        file_path,
                        symbols,
                        private_methods,
                    );
                }
            }
            _ => {}
        }
        return;
    }

    // Local export list without `from`: `export { Foo, Bar as Baz };`
    for (local_name, exported_alias) in extract_export_clause_pairs(node, source) {
        deferred_exports.insert(local_name.clone());
        if exported_alias != local_name {
            deferred_aliases.push(DeferredAlias {
                local_name,
                exported_alias,
                stmt_node: node,
            });
        }
    }
}

/// Extract `(original_name, exported_alias)` pairs from `export_clause` specifiers.
fn extract_export_clause_pairs(export_stmt: Node<'_>, source: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut cursor = export_stmt.walk();
    for child in export_stmt.children(&mut cursor) {
        if child.kind() == "export_clause" {
            let mut inner = child.walk();
            for spec in child.children(&mut inner) {
                if spec.kind() == "export_specifier" {
                    let Some(name_node) = spec.child_by_field_name("name") else {
                        continue;
                    };
                    let Some(raw) = node_text(name_node, source) else {
                        continue;
                    };
                    let name = unquote_string(raw).trim();
                    if name.is_empty() {
                        continue;
                    }
                    let alias = spec
                        .child_by_field_name("alias")
                        .and_then(|a| node_text(a, source))
                        .map(|raw_alias| unquote_string(raw_alias).trim())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(name);
                    pairs.push((name.to_string(), alias.to_string()));
                }
            }
        }
    }
    pairs
}

#[allow(clippy::too_many_arguments)]
fn extract_declaration(
    node: Node<'_>,
    outer_node: Node<'_>,
    exported: bool,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
    imports: &mut Vec<ImportEdge>,
    private_methods: &mut HashSet<String>,
) {
    match node.kind() {
        "ambient_declaration" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                extract_declaration(
                    child,
                    outer_node,
                    exported,
                    source,
                    file_path,
                    symbols,
                    imports,
                    private_methods,
                );
            }
        }
        "function_declaration" | "generator_function_declaration" | "function_signature" => {
            let name = node
                .child_by_field_name("name")
                .and_then(|n| node_text(n, source))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| exported.then(|| "default".to_string()));
            if let (Some(name), Some(text)) = (name, node_text(outer_node, source)) {
                symbols.push(make_symbol(
                    name,
                    SymbolKind::Function,
                    file_path,
                    outer_node,
                    source,
                    exported,
                    text,
                ));
            }
        }
        "class_declaration" | "abstract_class_declaration" => {
            let name = node
                .child_by_field_name("name")
                .and_then(|n| node_text(n, source))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| exported.then(|| "default".to_string()));
            if let (Some(name), Some(text)) = (name, node_text(outer_node, source)) {
                symbols.push(make_symbol(
                    name.clone(),
                    SymbolKind::Class,
                    file_path,
                    outer_node,
                    source,
                    exported,
                    text,
                ));
                extract_class_methods(
                    node,
                    &name,
                    exported,
                    source,
                    file_path,
                    symbols,
                    private_methods,
                );
            }
        }
        "interface_declaration" => {
            push_simple_decl(
                node,
                outer_node,
                SymbolKind::Interface,
                exported,
                source,
                file_path,
                symbols,
            );
        }
        "type_alias_declaration" => {
            push_simple_decl(
                node,
                outer_node,
                SymbolKind::TypeAlias,
                exported,
                source,
                file_path,
                symbols,
            );
        }
        "enum_declaration" => {
            push_simple_decl(
                node,
                outer_node,
                SymbolKind::Enum,
                exported,
                source,
                file_path,
                symbols,
            );
        }
        "module" | "internal_module" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                if let (Some(raw), Some(text)) =
                    (node_text(name_node, source), node_text(outer_node, source))
                {
                    let name = unquote_string(raw).trim();
                    if !name.is_empty() {
                        symbols.push(make_symbol(
                            name.to_string(),
                            SymbolKind::Module,
                            file_path,
                            outer_node,
                            source,
                            exported,
                            text,
                        ));
                    }
                }
            }
        }
        "lexical_declaration" | "variable_declaration" | "using_declaration" => {
            extract_variable_declaration(
                node,
                exported,
                source,
                file_path,
                symbols,
                imports,
                private_methods,
            );
        }
        _ => {}
    }
}

fn push_simple_decl(
    node: Node<'_>,
    outer_node: Node<'_>,
    kind: SymbolKind,
    exported: bool,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let Some(name) = node_text(name_node, source).map(str::trim) else {
        return;
    };
    if name.is_empty() {
        return;
    }
    let Some(text) = node_text(outer_node, source) else {
        return;
    };
    symbols.push(make_symbol(
        name.to_string(),
        kind,
        file_path,
        outer_node,
        source,
        exported,
        text,
    ));
}

fn extract_class_methods(
    class_node: Node<'_>,
    class_name: &str,
    class_exported: bool,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
    private_methods: &mut HashSet<String>,
) {
    let Some(body) = class_node.child_by_field_name("body") else {
        return;
    };
    let mut cursor = body.walk();
    for member in body.children(&mut cursor) {
        match member.kind() {
            "method_definition" | "method_signature" | "abstract_method_signature" => {
                let Some(name_node) = member.child_by_field_name("name") else {
                    continue;
                };
                let Some(method_name) = node_text(name_node, source).map(str::trim) else {
                    continue;
                };
                if method_name.is_empty() {
                    continue;
                }
                let Some(text) = node_text(member, source) else {
                    continue;
                };
                let full_name = format!("{class_name}.{method_name}");
                let is_private =
                    method_name.starts_with('#') || has_private_modifier(member, source);
                if is_private {
                    private_methods.insert(full_name.clone());
                }
                symbols.push(make_symbol(
                    full_name,
                    SymbolKind::Method,
                    file_path,
                    member,
                    source,
                    class_exported && !is_private,
                    text,
                ));
            }
            "public_field_definition" | "field_definition" => {
                let Some(val) = member.child_by_field_name("value") else {
                    continue;
                };
                let unwrapped = unwrap_expression(val);
                if !matches!(
                    unwrapped.kind(),
                    "arrow_function" | "function_expression" | "generator_function"
                ) {
                    continue;
                }
                let name_node = member
                    .child_by_field_name("name")
                    .or_else(|| member.child_by_field_name("property"));
                let Some(method_name) = name_node
                    .and_then(|n| node_text(n, source))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let Some(text) = node_text(member, source) else {
                    continue;
                };
                let full_name = format!("{class_name}.{method_name}");
                let is_private =
                    method_name.starts_with('#') || has_private_modifier(member, source);
                if is_private {
                    private_methods.insert(full_name.clone());
                }
                symbols.push(make_symbol(
                    full_name,
                    SymbolKind::Method,
                    file_path,
                    member,
                    source,
                    class_exported && !is_private,
                    text,
                ));
            }
            _ => {}
        }
    }
}

fn has_private_modifier(node: Node<'_>, source: &str) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "accessibility_modifier" {
            if let Some(vis) = node_text(child, source) {
                return vis.trim() == "private";
            }
        }
    }
    false
}

fn extract_variable_declaration(
    decl_node: Node<'_>,
    exported: bool,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
    imports: &mut Vec<ImportEdge>,
    private_methods: &mut HashSet<String>,
) {
    let decl_kind_kw = decl_node
        .child_by_field_name("kind")
        .and_then(|k| node_text(k, source))
        .map(str::trim)
        .unwrap_or(if decl_node.kind() == "variable_declaration" {
            "var"
        } else {
            "const"
        });
    let is_const = decl_kind_kw == "const";
    let line = decl_node.start_position().row as u32 + 1;

    let mut cursor = decl_node.walk();
    for child in decl_node.children(&mut cursor) {
        if child.kind() != "variable_declarator" {
            continue;
        }
        let Some(name_node) = child.child_by_field_name("name") else {
            continue;
        };
        let value_node = child.child_by_field_name("value");

        // CommonJS `const x = require('./foo')`, `const { A, B } = require('./foo')`,
        // or `const A = require('./foo').A`.
        if let Some(val) = value_node {
            if let Some((specifier, prop_name)) = extract_require_call(val, source) {
                let imported_names = if let Some(prop) = prop_name {
                    vec![prop]
                } else if name_node.kind() == "object_pattern" {
                    extract_object_pattern_keys(name_node, source)
                } else {
                    Vec::new()
                };
                imports.push(ImportEdge {
                    from_file: file_path.to_string(),
                    specifier,
                    imported_names,
                    resolved_files: Vec::new(),
                    line,
                });
                if !exported {
                    continue;
                }
            }
        }

        if name_node.kind() != "identifier" {
            continue;
        }
        let Some(name) = node_text(name_node, source).map(str::trim) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let Some(declarator_text) = node_text(child, source) else {
            continue;
        };

        let unwrapped_val = value_node.map(unwrap_expression);
        let kind = match unwrapped_val.map(|v| v.kind()) {
            Some("arrow_function" | "function_expression" | "generator_function") => {
                SymbolKind::Function
            }
            Some("class") => SymbolKind::Class,
            _ if is_const => SymbolKind::Const,
            _ => SymbolKind::Variable,
        };

        let prefix = if exported {
            format!("export {decl_kind_kw} ")
        } else {
            format!("{decl_kind_kw} ")
        };
        let hash_text = format!("{prefix}{declarator_text}");
        symbols.push(make_symbol(
            name.to_string(),
            kind,
            file_path,
            child,
            source,
            exported,
            &hash_text,
        ));

        if let Some(val) = unwrapped_val {
            if val.kind() == "class" {
                extract_class_methods(
                    val,
                    name,
                    exported,
                    source,
                    file_path,
                    symbols,
                    private_methods,
                );
            }
        }
    }
}

fn unwrap_expression(mut node: Node<'_>) -> Node<'_> {
    loop {
        match node.kind() {
            "parenthesized_expression" => {
                if let Some(inner) = node.named_child(0) {
                    node = inner;
                } else {
                    return node;
                }
            }
            "as_expression" | "satisfies_expression" => {
                if let Some(inner) = node.named_child(0) {
                    node = inner;
                } else {
                    return node;
                }
            }
            _ => return node,
        }
    }
}

fn extract_import_statement(
    node: Node<'_>,
    source: &str,
    file_path: &str,
    imports: &mut Vec<ImportEdge>,
) {
    let line = node.start_position().row as u32 + 1;

    // TypeScript `import x = require('./foo');`
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "import_require_clause" {
            if let Some(src_node) = child.child_by_field_name("source") {
                if let Some(raw) = node_text(src_node, source) {
                    let specifier = unquote_string(raw).to_string();
                    if !specifier.is_empty() {
                        imports.push(ImportEdge {
                            from_file: file_path.to_string(),
                            specifier,
                            imported_names: Vec::new(),
                            resolved_files: Vec::new(),
                            line,
                        });
                    }
                }
            }
            return;
        }
    }

    let Some(src_node) = node.child_by_field_name("source") else {
        return;
    };
    let Some(raw) = node_text(src_node, source) else {
        return;
    };
    let specifier = unquote_string(raw).to_string();
    if specifier.is_empty() {
        return;
    }

    let mut imported_names = Vec::new();
    let mut has_default_or_namespace = false;

    let mut stmt_cursor = node.walk();
    for child in node.children(&mut stmt_cursor) {
        if child.kind() != "import_clause" {
            continue;
        }
        let mut clause_cursor = child.walk();
        for part in child.named_children(&mut clause_cursor) {
            match part.kind() {
                "namespace_import" | "identifier" => {
                    has_default_or_namespace = true;
                }
                "named_imports" => {
                    let mut named_cursor = part.walk();
                    for spec in part.named_children(&mut named_cursor) {
                        if spec.kind() == "import_specifier" {
                            if let Some(name_node) = spec.child_by_field_name("name") {
                                if let Some(raw_name) = node_text(name_node, source) {
                                    let name = unquote_string(raw_name).trim();
                                    if !name.is_empty() {
                                        imported_names.push(name.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Default or namespace imports bind the whole/default module (whose local name may differ
    // from the exported symbol name), so leave `imported_names` empty to match all leases on
    // the resolved file.
    if has_default_or_namespace {
        imported_names.clear();
    }

    imports.push(ImportEdge {
        from_file: file_path.to_string(),
        specifier,
        imported_names,
        resolved_files: Vec::new(),
        line,
    });
}

fn extract_expression_requires(
    expr_stmt: Node<'_>,
    source: &str,
    file_path: &str,
    imports: &mut Vec<ImportEdge>,
) {
    let line = expr_stmt.start_position().row as u32 + 1;
    let mut cursor = expr_stmt.walk();
    for child in expr_stmt.named_children(&mut cursor) {
        if let Some(specifier) = extract_require_specifier(child, source) {
            imports.push(ImportEdge {
                from_file: file_path.to_string(),
                specifier,
                imported_names: Vec::new(),
                resolved_files: Vec::new(),
                line,
            });
        }
    }
}

fn extract_require_call(node: Node<'_>, source: &str) -> Option<(String, Option<String>)> {
    let unwrapped = unwrap_expression(node);
    if unwrapped.kind() == "member_expression" {
        let obj = unwrapped.child_by_field_name("object")?;
        let prop = unwrapped.child_by_field_name("property")?;
        let specifier = extract_require_specifier(obj, source)?;
        let prop_name = node_text(prop, source)?.trim();
        let prop_opt = (!prop_name.is_empty()).then(|| prop_name.to_string());
        return Some((specifier, prop_opt));
    }
    extract_require_specifier(unwrapped, source).map(|s| (s, None))
}

fn extract_require_specifier(node: Node<'_>, source: &str) -> Option<String> {
    let unwrapped = unwrap_expression(node);
    if unwrapped.kind() != "call_expression" {
        return None;
    }
    let func = unwrapped.child_by_field_name("function")?;
    if node_text(func, source)?.trim() != "require" {
        return None;
    }
    let args = unwrapped.child_by_field_name("arguments")?;
    let first_arg = args.named_child(0)?;
    if first_arg.kind() != "string" {
        return None;
    }
    let specifier = unquote_string(node_text(first_arg, source)?).to_string();
    if specifier.is_empty() {
        None
    } else {
        Some(specifier)
    }
}

fn extract_object_pattern_keys(pattern: Node<'_>, source: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut cursor = pattern.walk();
    for child in pattern.named_children(&mut cursor) {
        match child.kind() {
            "shorthand_property_identifier_pattern" => {
                if let Some(name) = node_text(child, source).map(str::trim) {
                    if !name.is_empty() {
                        names.push(name.to_string());
                    }
                }
            }
            "pair_pattern" => {
                if let Some(key) = child.child_by_field_name("key") {
                    if let Some(raw) = node_text(key, source) {
                        let name = unquote_string(raw).trim();
                        if !name.is_empty() {
                            names.push(name.to_string());
                        }
                    }
                }
            }
            "object_assignment_pattern" => {
                if let Some(left) = child.child_by_field_name("left") {
                    if let Some(name) = node_text(left, source).map(str::trim) {
                        if !name.is_empty() {
                            names.push(name.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    names
}
