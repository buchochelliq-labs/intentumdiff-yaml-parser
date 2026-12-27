//! YAML parser plugin - full-parse mode.
//!
//! Handles `.yaml` and `.yml` files.
//! Parses source with tree-sitter-yaml directly.
//!
//! Block-sequence identity heuristic: when a block sequence item contains a
//! mapping that has a "name", "id", or "key" key, that value is used as the
//! node label instead of the positional index.

use intentumdiff_plugin_sdk::{
    cst::CstNode,
    hash::structural_hash_with_memo,
    tree::{SemanticNode, SemanticNodeBuilder},
};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}
struct YamlParser;

const TRIVIA: &[&str] = &["comment"];

const SEMANTIC_TYPES: &[&str] = &[
    // Root
    "stream",
    "document",
    // Block structure
    "block_mapping",
    "block_mapping_pair",
    "block_sequence",
    "block_sequence_item",
    "block_node",
    // Flow structure
    "flow_mapping",
    "flow_pair",
    "flow_sequence",
    "flow_sequence_item",
    "flow_node",
    // Scalars
    "plain_scalar",
    "double_quote_scalar",
    "single_quote_scalar",
    "block_scalar",
    "boolean_scalar",
    "null_scalar",
    "integer_scalar",
    "float_scalar",
    // Anchors / aliases
    "alias",
    "anchor",
];

/// Scalars kept as one leaf whose text is the scalar's value (see `quoted_value` and
/// `block_scalar_text`).
const WHOLE_TEXT_SCALARS: &[&str] = &["double_quote_scalar", "single_quote_scalar", "block_scalar"];

/// Nodes that hold other nodes. An empty one has no text of its own: what lies between its
/// markers is layout and comments.
const CONTAINERS: &[&str] = &["stream", "document", "block_node", "flow_mapping", "flow_sequence"];

/// A block scalar as its style and indicators (`|2-`), then its lines without the indentation
/// that YAML takes off. A comment or spaces after the indicators are not part of the value
/// (YAML 1.2, 8.1.1), and a comment there must not hide the lines below it (core issue #401).
///
/// With an explicit indentation number, how much YAML takes off depends on the parent, so the
/// lines are kept as written.
fn block_scalar_text(raw: &str) -> String {
    let (header, body) = raw.split_once('\n').unwrap_or((raw, ""));
    let header = header.split_whitespace().next().unwrap_or("");
    let mut lines: Vec<&str> = body.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect();
    let content = lines.iter().any(|line| !line.trim_start_matches(' ').is_empty());
    let indent = if header.contains(|c: char| c.is_ascii_digit()) {
        0
    } else {
        let first = lines.iter().find(|line| !line.trim_start_matches(' ').is_empty());
        first.map_or(0, |line| line.len() - line.trim_start_matches(' ').len())
    };
    // Without `+`, YAML drops the blank lines at the end.
    while !header.contains('+')
        && lines.last().is_some_and(|line| line.trim_start_matches(' ').is_empty() && (!content || line.len() <= indent))
    {
        lines.pop();
    }
    let mut out = header.to_owned();
    for line in lines {
        out.push('\n');
        let spaces = line.len() - line.trim_start_matches(' ').len();
        out.push_str(&line[spaces.min(indent)..]);
    }
    out
}

/// A plain scalar's value: line breaks fold as in a quoted scalar (YAML 1.2, 7.3.3).
fn plain_value(raw: &str) -> String {
    if !raw.contains('\n') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut breaks = 0;
    // Only spaces and tabs are layout. A no-break space at a line's end is part of the value.
    for (index, line) in raw.lines().map(|line| line.trim_matches([' ', '\t'])).enumerate() {
        if index > 0 {
            breaks += 1;
        }
        if line.is_empty() {
            continue;
        }
        match breaks {
            0 => {}
            1 => out.push(' '),
            _ => out.extend(std::iter::repeat_n('\n', breaks - 1)),
        }
        breaks = 0;
        out.push_str(line);
    }
    out
}

