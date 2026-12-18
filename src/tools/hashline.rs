use std::collections::HashMap;

use serde::{Deserialize, Serialize};

pub const HASH_ALPHABET: [u8; 16] = *b"ZPMQVRWSNKTXJBYH";
#[cfg(test)]
const HASH_SEED: u32 = 0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineEnding {
    #[default]
    Lf,
    Crlf,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileMeta {
    pub has_utf8_bom: bool,
    pub line_ending: LineEnding,
    pub had_trailing_newline: bool,
}

#[derive(Debug, Clone)]
pub struct FileState {
    pub lines: Vec<String>,
    pub meta: FileMeta,
}

impl FileState {
    pub fn from_text(text: &str) -> Self {
        let has_utf8_bom = text.starts_with('\u{FEFF}');
        let text = if let Some(t) = text.strip_prefix('\u{FEFF}') {
            t
        } else {
            text
        };
        let line_ending = if text.contains("\r\n") {
            LineEnding::Crlf
        } else {
            LineEnding::Lf
        };
        let had_trailing_newline = text.ends_with('\n');
        let mut lines: Vec<String> = Vec::new();
        if !text.is_empty() {
            let mut parts: Vec<&str> = text.split('\n').collect();
            if had_trailing_newline {
                parts.pop();
            }
            lines = parts
                .iter()
                .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
                .collect();
        }
        FileState {
            lines,
            meta: FileMeta {
                has_utf8_bom,
                line_ending,
                had_trailing_newline,
            },
        }
    }

    pub fn to_text(&self) -> String {
        let eol: &str = if self.meta.line_ending == LineEnding::Crlf {
            "\r\n"
        } else {
            "\n"
        };
        let mut out = String::new();
        for (i, l) in self.lines.iter().enumerate() {
            if i > 0 {
                out.push_str(eol);
            }
            out.push_str(l);
        }
        if self.meta.had_trailing_newline && !self.lines.is_empty() {
            out.push_str(eol);
        }
        if self.meta.has_utf8_bom {
            out.insert(0, '\u{FEFF}');
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HashlineError {
    #[error("binary or non-UTF-8 file: {path}")]
    BinaryOrNonUtf8File { path: String },
    #[error(
        "Edit rejected (all operations rolled back).\nHash mismatch at line {line}: expected {expected}, but file currently has:\n{context:?}\nRetry edit using the updated LINE#HASH anchors above."
    )]
    HashMismatch {
        line: usize,
        expected: String,
        context: Vec<String>,
    },
    #[error("overlapping operations are not allowed: {ops}")]
    OverlappingOperations { ops: String },
    #[error("line {line} was not seen via read and cannot be edited (range {start}..={end})")]
    NotSeen {
        line: usize,
        start: usize,
        end: usize,
    },
    #[error("invalid anchor: {0}")]
    InvalidAnchor(String),
}

pub fn compute_line_hash(content: &str, line_number: usize) -> String {
    #[cfg(feature = "lts")]
    {
        lts_core::hashline::compute_line_hash(content, line_number)
    }
    #[cfg(not(feature = "lts"))]
    {
        // The hash lives in the shared C core
        // (`colo-core/src/trine-hashline.c`) so both harnesses agree on what
        // an anchor means.
        colo_core_sys::line_hash(content, line_number)
    }
}

pub fn format_line(line_number: usize, content: &str) -> String {
    format!(
        "{}#{}:{}",
        line_number,
        compute_line_hash(content, line_number),
        content
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub line: usize,
    pub hash: String,
}

pub fn parse_anchor_lenient(s: &str) -> Result<Anchor, HashlineError> {
    let text = s.trim();
    let (line_part, hash_part) = match text.split_once('#') {
        Some((line, hash)) => (line.trim(), hash.trim()),
        None => (text, ""),
    };
    if line_part.is_empty() || !line_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HashlineError::InvalidAnchor(s.to_string()));
    }
    let line = line_part
        .parse::<usize>()
        .map_err(|_| HashlineError::InvalidAnchor(s.to_string()))?;
    if hash_part.is_empty() {
        return Ok(Anchor {
            line,
            hash: String::new(),
        });
    }
    if hash_part.len() < 2
        || !hash_part.as_bytes()[..2]
            .iter()
            .all(|b| b.is_ascii_alphanumeric())
    {
        return Err(HashlineError::InvalidAnchor(s.to_string()));
    }
    Ok(Anchor {
        line,
        hash: hash_part[..2].to_string(),
    })
}

pub fn parse_anchor(s: &str) -> Result<Anchor, HashlineError> {
    let hash_pos = s
        .find('#')
        .ok_or_else(|| HashlineError::InvalidAnchor(s.to_string()))?;
    let line_str = &s[..hash_pos];
    if line_str.is_empty() || !line_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HashlineError::InvalidAnchor(s.to_string()));
    }
    let line = line_str
        .parse::<usize>()
        .map_err(|_| HashlineError::InvalidAnchor(s.to_string()))?;
    let after = &s[hash_pos + 1..];
    if after.len() < 2
        || !after.as_bytes()[..2]
            .iter()
            .all(|b| b.is_ascii_alphanumeric())
    {
        return Err(HashlineError::InvalidAnchor(s.to_string()));
    }
    let hash = after[..2].to_string();
    Ok(Anchor { line, hash })
}

pub fn split_content_lines(content: &str) -> Vec<String> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = content.split('\n').map(|l| l.to_string()).collect();
    if out.last().map(|l| l.is_empty()).unwrap_or(false) {
        out.pop();
    }
    out
}

pub fn strip_anchor_prefix(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    let digit_start = i;
    let mut j = i;
    while j < chars.len() && chars[j].is_ascii_digit() {
        j += 1;
    }
    if j > digit_start
        && j < chars.len()
        && chars[j] == '#'
        && j + 3 < chars.len()
        && chars[j + 3] == ':'
    {
        let hash: String = chars[j + 1..j + 3].iter().collect();
        if hash.bytes().all(|b| HASH_ALPHABET.contains(&b)) {
            return chars[j + 4..].iter().collect();
        }
    }
    line.to_string()
}

