use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::params;

use crate::db;
use crate::dupes::{self, mirror_path};
use crate::util::{human_bytes, now_secs};

/// Move a file, preferring a fast same-volume rename and falling back to
/// copy+remove across volumes. Parent directories are created as needed.
fn move_file(src: &Path, dst: &Path) -> Result<bool> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(true), // fast path: same volume
        Err(_) => {
            fs::copy(src, dst)
                .with_context(|| format!("copying {} -> {}", src.display(), dst.display()))?;
            fs::remove_file(src)
                .with_context(|| format!("removing {}", src.display()))?;
            Ok(false) // slow path: cross-volume copy
        }
    }
}

/// Directory component of a path (everything before the last separator).
fn parent_dir(path: &str) -> &str {
    match path.rfind(['/', '\\']) {
        Some(i) => &path[..i],
        None => path,
    }
}

/// Final path component (the file name).
fn file_name(path: &str) -> String {
    match path.rfind(['/', '\\']) {
        Some(i) => path[i + 1..].to_string(),
        None => path.to_string(),
    }
}

/// One duplicate copy selected for quarantine.
struct Victim {
    meta: dupes::FileMeta,
    dst: PathBuf,
    master_path: String,
    full_hash: String,
}

/// Canonicalize `--under` scopes into path prefixes (with a trailing separator)
/// so "under" means "inside this folder", never "shares a name prefix".
fn scope_prefixes(under: &[PathBuf]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(under.len());
    for u in under {
        let abs = dunce::canonicalize(u)
            .with_context(|| format!("resolving --under {}", u.display()))?;
        let mut s = abs.to_string_lossy().into_owned();
        if !s.ends_with(['/', '\\']) {
            s.push(std::path::MAIN_SEPARATOR);
        }
        out.push(s);
    }
    Ok(out)
}

/// Index of the scope prefix that contains `path`, if any.
fn scope_of(prefixes: &[String], path: &str) -> Option<usize> {
    prefixes.iter().position(|p| path.starts_with(p.as_str()))
}

