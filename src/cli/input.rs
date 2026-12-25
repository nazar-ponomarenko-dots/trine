//! Line editor and prompt history for the classic CLI.
//!
//! Pure state machine: key handling, history navigation, multiline editing and
//! completion are testable without a terminal. The terminal reader lives in
//! `term.rs`; the renderer lives in `cli.rs`.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const MAX_HISTORY_LOADED: usize = 500;
const MAX_HISTORY_TEXT: usize = 32_000;
const MAX_HISTORY_BYTES: u64 = 512 * 1024;
const MAX_COMPLETIONS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Newline,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    WordLeft,
    WordRight,
    DeleteWordBack,
    Tab,
    Esc,
    CtrlC,
    CtrlD,
    CtrlU,
    CtrlK,
    CtrlW,
    CtrlA,
    CtrlE,
    CtrlL,
    Paste(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Key(Key),
    Line(String),
    Eof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorAction {
    None,
    Submit(String),
    Interrupt,
    Eof,
    ClearScreen,
}

struct Completion {
    start: usize,
    end: usize,
    items: Vec<String>,
    index: usize,
}

pub struct LineEditor {
    buffer: String,
    cursor: usize,
    history: Vec<String>,
    history_index: Option<usize>,
    draft: String,
    completion: Option<Completion>,
}

impl LineEditor {
    pub fn new(history: Vec<String>) -> Self {
        Self {
            buffer: String::new(),
            cursor: 0,
            history,
            history_index: None,
            draft: String::new(),
            completion: None,
        }
    }

    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
        self.cursor = 0;
        self.history_index = None;
        self.draft.clear();
        self.completion = None;
    }

    pub fn set_buffer(&mut self, text: &str) {
        self.buffer = text.to_string();
        self.cursor = self.buffer.len();
        self.history_index = None;
        self.completion = None;
    }

    fn insert_text(&mut self, text: &str) {
        self.buffer.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.completion = None;
    }

    fn prev_boundary(&self, index: usize) -> usize {
        if index == 0 {
            return 0;
        }
        let mut i = index - 1;
        while i > 0 && !self.buffer.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    fn next_boundary(&self, index: usize) -> usize {
        if index >= self.buffer.len() {
            return self.buffer.len();
        }
        let mut i = index + 1;
        while i < self.buffer.len() && !self.buffer.is_char_boundary(i) {
            i += 1;
        }
        i
    }

    fn line_start(&self) -> usize {
        self.buffer[..self.cursor]
            .rfind('\n')
            .map(|index| index + 1)
            .unwrap_or(0)
    }

    fn line_end(&self) -> usize {
        self.buffer[self.cursor..]
            .find('\n')
            .map(|offset| self.cursor + offset)
            .unwrap_or(self.buffer.len())
    }

    fn word_left(&self) -> usize {
        let mut i = self.cursor;
        while i > 0 {
            let prev = self.prev_boundary(i);
            let ch = self.buffer[prev..].chars().next().unwrap_or(' ');
            if !ch.is_whitespace() {
                break;
            }
            i = prev;
        }
        while i > 0 {
            let prev = self.prev_boundary(i);
            let ch = self.buffer[prev..].chars().next().unwrap_or(' ');
            if ch.is_whitespace() {
                break;
            }
            i = prev;
        }
        i
    }

    fn word_right(&self) -> usize {
        let mut i = self.cursor;
        let len = self.buffer.len();
        while i < len {
            let ch = self.buffer[i..].chars().next().unwrap_or(' ');
            if !ch.is_whitespace() {
                break;
            }
            i = self.next_boundary(i);
        }
        while i < len {
            let ch = self.buffer[i..].chars().next().unwrap_or(' ');
            if ch.is_whitespace() {
                break;
            }
            i = self.next_boundary(i);
        }
        i
    }

    fn replace_completion(&mut self, item: &str, start: usize, end: usize) -> usize {
        self.buffer.replace_range(start..end, item);
        let new_end = start + item.len();
        self.cursor = new_end;
        new_end
    }

    fn complete(&mut self, commands: &[&str], workspace: &Path) -> bool {
        if let Some(completion) = &mut self.completion {
            // Cycle through the current candidate set when the user presses
            // Tab again without changing the buffer.
            if completion.end <= self.buffer.len() && self.cursor == completion.end {
                completion.index = (completion.index + 1) % completion.items.len();
                let item = completion.items[completion.index].clone();
                let start = completion.start;
                let old_end = completion.end;
                self.buffer.replace_range(start..old_end, &item);
                let new_end = start + item.len();
                self.cursor = new_end;
                if let Some(active) = &mut self.completion {
                    active.end = new_end;
                }
                return true;
            }
        }
        let start = self.buffer[..self.cursor]
            .rfind(|ch: char| ch.is_whitespace())
            .map(|index| index + 1)
            .unwrap_or(0);
        let token = self.buffer[start..self.cursor].to_string();
        if token.is_empty() {
            return false;
        }
        let first_word = self.buffer[..start].trim().is_empty();
        let (items, add_space) = if first_word && token.starts_with('/') {
            let exact = commands.iter().any(|command| *command == token);
            (
                commands
                    .iter()
                    .filter(|command| {
                        if exact {
                            **command == token
                        } else {
                            command.starts_with(&token)
                        }
                    })
                    .map(|command| (*command).to_string())
                    .collect::<Vec<_>>(),
                true,
            )
        } else {
            (complete_path(&token, workspace), false)
        };
        if items.is_empty() {
            return false;
        }
        let mut items = items;
        items.sort();
        items.dedup();
        items.truncate(MAX_COMPLETIONS);
        let single = items.len() == 1;
        let item = if single && add_space && !items[0].ends_with('/') {
            format!("{} ", items[0])
        } else {
            items[0].clone()
        };
        let new_end = self.replace_completion(&item, start, self.cursor);
        if items.len() > 1 {
            self.completion = Some(Completion {
                start,
                end: new_end,
                items,
                index: 0,
            });
        }
        true
    }

    fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_index {
            None => {
                self.draft = self.buffer.clone();
                Some(self.history.len() - 1)
            }
            Some(0) => Some(0),
            Some(index) => Some(index - 1),
        };
        if let Some(index) = next {
            self.history_index = Some(index);
            self.buffer = self.history[index].clone();
            self.cursor = self.buffer.len();
            self.completion = None;
        }
    }

    fn history_down(&mut self) {
        let Some(index) = self.history_index else {
            return;
        };
        if index + 1 < self.history.len() {
            let next = index + 1;
            self.history_index = Some(next);
            self.buffer = self.history[next].clone();
            self.cursor = self.buffer.len();
        } else {
            self.history_index = None;
            self.buffer = self.draft.clone();
            self.cursor = self.buffer.len();
        }
        self.completion = None;
    }

    pub fn handle_key(&mut self, key: Key, commands: &[&str], workspace: &Path) -> EditorAction {
        match key {
            Key::Char(ch) => self.insert_text(&ch.to_string()),
            Key::Paste(text) => {
                let clean = sanitize_paste(&text);
                if !clean.is_empty() {
                    self.insert_text(&clean);
                }
            }
            Key::Enter => {
                let text = self.buffer.trim_end().to_string();
                if text.trim().is_empty() {
                    self.clear();
                    return EditorAction::None;
                }
                let persist = !text.trim_start().starts_with('/');
                if persist && self.history.last().is_none_or(|last| last != &text) {
                    self.history.push(text.clone());
                }
                self.clear();
                return EditorAction::Submit(text);
            }
            Key::Newline => self.insert_text("\n"),
            Key::Backspace => {
                if self.cursor > 0 {
                    let prev = self.prev_boundary(self.cursor);
                    self.buffer.replace_range(prev..self.cursor, "");
                    self.cursor = prev;
                    self.completion = None;
                }
            }
            Key::Delete => {
                let next = self.next_boundary(self.cursor);
                if next > self.cursor {
                    self.buffer.replace_range(self.cursor..next, "");
                    self.completion = None;
                }
            }
            Key::Left => self.cursor = self.prev_boundary(self.cursor),
            Key::Right => self.cursor = self.next_boundary(self.cursor),
            Key::Up => self.history_up(),
            Key::Down => self.history_down(),
            Key::Home | Key::CtrlA => self.cursor = self.line_start(),
            Key::End | Key::CtrlE => self.cursor = self.line_end(),
            Key::WordLeft => self.cursor = self.word_left(),
            Key::WordRight => self.cursor = self.word_right(),
            Key::DeleteWordBack => {
                let start = self.word_left();
                if start < self.cursor {
                    self.buffer.replace_range(start..self.cursor, "");
                    self.cursor = start;
                    self.completion = None;
                }
            }
            Key::CtrlU => {
                let start = self.line_start();
                if start < self.cursor {
                    self.buffer.replace_range(start..self.cursor, "");
                    self.cursor = start;
                    self.completion = None;
                }
            }
            Key::CtrlK => {
                let end = self.line_end();
                if end > self.cursor {
                    self.buffer.replace_range(self.cursor..end, "");
                    self.completion = None;
                }
            }
            Key::CtrlW => {
                let start = self.word_left();
                if start < self.cursor {
                    self.buffer.replace_range(start..self.cursor, "");
                    self.cursor = start;
                    self.completion = None;
                }
            }
            Key::Tab => {
                let _ = self.complete(commands, workspace);
            }
            Key::Esc => {
                if self.completion.take().is_some() {
                    return EditorAction::None;
                }
                return EditorAction::Interrupt;
            }
            Key::CtrlC => return EditorAction::Interrupt,
            Key::CtrlD => {
                if self.buffer.is_empty() {
                    return EditorAction::Eof;
                }
                let next = self.next_boundary(self.cursor);
                if next > self.cursor {
                    self.buffer.replace_range(self.cursor..next, "");
                    self.completion = None;
                }
            }
            Key::CtrlL => return EditorAction::ClearScreen,
        }
        EditorAction::None
    }
}

