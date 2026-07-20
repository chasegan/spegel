use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use jwalk::WalkDir;

use crate::resolve;
use crate::util::{human_bytes, mtime_secs, spinner};

/// In-memory view of the destination: relative path -> (size, mtime seconds).
type DestIndex = HashMap<String, (u64, i64)>;

/// mtime comparison tolerance in seconds. exFAT (common on external drives)
/// stores mtimes at 2-second resolution, so we don't treat a sub-2s difference
/// as "changed" and needlessly re-copy.
const MTIME_TOL: i64 = 2;

/// Copy buffer size.
const BUF: usize = 1 << 20; // 1 MiB

enum Action {
    New,
    Changed,
    UpToDate,
}

/// Additive one-way mirror from `source` to `dest`.
///
/// Copies files that are new or changed on the source and **never deletes**
/// anything on the destination — so wiping the source can't wipe the backup.
/// Copies are atomic (write to a temp file, then rename) and preserve mtime, so
/// an interrupted run resumes cleanly: already-copied files compare equal and
/// are skipped. The index database is not touched.
pub fn run(
    _explicit_db: Option<&Path>,
    source: &Path,
    dest: &Path,
    apply: bool,
    verify: bool,
) -> Result<()> {
    let source = dunce::canonicalize(source)
        .with_context(|| format!("resolving source {}", source.display()))?;
    if apply {
        fs::create_dir_all(dest)
            .with_context(|| format!("creating destination {}", dest.display()))?;
    }
    let dest_abs = if dest.exists() {
        dunce::canonicalize(dest)?
    } else {
        absolutize(dest)?
    };

    guard_not_nested(&source, &dest_abs)?;

    println!(
        "Mirror{}: {} -> {}",
        if apply { "" } else { " (dry run)" },
        source.to_string_lossy(),
        dest_abs.to_string_lossy(),
    );

    // Build a one-pass, in-memory index of the destination instead of stat-ing
    // it once per source file. This turns ~N random metadata lookups on the
    // (slow, external) backup drive into a single directory-local walk. Entries
    // are removed as they're matched, so whatever remains afterwards is the
    // "exists only on the backup" set — which we keep and report.
    let mut dest_index: DestIndex = if dest_abs.exists() {
        let ipb = spinner("Indexing destination");
        let idx = index_destination(&dest_abs);
        ipb.finish_and_clear();
        idx
    } else {
        DestIndex::new()
    };

    // Don't back up spegel's own metadata dir.
    let walker = WalkDir::new(&source)
        .skip_hidden(false)
        .process_read_dir(|_, _, _, children| {
            children.retain(|res| {
                res.as_ref()
                    .map(|e| e.path().file_name().and_then(|n| n.to_str()) != Some(resolve::DIR))
                    .unwrap_or(true)
            });
        });

    let mut new_n = 0u64;
    let mut new_b = 0u64;
    let mut chg_n = 0u64;
    let mut chg_b = 0u64;
    let mut ok_n = 0u64;
    let mut copied_n = 0u64;
    let mut copied_b = 0u64;
    let mut failed = 0u64;
    let mut interrupted = false;

    let pb = spinner(if apply { "Mirroring" } else { "Scanning source" });
    let start = Instant::now();

    for entry in walker {
        if crate::signal::stopped() {
            interrupted = true;
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let md = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let src_path = entry.path();
        let rel = match src_path.strip_prefix(&source) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let dst_path = dest_abs.join(rel);
        let size = md.len();
        let src_mtime = mtime_secs(&md);

        // Look the file up in (and remove it from) the destination index; what's
        // left in the index at the end is backup-only content we must preserve.
        let action = match dest_index.remove(&rel.to_string_lossy().into_owned()) {
            None => Action::New,
            Some((dsize, dmtime)) => {
                if dsize == size && (dmtime - src_mtime).abs() <= MTIME_TOL {
                    Action::UpToDate
                } else {
                    Action::Changed
                }
            }
        };
        match action {
            Action::UpToDate => {
                ok_n += 1;
                continue;
            }
            Action::New => {
                new_n += 1;
                new_b += size;
            }
            Action::Changed => {
                chg_n += 1;
                chg_b += size;
            }
        }

        if apply {
            match copy_file(&src_path, &dst_path, &md, verify) {
                Ok(()) => {
                    copied_n += 1;
                    copied_b += size;
                }
                Err(e) => {
                    eprintln!("  ! {}: {e:#}", src_path.display());
                    failed += 1;
                }
            }
            if copied_n % 50 == 0 {
                pb.set_message(format!(
                    "{copied_n} copied, {} ({:.0} MB/s)",
                    human_bytes(copied_b),
                    mbps(copied_b, start),
                ));
                pb.tick();
            }
        }
    }
    pb.finish_and_clear();

    let backup_only = dest_index.len();

    if !apply {
        println!("  New:        {new_n} files, {}", human_bytes(new_b));
        println!("  Changed:    {chg_n} files, {}", human_bytes(chg_b));
        println!("  Up to date: {ok_n} files");
        if backup_only > 0 && !interrupted {
            println!("  Backup-only:{backup_only:>7} files (kept, never deleted)");
        }
        println!("\nNothing on the destination is ever deleted.");
        if interrupted {
            println!("(source scan interrupted early — totals are partial)");
        }
        let total = new_n + chg_n;
        if total > 0 {
            println!(
                "Pass --apply to copy {total} files ({}).",
                human_bytes(new_b + chg_b)
            );
        } else {
            println!("Destination is already up to date. ✓");
        }
        return Ok(());
    }

    let secs = start.elapsed().as_secs_f64().max(0.001);
    println!(
        "Copied {copied_n} files ({}) in {:.0}s ({:.0} MB/s). Up to date: {ok_n}.",
        human_bytes(copied_b),
        secs,
        mbps(copied_b, start),
    );
    if backup_only > 0 {
        println!("Kept {backup_only} files that exist only on the backup (never deleted).");
    }
    if failed > 0 {
        println!("{failed} files failed to copy (see errors above).");
    }
    if interrupted {
        println!("Interrupted — re-run `spegel sync --apply` to continue where it left off.");
    }
    Ok(())
}

/// Walk the destination once and record every file's relative path, size and
/// mtime. A single directory-local (parallel) pass instead of one random stat
/// per source file — much friendlier to a spinning external drive. Skips
/// spegel's metadata dir and leftover `*.spegel-part` temp files.
fn index_destination(dest: &Path) -> DestIndex {
    let mut map = DestIndex::new();
    let walker = WalkDir::new(dest)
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
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let rel = match path.strip_prefix(dest) {
            Ok(r) => r.to_string_lossy().into_owned(),
            Err(_) => continue,
        };
        if rel.ends_with(".spegel-part") {
            continue;
        }
        if let Ok(md) = entry.metadata() {
            map.insert(rel, (md.len(), mtime_secs(&md)));
        }
    }
    map
}