/// Preview or apply a reversible quarantine of duplicate files.
pub fn run(
    explicit_db: Option<&Path>,
    dir: Option<PathBuf>,
    apply: bool,
    jobs: usize,
    no_breadcrumbs: bool,
    under: Vec<PathBuf>,
) -> Result<()> {
    crate::util::install_pool(jobs);
    let db_path = crate::resolve::discover(explicit_db)?;
    let mut conn = db::open(&db_path)?;
    let scopes = scope_prefixes(&under)?;
    let (groups, interrupted) = dupes::find_groups(&mut conn)?;

    if interrupted {
        println!("Hashing was interrupted before completion — re-run `spegel dupes` to finish, then quarantine.");
        return Ok(());
    }

    if groups.is_empty() {
        println!("No exact duplicates found — nothing to quarantine.");
        return Ok(());
    }

    // Default: a `quarantine` folder next to the index (i.e. inside `.spegel/`),
    // which lives on the same drive as the library, so moves are fast renames
    // and `scan` already skips it.
    let qroot = dir.unwrap_or_else(|| {
        db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join("quarantine")
    });

    // Files inside protected folders (e.g. "favourites") are never quarantined.
    let matcher = crate::protect::Matcher::build(&crate::protect::load(&db_path));
    let mut pcache: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut spared = 0usize;
    let mut out_of_scope = 0usize;

    // Decide the victim list once; dry run and apply then act on the same list.
    // The keeper is chosen from every copy in the group, scoped or not, so a
    // master outside `--under` still protects its in-scope duplicates from
    // being the last copy.
    let mut victims: Vec<Victim> = Vec::new();
    for g in &groups {
        let keep = dupes::keeper_index(&g.files);
        for (i, f) in g.files.iter().enumerate() {
            if i == keep {
                continue;
            }
            if !scopes.is_empty() && scope_of(&scopes, &f.path).is_none() {
                out_of_scope += 1;
                continue;
            }
            if matcher.is_protected_cached(&f.path, &mut pcache) {
                spared += 1;
                continue;
            }
            victims.push(Victim {
                meta: f.clone(),
                dst: mirror_path(&qroot, Path::new(&f.path)),
                master_path: g.files[keep].path.clone(),
                full_hash: g.full_hash.clone(),
            });
        }
    }

    let reclaim: i64 = victims.iter().map(|v| v.meta.size).sum();

    if !scopes.is_empty() {
        println!("Scope: only duplicates under");
        for s in &scopes {
            println!("  {s}");
        }
        println!("({out_of_scope} duplicate(s) elsewhere in the library are left alone.)\n");
    }

    if !apply {
        println!("DRY RUN — no files will be moved. Pass --apply to proceed.\n");
        for v in &victims {
            println!("  move {}\n    -> {}", v.meta.path, v.dst.display());
        }
        if !scopes.is_empty() {
            println!("\nPer scope:");
            for (i, s) in scopes.iter().enumerate() {
                let (n, b) = victims
                    .iter()
                    .filter(|v| scope_of(&scopes, &v.meta.path) == Some(i))
                    .fold((0usize, 0i64), |(n, b), v| (n + 1, b + v.meta.size));
                println!("  {n:7} files  {:>10}  {s}", human_bytes(b as u64));
            }
        }
        println!(
            "\n{} files would move to {} ({} reclaimed).",
            victims.len(),
            qroot.display(),
            human_bytes(reclaim as u64),
        );
        if spared > 0 {
            println!("{spared} duplicate(s) spared by {} protected entr(y/ies).", matcher.entries());
        }
        if !no_breadcrumbs && !victims.is_empty() {
            let folders: std::collections::HashSet<&str> =
                victims.iter().map(|v| parent_dir(&v.meta.path)).collect();
            println!(
                "A breadcrumb record ('{}') would be written into each of the {} affected folder(s). Use --no-breadcrumbs to skip.",
                crate::breadcrumbs::RECORD_FILENAME,
                folders.len(),
            );
        }
        return Ok(());
    }

    let batch = format!("batch-{}", now_secs());
    let moved_at = now_secs();
    let mut moved = 0usize;
    let mut copied_across = 0usize;
    let mut failed = 0usize;

    // Per source folder, the files actually moved out — for the record breadcrumb.
    let mut records: std::collections::HashMap<String, Vec<crate::breadcrumbs::MovedRecord>> =
        std::collections::HashMap::new();

    let pb = crate::util::bar(victims.len() as u64, "Quarantining");
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO quarantine \
             (batch, original_path, quarantine_path, full_hash, size, moved_at, restored) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
        )?;
        for v in &victims {
            pb.inc(1);
            match move_file(Path::new(&v.meta.path), &v.dst) {
                Ok(same_volume) => {
                    if !same_volume {
                        copied_across += 1;
                    }
                    stmt.execute(params![
                        batch,
                        v.meta.path,
                        v.dst.to_string_lossy(),
                        v.full_hash,
                        v.meta.size,
                        moved_at,
                    ])?;
                    records
                        .entry(parent_dir(&v.meta.path).to_string())
                        .or_default()
                        .push(crate::breadcrumbs::MovedRecord {
                            file_name: file_name(&v.meta.path),
                            master_path: v.master_path.clone(),
                            quarantine_path: v.dst.to_string_lossy().into_owned(),
                        });
                    // The moved file no longer lives at its old path.
                    tx_delete_indexed(&tx, &v.meta.path)?;
                    moved += 1;
                }
                Err(e) => {
                    eprintln!("  ! failed to move {}: {e:#}", v.meta.path);
                    failed += 1;
                }
            }
        }
    }
    tx.commit()?;
    pb.finish_and_clear();

    if !no_breadcrumbs && !records.is_empty() {
        let (written, bad) = crate::breadcrumbs::write_move_records(
            &records,
            &batch,
            crate::breadcrumbs::RECORD_FILENAME,
        );
        println!(
            "Left a '{}' record in {written} folder(s).",
            crate::breadcrumbs::RECORD_FILENAME
        );
        if bad > 0 {
            println!("({bad} breadcrumb file(s) could not be written.)");
        }
    }

    println!(
        "Quarantined {moved} files to {} ({} reclaimed). Batch: {batch}",
        qroot.display(),
        human_bytes(reclaim as u64),
    );
    if spared > 0 {
        println!("Spared {spared} duplicate(s) via {} protected entr(y/ies).", matcher.entries());
    }
    if copied_across > 0 {
        println!("({copied_across} were copied across volumes — slower than same-drive moves.)");
    }
    if failed > 0 {
        println!("{failed} files could not be moved (see errors above).");
    }
    println!("Undo with:  spegel restore --batch {batch} --apply");
    Ok(())
}

