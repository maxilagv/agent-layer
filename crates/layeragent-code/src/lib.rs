#![forbid(unsafe_code)]
//! Bounded syntax index. Results never claim type resolution; use LSP for that.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};

const MAX_FILE: usize = 1_048_576;
const MAX_TOTAL: usize = 64 * 1024 * 1024;
const MAX_FILES: usize = 10000;
#[derive(Clone, Serialize, Deserialize)]
pub struct Symbol {
    pub name: String,
    pub kind: String,
    pub line: usize,
    pub column: usize,
    pub end_line: usize,
    pub signature: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct FileIndex {
    pub sha256: String,
    pub language: String,
    pub parse_errors: bool,
    pub symbols: Vec<Symbol>,
}
#[derive(Default, Serialize, Deserialize)]
pub struct Index {
    pub files: BTreeMap<String, FileIndex>,
    pub skipped: usize,
    pub partial: bool,
    pub parsed: usize,
    pub reused: usize,
}
fn language(extension: &str) -> Option<(&'static str, tree_sitter::Language)> {
    Some(match extension {
        "ts" => (
            "typescript",
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        ),
        "tsx" => ("typescript", tree_sitter_typescript::LANGUAGE_TSX.into()),
        "js" | "jsx" | "mjs" | "cjs" => ("javascript", tree_sitter_javascript::LANGUAGE.into()),
        "py" | "pyi" => ("python", tree_sitter_python::LANGUAGE.into()),
        "rs" => ("rust", tree_sitter_rust::LANGUAGE.into()),
        "java" => ("java", tree_sitter_java::LANGUAGE.into()),
        "cs" => ("csharp", tree_sitter_c_sharp::LANGUAGE.into()),
        _ => return None,
    })
}
fn symbols(node: tree_sitter::Node<'_>, source: &[u8], result: &mut Vec<Symbol>, depth: usize) {
    if depth > 256 || result.len() >= 2000 {
        return;
    }
    let kind = node.kind();
    if matches!(
        kind,
        "function_declaration"
            | "function_definition"
            | "function_item"
            | "method_definition"
            | "method_declaration"
            | "class_declaration"
            | "class_definition"
            | "struct_item"
            | "enum_item"
            | "trait_item"
            | "interface_declaration"
            | "type_alias_declaration"
            | "type_item"
            | "record_declaration"
            | "struct_declaration"
            | "enum_declaration"
            | "property_declaration"
            | "variable_declarator"
            | "import_statement"
            | "import_from_statement"
            | "import_declaration"
            | "use_declaration"
            | "using_directive"
            | "export_statement"
    ) {
        let text = node.utf8_text(source).unwrap_or("");
        let name = node
            .child_by_field_name("name")
            .and_then(|n| n.utf8_text(source).ok())
            .unwrap_or_else(|| text.lines().next().unwrap_or(""));
        let signature = if let Some(body) = node.child_by_field_name("body") {
            std::str::from_utf8(&source[node.start_byte()..body.start_byte()]).unwrap_or("")
        } else {
            text.lines().next().unwrap_or("")
        };
        result.push(Symbol {
            name: name.chars().take(256).collect(),
            kind: kind.into(),
            line: node.start_position().row + 1,
            column: node.start_position().column + 1,
            end_line: node.end_position().row + 1,
            signature: signature.chars().take(2048).collect(),
        });
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        symbols(child, source, result, depth + 1);
    }
}
pub fn scan(root: &Path, previous: Option<Index>) -> Result<Index> {
    let root = root.canonicalize()?;
    let mut old = previous.unwrap_or_default();
    let mut index = Index::default();
    let mut bytes = 0;
    let mut count = 0;
    let mut indexed_bytes = 0;
    let started = std::time::Instant::now();
    for entry in ignore::WalkBuilder::new(&root)
        .follow_links(false)
        .hidden(false)
        .require_git(false)
        .git_global(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            entry.depth() == 0
                || (!layeragent_config::is_secret_path_component(&name)
                    && !matches!(
                        name.as_ref(),
                        ".git"
                            | ".agents"
                            | "target"
                            | "node_modules"
                            | ".venv"
                            | "venv"
                            | "bin"
                            | "obj"
                            | "__pycache__"
                    ))
        })
        .build()
    {
        if started.elapsed().as_secs() >= 20 {
            index.partial = true;
            break;
        }
        let entry = match entry {
            Ok(v) => v,
            Err(_) => {
                index.skipped += 1;
                continue;
            }
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        count += 1;
        if count > MAX_FILES || bytes >= MAX_TOTAL {
            index.partial = true;
            break;
        }
        let extension = entry
            .path()
            .extension()
            .and_then(|v| v.to_str())
            .unwrap_or("");
        let syntax = language(extension);
        let documentation = matches!(
            extension,
            "md" | "mdx" | "rst" | "toml" | "json" | "xml" | "yaml" | "yml"
        );
        if syntax.is_none() && !documentation {
            continue;
        }
        let file = std::fs::File::open(entry.path())?;
        use std::io::Read;
        let mut source = Vec::new();
        file.take((MAX_FILE + 1) as u64).read_to_end(&mut source)?;
        bytes += source.len();
        if source.len() > MAX_FILE || std::str::from_utf8(&source).is_err() {
            index.skipped += 1;
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(&root)?
            .to_string_lossy()
            .replace('\\', "/");
        let hash = hex::encode(Sha256::digest(&source));
        if let Some(prior) = old.files.remove(&relative).filter(|f| f.sha256 == hash) {
            indexed_bytes += serde_json::to_vec(&prior)?.len();
            if indexed_bytes > 4 * 1024 * 1024 {
                index.partial = true;
                break;
            }
            index.files.insert(relative, prior);
            index.reused += 1;
            continue;
        }
        let mut found = vec![];
        let (lang, parse_errors) = if let Some((lang, grammar)) = syntax {
            let mut parser = tree_sitter::Parser::new();
            parser.set_language(&grammar)?;
            let tree = parser.parse(&source, None).context("parse cancelled")?;
            symbols(tree.root_node(), &source, &mut found, 0);
            (lang, tree.root_node().has_error())
        } else {
            ("documentation", false)
        };
        // Include bounded documentation and adjacent API comments as source-linked evidence.
        for (line, text) in std::str::from_utf8(&source)?.lines().enumerate() {
            let t = text.trim();
            if found.len() >= 2000 {
                break;
            }
            if !t.is_empty()
                && (documentation
                    || t.starts_with("//")
                    || t.starts_with('#')
                    || t.starts_with("///")
                    || t.starts_with('*'))
            {
                found.push(Symbol {
                    name: t.chars().take(256).collect(),
                    kind: "documentation".into(),
                    line: line + 1,
                    column: 1,
                    end_line: line + 1,
                    signature: t.chars().take(2048).collect(),
                });
            }
        }
        index.partial |= found.len() >= 2000;
        let record = FileIndex {
            sha256: hash,
            language: lang.into(),
            parse_errors,
            symbols: found,
        };
        indexed_bytes += serde_json::to_vec(&record)?.len();
        if indexed_bytes > 4 * 1024 * 1024 {
            index.partial = true;
            break;
        }
        index.files.insert(relative, record);
        index.parsed += 1;
    }
    index.partial |= index.skipped > 0;
    Ok(index)
}
pub fn query(index: &Index, args: &Value) -> Result<Value> {
    let needle = args["query"].as_str().unwrap_or("").to_lowercase();
    let path = args["path"].as_str();
    let line = args["line"].as_u64();
    let limit = args["limit"].as_u64().unwrap_or(50).min(200) as usize;
    ensure!(limit > 0, "limit must be positive");
    let mut results = vec![];
    let mut truncated = false;
    for (file, record) in &index.files {
        if path.is_some_and(|p| p != file) {
            continue;
        }
        for symbol in &record.symbols {
            if !needle.is_empty()
                && !symbol.name.to_lowercase().contains(&needle)
                && !symbol.signature.to_lowercase().contains(&needle)
            {
                continue;
            }
            if line.is_some_and(|l| l < (symbol.line as u64) || l > (symbol.end_line as u64)) {
                continue;
            }
            if results.len() >= limit {
                truncated = true;
                break;
            }
            results.push(json!({"path":file,"sha256":record.sha256,"language":record.language,"parse_errors":record.parse_errors,"symbol":symbol,"method":"syntax","type_resolution":false}));
        }
    }
    Ok(
        json!({"results":results,"partial":index.partial,"truncated":truncated,"skipped":index.skipped,"parsed":index.parsed,"reused":index.reused,"files":index.files.len()}),
    )
}
/// Called only by the confined helper. The host persists the returned cache.
pub fn helper() -> Result<()> {
    use std::io::Read;
    let mut input = String::new();
    std::io::stdin()
        .take(16 * 1024 * 1024 + 1)
        .read_to_string(&mut input)?;
    ensure!(input.len() <= 16 * 1024 * 1024, "index request too large");
    let args: Value = serde_json::from_str(&input)?;
    let previous = serde_json::from_value(args["previous"].clone()).ok();
    let index = scan(Path::new("."), previous)?;
    let result = query(&index, &args)?;
    println!("{}", json!({"index":index,"result":result}));
    Ok(())
}
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn documentation_and_ignore_rules_are_source_linked() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join(".gitignore"), "generated/\n")?;
        std::fs::create_dir(dir.path().join("generated"))?;
        std::fs::write(dir.path().join("generated/secret.rs"), "fn reserve() {}")?;
        std::fs::write(
            dir.path().join("README.md"),
            "# Private API\nreserve accepts positive quantities only\n",
        )?;
        let index = scan(dir.path(), None)?;
        assert!(!index.files.contains_key("generated/secret.rs"));
        let found = query(&index, &json!({"query":"positive quantities"}))?;
        assert_eq!(found["results"][0]["path"], "README.md");
        assert_eq!(found["results"][0]["symbol"]["line"], 2);
        Ok(())
    }
    #[test]
    fn five_languages_and_incremental_invalidation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for (name, text) in [
            (
                "a.ts",
                "export function reserve(n: number): number { return n; }",
            ),
            ("a.py", "def reserve(n: int) -> int:\n    return n\n"),
            ("a.rs", "pub fn reserve(n: i32) -> i32 { n }"),
            ("A.java", "class A { int reserve(int n) { return n; } }"),
            ("A.cs", "class A { int Reserve(int n) { return n; } }"),
        ] {
            std::fs::write(dir.path().join(name), text)?;
        }
        let first = scan(dir.path(), None)?;
        assert_eq!(first.parsed, 5);
        assert_eq!(
            query(&first, &json!({"query":"reserve"}))?["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["path"].as_str().unwrap())
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            5
        );
        std::fs::remove_file(dir.path().join("a.py"))?;
        std::fs::write(dir.path().join("a.ts"), "function changed() {}")?;
        let second = scan(dir.path(), Some(first))?;
        assert_eq!(second.files.len(), 4);
        assert_eq!(second.parsed, 1);
        assert_eq!(second.reused, 3);
        Ok(())
    }
}
