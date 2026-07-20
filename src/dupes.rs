use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{params, Connection};

use crate::db;
use crate::hashing;
use crate::util::{bar, human_bytes};

/// A single file that belongs to a duplicate group.
#[derive(Clone)]
pub struct FileMeta {
    pub path: String,
    pub size: i64,
    pub mtime: i64,
}

/// A set of two or more byte-identical files.
pub struct Group {
    pub full_hash: String,
    pub size: i64,
    pub files: Vec<FileMeta>,
}

impl Group {
    /// Bytes that could be reclaimed by keeping one copy.
    pub fn reclaimable(&self) -> i64 {
        self.size * (self.files.len() as i64 - 1)
    }
}

struct Row {
    path: String,
    size: i64,
    mtime: i64,
    partial: Option<String>,
    full: Option<String>,
}

/// Files hashed per committed chunk. Bounds how much hashing work a Ctrl-C can
/// discard; cached hashes let the next run resume where this one stopped.
const CHUNK: usize = 4096;

/// Run the size -> sample-hash -> full-hash funnel and return duplicate groups,
/// largest reclaimable-space first. Hashes are cached back into the index so
/// repeat runs are cheap. The bool is `true` if hashing was interrupted before
/// completing, in which case the returned groups are incomplete.
pub fn find_groups(conn: &mut Connection) -> Result<(Vec<Group>, bool)> {
    // Stage 1: only files whose size is shared by another file can be duplicates.
    let mut rows: Vec<Row> = {
        let mut stmt = conn.prepare(
            "SELECT path, size, mtime, partial_hash, full_hash FROM files \
             WHERE size > 0 AND size IN \
               (SELECT size FROM files WHERE size > 0 GROUP BY size HAVING COUNT(*) > 1)",
        )?;
        let it = stmt.query_map([], |r| {
            Ok(Row {
                path: r.get(0)?,
                size: r.get(1)?,
                mtime: r.get(2)?,
                partial: r.get(3)?,
                full: r.get(4)?,
            })
        })?;
        it.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if rows.is_empty() {
        return Ok((vec![], false));
    }

    // Stage 2: sample-hash the survivors, then keep only (size, sample) collisions.
    if compute_missing(conn, &mut rows, false)? {
        return Ok((vec![], true));
    }
    let mut buckets: HashMap<(i64, &str), Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        if let Some(p) = &r.partial {
            buckets.entry((r.size, p.as_str())).or_default().push(i);
        }
    }
    let keep: HashSet<usize> = buckets
        .values()
        .filter(|v| v.len() > 1)
        .flatten()
        .copied()
        .collect();
    let mut rows: Vec<Row> = rows
        .into_iter()
        .enumerate()
        .filter(|(i, _)| keep.contains(i))
        .map(|(_, r)| r)
        .collect();
    if rows.is_empty() {
        return Ok((vec![], false));
    }

    // Stage 3: full-hash the finalists and group by exact content.
    if compute_missing(conn, &mut rows, true)? {
        return Ok((vec![], true));
    }
    let mut by_full: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        if let Some(f) = &r.full {
            by_full.entry(f.as_str()).or_default().push(i);
        }
    }

    let mut groups: Vec<Group> = by_full
        .into_iter()
        .filter(|(_, idxs)| idxs.len() > 1)
        .map(|(h, idxs)| {
            let files = idxs
                .iter()
                .map(|&i| FileMeta {
                    path: rows[i].path.clone(),
                    size: rows[i].size,
                    mtime: rows[i].mtime,
                })
                .collect::<Vec<_>>();
            Group {
                full_hash: h.to_string(),
                size: rows[idxs[0]].size,
                files,
            }
        })
        .collect();

    groups.sort_by(|a, b| b.reclaimable().cmp(&a.reclaimable()));
    Ok((groups, false))
}

/// Compute and persist missing partial (or full) hashes for the given rows, in
/// parallel, committing every `CHUNK` files. Updates both the database and the
/// in-memory rows. Returns `true` if a Ctrl-C interrupted the run before all
/// hashes were computed (already-computed hashes are persisted and reused next
/// run).
fn compute_missing(conn: &mut Connection, rows: &mut [Row], full: bool) -> Result<bool> {
    let mut todo: Vec<(usize, String)> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| if full { r.full.is_none() } else { r.partial.is_none() })
        .map(|(i, r)| (i, r.path.clone()))
        .collect();
    if todo.is_empty() {
        return Ok(false);
    }

    // Read in path order so parallel workers touch neighbouring files. On a
    // spinning disk this keeps the head in one region instead of thrashing
    // between scattered files; on an SSD it costs nothing. Chunks then map to
    // contiguous path ranges.
    todo.sort_by(|a, b| a.1.cmp(&b.1));

    let pb = bar(
        todo.len() as u64,
        if full { "Hashing (full) " } else { "Hashing (sample)" },
    );
    let column = if full { "full_hash" } else { "partial_hash" };
    let sql = format!("UPDATE files SET {} = ?1 WHERE path = ?2", column);

    let mut interrupted = false;
    for chunk in todo.chunks(CHUNK) {
        if crate::signal::stopped() {
            interrupted = true;
            break;
        }
        let results: Vec<(usize, Option<String>)> = chunk
            .par_iter()
            .map(|(i, path)| {
                let p = Path::new(path);
                let h = if full {
                    hashing::full_hash(p)
                } else {
                    hashing::partial_hash(p)
                };
                pb.inc(1);
                (*i, h.ok())
            })
            .collect();

        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(&sql)?;
            for (i, h) in &results {
                if let Some(h) = h {
                    stmt.execute(params![h, rows[*i].path])?;
                    if full {
                        rows[*i].full = Some(h.clone());
                    } else {
                        rows[*i].partial = Some(h.clone());
                    }
                }
            }
        }
        tx.commit()?;
    }
    pb.finish_and_clear();
    Ok(interrupted)
}

