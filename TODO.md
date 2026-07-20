# spegel — TODO / roadmap

`spegel` ("mirror" in Swedish) finds **exact** duplicate photos/videos in a huge
library and keeps a **safe backup mirror**. Cross-platform (Windows + macOS).

## Design principles
- **Never destroy data by accident.** Dry-run by default; deletion is really a
  *reversible quarantine* (move, never `rm`). Keep the best copy of each group.
- **Don't read 7 TB if you don't have to.** Tiered funnel: file size →
  head/tail sample hash → full BLAKE3 hash. Most files never get fully read.
- **Incremental.** SQLite index caches size/mtime/hashes; unchanged files are
  skipped on re-scan. A repeat scan of the whole library takes minutes.
- **Exact duplicates only** — including identical content under *different*
  filenames. No perceptual / near-duplicate matching (by request).

## Status

### Done (MVP)
- [x] Project scaffold, CLI (`clap`), module layout.
- [x] `scan <root>` — incremental parallel walk (`jwalk`) → SQLite index;
      prunes vanished files.
- [x] `dupes` — size → sample-hash → full-hash funnel; human + `--json` report;
      hashes cached back into the index.
- [x] `quarantine` — dry-run by default; `--apply` moves duplicates to a
      mirrored quarantine folder; keeps oldest/original copy; records a batch.
- [x] `restore [--batch] --apply` — undo a quarantine batch.
- [x] Keeper heuristic: oldest mtime, then shortest path, then lexicographic.

### Next
- [ ] `sync <source> <dest>` — additive, hash-verified backup mirror.
      **Never deletes on the destination.** Resumable via a manifest/ledger.
      - [ ] Copy new + changed files (compare size/mtime, verify by hash).
      - [ ] `--prune-with-confirmation` opt-in only; default keeps orphans.
      - [ ] Progress + bytes/sec, resumable after interruption.
- [ ] Tests: temp-dir fixtures for the funnel, quarantine round-trip, restore.
- [ ] `--exclude` globs and a `.spegelignore` file.
- [ ] Skip spegel's own quarantine folder during `scan`.
- [ ] `stats` command (file counts, total size, dup ratio) straight from the DB.

### Ideas / later
- [ ] HDD tuning: read full-hash candidates in on-disk order to reduce seeks.
- [ ] `--reorganize` optional pass: EXIF capture-date → `YYYY/YYYY-MM/` layout.
- [ ] `blake3` mmap+rayon hashing (`mmap` feature) for large videos.
- [ ] Report export (CSV/HTML) for eyeballing before quarantine.
- [ ] Verify command: re-hash a sample to detect bit-rot on the archive/backup.

## Notes
- DB path defaults to `./spegel.db` (override with `--db`). It's a normal SQLite
  file — open it in any SQLite browser to poke around.
- Put the quarantine folder on the **same drive** as the photos
  (`--dir D:\spegel-quarantine`) so moves are instant renames, not copies.
