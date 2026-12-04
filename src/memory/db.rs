use std::path::Path;
use std::time::Duration;

use rusqlite::Connection;

use super::MemoryError;

pub const TRINE_DIR: &str = ".trine";
pub const DB_FILE: &str = "memory.db";

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS files (
    id          INTEGER PRIMARY KEY,
    rel_path    TEXT NOT NULL UNIQUE,
    mtime_ns    INTEGER NOT NULL,
    content_xxh TEXT NOT NULL,
    line_count  INTEGER NOT NULL,
    lang        TEXT
);

CREATE TABLE IF NOT EXISTS symbols (
    id          INTEGER PRIMARY KEY,
    file_id     INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    kind        TEXT NOT NULL,
    name        TEXT NOT NULL,
    signature   TEXT NOT NULL,
    start_line  INTEGER NOT NULL,
    end_line    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name);
CREATE INDEX IF NOT EXISTS idx_symbols_file ON symbols(file_id);

CREATE TABLE IF NOT EXISTS memory_notes (
    id          INTEGER PRIMARY KEY,
    run_id      TEXT NOT NULL,
    kind        TEXT NOT NULL,
    source_path TEXT,
    body        TEXT NOT NULL,
    embedding   BLOB,
    created_at  INTEGER NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
    title,
    body,
    content='memory_notes',
    content_rowid='id',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS memory_notes_ai AFTER INSERT ON memory_notes BEGIN
    INSERT INTO memory_fts(rowid, title, body)
    VALUES (new.id, COALESCE(new.source_path, new.kind), new.body);
END;

CREATE TRIGGER IF NOT EXISTS memory_notes_ad AFTER DELETE ON memory_notes BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, title, body)
    VALUES ('delete', old.id, COALESCE(old.source_path, old.kind), old.body);
END;

CREATE TRIGGER IF NOT EXISTS memory_notes_au AFTER UPDATE ON memory_notes BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, title, body)
    VALUES ('delete', old.id, COALESCE(old.source_path, old.kind), old.body);
    INSERT INTO memory_fts(rowid, title, body)
    VALUES (new.id, COALESCE(new.source_path, new.kind), new.body);
END;

CREATE TABLE IF NOT EXISTS artifacts (
    id          TEXT PRIMARY KEY,
    path        TEXT NOT NULL,
    byte_size   INTEGER NOT NULL,
    line_count  INTEGER NOT NULL,
    created_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS bench_runs (
    run_id              TEXT PRIMARY KEY,
    mode                TEXT NOT NULL,
    model_preset        TEXT NOT NULL,
    task_id             TEXT NOT NULL,
    passed              INTEGER NOT NULL,
    wall_clock_ms       INTEGER NOT NULL,
    uncached_in         INTEGER NOT NULL,
    cached_in           INTEGER NOT NULL,
    output_tokens       INTEGER NOT NULL,
    cost_usd            REAL NOT NULL,
    steps               INTEGER NOT NULL,
    loops_detected      INTEGER NOT NULL,
    epoch_compactions   INTEGER NOT NULL DEFAULT 0,
    created_at          INTEGER NOT NULL
);
"#;

pub struct MemoryDb {
    conn: Connection,
}

impl MemoryDb {
    pub fn open(root: &Path) -> Result<Self, MemoryError> {
        let dir = root.join(TRINE_DIR);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(DB_FILE);
        let conn = Connection::open(&path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        conn.execute_batch("PRAGMA synchronous = NORMAL;\nPRAGMA foreign_keys = ON;")?;
        conn.execute_batch(SCHEMA)?;
        migrate_bench_runs(&conn)?;
        Ok(Self { conn })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }
}

fn migrate_bench_runs(conn: &Connection) -> Result<(), MemoryError> {
    let mut stmt = conn.prepare("PRAGMA table_info(bench_runs)")?;
    let mut rows = stmt.query([])?;
    let mut has_epoch_compactions = false;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == "epoch_compactions" {
            has_epoch_compactions = true;
            break;
        }
    }
    drop(rows);
    drop(stmt);
    if !has_epoch_compactions {
        conn.execute_batch(
            "ALTER TABLE bench_runs ADD COLUMN epoch_compactions INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_old_bench_runs_without_epoch_compactions() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_dir = dir.path().join(TRINE_DIR);
        std::fs::create_dir_all(&db_dir).unwrap();
        {
            let conn = Connection::open(db_dir.join(DB_FILE)).unwrap();
            conn.execute_batch(
                "CREATE TABLE bench_runs (\n                     run_id TEXT PRIMARY KEY,\n                     mode TEXT NOT NULL,\n                     model_preset TEXT NOT NULL,\n                     task_id TEXT NOT NULL,\n                     passed INTEGER NOT NULL,\n                     wall_clock_ms INTEGER NOT NULL,\n                     uncached_in INTEGER NOT NULL,\n                     cached_in INTEGER NOT NULL,\n                     output_tokens INTEGER NOT NULL,\n                     cost_usd REAL NOT NULL,\n                     steps INTEGER NOT NULL,\n                     loops_detected INTEGER NOT NULL,\n                     created_at INTEGER NOT NULL\n                 );\n                 INSERT INTO bench_runs VALUES\n                     ('old', 'basic', 'm', 't', 1, 10, 5, 0, 3, 0.0, 2, 0, 123);",
            )
            .unwrap();
        }

        let store = super::super::MemoryStore::open(dir.path()).unwrap();
        let rows = store.list_bench_runs(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].run_id, "old");
        assert_eq!(rows[0].epoch_compactions, 0);
    }
}
