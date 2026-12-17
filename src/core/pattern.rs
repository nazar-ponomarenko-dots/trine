//! Tiny glob matching shared by hook matchers and MCP tool allow/deny lists.
//! Supports `*` wildcards only; everything else matches literally.

pub fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rest = text;
    let anchored_start = !pattern.starts_with('*');
    let anchored_end = !pattern.ends_with('*');
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if index == 0 && anchored_start {
            let Some(after) = rest.strip_prefix(part) else {
                return false;
            };
            rest = after;
            continue;
        }
        let Some(position) = rest.find(part) else {
            return false;
        };
        if anchored_end && index + 1 == parts.len() {
            return rest[position + part.len()..].is_empty();
        }
        rest = &rest[position + part.len()..];
    }
    if anchored_end { rest.is_empty() } else { true }
}

/// `deny` wins over `allow`; an empty allow list permits everything that is
/// not denied.
pub fn allowed_by_patterns(name: &str, allow: &[String], deny: &[String]) -> bool {
    if deny.iter().any(|pattern| glob_match(pattern.trim(), name)) {
        return false;
    }
    allow.is_empty() || allow.iter().any(|pattern| glob_match(pattern.trim(), name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_and_allow_deny() {
        assert!(glob_match("edit*", "edit"));
        assert!(glob_match("edit*", "edit_file"));
        assert!(!glob_match("edit*", "read"));
        assert!(glob_match("*mail*", "mcp__mail__send"));
        assert!(glob_match("read", "read"));
        assert!(!glob_match("read", "reader"));

        let allow = vec!["read*".to_string(), "grep".to_string()];
        let deny = vec!["read_secret".to_string()];
        assert!(allowed_by_patterns("read", &allow, &deny));
        assert!(allowed_by_patterns("grep", &allow, &deny));
        assert!(!allowed_by_patterns("bash", &allow, &deny));
        assert!(!allowed_by_patterns("read_secret", &allow, &deny));
        assert!(allowed_by_patterns("anything", &[], &deny));
    }
}
