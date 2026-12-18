use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::core::types::{ContentBlock, ToolCall};

/// Prompt block for endpoints without native tool schemas. `anchor` is an
/// example line anchor accepted by the edit tool.
pub fn prompt_rules(anchor: &str) -> String {
    format!(
        "\n\nThis endpoint has NO native tool schemas. Reply with XML-ish blocks only:\n\
         <trine_action tool=\"read\">{{\"path\":\"src/main.rs\"}}</trine_action>\n\
         <trine_action tool=\"edit\" path=\"src/main.rs\">[{{\"op\":\"replace\",\"start\":\"{anchor}\",\"content\":\"...\"}}]</trine_action>\n\
         <trine_action tool=\"bash\">{{\"command\":\"cargo test\"}}</trine_action>\n\
         Finish with <trine_done>short report</trine_done>. If you still need a tool, send the \
         action alone: an action in the same reply as <trine_done> wins and the done block is ignored."
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TextParseError {
    #[error(
        "malformed model output: no <trine_action tool=\"...\">...</trine_action> and no \
         <trine_done>...</trine_done> block found. Reply with actions, e.g. \
         <trine_action tool=\"read\">{{\"path\":\"src/main.rs\"}}</trine_action>, or finish \
         with <trine_done>summary</trine_done>."
    )]
    MalformedOutput,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextProtocolResponse {
    pub thought: Option<String>,
    pub actions: Vec<ContentBlock>,
    pub done: Option<String>,
    /// Set when the reply ended inside an unclosed `<trine_action>` or
    /// `<trine_done>` block. Complete preceding actions are preserved and
    /// the incomplete trailing block is dropped (completion gate).
    pub truncated: Option<String>,
}

impl TextProtocolResponse {
    pub fn tool_calls(&self) -> Vec<ToolCall> {
        self.actions
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    raw_arguments,
                    thought_signature,
                } => Some(ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    raw_arguments: raw_arguments.clone(),
                    thought_signature: thought_signature.clone(),
                }),
                _ => None,
            })
            .collect()
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TextActionParser;

impl TextActionParser {
    pub fn new() -> Self {
        Self
    }

    pub fn parse(&self, text: &str) -> Result<TextProtocolResponse, TextParseError> {
        let thought = find_tag_body(text, "trine_thought");
        let mut actions = Vec::new();
        let (blocks, mut truncated) = find_action_blocks(text);

        for (index, attrs, body) in blocks {
            let Some(tool) = attrs.get("tool").filter(|tool| !tool.trim().is_empty()) else {
                return Err(TextParseError::MalformedOutput);
            };
            let path = attrs.get("path").map(String::as_str);
            let arguments = parse_arguments(tool, path, body)?;
            actions.push(ContentBlock::ToolCall {
                id: format!("text_call_{index}"),
                name: tool.clone(),
                raw_arguments: Some(serde_json::to_string(&arguments).unwrap_or_default()),
                arguments,
                thought_signature: None,
            });
        }

        let done = find_tag_body(text, "trine_done").map(|body| body.trim().to_string());
        if done.is_none() && text.contains("<trine_done") && !text.contains("</trine_done>") {
            truncated.get_or_insert_with(|| "unclosed <trine_done> block".to_string());
        }

        if actions.is_empty() {
            match done {
                Some(report) => Ok(TextProtocolResponse {
                    thought,
                    actions,
                    done: Some(report),
                    truncated,
                }),
                None if truncated.is_some() => Ok(TextProtocolResponse {
                    thought,
                    actions,
                    done: None,
                    truncated,
                }),
                None => Err(TextParseError::MalformedOutput),
            }
        } else {
            Ok(TextProtocolResponse {
                thought,
                actions,
                done: None,
                truncated,
            })
        }
    }
}

fn parse_arguments(tool: &str, path: Option<&str>, body: &str) -> Result<Value, TextParseError> {
    let cleaned = strip_fences(body);
    if cleaned.is_empty() {
        let mut object = Map::new();
        if let Some(path) = path {
            object.insert("path".to_string(), json!(path));
        }
        return Ok(Value::Object(object));
    }

    let value: Value =
        serde_json::from_str(&cleaned).map_err(|_| TextParseError::MalformedOutput)?;
    match value {
        Value::Object(mut object) => {
            if let Some(path) = path {
                object
                    .entry("path".to_string())
                    .or_insert_with(|| json!(path));
            }
            Ok(Value::Object(object))
        }
        Value::Array(items) if tool == "edit" => {
            let mut object = Map::new();
            if let Some(path) = path {
                object.insert("path".to_string(), json!(path));
            }
            object.insert("ops".to_string(), Value::Array(items));
            Ok(Value::Object(object))
        }
        _ => Err(TextParseError::MalformedOutput),
    }
}

fn find_tag_body(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(strip_fences(&text[start..end]))
}

