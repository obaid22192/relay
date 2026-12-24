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
            "function_definition" => {
                extract_function(child, child, source, file_path, symbols);
            }
            "class_definition" => {
                extract_class(child, child, source, file_path, symbols);
            }
            "decorated_definition" => {
                if let Some(def) = child.child_by_field_name("definition") {
                    match def.kind() {
                        "function_definition" => {
                            extract_function(def, child, source, file_path, symbols);
                        }
                        "class_definition" => {
                            extract_class(def, child, source, file_path, symbols);
                        }
                        _ => {}
                    }
                }
            }
            "expression_statement" => {
                extract_module_assignment(child, source, file_path, symbols);
            }
            "type_alias_statement" => {
                if let Some(left) = child.child_by_field_name("left") {
                    if let (Some(name), Some(text)) = (
                        extract_type_alias_name(left, source),
                        node_text(child, source),
                    ) {
                        symbols.push(make_symbol(
                            name.to_string(),
                            SymbolKind::TypeAlias,
                            file_path,
                            child,
                            source,
                            is_exported(name),
                            text,
                        ));
                    }
                }
            }
            "import_statement" => {
                extract_import_statement(child, source, file_path, imports);
            }
            "import_from_statement" => {
                extract_import_from_statement(child, source, file_path, imports);
            }
            "ERROR" => {
                visit_top_level(child, source, file_path, symbols, imports);
            }
            _ => {}
        }
    }
}

fn is_exported(name: &str) -> bool {
    !name.starts_with('_')
}

fn extract_function(
    fn_node: Node<'_>,
    outer_node: Node<'_>,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
) {
    let Some(name_node) = fn_node.child_by_field_name("name") else {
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
        SymbolKind::Function,
        file_path,
        outer_node,
        source,
        is_exported(name),
        text,
    ));
}

fn extract_class(
    class_node: Node<'_>,
    outer_node: Node<'_>,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
) {
    let Some(name_node) = class_node.child_by_field_name("name") else {
        return;
    };
    let Some(class_name) = node_text(name_node, source).map(str::trim) else {
        return;
    };
    if class_name.is_empty() {
        return;
    }
    let Some(text) = node_text(outer_node, source) else {
        return;
    };
    let class_exported = is_exported(class_name);
    symbols.push(make_symbol(
        class_name.to_string(),
        SymbolKind::Class,
        file_path,
        outer_node,
        source,
        class_exported,
        text,
    ));

    let Some(body) = class_node.child_by_field_name("body") else {
        return;
    };
    let mut cursor = body.walk();
    for stmt in body.children(&mut cursor) {
        let (fn_node, span_node) = match stmt.kind() {
            "function_definition" => (stmt, stmt),
            "decorated_definition" => {
                let Some(def) = stmt.child_by_field_name("definition") else {
                    continue;
                };
                if def.kind() != "function_definition" {
                    continue;
                }
                (def, stmt)
            }
            _ => continue,
        };
        let Some(m_name_node) = fn_node.child_by_field_name("name") else {
            continue;
        };
        let Some(method_name) = node_text(m_name_node, source).map(str::trim) else {
            continue;
        };
        if method_name.is_empty() {
            continue;
        }
        let Some(m_text) = node_text(span_node, source) else {
            continue;
        };
        symbols.push(make_symbol(
            format!("{class_name}.{method_name}"),
            SymbolKind::Method,
            file_path,
            span_node,
            source,
            class_exported && is_exported(method_name),
            m_text,
        ));
    }
}

fn extract_module_assignment(
    expr_stmt: Node<'_>,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
) {
    let Some(assign) = expr_stmt.named_child(0) else {
        return;
    };
    if assign.kind() != "assignment" {
        return;
    }
    let Some(left) = assign.child_by_field_name("left") else {
        return;
    };
    if left.kind() != "identifier" {
        return;
    }
    let Some(name) = node_text(left, source).map(str::trim) else {
        return;
    };
    if name.is_empty() {
        return;
    }
    let Some(text) = node_text(assign, source) else {
        return;
    };
    symbols.push(make_symbol(
        name.to_string(),
        SymbolKind::Variable,
        file_path,
        assign,
        source,
        is_exported(name),
        text,
    ));
}

fn extract_type_alias_name<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    if node.kind() == "identifier" {
        return node_text(node, source)
            .map(str::trim)
            .filter(|s| !s.is_empty());
    }
    if let Some(first) = node.named_child(0) {
        return extract_type_alias_name(first, source);
    }
    node_text(node, source)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extract_import_statement(
    node: Node<'_>,
    source: &str,
    file_path: &str,
    imports: &mut Vec<ImportEdge>,
) {
    let line = node.start_position().row as u32 + 1;
    let mut cursor = node.walk();
    for item in node.children_by_field_name("name", &mut cursor) {
        let target = match item.kind() {
            "aliased_import" => item.child_by_field_name("name"),
            "dotted_name" => Some(item),
            _ => None,
        };
        if let Some(spec) = target
            .and_then(|t| node_text(t, source))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            imports.push(ImportEdge {
                from_file: file_path.to_string(),
                specifier: spec.to_string(),
                imported_names: Vec::new(),
                resolved_files: Vec::new(),
                line,
            });
        }
    }
}

fn extract_import_from_statement(
    node: Node<'_>,
    source: &str,
    file_path: &str,
    imports: &mut Vec<ImportEdge>,
) {
    let Some(module_node) = node.child_by_field_name("module_name") else {
        return;
    };
    let Some(specifier) = node_text(module_node, source).map(str::trim) else {
        return;
    };
    if specifier.is_empty() {
        return;
    }
    let line = node.start_position().row as u32 + 1;

    let mut is_wildcard = false;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "wildcard_import" {
            is_wildcard = true;
            break;
        }
    }

    let mut imported_names = Vec::new();
    if !is_wildcard {
        let mut name_cursor = node.walk();
        for item in node.children_by_field_name("name", &mut name_cursor) {
            let orig = match item.kind() {
                "aliased_import" => item.child_by_field_name("name"),
                "dotted_name" | "identifier" => Some(item),
                _ => None,
            };
            if let Some(name) = orig
                .and_then(|n| node_text(n, source))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                imported_names.push(name.to_string());
            }
        }
    }

    imports.push(ImportEdge {
        from_file: file_path.to_string(),
        specifier: specifier.to_string(),
        imported_names,
        resolved_files: Vec::new(),
        line,
    });
}
