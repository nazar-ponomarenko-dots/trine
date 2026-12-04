use std::path::{Path, PathBuf};

use crate::core::context::ContextSlice;

#[derive(Debug, thiserror::Error)]
#[error("the `memory` feature is disabled; rebuild with `--features memory`")]
pub struct MemoryError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub added: usize,
    pub reparsed: usize,
    pub removed: usize,
    pub unchanged: usize,
    pub symbols: usize,
}

impl SyncReport {
    pub fn is_noop(&self) -> bool {
        self.added == 0 && self.reparsed == 0 && self.removed == 0
    }
}

#[derive(Debug, Clone)]
pub struct MemoryStore {
    root: PathBuf,
}

impl MemoryStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, MemoryError> {
        Ok(Self {
            root: root.as_ref().to_path_buf(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn sync_workspace(&mut self) -> Result<SyncReport, MemoryError> {
        Ok(SyncReport::default())
    }

    pub fn ast_outline(&self, _rel_path: &str) -> Option<ContextSlice> {
        None
    }

    pub fn search_relevant_files(&self, _query: &str, _limit: usize) -> Vec<ContextSlice> {
        Vec::new()
    }

    pub fn search_notes(&self, _query: &str, _limit: usize) -> Vec<ContextSlice> {
        Vec::new()
    }

    pub fn save_note(
        &mut self,
        _run_id: &str,
        _kind: &str,
        _source_path: Option<&str>,
        _body: &str,
    ) -> Result<i64, MemoryError> {
        Ok(0)
    }

    pub fn prefetch(&self, _goal: &str, _limit: usize) -> Vec<ContextSlice> {
        Vec::new()
    }

    pub fn save_bench_run(&mut self, _row: &BenchRunRow) -> Result<(), MemoryError> {
        Ok(())
    }

    pub fn list_bench_runs(&self, _limit: usize) -> Result<Vec<BenchRunRow>, MemoryError> {
        Ok(Vec::new())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BenchRunRow {
    pub run_id: String,
    pub mode: String,
    pub model_preset: String,
    pub task_id: String,
    pub passed: bool,
    pub wall_clock_ms: u64,
    pub uncached_in: u64,
    pub cached_in: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub steps: usize,
    pub loops_detected: usize,
    pub epoch_compactions: u32,
    pub created_at: i64,
}
