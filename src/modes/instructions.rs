use std::path::Path;

const MAX_INSTRUCTIONS_BYTES: u64 = 256 * 1024;
const MAX_TOTAL_INSTRUCTIONS_BYTES: usize = 256 * 1024;
const MAX_PARENTS: usize = 4;

/// Instruction file names in precedence order (highest first). Within a single
/// directory the first matching file wins, so `AGENTS.md` overrides `CLAUDE.md`.
const INSTRUCTION_FILES: &[&str] = &[
    "AGENTS.md",
    "CLAUDE.md",
    "CLAUDE.local.md",
    "GEMINI.md",
    ".cursorrules",
    ".windsurfrules",
    ".github/copilot-instructions.md",
];

pub const PLAN_SUFFIX: &str = "\n\nPLAN MODE is ACTIVE: read-only. The `edit` and `write` tools are \
     blocked; use read/grep/glob (and read-only bash) to explore. Present a concrete step-by-step \
     plan as your final message AND save it with the `todo` tool, so it persists into subsequent \
     turns and stays in your context until completed. The user will switch out of plan mode to \
     execute it.";

pub const ORACLE_GUIDE: &str = "\n\nORACLE (use only if the `ask_oracle` tool is available): an \
     independent senior model with no tools and no access to this session — it knows only the \
     brief you send. Call it when you are stuck (the same error keeps failing), before a risky \
     design decision, or to review a pending diff. Give it: `goal` (one concrete question), \
     `exact_error` (verbatim), `already_tried` (so it does not repeat you), `constraints`, and the \
     relevant code via `relevant_code`, `files` (workspace paths) or `include_diff`. Keep the \
     brief small and specific. Treat the answer as advice: check it against the workspace before \
     acting, and never send secrets.";

/// Collect project instructions from the workspace and its ancestors.
///
/// At most one file per directory is used (first match in [`INSTRUCTION_FILES`]),
/// so `AGENTS.md` takes precedence over `CLAUDE.md`. Files from closer
/// directories are listed before those from parents, and the combined output is
/// capped at [`MAX_TOTAL_INSTRUCTIONS_BYTES`].
pub fn load_project_instructions(workspace: &Path) -> Option<String> {
    let mut blocks: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut dir = workspace.to_path_buf();
    for _ in 0..=MAX_PARENTS {
        if let Some((name, text)) = read_dir_instructions(&dir) {
            let remaining = MAX_TOTAL_INSTRUCTIONS_BYTES.saturating_sub(total);
            if remaining == 0 {
                break;
            }
            let mut text = text;
            if text.len() > remaining {
                let mut cut = remaining;
                while cut > 0 && !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                text.truncate(cut);
            }
            total += text.len();
            blocks.push(format!("\n\nPROJECT INSTRUCTIONS ({name}):\n{text}"));
        }
        match dir.parent() {
            Some(parent) => dir = parent.to_path_buf(),
            None => break,
        }
    }
    if blocks.is_empty() {
        None
    } else {
        Some(blocks.join(""))
    }
}

fn read_dir_instructions(dir: &Path) -> Option<(&'static str, String)> {
    for name in INSTRUCTION_FILES {
        let file = dir.join(name);
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_INSTRUCTIONS_BYTES {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&file) {
            let text = raw.trim_end();
            if !text.is_empty() {
                return Some((name, text.to_string()));
            }
        }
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
    prompt.push_str(ORACLE_GUIDE);
    let todos = crate::tools::todo::read_todos(workspace, session);
    if crate::tools::todo::has_open(&todos) {
        prompt.push_str(&crate::tools::todo::render_prompt_block(&todos));
    }
    prompt
}

/// The single summary contract shared by every mode: the model always wraps
/// its per-reply summary in `<summary>…</summary>`, so the harness (ledger,
/// AUTO compression) and the TUI can extract it reliably.
///
/// The summary is not decoration: the TUI uses it as the process-block title
/// and, once a chat is longer than ten user turns, it replaces the old message
/// in both the visible log and the model context. It therefore has to stand
/// alone and mention what was done, what worked or failed, and what comes next.
pub const SUMMARY_RULE: &str = "\n\nEnd EVERY reply with exactly one \
     <summary>…</summary> block (one line). Inside it say what you did (a, b, c), what you \
     tried and whether it worked or failed, and what you want to do next. This summary is shown \
     to the user as the step title and replaces this message in older history, so it must be \
     self-contained.";

/// Remove every `<summary>…</summary>` / `<trine_summary>…</trine_summary>`
/// block (and any stray half-tags) from text that goes back to the user. The
/// transcript keeps the tags for the model, but the visible chat must never
/// show them.
pub fn strip_summary_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        // Find the nearest opening tag, ignoring unrelated markup.
        let lower = &rest[start..];
        let open = ["<summary>", "<trine_summary>"]
            .iter()
            .find(|tag| lower.starts_with(**tag))
            .copied();
        match open {
            None => {
                out.push_str(&rest[..start + 1]);
                rest = &rest[start + 1..];
            }
            Some(tag) => {
                out.push_str(&rest[..start]);
                let body = &rest[start + tag.len()..];
                let close = if tag == "<summary>" {
                    "</summary>"
                } else {
                    "</trine_summary>"
                };
                match body.find(close) {
                    Some(end) => rest = &body[end + close.len()..],
                    None => {
                        // An unclosed tag means "the rest is summary".
                        rest = "";
                    }
                }
            }
        }
    }
    out.push_str(rest);
    // Drop any leftover closing tags (a summary split across messages).
    for close in ["</summary>", "</trine_summary>"] {
        while let Some(index) = out.find(close) {
            out.replace_range(index..index + close.len(), "");
        }
    }
    out
}

