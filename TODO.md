# spegel — TODO / roadmap

`spegel` ("mirror" in Swedish) finds **exact** duplicate photos/videos in a huge
library and keeps a **safe backup mirror**. Cross-platform (Windows + macOS).

## Keeper rule
Default is **shortest folder path** wins (the most top-level / organized
location) — dump folders like `..._Dump\DCIM\Camera` have long paths and lose.
Ties → shortest full path → oldest mtime → lexicographic. Switch with
`--keep shortest-folder|shallowest|oldest` (global flag). mtime-first proved
unreliable because copying resets timestamps.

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

### Done (enhancements)
- [x] Batched commits in `scan` + chunked commits in `dupes` — a Ctrl-C loses
      at most one batch/chunk; re-running resumes from cached progress.
- [x] Graceful Ctrl-C handler (stops after current batch; double-tap force-quits).
- [x] Git-style index discovery: default DB `<root>/.spegel/index.db`, found by
      walking up from cwd; `--db` / `SPEGEL_DB` override. `db::open` creates
      missing parent dirs.
- [x] `scan` skips spegel's own `.spegel/` dir (index + quarantine live there).
- [x] Prune only on a *complete* scan (an interrupted scan never deletes).
- [x] `status` command — durable progress snapshot (indexed / sample-hashed /
      full-hashed / duplicates so far / pending quarantine), read purely from the
      index so it's identical across restarts.
- [x] `reset` command — `--hashes` (clear cached hashes, keep file list, no
      re-scan) or `--all` (delete the index). `--all` refuses when files are
      quarantined-but-not-restored (would orphan the restore map) unless
      `--yes`; even then the quarantined files themselves are left on disk.
- [x] `plan` command — estimate the hashing workload from metadata only (no
      file reads): candidates sharing a size, largest same-size clusters, how
      much still needs sample/full hashing, rough time estimate (`--mbps`).
      Answers "how many files need hashing?" before a long run.
- [x] Sample hash now reads head + middle + tail (was head + tail), so
      uncompressed same-size, same-header images separate without a full read.

### Done (sync)
- [x] `sync <source> <dest>` — additive one-way mirror. Copies new + changed
      files (size/mtime compare, 2s tolerance for exFAT) and **never deletes**
      on the destination. Atomic copy (temp file + rename), preserves mtime so
      re-runs skip unchanged files (resume-friendly), honours Ctrl-C, skips the
      `.spegel/` dir, and refuses overlapping source/dest. Dry-run by default;
      `--apply` copies, `--verify` re-reads each copy and hash-checks it.
      Index-independent, so it never contends with a running scan/dupes.
- [x] `sync` efficiency: builds a one-pass in-memory index of the destination
      (relpath -> size/mtime) instead of one random stat per source file — a
      single directory-local walk, much kinder to a spinning external drive.
      Falls out for free: reports "backup-only" files that are kept, never
      deleted. (No persistent DB needed; comparison is metadata-only, like
      rsync's default — content is never hashed unless you pass --verify.)

### Done (protected folders)
- [x] Protected folders: files inside them are never quarantined (keeps curated
      "favourites"/"best" copies). Semantics: protected copies always kept;
      among the rest, normal keeper logic still reclaims accidental dumps.
- [x] `review` — interactive, impact-first walkthrough of folders that would
      lose files; shows victims count, % of folder that's duplicated, and where
      the kept copies live; [y]es/[n]o/[o]pen/[s]kip/[q]uit. Saves choices to
      `.spegel/protected.txt`.
- [x] `protect --list/--add/--remove` + hand-editable `protected.txt`. Matching
      is separator- and (on Windows) case-insensitive; `--add` canonicalises the
      path so forward slashes / trailing slashes / relative paths still match.
- [x] `quarantine` skips protected files and reports how many were spared.
- [x] `review --summary` (overview + concentration), `--name` (substring filter
      to find curated folders among dumps), and `--csv` (timestamped
      `.spegel/candidates-*.csv` with files_lost, leaf, folder, % duplicated,
      reclaim, and kept_copies_in — for scanning in a spreadsheet).
- [x] Glob patterns in the protected list (backward-compatible with exact
      paths): a line with `* ? [` is a glob (`**/best`, `**/*favourite*`),
      matched against a folder or any ancestor (case-insensitive; `*` doesn't
      cross `/`, `**` does). `protect --list/--add` show a match-count preview
      (folders + files) so you see the blast radius before quarantining.

- [x] `breadcrumbs` — write a `_duplicate_copies_removed_see_here.txt` into each
      folder that holds duplicates, naming where the master (kept) copies live
      (master-folder summary + per-file → master mapping). Moves nothing;
      dry-run unless `--apply`; `--min`/`--name` filters; `--filename` override.
      Skips protected folders. UTF-8 BOM + CRLF for Notepad.
- [x] `quarantine --apply` writes a *record* breadcrumb (same filename) into each
      folder it empties: the files actually moved, each file's master copy, the
      quarantine location it went to, the batch id, and the restore command.
      Default-on; `--no-breadcrumbs` to skip; dry-run announces it. Supersedes a
      pre-move breadcrumb in the same folder.
- [x] `restore --apply` removes the breadcrumb from each fully-restored folder,
      but only when the file's content references the batch being restored — a
      folder re-quarantined by a later batch keeps its newer record.
- [x] `protect --test <path-or-glob>` — non-destructive blast-radius preview
      (folders + files matched) without adding to the list. Caught folders whose
      names carry an invisible Private Use Area char (U+F028) — exact match
      fails, globs work.

### Next
- [ ] Tests: temp-dir fixtures for the funnel, quarantine round-trip, restore,
      sync no-delete + resume, protected-folder sparing, breadcrumbs.
- [ ] `breadcrumbs`/`scan`: optionally ignore spegel breadcrumb files so two
      identical breadcrumbs can't later be flagged as duplicates of each other.
- [ ] Breadcrumbs are a snapshot — regenerate (`--apply` overwrites) after
      changing protection or keeper rules. Consider a `--clean` to remove them.
- [ ] `review`: persist "no" answers so declined folders aren't re-shown.
- [ ] `--exclude` globs and a `.spegelignore` file.
- [ ] `sync`: progress bar with a known total (pre-count pass) + ETA.
- [ ] `sync`: optional `--prune-with-confirmation` (opt-in only; never default).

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