use std::sync::atomic::{AtomicU8, Ordering};

/// Selected keeper policy (see `cli::KeepRule`), set once at startup.
static KEEP_RULE: AtomicU8 = AtomicU8::new(0);

/// Record which copy of each duplicate group to keep.
pub fn set_keep_rule(rule: crate::cli::KeepRule) {
    KEEP_RULE.store(rule as u8, Ordering::Relaxed);
}

/// Character length of a path's folder component (everything before the last
/// separator) — a short folder path means a top-level, organized location.
fn folder_len(path: &str) -> usize {
    path.rfind(['/', '\\']).unwrap_or(0)
}

/// Number of directory levels in a path.
fn depth(path: &str) -> usize {
    path.bytes().filter(|&b| b == b'/' || b == b'\\').count()
}

/// Is `a` a better copy to keep than `b`, under the active policy? Every policy
/// falls through to shortest full path then lexicographic order, so the result
/// is always deterministic.
fn better_keeper(a: &FileMeta, b: &FileMeta) -> bool {
    match KEEP_RULE.load(Ordering::Relaxed) {
        // Oldest
        2 => (a.mtime, a.path.len(), &a.path) < (b.mtime, b.path.len(), &b.path),
        // Shallowest (fewest folder levels)
        1 => {
            (depth(&a.path), a.path.len(), a.mtime, &a.path)
                < (depth(&b.path), b.path.len(), b.mtime, &b.path)
        }
        // ShortestFolder (default): shortest folder path wins
        _ => {
            (folder_len(&a.path), a.path.len(), a.mtime, &a.path)
                < (folder_len(&b.path), b.path.len(), b.mtime, &b.path)
        }
    }
}

/// Index of the copy to keep in a duplicate group (the rest are quarantined).
pub fn keeper_index(files: &[FileMeta]) -> usize {
    let mut best = 0;
    for i in 1..files.len() {
        if better_keeper(&files[i], &files[best]) {
            best = i;
        }
    }
    best
}

/// Human-readable duplicate report.
pub fn run(explicit_db: Option<&Path>, jobs: usize, json: bool) -> Result<()> {
    crate::util::install_pool(jobs);
    let db_path = crate::resolve::discover(explicit_db)?;
    let mut conn = db::open(&db_path)?;
    let (groups, interrupted) = find_groups(&mut conn)?;

    if json {
        print_json(&groups);
        return Ok(());
    }

    if interrupted {
        println!("Interrupted before hashing finished. Progress saved — re-run `spegel dupes` to continue.");
        return Ok(());
    }

    if groups.is_empty() {
        println!("No exact duplicates found. 🎉");
        return Ok(());
    }

    let total_reclaim: i64 = groups.iter().map(|g| g.reclaimable()).sum();
    let total_extra: usize = groups.iter().map(|g| g.files.len() - 1).sum();

    for g in &groups {
        let keep = keeper_index(&g.files);
        println!(
            "\n{} × {} copies  (reclaimable {})",
            human_bytes(g.size as u64),
            g.files.len(),
            human_bytes(g.reclaimable() as u64),
        );
        for (i, f) in g.files.iter().enumerate() {
            let marker = if i == keep { "KEEP " } else { "dup  " };
            println!("  {marker}{}", f.path);
        }
    }

    println!(
        "\n{} duplicate groups, {} redundant files, {} reclaimable.",
        groups.len(),
        total_extra,
        human_bytes(total_reclaim as u64),
    );
    println!("Run `spegel quarantine` to preview a safe, reversible cleanup.");
    Ok(())
}

fn print_json(groups: &[Group]) {
    let arr: Vec<serde_json::Value> = groups
        .iter()
        .map(|g| {
            let keep = keeper_index(&g.files);
            serde_json::json!({
                "full_hash": g.full_hash,
                "size": g.size,
                "count": g.files.len(),
                "reclaimable": g.reclaimable(),
                "keeper": g.files[keep].path,
                "files": g.files.iter().map(|f| serde_json::json!({
                    "path": f.path,
                    "mtime": f.mtime,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&arr).unwrap_or_default());
}

/// Build the quarantine destination path that mirrors an original path under a
/// quarantine root, so restores are unambiguous. `D:\a\b.jpg` -> `<root>\D\a\b.jpg`.
pub fn mirror_path(qroot: &Path, original: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = qroot.to_path_buf();
    for comp in original.components() {
        match comp {
            Component::Prefix(p) => {
                let s = p.as_os_str().to_string_lossy().replace([':', '\\', '/'], "");
                if !s.is_empty() {
                    out.push(s);
                }
            }
            Component::Normal(s) => out.push(s),
            _ => {}
        }
    }
    out
}
