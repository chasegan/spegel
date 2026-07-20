use std::path::Path;

use anyhow::Result;
use rusqlite::Connection;

use crate::db;
use crate::resolve;
use crate::util::human_bytes;

/// Estimate the hashing workload purely from indexed metadata — no file reads.
/// Answers "how many files actually need hashing?" before a long `dupes` run.
pub fn run(explicit_db: Option<&Path>, mbps: u64) -> Result<()> {
    let db_path = resolve::discover(explicit_db)?;
    let conn = db::open(&db_path)?;

    let (files, bytes): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM files",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    // Stage 1: files that share a size with at least one other file.
    let (cand_files, cand_bytes): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM files WHERE size > 0 AND size IN \
         (SELECT size FROM files WHERE size > 0 GROUP BY size HAVING COUNT(*) > 1)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let cand_groups: i64 = conn.query_row(
        "SELECT COUNT(*) FROM (SELECT size FROM files WHERE size > 0 \
         GROUP BY size HAVING COUNT(*) > 1)",
        [],
        |r| r.get(0),
    )?;

    println!("Index: {}", db_path.display());
    println!("Indexed             {} files, {}", commas(files), human_bytes(bytes as u64));

    if cand_files == 0 {
        println!("\nNo two files share a size — nothing needs hashing. 🎉");
        return Ok(());
    }

    println!(
        "\nShare a size (hash candidates):\n  {} files in {} size groups, {}",
        commas(cand_files),
        commas(cand_groups),
        human_bytes(cand_bytes as u64),
    );

    // The clusters that worried you: many files at the exact same size.
    println!("\nLargest same-size clusters:");
    {
        let mut stmt = conn.prepare(
            "SELECT size, COUNT(*) c FROM files WHERE size > 0 \
             GROUP BY size HAVING c > 1 ORDER BY c DESC, size DESC LIMIT 8",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (size, count) = row?;
            println!(
                "  {:>9} × {:>10}  = {}",
                commas(count),
                human_bytes(size as u64),
                human_bytes((size * count) as u64),
            );
        }
    }

    // Stage 2 workload: candidates not yet sample-hashed.
    let (need_sample, need_sample_bytes): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM files WHERE partial_hash IS NULL \
         AND size > 0 AND size IN \
         (SELECT size FROM files WHERE size > 0 GROUP BY size HAVING COUNT(*) > 1)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    // Stage 3 workload confirmed so far: files that still collide after sampling
    // (same size AND same sample hash) and don't yet have a full hash.
    let (need_full, need_full_bytes): (i64, i64) = confirmed_full_needed(&conn)?;

    println!("\nWork remaining:");
    if need_sample > 0 {
        println!(
            "  sample-hash  {} files ({} at ~12 KB/read — cheap)",
            commas(need_sample),
            human_bytes(need_sample_bytes as u64),
        );
    } else {
        println!("  sample-hash  done ✓");
    }
    println!(
        "  full-hash    {} files confirmed so far, {}",
        commas(need_full),
        human_bytes(need_full_bytes as u64),
    );
    if need_sample > 0 {
        println!(
            "               up to {} more / {} may need it until sampling narrows it down",
            commas(need_sample),
            human_bytes(need_sample_bytes as u64),
        );
    }

    // Rough time for the bytes that would actually be read in full.
    let worst_full_bytes = (need_full_bytes + need_sample_bytes) as u64;
    let secs = worst_full_bytes as f64 / (mbps as f64 * 1_000_000.0);
    println!(
        "\nRough full-hash time @ {} MB/s: ~{} (worst case, disk-dependent)",
        mbps,
        fmt_duration(secs),
    );
    if need_sample > 0 {
        println!("Tip: run `spegel dupes` — the sample stage is cheap and usually shrinks the full-hash set a lot; check `spegel plan` again after to see the real number.");
    }
    Ok(())
}

/// Files that share both a size and a sample hash (so they still need a full
/// hash to confirm), and don't already have one. Only meaningful for candidates
/// that have been sample-hashed.
fn confirmed_full_needed(conn: &Connection) -> Result<(i64, i64)> {
    let row = conn.query_row(
        "WITH dup AS ( \
            SELECT size, partial_hash FROM files \
            WHERE partial_hash IS NOT NULL \
            GROUP BY size, partial_hash HAVING COUNT(*) > 1 \
         ) \
         SELECT COUNT(*), COALESCE(SUM(size), 0) FROM files \
         WHERE full_hash IS NULL \
           AND (size, partial_hash) IN (SELECT size, partial_hash FROM dup)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(row)
}

/// Thousands-separated integer, e.g. `481,203`.
fn commas(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

fn fmt_duration(secs: f64) -> String {
    if secs < 90.0 {
        format!("{:.0}s", secs)
    } else if secs < 5400.0 {
        format!("{:.0} min", secs / 60.0)
    } else {
        format!("{:.1} h", secs / 3600.0)
    }
}