fn find_action_open(text: &str) -> Option<usize> {
    const OPEN: &str = "<trine_action";
    let mut offset = 0usize;
    while let Some(pos) = text[offset..].find(OPEN) {
        let absolute = offset + pos;
        let after = absolute + OPEN.len();
        let boundary = text[after..]
            .chars()
            .next()
            .map(|c| c.is_whitespace() || c == '>')
            .unwrap_or(true);
        if boundary {
            return Some(absolute);
        }
        offset = after;
    }
    None
}

type ActionBlock<'a> = (usize, BTreeMap<String, String>, &'a str);
type ActionBlocks<'a> = (Vec<ActionBlock<'a>>, Option<String>);

fn find_action_blocks(text: &str) -> ActionBlocks<'_> {
    const OPEN: &str = "<trine_action";
    const CLOSE: &str = "</trine_action>";
    let mut blocks = Vec::new();
    let mut rest = text;
    let mut index = 0usize;
    let mut truncated = None;
    while let Some(start) = find_action_open(rest) {
        let after_open = &rest[start + OPEN.len()..];
        let Some(tag_end) = after_open.find('>') else {
            truncated = Some("unclosed <trine_action tag".to_string());
            break;
        };
        let attrs = parse_attrs(&after_open[..tag_end]);
        let tool = attrs
            .get("tool")
            .cloned()
            .unwrap_or_else(|| "?".to_string());
        let after_tag = &after_open[tag_end + 1..];
        let Some(close_at) = after_tag.find(CLOSE) else {
            truncated = Some(format!("unclosed <trine_action tool=\"{tool}\"> block"));
            break;
        };
        blocks.push((index, attrs, after_tag[..close_at].trim()));
        index += 1;
        rest = &after_tag[close_at + CLOSE.len()..];
    }
    (blocks, truncated)
}

fn strip_fences(body: &str) -> String {
    let mut text = body.trim();
    if let Some(rest) = text.strip_prefix("```") {
        text = match rest.find('\n') {
            Some(newline) => &rest[newline + 1..],
            None => "",
        };
        if let Some(end) = text.rfind("```") {
            text = &text[..end];
        }
    }
    text.trim().to_string()
}

fn parse_attrs(attrs: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut rest = attrs;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let Some((key, after_key)) = split_key(rest) else {
            break;
        };
        let after_key = after_key.trim_start();
        let Some(after_eq) = after_key.strip_prefix('=') else {
            rest = after_key;
            continue;
        };
        let after_eq = after_eq.trim_start();
        if let Some(quoted) = after_eq.strip_prefix('"') {
            match quoted.find('"') {
                Some(end) => {
                    out.insert(key.to_string(), quoted[..end].to_string());
                    rest = &quoted[end + 1..];
                }
                None => break,
            }
        } else if let Some(quoted) = after_eq.strip_prefix('\'') {
            match quoted.find('\'') {
                Some(end) => {
                    out.insert(key.to_string(), quoted[..end].to_string());
                    rest = &quoted[end + 1..];
                }
                None => break,
            }
        } else {
            let end = after_eq.find(char::is_whitespace).unwrap_or(after_eq.len());
            out.insert(key.to_string(), after_eq[..end].to_string());
            rest = &after_eq[end..];
        }
    }
    out
}