/// Replace control bytes that could inject terminal sequences, normalize line
/// endings and expand tabs to four spaces.
pub fn sanitize_paste(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

fn complete_path(token: &str, workspace: &Path) -> Vec<String> {
    let (dir_part, file_part) = match token.rfind('/') {
        Some(index) => (&token[..=index], &token[index + 1..]),
        None => ("", token),
    };
    let dir = if let Some(rest) = dir_part.strip_prefix("~/") {
        match std::env::var_os("HOME") {
            Some(home) => PathBuf::from(home).join(rest),
            None => PathBuf::from(dir_part),
        }
    } else if dir_part.starts_with('/') {
        PathBuf::from(dir_part)
    } else {
        workspace.join(dir_part)
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(file_part) {
            continue;
        }
        if name.starts_with('.') && !file_part.starts_with('.') {
            continue;
        }
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        let mut candidate = format!("{dir_part}{name}");
        if is_dir {
            candidate.push('/');
        }
        out.push(candidate);
    }
    out
}

#[derive(Debug, Serialize, Deserialize)]
struct HistoryEntry {
    ts: u64,
    text: String,
}

pub fn history_path(workspace: &Path) -> PathBuf {
    workspace.join(".trine").join("history.jsonl")
}

pub fn load_history(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut lines: Vec<String> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<HistoryEntry>(line).ok())
        .map(|entry| entry.text)
        .filter(|text| !text.trim().is_empty())
        .collect();
    if lines.len() > MAX_HISTORY_LOADED {
        lines.drain(..lines.len() - MAX_HISTORY_LOADED);
    }
    lines
}

