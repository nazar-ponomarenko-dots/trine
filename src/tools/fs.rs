use std::path::{Component, Path, PathBuf};

use grep_regex::RegexMatcher;
use grep_searcher::sinks::Lossy;
use grep_searcher::{BinaryDetection, SearcherBuilder};
use ignore::WalkBuilder;

use crate::tools::hashline::{
    FileState, FileStore, HashlineEditor, HashlineError, SeenLines, format_line, format_read_slice,
};

pub const DEFAULT_READ_LIMIT: usize = 300;
pub const GLOB_LIMIT: usize = 500;
pub const GREP_LIMIT: usize = 100;

#[derive(Debug, thiserror::Error)]
pub enum FsError {
    #[error("path escapes workspace root: {0}")]
    PathEscape(String),
    #[error("file is binary or not valid UTF-8: {0}")]
    BinaryOrNonUtf8File(String),
    #[error("file already exists and is not empty: {path}. Use `edit` or pass `overwrite: true`.")]
    AlreadyExists { path: String },
    #[error("IO error on {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
}

impl From<HashlineError> for FsError {
    fn from(e: HashlineError) -> Self {
        FsError::Io {
            path: String::new(),
            source: std::io::Error::other(e.to_string()),
        }
    }
}

fn io_err(path: &str, source: std::io::Error) -> FsError {
    FsError::Io {
        path: path.to_string(),
        source,
    }
}

fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn resolve_workspace_path(root: &Path, user_path: &str) -> Result<PathBuf, FsError> {
    let root_canon = root
        .canonicalize()
        .map_err(|source| io_err(&root.display().to_string(), source))?;

    let joined = if Path::new(user_path).is_absolute() {
        lexical_clean(Path::new(user_path))
    } else {
        lexical_clean(&root_canon.join(user_path))
    };

    let resolved = match joined.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            let mut existing = joined.as_path();
            let mut suffix: Vec<std::ffi::OsString> = Vec::new();
            let base = loop {
                if let Ok(c) = existing.canonicalize() {
                    break c;
                }
                match existing.file_name() {
                    Some(name) => {
                        suffix.push(name.to_os_string());
                        existing = existing.parent().unwrap_or_else(|| Path::new("/"));
                    }
                    None => break existing.to_path_buf(),
                }
            };
            let mut p = base;
            for part in suffix.into_iter().rev() {
                p.push(part);
            }
            lexical_clean(&p)
        }
    };

    if !resolved.starts_with(&root_canon) {
        return Err(FsError::PathEscape(user_path.to_string()));
    }
    Ok(resolved)
}

const SKIPPED_DIRS: [&str; 4] = [".git", ".trine", "target", "node_modules"];

fn is_skipped_path(path: &Path, base: &Path) -> bool {
    let rel = path.strip_prefix(base).unwrap_or(path);
    rel.components().any(|component| match component {
        Component::Normal(name) => name
            .to_str()
            .is_some_and(|name| SKIPPED_DIRS.contains(&name)),
        _ => false,
    })
}

pub fn rel_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(_) => path.to_string_lossy().to_string(),
    }
}

#[derive(Debug, Clone)]
pub struct FsStore;