fn split_key(text: &str) -> Option<(&str, &str)> {
    let end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(text.len());
    if end == 0 {
        None
    } else {
        Some((&text[..end], &text[end..]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calls(response: &TextProtocolResponse) -> Vec<ToolCall> {
        response.tool_calls()
    }

    #[test]
    fn parses_thought_actions_and_path_attribute() {
        let text = r#"
<trine_thought>
The typo is on line 1.
</trine_thought>

<trine_action tool="read">
{"path": "foo.txt"}
</trine_action>

<trine_action tool="bash" path="ignored">
{"command": "cargo test"}
</trine_action>
"#;
        let response = TextActionParser::new().parse(text).unwrap();
        assert_eq!(response.thought.as_deref(), Some("The typo is on line 1."));
        let calls = calls(&response);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "read");
        assert_eq!(calls[0].arguments["path"], "foo.txt");
        assert_eq!(calls[1].name, "bash");
        assert_eq!(calls[1].arguments["command"], "cargo test");
        assert!(response.done.is_none());
    }

    #[test]
    fn tolerates_markdown_fencing() {
        let text = "Here you go:\n```xml\n<trine_action tool=\"read\">\n```json\n{\"path\": \"a.rs\"}\n```\n</trine_action>\n```\n";
        let response = TextActionParser::new().parse(text).unwrap();
        let calls = calls(&response);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments["path"], "a.rs");
    }

    #[test]
    fn actions_win_over_done() {
        let text = "<trine_action tool=\"read\">{\"path\":\"a.rs\"}</trine_action>\n<trine_done>all good</trine_done>";
        let response = TextActionParser::new().parse(text).unwrap();
        assert_eq!(calls(&response).len(), 1);
        assert!(
            response.done.is_none(),
            "<trine_done> must be ignored when actions are present"
        );
    }

    #[test]
    fn wraps_ops_array_with_path_attribute() {
        let text = r#"<trine_action tool="edit" path="foo.txt">[{"op":"replace","start":"1#AB","content":"hello world"}]</trine_action>"#;
        let response = TextActionParser::new().parse(text).unwrap();
        let calls = calls(&response);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "edit");
        assert_eq!(calls[0].arguments["path"], "foo.txt");
        let ops = calls[0].arguments["ops"].as_array().unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0]["start"], "1#AB");
    }

    #[test]
    fn garbage_without_tags_is_malformed() {
        let error = TextActionParser::new()
            .parse("Sure, I will fix that file for you.")
            .unwrap_err();
        assert_eq!(error, TextParseError::MalformedOutput);
    }

    #[test]
    fn done_only_is_a_finish() {
        let response = TextActionParser::new()
            .parse("<trine_done>\nTests pass.\n</trine_done>")
            .unwrap();
        assert!(response.actions.is_empty());
        assert_eq!(response.done.as_deref(), Some("Tests pass."));
    }

    #[test]
    fn broken_json_in_action_is_malformed() {
        let error = TextActionParser::new()
            .parse("<trine_action tool=\"read\">not json</trine_action>")
            .unwrap_err();
        assert_eq!(error, TextParseError::MalformedOutput);
    }

    #[test]
    fn drops_unclosed_trailing_action_and_names_it() {
        let text = "<trine_action tool=\"read\">{\"path\":\"a.rs\"}</trine_action>\n<trine_action tool=\"write\">{\"path\":\"b.rs\",\"content\":\"hal";
        let response = TextActionParser::new().parse(text).unwrap();
        assert_eq!(calls(&response).len(), 1);
        assert_eq!(calls(&response)[0].name, "read");
        let note = response.truncated.expect("truncation must be reported");
        assert!(note.contains("write"), "{note}");
    }

    #[test]
    fn unclosed_done_is_reported_as_truncated() {
        let response = TextActionParser::new()
            .parse("<trine_done>almost done")
            .unwrap();
        assert!(response.actions.is_empty());
        assert!(response.done.is_none());
        assert!(response.truncated.is_some());
    }

    #[test]
    fn path_attribute_fills_missing_path_only() {
        let text = r#"<trine_action tool="read" path="b.rs">{"start_line": 3}</trine_action>"#;
        let response = TextActionParser::new().parse(text).unwrap();
        let args = &calls(&response)[0].arguments;
        assert_eq!(args["path"], "b.rs");
        assert_eq!(args["start_line"], 3);
    }

    struct FuzzRng(u64);

    impl FuzzRng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            if n == 0 {
                0
            } else {
                (self.next() as usize) % n
            }
        }
    }

    #[test]
    fn fuzz_random_protocol_text_never_panics() {
        let pieces = [
            "<trine_action",
            " tool=\"read\"",
            " tool=\"edit\"",
            " tool=edit",
            " path=\"a.rs\"",
            ">",
            "</trine_action>",
            "<trine_thought>",
            "</trine_thought>",
            "<trine_done>",
            "</trine_done>",
            "\x60\x60\x60",
            "{\"path\":\"a.rs\"}",
            "[{\"op\":\"replace\",\"start\":\"1#AB\",\"content\":\"x\"}]",
            "{",
            "}",
            "[",
            "]",
            "not json",
            "\n",
            " ",
            "Привет 🚀",
        ];
        let mut rng = FuzzRng(0x243F_6A88_85A3_08D3);
        for _ in 0..400 {
            let count = rng.below(30);
            let mut text = String::new();
            for _ in 0..count {
                text.push_str(pieces[rng.below(pieces.len())]);
            }
            if let Ok(response) = TextActionParser::new().parse(&text)
                && let Some(note) = response.truncated
            {
                assert!(!note.trim().is_empty());
            }
        }
    }

    #[test]
    fn fuzz_generated_action_streams_preserve_complete_prefix() {
        let mut rng = FuzzRng(0x1319_8A2E_0370_7344);
        for _ in 0..120 {
            let count = 1 + rng.below(5);
            let mut text = String::new();
            for index in 0..count {
                if rng.below(2) == 0 {
                    text.push_str(&format!(
                        "<trine_action tool=\"read\" id=\"{index}\">{{\"path\":\"src/{index}.rs\"}}</trine_action>\n"
                    ));
                } else {
                    text.push_str(&format!(
                        "<trine_action tool=\"bash\">\n\x60\x60\x60json\n{{\"command\":\"echo {index}\"}}\n\x60\x60\x60\n</trine_action>\n"
                    ));
                }
            }
            let truncated = rng.below(3) == 0;
            if truncated {
                text.push_str("<trine_action tool=\"write\">{\"path\":\"b.rs\",\"content\":\"hal");
            }
            let response = TextActionParser::new()
                .parse(&text)
                .unwrap_or_else(|error| panic!("generated stream rejected: {error:?}\n{text}"));
            assert_eq!(calls(&response).len(), count);
            assert_eq!(response.truncated.is_some(), truncated);
        }
    }
}
