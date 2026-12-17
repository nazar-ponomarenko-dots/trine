//! Lexical tool search behind the `tool_search` meta-tool.
//!
//! Ported in spirit from fx's capability retrieval: weighted BM25 over two
//! fields (the tool name is primary, description + schema are secondary),
//! query tokens are deduplicated, short secondary-only tokens are ignored,
//! and an exact name match always wins. Word tokens are compared whole, so
//! `log` never matches `changelog`.
//!
//! When dozens of tools (MCP servers, plugins) are installed, only a small
//! core set plus `tool_search` is sent to the model. The model searches by
//! intent, gets the matching definitions back, and calls them by name.

use crate::core::types::ToolDefinition;

const K1: f64 = 1.2;
const B: f64 = 0.75;
/// The name field dominates the description/schema.
const PRIMARY_WEIGHT: f64 = 3.0;
/// Secondary evidence only counts for query words this long (bytes).
const MIN_SECONDARY_TOKEN_BYTES: usize = 4;
const EXACT_IDENTITY_BOOST: f64 = 10.0;
pub const DEFAULT_LIMIT: usize = 5;
pub const MAX_LIMIT: usize = 20;

#[derive(Debug, Clone)]
pub struct SearchDoc {
    pub name: String,
    /// Identity field: the tool name.
    pub primary: String,
    /// Supporting field: description and parameter schema.
    pub secondary: String,
}

impl SearchDoc {
    pub fn from_definition(definition: &ToolDefinition) -> Self {
        Self {
            name: definition.name.clone(),
            primary: definition.name.clone(),
            secondary: format!("{} {}", definition.description, definition.parameters),
        }
    }
}

/// Split text into whole word tokens, lowercased and deduplicated. ASCII
/// punctuation and whitespace separate; letters of any script (including
/// CJK) stay whole.
pub fn prepare(text: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() {
            for lower in c.to_lowercase() {
                current.push(lower);
            }
        } else if !current.is_empty() {
            let token = std::mem::take(&mut current);
            if token.len() >= 2 && !tokens.contains(&token) {
                tokens.push(token);
            }
        }
    }
    if !current.is_empty() && current.len() >= 2 && !tokens.contains(&current) {
        tokens.push(current);
    }
    tokens
}

fn term_frequency(tokens: &[String], token: &str) -> f64 {
    tokens
        .iter()
        .filter(|candidate| *candidate == token)
        .count() as f64
}

fn bm25_field(
    token: &str,
    doc_tokens: &[String],
    all_docs: &[Vec<String>],
    average_len: f64,
) -> f64 {
    let tf = term_frequency(doc_tokens, token);
    if tf == 0.0 {
        return 0.0;
    }
    let df = all_docs
        .iter()
        .filter(|other| other.iter().any(|t| t == token))
        .count() as f64;
    let total = all_docs.len() as f64;
    let idf = (1.0 + (total - df + 0.5) / (df + 0.5)).ln();
    let len = doc_tokens.len() as f64;
    idf * (tf * (K1 + 1.0)) / (tf + K1 * (1.0 - B + B * len / average_len))
}

fn average_len(docs: &[Vec<String>]) -> f64 {
    if docs.is_empty() {
        return 1.0;
    }
    let total: usize = docs.iter().map(Vec::len).sum();
    let average = total as f64 / docs.len() as f64;
    if average == 0.0 { 1.0 } else { average }
}

