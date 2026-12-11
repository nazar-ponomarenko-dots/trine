//! Secret hygiene: tight permissions for files that may hold API keys and a
//! best-effort redactor for text that leaves the process (exports, logs).

use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;

/// Make a file readable only by its owner (0600 on Unix). Used for config
/// files that can contain a plaintext `api_key`.
pub fn restrict_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

fn patterns() -> &'static [(Regex, &'static str)] {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            // key = "value", key: value, API-KEY=value …
            (
                Regex::new(
                    r#"(?i)((?:api[_-]?key|client[_-]?secret|secret|password|access[_-]?token|auth[_-]?token)\s*[:=]\s*["']?)[^\s"',;]+"#,
                )
                .expect("valid key/value secret pattern"),
                "$1[redacted]",
            ),
            // Authorization: Bearer <token>
            (
                Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._~+/-]+=*")
                    .expect("valid bearer pattern"),
                "$1[redacted]",
            ),
            // Well-known token prefixes: OpenAI, Slack, GitHub, Google.
            (
                Regex::new(r"\b(sk-|xox[abps]-|ghp_|github_pat_|AIza)[A-Za-z0-9._-]{8,}")
                    .expect("valid token prefix pattern"),
                "$1[redacted]",
            ),
        ]
    })
}

/// Replace anything that looks like a credential with `[redacted]`, keeping
/// the surrounding text readable. This is best effort, not a guarantee.
pub fn redact(text: &str) -> String {
    let mut out = text.to_string();
    for (pattern, replacement) in patterns() {
        out = pattern.replace_all(&out, *replacement).into_owned();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_assignments_and_known_prefixes() {
        let text = "api_key = \"sk-abcdef1234567890\"\nAuthorization: Bearer abc.def-123\npassword: hunter2";
        let redacted = redact(text);
        assert!(!redacted.contains("sk-abcdef1234567890"));
        assert!(!redacted.contains("abc.def-123"));
        assert!(!redacted.contains("hunter2"));
        assert!(redacted.contains("api_key = \"[redacted]"));
        assert!(redacted.contains("Bearer [redacted]"));
        assert!(redacted.contains("password: [redacted]"));
    }

    #[test]
    fn leaves_ordinary_text_alone() {
        let text = "the token budget is 4096 and password rotation is documented";
        assert_eq!(redact(text), text);
    }

    #[cfg(unix)]
    #[test]
    fn restrict_file_sets_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!(
            "trine-secret-{}-{:?}.toml",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&path, "api_key = \"x\"\n").unwrap();
        restrict_file(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_file(&path);
    }
}
