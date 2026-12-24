use rly_core::{ImportEdge, SymbolDef, SymbolKind};
use tree_sitter::Node;

use super::{make_symbol, node_text};

pub(super) fn extract(
    root: Node<'_>,
    source: &str,
    file_path: &str,
) -> (Vec<SymbolDef>, Vec<ImportEdge>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    visit_top_level(root, source, file_path, &mut symbols, &mut imports);
    (symbols, imports)
}

fn visit_top_level(
    parent: Node<'_>,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
    imports: &mut Vec<ImportEdge>,
) {
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        if child.is_missing() {
            continue;
        }
        match child.kind() {
            "function_item" | "function_signature_item" => {
                push_named_item(child, SymbolKind::Function, source, file_path, symbols);
            }
            "struct_item" | "union_item" => {
                push_named_item(child, SymbolKind::Struct, source, file_path, symbols);
            }
            "enum_item" => {
                push_named_item(child, SymbolKind::Enum, source, file_path, symbols);
            }
            "trait_item" => {
                push_named_item(child, SymbolKind::Trait, source, file_path, symbols);
            }
            "type_item" => {
                push_named_item(child, SymbolKind::TypeAlias, source, file_path, symbols);
            }
            "const_item" | "static_item" => {
                push_named_item(child, SymbolKind::Const, source, file_path, symbols);
            }
            "mod_item" => {
                push_named_item(child, SymbolKind::Module, source, file_path, symbols);
                // External module declaration `mod foo;` (no inline `{ ... }` body).
                if child.child_by_field_name("body").is_none() {
                    if let Some(name) = field_name_text(child, "name", source) {
                        imports.push(ImportEdge {
                            from_file: file_path.to_string(),
                            specifier: format!("mod {name}"),
                            imported_names: Vec::new(),
                            resolved_files: Vec::new(),
                            line: child.start_position().row as u32 + 1,
                        });
                    }
                }
            }
            "impl_item" => {
                extract_impl_methods(child, source, file_path, symbols);
            }
            "use_declaration" => {
                extract_use_declaration(child, source, file_path, imports);
            }
            // Salvage top-level declarations inside a syntax-error recovery node.
            "ERROR" => {
                visit_top_level(child, source, file_path, symbols, imports);
            }
            _ => {}
        }
    }
}

fn push_named_item(
    node: Node<'_>,
    kind: SymbolKind,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
) {
    let Some(name) = field_name_text(node, "name", source) else {
        return;
    };
    let Some(text) = node_text(node, source) else {
        return;
    };
    let exported = has_pub_visibility(node, source);
    symbols.push(make_symbol(
        name.to_string(),
        kind,
        file_path,
        node,
        source,
        exported,
        text,
    ));
}

fn extract_impl_methods(
    impl_node: Node<'_>,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
) {
    let Some(type_node) = impl_node.child_by_field_name("type") else {
        return;
    };
    let Some(type_name) = extract_impl_type_name(type_node, source) else {
        return;
    };
    let Some(body) = impl_node.child_by_field_name("body") else {
        return;
    };

    let mut cursor = body.walk();
    for item in body.children(&mut cursor) {
        if !matches!(item.kind(), "function_item" | "function_signature_item") {
            continue;
        }
        let Some(method_name) = field_name_text(item, "name", source) else {
            continue;
        };
        let Some(text) = node_text(item, source) else {
            continue;
        };
        let exported = has_pub_visibility(item, source);
        symbols.push(make_symbol(
            format!("{type_name}::{method_name}"),
            SymbolKind::Method,
            file_path,
            item,
            source,
            exported,
            text,
        ));
    }
}

fn extract_impl_type_name<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    match node.kind() {
        "type_identifier" | "identifier" | "primitive_type" => node_text(node, source),
        "generic_type" => node
            .child_by_field_name("type")
            .and_then(|t| extract_impl_type_name(t, source)),
        "scoped_type_identifier" => node
            .child_by_field_name("name")
            .and_then(|n| extract_impl_type_name(n, source)),
        "reference_type" | "pointer_type" => node
            .child_by_field_name("type")
            .and_then(|t| extract_impl_type_name(t, source)),
        _ => node_text(node, source)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    }
}

fn has_pub_visibility(node: Node<'_>, source: &str) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "visibility_modifier" {
            if let Some(vis) = node_text(child, source) {
                return is_exported_visibility(vis);
            }
        }
    }
    false
}

/// Bare `pub`, `pub(crate)`, `pub(super)`, and `pub(in crate::...)` are visible outside the
/// current module; `pub(self)` and `pub(in self)` are strictly module-private.
fn is_exported_visibility(vis: &str) -> bool {
    let trimmed = vis.trim();
    let Some(rest) = trimmed.strip_prefix("pub") else {
        return false;
    };
    let rest = rest.trim();
    if rest.is_empty() {
        return true;
    }
    if let Some(inner) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        let tokens: Vec<&str> = inner.split_whitespace().collect();
        return !matches!(tokens.as_slice(), ["self"] | ["in", "self"]);
    }
    true
}