/// Return the indices of the `limit` best matching documents, best first.
/// An empty or all-stopword query matches nothing.
pub fn rank(query: &str, docs: &[SearchDoc], limit: usize) -> Vec<usize> {
    let limit = limit.clamp(1, MAX_LIMIT);
    let query_tokens = prepare(query);
    if query_tokens.is_empty() || docs.is_empty() {
        return Vec::new();
    }
    let primary: Vec<Vec<String>> = docs.iter().map(|doc| prepare(&doc.primary)).collect();
    let secondary: Vec<Vec<String>> = docs.iter().map(|doc| prepare(&doc.secondary)).collect();
    let primary_average = average_len(&primary);
    let secondary_average = average_len(&secondary);
    let normalized_query = query.trim().to_lowercase();

    let mut scored: Vec<(usize, f64)> = docs
        .iter()
        .enumerate()
        .map(|(index, doc)| {
            let mut score = 0.0;
            for token in &query_tokens {
                score +=
                    PRIMARY_WEIGHT * bm25_field(token, &primary[index], &primary, primary_average);
                if token.len() >= MIN_SECONDARY_TOKEN_BYTES {
                    score += bm25_field(token, &secondary[index], &secondary, secondary_average);
                }
            }
            if doc.name.to_lowercase() == normalized_query {
                score += EXACT_IDENTITY_BOOST;
            }
            (index, score)
        })
        .filter(|(_, score)| *score > 0.0)
        .collect();
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| docs[a.0].name.cmp(&docs[b.0].name))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(index, _)| index)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn definition(name: &str, description: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: description.into(),
            parameters: json!({"type": "object"}),
        }
    }

    fn docs() -> Vec<SearchDoc> {
        vec![
            SearchDoc::from_definition(&definition("read", "Read file lines from disk")),
            SearchDoc::from_definition(&definition("bash", "Run a shell command")),
            SearchDoc::from_definition(&definition("mcp__mail__send", "Send an email message")),
            SearchDoc::from_definition(&definition("mcp__mail__list", "List mailbox messages")),
        ]
    }

    #[test]
    fn ranks_by_intent_and_indexes_mcp_parts() {
        let docs = docs();
        let hits = rank("send email", &docs, 2);
        assert_eq!(docs[hits[0]].name, "mcp__mail__send");
        let hits = rank("mailbox", &docs, 2);
        assert_eq!(docs[hits[0]].name, "mcp__mail__list");
        let hits = rank("shell", &docs, 1);
        assert_eq!(docs[hits[0]].name, "bash");
    }

    #[test]
    fn exact_name_wins_and_empty_query_matches_nothing() {
        let docs = docs();
        let hits = rank("read", &docs, 4);
        assert_eq!(docs[hits[0]].name, "read");
        assert!(rank("", &docs, 4).is_empty());
        assert!(rank("the and of", &docs, 4).is_empty());
        assert!(rank("nonexistentterm", &docs, 4).is_empty());
    }

    #[test]
    fn limit_is_clamped_to_the_fx_range() {
        let docs = docs();
        assert_eq!(rank("read", &docs, 0).len(), 1, "0 clamps to 1");
        assert!(rank("read", &docs, 10_000).len() <= MAX_LIMIT);
    }

    #[test]
    fn tokenizer_splits_whole_words_and_dedupes() {
        assert_eq!(
            prepare("Send_Email send TO user@example.com"),
            vec!["send", "email", "to", "user", "example", "com"]
        );
        assert_eq!(prepare("mcp__mail__send"), vec!["mcp", "mail", "send"]);
        // Unicode words stay whole.
        assert_eq!(prepare("Очистка файла"), vec!["очистка", "файла"]);
        assert_eq!(
            prepare("a 1"),
            Vec::<String>::new(),
            "single-char tokens are noise"
        );
    }

    #[test]
    fn word_boundaries_prevent_substring_matches() {
        let docs = vec![SearchDoc::from_definition(&definition(
            "changelog",
            "Show the project changelog",
        ))];
        assert!(rank("log", &docs, 5).is_empty(), "log is not in changelog");
        assert_eq!(rank("changelog", &docs, 5), vec![0]);
    }

    #[test]
    fn the_name_outweighs_the_description() {
        let docs = vec![
            SearchDoc::from_definition(&definition("deploy", "Upload the build")),
            SearchDoc::from_definition(&definition("upload", "Deploy the build")),
        ];
        let hits = rank("deploy", &docs, 2);
        assert_eq!(docs[hits[0]].name, "deploy");
    }
}
