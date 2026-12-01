#[cfg(feature = "memory")]
mod ast;
#[cfg(feature = "memory")]
mod db;

#[cfg(not(feature = "memory"))]
mod stub;
#[cfg(not(feature = "memory"))]
pub use stub::{BenchRunRow, MemoryError, MemoryStore, SyncReport};

#[cfg(feature = "memory")]
pub use self::db::TRINE_DIR;

#[cfg(feature = "memory")]
use std::collections::HashSet;
#[cfg(feature = "memory")]
use std::path::{Path, PathBuf};
#[cfg(feature = "memory")]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "memory")]
use ignore::WalkBuilder;
#[cfg(feature = "memory")]
use rusqlite::{OptionalExtension, params, params_from_iter};
#[cfg(feature = "memory")]
use xxhash_rust::xxh3::xxh3_64;

#[cfg(feature = "memory")]
use crate::core::context::ContextSlice;
#[cfg(feature = "memory")]
use db::MemoryDb;

#[cfg(feature = "memory")]
#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("memory sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("memory io: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(feature = "memory")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub added: usize,
    pub reparsed: usize,
    pub removed: usize,
    pub unchanged: usize,
    pub symbols: usize,
}

#[cfg(feature = "memory")]
impl SyncReport {
    pub fn is_noop(&self) -> bool {
        self.added == 0 && self.reparsed == 0 && self.removed == 0
    }
}

#[cfg(feature = "memory")]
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

#[cfg(feature = "memory")]
const RAG_NOTE_CHARS: usize = 800;

#[cfg(feature = "memory")]
pub struct MemoryStore {
    root: PathBuf,
    db: MemoryDb,
}

