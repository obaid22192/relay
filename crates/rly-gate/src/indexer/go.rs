use rly_core::{ImportEdge, SymbolDef, SymbolKind};
use tree_sitter::Node;

use super::{make_symbol, node_text, unquote_string};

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
            "function_declaration" => {
                extract_function(child, source, file_path, symbols);
            }
            "method_declaration" => {
                extract_method(child, source, file_path, symbols);
            }
            "type_declaration" => {
                extract_type_declaration(child, source, file_path, symbols);
            }
            "const_declaration" => {
                extract_value_specs(
                    child,
                    "const_spec",
                    SymbolKind::Const,
                    source,
                    file_path,
                    symbols,
                );
            }
            "var_declaration" => {
                extract_value_specs(
                    child,
                    "var_spec",
                    SymbolKind::Variable,
                    source,
                    file_path,
                    symbols,
                );
            }
            "import_declaration" => {
                extract_import_declaration(child, source, file_path, imports);
            }
            "ERROR" => {
                visit_top_level(child, source, file_path, symbols, imports);
            }
            _ => {}
        }
    }
}

fn is_go_exported(name: &str) -> bool {
    name.chars().next().is_some_and(char::is_uppercase)
}

fn extract_function(node: Node<'_>, source: &str, file_path: &str, symbols: &mut Vec<SymbolDef>) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let Some(name) = node_text(name_node, source).map(str::trim) else {
        return;
    };
    if name.is_empty() {
        return;
    }
    let Some(text) = node_text(node, source) else {
        return;
    };
    symbols.push(make_symbol(
        name.to_string(),
        SymbolKind::Function,
        file_path,
        node,
        source,
        is_go_exported(name),
        text,
    ));
}

fn extract_method(node: Node<'_>, source: &str, file_path: &str, symbols: &mut Vec<SymbolDef>) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let Some(method_name) = node_text(name_node, source).map(str::trim) else {
        return;
    };
    if method_name.is_empty() {
        return;
    }
    let Some(text) = node_text(node, source) else {
        return;
    };

    let full_name = node
        .child_by_field_name("receiver")
        .and_then(|r| extract_receiver_type(r, source))
        .map(|recv| format!("{recv}.{method_name}"))
        .unwrap_or_else(|| method_name.to_string());

    symbols.push(make_symbol(
        full_name,
        SymbolKind::Method,
        file_path,
        node,
        source,
        is_go_exported(method_name),
        text,
    ));
}

fn extract_receiver_type<'a>(param_list: Node<'_>, source: &'a str) -> Option<&'a str> {
    let mut cursor = param_list.walk();
    for child in param_list.named_children(&mut cursor) {
        if child.kind() == "parameter_declaration" {
            if let Some(ty) = child.child_by_field_name("type") {
                return unwrap_go_type_name(ty, source);
            }
        }
    }
    None
}

fn unwrap_go_type_name<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    match node.kind() {
        "type_identifier" | "identifier" => node_text(node, source).map(str::trim),
        "pointer_type" | "parenthesized_type" => node
            .named_child(0)
            .and_then(|inner| unwrap_go_type_name(inner, source)),
        "generic_type" => node
            .child_by_field_name("type")
            .and_then(|inner| unwrap_go_type_name(inner, source)),
        "qualified_type" => node
            .child_by_field_name("name")
            .and_then(|inner| unwrap_go_type_name(inner, source)),
        _ => node_text(node, source)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    }
}

fn extract_type_declaration(
    node: Node<'_>,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "type_spec" => {
                let Some(name_node) = child.child_by_field_name("name") else {
                    continue;
                };
                let Some(name) = node_text(name_node, source).map(str::trim) else {
                    continue;
                };
                if name.is_empty() {
                    continue;
                }
                let kind = match child.child_by_field_name("type").map(|t| t.kind()) {
                    Some("struct_type") => SymbolKind::Struct,
                    Some("interface_type") => SymbolKind::Interface,
                    _ => SymbolKind::TypeAlias,
                };
                let Some(text) = node_text(child, source) else {
                    continue;
                };
                symbols.push(make_symbol(
                    name.to_string(),
                    kind,
                    file_path,
                    child,
                    source,
                    is_go_exported(name),
                    text,
                ));
            }
            "type_alias" => {
                let Some(name_node) = child.child_by_field_name("name") else {
                    continue;
                };
                let Some(name) = node_text(name_node, source).map(str::trim) else {
                    continue;
                };
                if name.is_empty() {
                    continue;
                }
                let Some(text) = node_text(child, source) else {
                    continue;
                };
                symbols.push(make_symbol(
                    name.to_string(),
                    SymbolKind::TypeAlias,
                    file_path,
                    child,
                    source,
                    is_go_exported(name),
                    text,
                ));
            }
            _ => {}
        }
    }
}

fn extract_value_specs(
    decl_node: Node<'_>,
    spec_kind: &str,
    sym_kind: SymbolKind,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
) {
    let mut cursor = decl_node.walk();
    for child in decl_node.named_children(&mut cursor) {
        if child.kind() == spec_kind {
            emit_spec_names(child, sym_kind, source, file_path, symbols);
        } else if child.kind() == "var_spec_list" || child.kind() == "const_spec_list" {
            let mut inner = child.walk();
            for spec in child.named_children(&mut inner) {
                if spec.kind() == spec_kind {
                    emit_spec_names(spec, sym_kind, source, file_path, symbols);
                }
            }
        }
    }
}

fn emit_spec_names(
    spec_node: Node<'_>,
    sym_kind: SymbolKind,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<SymbolDef>,
) {
    let Some(spec_text) = node_text(spec_node, source) else {
        return;
    };
    let mut cursor = spec_node.walk();
    for name_node in spec_node.children_by_field_name("name", &mut cursor) {
        if name_node.kind() != "identifier" {
            continue;
        }
        let Some(name) = node_text(name_node, source).map(str::trim) else {
            continue;
        };
        if name.is_empty() || name == "_" {
            continue;
        }
        symbols.push(make_symbol(
            name.to_string(),
            sym_kind,
            file_path,
            spec_node,
            source,
            is_go_exported(name),
            spec_text,
        ));
    }
}

fn extract_import_declaration(
    node: Node<'_>,
    source: &str,
    file_path: &str,
    imports: &mut Vec<ImportEdge>,
) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "import_spec" => push_import_spec(child, source, file_path, imports),
            "import_spec_list" => {
                let mut inner = child.walk();
                for spec in child.named_children(&mut inner) {
                    if spec.kind() == "import_spec" {
                        push_import_spec(spec, source, file_path, imports);
                    }
                }
            }
            _ => {}
        }
    }
}

fn push_import_spec(spec: Node<'_>, source: &str, file_path: &str, imports: &mut Vec<ImportEdge>) {
    let Some(path_node) = spec.child_by_field_name("path") else {
        return;
    };
    let Some(raw) = node_text(path_node, source) else {
        return;
    };
    let specifier = unquote_string(raw).to_string();
    if specifier.is_empty() {
        return;
    }
    imports.push(ImportEdge {
        from_file: file_path.to_string(),
        specifier,
        imported_names: Vec::new(),
        resolved_files: Vec::new(),
        line: spec.start_position().row as u32 + 1,
    });
}