/// The value of a quoted scalar per YAML 1.2 (7.3.1, 7.3.2, 6.5), re-wrapped in its quote
/// character so `strip_quotes` yields exactly the value.
///
/// Spellings of one value compare equal: escapes are decoded (`"\t"` is a tab) and line
/// breaks are folded (a single break between non-blank lines is a space, each further blank
/// line a newline, whitespace around a break is dropped, and an escaped break joins the lines).
/// `"1 trailing\t\n    tab"` and `"1 trailing\t tab"` are both `1 trailing<TAB> tab`.
fn quoted_value(raw: &str) -> String {
    let quote = raw.chars().next().unwrap_or('"');
    let double = quote == '"';
    let inner = raw
        .strip_prefix(quote)
        .and_then(|rest| rest.strip_suffix(quote))
        .unwrap_or(raw);
    let mut out = String::with_capacity(inner.len() + 2);
    out.push(quote);
    let mut pending_space = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => pending_space.push(c),
            '\r' | '\n' => {
                // Trailing whitespace before a break is not content.
                pending_space.clear();
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                let mut breaks = 1;
                loop {
                    while matches!(chars.peek(), Some(' ' | '\t')) {
                        chars.next();
                    }
                    match chars.peek() {
                        Some('\r') | Some('\n') => {
                            let b = chars.next();
                            if b == Some('\r') && chars.peek() == Some(&'\n') {
                                chars.next();
                            }
                            breaks += 1;
                        }
                        _ => break,
                    }
                }
                if breaks == 1 {
                    out.push(' ');
                } else {
                    out.extend(std::iter::repeat_n('\n', breaks - 1));
                }
            }
            '\'' if !double && chars.peek() == Some(&'\'') => {
                chars.next();
                out.push_str(&pending_space);
                pending_space.clear();
                out.push('\'');
            }
            '\\' if double => {
                out.push_str(&pending_space);
                pending_space.clear();
                decode_escape(&mut chars, &mut out);
            }
            _ => {
                out.push_str(&pending_space);
                pending_space.clear();
                out.push(c);
            }
        }
    }
    out.push_str(&pending_space);
    out.push(quote);
    out
}

/// Decode one double-quoted escape after its backslash. An escaped line break joins the lines
/// (dropping the next line's indentation); an unknown or malformed escape is kept as written.
fn decode_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut String) {
    let Some(c) = chars.next() else {
        out.push('\\');
        return;
    };
    let simple = match c {
        '0' => Some('\0'),
        'a' => Some('\u{7}'),
        'b' => Some('\u{8}'),
        't' | '\t' => Some('\t'),
        'n' => Some('\n'),
        'v' => Some('\u{b}'),
        'f' => Some('\u{c}'),
        'r' => Some('\r'),
        'e' => Some('\u{1b}'),
        ' ' => Some(' '),
        '"' => Some('"'),
        '/' => Some('/'),
        '\\' => Some('\\'),
        'N' => Some('\u{85}'),
        '_' => Some('\u{a0}'),
        'L' => Some('\u{2028}'),
        'P' => Some('\u{2029}'),
        _ => None,
    };
    if let Some(decoded) = simple {
        out.push(decoded);
        return;
    }
    let digits = match c {
        'x' => 2,
        'u' => 4,
        'U' => 8,
        '\r' | '\n' => {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            while matches!(chars.peek(), Some(' ' | '\t')) {
                chars.next();
            }
            return;
        }
        _ => {
            out.push('\\');
            out.push(c);
            return;
        }
    };
    let hex: String = (0..digits)
        .map_while(|_| chars.next_if(char::is_ascii_hexdigit))
        .collect();
    match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
        Some(decoded) if hex.len() == digits => out.push(decoded),
        _ => {
            out.push('\\');
            out.push(c);
            out.push_str(&hex);
        }
    }
}

fn is_semantic(node_type: &str) -> bool {
    SEMANTIC_TYPES.contains(&node_type)
}

/// Get the text of a scalar-like node (leaf) or its first leaf child.
fn scalar_text(node: &CstNode) -> &str {
    if node.is_leaf() {
        return node.text_or_empty();
    }
    for child in &node.children {
        if child.is_leaf() {
            return child.text_or_empty();
        }
    }
    ""
}

/// Try to find an identity label from a block_mapping inside a block_sequence_item.
/// Looks for a block_mapping_pair whose key is "name", "id", or "key".
fn identity_label_from_mapping(node: &CstNode) -> Option<String> {
    const ID_KEYS: &[&str] = &["name", "id", "key"];
    // Descend into block_node → block_mapping
    let mapping = find_first_child_of_type(node, "block_mapping")
        .or_else(|| find_first_child_of_type(node, "flow_mapping"))?;
    for pair in &mapping.children {
        if pair.node_type == "block_mapping_pair" || pair.node_type == "flow_pair" {
            if let Some(key_text) = pair_key_text(pair) {
                if ID_KEYS.contains(&key_text.as_str()) {
                    if let Some(val) = pair_value_text(pair) {
                        return Some(val);
                    }
                }
            }
        }
    }
    None
}