#[cfg(feature = "memory")]
impl MemoryStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, MemoryError> {
        let root = root.as_ref().to_path_buf();
        let db = MemoryDb::open(&root)?;
        Ok(Self { root, db })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn sync_workspace(&mut self) -> Result<SyncReport, MemoryError> {
        let mut report = SyncReport::default();
        let mut seen: HashSet<String> = HashSet::new();

        let walker = WalkBuilder::new(&self.root)
            .hidden(false)
            .filter_entry(|entry| !is_skipped(entry.path()))
            .build();

        for entry in walker.flatten() {
            if !entry
                .file_type()
                .is_some_and(|file_type| file_type.is_file())
            {
                continue;
            }
            let path = entry.path();
            let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
                continue;
            };
            if !ast::is_supported(extension) {
                continue;
            }
            let Ok(rel_path) = path.strip_prefix(&self.root) else {
                continue;
            };
            let rel_path = rel_path.to_string_lossy().replace('\\', "/");
            if rel_path.is_empty() {
                continue;
            }
            seen.insert(rel_path.clone());

            let Some((mtime_ns, bytes)) = read_file_meta(path) else {
                continue;
            };
            let content_xxh = format!("{:016x}", xxh3_64(&bytes));
            let existing = self.file_state(&rel_path)?;

            if let Some((_, stored_mtime, stored_hash)) = &existing
                && stored_hash == &content_xxh
            {
                if *stored_mtime != mtime_ns {
                    self.db.conn().execute(
                        "UPDATE files SET mtime_ns = ?1 WHERE rel_path = ?2",
                        params![mtime_ns, rel_path],
                    )?;
                }
                report.unchanged += 1;
                continue;
            }

            let source = String::from_utf8_lossy(&bytes);
            let lang = ast::language_of(extension).unwrap_or("text");
            let line_count = source.lines().count() as i64;

            let file_id = match existing {
                Some((id, _, _)) => {
                    self.db.conn().execute(
                        "UPDATE files SET mtime_ns = ?1, content_xxh = ?2, line_count = ?3, lang = ?4 WHERE id = ?5",
                        params![mtime_ns, content_xxh, line_count, lang, id],
                    )?;
                    self.db
                        .conn()
                        .execute("DELETE FROM symbols WHERE file_id = ?1", params![id])?;
                    report.reparsed += 1;
                    id
                }
                None => {
                    self.db.conn().execute(
                        "INSERT INTO files (rel_path, mtime_ns, content_xxh, line_count, lang)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![rel_path, mtime_ns, content_xxh, line_count, lang],
                    )?;
                    report.added += 1;
                    self.db.conn().last_insert_rowid()
                }
            };

            let symbols = ast::parse(&rel_path, &source);
            report.symbols += symbols.len();
            for symbol in symbols {
                self.db.conn().execute(
                    "INSERT INTO symbols (file_id, kind, name, signature, start_line, end_line)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        file_id,
                        symbol.kind,
                        symbol.name,
                        symbol.signature,
                        symbol.start_line as i64,
                        symbol.end_line as i64
                    ],
                )?;
            }
        }

        for (id, rel_path) in self.indexed_files()? {
            if !seen.contains(&rel_path) {
                self.db
                    .conn()
                    .execute("DELETE FROM files WHERE id = ?1", params![id])?;
                report.removed += 1;
            }
        }

        Ok(report)
    }

    fn file_state(&self, rel_path: &str) -> Result<Option<(i64, i64, String)>, MemoryError> {
        Ok(self
            .db
            .conn()
            .query_row(
                "SELECT id, mtime_ns, content_xxh FROM files WHERE rel_path = ?1",
                params![rel_path],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?)
    }

    fn indexed_files(&self) -> Result<Vec<(i64, String)>, MemoryError> {
        let mut statement = self.db.conn().prepare("SELECT id, rel_path FROM files")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.flatten().collect())
    }

    pub fn ast_outline(&self, rel_path: &str) -> Option<ContextSlice> {
        let mut statement = self
            .db
            .conn()
            .prepare(
                "SELECT s.kind, s.name, s.signature, s.start_line, s.end_line
                 FROM symbols s JOIN files f ON f.id = s.file_id
                 WHERE f.rel_path = ?1
                 ORDER BY s.start_line, s.id",
            )
            .ok()?;
        let rows = statement
            .query_map(params![rel_path], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .ok()?;

        let mut signatures = Vec::new();
        for (kind, name, signature, start_line, end_line) in rows.flatten() {
            let signature = if signature.trim().is_empty() {
                format!("{kind} {name}")
            } else {
                signature
            };
            signatures.push(format!("L{start_line}-{end_line} {signature}"));
        }
        if signatures.is_empty() {
            None
        } else {
            Some(ContextSlice::AstOutline {
                path: rel_path.to_string(),
                signatures,
            })
        }
    }

    pub fn search_relevant_files(&self, query: &str, limit: usize) -> Vec<ContextSlice> {
        if limit == 0 {
            return Vec::new();
        }
        let tokens = tokens_of(query);
        let mut slices: Vec<ContextSlice> = Vec::new();
        let mut seen_paths: HashSet<String> = HashSet::new();

        if !tokens.is_empty() {
            let mut sql = String::from(
                "SELECT f.rel_path, COUNT(*) AS hits
                 FROM symbols s JOIN files f ON f.id = s.file_id
                 WHERE ",
            );
            for index in 0..tokens.len() {
                if index > 0 {
                    sql.push_str(" OR ");
                }
                sql.push_str(&format!("s.name LIKE ?{}", index + 1));
            }
            sql.push_str(&format!(
                " GROUP BY f.rel_path ORDER BY hits DESC LIMIT ?{}",
                tokens.len() + 1
            ));

            let patterns: Vec<String> = tokens.iter().map(|token| format!("%{token}%")).collect();
            let mut values: Vec<String> = patterns;
            values.push(limit.to_string());

            if let Ok(mut statement) = self.db.conn().prepare(&sql)
                && let Ok(rows) = statement.query_map(params_from_iter(values.iter()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
            {
                for (rel_path, _hits) in rows.flatten() {
                    if slices.len() >= limit {
                        break;
                    }
                    let Some(outline) = self.ast_outline(&rel_path) else {
                        continue;
                    };
                    seen_paths.insert(rel_path);
                    slices.push(rank_outline(outline, query));
                }
            }
        }

        if slices.len() < limit
            && let Some(fts) = fts_query(&tokens)
        {
            for (kind, source_path, body) in self.note_rows(&fts, (limit - slices.len()) * 2, true)
            {
                if slices.len() >= limit {
                    break;
                }
                if seen_paths.contains(&source_path) {
                    continue;
                }
                slices.push(ContextSlice::RagNote {
                    source: format!("{kind}:{source_path}"),
                    relevance: 0.5,
                    text: truncate_text(&body, RAG_NOTE_CHARS),
                });
            }
        }

        slices
    }

    pub fn search_notes(&self, query: &str, limit: usize) -> Vec<ContextSlice> {
        if limit == 0 {
            return Vec::new();
        }
        let tokens = tokens_of(query);
        let Some(fts) = fts_query(&tokens) else {
            return Vec::new();
        };
        self.note_rows(&fts, limit, false)
            .into_iter()
            .map(|(kind, source_path, body)| {
                let source = if source_path.is_empty() {
                    format!("note:{kind}")
                } else {
                    format!("{kind}:{source_path}")
                };
                ContextSlice::RagNote {
                    source,
                    relevance: 1.0,
                    text: truncate_text(&body, RAG_NOTE_CHARS),
                }
            })
            .collect()
    }

    fn note_rows(
        &self,
        fts: &str,
        limit: usize,
        only_with_source: bool,
    ) -> Vec<(String, String, String)> {
        let filter = if only_with_source {
            "AND n.source_path IS NOT NULL AND n.source_path != ''"
        } else {
            ""
        };
        let sql = format!(
            "SELECT n.kind, COALESCE(n.source_path, ''), n.body
             FROM memory_fts JOIN memory_notes n ON n.id = memory_fts.rowid
             WHERE memory_fts MATCH ?1 {filter}
             ORDER BY bm25(memory_fts) LIMIT ?2"
        );
        let Ok(mut statement) = self.db.conn().prepare(&sql) else {
            return Vec::new();
        };
        let Ok(rows) = statement.query_map(params![fts, limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        }) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    pub fn save_note(
        &mut self,
        run_id: &str,
        kind: &str,
        source_path: Option<&str>,
        body: &str,
    ) -> Result<i64, MemoryError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        self.db.conn().execute(
            "INSERT INTO memory_notes (run_id, kind, source_path, body, embedding, created_at)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
            params![run_id, kind, source_path, body, now],
        )?;
        Ok(self.db.conn().last_insert_rowid())
    }

    pub fn prefetch(&self, goal: &str, limit: usize) -> Vec<ContextSlice> {
        if limit == 0 {
            return Vec::new();
        }
        let mut slices = self.search_relevant_files(goal, limit);
        let notes = self.search_notes(goal, (limit / 2).max(1));
        slices.extend(notes);
        slices
    }

    pub fn save_bench_run(&mut self, row: &BenchRunRow) -> Result<(), MemoryError> {
        self.db.conn().execute(
            "INSERT OR REPLACE INTO bench_runs
             (run_id, mode, model_preset, task_id, passed, wall_clock_ms,
              uncached_in, cached_in, output_tokens, cost_usd, steps,
              loops_detected, epoch_compactions, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                row.run_id,
                row.mode,
                row.model_preset,
                row.task_id,
                i64::from(row.passed),
                row.wall_clock_ms as i64,
                row.uncached_in as i64,
                row.cached_in as i64,
                row.output_tokens as i64,
                row.cost_usd,
                row.steps as i64,
                row.loops_detected as i64,
                row.epoch_compactions as i64,
                row.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_bench_runs(&self, limit: usize) -> Result<Vec<BenchRunRow>, MemoryError> {
        let mut statement = self.db.conn().prepare(
            "SELECT run_id, mode, model_preset, task_id, passed, wall_clock_ms,
                    uncached_in, cached_in, output_tokens, cost_usd, steps,
                    loops_detected, epoch_compactions, created_at
             FROM bench_runs
             ORDER BY created_at DESC, run_id DESC
             LIMIT ?1",
        )?;
        let rows = statement.query_map(params![limit as i64], |row| {
            Ok(BenchRunRow {
                run_id: row.get(0)?,
                mode: row.get(1)?,
                model_preset: row.get(2)?,
                task_id: row.get(3)?,
                passed: row.get::<_, i64>(4)? != 0,
                wall_clock_ms: row.get::<_, i64>(5)?.max(0) as u64,
                uncached_in: row.get::<_, i64>(6)?.max(0) as u64,
                cached_in: row.get::<_, i64>(7)?.max(0) as u64,
                output_tokens: row.get::<_, i64>(8)?.max(0) as u64,
                cost_usd: row.get(9)?,
                steps: row.get::<_, i64>(10)?.max(0) as usize,
                loops_detected: row.get::<_, i64>(11)?.max(0) as usize,
                epoch_compactions: row.get::<_, i64>(12)?.max(0) as u32,
                created_at: row.get(13)?,
            })
        })?;
        Ok(rows.flatten().collect())
    }
}

#[cfg(feature = "memory")]
fn rank_outline(slice: ContextSlice, goal: &str) -> ContextSlice {
    match slice {
        ContextSlice::AstOutline { path, signatures } => ContextSlice::AstOutline {
            path,
            signatures: crate::core::context::rank_outline_signatures(
                &signatures,
                goal,
                crate::core::context::OUTLINE_SYMBOL_CAP,
            ),
        },
        other => other,
    }
}

#[cfg(feature = "memory")]
fn is_skipped(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component.as_os_str().to_str(),
            Some(".trine") | Some(".git")
        )
    })
}

#[cfg(feature = "memory")]
fn read_file_meta(path: &Path) -> Option<(i64, Vec<u8>)> {
    let metadata = std::fs::metadata(path).ok()?;
    let mtime_ns = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos() as i64;
    let bytes = std::fs::read(path).ok()?;
    Some((mtime_ns, bytes))
}

#[cfg(feature = "memory")]
fn tokens_of(query: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for raw in query.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if raw.chars().count() < 2 {
            continue;
        }
        let token = raw.to_lowercase();
        if tokens.contains(&token) {
            continue;
        }
        tokens.push(token);
        if tokens.len() >= 8 {
            break;
        }
    }
    tokens
}

#[cfg(feature = "memory")]
fn fts_query(tokens: &[String]) -> Option<String> {
    if tokens.is_empty() {
        return None;
    }
    let parts: Vec<String> = tokens.iter().map(|token| format!("\"{token}\"")).collect();
    Some(parts.join(" OR "))
}

#[cfg(feature = "memory")]
fn truncate_text(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(all(test, feature = "memory"))]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, body: &str) {
        std::fs::write(dir.join(name), body).unwrap();
    }

    #[test]
    fn sync_workspace_is_incremental_and_tracks_symbols() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "lib.rs",
            "pub fn alpha() -> u8 { 1 }\npub struct Beta { field: u8 }\n\
             impl Beta { pub fn go(&self) -> u8 { self.field } }\nmod inner { }\n",
        );

        let mut store = MemoryStore::open(dir.path()).unwrap();
        let first = store.sync_workspace().unwrap();
        assert_eq!(first.added, 1, "{first:?}");
        assert_eq!(first.reparsed, 0, "{first:?}");
        assert!(first.symbols >= 4, "{first:?}");

        let outline = store.ast_outline("lib.rs").expect("outline").render();
        for needle in ["alpha", "Beta", "impl Beta", "mod inner"] {
            assert!(outline.contains(needle), "missing {needle} in:\n{outline}");
        }

        let second = store.sync_workspace().unwrap();
        assert_eq!((second.added, second.reparsed, second.removed), (0, 0, 0));
        assert_eq!(second.unchanged, 1, "{second:?}");
        assert!(second.is_noop());

        write(dir.path(), "lib.rs", "pub fn gamma() -> u8 { 2 }\n");
        let third = store.sync_workspace().unwrap();
        assert_eq!(third.reparsed, 1, "{third:?}");
        let outline = store.ast_outline("lib.rs").unwrap().render();
        assert!(outline.contains("gamma"), "{outline}");
        assert!(!outline.contains("alpha"), "{outline}");

        std::fs::remove_file(dir.path().join("lib.rs")).unwrap();
        let fourth = store.sync_workspace().unwrap();
        assert_eq!(fourth.removed, 1, "{fourth:?}");
        assert!(store.ast_outline("lib.rs").is_none());
    }

    #[test]
    fn notes_fts_stays_in_sync_on_insert_update_delete() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::open(dir.path()).unwrap();
        let id = store
            .save_note(
                "run-1",
                "fact",
                Some("src/net.rs"),
                "функция parse_response читает cache_control и делает retry",
            )
            .unwrap();

        let hits = store.search_notes("parse_response", 5);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(matches!(
            &hits[0],
            ContextSlice::RagNote { source, .. } if source.contains("src/net.rs")
        ));
        assert_eq!(store.search_notes("функция", 5).len(), 1);
        assert!(store.search_notes("отсутствует", 5).is_empty());

        let db = MemoryDb::open(dir.path()).unwrap();
        db.conn()
            .execute(
                "UPDATE memory_notes SET body = ?1 WHERE id = ?2",
                params!["другая заметка про retry policy", id],
            )
            .unwrap();
        assert!(
            store.search_notes("parse_response", 5).is_empty(),
            "AFTER UPDATE must drop the old tokens"
        );
        assert_eq!(store.search_notes("retry", 5).len(), 1);

        db.conn()
            .execute("DELETE FROM memory_notes WHERE id = ?1", params![id])
            .unwrap();
        assert!(
            store.search_notes("retry", 5).is_empty(),
            "AFTER DELETE must drop the row"
        );
    }

    #[test]
    fn prefetch_returns_outline_for_symbol_match() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "net.rs",
            "pub fn parse_response() -> u8 { 0 }\n",
        );
        let mut store = MemoryStore::open(dir.path()).unwrap();
        store.sync_workspace().unwrap();

        let slices = store.prefetch("fix parse_response", 3);
        assert!(
            slices.iter().any(|slice| matches!(
                slice,
                ContextSlice::AstOutline { path, .. } if path == "net.rs"
            )),
            "{slices:?}"
        );
    }
}
