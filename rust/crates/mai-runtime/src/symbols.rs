//! Native syntax-tree symbol extraction. No source-text pattern matching.
use serde_json::{json, Value};
use std::path::Path;
pub fn read(path: &Path, parser: &str) -> Result<Value, String> {
    if std::fs::metadata(path).map_err(|e| e.to_string())?.len() > 4 * 1024 * 1024 {
        return Err("source exceeds 4 MiB parse limit".into());
    }
    let source = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let language = match parser {
        "python" => tree_sitter_python::LANGUAGE.into(),
        "javascript" => tree_sitter_javascript::LANGUAGE.into(),
        "typescript" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "c" => tree_sitter_c::LANGUAGE.into(),
        "cpp" => tree_sitter_cpp::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        "go" => tree_sitter_go::LANGUAGE.into(),
        "rust" => tree_sitter_rust::LANGUAGE.into(),
        "ruby" => tree_sitter_ruby::LANGUAGE.into(),
        _ => return Err("unsupported explicit parser".into()),
    };
    let mut syntax = tree_sitter::Parser::new();
    syntax.set_language(&language).map_err(|e| e.to_string())?;
    let tree = syntax
        .parse(&source, None)
        .ok_or("parser did not return a tree")?;
    if tree.root_node().has_error() {
        return Err("source contains syntax errors for selected parser".into());
    }
    let mut symbols = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let kind = match node.kind() {
            "function_definition"
            | "function_declaration"
            | "function_item"
            | "generator_function_declaration" => Some("function"),
            "method_definition" | "method_declaration" | "method" | "singleton_method" => {
                Some("method")
            }
            "class_definition" | "class_declaration" | "class_specifier" | "class" => Some("class"),
            "struct_item" | "struct_specifier" => Some("struct"),
            "enum_item" | "enum_declaration" | "enum_specifier" => Some("enum"),
            "trait_item" => Some("trait"),
            "interface_declaration" => Some("interface"),
            "type_alias_declaration" | "type_item" => Some("type"),
            _ => None,
        };
        if let Some(kind) = kind {
            if let Some(name) = node.child_by_field_name("name").or_else(|| {
                node.child_by_field_name("declarator")
                    .and_then(|n| n.child_by_field_name("declarator"))
            }) {
                let name = name
                    .utf8_text(source.as_bytes())
                    .map_err(|e| e.to_string())?;
                if !name.is_empty() {
                    symbols.push(json!({"kind":kind,"name":name,"line":node.start_position().row+1,"column":node.start_position().column+1,"end_line":node.end_position().row+1}));
                    if symbols.len() >= 5000 {
                        return Err(
                            "source contains more than 5000 symbols; narrow the input".into()
                        );
                    }
                }
            }
        }
        let mut cursor = node.walk();
        let children = node.named_children(&mut cursor).collect::<Vec<_>>();
        stack.extend(children.into_iter().rev());
    }
    Ok(json!({"path":path,"parser":parser,"symbols":symbols,"symbol_count":symbols.len()}))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_parsers_read_real_syntax_and_reject_broken_inputs() {
        let dir = tempfile::tempdir().unwrap();
        for (parser, source, name) in [
            (
                "python",
                "class Alpha:\n    def beta(self):\n        return 1\n",
                "Alpha",
            ),
            ("rust", "pub struct Alpha;\nfn beta() {}\n", "Alpha"),
            (
                "javascript",
                "class Alpha { beta() { return 1; } }",
                "Alpha",
            ),
            ("typescript", "interface Alpha { value: number; }", "Alpha"),
            ("go", "package main\nfunc beta() {}\n", "beta"),
            ("ruby", "class Alpha\n def beta\n 1\n end\nend\n", "Alpha"),
            ("java", "class Alpha { void beta() {} }", "Alpha"),
            ("c", "int beta(void) { return 1; }", "beta"),
            ("cpp", "class Alpha {}; int beta() { return 1; }", "beta"),
            ("tsx", "function beta() { return <div />; }", "beta"),
        ] {
            let p = dir.path().join(parser);
            std::fs::write(&p, source).unwrap();
            let v = read(&p, parser).unwrap();
            assert!(
                v["symbols"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s["name"] == name),
                "{parser}: {v}"
            );
        }
        let p = dir.path().join("broken");
        std::fs::write(&p, "def broken(").unwrap();
        assert!(read(&p, "python").is_err());
        assert!(read(&p, "guessed").is_err());
    }
}
