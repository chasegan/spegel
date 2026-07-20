use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use crate::db;
use crate::resolve;

/// Reset the index at one of two scopes:
/// - `--hashes`: NULL out cached hashes so `dupes` re-verifies content, keeping
///   the (cheap) file list intact — no re-scan needed.
/// - `--all`: delete the whole index file. Guarded so it can't silently destroy
///   the quarantine restore map.
pub fn run(explicit_db: Option<&Path>, hashes: bool, all: bool, yes: bool) -> Result<()> {
    if !hashes && !all {
        bail!(
            "Choose a scope:\n  \
             --hashes   clear cached hashes (re-verify content next `dupes`), keep the file list\n  \
             --all      delete the whole index (a full re-scan + re-hash follows)"
        );
    }
    if hashes && all {
        bail!("Pass only one of --hashes or --all.");
    }

    let db_path = resolve::discover(explicit_db)?;

    if hashes {
        let conn = db::open(&db_path)?;
        let n = conn.execute("UPDATE files SET partial_hash = NULL, full_hash = NULL", [])?;
        let _ = conn.execute("VACUUM", []);
        println!("Cleared cached hashes for {n} files.");
        println!("The file index is untouched — run `spegel dupes` to re-hash and re-check.");
        return Ok(());
    }

    // --all: deleting the DB also deletes the quarantine ledger, which is the
    // only record of how to put quarantined files back. Refuse if any are still
    // out, unless the user insists with --yes.
    let pending: i64 = {
        let conn = db::open(&db_path)?;
        conn.query_row("SELECT COUNT(*) FROM quarantine WHERE restored = 0", [], |r| r.get(0))
            .unwrap_or(0)
        // conn dropped here so the file handle is released before we delete
        // (Windows won't remove an open file).
    };

    if pending > 0 && !yes {
        bail!(
            "{pending} files are quarantined and not yet restored. Deleting the index would lose the \
             information needed to restore them.\n\
             Restore them first (`spegel restore --apply`), or pass `--all --yes` to delete anyway \
             (the quarantined files themselves stay on disk under .spegel/quarantine)."
        );
    }
    if !yes {
        bail!(
            "This will delete the entire index at:\n  {}\n\
             A full re-scan + re-hash would be needed afterwards. Re-run with `--all --yes` to confirm.",
            db_path.display()
        );
    }

    let removed = remove_db_files(&db_path)?;
    if removed == 0 {
        println!("No index files found at {}.", db_path.display());
    } else {
        println!("Deleted the index ({removed} file(s)) at {}.", db_path.display());
        println!("Run `spegel scan <root>` to rebuild it from scratch.");
    }
    Ok(())
}

/// Remove the SQLite database and its WAL/SHM/journal sidecars.
fn remove_db_files(db_path: &Path) -> Result<usize> {
    let mut removed = 0;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p: PathBuf = if suffix.is_empty() {
            db_path.to_path_buf()
        } else {
            let mut s = db_path.as_os_str().to_os_string();
            s.push(suffix);
            PathBuf::from(s)
        };
        if p.exists() {
            std::fs::remove_file(&p)?;
            removed += 1;
        }
    }
    Ok(removed)
}