pub fn append_history(path: &Path, text: &str) {
    let text = text.trim_end();
    if text.trim().is_empty() || text.trim_start().starts_with('/') {
        return;
    }
    let truncated: String = text.chars().take(MAX_HISTORY_TEXT).collect();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let entry = HistoryEntry {
        ts,
        text: truncated,
    };
    if let Ok(line) = serde_json::to_string(&entry) {
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{line}");
            let _ = crate::core::secrets::restrict_file(path);
        }
    }
    trim_history_file(path);
}

fn trim_history_file(path: &Path) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() <= MAX_HISTORY_BYTES {
        return;
    }
    let mut lines = load_history(path);
    if lines.len() > MAX_HISTORY_LOADED / 2 {
        lines.drain(..lines.len() - MAX_HISTORY_LOADED / 2);
    }
    let body: String = lines
        .into_iter()
        .filter_map(|text| serde_json::to_string(&HistoryEntry { ts: 0, text }).ok())
        .map(|line| format!("{line}\n"))
        .collect();
    let tmp = path.with_extension("jsonl.tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = crate::core::secrets::restrict_file(&tmp);
        let _ = std::fs::rename(tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMANDS: &[&str] = &["/help", "/mode", "/model", "/models"];

    fn temp_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".trine")).unwrap();
        std::fs::write(dir.path().join("README.md"), "x").unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "x").unwrap();
        dir
    }

    fn type_text(editor: &mut LineEditor, text: &str, workspace: &Path) {
        for ch in text.chars() {
            editor.handle_key(Key::Char(ch), COMMANDS, workspace);
        }
    }

    #[test]
    fn edits_multiline_text_and_submits_trimmed_tail() {
        let ws = temp_workspace();
        let mut editor = LineEditor::new(Vec::new());
        type_text(&mut editor, "first line", ws.path());
        editor.handle_key(Key::Newline, COMMANDS, ws.path());
        type_text(&mut editor, "second line", ws.path());
        assert_eq!(editor.buffer(), "first line\nsecond line");
        // Backspace joins lines.
        editor.handle_key(Key::Left, COMMANDS, ws.path());
        for _ in 0..10 {
            editor.handle_key(Key::Left, COMMANDS, ws.path());
        }
        editor.handle_key(Key::Backspace, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), "first linesecond line");
        editor.handle_key(Key::End, COMMANDS, ws.path());
        let action = editor.handle_key(Key::Enter, COMMANDS, ws.path());
        assert_eq!(
            action,
            EditorAction::Submit("first linesecond line".to_string())
        );
        assert!(editor.is_empty());
    }

    #[test]
    fn accepts_multiline_paste_and_strips_control_sequences() {
        let ws = temp_workspace();
        let mut editor = LineEditor::new(Vec::new());
        editor.handle_key(
            Key::Paste("a\r\nb\x1b[31m\tc".to_string()),
            COMMANDS,
            ws.path(),
        );
        assert_eq!(editor.buffer(), "a\nb[31m    c");
        assert_eq!(sanitize_paste("x\x07y\r\nz\rw"), "xy\nz\nw");
    }

    #[test]
    fn history_navigation_preserves_draft_and_wraps() {
        let ws = temp_workspace();
        let mut editor = LineEditor::new(vec!["one".into(), "two".into()]);
        type_text(&mut editor, "draft", ws.path());
        editor.handle_key(Key::Up, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), "two");
        editor.handle_key(Key::Up, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), "one");
        editor.handle_key(Key::Up, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), "one");
        editor.handle_key(Key::Down, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), "two");
        editor.handle_key(Key::Down, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), "draft");
    }

    #[test]
    fn word_and_line_editing_shortcuts() {
        let ws = temp_workspace();
        let mut editor = LineEditor::new(Vec::new());
        type_text(&mut editor, "alpha beta gamma", ws.path());
        editor.handle_key(Key::Left, COMMANDS, ws.path());
        for _ in 0..15 {
            editor.handle_key(Key::Left, COMMANDS, ws.path());
        }
        editor.handle_key(Key::WordRight, COMMANDS, ws.path());
        editor.handle_key(Key::DeleteWordBack, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), " beta gamma");
        editor.handle_key(Key::End, COMMANDS, ws.path());
        editor.handle_key(Key::CtrlW, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), " beta ");
        editor.handle_key(Key::CtrlU, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), "");
    }

    #[test]
    fn tab_completes_commands_and_cycles_candidates() {
        let ws = temp_workspace();
        let mut editor = LineEditor::new(Vec::new());
        type_text(&mut editor, "/mod", ws.path());
        editor.handle_key(Key::Tab, COMMANDS, ws.path());
        let first = editor.buffer().to_string();
        assert!(first == "/mode" || first == "/model", "{first}");
        editor.handle_key(Key::Tab, COMMANDS, ws.path());
        assert_ne!(editor.buffer(), first);
        assert!(editor.buffer().starts_with("/mod"));
        editor.clear();
        type_text(&mut editor, "/mode", ws.path());
        editor.handle_key(Key::Tab, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), "/mode ");
    }

    #[test]
    fn tab_completes_paths_from_workspace() {
        let ws = temp_workspace();
        let mut editor = LineEditor::new(Vec::new());
        type_text(&mut editor, "read src/li", ws.path());
        editor.handle_key(Key::Tab, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), "read src/lib.rs");
    }

    #[test]
    fn tab_completes_paths_after_arguments_too() {
        let ws = temp_workspace();
        let mut editor = LineEditor::new(Vec::new());
        type_text(&mut editor, "read RE", ws.path());
        editor.handle_key(Key::Tab, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), "read README.md");
    }

    #[test]
    fn ctrl_d_is_eof_only_on_empty_line() {
        let ws = temp_workspace();
        let mut editor = LineEditor::new(Vec::new());
        assert_eq!(
            editor.handle_key(Key::CtrlD, COMMANDS, ws.path()),
            EditorAction::Eof
        );
        type_text(&mut editor, "abc", ws.path());
        editor.handle_key(Key::Home, COMMANDS, ws.path());
        assert_eq!(
            editor.handle_key(Key::CtrlD, COMMANDS, ws.path()),
            EditorAction::None
        );
        assert_eq!(editor.buffer(), "bc");
    }

    #[test]
    fn slash_commands_stay_out_of_history_and_set_buffer_works() {
        let ws = temp_workspace();
        let mut editor = LineEditor::new(Vec::new());
        type_text(
            &mut editor,
            "/provider-add name=x api_key=sk-secret",
            ws.path(),
        );
        let action = editor.handle_key(Key::Enter, COMMANDS, ws.path());
        assert!(matches!(action, EditorAction::Submit(_)));
        editor.handle_key(Key::Up, COMMANDS, ws.path());
        assert_eq!(editor.buffer(), "");
        editor.set_buffer("queued text");
        assert_eq!(editor.buffer(), "queued text");
        assert_eq!(editor.cursor(), "queued text".len());
    }

    #[test]
    fn history_file_roundtrip_uses_tui_format() {
        let ws = temp_workspace();
        let path = history_path(ws.path());
        append_history(&path, "first prompt");
        append_history(&path, "/ignored");
        append_history(&path, "second prompt");
        let loaded = load_history(&path);
        assert_eq!(loaded, vec!["first prompt", "second prompt"]);
        let raw = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
        assert!(value["ts"].is_u64());
        assert_eq!(value["text"], "first prompt");
    }
}