fn find_first_child_of_type<'a>(node: &'a CstNode, node_type: &str) -> Option<&'a CstNode> {
    for child in &node.children {
        if child.node_type == node_type {
            return Some(child);
        }
        if let Some(found) = find_first_child_of_type(child, node_type) {
            return Some(found);
        }
    }
    None
}

/// Extract the plain-text key from a block_mapping_pair or flow_pair.
fn pair_key_text(pair: &CstNode) -> Option<String> {
    // tree-sitter-yaml: block_mapping_pair has a "key" child (named or just first child)
    for child in &pair.children {
        if child.node_type == "key"
            || child.node_type == "plain_scalar"
            || child.node_type == "double_quote_scalar"
            || child.node_type == "single_quote_scalar"
        {
            let t = scalar_text(child);
            if !t.is_empty() {
                return Some(strip_quotes(t).to_string());
            }
        }
    }
    // Fallback: first child
    pair.children.first().map(|c| scalar_text(c).to_string())
}

/// Extract the plain-text value from a block_mapping_pair or flow_pair.
fn pair_value_text(pair: &CstNode) -> Option<String> {
    // In tree-sitter-yaml, block_mapping_pair children: key, ":", value
    // The value may be the 2nd or 3rd named child depending on grammar version.
    let mut found_key = false;
    for child in &pair.children {
        if !found_key {
            found_key = true;
            continue;
        }
        let t = scalar_text(child);
        if !t.is_empty() && t != ":" {
            return Some(strip_quotes(t).to_string());
        }
    }
    None
}

fn strip_quotes(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn label_for(node: &CstNode) -> String {
    if node.is_leaf() {
        return strip_quotes(node.text_or_empty()).to_string();
    }
    match node.node_type.as_str() {
        "block_mapping_pair" | "flow_pair" => {
            if let Some(key) = pair_key_text(node) {
                return key;
            }
        }
        "block_sequence_item" => {
            if let Some(identity) = identity_label_from_mapping(node) {
                return identity;
            }
        }
        "document" => {
            return "document".to_string();
        }
        _ => {}
    }
    // Default: first scalar child text
    let t = scalar_text(node);
    if !t.is_empty() {
        return strip_quotes(t).to_string();
    }
    node.node_type.clone()
}

fn convert(
    node: &CstNode,
    id_prefix: &str,
    seq_index: Option<usize>,
    memo: &mut std::collections::HashMap<usize, String>,
) -> Option<SemanticNode> {
    if TRIVIA.contains(&node.node_type.as_str()) {
        return None;
    }

    if !is_semantic(&node.node_type) {
        return None;
    }

    let children: Vec<SemanticNode> = node
        .children
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let idx = if node.node_type == "block_sequence" || node.node_type == "flow_sequence" {
                Some(i)
            } else {
                None
            };
            convert(c, &format!("{}.{}", id_prefix, i), idx, memo)
        })
        .collect();

    let hash = structural_hash_with_memo(node, memo);

    let label = if node.node_type == "block_sequence_item" {
        // Try identity heuristic; fall back to positional index
        identity_label_from_mapping(node).unwrap_or_else(|| {
            seq_index
                .map(|i| format!("[{}]", i))
                .unwrap_or_else(|| label_for(node))
        })
    } else {
        label_for(node)
    };

    let builder = SemanticNodeBuilder::new(
        id_prefix,
        &node.node_type,
        label,
        node.start_line,
        node.start_col,
        node.end_line,
        node.end_col,
        hash,
    )
    .children(children);

    Some(builder.build())
}

