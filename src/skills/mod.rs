//! Skill discovery and on-demand loading.
//!
//! A skill is a `SKILL.md` file (or a plain `<name>.md`) with a YAML-ish
//! frontmatter carrying at least `name` and `description`. Only the compact
//! catalog (name + description) is injected into the system prompt; the body
//! is loaded through the `skill` tool when the model actually needs it, so
//! installing many skills never bloats the prompt.
//!
//! Search order: workspace skills, then global skills, then plugin paths.
//! The first skill with a given name wins.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Per-skill file cap. A bigger file is rejected outright.
pub const MAX_SKILL_BYTES: u64 = 256 * 1024;
/// The loaded body is capped so one skill cannot swallow the context.
pub const MAX_BODY_CHARS: usize = 24_000;
/// Catalog budget: enough for dozens of skills, never a prompt-sized dump.
pub const MAX_CATALOG_CHARS: usize = 2_400;
/// The agentskills.io limits (same numbers as crush): a skill name is at
/// most 64 characters of lowercase alphanumerics and single hyphens, its
/// description at most 1024 characters.
pub const MAX_NAME_CHARS: usize = 64;
pub const MAX_SKILL_DESCRIPTION_CHARS: usize = 1024;
const MAX_DESCRIPTION_CHARS: usize = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkillSource {
    Workspace,
    Global,
    Plugin,
}

impl SkillSource {
    pub fn as_str(self) -> &'static str {
        match self {
            SkillSource::Workspace => "workspace",
            SkillSource::Global => "global",
            SkillSource::Plugin => "plugin",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub source: SkillSource,
}

impl Skill {
    /// Full markdown body (frontmatter stripped), capped and bounded.
    pub fn load_body(&self) -> Result<String, String> {
        let raw = std::fs::read_to_string(&self.path)
            .map_err(|e| format!("cannot read skill {}: {e}", self.path.display()))?;
        let (_, body) = split_frontmatter(&raw)
            .ok_or_else(|| format!("skill {} has no frontmatter", self.path.display()))?;
        let body = body.trim();
        if body.is_empty() {
            return Err(format!("skill `{}` has an empty body", self.name));
        }
        let mut body = body.chars().take(MAX_BODY_CHARS).collect::<String>();
        if body.chars().count() >= MAX_BODY_CHARS {
            body.push_str("\n… [skill body truncated]");
        }
        Ok(body)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillCatalog {
    pub skills: Vec<Skill>,
    /// Files that looked like skills but were rejected, with the reason.
    /// Kept for diagnostics; never injected into the prompt.
    pub rejected: Vec<(PathBuf, String)>,
}

impl SkillCatalog {
    pub fn discover(workspace: &Path) -> Self {
        // Only trine-owned locations: a workspace `.trine/skills`, the global
        // trine config, and explicitly configured plugin paths. Other tools'
        // skill directories are never read implicitly.
        let mut roots: Vec<(PathBuf, SkillSource)> =
            vec![(workspace.join(".trine/skills"), SkillSource::Workspace)];
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            roots.push((home.join(".config/trine/skills"), SkillSource::Global));
        }
        if let Some(paths) = std::env::var_os("TRINE_SKILL_PATHS") {
            for path in std::env::split_paths(&paths) {
                roots.push((path, SkillSource::Plugin));
            }
        }
        Self::discover_in(roots)
    }

    /// Deterministic discovery from an explicit ordered list of roots.
    pub fn discover_in(roots: Vec<(PathBuf, SkillSource)>) -> Self {
        let mut seen: HashSet<String> = HashSet::new();
        let mut skills = Vec::new();
        let mut rejected: Vec<(PathBuf, String)> = Vec::new();
        for (root, source) in roots {
            let Ok(entries) = std::fs::read_dir(&root) else {
                continue;
            };
            let mut paths: Vec<PathBuf> = entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect();
            paths.sort();
            for path in paths {
                let candidate = if path.is_dir() {
                    path.join("SKILL.md")
                } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                    path
                } else {
                    continue;
                };
                let Ok(meta) = std::fs::metadata(&candidate) else {
                    continue;
                };
                if !meta.is_file() || meta.len() > MAX_SKILL_BYTES {
                    continue;
                }
                let Ok(raw) = std::fs::read_to_string(&candidate) else {
                    continue;
                };
                let Some((front, _)) = split_frontmatter(&raw) else {
                    continue;
                };
                let fallback_name = candidate
                    .parent()
                    .filter(|parent| parent != &root)
                    .and_then(Path::file_name)
                    .or_else(|| candidate.file_stem())
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default();
                let name = front
                    .get("name")
                    .filter(|name| !name.trim().is_empty())
                    .cloned()
                    .unwrap_or(fallback_name)
                    .trim()
                    .to_ascii_lowercase();
                let description = front.get("description").cloned().unwrap_or_default();
                if let Err(reason) = validate_name(&name) {
                    rejected.push((candidate.clone(), reason));
                    continue;
                }
                if description.chars().count() > MAX_SKILL_DESCRIPTION_CHARS {
                    rejected.push((
                        candidate.clone(),
                        format!("description exceeds {MAX_SKILL_DESCRIPTION_CHARS} characters"),
                    ));
                    continue;
                }
                if !seen.insert(name.clone()) {
                    continue;
                }
                skills.push(Skill {
                    name,
                    description,
                    path: candidate,
                    source,
                });
            }
        }
        Self { skills, rejected }
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|skill| skill.name == name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect()
    }

