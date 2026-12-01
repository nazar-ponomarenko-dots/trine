#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolDef {
    pub kind: String,
    pub name: String,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
}

const MAX_SYMBOLS_PER_FILE: usize = 500;
const MAX_SIGNATURE_CHARS: usize = 160;

pub fn is_supported(extension: &str) -> bool {
    language_of(extension).is_some()
}

pub fn language_of(extension: &str) -> Option<&'static str> {
    match extension {
        "rs" => Some("rust"),
        "py" => Some("python"),
        "ts" | "tsx" | "mts" | "cts" => Some("typescript"),
        "js" | "jsx" | "mjs" | "cjs" => Some("javascript"),
        "c" | "h" => Some("c"),
        "go" => Some("go"),
        _ => None,
    }
}

pub fn parse(rel_path: &str, source: &str) -> Vec<SymbolDef> {
    let extension = rel_path.rsplit('.').next().unwrap_or_default();
    match language_of(extension) {
        Some("rust") => parse_rust(source),
        Some("python") => scan(source, Lang::Python),
        Some("typescript") => scan(source, Lang::TypeScript),
        Some("javascript") => scan(source, Lang::TypeScript),
        Some("c") => scan(source, Lang::C),
        Some("go") => scan(source, Lang::Go),
        _ => Vec::new(),
    }
}

fn parse_rust(source: &str) -> Vec<SymbolDef> {
    let Some(tree) = rust_tree(source) else {
        return scan(source, Lang::C);
    };
    let mut symbols = Vec::new();
    walk_rust(tree.root_node(), source, &mut symbols);
    symbols.truncate(MAX_SYMBOLS_PER_FILE);
    symbols
}

fn rust_tree(source: &str) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
    parser.set_language(&language).ok()?;
    parser.parse(source, None)
}

fn walk_rust(node: tree_sitter::Node<'_>, source: &str, out: &mut Vec<SymbolDef>) {
    if out.len() >= MAX_SYMBOLS_PER_FILE {
        return;
    }
    if let Some(kind) = rust_kind(node.kind())
        && let Some(symbol) = rust_symbol(node, source, kind)
    {
        out.push(symbol);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_rust(child, source, out);
    }
}

fn rust_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "function_item" => Some("fn"),
        "struct_item" => Some("struct"),
        "enum_item" => Some("enum"),
        "trait_item" => Some("trait"),
        "impl_item" => Some("impl"),
        "mod_item" => Some("mod"),
        _ => None,
    }
}

fn rust_symbol(node: tree_sitter::Node<'_>, source: &str, kind: &str) -> Option<SymbolDef> {
    let name_node = node
        .child_by_field_name("name")
        .or_else(|| node.child_by_field_name("type"))?;
    let name = node_text(name_node, source);
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let body_start = node
        .child_by_field_name("body")
        .map(|body| body.start_byte())
        .unwrap_or_else(|| node.end_byte());
    let signature = signature_text(&source[node.start_byte()..body_start]);
    Some(SymbolDef {
        kind: kind.to_string(),
        name: name.to_string(),
        signature,
        start_line: node.start_position().row + 1,
        end_line: node.end_position().row + 1,
    })
}

fn node_text<'a>(node: tree_sitter::Node<'_>, source: &'a str) -> &'a str {
    source.get(node.byte_range()).unwrap_or("")
}

fn signature_text(raw: &str) -> String {
    let mut out = String::new();
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    let out = out.trim_end_matches('{').trim_end_matches(';').trim();
    truncate(out, MAX_SIGNATURE_CHARS)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Python,
    TypeScript,
    C,
    Go,
}