fn leading_number(s: &str) -> Option<(usize, usize)> {
    let t = s.trim_start();
    let bytes = t.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    Some((t[..i].parse::<usize>().ok()?, i))
}

fn pipe_prefixed_number(line: &str) -> Option<usize> {
    let t = line.trim_start();
    let (n, len) = leading_number(t)?;
    if t[len..].starts_with('|') {
        Some(n)
    } else {
        None
    }
}

fn strip_pipe_prefix(line: &str) -> String {
    let t = line.trim_start();
    if let Some((_, len)) = leading_number(t) {
        let rest = &t[len..];
        if let Some(after) = rest.strip_prefix('|') {
            let after = after.strip_prefix(' ').unwrap_or(after);
            return after.to_string();
        }
    }
    line.to_string()
}

fn is_structural_line(trimmed: &str) -> bool {
    let t = trimmed.trim();
    if t.is_empty() {
        return true;
    }
    if t.chars()
        .all(|c| c.is_ascii_punctuation() || c.is_whitespace())
    {
        return true;
    }
    matches!(t.chars().next().unwrap(), '}' | ']' | ')' | ';' | ',')
}

fn should_strip_echo(content: &[String], anchor_line: &str, last: bool) -> bool {
    if content.len() < 2 {
        return false;
    }
    let trimmed = if last {
        content.last().map(|s| s.trim()).unwrap_or("")
    } else {
        content.first().map(|s| s.trim()).unwrap_or("")
    };
    if trimmed.is_empty() || is_structural_line(trimmed) {
        return false;
    }
    let anchor = anchor_line.trim();
    if anchor.is_empty() || is_structural_line(anchor) {
        return false;
    }
    if last {
        content.last().map(|s| s.trim()) == Some(anchor)
    } else {
        content.first().map(|s| s.trim()) == Some(anchor)
    }
}

pub fn sanitize_content(content: &str) -> String {
    let lines = split_content_lines(content);
    let non_empty: Vec<&str> = lines
        .iter()
        .map(|s| s.as_str())
        .filter(|s| !s.trim().is_empty())
        .collect();
    let pipe_block =
        non_empty.len() >= 2 && non_empty.iter().all(|l| pipe_prefixed_number(l).is_some()) && {
            let nums: Vec<usize> = non_empty
                .iter()
                .map(|l| pipe_prefixed_number(l).unwrap())
                .collect();
            nums.windows(2).all(|w| w[0] + 1 == w[1])
        };
    let out: Vec<String> = if pipe_block {
        lines.iter().map(|l| strip_pipe_prefix(l)).collect()
    } else {
        lines.iter().map(|l| strip_anchor_prefix(l)).collect()
    };
    out.join("\n")
}

pub fn format_read_slice(rel_path: &str, lines: &[String], start: usize, end: usize) -> String {
    let total = lines.len();
    let end = end.min(total);
    let mut out = format!(
        "--- {} (lines {}-{} of {}) ---\n",
        rel_path, start, end, total
    );
    let mut n = start;
    while n <= end {
        if let Some(l) = lines.get(n - 1) {
            out.push_str(&format_line(n, l));
            out.push('\n');
        }
        n += 1;
    }
    out
}

pub fn is_binary(bytes: &[u8]) -> bool {
    let limit = bytes.len().min(8192);
    if bytes[..limit].contains(&0) {
        return true;
    }
    std::str::from_utf8(bytes).is_err()
}

pub trait FileStore: Send {
    fn read(&self, path: &str) -> Result<String, HashlineError>;
    fn write(&mut self, path: &str, text: &str) -> Result<(), HashlineError>;
}

#[derive(Debug, Default)]
pub struct MemoryStore {
    pub files: HashMap<String, String>,
}

impl FileStore for MemoryStore {
    fn read(&self, path: &str) -> Result<String, HashlineError> {
        Ok(self.files.get(path).cloned().unwrap_or_default())
    }
    fn write(&mut self, path: &str, text: &str) -> Result<(), HashlineError> {
        self.files.insert(path.to_string(), text.to_string());
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    Replace {
        #[serde(alias = "target", alias = "line", deserialize_with = "de_anchor")]
        start: String,
        #[serde(default, alias = "end_line", deserialize_with = "de_anchor_opt")]
        end: Option<String>,
        content: String,
    },
    InsertAfter {
        #[serde(alias = "start", alias = "line", deserialize_with = "de_anchor")]
        target: String,
        content: String,
    },
    InsertBefore {
        #[serde(alias = "start", alias = "line", deserialize_with = "de_anchor")]
        target: String,
        content: String,
    },
    Delete {
        #[serde(alias = "target", alias = "line", deserialize_with = "de_anchor")]
        start: String,
        #[serde(default, alias = "end_line", deserialize_with = "de_anchor_opt")]
        end: Option<String>,
    },
}

fn anchor_type_error(got: impl std::fmt::Display) -> String {
    format!(
        "invalid anchor: expected a string like \"2#NY\" taken from read, got {got}; \
         anchors are never bare integers"
    )
}

fn de_anchor<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct AnchorVisitor;

    impl serde::de::Visitor<'_> for AnchorVisitor {
        type Value = String;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an anchor string like \"2#NY\" taken from read")
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<String, E> {
            Ok(v.to_string())
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<String, E> {
            Err(E::custom(anchor_type_error(v)))
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<String, E> {
            Err(E::custom(anchor_type_error(v)))
        }

        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<String, E> {
            Err(E::custom(anchor_type_error(v)))
        }
    }

    deserializer.deserialize_any(AnchorVisitor)
}