/// Extract the last tagged summary from a reply. Only `<summary>` and
/// `<trine_summary>` count: a bare `SUMMARY:` line is chat text, not a summary.
/// True when the reply carries a summary but no text outside it. A summary is
/// metadata for the process block, never a final answer, so the harness must
/// ask the model to continue instead of ending the turn.
pub fn is_summary_only(text: &str) -> bool {
    !text.trim().is_empty() && strip_summary_tags(text).trim().is_empty()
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
    fn summary_only_detects_metadata_without_an_answer() {
        assert!(is_summary_only("<summary>read two files</summary>"));
        assert!(is_summary_only(
            "<trine_summary>a</trine_summary><summary>b</summary>"
        ));
        assert!(!is_summary_only("<summary>read</summary> done"));
        assert!(!is_summary_only("done"));
        assert!(!is_summary_only("   "));
    }

    #[test]
    fn extract_summary_requires_a_tag() {
        assert_eq!(
            extract_summary("done <summary>fixed it</summary>"),
            Some("fixed it".to_string())
        );
        assert_eq!(
            extract_summary("<trine_summary>ran tests</trine_summary>"),
            Some("ran tests".to_string())
        );
        assert_eq!(extract_summary("SUMMARY: bare line"), None);
        assert_eq!(extract_summary("<summary>unclosed"), None);
        assert_eq!(extract_summary("<summary>  </summary>"), None);
        // The last tagged summary wins over an earlier one.
        assert_eq!(
            extract_summary("<summary>old</summary> <summary>new</summary>"),
            Some("new".to_string())
        );
    }

    #[test]
    fn summary_rule_demands_the_tag() {
        assert!(SUMMARY_RULE.contains("<summary>"));
        assert!(SUMMARY_RULE.contains("</summary>"));
    }

    #[test]
    fn strip_summary_tags_removes_blocks_and_stray_tags() {
        assert_eq!(
            strip_summary_tags("before <summary>did it</summary> after"),
            "before  after"
        );
        assert_eq!(
            strip_summary_tags("<trine_summary>ran tests</trine_summary>ok"),
            "ok"
        );
        assert_eq!(strip_summary_tags("plain text"), "plain text");
        assert_eq!(strip_summary_tags("before <summary>unclosed"), "before ");
        assert_eq!(
            strip_summary_tags("<summary>a</summary><summary>b</summary>done"),
            "done"
        );
        assert_eq!(strip_summary_tags("left </summary> right"), "left  right");
    }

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
    fn gemini_and_cursor_rules_are_recognized() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("GEMINI.md"), "gemini rules").unwrap();
        assert!(
            load_project_instructions(dir.path())
                .unwrap()
                .contains("gemini rules")
        );

        std::fs::remove_file(dir.path().join("GEMINI.md")).unwrap();
        std::fs::write(dir.path().join(".cursorrules"), "cursor rules").unwrap();
        assert!(
            load_project_instructions(dir.path())
                .unwrap()
                .contains("cursor rules")
        );
    }

    #[test]
    fn claude_local_md_is_recognized() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("CLAUDE.local.md"), "local rules").unwrap();
        assert!(
            load_project_instructions(dir.path())
                .unwrap()
                .contains("local rules")
        );
    }

    #[test]
    fn copilot_instructions_are_recognized() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".github")).unwrap();
        std::fs::write(
            dir.path().join(".github/copilot-instructions.md"),
            "copilot rules",
        )
        .unwrap();
        assert!(
            load_project_instructions(dir.path())
                .unwrap()
                .contains("copilot rules")
        );
    }

    #[test]
    fn closer_instructions_are_listed_before_parent() {
        let parent = tempfile::tempdir().unwrap();
        std::fs::write(parent.path().join("AGENTS.md"), "parent rules").unwrap();
        let child = parent.path().join("sub");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(child.join("CLAUDE.md"), "child rules").unwrap();

        let text = load_project_instructions(&child).unwrap();
        let child_pos = text.find("child rules").unwrap();
        let parent_pos = text.find("parent rules").unwrap();
        assert!(child_pos < parent_pos);
        assert!(text.contains("PROJECT INSTRUCTIONS (CLAUDE.md)"));
        assert!(text.contains("PROJECT INSTRUCTIONS (AGENTS.md)"));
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