fn scan(source: &str, lang: Lang) -> Vec<SymbolDef> {
    let lines: Vec<&str> = source.lines().collect();
    let mut out = Vec::new();
    for (index, raw) in lines.iter().enumerate() {
        if out.len() >= MAX_SYMBOLS_PER_FILE {
            break;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || is_comment(trimmed, lang) {
            continue;
        }
        let Some((kind, name)) = detect(trimmed, lang) else {
            continue;
        };
        let signature = truncate(
            trimmed.split('{').next().unwrap_or(trimmed).trim(),
            MAX_SIGNATURE_CHARS,
        );
        let end_line = match lang {
            Lang::Python => python_end(&lines, index, indent_of(raw)),
            _ => brace_end(&lines, index),
        };
        out.push(SymbolDef {
            kind: kind.to_string(),
            name,
            signature,
            start_line: index + 1,
            end_line,
        });
    }
    out
}

fn is_comment(line: &str, lang: Lang) -> bool {
    match lang {
        Lang::Python => line.starts_with('#'),
        _ => line.starts_with("//") || line.starts_with("/*") || line.starts_with('*'),
    }
}

fn detect(line: &str, lang: Lang) -> Option<(&'static str, String)> {
    let body = strip_modifiers(line);
    match lang {
        Lang::Python => {
            if let Some(rest) = body
                .strip_prefix("async def ")
                .or(body.strip_prefix("def "))
            {
                return Some(("fn", name_until(rest, "(: ")));
            }
            if let Some(rest) = body.strip_prefix("class ") {
                return Some(("class", name_until(rest, "(:")));
            }
            None
        }
        Lang::TypeScript => {
            if let Some(rest) = body.strip_prefix("async function ") {
                return Some(("fn", name_until(rest, "(<:")));
            }
            if let Some(rest) = body.strip_prefix("function ") {
                return Some(("fn", name_until(rest, "(<:")));
            }
            if let Some(rest) = body.strip_prefix("class ") {
                return Some(("class", name_until(rest, "(<:{")));
            }
            if let Some(rest) = body.strip_prefix("interface ") {
                return Some(("interface", name_until(rest, "(<:{")));
            }
            if let Some(rest) = body.strip_prefix("enum ") {
                return Some(("enum", name_until(rest, "({")));
            }
            if let Some(rest) = body.strip_prefix("type ") {
                return Some(("type", name_until(rest, "<=(:{ ")));
            }
            if let Some(rest) = body
                .strip_prefix("const ")
                .or(body.strip_prefix("let "))
                .or(body.strip_prefix("var "))
                && rest.contains("=>")
            {
                return Some(("fn", name_until(rest, ":=(<")));
            }
            None
        }
        Lang::C => {
            let rest = body
                .strip_prefix("typedef struct ")
                .or(body.strip_prefix("struct "))
                .or(body.strip_prefix("union "));
            if let Some(rest) = rest {
                return Some(("struct", name_until(rest, " ({;")));
            }
            if let Some(rest) = body.strip_prefix("enum ") {
                return Some(("enum", name_until(rest, " ({;")));
            }
            if body.starts_with("return ")
                || body.starts_with("if ")
                || body.starts_with("if(")
                || body.starts_with("for ")
                || body.starts_with("for(")
                || body.starts_with("while ")
                || body.starts_with("while(")
                || body.starts_with("switch ")
                || body.starts_with("switch(")
                || body.starts_with("else")
                || body.starts_with("do ")
                || body.starts_with('#')
                || body.starts_with("typedef ")
            {
                return None;
            }
            let (head, _) = body.split_once('(')?;
            if head.trim().is_empty() {
                return None;
            }
            let name = head.split_whitespace().last()?.trim_matches('*');
            if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                return None;
            }
            Some(("fn", name.to_string()))
        }
        Lang::Go => {
            if let Some(rest) = body.strip_prefix("func ") {
                let rest = if let Some(after) = rest.strip_prefix('(') {
                    after.split_once(')').map(|(_, tail)| tail.trim())?
                } else {
                    rest
                };
                return Some(("fn", name_until(rest, "(<[")));
            }
            if let Some(rest) = body.strip_prefix("type ") {
                let name = name_until(rest, " [{");
                let kind = if rest.contains("interface") {
                    "interface"
                } else {
                    "struct"
                };
                return Some((kind, name));
            }
            None
        }
    }
}

fn strip_modifiers(line: &str) -> &str {
    let mut rest = line;
    loop {
        let mut stripped = false;
        for prefix in [
            "export default ",
            "export ",
            "declare ",
            "pub(crate) ",
            "pub(super) ",
            "pub ",
            "default ",
            "public ",
            "private ",
            "protected ",
            "static ",
            "final ",
            "unsafe ",
            "extern ",
        ] {
            if let Some(tail) = rest.strip_prefix(prefix) {
                rest = tail;
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    rest
}

fn name_until(text: &str, stops: &str) -> String {
    text.chars()
        .take_while(|c| !stops.contains(*c) && !c.is_whitespace())
        .collect()
}

fn indent_of(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).count()
}

fn python_end(lines: &[&str], start: usize, base_indent: usize) -> usize {
    let mut end = start;
    for (offset, line) in lines.iter().enumerate().skip(start + 1) {
        if line.trim().is_empty() {
            continue;
        }
        if indent_of(line) <= base_indent {
            break;
        }
        end = offset;
    }
    end + 1
}

fn brace_end(lines: &[&str], start: usize) -> usize {
    let mut depth = 0i32;
    let mut opened = false;
    for (offset, line) in lines.iter().enumerate().skip(start) {
        for ch in line.chars() {
            match ch {
                '{' => {
                    depth += 1;
                    opened = true;
                }
                '}' => depth -= 1,
                _ => {}
            }
        }
        if opened && depth <= 0 {
            return offset + 1;
        }
    }
    start + 1
}