/// Convert a tree-sitter node into the SDK CST, dropping trivia (comments).
///
/// Comments are insignificant in YAML, so they must not reach the CST at all:
/// a retained comment leaf would otherwise become the first-leaf label of its
/// container (e.g. a leading `# ...` relabelling the `stream` root) and would
/// feed the structural hash, turning a comment-only edit into a semantic
/// change. A node whose only named children were comments is an empty
/// container, not a leaf, so its (comment-bearing) source text is not kept.
fn node_to_cst(node: tree_sitter::Node<'_>, source: &[u8]) -> CstNode {
    // A quoted scalar is one value. Its only named children are escape
    // sequences, which would otherwise make it a container whose first leaf
    // (the escape alone) labels it and whose text never reaches the hash (#8).
    let named: Vec<tree_sitter::Node<'_>> = if WHOLE_TEXT_SCALARS.contains(&node.kind()) {
        Vec::new()
    } else {
        (0..node.named_child_count())
            .filter_map(|i| node.named_child(i))
            .collect()
    };
    let had_named_children = !named.is_empty();
    let children: Vec<CstNode> = named
        .into_iter()
        .filter(|child| !TRIVIA.contains(&child.kind()))
        .map(|child| node_to_cst(child, source))
        .collect();

    let raw = || node.utf8_text(source).unwrap_or("");
    let text = match node.kind() {
        "block_scalar" => Some(block_scalar_text(raw())),
        kind if WHOLE_TEXT_SCALARS.contains(&kind) => Some(quoted_value(raw())),
        _ if had_named_children => None,
        kind if CONTAINERS.contains(&kind) => Some(String::new()),
        "string_scalar" | "plain_scalar" => Some(plain_value(raw())),
        _ => Some(raw().to_owned()),
    };

    CstNode {
        node_type: node.kind().to_string(),
        named: node.is_named(),
        text,
        start_line: node.start_position().row as u32,
        start_col: node.start_position().column as u32,
        end_line: node.end_position().row as u32,
        end_col: node.end_position().column as u32,
        children,
    }
}

/// Deepest tree-sitter tree the recursive CST conversion will walk. Some inputs nest one
/// level per character or line (`[[[[`, `((((`), and a few thousand levels overflow the
/// stack, which in the Wasm sandbox is a trap rather than an error. Real files nest far less.
const MAX_TREE_DEPTH: usize = 256;

/// Deepest JSON nesting the host reads back from a plugin (serde_json's default recursion
/// limit). A deeper tree is reported as an error envelope instead of output the host rejects.
const MAX_OUTPUT_JSON_DEPTH: usize = 128;

fn error_envelope(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Depth of the tree-sitter tree, measured without recursion.
fn tree_depth(root: tree_sitter::Node<'_>) -> usize {
    let mut cursor = root.walk();
    let (mut depth, mut max) = (1usize, 1usize);
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            max = max.max(depth);
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return max;
            }
            depth -= 1;
        }
    }
}

/// Nesting depth of serialised JSON (strings skipped).
fn json_depth(text: &str) -> usize {
    let (mut depth, mut max, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    max = max.max(depth);
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    max
}

fn bounded_output(json: String) -> String {
    let depth = json_depth(&json);
    if depth > MAX_OUTPUT_JSON_DEPTH {
        return error_envelope(&format!(
            "YAML semantic tree nests {depth} JSON levels deep (limit {MAX_OUTPUT_JSON_DEPTH})"
        ));
    }
    json
}

/// Where recovery first skipped or invented text. A tree with text missing from it must not look
/// like a full reading, so the file is reported as a parse failure.
fn first_syntax_error(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Point> {
    if node.is_error() || node.is_missing() {
        return Some(node.start_position());
    }
    if !node.has_error() {
        return None;
    }
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    children.into_iter().find_map(first_syntax_error)
}

fn parse_source(source: &str) -> Result<CstNode, String> {
    let mut parser = tree_sitter::Parser::new();
    let lang = tree_sitter_yaml::LANGUAGE.into();
    parser
        .set_language(&lang)
        .map_err(|_| "Failed to load YAML grammar".to_string())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "Parse failed".to_string())?;
    let depth = tree_depth(tree.root_node());
    if depth > MAX_TREE_DEPTH {
        return Err(format!("YAML syntax tree nests {depth} levels deep (limit {MAX_TREE_DEPTH})"));
    }
    if let Some(at) = first_syntax_error(tree.root_node()) {
        return Err(format!("Invalid YAML near line {}", at.row + 1));
    }
    Ok(node_to_cst(tree.root_node(), source.as_bytes()))
}

fn process_impl(source: &str) -> String {
    let root: CstNode = match parse_source(source) {
        Ok(n) => n,
        Err(e) => return error_envelope(&e),
    };
    let mut memo: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    let sem = match convert(&root, "0", None, &mut memo) {
        Some(n) => n,
        None => return r#"{"error":"Empty semantic tree"}"#.to_string(),
    };
    match serde_json::to_string(&sem) {
        Ok(s) => bounded_output(s),
        Err(e) => format!(r#"{{"error":"Serialisation error: {}"}}"#, e),
    }
}

impl Guest for YamlParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }
    fn grammar_id() -> String {
        "yaml".to_string()
    }
    fn detect_language(filename: String, _content: String) -> String {
        let lower = filename.to_lowercase();
        if lower.ends_with(".yaml") || lower.ends_with(".yml") {
            return "yaml".to_string();
        }
        String::new()
    }
    fn preprocess_source(source: String) -> String {
        source
    }
    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: "name: my-app\nversion: \"1.0\"\nserver:\n  host: localhost\n  port: 8080\n".to_string(),
            new: "name: my-app\nversion: \"2.0\"\nserver:\n  host: 0.0.0.0\n  port: 8080\n  timeout: 30s\ndatabase:\n  host: db.example.com\n  port: 5432\n  name: mydb\n".to_string(),
        }
    }
    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }
    fn trivia_node_types() -> Vec<String> {
        TRIVIA.iter().map(|s| s.to_string()).collect()
    }
    fn language_ids() -> Vec<String> {
        vec!["yaml".to_string()]
    }
    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        0
    }
}

