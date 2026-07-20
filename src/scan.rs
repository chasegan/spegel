use std::path::Path;

use anyhow::{Context, Result};
use jwalk::WalkDir;
use rusqlite::params;

use crate::db;
use crate::util::{human_bytes, mtime_secs, now_secs, spinner};

/// Walk `root` and upsert file metadata into the index. Incremental: unchanged
/// files keep their cached hashes; files that disappeared under `root` since the
/// previous scan are pruned.
pub fn run(db_path: &Path, root: &Path, jobs: usize) -> Result<()> {
    crate::util::install_pool(jobs);

    let root = dunce::canonicalize(root)
        .with_context(|| format!("resolving root {}", root.display()))?;
    let root_str = root.to_string_lossy().to_string();

    let mut conn = db::open(db_path)?;
    let run_ts = now_secs();

    let pb = spinner("Scanning");
    let mut count: u64 = 0;
    let mut bytes: u64 = 0;

    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare(db::UPSERT_SQL)?;
        for entry in WalkDir::new(&root).skip_hidden(false) {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue, // unreadable dir/file — skip, don't abort a 500k-file scan
            };
            // Only regular files; symlinks report is_file()==false and are skipped.
            if !entry.file_type().is_file() {
                continue;
            }
            let md = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let size = md.len();
            let path = entry.path();
            stmt.execute(params![
                path.to_string_lossy(),
                size as i64,
                mtime_secs(&md),
                run_ts
            ])?;

            count += 1;
            bytes += size;
            if count % 2000 == 0 {
                pb.set_message(format!("{count} files, {}", human_bytes(bytes)));
                pb.tick();
            }
        }
    }

    // Prune rows for files that vanished under this root since we started.
    let prefix = format!("{}{}%", root_str, std::path::MAIN_SEPARATOR);
    let removed = tx.execute(
        "DELETE FROM files WHERE path LIKE ?1 AND scanned_at < ?2",
        params![prefix, run_ts],
    )?;
    tx.commit()?;

    pb.finish_and_clear();
    println!(
        "Indexed {count} files ({}) under {}",
        human_bytes(bytes),
        root_str
    );
    if removed > 0 {
        println!("Pruned {removed} entries for files no longer present.");
    }
    Ok(())
}
