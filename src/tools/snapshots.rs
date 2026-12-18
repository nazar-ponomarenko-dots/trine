#[cfg(not(feature = "lts"))]
mod colo_backend {
    use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
    use std::path::Path;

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

    #[repr(C)]
    struct TrineSnapshotStore {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        fn trine_snapshot_new() -> *mut TrineSnapshotStore;
        fn trine_snapshot_free(store: *mut TrineSnapshotStore);
        fn trine_snapshot_capture(
            store: *mut TrineSnapshotStore,
            step: c_uint,
            rel_path: *const c_char,
            abs_path: *const c_char,
        ) -> c_int;
        fn trine_snapshot_has_step(store: *const TrineSnapshotStore, step: c_uint) -> c_int;
        fn trine_snapshot_pre_image(
            store: *const TrineSnapshotStore,
            step: c_uint,
            rel_path: *const c_char,
            out_len: *mut usize,
            existed: *mut c_int,
        ) -> *mut c_char;
        fn trine_snapshot_rollback(
            store: *mut TrineSnapshotStore,
            step: c_uint,
            workspace_root: *const c_char,
            restored_out: *mut *mut *mut c_char,
        ) -> c_int;
        fn trine_snapshot_undo_last(
            store: *mut TrineSnapshotStore,
            workspace_root: *const c_char,
            step_out: *mut c_uint,
        ) -> c_int;
        fn trine_snapshot_steps(
            store: *const TrineSnapshotStore,
            steps_out: *mut *mut c_uint,
        ) -> usize;
        fn trine_string_array_free(array: *mut *mut c_char, count: usize);
        fn trine_free(pointer: *mut c_void);
    }

    fn c_path(path: &Path) -> Result<CString, SnapshotError> {
        CString::new(path.to_string_lossy().as_bytes()).map_err(|_| SnapshotError::Io {
            path: path.display().to_string(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"),
        })
    }

    /// Per-step file pre-images for atomic rollback. The data lives in the shared
    /// C core (`colo-core/src/trine-snapshot.c`); this is a thin owner.
    #[derive(Debug)]
    pub struct SnapshotStore {
        raw: *mut TrineSnapshotStore,
    }

    // The C store is only touched through &mut/&self under a Mutex.
    unsafe impl Send for SnapshotStore {}

    impl Drop for SnapshotStore {
        fn drop(&mut self) {
            unsafe { trine_snapshot_free(self.raw) };
        }
    }

    impl Default for SnapshotStore {
        fn default() -> Self {
            Self::new()
        }
    }

    impl SnapshotStore {
        pub fn new() -> Self {
            let raw = unsafe { trine_snapshot_new() };
            assert!(!raw.is_null(), "colo-core: snapshot allocation failed");
            Self { raw }
        }

        pub fn capture_before_write(
            &mut self,
            step_id: u32,
            rel_path: &str,
            abs_path: &Path,
        ) -> Result<(), SnapshotError> {
            let rel = CString::new(rel_path).map_err(|_| SnapshotError::Io {
                path: rel_path.to_string(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"),
            })?;
            let abs = c_path(abs_path)?;
            let code =
                unsafe { trine_snapshot_capture(self.raw, step_id, rel.as_ptr(), abs.as_ptr()) };
            if code < 0 {
                return Err(SnapshotError::Io {
                    path: abs_path.display().to_string(),
                    source: std::io::Error::from_raw_os_error(-code),
                });
            }
            Ok(())
        }

        pub fn pre_image(&self, step_id: u32, rel_path: &str) -> Option<String> {
            let rel = CString::new(rel_path).ok()?;
            let mut len = 0usize;
            let pointer = unsafe {
                trine_snapshot_pre_image(
                    self.raw,
                    step_id,
                    rel.as_ptr(),
                    &mut len,
                    std::ptr::null_mut(),
                )
            };
            if pointer.is_null() {
                return None;
            }
            let bytes = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), len) }.to_vec();
            unsafe { trine_free(pointer.cast::<c_void>()) };
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }

        pub fn has_step(&self, step_id: u32) -> bool {
            unsafe { trine_snapshot_has_step(self.raw, step_id) != 0 }
        }

        pub fn rollback_step(
            &mut self,
            step_id: u32,
            workspace_root: &Path,
        ) -> Result<Vec<String>, SnapshotError> {
            let root = c_path(workspace_root)?;
            let mut restored: *mut *mut c_char = std::ptr::null_mut();
            let code =
                unsafe { trine_snapshot_rollback(self.raw, step_id, root.as_ptr(), &mut restored) };
            if code < 0 {
                const EPERM: c_int = 1;
                return Err(if code == -EPERM {
                    SnapshotError::Path {
                        path: step_id.to_string(),
                        source: crate::tools::fs::FsError::PathEscape(step_id.to_string()),
                    }
                } else {
                    SnapshotError::Io {
                        path: workspace_root.display().to_string(),
                        source: std::io::Error::from_raw_os_error(-code),
                    }
                });
            }
            let count = code as usize;
            let mut out = Vec::with_capacity(count);
            if !restored.is_null() {
                for index in 0..count {
                    let pointer = unsafe { *restored.add(index) };
                    if !pointer.is_null() {
                        out.push(
                            unsafe { CStr::from_ptr(pointer) }
                                .to_string_lossy()
                                .into_owned(),
                        );
                    }
                }
                unsafe { trine_string_array_free(restored, count) };
            }
            Ok(out)
        }

        pub fn undo_last_step(
            &mut self,
            workspace_root: &Path,
        ) -> Result<Option<u32>, SnapshotError> {
            let root = c_path(workspace_root)?;
            let mut step: c_uint = 0;
            let code = unsafe { trine_snapshot_undo_last(self.raw, root.as_ptr(), &mut step) };
            if code < 0 {
                return Err(SnapshotError::Io {
                    path: workspace_root.display().to_string(),
                    source: std::io::Error::from_raw_os_error(-code),
                });
            }
            Ok((code == 1).then_some(step))
        }

        pub fn steps(&self) -> Vec<u32> {
            let mut steps: *mut c_uint = std::ptr::null_mut();
            let count = unsafe { trine_snapshot_steps(self.raw, &mut steps) };
            if steps.is_null() {
                return Vec::new();
            }
            let out = unsafe { std::slice::from_raw_parts(steps, count) }.to_vec();
            unsafe { trine_free(steps.cast::<c_void>()) };
            out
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

        #[test]
        fn pre_image_and_steps_are_readable() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("x.txt");
            std::fs::write(&path, "before").unwrap();
            let mut store = SnapshotStore::new();
            store.capture_before_write(4, "x.txt", &path).unwrap();
            store.capture_before_write(2, "x.txt", &path).unwrap();
            assert_eq!(store.pre_image(4, "x.txt").as_deref(), Some("before"));
            assert_eq!(store.pre_image(9, "x.txt"), None);
            assert_eq!(store.steps(), vec![2, 4]);
        }
    }
}

#[cfg(not(feature = "lts"))]
pub use colo_backend::*;

#[cfg(feature = "lts")]
pub use lts_core::snapshot::{SnapshotError, SnapshotStore};