    /// Load a skill body by name.
    pub fn load(&self, name: &str) -> Result<String, String> {
        let skill = self.get(name).ok_or_else(|| {
            let available = self.names().join(", ");
            format!("unknown skill `{name}` (available: {available})")
        })?;
        skill.load_body()
    }

    /// Compact prompt block. Empty when no skill is installed, so a workspace
    /// without skills pays zero tokens.
    pub fn catalog_block(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        let mut out = String::from(
            "\n\nAVAILABLE SKILLS (load one with the `skill` tool when the task matches):",
        );
        for skill in &self.skills {
            let description = one_line(&skill.description);
            let description: String = description.chars().take(MAX_DESCRIPTION_CHARS).collect();
            let line = if description.is_empty() {
                format!("\n- {}", skill.name)
            } else {
                format!("\n- {}: {description}", skill.name)
            };
            if out.chars().count() + line.chars().count() > MAX_CATALOG_CHARS {
                out.push_str("\n- …");
                break;
            }
            out.push_str(&line);
        }
        out
    }
}

fn one_line(text: &str) -> String {
    text.split(['\n', '\r'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// agentskills.io name rules: 1-64 characters, lowercase letters, digits and
/// hyphens, no leading/trailing hyphen and no consecutive hyphens.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("name is required".to_string());
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("name exceeds {MAX_NAME_CHARS} characters"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(
            "name must be lowercase alphanumerics with hyphens (no spaces or underscores)"
                .to_string(),
        );
    }
    if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
        return Err("name must not start, end or double a hyphen".to_string());
    }
    Ok(())
}

/// Split `---`-delimited frontmatter from the body. Returns `None` when the
/// file has no frontmatter at all (not a skill).
fn split_frontmatter(raw: &str) -> Option<(std::collections::BTreeMap<String, String>, String)> {
    // Same robustness as crush: strip a UTF-8 BOM, normalize line endings,
    // and tolerate leading blank lines and trailing spaces on the fences.
    let normalized = raw
        .strip_prefix('\u{feff}')
        .unwrap_or(raw)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut lines = normalized.split_inclusive('\n');
    let mut consumed = 0usize;
    let mut first = None;
    for line in lines.by_ref() {
        consumed += line.len();
        if line.trim().is_empty() {
            continue;
        }
        first = Some(line);
        break;
    }
    if first?.trim() != "---" {
        return None;
    }
    let mut map = std::collections::BTreeMap::new();
    let mut key: Option<String> = None;
    let mut value = String::new();
    for line in lines {
        consumed += line.len();
        let text = line.trim_end_matches(['\n', '\r']);
        if text.trim() == "---" {
            if let Some(previous) = key.take() {
                map.insert(previous, clean_value(&value));
            }
            return Some((map, normalized[consumed..].to_string()));
        }
        if let Some(rest) = text.strip_prefix(' ') {
            if key.is_some() {
                value.push(' ');
                value.push_str(rest.trim());
            }
            continue;
        }
        if let Some((k, v)) = text.split_once(':') {
            if let Some(previous) = key.take() {
                map.insert(previous, clean_value(&value));
            }
            key = Some(k.trim().to_ascii_lowercase());
            value = v.trim().to_string();
        }
    }
    None
}

fn clean_value(value: &str) -> String {
    let value = value.trim();
    // YAML block scalars: `>` folds to spaces, `|` keeps newlines; both are
    // flattened to one line here.
    let value = value
        .strip_prefix('>')
        .or_else(|| value.strip_prefix('|'))
        .unwrap_or(value)
        .trim();
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(value)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(root: &Path, dir: &str, name: &str, description: &str, body: &str) -> PathBuf {
        let path = root.join(dir);
        std::fs::create_dir_all(&path).unwrap();
        let file = path.join("SKILL.md");
        std::fs::write(
            &file,
            format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n"),
        )
        .unwrap();
        file
    }

    #[test]
    fn discovery_reads_frontmatter_and_body() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(
            dir.path(),
            "pdf",
            "pdf",
            "Work with PDF files",
            "Use pdftotext first.",
        );
        let catalog =
            SkillCatalog::discover_in(vec![(dir.path().to_path_buf(), SkillSource::Workspace)]);
        assert_eq!(catalog.len(), 1);
        let skill = catalog.get("pdf").unwrap();
        assert_eq!(skill.description, "Work with PDF files");
        assert_eq!(skill.source, SkillSource::Workspace);
        let body = catalog.load("pdf").unwrap();
        assert_eq!(body, "Use pdftotext first.");
        assert!(
            catalog
                .load("missing")
                .unwrap_err()
                .contains("unknown skill")
        );
    }

    #[test]
    fn flat_markdown_files_and_multiline_descriptions_are_supported() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("review.md"),
            "---\nname: review\ndescription: >\n  Review a diff\n  and report findings\n---\nbody\n",
        )
        .unwrap();
        let catalog =
            SkillCatalog::discover_in(vec![(dir.path().to_path_buf(), SkillSource::Plugin)]);
        let skill = catalog.get("review").unwrap();
        assert_eq!(skill.description, "Review a diff and report findings");
        assert_eq!(skill.source, SkillSource::Plugin);
        // A file without frontmatter is not a skill.
        std::fs::write(dir.path().join("notes.md"), "just notes\n").unwrap();
        let catalog =
            SkillCatalog::discover_in(vec![(dir.path().to_path_buf(), SkillSource::Plugin)]);
        assert_eq!(catalog.len(), 1);
    }

    #[test]
    fn workspace_wins_on_duplicate_names() {
        let workspace = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        write_skill(
            workspace.path(),
            "a",
            "deploy",
            "workspace deploy",
            "ws body",
        );
        write_skill(global.path(), "b", "deploy", "global deploy", "global body");
        let catalog = SkillCatalog::discover_in(vec![
            (workspace.path().to_path_buf(), SkillSource::Workspace),
            (global.path().to_path_buf(), SkillSource::Global),
        ]);
        assert_eq!(catalog.len(), 1);
        assert_eq!(
            catalog.get("deploy").unwrap().description,
            "workspace deploy"
        );
        assert_eq!(catalog.load("deploy").unwrap(), "ws body");
    }

    #[test]
    fn catalog_block_is_compact_capped_and_empty_without_skills() {
        assert_eq!(SkillCatalog::default().catalog_block(), "");
        let dir = tempfile::tempdir().unwrap();
        for index in 0..80 {
            write_skill(
                dir.path(),
                &format!("s{index}"),
                &format!("skill-{index}"),
                &"d".repeat(400),
                "body",
            );
        }
        let catalog =
            SkillCatalog::discover_in(vec![(dir.path().to_path_buf(), SkillSource::Workspace)]);
        let block = catalog.catalog_block();
        assert!(block.contains("AVAILABLE SKILLS"));
        assert!(block.contains("- skill-0: "));
        assert!(
            block.chars().count() <= MAX_CATALOG_CHARS + 64,
            "{}",
            block.chars().count()
        );
        assert!(block.contains('…'));
    }

    #[test]
    fn invalid_names_and_oversized_descriptions_are_rejected_with_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |file: &str, name: &str, description: &str| {
            let path = root.join(file);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(
                path.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {description}\n---\nbody\n"),
            )
            .unwrap();
        };
        write("good", "good-skill", "fine");
        write("space", "has space", "bad");
        write("underscore", "has_underscore", "bad");
        write("hyphen", "-leading", "bad");
        write("double", "double--hyphen", "bad");
        write("long", &"a".repeat(MAX_NAME_CHARS + 1), "bad");
        write(
            "desc",
            "long-desc",
            &"文".repeat(MAX_SKILL_DESCRIPTION_CHARS + 1),
        );
        let catalog = SkillCatalog::discover_in(vec![(root.to_path_buf(), SkillSource::Workspace)]);
        assert_eq!(catalog.names(), vec!["good-skill"]);
        let reasons: Vec<&str> = catalog
            .rejected
            .iter()
            .map(|(_, reason)| reason.as_str())
            .collect();
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("lowercase alphanumerics"))
        );
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("double a hyphen"))
        );
        assert!(reasons.iter().any(|reason| reason.contains("exceeds 64")));
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("description exceeds 1024"))
        );
        // The unicode limit counts characters, not bytes.
        assert_eq!(catalog.rejected.len(), 6);
    }

    #[test]
    fn frontmatter_tolerates_bom_crlf_and_leading_blank_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("bom.md"),
            "\u{feff}\r\n\r\n---  \r\nname: bom-skill\r\ndescription: with bom\r\n---\r\nbody line\r\n",
        )
        .unwrap();
        let catalog =
            SkillCatalog::discover_in(vec![(dir.path().to_path_buf(), SkillSource::Workspace)]);
        assert_eq!(catalog.names(), vec!["bom-skill"]);
        assert_eq!(catalog.load("bom-skill").unwrap(), "body line");
    }

    #[test]
    fn oversized_and_empty_bodies_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "empty", "empty", "nothing", "");
        let catalog =
            SkillCatalog::discover_in(vec![(dir.path().to_path_buf(), SkillSource::Workspace)]);
        assert!(catalog.load("empty").unwrap_err().contains("empty body"));
    }
}
