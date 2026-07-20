use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::Connection;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS files (
    path         TEXT PRIMARY KEY,
    size         INTEGER NOT NULL,
    mtime        INTEGER NOT NULL,
    partial_hash TEXT,
    full_hash    TEXT,
    scanned_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_files_size ON files(size);
CREATE INDEX IF NOT EXISTS idx_files_full_hash ON files(full_hash);

CREATE TABLE IF NOT EXISTS quarantine (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    batch           TEXT NOT NULL,
    original_path   TEXT NOT NULL,
    quarantine_path TEXT NOT NULL,
    full_hash       TEXT,
    size            INTEGER,
    moved_at        INTEGER NOT NULL,
    restored        INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_quar_batch ON quarantine(batch);
";

/// Upsert a scanned file. Clears cached hashes when size or mtime changed so a
/// modified file gets re-hashed on the next `dupes` run.
pub const UPSERT_SQL: &str = "\
INSERT INTO files(path, size, mtime, scanned_at) VALUES(?1, ?2, ?3, ?4) \
ON CONFLICT(path) DO UPDATE SET \
  scanned_at = excluded.scanned_at, \
  partial_hash = CASE WHEN files.size <> excluded.size OR files.mtime <> excluded.mtime \
                 THEN NULL ELSE files.partial_hash END, \
  full_hash    = CASE WHEN files.size <> excluded.size OR files.mtime <> excluded.mtime \
                 THEN NULL ELSE files.full_hash END, \
  size = excluded.size, \
  mtime = excluded.mtime";

/// Open (creating if needed) the index database and ensure the schema exists.
pub fn open(path: &Path) -> Result<Connection> {
    // SQLite won't create missing parent directories; do it ourselves so an
    // explicit --db path (or SPEGEL_DB) in a new folder just works.
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
    }
    let conn = Connection::open(path)
        .with_context(|| format!("opening database {}", path.display()))?;
    conn.execute_batch(SCHEMA)?;
    // WAL + NORMAL is a good default for a mostly-append workload.
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    let _ = conn.pragma_update(None, "synchronous", "NORMAL");
    Ok(conn)
}
