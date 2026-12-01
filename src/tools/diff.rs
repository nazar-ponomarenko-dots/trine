use similar::TextDiff;

const MAX_PATCH_LINES: usize = 40;

pub struct DiffStats {
    pub patch: String,
    pub added: usize,
    pub removed: usize,
}

pub fn unified(pre: &str, post: &str, path: &str) -> DiffStats {
    let diff = TextDiff::from_lines(pre, post);
    let mut added = 0usize;
    let mut removed = 0usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    let mut unified = diff.unified_diff();
    unified.context_radius(2);
    unified.header(&format!("a/{path}"), &format!("b/{path}"));
    let full = unified.to_string();
    let mut lines: Vec<&str> = full.lines().collect();
    let tail = lines.len().saturating_sub(MAX_PATCH_LINES);
    if tail > 0 {
        lines.truncate(MAX_PATCH_LINES);
    }
    let mut patch = lines.join("\n");
    if tail > 0 {
        patch.push_str(&format!("\n… +{tail} more diff lines"));
    }
    DiffStats {
        patch,
        added,
        removed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_counts_and_formats() {
        let stats = unified("a\nb\nc\n", "a\nB2\nc\n", "src/f.rs");
        assert_eq!(stats.added, 1);
        assert_eq!(stats.removed, 1);
        assert!(stats.patch.contains("-b"));
        assert!(stats.patch.contains("+B2"));
        assert!(stats.patch.contains("a/src/f.rs"));
    }

    #[test]
    fn new_file_is_all_insertions() {
        let stats = unified("", "one\n", "new.rs");
        assert_eq!(stats.added, 1);
        assert_eq!(stats.removed, 0);
    }

    #[test]
    fn long_diff_is_capped() {
        let pre = "line\n".repeat(100);
        let post = "changed\n".repeat(100);
        let stats = unified(&pre, &post, "big.txt");
        assert!(stats.patch.lines().count() <= MAX_PATCH_LINES + 1);
        assert!(stats.patch.contains("more diff lines"));
    }
}
