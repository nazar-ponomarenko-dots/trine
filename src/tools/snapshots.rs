use std::collections::BTreeMap;
use std::path::Path;

use crate::tools::fs::resolve_workspace_path;

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("snapshot IO error on {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("cannot resolve {path} inside the workspace: {source}")]
    Path {
        path: String,
        source: crate::tools::fs::FsError,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SavedState {
    Bytes(Vec<u8>),
    DidNotExist,
}

#[derive(Debug, Clone)]
struct FileSnapshot {
    rel_path: String,
    state: SavedState,
}

#[derive(Debug, Default)]
pub struct SnapshotStore {
    steps: BTreeMap<u32, Vec<FileSnapshot>>,
}

impl SnapshotStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn capture_before_write(
        &mut self,
        step_id: u32,
        rel_path: &str,
        abs_path: &Path,
    ) -> Result<(), SnapshotError> {
        let entries = self.steps.entry(step_id).or_default();
        if entries.iter().any(|e| e.rel_path == rel_path) {
            return Ok(());
        }
        let state = match std::fs::read(abs_path) {
            Ok(bytes) => SavedState::Bytes(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => SavedState::DidNotExist,
            Err(source) => {
                return Err(SnapshotError::Io {
                    path: abs_path.display().to_string(),
                    source,
                });
            }
        };
        entries.push(FileSnapshot {
            rel_path: rel_path.to_string(),
            state,
        });
        Ok(())
    }

    pub fn pre_image(&self, step_id: u32, rel_path: &str) -> Option<String> {
        let entries = self.steps.get(&step_id)?;
        let entry = entries.iter().rev().find(|e| e.rel_path == rel_path)?;
        Some(match &entry.state {
            SavedState::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            SavedState::DidNotExist => String::new(),
        })
    }

    pub fn has_step(&self, step_id: u32) -> bool {
        self.steps.contains_key(&step_id)
    }

    pub fn rollback_step(
        &mut self,
        step_id: u32,
        workspace_root: &Path,
    ) -> Result<Vec<String>, SnapshotError> {
        let Some(entries) = self.steps.remove(&step_id) else {
            return Ok(Vec::new());
        };
        let mut restored = Vec::with_capacity(entries.len());
        for entry in entries.iter().rev() {
            restore(entry, workspace_root)?;
        }
        for entry in &entries {
            restored.push(entry.rel_path.clone());
        }
        Ok(restored)
    }

    pub fn undo_last_step(&mut self, workspace_root: &Path) -> Result<Option<u32>, SnapshotError> {
        let Some(step_id) = self.steps.keys().next_back().copied() else {
            return Ok(None);
        };
        self.rollback_step(step_id, workspace_root)?;
        Ok(Some(step_id))
    }

    pub fn steps(&self) -> Vec<u32> {
        self.steps.keys().copied().collect()
    }
}

fn restore(entry: &FileSnapshot, workspace_root: &Path) -> Result<(), SnapshotError> {
    let target = resolve_workspace_path(workspace_root, &entry.rel_path).map_err(|source| {
        SnapshotError::Path {
            path: entry.rel_path.clone(),
            source,
        }
    })?;
    match &entry.state {
        SavedState::Bytes(bytes) => {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|source| SnapshotError::Io {
                    path: target.display().to_string(),
                    source,
                })?;
            }
            std::fs::write(&target, bytes).map_err(|source| SnapshotError::Io {
                path: target.display().to_string(),
                source,
            })
        }
        SavedState::DidNotExist => match std::fs::remove_file(&target) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(SnapshotError::Io {
                path: target.display().to_string(),
                source,
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_restores_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("a.txt");
        std::fs::write(&path, b"original\r\nbytes\n").unwrap();

        let mut store = SnapshotStore::new();
        store
            .capture_before_write(1, "a.txt", &path)
            .expect("capture");

        std::fs::write(&path, b"changed").unwrap();
        store.capture_before_write(1, "a.txt", &path).unwrap();
        std::fs::write(&path, b"changed twice").unwrap();

        let restored = store.rollback_step(1, root).unwrap();
        assert_eq!(restored, vec!["a.txt".to_string()]);
        assert_eq!(std::fs::read(&path).unwrap(), b"original\r\nbytes\n");
        assert!(!store.has_step(1));
    }

    #[test]
    fn rollback_deletes_file_created_on_step() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("new_file.rs");

        let mut store = SnapshotStore::new();
        store
            .capture_before_write(7, "new_file.rs", &path)
            .expect("capture");
        std::fs::write(&path, b"created").unwrap();
        assert!(path.exists());

        let restored = store.rollback_step(7, root).unwrap();
        assert_eq!(restored, vec!["new_file.rs".to_string()]);
        assert!(
            !path.exists(),
            "a file created during the step must be gone"
        );
    }

    #[test]
    fn undo_last_step_picks_highest_step() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let first = root.join("one.txt");
        let second = root.join("two.txt");
        std::fs::write(&first, b"v1").unwrap();
        std::fs::write(&second, b"v1").unwrap();

        let mut store = SnapshotStore::new();
        store.capture_before_write(3, "one.txt", &first).unwrap();
        store.capture_before_write(5, "two.txt", &second).unwrap();
        std::fs::write(&first, b"v2").unwrap();
        std::fs::write(&second, b"v2").unwrap();

        assert_eq!(store.undo_last_step(root).unwrap(), Some(5));
        assert_eq!(std::fs::read(&second).unwrap(), b"v1");
        assert_eq!(std::fs::read(&first).unwrap(), b"v2");
        assert_eq!(store.undo_last_step(root).unwrap(), Some(3));
        assert_eq!(store.undo_last_step(root).unwrap(), None);
    }
}
