use std::path::Path;

use serde_json::Value;

use crate::core::types::TodoItem;

const VALID_STATUSES: [&str; 4] = ["pending", "in_progress", "completed", "cancelled"];

fn safe_session_key(session: &str) -> String {
    session
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

fn todos_path(workspace: &Path, session: &str) -> std::path::PathBuf {
    let safe = safe_session_key(session);
    if safe.is_empty() {
        workspace.join(".trine/todos.json")
    } else {
        workspace.join(format!(".trine/todos_{safe}.json"))
    }
}

pub fn read_todos(workspace: &Path, session: &str) -> Vec<TodoItem> {
    let Ok(text) = std::fs::read_to_string(todos_path(workspace, session)) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn set_todos(workspace: &Path, session: &str, args: &Value) -> Result<String, String> {
    let items = args
        .get("todos")
        .and_then(Value::as_array)
        .ok_or("missing `todos` (array of {content, status})")?;
    let mut todos: Vec<TodoItem> = Vec::new();
    for item in items {
        let content = item
            .get("content")
            .and_then(Value::as_str)
            .ok_or("todo item missing `content`")?
            .trim()
            .to_string();
        if content.is_empty() {
            return Err("todo item with empty `content`".into());
        }
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| VALID_STATUSES.contains(s))
            .unwrap_or("pending");
        todos.push(TodoItem {
            content,
            status: status.to_string(),
        });
    }
    let path = todos_path(workspace, session);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let summary = summary(&todos);
    let json = serde_json::to_string_pretty(&todos).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())?;
    Ok(json!({ "summary": summary, "todos": todos }).to_string())
}

pub fn has_open(todos: &[TodoItem]) -> bool {
    todos
        .iter()
        .any(|t| t.status == "pending" || t.status == "in_progress")
}

pub fn render_prompt_block(todos: &[TodoItem]) -> String {
    let mut out = String::from(
        "\n\nCURRENT PLAN (persists across turns; maintain it with the `todo` tool):\n",
    );
    for (index, item) in todos.iter().enumerate() {
        let mark = match item.status.as_str() {
            "completed" => "[x]",
            "in_progress" => "[>]",
            "cancelled" => "[-]",
            _ => "[ ]",
        };
        out.push_str(&format!(
            "  {mark} {}. {}\n",
            index + 1,
            item.content.trim()
        ));
    }
    out.push_str(
        "Continue with the first non-completed item; update statuses with the todo tool as you go. \
         When every item is completed or cancelled, this block disappears from your context.\n",
    );
    out
}

fn summary(todos: &[TodoItem]) -> String {
    if todos.is_empty() {
        return "task list cleared".into();
    }
    let done = todos.iter().filter(|t| t.status == "completed").count();
    let active = todos.iter().filter(|t| t.status == "in_progress").count();
    format!(
        "{} todos: {done} completed, {active} in progress",
        todos.len()
    )
}

use serde_json::json;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_and_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let args = json!({"todos": [
            {"content": "read code", "status": "completed"},
            {"content": "patch bug", "status": "in_progress"},
            {"content": "verify", "status": "pending"}
        ]});
        let content = set_todos(dir.path(), "", &args).unwrap();
        assert!(content.contains("in progress"));
        let read = read_todos(dir.path(), "");
        assert_eq!(read.len(), 3);
        assert_eq!(read[0].status, "completed");
    }

    #[test]
    fn unknown_status_defaults_to_pending_and_empty_clears() {
        let dir = tempfile::tempdir().unwrap();
        let args = json!({"todos": [{"content": "x", "status": "weird"}]});
        set_todos(dir.path(), "", &args).unwrap();
        assert_eq!(read_todos(dir.path(), "")[0].status, "pending");
        set_todos(dir.path(), "", &json!({"todos": []})).unwrap();
        assert!(read_todos(dir.path(), "").is_empty());
    }

    #[test]
    fn todos_are_isolated_per_session() {
        let dir = tempfile::tempdir().unwrap();
        set_todos(
            dir.path(),
            "tui-1795",
            &json!({"todos": [{"content": "a", "status": "pending"}]}),
        )
        .unwrap();
        assert!(read_todos(dir.path(), "tui-2").is_empty());
        assert_eq!(read_todos(dir.path(), "tui-1795").len(), 1);
        assert!(dir.path().join(".trine/todos_tui-1795.json").exists());
        set_todos(
            dir.path(),
            "we/ird:id",
            &json!({"todos": [{"content": "c", "status": "pending"}]}),
        )
        .unwrap();
        assert!(dir.path().join(".trine/todos_weirdid.json").exists());

        set_todos(
            dir.path(),
            "",
            &json!({"todos": [{"content": "legacy", "status": "pending"}]}),
        )
        .unwrap();
        assert!(dir.path().join(".trine/todos.json").exists());
        assert!(read_todos(dir.path(), "tui-1795").len() == 1);
        assert!(read_todos(dir.path(), "").len() == 1);
    }
}