fn tx_delete_indexed(tx: &rusqlite::Transaction, path: &str) -> Result<()> {
    tx.execute("DELETE FROM files WHERE path = ?1", params![path])?;
    Ok(())
}

/// Move quarantined files back to their original locations.
pub fn restore(explicit_db: Option<&Path>, batch: Option<String>, apply: bool) -> Result<()> {
    let db_path = crate::resolve::discover(explicit_db)?;
    let mut conn = db::open(&db_path)?;

    let batch = match batch {
        Some(b) => b,
        None => {
            let latest: Option<String> = conn
                .query_row(
                    "SELECT batch FROM quarantine WHERE restored = 0 \
                     ORDER BY moved_at DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .ok();
            match latest {
                Some(b) => b,
                None => {
                    println!("Nothing to restore.");
                    return Ok(());
                }
            }
        }
    };

    let rows: Vec<(i64, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, original_path, quarantine_path FROM quarantine \
             WHERE batch = ?1 AND restored = 0",
        )?;
        let it = stmt.query_map(params![batch], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        it.collect::<std::result::Result<Vec<_>, _>>()?
    };

    if rows.is_empty() {
        println!("No un-restored files found for batch {batch}.");
        return Ok(());
    }

    if !apply {
        println!("DRY RUN — pass --apply to restore. Batch {batch}:\n");
        for (_, orig, quar) in &rows {
            println!("  restore {}\n    <- {}", orig, quar);
        }
        println!("\n{} files would be restored.", rows.len());
        return Ok(());
    }

    let mut restored = 0usize;
    let mut skipped = 0usize;
    // Per original folder: (files in this batch, files restored this run) — used
    // to clean up the breadcrumb once a folder is fully restored.
    let mut folder_stats: std::collections::HashMap<String, (usize, usize)> =
        std::collections::HashMap::new();

    let tx = conn.transaction()?;
    for (id, orig, quar) in &rows {
        let stat = folder_stats.entry(parent_dir(orig).to_string()).or_insert((0, 0));
        stat.0 += 1;

        let orig_p = Path::new(orig);
        if orig_p.exists() {
            eprintln!("  ! skip {orig} — a file already exists there.");
            skipped += 1;
            continue;
        }
        match move_file(Path::new(quar), orig_p) {
            Ok(_) => {
                tx.execute(
                    "UPDATE quarantine SET restored = 1 WHERE id = ?1",
                    params![id],
                )?;
                restored += 1;
                folder_stats.get_mut(parent_dir(orig)).unwrap().1 += 1;
            }
            Err(e) => {
                eprintln!("  ! failed to restore {orig}: {e:#}");
                skipped += 1;
            }
        }
    }
    tx.commit()?;

    // Remove the breadcrumb from each fully-restored folder — but only if it
    // belongs to THIS batch (a folder re-quarantined later has a newer record).
    let mut cleaned = 0usize;
    for (folder, (total, ok)) in &folder_stats {
        if *ok == 0 || ok != total {
            continue;
        }
        let bc = Path::new(folder).join(crate::breadcrumbs::RECORD_FILENAME);
        if let Ok(content) = std::fs::read_to_string(&bc) {
            if content.contains(&format!("Batch: {batch}")) && std::fs::remove_file(&bc).is_ok() {
                cleaned += 1;
            }
        }
    }

    println!("Restored {restored} files from batch {batch}.");
    if skipped > 0 {
        println!("{skipped} files were skipped (see messages above).");
    }
    if cleaned > 0 {
        println!("Removed {cleaned} stale breadcrumb record(s) from fully-restored folder(s).");
    }
    println!("Re-run `spegel scan <root>` to refresh the index.");
    Ok(())
}
