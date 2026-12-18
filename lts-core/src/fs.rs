//! Pure-Rust filesystem primitives: exact-byte IO and workspace-confined
//! path resolution (the pre-colo-core trine behaviour).

use std::path::{Component, Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum FsError {
    #[error("path escapes workspace root: {0}")]
    PathEscape(String),
    #[error("IO error on {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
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

/// Resolve a user path against the workspace root and reject escapes.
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
        Ok(path) => path,
        Err(_) => {
            // Canonicalize the longest existing prefix, keep the rest.
            let mut existing = joined.as_path();
            let mut suffix: Vec<std::ffi::OsString> = Vec::new();
            let base = loop {
                if let Ok(canonical) = existing.canonicalize() {
                    break canonical;
                }
                match existing.file_name() {
                    Some(name) => {
                        suffix.push(name.to_os_string());
                        existing = existing.parent().unwrap_or_else(|| Path::new("/"));
                    }
                    None => break existing.to_path_buf(),
                }
            };
            let mut path = base;
            for part in suffix.into_iter().rev() {
                path.push(part);
            }
            lexical_clean(&path)
        }
    };
    if !resolved.starts_with(&root_canon) {
        return Err(FsError::PathEscape(user_path.to_string()));
    }
    Ok(resolved)
}

/// Read a file as UTF-8, exactly as stored.
pub fn read_text(path: &Path) -> std::io::Result<String> {
    std::fs::read_to_string(path)
}

/// Write exact bytes (no newline normalization).
pub fn write_text(path: &Path, content: &str) -> std::io::Result<()> {
    std::fs::write(path, content)
}

pub fn rel_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) => relative.to_string_lossy().to_string(),
        Err(_) => path.to_string_lossy().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_traversal_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        for bad in ["../../etc/passwd", "/etc/passwd", "src/../../etc/passwd"] {
            assert!(
                matches!(
                    resolve_workspace_path(&root, bad),
                    Err(FsError::PathEscape(_))
                ),
                "{bad}"
            );
        }
        let ok = resolve_workspace_path(&root, "src/main.rs").unwrap();
        assert!(ok.starts_with(root.canonicalize().unwrap()));
    }

    #[test]
    fn exact_io_and_relative_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/a.txt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_text(&path, "one\ntwo").unwrap();
        assert_eq!(read_text(&path).unwrap(), "one\ntwo");
        write_text(&path, "trailing\n").unwrap();
        assert_eq!(read_text(&path).unwrap(), "trailing\n");
        assert_eq!(rel_path(dir.path(), &path), "sub/a.txt");
        assert_eq!(rel_path(Path::new("/other"), &path), path.to_string_lossy());
        assert!(read_text(&dir.path().join("missing")).is_err());
    }
}