fn de_anchor_opt<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptAnchorVisitor;

    impl<'de> serde::de::Visitor<'de> for OptAnchorVisitor {
        type Value = Option<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an optional anchor string like \"2#NY\" taken from read")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            de_anchor(deserializer).map(Some)
        }
    }

    deserializer.deserialize_option(OptAnchorVisitor)
}

#[derive(Debug, Clone)]
enum ResolvedOp {
    Replace {
        start: usize,
        end: usize,
        content: Vec<String>,
    },
    InsertAfter {
        target: usize,
        content: Vec<String>,
    },
    InsertBefore {
        target: usize,
        content: Vec<String>,
    },
    Delete {
        start: usize,
        end: usize,
    },
}

impl ResolvedOp {
    fn interval(&self) -> (usize, usize) {
        match self {
            ResolvedOp::Replace { start, end, .. } => (*start, *end),
            ResolvedOp::Delete { start, end, .. } => (*start, *end),
            ResolvedOp::InsertAfter {
                target, content, ..
            } => {
                if content.is_empty() {
                    (*target, *target)
                } else {
                    (*target + 1, *target + content.len())
                }
            }
            ResolvedOp::InsertBefore { target, content } => {
                if content.is_empty() {
                    (*target, *target)
                } else {
                    (target.saturating_sub(content.len() - 1).max(1), *target)
                }
            }
        }
    }
}

fn touched_range(op: &ResolvedOp) -> Vec<(usize, usize)> {
    match op {
        ResolvedOp::Replace { start, end, .. } => vec![(*start, *end)],
        ResolvedOp::Delete { start, end, .. } => vec![(*start, *end)],
        ResolvedOp::InsertAfter { target, .. } => vec![(*target, *target)],
        ResolvedOp::InsertBefore { target, .. } => vec![(*target, *target)],
    }
}

fn render_removed(line_number: usize, content: &str) -> String {
    format!("{}#  : {}", line_number, content)
}

fn context_before(lines: &[String], start: usize) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let from = start.saturating_sub(3).max(1);
    let mut n = from;
    while n < start {
        out.push((n, lines[n - 1].clone()));
        n += 1;
    }
    out
}

fn context_after(before: &[String], end: usize) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut n = end + 1;
    while n <= end + 3 {
        if let Some(l) = before.get(n - 1) {
            out.push((n, l.clone()));
        }
        n += 1;
    }
    out
}

#[derive(Debug, Clone)]
pub struct EditOutcome {
    pub path: String,
    pub applied_count: usize,
    pub diff: Vec<String>,
    pub auto_stripped: Option<usize>,
}

impl EditOutcome {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "path": self.path,
            "applied_count": self.applied_count,
            "diff": self.diff,
            "auto_stripped": self.auto_stripped,
        })
    }
}

pub struct HashlineEditor<S: FileStore> {
    store: S,
    seen: HashMap<String, Vec<(usize, usize)>>,
    lenient: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SeenLines {
    ranges: HashMap<String, Vec<(usize, usize)>>,
}

impl SeenLines {
    pub fn mark(&mut self, path: &str, start: usize, end: usize) {
        if start == 0 || end < start {
            return;
        }
        self.ranges
            .entry(path.to_string())
            .or_default()
            .push((start, end));
    }

    pub fn invalidate(&mut self, path: &str) {
        self.ranges.remove(path);
    }

    pub fn ranges(&self, path: &str) -> &[(usize, usize)] {
        self.ranges.get(path).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn snapshot(&self) -> HashMap<String, Vec<(usize, usize)>> {
        self.ranges.clone()
    }

    pub fn remap(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        if let Some(v) = self.ranges.remove(from) {
            self.ranges.insert(to.to_string(), v);
        }
    }
}

impl<S: FileStore> HashlineEditor<S> {
    pub fn new(store: S) -> Self {
        HashlineEditor {
            store,
            seen: HashMap::new(),
            lenient: false,
        }
    }

    pub fn set_lenient(&mut self, lenient: bool) {
        self.lenient = lenient;
    }

    pub fn with_memory() -> HashlineEditor<MemoryStore> {
        HashlineEditor::new(MemoryStore::default())
    }

    pub fn mark_seen(&mut self, path: &str, start: usize, end: usize) {
        if start == 0 || end < start {
            return;
        }
        self.seen
            .entry(path.to_string())
            .or_default()
            .push((start, end));
    }

    pub fn set_seen(&mut self, seen: &SeenLines) {
        self.seen = seen.snapshot();
    }

    pub fn seen_snapshot(&self) -> SeenLines {
        SeenLines {
            ranges: self.seen.clone(),
        }
    }

    fn fully_seen(&self, path: &str, start: usize, end: usize) -> bool {
        let Some(ranges) = self.seen.get(path) else {
            return false;
        };
        let mut ranges = ranges.clone();
        ranges.sort();
        let mut cur = start;
        for (s, e) in ranges {
            if e < cur {
                continue;
            }
            if s > cur {
                break;
            }
            cur = e + 1;
            if cur > end {
                return true;
            }
        }
        cur > end
    }