export!(YamlParser);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        YamlParser::process(source.to_string(), "yaml".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        YamlParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("data.yaml", "", "yaml"),
            ("example.yml", "", "yaml"),
            ("example.yaml", "", "yaml"),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "yaml",
        language_ids: ["yaml"],
        samples: [
            &YamlParser::example("yaml".to_string()).old,
            &YamlParser::example("yaml".to_string()).new,
        ],
        exported_grammar_id: YamlParser::grammar_id,
        exported_language_ids: YamlParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    #[test]
    fn grammar_id_nonempty() {
        assert!(!YamlParser::grammar_id().is_empty());
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        let gid = YamlParser::grammar_id();
        let ids = YamlParser::language_ids();
        assert!(
            ids.contains(&gid),
            "language_ids {:?} must contain {:?}",
            ids,
            gid
        );
    }

    #[test]
    fn detect_language_yaml() {
        assert_eq!(
            YamlParser::detect_language("config.yaml".to_string(), "".to_string()),
            "yaml"
        );
    }

    #[test]
    fn detect_language_yml() {
        assert_eq!(
            YamlParser::detect_language("pipeline.yml".to_string(), "".to_string()),
            "yaml"
        );
    }

    #[test]
    fn detect_language_unknown() {
        let r = YamlParser::detect_language("main.py".to_string(), "".to_string());
        assert_eq!(r.as_str(), "");
    }

    #[test]
    fn strip_quotes_double() {
        assert_eq!(strip_quotes(r#""hello""#), "hello");
    }

    #[test]
    fn strip_quotes_single() {
        assert_eq!(strip_quotes("'world'"), "world");
    }

    #[test]
    fn strip_quotes_unquoted() {
        assert_eq!(strip_quotes("plain"), "plain");
    }

    #[test]
    fn process_impl_empty_returns_valid_json() {
        let out = process_impl("");
        t::assert_valid_json(&out, "process(empty)");
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        let out = process_impl("   \n  ");
        t::assert_valid_json(&out, "process(whitespace)");
    }

    fn root_hash(source: &str) -> String {
        let tree: serde_json::Value = serde_json::from_str(&process_impl(source)).unwrap();
        assert!(tree.get("error").is_none(), "{tree}");
        tree["structural_hash"].as_str().unwrap().to_string()
    }

    /// The label of the scalar node at the end of `value` in `source`.
    fn value_scalar(source: &str) -> (String, String) {
        let tree: serde_json::Value = serde_json::from_str(&process_impl(source)).unwrap();
        assert!(tree.get("error").is_none(), "{tree}");
        fn last_scalar(node: &serde_json::Value) -> Option<&serde_json::Value> {
            let kids = node["children"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            kids.iter().rev().find_map(last_scalar).or_else(|| {
                node["node_type"]
                    .as_str()
                    .filter(|t| t.ends_with("quote_scalar"))
                    .map(|_| node)
            })
        }
        let scalar = last_scalar(&tree).expect("a quoted scalar");
        (
            scalar["label"].as_str().unwrap().to_string(),
            tree["structural_hash"].as_str().unwrap().to_string(),
        )
    }

    #[test]
    fn quoted_scalars_with_escapes_keep_their_whole_text() {
        // #8: the escape used to become the whole label, so the text around it was lost.
        // The label is the scalar's decoded value.
        for (source, label) in [
            ("k: \"a\\nb\"\n", "a\nb"),
            ("k: \"a\\/b\"\n", "a/b"),
            ("k: \"\\tlead and trail\\t\"\n", "\tlead and trail\t"),
            ("k: \"\\x41\\u00e9\\U0001F980\"\n", "A\u{e9}\u{1f980}"),
            ("k: \"say \\\"hi\\\"\"\n", "say \"hi\""),
            ("k: 'it''s'\n", "it's"),
        ] {
            assert_eq!(value_scalar(source).0, label, "{source:?}");
        }
        let (_, old) = value_scalar("k: \"a\\nb\"\n");
        let (_, new) = value_scalar("k: \"c\\nd\"\n");
        assert_ne!(old, new, "an edit around an escape must change the hash");
        let (_, same) = value_scalar("k: \"a\\nb\"\n");
        assert_eq!(old, same);
        let (_, old) = value_scalar("k: 'it''s'\n");
        let (_, new) = value_scalar("k: 'it''z'\n");
        assert_ne!(old, new);
    }

    #[test]
    fn spellings_of_one_quoted_value_are_equal() {
        // YAML Test Suite DE56: a re-emission folds the line break and drops the literal
        // whitespace around it; the escaped tab stays. Both sides are one value.
        for (spelled, canonical, value) in [
            (
                "\"1 trailing\\t\n    tab\"\n",
                "\"1 trailing\\t tab\"\n",
                "1 trailing\t tab",
            ),
            (
                "\"2 trailing\\t  \n    tab\"\n",
                "\"2 trailing\\t tab\"\n",
                "2 trailing\t tab",
            ),
            ("k: \"a\n\n  b\"\n", "k: \"a\\nb\"\n", "a\nb"),
            ("k: \"a\\\n   b\"\n", "k: \"ab\"\n", "ab"),
            ("k: 'a\n  b'\n", "k: 'a b'\n", "a b"),
            ("k: \"\\x41\"\n", "k: \"A\"\n", "A"),
        ] {
            let (label, hash) = value_scalar(spelled);
            assert_eq!(label, value, "{spelled:?}");
            assert_eq!(
                (label, hash),
                value_scalar(canonical),
                "{spelled:?} vs {canonical:?}"
            );
        }
        // Quote style is still a different scalar node, and a real edit still differs.
        assert_ne!(
            value_scalar("k: \"a b\"\n").1,
            value_scalar("k: \"a  b\"\n").1
        );
        assert_ne!(
            value_scalar("k: \"a\\tb\"\n").1,
            value_scalar("k: \"a b\"\n").1
        );
    }

    #[test]
    fn malformed_escapes_are_kept_as_written() {
        // The grammar rejects most of these before they reach a scalar; the decoder must
        // still never drop or invent text if one does.
        for (raw, value) in [
            ("\"a\\qb\"", "\"a\\qb\""),
            ("\"\\x4\"", "\"\\x4\""),
            ("\"\\uD800\"", "\"\\uD800\""),
            ("\"end\\\"", "\"end\\\""),
        ] {
            assert_eq!(quoted_value(raw), value, "{raw:?}");
        }
    }

    #[test]
    fn long_scalar_suffix_changes_root_hash() {
        for length in [4095, 4096, 4097, 4200, 16384] {
            for prefix in ["a".repeat(length), "é🦀".repeat(length)] {
                for quote in ["", "\"", "'"] {
                    let old = format!("value: {quote}{prefix}x{quote}\n");
                    let new = format!("value: {quote}{prefix}y{quote}\n");
                    assert_ne!(root_hash(&old), root_hash(&new), "prefix length {length}");
                    assert_eq!(process_impl(&old), process_impl(&old));
                }
            }
        }
    }

    #[test]
    fn long_scalar_leaf_keeps_complete_utf8_source() {
        let payload = format!("{}suffix", "é🦀".repeat(4200));
        for quote in ["", "\"", "'"] {
            let source = format!("value: {quote}{payload}{quote}\n");
            let root = parse_source(&source).unwrap();
            fn find<'a>(node: &'a CstNode, payload: &str) -> Option<&'a CstNode> {
                if node
                    .text
                    .as_deref()
                    .is_some_and(|text| text.contains(payload))
                {
                    return Some(node);
                }
                node.children.iter().find_map(|child| find(child, payload))
            }
            let leaf = find(&root, &payload).expect("complete scalar leaf");
            let text = leaf.text_or_empty();
            assert_eq!(leaf.end_col - leaf.start_col, text.len() as u32);
            assert_eq!(
                &source[leaf.start_col as usize..leaf.end_col as usize],
                text
            );
        }
    }

    #[test]
    fn unchanged_long_scalar_keeps_hash_across_spacing() {
        let payload = "é🦀".repeat(4200);
        let compact = format!("value: \"{payload}\"\n");
        let spaced = format!("value:   \"{payload}\"\n\n");
        assert_eq!(root_hash(&compact), root_hash(&spaced));
    }

    /// Project a tree onto its position-independent semantic content
    /// (type, label, structural hash, children).
    fn semantic_projection(value: &serde_json::Value) -> serde_json::Value {
        let children = value["children"]
            .as_array()
            .map(|c| c.iter().map(semantic_projection).collect::<Vec<_>>())
            .unwrap_or_default();
        serde_json::json!({
            "type": value["node_type"],
            "label": value["label"],
            "hash": value["structural_hash"],
            "children": children,
        })
    }

    fn projection(source: &str) -> serde_json::Value {
        let tree: serde_json::Value = serde_json::from_str(&process_impl(source)).unwrap();
        assert!(tree.get("error").is_none(), "{tree}");
        semantic_projection(&tree)
    }

    fn labels(value: &serde_json::Value, out: &mut Vec<String>) {
        out.push(value["label"].as_str().unwrap_or_default().to_string());
        for child in value["children"].as_array().into_iter().flatten() {
            labels(child, out);
        }
    }

    // buchochelliq-labs/intentumdiff-yaml-parser#5: data_config.yaml.safe_preservation
    // and data_config.yaml.external_safe_preservation (exact assessment sources).
    #[test]
    fn leading_comment_does_not_change_semantic_tree() {
        let pairs = [
            (
                "name: my-app\nversion: \"2.0\"\nserver:\n  host: 0.0.0.0\n  port: 8080\n  timeout: 30s\ndatabase:\n  host: db.example.com\n  port: 5432\n  name: mydb\n",
                "# ordinary assessment comment\nname: my-app\nversion: \"2.0\"\nserver:\n  host: 0.0.0.0\n  port: 8080\n  timeout: 30s\ndatabase:\n  host: db.example.com\n  port: 5432\n  name: mydb\n",
            ),
            (
                "- foo: bar\n- - baz\n  - baz\n",
                "# ordinary source-derived control\n- foo: bar\n- - baz\n  - baz\n",
            ),
        ];
        for (old, new) in pairs {
            let (old_tree, new_tree) = (projection(old), projection(new));
            assert_eq!(old_tree, new_tree, "comment changed semantic tree");
            assert_eq!(new_tree["label"], "stream");
            assert_eq!(root_hash(old), root_hash(new));
        }
    }

    #[test]
    fn comments_never_become_labels_or_hash_input() {
        let base = "a: 1\nb:\n  - x\n  - y\nc: {d: 2}\n";
        let commented = "# lead\na: 1 # trailing\n# between\nb:\n  # in seq\n  - x\n  - y # t\nc: {d: 2} # flow\n# end\n";
        assert_eq!(projection(base), projection(commented));
        let mut all = Vec::new();
        labels(&projection(commented), &mut all);
        assert!(all.iter().all(|l| !l.contains('#')), "{all:?}");
    }

    #[test]
    fn hash_inside_scalars_is_preserved() {
        // `#` inside quoted / non-comment positions is content, not a comment.
        for (old, new) in [
            ("v: \"a # b\"\n", "v: \"a # c\"\n"),
            ("v: 'a # b'\n", "v: 'a # c'\n"),
            ("v: a#b\n", "v: a#c\n"),
            ("v: |\n  # b\n", "v: |\n  # c\n"),
        ] {
            assert_ne!(root_hash(old), root_hash(new), "{old:?} vs {new:?}");
        }
    }

    #[test]
    fn comment_only_document_matches_empty_document() {
        assert_eq!(projection(""), projection("# only a comment\n"));
    }
}

#[cfg(test)]
mod depth_limit_tests {
    use super::*;

    fn error_of(out: &str) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(out).expect("valid JSON");
        v.get("error").and_then(|e| e.as_str()).map(str::to_string)
    }

    #[test]
    fn deeply_nested_input_is_an_error_not_a_stack_overflow() {
        for input in ["[".repeat(5_000), "(".repeat(5_000), "{".repeat(5_000), "- ".repeat(5_000), "x\n".repeat(5_000)] {
            let out = process_impl(&input);
            serde_json::from_str::<serde_json::Value>(&out).expect("valid JSON");
        }
        let balanced = format!("{}{}", "[".repeat(5_000), "]".repeat(5_000));
        let message = error_of(&process_impl(&balanced)).expect("error envelope");
        assert!(message.contains("nests"), "{message}");
    }

    #[test]
    fn output_the_host_cannot_read_is_an_error_envelope() {
        let input = format!("{}{}", "[{".repeat(128), "}]".repeat(128));
        let out = process_impl(&input);
        assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "depth {}", json_depth(&out));
    }

    #[test]
    fn json_depth_skips_strings() {
        assert_eq!(json_depth(r#"{"a":["[[[{"]}"#), 2);
        assert_eq!(json_depth(r#"{"a":"\"[["}"#), 1);
    }

    /// core#383: a tree with text missing from it must not look like a full reading.
    #[test]
    fn input_with_skipped_text_reaches_the_host_as_a_parse_error() {
        let reads = |source: &str| {
            let output: serde_json::Value = serde_json::from_str(&process_impl(source)).unwrap();
            output.get("error").is_none()
        };
        for invalid in ["this\n is\n  invalid: x\n", "a: [1\nb: 2\n", "a: 1\n b: 2\n", "a: 1\n\tb: 2\n"] {
            assert!(!reads(invalid), "{invalid:?}");
        }
        for valid in ["a: 1\nb: [2, 3]\n", "# note\na: |\n  text\n", "a: {{ x }}\n", "- a\n- b: 'c'\n"] {
            assert!(reads(valid), "{valid:?}");
        }
    }
}

#[cfg(test)]
mod scalar_text_tests {
    use super::*;
    use crate::exports::intentdiff::plugin::parser::Guest;

    fn root_hash(source: &str) -> String {
        let tree: serde_json::Value =
            serde_json::from_str(&YamlParser::process(source.into(), "yaml".into(), String::new())).unwrap();
        assert!(tree.get("error").is_none(), "{source}: {tree}");
        tree["structural_hash"].as_str().unwrap().to_owned()
    }

    #[test]
    fn layout_and_comments_around_a_value_do_not_change_the_hash() {
        for (old, new) in [
            ("run: |\n  make clean\n", "run: |  \n  make clean\n"),
            ("run: |\n  make clean\n", "run: | # note\n  make clean\n"),
            ("run: >-\n  a\n\n  b\n", "run: >- # note\n    a\n\n    b\n"),
            ("run: |\n  a\n    b\n", "run: |\n      a\n        b\n"),
            ("run: |\n  a\n", "run: |\r\n  a\r\n"),
            ("a: >\n \n  \nb: 1\n", "a: >\nb: 1\n"),
            ("a: |\n  x\n\nb: 1\n", "a: |\n  x\nb: 1\n"),
            ("a: b\n  c\n", "a: b c\n"),
            ("a: b  \n  c\n", "a: b\n     c\n"),
            ("a: {}\n", "a: { }\n"),
            ("a: []\n", "a: [ ]\n"),
            ("---\n...\n", "---\n\n# note\n...\n"),
        ] {
            assert_eq!(root_hash(old), root_hash(new), "{old:?} {new:?}");
        }
    }

    #[test]
    fn a_changed_value_changes_the_hash() {
        for (old, new) in [
            // A comment after the marker must not hide the text (core issue #401).
            ("run: | # note\n  make clean\n", "run: | # note\n  make all\n"),
            ("run: |\n  a # b\n", "run: |\n  a # c\n"),
            ("run: |\n  a\n  b\n", "run: |\n  a\n    b\n"),
            ("run: |\n  a\n  b\n", "run: |\n  a\n\n  b\n"),
            ("run: |\n  a\n  b\n", "run: >\n  a\n  b\n"),
            ("run: |\n  a\n", "run: |-\n  a\n"),
            ("- |1\n   a\n", "- |2 # note\n   a\n"),
            ("a: b\n\n  c\n", "a: b c\n"),
            ("a: b\n  c\n", "a: b\n  d\n"),
            ("a: b\u{a0}\n  c\n", "a: b\n  c\n"),
            ("a: b\n  \u{3000}c\n", "a: b\n  c\n"),
            ("a: {}\n", "a: []\n"),
        ] {
            assert_ne!(root_hash(old), root_hash(new), "{old:?} {new:?}");
        }
    }
}
