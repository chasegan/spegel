use std::path::{Path, MAIN_SEPARATOR};

use anyhow::{Context, Result};
use jwalk::WalkDir;
use rusqlite::{params, Connection};

use crate::db;
use crate::resolve;
use crate::util::{human_bytes, mtime_secs, now_secs, spinner};

/// Files committed per transaction. Small enough that a Ctrl-C loses only a
/// second or two of work; large enough that per-transaction overhead is
/// negligible across a 500k-file library.
const BATCH: usize = 8192;

type Record = (String, i64, i64); // (path, size, mtime)

/// Walk `root` and upsert file metadata into the index. Incremental: unchanged
/// files keep their cached hashes so `dupes` never re-reads them. Commits in
/// batches and honours Ctrl-C, so an interrupted scan resumes cleanly on the
/// next run. Files that vanished under `root` are pruned only on a *complete*
/// scan (an interrupted scan hasn't seen every file, so it never prunes).
pub fn run(explicit_db: Option<&Path>, root: &Path, jobs: usize) -> Result<()> {
    crate::util::install_pool(jobs);

    let root = dunce::canonicalize(root)
        .with_context(|| format!("resolving root {}", root.display()))?;
    let root_str = root.to_string_lossy().to_string();

    let db_path = resolve::for_scan(explicit_db, &root)?;
    let mut conn = db::open(&db_path)?;
    let run_ts = now_secs();

    let pb = spinner("Scanning");
    let mut count: u64 = 0;
    let mut bytes: u64 = 0;
    let mut batch: Vec<Record> = Vec::with_capacity(BATCH);
    let mut interrupted = false;

    // Prune spegel's own metadata directory so the index and quarantine never
    // index themselves.
    let walker = WalkDir::new(&root)
        .skip_hidden(false)
        .process_read_dir(|_, _, _, children| {
            children.retain(|res| {
                res.as_ref()
                    .map(|e| e.path().file_name().and_then(|n| n.to_str()) != Some(resolve::DIR))
                    .unwrap_or(true)
            });
        });

    for entry in walker {
        if crate::signal::stopped() {
            interrupted = true;
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue, // unreadable dir/file — skip, don't abort the whole scan
        };
        if !entry.file_type().is_file() {
            continue; // symlinks report is_file()==false and are skipped
        }
        let md = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let size = md.len();
        batch.push((
            entry.path().to_string_lossy().into_owned(),
            size as i64,
            mtime_secs(&md),
        ));
        count += 1;
        bytes += size;

        if batch.len() >= BATCH {
            flush(&mut conn, &batch, run_ts)?;
            batch.clear();
            pb.set_message(format!("{count} files, {}", human_bytes(bytes)));
            pb.tick();
        }
    }
    if !batch.is_empty() {
        flush(&mut conn, &batch, run_ts)?;
    }
    pb.finish_and_clear();

    if interrupted {
        println!(
            "Interrupted after indexing {count} files ({}). Progress saved — re-run `spegel scan {}` to continue.",
            human_bytes(bytes),
            root_str,
        );
        return Ok(());
    }

    // Complete scan: prune entries for files that disappeared under this root.
    let prefix = format!("{}{}%", root_str, MAIN_SEPARATOR);
    let removed = conn.execute(
        "DELETE FROM files WHERE path LIKE ?1 AND scanned_at < ?2",
        params![prefix, run_ts],
    )?;

    println!("Indexed {count} files ({}) under {}", human_bytes(bytes), root_str);
    if removed > 0 {
        println!("Pruned {removed} entries for files no longer present.");
    }
    println!("Index: {}", db_path.display());
    Ok(())
}

/// Commit one batch of records in a single transaction.
fn flush(conn: &mut Connection, batch: &[Record], run_ts: i64) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare(db::UPSERT_SQL)?;
        for (path, size, mtime) in batch {
            stmt.execute(params![path, size, mtime, run_ts])?;
        }
    }
    tx.commit()?;
    Ok(())
}