fn field_name_text<'a>(node: Node<'_>, field: &str, source: &'a str) -> Option<&'a str> {
    let name_node = node.child_by_field_name(field)?;
    let text = node_text(name_node, source)?.trim();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn extract_use_declaration(
    node: Node<'_>,
    source: &str,
    file_path: &str,
    imports: &mut Vec<ImportEdge>,
) {
    let Some(arg) = node.child_by_field_name("argument") else {
        return;
    };
    let line = node.start_position().row as u32 + 1;
    let mut prefix: Vec<String> = Vec::new();
    collect_use_clause(arg, &mut prefix, source, file_path, line, imports);
}

fn collect_use_clause(
    node: Node<'_>,
    prefix: &mut Vec<String>,
    source: &str,
    file_path: &str,
    line: u32,
    imports: &mut Vec<ImportEdge>,
) {
    match node.kind() {
        "scoped_identifier" | "identifier" | "crate" | "super" | "self" => {
            let mut segs = prefix.clone();
            collect_path_segments(node, source, &mut segs);
            emit_single_path(&segs, file_path, line, imports);
        }
        "use_as_clause" => {
            if let Some(path_node) = node.child_by_field_name("path") {
                let mut segs = prefix.clone();
                collect_path_segments(path_node, source, &mut segs);
                emit_single_path(&segs, file_path, line, imports);
            }
        }
        "use_wildcard" => {
            let mut segs = prefix.clone();
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.is_named() {
                    collect_path_segments(child, source, &mut segs);
                }
            }
            let specifier = if segs.is_empty() {
                "*".to_string()
            } else {
                format!("{}::*", segs.join("::"))
            };
            imports.push(ImportEdge {
                from_file: file_path.to_string(),
                specifier,
                imported_names: Vec::new(),
                resolved_files: Vec::new(),
                line,
            });
        }
        "scoped_use_list" => {
            let saved_len = prefix.len();
            if let Some(path_node) = node.child_by_field_name("path") {
                collect_path_segments(path_node, source, prefix);
            }
            if let Some(list_node) = node.child_by_field_name("list") {
                collect_use_list(list_node, prefix, source, file_path, line, imports);
            }
            prefix.truncate(saved_len);
        }
        "use_list" => {
            collect_use_list(node, prefix, source, file_path, line, imports);
        }
        _ => {}
    }
}

fn collect_use_list(
    list_node: Node<'_>,
    prefix: &mut Vec<String>,
    source: &str,
    file_path: &str,
    line: u32,
    imports: &mut Vec<ImportEdge>,
) {
    let mut direct_names: Vec<String> = Vec::new();
    let mut imports_whole_module = false;

    let mut cursor = list_node.walk();
    for item in list_node.named_children(&mut cursor) {
        match item.kind() {
            "self" => {
                imports_whole_module = true;
            }
            "identifier" => {
                if let Some(name) = node_text(item, source).map(str::trim) {
                    if !name.is_empty() {
                        direct_names.push(name.to_string());
                    }
                }
            }
            "use_as_clause" => {
                if let Some(path_node) = item.child_by_field_name("path") {
                    if path_node.kind() == "self" {
                        imports_whole_module = true;
                    } else if path_node.kind() == "identifier" {
                        if let Some(name) = node_text(path_node, source).map(str::trim) {
                            if !name.is_empty() {
                                direct_names.push(name.to_string());
                            }
                        }
                    } else {
                        collect_use_clause(item, prefix, source, file_path, line, imports);
                    }
                }
            }
            "use_wildcard" if item.named_child_count() == 0 => {
                imports_whole_module = true;
            }
            _ => {
                // Nested path like `sub::Sym` or `sub::{A, B}`: recurse with current prefix.
                collect_use_clause(item, prefix, source, file_path, line, imports);
            }
        }
    }

    if imports_whole_module {
        if !prefix.is_empty() {
            imports.push(ImportEdge {
                from_file: file_path.to_string(),
                specifier: prefix.join("::"),
                imported_names: Vec::new(),
                resolved_files: Vec::new(),
                line,
            });
        }
    } else if !direct_names.is_empty() {
        if prefix.is_empty() {
            for name in direct_names {
                imports.push(ImportEdge {
                    from_file: file_path.to_string(),
                    specifier: name,
                    imported_names: Vec::new(),
                    resolved_files: Vec::new(),
                    line,
                });
            }
        } else {
            imports.push(ImportEdge {
                from_file: file_path.to_string(),
                specifier: prefix.join("::"),
                imported_names: direct_names,
                resolved_files: Vec::new(),
                line,
            });
        }
    }
}

fn emit_single_path(segs: &[String], file_path: &str, line: u32, imports: &mut Vec<ImportEdge>) {
    if segs.is_empty() {
        return;
    }
    let specifier = segs.join("::");
    let imported_names = if segs.len() >= 2 {
        let last = &segs[segs.len() - 1];
        if matches!(last.as_str(), "self" | "super" | "crate" | "*") {
            Vec::new()
        } else {
            vec![last.clone()]
        }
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
}

fn collect_path_segments(node: Node<'_>, source: &str, out: &mut Vec<String>) {
    match node.kind() {
        "scoped_identifier" => {
            if let Some(path) = node.child_by_field_name("path") {
                collect_path_segments(path, source, out);
            }
            if let Some(name) = node.child_by_field_name("name") {
                collect_path_segments(name, source, out);
            }
        }
        "identifier" | "crate" | "super" | "self" => {
            if let Some(text) = node_text(node, source).map(str::trim) {
                if !text.is_empty() {
                    out.push(text.to_string());
                }
            }
        }
        _ => {}
    }
}
