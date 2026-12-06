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

use std::collections::HashMap as StdHashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

/// Selected keeper policy (see `cli::KeepRule`), set once at startup.
static KEEP_RULE: AtomicU8 = AtomicU8::new(0);

/// Record which copy of each duplicate group to keep.
pub fn set_keep_rule(rule: crate::cli::KeepRule) {
    KEEP_RULE.store(rule as u8, Ordering::Relaxed);
}

/// Default words that mark a folder as an unsorted device/card dump. A copy
/// inside such a folder never beats a copy outside one. Overridable via
/// `.spegel/dumpwords.txt` (one word per line, case-insensitive substring).
pub const DEFAULT_DUMP_WORDS: &[&str] = &[
    "dump",
    "sdcard",
    "sd_card",
    "sd card",
    "dcim",
    "phone",
    "ipad",
    "image sync",
    "camera roll",
    "to_sort",
    "to sort",
];

const DUMP_WORDS_HEADER: &str = "\
# spegel dump words — a folder whose path contains any of these words
# (case-insensitive) is treated as an unsorted device/card dump. When a
# duplicate exists both inside and outside such a folder, the copy OUTSIDE is
# kept and the dump copy is quarantined, regardless of path length.
# One word per line. Lines starting with # are ignored.
";

/// Library-level knowledge that shapes keeper selection: the protected list
/// (protected copies always win) and the dump-word list (dump copies always
/// lose). Loaded once per run via `init_keeper_prefs`.
struct KeeperPrefs {
    matcher: crate::protect::Matcher,
    dump_words: Vec<String>,
    /// Library root as a lowercase string, stripped from paths before the
    /// dump-word test so words in the root itself don't count.
    root_lower: String,
    cache: Mutex<StdHashMap<String, KeeperClass>>,
}

static PREFS: OnceLock<KeeperPrefs> = OnceLock::new();

/// Path of the dump-word list, alongside the index.
pub fn dump_words_path(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("dumpwords.txt")
}

/// Load the dump-word list, writing the defaults to disk on first use so the
/// user can see and edit them.
pub fn load_dump_words(db_path: &Path) -> Vec<String> {
    let p = dump_words_path(db_path);
    match std::fs::read_to_string(&p) {
        Ok(content) => content
            .lines()
            .map(|l| l.trim().to_lowercase())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect(),
        Err(_) => {
            let mut body = String::from(DUMP_WORDS_HEADER);
            for w in DEFAULT_DUMP_WORDS {
                body.push_str(w);
                body.push('\n');
            }
            let _ = std::fs::write(&p, body);
            DEFAULT_DUMP_WORDS.iter().map(|w| w.to_string()).collect()
        }
    }
}

/// Load the protected and dump-word lists for keeper selection. Safe to call
/// once per process; later calls are ignored. Commands that never pick keepers
/// (scan, sync, status...) needn't call it.
pub fn init_keeper_prefs(db_path: &Path) {
    let matcher = crate::protect::Matcher::build(&crate::protect::load(db_path));
    let dump_words = load_dump_words(db_path);
    let root_lower = db_path
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let _ = PREFS.set(KeeperPrefs {
        matcher,
        dump_words,
        root_lower,
        cache: Mutex::new(StdHashMap::new()),
    });
}

/// What we know about the folder a copy lives in, used before the `--keep`
/// policy. Lower is better on the first two fields; `album_date` is compared
/// only when both copies have one (earlier wins).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct KeeperClass {
    /// 0 if inside a protected folder, else 1.
    unprotected: u8,
    /// 1 if inside a dump-like folder, else 0.
    dumpy: u8,
    /// Date parsed from the top-level album folder name (YYYY_MM_DD, YYYY_MM
    /// or YYYY, with `_`, `-` or space separators), as YYYYMMDD with missing
    /// parts zeroed. The first dated folder a photo landed in is its album;
    /// later dated folders holding the same file are uncleared cards.
    album_date: Option<u32>,
}