    pub fn edit(&mut self, path: &str, ops: &[EditOp]) -> Result<EditOutcome, HashlineError> {
        let raw = self.store.read(path)?;
        if is_binary(raw.as_bytes()) {
            return Err(HashlineError::BinaryOrNonUtf8File {
                path: path.to_string(),
            });
        }
        let state = FileState::from_text(&raw);
        let lines = state.lines.clone();

        let mut parsed: Vec<(usize, ResolvedOp)> = Vec::new();
        let mut auto_by_idx: HashMap<usize, Option<usize>> = HashMap::new();
        let mut auto_stripped_outcome: Option<usize> = None;
        for (idx, op) in ops.iter().enumerate() {
            let (r, auto) = resolve_op(op, &state, self.lenient)?;
            auto_by_idx.insert(idx, auto);
            for (s, e) in touched_range(&r) {
                if !self.fully_seen(path, s, e) {
                    return Err(HashlineError::NotSeen {
                        line: s,
                        start: s,
                        end: e,
                    });
                }
            }
            for (pi, (_, pr)) in parsed.iter().enumerate() {
                let (ps, pe) = pr.interval();
                let (s, e) = r.interval();
                if s <= pe && ps <= e {
                    return Err(HashlineError::OverlappingOperations {
                        ops: format!(
                            "op #{idx} [{s}..={e}] overlaps previous op #{pi} [{ps}..={pe}]"
                        ),
                    });
                }
            }
            parsed.push((idx, r));
        }

        let mut sorted = parsed.clone();
        sorted.sort_by(|a, b| {
            let (sa, ea) = a.1.interval();
            let (sb, eb) = b.1.interval();
            eb.cmp(&ea).then(sb.cmp(&sa))
        });

        let mut before = lines;
        let mut diff: Vec<String> = Vec::new();
        let mut applied_count = 0usize;
        let mut shifts: Vec<(isize, isize)> = Vec::new();

        for (idx, r) in sorted {
            if let Some(a) = auto_by_idx.get(&idx) {
                auto_stripped_outcome = *a;
            }
            match r {
                ResolvedOp::Replace {
                    start,
                    end,
                    content,
                } => {
                    for (n, l) in context_before(&before, start) {
                        diff.push(format!("  {}", format_line(n, &l)));
                    }
                    for (i, l) in before[start - 1..=end - 1].iter().enumerate() {
                        diff.push(format!("- {}", render_removed(start + i, l)));
                    }
                    for (i, c) in content.iter().enumerate() {
                        diff.push(format!("+ {}", format_line(start + i, c)));
                    }
                    for (n, l) in context_after(&before, end) {
                        diff.push(format!("  {}", format_line(n, &l)));
                    }
                    let delta = content.len() as isize - (end - start + 1) as isize;
                    shifts.push((end as isize, delta));
                    before.splice(start - 1..=end - 1, content);
                    applied_count += 1;
                }
                ResolvedOp::Delete { start, end } => {
                    for (n, l) in context_before(&before, start) {
                        diff.push(format!("  {}", format_line(n, &l)));
                    }
                    for (n, l) in before[start - 1..=end - 1].iter().enumerate() {
                        diff.push(format!("- {}", render_removed(start + n, l)));
                    }
                    for (n, l) in context_after(&before, end) {
                        diff.push(format!("  {}", format_line(n, &l)));
                    }
                    let delta = -((end - start + 1) as isize);
                    shifts.push((end as isize, delta));
                    before.splice(start - 1..=end - 1, std::iter::empty());
                    applied_count += 1;
                }
                ResolvedOp::InsertAfter {
                    target, content, ..
                } => {
                    let first_new = target + 1;
                    for (i, c) in content.iter().enumerate() {
                        diff.push(format!("+ {}", format_line(first_new + i, c)));
                    }
                    for (n, l) in context_before(&before, first_new) {
                        diff.push(format!("  {}", format_line(n, &l)));
                    }
                    shifts.push((target as isize, content.len() as isize));
                    before.splice(target..target, content);
                    applied_count += 1;
                }
                ResolvedOp::InsertBefore { target, content } => {
                    let first_new = target;
                    for (i, c) in content.iter().enumerate() {
                        diff.push(format!("+ {}", format_line(first_new + i, c)));
                    }
                    for (n, l) in context_before(&before, target) {
                        diff.push(format!("  {}", format_line(n, &l)));
                    }
                    shifts.push((target.saturating_sub(1) as isize, content.len() as isize));
                    before.splice(target - 1..target - 1, content);
                    applied_count += 1;
                }
            }
        }

        let text = FileState {
            lines: before,
            meta: state.meta,
        }
        .to_text();
        self.store.write(path, &text)?;
        if !shifts.is_empty()
            && let Some(ranges) = self.seen.get_mut(path)
        {
            for (boundary, delta) in shifts.iter() {
                if *delta == 0 {
                    continue;
                }
                for (s, e) in ranges.iter_mut() {
                    if (*e as isize) > *boundary {
                        let ns = (*s as isize) + delta;
                        let ne = (*e as isize) + delta;
                        *s = ns.max(0) as usize;
                        *e = ne.max(0) as usize;
                    }
                }
            }
        }
        for (_, r) in &parsed {
            let (s, e) = r.interval();
            self.mark_seen(path, s, e);
        }

        Ok(EditOutcome {
            path: path.to_string(),
            applied_count,
            diff,
            auto_stripped: auto_stripped_outcome,
        })
    }
}

fn inherit_indent(original: &str, lines: &mut [String]) {
    let indent: String = original
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    if indent.is_empty()
        || lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .any(|l| l.starts_with(' ') || l.starts_with('\t'))
    {
        return;
    }
    for line in lines.iter_mut() {
        if !line.is_empty() {
            *line = format!("{indent}{line}");
        }
    }
}

fn resolve_anchor_line(
    anchor: &Anchor,
    state: &FileState,
    lenient: bool,
) -> Result<usize, HashlineError> {
    let n = state.lines.len();
    if anchor.line < 1 || anchor.line > n {
        return Err(HashlineError::InvalidAnchor(format!(
            "line {} out of bounds (lines: 1..={n})",
            anchor.line
        )));
    }
    if anchor.hash.is_empty() {
        return Ok(anchor.line);
    }
    let actual = compute_line_hash(&state.lines[anchor.line - 1], anchor.line);
    if actual == anchor.hash {
        return Ok(anchor.line);
    }
    if !lenient {
        return Err(HashlineError::HashMismatch {
            line: anchor.line,
            expected: format!("{}#{}", anchor.line, actual),
            context: vec![format_line(anchor.line, &state.lines[anchor.line - 1])],
        });
    }
    let mut matches =
        (1..=n).filter(|line| compute_line_hash(&state.lines[line - 1], *line) == anchor.hash);
    match (matches.next(), matches.next()) {
        (Some(only), None) => Ok(only),
        _ => Ok(anchor.line),
    }
}

fn resolve_op(
    op: &EditOp,
    state: &FileState,
    lenient: bool,
) -> Result<(ResolvedOp, Option<usize>), HashlineError> {
    let n = state.lines.len();
    let parse = |raw: &str| {
        if lenient {
            parse_anchor_lenient(raw)
        } else {
            parse_anchor(raw)
        }
    };
    match op {
        EditOp::Replace {
            start,
            end,
            content,
        } => {
            let s = resolve_anchor_line(&parse(start)?, state, lenient)?;
            let e = match end {
                Some(end) => resolve_anchor_line(&parse(end)?, state, lenient)?,
                None => s,
            };
            if e < s {
                return Err(HashlineError::InvalidAnchor(format!(
                    "range start line {s} is after end line {e}"
                )));
            }
            let mut content = split_content_lines(&sanitize_content(content));
            if lenient && s == e {
                inherit_indent(&state.lines[s - 1], &mut content);
            }
            Ok((
                ResolvedOp::Replace {
                    start: s,
                    end: e,
                    content,
                },
                None,
            ))
        }
        EditOp::Delete { start, end } => {
            let s = resolve_anchor_line(&parse(start)?, state, lenient)?;
            let e = match end {
                Some(end) => resolve_anchor_line(&parse(end)?, state, lenient)?,
                None => s,
            };
            if e < s {
                return Err(HashlineError::InvalidAnchor(format!(
                    "range start line {s} is after end line {e}"
                )));
            }
            Ok((ResolvedOp::Delete { start: s, end: e }, None))
        }
        EditOp::InsertAfter { target, content } => {
            let t = resolve_anchor_line(&parse(target)?, state, lenient)?;
            let c = split_content_lines(&sanitize_content(content));
            let mut content = c;
            let mut auto_stripped = None;
            if should_strip_echo(&content, &state.lines[t - 1], false) {
                auto_stripped = Some(t);
                content.remove(0);
            }
            Ok((
                ResolvedOp::InsertAfter { target: t, content },
                auto_stripped,
            ))
        }
        EditOp::InsertBefore { target, content } => {
            let raw = parse(target)?;
            if raw.line < 1 || raw.line > n + 1 {
                return Err(HashlineError::InvalidAnchor(format!(
                    "target {target} out of bounds (lines: 1..={})",
                    n + 1
                )));
            }
            let c = split_content_lines(&sanitize_content(content));
            if c.is_empty() {
                return Err(HashlineError::InvalidAnchor(format!(
                    "insert_before with empty content at {target}"
                )));
            }
            let t = if raw.line > n {
                raw.line
            } else {
                resolve_anchor_line(&raw, state, lenient)?
            };
            let mut content = c;
            let mut auto_stripped = None;
            if t <= n && should_strip_echo(&content, &state.lines[t - 1], true) {
                auto_stripped = Some(t);
                content.pop();
            }
            Ok((
                ResolvedOp::InsertBefore { target: t, content },
                auto_stripped,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "fn main() {\n    let x = 42;\n}\n";

    fn setup() -> HashlineEditor<MemoryStore> {
        let mut e = HashlineEditor::<MemoryStore>::with_memory();
        e.store
            .files
            .insert("src/t.rs".to_string(), FILE.to_string());
        e.mark_seen("src/t.rs", 1, 3);
        e
    }

    #[test]
    fn hash_is_two_chars_from_alphabet_and_stable() {
        let h1 = compute_line_hash("fn main() {", 1);
        let h2 = compute_line_hash("fn main() {", 1);
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 2);
        let chars: Vec<char> = h1.chars().collect();
        for c in chars {
            assert!(
                HASH_ALPHABET.iter().any(|a| *a as char == c),
                "hash char {c} outside alphabet"
            );
        }
    }

    #[test]
    fn empty_lines_get_line_seeded_hash() {
        assert_ne!(compute_line_hash("", 1), compute_line_hash("", 2));
        assert_ne!(compute_line_hash("   ", 1), compute_line_hash("   ", 2));
    }

    #[test]
    fn c_hash_matches_the_rust_xxh32_reference() {
        // The hash now lives in C; keep a Rust reference implementation in
        // the test to prove the port is faithful for every shape.
        fn reference(content: &str, line_number: usize) -> String {
            let trimmed = content.trim_end_matches([' ', '\t', '\r']);
            let input = if trimmed.is_empty() {
                line_number.to_string()
            } else {
                trimmed.to_string()
            };
            let h = xxhash_rust::xxh32::xxh32(input.as_bytes(), HASH_SEED);
            let b = h as u8;
            format!(
                "{}{}",
                HASH_ALPHABET[(b >> 4) as usize] as char,
                HASH_ALPHABET[(b & 0x0f) as usize] as char
            )
        }
        let long = "x".repeat(300);
        for line_number in 1..=40 {
            for content in [
                "",
                " ",
                "fn main() {}",
                "let x = 1;   ",
                "// комментарий",
                "日本語のテキスト",
                long.as_str(),
                "\ttabbed\t",
            ] {
                assert_eq!(
                    compute_line_hash(content, line_number),
                    reference(content, line_number),
                    "line {line_number}: {content:?}"
                );
            }
        }
    }

    #[test]
    fn trailing_whitespace_normalized() {
        assert_eq!(
            compute_line_hash("let x = 1  ", 2),
            compute_line_hash("let x = 1", 2)
        );
    }

    #[test]
    fn format_and_parse_anchor_roundtrip() {
        let a = parse_anchor(&format_line(7, "let y = 1;")).unwrap();
        assert_eq!(a.line, 7);
        assert_eq!(a.hash.len(), 2);
    }

    #[test]
    fn strip_anchor_prefix_removes_echoed_tag() {
        assert_eq!(
            strip_anchor_prefix("2#ZP:    let y = 43;"),
            "    let y = 43;"
        );
        assert_eq!(strip_anchor_prefix("    let y = 43;"), "    let y = 43;");
        assert_eq!(strip_anchor_prefix("42:plain"), "42:plain");
    }

    #[test]
    fn sanitize_content_strips_prefixes_per_line() {
        assert_eq!(
            sanitize_content("1#ZP:let a = 1;\n2#VR:let b = 2;"),
            "let a = 1;\nlet b = 2;"
        );
    }

    #[test]
    fn file_meta_preserved() {
        let f = FileState::from_text("a\r\nb\r\n");
        assert_eq!(f.meta.line_ending, LineEnding::Crlf);
        assert!(f.meta.had_trailing_newline);
        assert_eq!(f.lines, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(f.to_text(), "a\r\nb\r\n");

        let f2 = FileState::from_text("\u{FEFF}a\n");
        assert!(f2.meta.has_utf8_bom);
        assert_eq!(f2.to_text(), "\u{FEFF}a\n");

        let f3 = FileState::from_text("a\nb");
        assert!(!f3.meta.had_trailing_newline);
        assert_eq!(f3.to_text(), "a\nb");
    }

    #[test]
    fn lenient_anchor_forms() {
        assert_eq!(
            parse_anchor_lenient("42").unwrap(),
            Anchor {
                line: 42,
                hash: String::new()
            }
        );
        assert_eq!(
            parse_anchor_lenient("42#BX").unwrap(),
            Anchor {
                line: 42,
                hash: "BX".to_string()
            }
        );
        assert_eq!(parse_anchor_lenient(" 7# ").unwrap().line, 7);
        assert!(parse_anchor_lenient("five").is_err());
        assert!(parse_anchor_lenient("#BX").is_err());
    }

    #[test]
    fn lenient_accepts_bare_line_number_and_stale_hash() {
        let mut e = setup();
        e.set_lenient(true);
        let bare = EditOp::Replace {
            start: "2".to_string(),
            end: None,
            content: "    let y = 43;".to_string(),
        };
        e.edit("src/t.rs", &[bare]).unwrap();
        assert_eq!(
            e.store.files["src/t.rs"],
            "fn main() {\n    let y = 43;\n}\n"
        );

        let stale = EditOp::Replace {
            start: "2#ZZ".to_string(),
            end: None,
            content: "    let z = 1;".to_string(),
        };
        e.edit("src/t.rs", &[stale]).unwrap();
        assert_eq!(
            e.store.files["src/t.rs"],
            "fn main() {\n    let z = 1;\n}\n"
        );
    }

    #[test]
    fn lenient_relocates_a_unique_stale_hash() {
        let file = "alpha\nbeta\ngamma\n";
        let mut e = HashlineEditor::<MemoryStore>::with_memory();
        e.store
            .files
            .insert("src/u.rs".to_string(), file.to_string());
        e.mark_seen("src/u.rs", 1, 3);
        e.set_lenient(true);
        let beta = compute_line_hash("beta", 2);
        let op = EditOp::Replace {
            start: format!("1#{beta}"),
            end: None,
            content: "BETA".to_string(),
        };
        e.edit("src/u.rs", &[op]).unwrap();
        assert_eq!(e.store.files["src/u.rs"], "alpha\nBETA\ngamma\n");
    }

    #[test]
    fn lenient_single_line_replace_inherits_indentation() {
        let mut e = setup();
        e.set_lenient(true);
        let op = EditOp::Replace {
            start: "2".to_string(),
            end: None,
            content: "let y = 43;".to_string(),
        };
        e.edit("src/t.rs", &[op]).unwrap();
        assert_eq!(
            e.store.files["src/t.rs"],
            "fn main() {\n    let y = 43;\n}\n"
        );

        let two = EditOp::Replace {
            start: "2".to_string(),
            end: Some("2".to_string()),
            content: "line one\nline two".to_string(),
        };
        e.edit("src/t.rs", &[two]).unwrap();
        assert_eq!(
            e.store.files["src/t.rs"],
            "fn main() {\n    line one\n    line two\n}\n"
        );

        let nested = EditOp::Replace {
            start: "2".to_string(),
            end: Some("3".to_string()),
            content: "if ready:\n    run()".to_string(),
        };
        e.edit("src/t.rs", &[nested]).unwrap();
        assert_eq!(
            e.store.files["src/t.rs"],
            "fn main() {\nif ready:\n    run()\n}\n"
        );
    }

    #[test]
    fn strict_mode_still_rejects_bare_numbers() {
        let mut e = setup();
        let op = EditOp::Replace {
            start: "2".to_string(),
            end: None,
            content: "x".to_string(),
        };
        assert!(matches!(
            e.edit("src/t.rs", &[op]),
            Err(HashlineError::InvalidAnchor(_))
        ));
        assert_eq!(e.store.files["src/t.rs"], FILE);
    }

    #[test]
    fn binary_detection() {
        assert!(is_binary(b"abc\x00def"));
        assert!(is_binary(b"\xff\xfe\xfa"));
        assert!(!is_binary(b"fn main() {}"));
    }

    #[test]
    fn replace_applies_and_returns_diff() {
        let mut e = setup();
        let l2 = format_line(2, "    let x = 42;");
        let op = EditOp::Replace {
            start: l2.clone(),
            end: Some(l2.clone()),
            content: "    let y = 43;".to_string(),
        };
        let out = e.edit("src/t.rs", &[op]).unwrap();
        assert_eq!(out.applied_count, 1);
        assert_eq!(
            e.store.files["src/t.rs"],
            "fn main() {\n    let y = 43;\n}\n"
        );
        assert!(out.diff.iter().any(|d| d.starts_with("- ")));
        assert!(out.diff.iter().any(|d| d.starts_with("+ ")));
    }

    #[test]
    fn hash_mismatch_returns_context() {
        let mut e = setup();
        let bad = "1#ZZ";
        let op = EditOp::Replace {
            start: bad.into(),
            end: Some(bad.into()),
            content: "fn main() {".to_string(),
        };
        let err = e.edit("src/t.rs", &[op]).unwrap_err();
        assert!(err.to_string().contains("Hash mismatch at line 1"));
    }

    #[test]
    fn not_seen_blocks_unread_range() {
        let mut e = HashlineEditor::<MemoryStore>::with_memory();
        e.store
            .files
            .insert("src/t.rs".to_string(), FILE.to_string());
        e.mark_seen("src/t.rs", 1, 1);
        let l2 = format_line(2, "    let x = 42;");
        let op = EditOp::Replace {
            start: l2.clone(),
            end: Some(l2.clone()),
            content: "x".to_string(),
        };
        assert!(matches!(
            e.edit("src/t.rs", &[op]),
            Err(HashlineError::NotSeen { .. })
        ));
    }

    #[test]
    fn seen_lines_shift_after_successful_edit() {
        let mut e = HashlineEditor::<MemoryStore>::with_memory();
        let mut content = String::new();
        for i in 1..=30 {
            content.push_str(&format!("line {i} content\n"));
        }
        e.store.files.insert("src/t.rs".to_string(), content);
        e.mark_seen("src/t.rs", 1, 20);

        let ins = EditOp::InsertAfter {
            target: format_line(10, "line 10 content"),
            content: "new1\nnew2\nnew3\nnew4\nnew5".to_string(),
        };
        let out = e.edit("src/t.rs", &[ins]).unwrap();
        assert_eq!(out.applied_count, 1);

        let l25 = format_line(25, "line 20 content");
        let rep = EditOp::Replace {
            start: l25.clone(),
            end: Some(l25.clone()),
            content: "line 20 content v2".to_string(),
        };
        let out2 = e.edit("src/t.rs", &[rep]).unwrap();
        assert_eq!(out2.applied_count, 1);
    }

    #[test]
    fn overlapping_ops_rejected() {
        let mut e = setup();
        let l2 = format_line(2, "    let x = 42;");
        let a = EditOp::Replace {
            start: l2.clone(),
            end: Some(l2.clone()),
            content: "a".to_string(),
        };
        let b = EditOp::Replace {
            start: l2.clone(),
            end: Some(l2.clone()),
            content: "b".to_string(),
        };
        assert!(matches!(
            e.edit("src/t.rs", &[a, b]),
            Err(HashlineError::OverlappingOperations { .. })
        ));
    }

    #[test]
    fn insert_after_strips_echoed_anchor_line() {
        let mut e = setup();
        let l2 = format_line(2, "    let x = 42;");
        let op = EditOp::InsertAfter {
            target: l2,
            content: format!("2#ZP:{}\n    let y = 43;", "    let x = 42;"),
        };
        let out = e.edit("src/t.rs", &[op]).unwrap();
        assert_eq!(out.auto_stripped, Some(2));
        assert_eq!(
            e.store.files["src/t.rs"],
            "fn main() {\n    let x = 42;\n    let y = 43;\n}\n"
        );
    }

    #[test]
    fn test_echo_strip_preserves_closing_brace() {
        let mut e = HashlineEditor::<MemoryStore>::with_memory();
        e.store
            .files
            .insert("src/t.rs".to_string(), FILE.to_string());
        e.mark_seen("src/t.rs", 1, 3);
        let l3 = format_line(3, "}");
        let op = EditOp::InsertAfter {
            target: l3,
            content: "}\nfn helper() {}".to_string(),
        };
        let out = e.edit("src/t.rs", &[op]).unwrap();
        assert_eq!(out.auto_stripped, None);
        assert_eq!(
            e.store.files["src/t.rs"],
            "fn main() {\n    let x = 42;\n}\n}\nfn helper() {}\n"
        );
    }

    #[test]
    fn test_sanitizer_does_not_mangle_single_pipe_expression() {
        assert_eq!(sanitize_content("10|flag"), "10|flag");
        assert_eq!(
            sanitize_content("    0x01\n    12|mask"),
            "    0x01\n    12|mask"
        );
        assert_eq!(sanitize_content("10|alpha\n11|beta"), "alpha\nbeta");
    }

    #[test]
    fn replace_without_end_edits_single_line() {
        let mut e = setup();
        let l2 = format_line(2, "    let x = 42;");
        let op: EditOp = serde_json::from_value(serde_json::json!({
            "op": "replace",
            "start": l2,
            "content": "    let y = 43;"
        }))
        .unwrap();
        assert!(matches!(op, EditOp::Replace { end: None, .. }));
        let out = e.edit("src/t.rs", &[op]).unwrap();
        assert_eq!(out.applied_count, 1);
        assert_eq!(
            e.store.files["src/t.rs"],
            "fn main() {\n    let y = 43;\n}\n"
        );
    }

    #[test]
    fn replace_accepts_target_alias_for_start() {
        let op: EditOp = serde_json::from_value(serde_json::json!({
            "op": "replace",
            "target": "2#NY",
            "content": "new line"
        }))
        .unwrap();
        match op {
            EditOp::Replace { start, end, .. } => {
                assert_eq!(start, "2#NY");
                assert_eq!(end, None);
            }
            other => panic!("unexpected op: {other:?}"),
        }
    }

    #[test]
    fn numeric_anchor_gets_readable_error() {
        let err = serde_json::from_value::<EditOp>(serde_json::json!({
            "op": "replace",
            "start": 2,
            "end": "2#NY",
            "content": "new line"
        }))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("expected a string like \"2#NY\" taken from read"),
            "{err}"
        );
        assert!(err.contains("got 2"), "{err}");
    }

    #[test]
    fn insert_before_and_delete_work() {
        let mut e = setup();
        let l2 = format_line(2, "    let x = 42;");
        let ins = EditOp::InsertBefore {
            target: l2,
            content: "    let z = 44;".to_string(),
        };
        e.edit("src/t.rs", &[ins]).unwrap();
        assert_eq!(
            e.store.files["src/t.rs"],
            "fn main() {\n    let z = 44;\n    let x = 42;\n}\n"
        );

        let del = EditOp::Delete {
            start: format_line(2, "    let z = 44;"),
            end: Some(format_line(2, "    let z = 44;")),
        };
        let out = e.edit("src/t.rs", &[del]).unwrap();
        assert_eq!(out.applied_count, 1);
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
    fn insert_before_many_lines_numbers_diff_without_underflow() {
        let mut e = HashlineEditor::<MemoryStore>::with_memory();
        e.store
            .files
            .insert("f.txt".to_string(), "one\ntwo\n".to_string());
        e.mark_seen("f.txt", 1, 2);
        let out = e
            .edit(
                "f.txt",
                &[EditOp::InsertBefore {
                    target: format_line(1, "one"),
                    content: "a\nb\nc".to_string(),
                }],
            )
            .unwrap();
        assert_eq!(e.store.files["f.txt"], "a\nb\nc\none\ntwo\n");
        assert!(
            out.diff.iter().any(|line| line.starts_with("+ 1#")),
            "{:?}",
            out.diff
        );
        assert!(
            out.diff.iter().any(|line| line.starts_with("+ 3#")),
            "{:?}",
            out.diff
        );
    }

    #[test]
    fn fuzz_anchor_parsing_and_sanitize_never_panic() {
        let pieces = [
            "0",
            "1",
            "42",
            "999999999999999999999999",
            "-1",
            "#",
            "##",
            "#ZP",
            "7#",
            "7#Z",
            "7#ZP",
            "7#ZZ",
            "7#ZP:content",
            "1#ZP:",
            " 3#AB ",
            "1|line",
            "2|line",
            "1#AB:2#CD:x",
            "\r\n",
            "\n",
            "\t",
            "Привет",
            "\u{FEFF}",
            "\u{0}",
            "abc",
            ":",
            "|",
        ];
        let mut rng = FuzzRng(0xA409_3822_299F_31D0);
        for _ in 0..500 {
            let count = rng.below(12);
            let mut input = String::new();
            for _ in 0..count {
                input.push_str(pieces[rng.below(pieces.len())]);
            }
            let _ = parse_anchor_lenient(&input);
            let _ = parse_anchor(&input);
            let _ = strip_anchor_prefix(&input);
            let _ = sanitize_content(&input);
            let _ = FileState::from_text(&input).to_text();
        }
    }

    #[test]
    fn fuzz_random_edits_never_panic_and_failed_edits_are_atomic() {
        let mut rng = FuzzRng(0x082E_FA98_EC4E_6C89);
        for case in 0..250 {
            let line_count = rng.below(8);
            let mut file = String::new();
            for index in 0..line_count {
                file.push_str(&format!("line {case} {index} v{}\n", rng.below(10)));
            }
            let original = file.clone();
            let mut editor = HashlineEditor::<MemoryStore>::with_memory();
            editor.store.files.insert("f.txt".to_string(), file.clone());
            let state = FileState::from_text(&file);
            let lines = state.lines.len();
            if lines > 0 {
                editor.mark_seen("f.txt", 1, lines);
            }
            editor.set_lenient(rng.below(2) == 0);

            let op_count = rng.below(4);
            let mut ops = Vec::new();
            let random_anchor = |rng: &mut FuzzRng, lines: usize, state: &FileState| -> String {
                if lines == 0 {
                    return "1#ZP".to_string();
                }
                let line = 1 + rng.below(lines);
                match rng.below(5) {
                    0 => line.to_string(),
                    1 => format!(
                        "{}#{}",
                        line,
                        compute_line_hash(&state.lines[line - 1], line)
                    ),
                    2 => format!("{line}#ZZ"),
                    3 => format!("{}#", line),
                    4 => match rng.below(4) {
                        0 => "garbage".to_string(),
                        1 => "0#ZP".to_string(),
                        2 => format!("{}#ZP", lines + 5),
                        _ => "99999999999999999999999#AB".to_string(),
                    },
                    _ => unreachable!(),
                }
            };
            for _ in 0..op_count {
                let anchor = random_anchor(&mut rng, lines, &state);
                let content = match rng.below(5) {
                    0 => String::new(),
                    1 => "x".to_string(),
                    2 => "one\ntwo".to_string(),
                    3 => "1#ZP:echoed".to_string(),
                    _ => format!("value {}", rng.below(50)),
                };
                let op = match rng.below(4) {
                    0 => {
                        let end = if rng.below(2) == 0 {
                            None
                        } else {
                            Some(random_anchor(&mut rng, lines, &state))
                        };
                        EditOp::Replace {
                            start: anchor,
                            end,
                            content,
                        }
                    }
                    1 => EditOp::InsertAfter {
                        target: anchor,
                        content,
                    },
                    2 => EditOp::InsertBefore {
                        target: anchor,
                        content,
                    },
                    _ => {
                        let end = if rng.below(2) == 0 {
                            None
                        } else {
                            Some(random_anchor(&mut rng, lines, &state))
                        };
                        EditOp::Delete { start: anchor, end }
                    }
                };
                ops.push(op);
            }
            match editor.edit("f.txt", &ops) {
                Ok(outcome) => {
                    assert!(outcome.applied_count <= ops.len());
                    assert!(editor.store.files.contains_key("f.txt"));
                }
                Err(_) => {
                    assert_eq!(
                        editor.store.files.get("f.txt").map(String::as_str),
                        Some(original.as_str()),
                        "failed edit mutated file in case {case}"
                    );
                }
            }
        }
    }
}