/// Copy `src` to `dst` atomically: stream into a temp file, preserve mtime, then
/// rename into place. With `verify`, re-read the destination and compare hashes.
fn copy_file(src: &Path, dst: &Path, src_md: &Metadata, verify: bool) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp = tmp_path(dst);

    let src_hash = {
        let mut reader = File::open(src).with_context(|| format!("opening {}", src.display()))?;
        let mut writer =
            File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; BUF];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
            if verify {
                hasher.update(&buf[..n]);
            }
        }
        writer.flush()?;
        hasher.finalize()
    };

    // Preserve the source mtime so future runs recognise this file as up to date.
    let mt = filetime::FileTime::from_last_modification_time(src_md);
    let _ = filetime::set_file_mtime(&tmp, mt);

    finalize(&tmp, dst)?;

    if verify {
        let mut reader = File::open(dst)?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; BUF];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        if hasher.finalize() != src_hash {
            bail!("verification failed after copy (destination hash != source)");
        }
    }
    Ok(())
}

/// Move the temp file onto the final path. `rename` is atomic on Unix and
/// overwrites; on Windows it fails if the target exists, so fall back to
/// remove-then-rename (only ever replacing a file we're updating from source).
fn finalize(tmp: &Path, dst: &Path) -> Result<()> {
    if fs::rename(tmp, dst).is_ok() {
        return Ok(());
    }
    if dst.exists() {
        fs::remove_file(dst).with_context(|| format!("replacing {}", dst.display()))?;
    }
    fs::rename(tmp, dst).with_context(|| format!("finalizing {}", dst.display()))?;
    Ok(())
}

fn tmp_path(dst: &Path) -> PathBuf {
    let mut s = dst.as_os_str().to_os_string();
    s.push(".spegel-part");
    PathBuf::from(s)
}

fn mbps(bytes: u64, start: Instant) -> f64 {
    (bytes as f64 / 1e6) / start.elapsed().as_secs_f64().max(0.001)
}

fn absolutize(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(p))
    }
}

/// Refuse to mirror into/out of an overlapping path (would recurse or clobber).
fn guard_not_nested(src: &Path, dst: &Path) -> Result<()> {
    if dst.starts_with(src) || src.starts_with(dst) {
        bail!(
            "source and destination overlap:\n  {}\n  {}\nChoose separate locations.",
            src.display(),
            dst.display()
        );
    }
    Ok(())
}