const NEUTRAL_CLASS: KeeperClass = KeeperClass {
    unprotected: 1,
    dumpy: 0,
    album_date: None,
};

/// Parse a leading date from a folder name. Accepts `2019_05_05_...`,
/// `2016_11_Mahia`, `2019_Fujifilm`, `2025-02-09-sailing`; rejects anything
/// that isn't a plausible calendar date, so `04_party` or `100SEALF` get None.
fn leading_date(name: &str) -> Option<u32> {
    let b = name.as_bytes();
    let num = |from: usize, len: usize| -> Option<u32> {
        if from + len > b.len() || !b[from..from + len].iter().all(|c| c.is_ascii_digit()) {
            return None;
        }
        // The run of digits must end exactly here (so 20160101 isn't read as 2016).
        if b.get(from + len).is_some_and(|c| c.is_ascii_digit()) {
            return None;
        }
        name[from..from + len].parse().ok()
    };
    let sep = |i: usize| matches!(b.get(i), Some(b'_') | Some(b'-') | Some(b' '));
    let year = num(0, 4)?;
    if !(1900..=2100).contains(&year) {
        return None;
    }
    let mut month = 0;
    let mut day = 0;
    if sep(4) {
        if let Some(m) = num(5, 2) {
            if (1..=12).contains(&m) {
                month = m;
                if sep(7) {
                    if let Some(d) = num(8, 2) {
                        if (1..=31).contains(&d) {
                            day = d;
                        }
                    }
                }
            }
        }
    }
    Some(year * 10000 + month * 100 + day)
}

/// Keeper class of a path, memoised per folder.
fn keeper_class(path: &str) -> KeeperClass {
    let Some(prefs) = PREFS.get() else {
        return NEUTRAL_CLASS;
    };
    let dir = &path[..folder_len(path)];
    if let Some(v) = prefs.cache.lock().ok().and_then(|c| c.get(dir).copied()) {
        return v;
    }
    let protected = prefs.matcher.is_protected(path);
    let mut rel = dir.to_lowercase();
    if !prefs.root_lower.is_empty() && rel.starts_with(&prefs.root_lower) {
        rel = rel[prefs.root_lower.len()..].to_string();
    }
    let dumpy = prefs.dump_words.iter().any(|w| rel.contains(w.as_str()));
    let top = rel
        .trim_start_matches(['/', '\\'])
        .split(['/', '\\'])
        .next()
        .unwrap_or("");
    let v = KeeperClass {
        unprotected: if protected { 0 } else { 1 },
        dumpy: if dumpy { 1 } else { 0 },
        album_date: leading_date(top),
    };
    if let Ok(mut c) = prefs.cache.lock() {
        c.insert(dir.to_string(), v);
    }
    v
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

/// Is `a` a better copy to keep than `b`, under the active policy? A protected
/// copy always beats an unprotected one, a copy outside a dump-like folder
/// always beats one inside, and between two dated album folders the earlier
/// date wins; only then does the `--keep` policy decide. Every
/// policy falls through to shortest full path then lexicographic order, so the
/// result is always deterministic.
fn better_keeper(ca: KeeperClass, a: &FileMeta, cb: KeeperClass, b: &FileMeta) -> bool {
    if ca.unprotected != cb.unprotected {
        return ca.unprotected < cb.unprotected;
    }
    if ca.dumpy != cb.dumpy {
        return ca.dumpy < cb.dumpy;
    }
    if let (Some(da), Some(db)) = (ca.album_date, cb.album_date) {
        if da != db {
            return da < db;
        }
    }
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
    let mut best_class = keeper_class(&files[0].path);
    for i in 1..files.len() {
        let ci = keeper_class(&files[i].path);
        if better_keeper(ci, &files[i], best_class, &files[best]) {
            best = i;
            best_class = ci;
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