impl FileStore for FsStore {
    fn read(&self, path: &str) -> Result<String, HashlineError> {
        match std::fs::read_to_string(path) {
            Ok(t) => Ok(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(_) => Err(HashlineError::BinaryOrNonUtf8File {
                path: path.to_string(),
            }),
        }
    }

    fn write(&mut self, path: &str, text: &str) -> Result<(), HashlineError> {
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent).map_err(|_| HashlineError::BinaryOrNonUtf8File {
                path: path.to_string(),
            })?;
        }
        std::fs::write(path, text).map_err(|_| HashlineError::BinaryOrNonUtf8File {
            path: path.to_string(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct ReadOutput {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub total_lines: usize,
    pub body: String,
}

pub const OUTLINE_MIN_LINES: usize = 250;
pub const OUTLINE_HEAD_LINES: usize = 30;
pub const OUTLINE_MAX_SYMBOLS: usize = crate::core::context::OUTLINE_SYMBOL_CAP;

pub fn render_outline(
    outline: &crate::core::context::ContextSlice,
    rel: &str,
    state: &FileState,
    total: usize,
    goal: &str,
) -> Option<String> {
    let crate::core::context::ContextSlice::AstOutline { signatures, .. } = outline else {
        return None;
    };
    if signatures.is_empty() {
        return None;
    }
    let signatures =
        crate::core::context::rank_outline_signatures(signatures, goal, OUTLINE_MAX_SYMBOLS);
    let mut out = format!("--- {rel} (outline, {total} total lines) ---\n");
    for signature in &signatures {
        out.push_str(signature.trim_end());
        out.push('\n');
    }
    let head_end = total.min(OUTLINE_HEAD_LINES);
    out.push_str(&format!("\n--- {rel} (head) ---\n"));
    let mut line_no = 1;
    while line_no <= head_end {
        if let Some(line) = state.lines.get(line_no - 1) {
            out.push_str(&format_line(line_no, line));
            out.push('\n');
        }
        line_no += 1;
    }
    out.push_str(&format!(
        "[Outline mode: {total} total lines. Call read(path, start_line, limit) for exact lines or raw=true]\n"
    ));
    Some(out)
}

pub struct FsTools {
    pub root: PathBuf,
    pub seen: SeenLines,
    pub hashline_legacy: bool,
}

impl FsTools {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            seen: SeenLines::default(),
            hashline_legacy: false,
        }
    }

    pub fn set_hashline_legacy(&mut self, enable: bool) {
        self.hashline_legacy = enable;
    }

    fn resolve(&self, user_path: &str) -> Result<PathBuf, FsError> {
        resolve_workspace_path(&self.root, user_path)
    }

    fn rel(&self, path: &Path) -> String {
        rel_path(&self.resolve_root(), path)
    }

    fn resolve_root(&self) -> PathBuf {
        self.root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone())
    }

    pub fn read(
        &mut self,
        user_path: &str,
        start: Option<usize>,
        limit: Option<usize>,
    ) -> Result<ReadOutput, FsError> {
        self.read_with_outline(user_path, start, limit, None, "")
    }

    pub fn read_with_outline(
        &mut self,
        user_path: &str,
        start: Option<usize>,
        limit: Option<usize>,
        outline: Option<&crate::core::context::ContextSlice>,
        goal: &str,
    ) -> Result<ReadOutput, FsError> {
        let path = self.resolve(user_path)?;
        let rel = self.rel(&path);
        let text = std::fs::read_to_string(&path)
            .map_err(|_| FsError::BinaryOrNonUtf8File(rel.clone()))?;
        if crate::tools::hashline::is_binary(text.as_bytes()) {
            return Err(FsError::BinaryOrNonUtf8File(rel));
        }
        let state = FileState::from_text(&text);
        let total = state.lines.len();
        let limit = limit.unwrap_or(DEFAULT_READ_LIMIT).max(1);
        if total == 0 {
            return Ok(ReadOutput {
                path: rel.clone(),
                start_line: 0,
                end_line: 0,
                total_lines: 0,
                body: format!("--- {} (lines 0-0 of 0) ---\n", rel),
            });
        }
        if let (None, Some(outline)) = (start, outline)
            && total > OUTLINE_MIN_LINES
            && let Some(body) = render_outline(outline, &rel, &state, total, goal)
        {
            let head_end = total.min(OUTLINE_HEAD_LINES);
            self.seen.mark(&rel, 1, head_end);
            return Ok(ReadOutput {
                path: rel,
                start_line: 1,
                end_line: head_end,
                total_lines: total,
                body,
            });
        }
        let start = start.unwrap_or(1);
        let start_line = start.min(total);
        let end_line = start_line.saturating_add(limit - 1).min(total);
        self.seen.mark(&rel, start_line, end_line);
        let body = format_read_slice(&rel, &state.lines, start_line, end_line);
        Ok(ReadOutput {
            path: rel,
            start_line,
            end_line,
            total_lines: total,
            body,
        })
    }

    pub fn write(
        &mut self,
        user_path: &str,
        content: &str,
        overwrite: bool,
    ) -> Result<String, FsError> {
        let path = self.resolve(user_path)?;
        let rel = self.rel(&path);
        if path.exists() {
            let existing = std::fs::read_to_string(&path).unwrap_or_default();
            if !existing.is_empty() && !overwrite {
                return Err(FsError::AlreadyExists { path: rel });
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| io_err(&rel, source))?;
        }
        std::fs::write(&path, content).map_err(|source| io_err(&rel, source))?;
        self.seen.invalidate(&rel);
        Ok(format!("Wrote {} ({} bytes).", rel, content.len()))
    }

    pub fn edit(
        &mut self,
        user_path: &str,
        ops: &[crate::tools::hashline::EditOp],
    ) -> Result<crate::tools::hashline::EditOutcome, FsError> {
        let path = self.resolve(user_path)?;
        let rel = self.rel(&path);
        let abs = path.to_string_lossy().to_string();
        let mut editor = HashlineEditor::new(FsStore);
        editor.set_lenient(!self.hashline_legacy);
        let mut seen = self.seen.clone();
        seen.remap(&rel, &abs);
        editor.set_seen(&seen);
        let mut outcome = editor.edit(&abs, ops)?;
        let mut after = editor.seen_snapshot();
        after.remap(&abs, &rel);
        self.seen = after;
        outcome.path = rel;
        Ok(outcome)
    }

    pub fn glob(&self, pattern: &str) -> Result<Vec<String>, FsError> {
        let matcher = globset::Glob::new(pattern)
            .map_err(|e| {
                io_err(
                    pattern,
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, e),
                )
            })
            .map(|g| g.compile_matcher())?;
        let root = self.resolve_root();
        let filter_base = root.clone();
        let mut out = Vec::new();
        for entry in WalkBuilder::new(&root)
            .hidden(false)
            .follow_links(false)
            .ignore(false)
            .require_git(false)
            .filter_entry(move |entry| !is_skipped_path(entry.path(), &filter_base))
            .build()
            .flatten()
        {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let rel = rel_path(&root, p);
            if matcher.is_match(&rel) || matcher.is_match(p.file_name().map(Path::new).unwrap_or(p))
            {
                out.push(rel);
                if out.len() >= GLOB_LIMIT {
                    break;
                }
            }
        }
        out.sort();
        Ok(out)
    }

