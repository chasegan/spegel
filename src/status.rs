use std::path::Path;

use anyhow::Result;

use crate::db;
use crate::resolve;
use crate::util::{ago, human_bytes};

/// Print a durable progress snapshot derived entirely from the index. Because it
/// only reads persisted state, the numbers are identical across restarts — a
/// resumed job's progress is never lost.
pub fn run(explicit_db: Option<&Path>) -> Result<()> {
    let db_path = resolve::discover(explicit_db)?;
    let conn = db::open(&db_path)?;

    let (files, bytes): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM files",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    let last_scan: Option<i64> = conn
        .query_row("SELECT MAX(scanned_at) FROM files", [], |r| r.get(0))
        .ok()
        .flatten();

    // Files that share a size with another file — the set the funnel must hash.
    let (cand_files, cand_bytes): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM files WHERE size > 0 AND size IN \
         (SELECT size FROM files WHERE size > 0 GROUP BY size HAVING COUNT(*) > 1)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    let sample_hashed: i64 =
        conn.query_row("SELECT COUNT(*) FROM files WHERE partial_hash IS NOT NULL", [], |r| {
            r.get(0)
        })?;
    let full_hashed: i64 =
        conn.query_row("SELECT COUNT(*) FROM files WHERE full_hash IS NOT NULL", [], |r| r.get(0))?;

    // Confirmed duplicate groups so far (from whatever full hashes are cached).
    let (groups, redundant, reclaimable) = {
        let mut stmt = conn.prepare(
            "SELECT size, COUNT(*) FROM files WHERE full_hash IS NOT NULL \
             GROUP BY full_hash HAVING COUNT(*) > 1",
        )?;
        let mut g = 0i64;
        let mut red = 0i64;
        let mut recl = 0i64;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (size, count) = row?;
            g += 1;
            red += count - 1;
            recl += size * (count - 1);
        }
        (g, red, recl)
    };

    println!("Index: {}", db_path.display());
    match last_scan {
        Some(t) => println!("Last scan: {}", ago(t)),
        None => println!("Last scan: never — run `spegel scan <root>`"),
    }
    println!();
    println!("Indexed        {files} files, {}", human_bytes(bytes as u64));
    println!(
        "Dup candidates {cand_files} files, {} (share a size with another file)",
        human_bytes(cand_bytes as u64)
    );
    println!(
        "Sample-hashed  {sample_hashed} / {cand_files}{}",
        pct(sample_hashed, cand_files)
    );
    println!("Full-hashed    {full_hashed} files");
    println!();
    if groups > 0 {
        println!(
            "Duplicates so far: {groups} groups, {redundant} redundant files, {} reclaimable.",
            human_bytes(reclaimable as u64)
        );
    } else {
        println!("Duplicates so far: none confirmed yet.");
    }

    // Outstanding quarantine batches that could still be restored.
    let pending: i64 = conn
        .query_row("SELECT COUNT(*) FROM quarantine WHERE restored = 0", [], |r| r.get(0))
        .unwrap_or(0);
    if pending > 0 {
        println!("\nQuarantine: {pending} files quarantined and not yet restored.");
    }
    Ok(())
}

fn pct(done: i64, total: i64) -> String {
    if total <= 0 {
        String::new()
    } else {
        format!("  ({:.0}%)", 100.0 * done as f64 / total as f64)
    }
}
