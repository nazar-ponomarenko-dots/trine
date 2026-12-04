use std::path::Path;

const MAX_INSTRUCTIONS_BYTES: u64 = 256 * 1024;
const MAX_PARENTS: usize = 4;

pub const PLAN_SUFFIX: &str = "\n\nPLAN MODE is ACTIVE: read-only. The `edit` and `write` tools are \
     blocked; use read/grep/glob (and read-only bash) to explore. Present a concrete step-by-step \
     plan as your final message AND save it with the `todo` tool, so it persists into subsequent \
     turns and stays in your context until completed. The user will switch out of plan mode to \
     execute it.";

pub fn load_project_instructions(workspace: &Path) -> Option<String> {
    let mut dir = workspace.to_path_buf();
    for _ in 0..=MAX_PARENTS {
        for name in ["AGENTS.md", "CLAUDE.md"] {
            let file = dir.join(name);
            let Ok(meta) = std::fs::metadata(&file) else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_INSTRUCTIONS_BYTES {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&file) {
                let text = text.trim_end();
                if !text.is_empty() {
                    return Some(format!("\n\nPROJECT INSTRUCTIONS ({name}):\n{text}"));
                }
            }
        }
        dir = dir.parent()?.to_path_buf();
    }
    None
}

fn git_branch(workspace: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(workspace.to_str()?)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn env_block(workspace: &Path) -> String {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "?".into());
    let git = match git_branch(workspace) {
        Some(branch) => format!("repo, branch {branch}"),
        None => "not a git repo".to_string(),
    };
    let date = time::OffsetDateTime::now_utc().date();
    format!(
        "\n\nENVIRONMENT:\n- workspace: {}\n- cwd: {cwd}\n- git: {git}\n- platform: {}/{}\n- date: {date}",
        workspace.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

pub fn build_turn_prompt(workspace: &Path, plan_mode: bool, session: &str) -> String {
    build_turn_prompt_with(workspace, plan_mode, session, false)
}

pub fn build_turn_prompt_with(
    workspace: &Path,
    plan_mode: bool,
    session: &str,
    hashline_legacy: bool,
) -> String {
    let mut prompt =
        crate::modes::loop_basic::default_system_prompt_with(workspace, hashline_legacy);
    if plan_mode {
        prompt.push_str(PLAN_SUFFIX);
    }
    let todos = crate::tools::todo::read_todos(workspace, session);
    if crate::tools::todo::has_open(&todos) {
        prompt.push_str(&crate::tools::todo::render_prompt_block(&todos));
    }
    prompt
}

pub fn extract_summary(text: &str) -> Option<String> {
    for tag in ["summary", "trine_summary"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        if let Some(start) = text.rfind(&open) {
            let rest = &text[start + open.len()..];
            if let Some(end) = rest.find(&close) {
                let content = rest[..end].trim();
                if !content.is_empty() {
                    return Some(content.to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_md_wins_over_claude_md() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "agents rules").unwrap();
        std::fs::write(dir.path().join("CLAUDE.md"), "claude rules").unwrap();
        let text = load_project_instructions(dir.path()).unwrap();
        assert!(text.contains("agents rules"));
        assert!(!text.contains("claude rules"));
    }

    #[test]
    fn claude_md_is_fallback() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("CLAUDE.md"), "claude rules").unwrap();
        let text = load_project_instructions(dir.path()).unwrap();
        assert!(text.contains("claude rules"));
    }

    #[test]
    fn oversized_instructions_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let big = "x".repeat(300 * 1024);
        std::fs::write(dir.path().join("AGENTS.md"), big).unwrap();
        assert!(load_project_instructions(dir.path()).is_none());
    }

    #[test]
    fn parent_dir_instructions_are_found() {
        let parent = tempfile::tempdir().unwrap();
        std::fs::write(parent.path().join("AGENTS.md"), "parent rules").unwrap();
        let child = parent.path().join("sub/project");
        std::fs::create_dir_all(&child).unwrap();
        let text = load_project_instructions(&child).unwrap();
        assert!(text.contains("parent rules"));
    }

    #[test]
    fn turn_prompt_injects_open_plan_and_drops_finished_one() {
        let dir = tempfile::tempdir().unwrap();
        let base = build_turn_prompt(dir.path(), false, "");
        assert!(!base.contains("CURRENT PLAN"));

        crate::tools::todo::set_todos(
            dir.path(),
            "",
            &serde_json::json!({"todos": [
                {"content": "patch bug", "status": "in_progress"},
                {"content": "verify build", "status": "pending"}
            ]}),
        )
        .unwrap();
        let with_plan = build_turn_prompt(dir.path(), false, "");
        assert!(with_plan.contains("CURRENT PLAN"));
        assert!(with_plan.contains("[>] 1. patch bug"));
        assert!(with_plan.contains("[ ] 2. verify build"));

        crate::tools::todo::set_todos(
            dir.path(),
            "",
            &serde_json::json!({"todos": [
                {"content": "patch bug", "status": "completed"},
                {"content": "verify build", "status": "cancelled"}
            ]}),
        )
        .unwrap();
        assert!(!build_turn_prompt(dir.path(), false, "").contains("CURRENT PLAN"));
    }

    #[test]
    fn plan_block_is_session_scoped() {
        let dir = tempfile::tempdir().unwrap();
        crate::tools::todo::set_todos(
            dir.path(),
            "tui-1795",
            &serde_json::json!({"todos": [
                {"content": "patch bug", "status": "pending"}
            ]}),
        )
        .unwrap();
        assert!(build_turn_prompt(dir.path(), false, "tui-1795").contains("CURRENT PLAN"));
        assert!(!build_turn_prompt(dir.path(), false, "tui-2").contains("CURRENT PLAN"));
        assert!(!build_turn_prompt(dir.path(), false, "").contains("CURRENT PLAN"));
    }

    #[test]
    fn env_block_lists_workspace_git_platform_date() {
        let dir = tempfile::tempdir().unwrap();
        let text = env_block(dir.path());
        assert!(text.contains("ENVIRONMENT"));
        assert!(text.contains("workspace"));
        assert!(text.contains("platform"));
        assert!(text.contains("date"));
        assert!(text.contains(std::env::consts::OS));
    }
}
