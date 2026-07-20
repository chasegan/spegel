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

/// Run the size -> sample-hash -> full-hash funnel and return duplicate groups,
/// largest reclaimable-space first. Hashes are cached back into the index so
/// repeat runs are cheap.
pub fn find_groups(conn: &mut Connection) -> Result<Vec<Group>> {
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
        return Ok(vec![]);
    }

    // Stage 2: sample-hash the survivors, then keep only (size, sample) collisions.
    compute_missing(conn, &mut rows, false)?;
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
        return Ok(vec![]);
    }

    // Stage 3: full-hash the finalists and group by exact content.
    compute_missing(conn, &mut rows, true)?;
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
    Ok(groups)
}

/// Compute and persist missing partial (or full) hashes for the given rows, in
/// parallel. Updates both the database and the in-memory rows.
fn compute_missing(conn: &mut Connection, rows: &mut [Row], full: bool) -> Result<()> {
    let todo: Vec<(usize, String)> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| if full { r.full.is_none() } else { r.partial.is_none() })
        .map(|(i, r)| (i, r.path.clone()))
        .collect();
    if todo.is_empty() {
        return Ok(());
    }

    let pb = bar(
        todo.len() as u64,
        if full { "Hashing (full) " } else { "Hashing (sample)" },
    );
    let results: Vec<(usize, Option<String>)> = todo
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
    pb.finish_and_clear();

    let column = if full { "full_hash" } else { "partial_hash" };
    let sql = format!("UPDATE files SET {} = ?1 WHERE path = ?2", column);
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
    Ok(())
}

/// Pick which file in a group to keep: oldest mtime wins (most likely the
/// original), then shortest path, then lexicographic order for determinism.
pub fn keeper_index(files: &[FileMeta]) -> usize {
    let mut best = 0;
    for i in 1..files.len() {
        let a = &files[best];
        let b = &files[i];
        if (b.mtime, b.path.len(), &b.path) < (a.mtime, a.path.len(), &a.path) {
            best = i;
        }
    }
    best
}

/// Human-readable duplicate report.
pub fn run(db_path: &Path, jobs: usize, json: bool) -> Result<()> {
    crate::util::install_pool(jobs);
    let mut conn = db::open(db_path)?;
    let groups = find_groups(&mut conn)?;

    if json {
        print_json(&groups);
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