    pub fn grep(&self, pattern: &str, user_path: Option<&str>) -> Result<Vec<String>, FsError> {
        let matcher = RegexMatcher::new_line_matcher(pattern).map_err(|e| {
            io_err(
                pattern,
                std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()),
            )
        })?;
        let base = match user_path {
            Some(p) => self.resolve(p)?,
            None => self.root.clone(),
        };
        let root = self.root.clone();
        let mut out = Vec::new();
        let mut searcher = SearcherBuilder::new()
            .line_number(true)
            .binary_detection(BinaryDetection::quit(b'\x00'))
            .build();

        let filter_base = base.clone();
        'outer: for entry in WalkBuilder::new(&base)
            .hidden(false)
            .follow_links(false)
            .ignore(false)
            .require_git(false)
            .filter_entry(move |entry| !is_skipped_path(entry.path(), &filter_base))
            .build()
            .flatten()
        {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let rel = rel_path(&root, p);
            let mut hits: Vec<(u64, String)> = Vec::new();
            let _ = searcher.search_path(
                &matcher,
                p,
                Lossy(|lnum, line| {
                    hits.push((lnum, line.trim_end().to_string()));
                    Ok(true)
                }),
            );
            for (lnum, line) in hits {
                out.push(format!("{}:{}:{}", rel, lnum, line));
                if out.len() >= GREP_LIMIT {
                    break 'outer;
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::hashline::EditOp;

    #[test]
    fn path_traversal_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        assert!(matches!(
            resolve_workspace_path(&root, "../../etc/passwd"),
            Err(FsError::PathEscape(_))
        ));
        assert!(matches!(
            resolve_workspace_path(&root, "/etc/passwd"),
            Err(FsError::PathEscape(_))
        ));
        assert!(matches!(
            resolve_workspace_path(&root, "src/../../etc/passwd"),
            Err(FsError::PathEscape(_))
        ));
        let ok = resolve_workspace_path(&root, "src/main.rs").unwrap();
        assert!(ok.starts_with(root.canonicalize().unwrap()));
    }

    #[test]
    fn read_write_glob_grep() {
        let dir = tempfile::tempdir().unwrap();
        let mut tools = FsTools::new(dir.path());
        tools
            .write("src/a.rs", "fn main() {\n    println!(\"hi\");\n}\n", false)
            .unwrap();
        let r = tools.read("src/a.rs", None, None).unwrap();
        assert_eq!(
            r.body.lines().next().unwrap(),
            "--- src/a.rs (lines 1-3 of 3) ---"
        );
        assert!(r.body.contains("2#"));

        assert!(matches!(
            tools.write("src/a.rs", "x", false),
            Err(FsError::AlreadyExists { .. })
        ));
        tools.write("src/a.rs", "x", true).unwrap();

        let globs = tools.glob("**/*.rs").unwrap();
        assert_eq!(globs, vec!["src/a.rs".to_string()]);
    }

    #[test]
    fn glob_skips_trine_and_git_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let mut tools = FsTools::new(dir.path());
        tools.write("src/a.rs", "fn main() {}\n", false).unwrap();
        tools
            .write(".trine/sessions/s1.jsonl", "{\"role\":\"user\"}\n", false)
            .unwrap();
        tools
            .write(".trine/artifacts/out.log", "noise\n", false)
            .unwrap();
        tools.write(".git/config", "[core]\n", false).unwrap();

        let hits = tools.glob("*").unwrap();
        assert!(hits.contains(&"src/a.rs".to_string()), "{hits:?}");
        assert!(
            hits.iter().all(|hit| !hit.starts_with(".trine")),
            "{hits:?}"
        );
        assert!(hits.iter().all(|hit| !hit.starts_with(".git")), "{hits:?}");

        let read = tools.read(".trine/artifacts/out.log", None, None).unwrap();
        assert!(read.body.contains("noise"));
    }

    #[test]
    fn glob_and_grep_skip_target_and_node_modules() {
        let dir = tempfile::tempdir().unwrap();
        let mut tools = FsTools::new(dir.path());
        tools.write("src/a.rs", "fn main() {}\n", false).unwrap();
        tools
            .write("target/debug/build/out.rs", "artifacts\n", false)
            .unwrap();
        tools
            .write("node_modules/pkg/index.js", "module.exports = 1;\n", false)
            .unwrap();
        tools
            .write("tui/node_modules/left-pad/index.js", "x\n", false)
            .unwrap();

        let hits = tools.glob("*").unwrap();
        assert!(hits.contains(&"src/a.rs".to_string()), "{hits:?}");
        assert!(
            hits.iter().all(|hit| !hit.starts_with("target")),
            "{hits:?}"
        );
        assert!(
            hits.iter().all(|hit| !hit.contains("node_modules")),
            "{hits:?}"
        );

        let greps = tools.grep("x", None).unwrap();
        assert!(
            greps
                .iter()
                .all(|hit| !hit.contains("node_modules") && !hit.starts_with("target")),
            "{greps:?}"
        );
    }

    #[test]
    fn grep_respects_gitignore_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("ignored")).unwrap();
        std::fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
        std::fs::write(root.join("src/a.rs"), "needle\n").unwrap();
        std::fs::write(root.join("ignored/b.rs"), "needle\n").unwrap();
        let tools = FsTools::new(root);
        let hits = tools.grep("needle", None).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].starts_with("src/a.rs:1:"));
    }

    #[test]
    fn outline_renders_signatures_and_head_for_large_files() {
        let outline = crate::core::context::ContextSlice::AstOutline {
            path: "src/big.rs".to_string(),
            signatures: vec![
                "L1-300 pub fn alpha() {}".to_string(),
                "L310-350 pub struct Beta".to_string(),
            ],
        };
        let body = (1..=400)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let state = FileState::from_text(&body);
        let rendered =
            render_outline(&outline, "src/big.rs", &state, 400, "alpha").expect("outline");
        assert!(rendered.contains("L1-300 pub fn alpha()"), "{rendered}");
        assert!(rendered.contains("L310-350 pub struct Beta"), "{rendered}");
        assert!(rendered.contains("1#"), "head lines keep hashlines");
        assert!(rendered.contains("line 30"));
        assert!(!rendered.contains("line 31"));
        assert!(
            rendered.contains("[Outline mode: 400 total lines"),
            "{rendered}"
        );
    }

    #[test]
    fn large_file_read_falls_back_to_full_slice_without_outline() {
        let dir = tempfile::tempdir().unwrap();
        let mut tools = FsTools::new(dir.path());
        let body: String = (1..=400).map(|line| format!("line {line}\n")).collect();
        tools.write("big.txt", &body, false).unwrap();
        let full = tools
            .read_with_outline("big.txt", None, None, None, "")
            .unwrap();
        assert_eq!(
            (full.start_line, full.end_line, full.total_lines),
            (1, 300, 400)
        );
        let explicit = tools.read("big.txt", Some(5), Some(2)).unwrap();
        assert_eq!((explicit.start_line, explicit.end_line), (5, 6));
    }

    #[test]
    fn ast_outline_prioritizes_goal_matching_symbol_over_90_helpers() {
        let mut signatures: Vec<String> = (0..95)
            .map(|index| format!("L{}-{} fn helper_b_{index}()", index * 3 + 1, index * 3 + 2))
            .collect();
        signatures.push("L300-320 fn shipping_cost(weight: u32) -> u32".to_string());
        signatures.push("L330-340 struct Unrelated".to_string());
        let outline = crate::core::context::ContextSlice::AstOutline {
            path: "src/noisy_b.rs".to_string(),
            signatures,
        };
        let body = (1..=400)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let state = FileState::from_text(&body);
        let rendered = render_outline(
            &outline,
            "src/noisy_b.rs",
            &state,
            400,
            "fix shipping_cost in noisy_b.rs",
        )
        .expect("outline");

        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines.get(1).map(|line| line.trim()),
            Some("L300-320 fn shipping_cost(weight: u32) -> u32"),
            "goal symbol must be first: {rendered}"
        );
        assert!(
            rendered.contains("(+67 more symbols)") || rendered.contains("more symbols)"),
            "dropped symbols must be announced: {rendered}"
        );
        let shown = lines
            .iter()
            .filter(|line| line.contains("fn helper_b_"))
            .count();
        assert!(shown <= OUTLINE_MAX_SYMBOLS, "outline inflates: {shown}");
        assert!(
            shown < 30,
            "helpers must not crowd out the tail: {shown} helpers"
        );
    }

    #[test]
    fn read_then_edit_uses_seen_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mut tools = FsTools::new(dir.path());
        tools
            .write("f.rs", "line 1\nline 2\nline 3\n", false)
            .unwrap();
        let op_target = crate::tools::hashline::format_line(2, "line 2");
        let op = EditOp::Replace {
            start: op_target.clone(),
            end: Some(op_target),
            content: "line two".to_string(),
        };
        assert!(tools.edit("f.rs", std::slice::from_ref(&op)).is_err());
        let _ = tools.read("f.rs", None, None).unwrap();
        tools.edit("f.rs", &[op]).unwrap();
        let text = std::fs::read_to_string(dir.path().join("f.rs")).unwrap();
        assert!(text.contains("line two"));
    }
}
