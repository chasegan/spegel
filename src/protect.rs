use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::db;
use crate::dupes::{self, FileMeta};
use crate::resolve;

const HEADER: &str = "\
# spegel protected list — files under these folders are NEVER quarantined.
# One entry per line, either:
#   * an absolute folder path,  e.g.  D:\\_our_photos\\2022_09_photos to save
#   * a glob pattern,           e.g.  **/best   or   **/*favourite*
# Lines starting with # are ignored. Manage with `spegel review` or
# `spegel protect --add|--remove|--list`.
";

/// Path to the protected-list file, alongside the index (`.spegel/protected.txt`).
pub fn file_path(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("protected.txt")
}

/// Normalise a folder entry: trim whitespace and any trailing separators.
fn normalize(folder: &str) -> String {
    folder.trim().trim_end_matches(['/', '\\']).to_string()
}

/// Load the protected-folder list (normalised, comments/blanks removed).
pub fn load(db_path: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(content) = std::fs::read_to_string(file_path(db_path)) {
        for line in content.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            out.push(normalize(t));
        }
    }
    out
}

/// Rewrite the protected-list file (with header) from `entries`.
pub fn save(db_path: &Path, entries: &[String]) -> Result<()> {
    let p = file_path(db_path);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::File::create(&p)?;
    f.write_all(HEADER.as_bytes())?;
    for e in entries {
        writeln!(f, "{e}")?;
    }
    Ok(())
}

/// Separators unified to `/` so `\` and `/` are equivalent.
fn unify(s: &str) -> String {
    s.replace('\\', "/")
}

/// Comparison form: unified separators and, on Windows, lower case.
fn canon(s: &str) -> String {
    let u = unify(s);
    if cfg!(windows) {
        u.to_lowercase()
    } else {
        u
    }
}

/// Resolve a user-supplied folder to the same form the index stores, so hand
/// entries (relative, forward slashes, trailing slash) still match. Glob
/// patterns can't be canonicalised, so they pass through unchanged. Falls back
/// to the given text if canonicalisation fails.
fn resolve_folder(p: &Path) -> String {
    let raw = p.to_string_lossy();
    if is_glob(&raw) {
        return normalize(&raw);
    }
    let s = match dunce::canonicalize(p) {
        Ok(c) => c.to_string_lossy().into_owned(),
        Err(_) => raw.into_owned(),
    };
    normalize(&s)
}

/// Whether one entry equals another (ignoring case/separators).
fn eq_folder(a: &str, b: &str) -> bool {
    canon(a) == canon(b)
}

/// An entry is a glob pattern (rather than a literal path) if it has wildcards.
fn is_glob(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// Directory component of a path (everything before the last separator).
fn parent_of(path: &str) -> &str {
    match path.rfind(['/', '\\']) {
        Some(i) => &path[..i],
        None => path,
    }
}

/// Cumulative folder prefixes of a unified path: "d:/a/b" -> d:, d:/a, d:/a/b.
fn ancestors(unified: &str) -> Vec<&str> {
    let mut v = Vec::new();
    for (i, b) in unified.bytes().enumerate() {
        if b == b'/' && i > 0 {
            v.push(&unified[..i]);
        }
    }
    if !unified.is_empty() {
        v.push(unified);
    }
    v
}

/// Compiled protected list: literal folder prefixes plus glob patterns. A file
/// is protected if its folder — or any ancestor — is a listed path or matches a
/// glob. Globs match case-insensitively; `*` does not cross `/`, `**` does.
pub struct Matcher {
    exact: Vec<String>, // canon form
    globs: GlobSet,
    has_glob: bool,
    entries: usize,
}

impl Matcher {
    pub fn build(entries: &[String]) -> Matcher {
        let mut exact = Vec::new();
        let mut gb = GlobSetBuilder::new();
        let mut has_glob = false;
        for e in entries {
            if is_glob(e) {
                match GlobBuilder::new(&unify(e))
                    .case_insensitive(true)
                    .literal_separator(true)
                    .build()
                {
                    Ok(g) => {
                        gb.add(g);
                        has_glob = true;
                    }
                    Err(err) => eprintln!("spegel: skipping bad pattern '{e}': {err}"),
                }
            } else {
                exact.push(canon(&normalize(e)));
            }
        }
        let globs = gb.build().unwrap_or_else(|_| GlobSet::empty());
        Matcher {
            exact,
            globs,
            has_glob,
            entries: entries.len(),
        }
    }

    pub fn entries(&self) -> usize {
        self.entries
    }

    /// Is a folder protected — itself, or via a protected ancestor?
    fn dir_protected(&self, dir: &str) -> bool {
        let c = canon(dir);
        for p in &self.exact {
            if c == *p || c.starts_with(&format!("{p}/")) {
                return true;
            }
        }
        if self.has_glob {
            let u = unify(dir);
            if ancestors(&u).iter().any(|a| self.globs.is_match(a)) {
                return true;
            }
        }
        false
    }

    /// Is a file protected? (Its containing folder is protected.)
    pub fn is_protected(&self, path: &str) -> bool {
        self.dir_protected(parent_of(path))
    }

    /// Same, but memoised per folder — most files share a folder.
    pub fn is_protected_cached(&self, path: &str, cache: &mut HashMap<String, bool>) -> bool {
        let dir = parent_of(path);
        if let Some(v) = cache.get(dir) {
            return *v;
        }
        let v = self.dir_protected(dir);
        cache.insert(dir.to_string(), v);
        v
    }
}

/// Non-interactive management: `--list` / `--add` / `--remove`.
pub fn manage(
    explicit_db: Option<&Path>,
    list: bool,
    add: Option<&Path>,
    remove: Option<&Path>,
    test: Option<String>,
) -> Result<()> {
    let _ = list; // always shows the list (with match counts) below
    let db_path = resolve::discover(explicit_db)?;

    // Non-destructive preview: resolve exactly as `--add` would, then report the
    // blast radius without touching the list.
    if let Some(t) = test {
        let resolved = resolve_folder(Path::new(&t));
        let conn = db::open(&db_path)?;
        let counts = folder_counts(&conn)?;
        let (folders, files) = entry_stats(&resolved, &counts);
        let kind = if is_glob(&resolved) { "glob" } else { "path" };
        println!("Test [{kind}]  {resolved}");
        println!("  matches {} folder(s), {} file(s)", commas(folders), commas(files));
        if files == 0 {
            println!("  ⚠ nothing matched — check the path is exactly as indexed (spaces, case,");
            println!("    trailing characters) or that the folder exists. Not added.");
        } else {
            println!("  ✓ looks good. Add it with:  spegel protect --add \"{t}\"");
        }
        return Ok(());
    }

    let mut entries = load(&db_path);

    if let Some(a) = add {
        let norm = resolve_folder(a);
        if entries.iter().any(|e| eq_folder(e, &norm)) {
            println!("Already listed: {norm}");
        } else {
            entries.push(norm.clone());
            save(&db_path, &entries)?;
            println!("Added: {norm}");
        }
    }
    if let Some(r) = remove {
        let norm = resolve_folder(r);
        let before = entries.len();
        entries.retain(|e| !eq_folder(e, &norm));
        if entries.len() < before {
            save(&db_path, &entries)?;
            println!("Removed: {norm}");
        } else {
            println!("Not in the list: {norm}");
        }
    }

    if entries.is_empty() {
        println!("No protected entries. Add with `spegel review` or `spegel protect --add <path-or-glob>`.");
        return Ok(());
    }

    // Show each entry with how many folders/files it currently matches.
    let conn = db::open(&db_path)?;
    let counts = folder_counts(&conn)?;
    println!("Protected entries ({}):", entries.len());
    for e in &entries {
        let (folders, files) = entry_stats(e, &counts);
        let kind = if is_glob(e) { "glob" } else { "path" };
        println!("  [{kind}] {e}");
        println!("         matches {} folder(s), {} file(s)", commas(folders), commas(files));
    }
    println!("\nEdit directly: {}", file_path(&db_path).display());
    Ok(())
}

/// Every folder that directly contains files, with its direct file count.
fn folder_counts(conn: &rusqlite::Connection) -> Result<HashMap<String, usize>> {
    let mut stmt = conn.prepare("SELECT path FROM files")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut m: HashMap<String, usize> = HashMap::new();
    for p in rows {
        let p = p?;
        *m.entry(parent_of(&p).to_string()).or_insert(0) += 1;
    }
    Ok(m)
}

/// (folders matched directly, files protected) for a single entry — the blast
/// radius preview.
fn entry_stats(entry: &str, folders: &HashMap<String, usize>) -> (usize, usize) {
    let e = entry.to_string();
    let m = Matcher::build(std::slice::from_ref(&e));
    let mut nfolders = 0;
    let mut nfiles = 0;
    for (dir, cnt) in folders {
        if m.dir_protected(dir) {
            nfolders += 1;
            nfiles += cnt;
        }
    }
    (nfolders, nfiles)
}

/// Per-folder summary of what quarantine would remove from it.
struct FolderLoss {
    folder: String,
    victims: Vec<FileMeta>,
    /// Where the kept copies of those victims live: folder -> count.
    counterparts: HashMap<String, usize>,
}

/// Interactive review: step through folders that would lose files to
/// quarantine, highest-impact first, and let the user protect the intentional
/// selections. Protected folders are appended to `.spegel/protected.txt`.
pub fn review(
    explicit_db: Option<&Path>,
    min: usize,
    summary: bool,
    name: Option<String>,
    csv: bool,
) -> Result<()> {
    let db_path = resolve::discover(explicit_db)?;
    let mut conn = db::open(&db_path)?;
    let (groups, interrupted) = dupes::find_groups(&mut conn)?;
    if interrupted {
        println!("Hashing isn't finished — run `spegel dupes` first, then review.");
        return Ok(());
    }
    if groups.is_empty() {
        println!("No exact duplicates found — nothing to review.");
        return Ok(());
    }

    let mut protected = load(&db_path);
    let matcher = Matcher::build(&protected);

    // Aggregate the would-be quarantine victims by their folder, skipping any
    // already protected.
    let mut by_folder: HashMap<String, FolderLoss> = HashMap::new();
    for g in &groups {
        let keep = dupes::keeper_index(&g.files);
        let keeper_folder = parent_of(&g.files[keep].path).to_string();
        for (i, f) in g.files.iter().enumerate() {
            if i == keep || matcher.is_protected(&f.path) {
                continue;
            }
            let folder = parent_of(&f.path).to_string();
            let entry = by_folder.entry(folder.clone()).or_insert_with(|| FolderLoss {
                folder,
                victims: Vec::new(),
                counterparts: HashMap::new(),
            });
            entry.victims.push(f.clone());
            *entry.counterparts.entry(keeper_folder.clone()).or_insert(0) += 1;
        }
    }

    let mut all: Vec<FolderLoss> = by_folder.into_values().collect();

    // Optional name filter: keep only folders whose path contains one of the
    // given substrings — handy for finding curated folders among camera dumps.
    if let Some(name) = &name {
        let needles: Vec<String> = name
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !needles.is_empty() {
            all.retain(|f| {
                let lower = f.folder.to_lowercase();
                needles.iter().any(|n| lower.contains(n))
            });
        }
    }

    all.sort_by(|a, b| b.victims.len().cmp(&a.victims.len()));

    if all.is_empty() {
        let scope = if name.is_some() { " matching that name" } else { "" };
        println!("No folders would lose files{scope} (already protected, unique, or filtered out).");
        return Ok(());
    }

    if csv {
        let path = export_csv(&db_path, &conn, &all)?;
        println!("Wrote {} candidate folders to:", commas(all.len()));
        println!("  {}", path.display());
        println!("Open it in Excel/Sheets, sort/scan the names, then protect keepers with");
        println!("`spegel protect --add \"<folder>\"`.");
        return Ok(());
    }

    if summary {
        print_summary(&all);
        return Ok(());
    }

    let folders: Vec<&FolderLoss> = all.iter().filter(|f| f.victims.len() >= min).collect();
    if folders.is_empty() {
        println!("No folders would lose at least {min} files. (Try `--min 1`.)");
        return Ok(());
    }

    println!(
        "{} folders would lose files to quarantine. Protect the intentional selections.",
        folders.len()
    );
    println!("For each: [y]es protect  [n]o  [o]pen  [s]kip  [q]uit\n");

    let stdin = std::io::stdin();
    let mut newly = 0usize;
    for (idx, fl) in folders.iter().enumerate() {
        let total = count_under(&conn, &fl.folder).unwrap_or(fl.victims.len() as i64);
        let reclaim: i64 = fl.victims.iter().map(|v| v.size).sum();

        println!("[{}/{}]  {}", idx + 1, folders.len(), fl.folder);
        println!(
            "        would lose {} of {} files here  ({})",
            fl.victims.len(),
            total,
            human(reclaim),
        );
        let mut cps: Vec<(&String, &usize)> = fl.counterparts.iter().collect();
        cps.sort_by(|a, b| b.1.cmp(a.1));
        let shown: Vec<String> = cps
            .iter()
            .take(3)
            .map(|(folder, n)| format!("{} [{}]", folder, n))
            .collect();
        println!("        kept copies live in: {}", shown.join(", "));

        loop {
            print!("        protect? [y/n/o/s/q] ");
            std::io::stdout().flush().ok();
            let mut line = String::new();
            if stdin.lock().read_line(&mut line)? == 0 {
                println!("\n(end of input — stopping)");
                finish(&db_path, &protected, newly)?;
                return Ok(());
            }
            match line.trim().chars().next().map(|c| c.to_ascii_lowercase()) {
                Some('y') => {
                    protected.push(fl.folder.clone());
                    save(&db_path, &protected)?;
                    newly += 1;
                    println!("        ✓ protected\n");
                    break;
                }
                Some('n') | Some('s') => {
                    println!();
                    break;
                }
                Some('o') => {
                    open_in_file_manager(&fl.folder);
                    // re-prompt the same folder
                }
                Some('q') => {
                    finish(&db_path, &protected, newly)?;
                    return Ok(());
                }
                _ => println!("        (y=protect, n=no, o=open, s=skip, q=quit)"),
            }
        }
    }
    finish(&db_path, &protected, newly)?;
    Ok(())
}

/// Non-interactive overview: how many folders you'd review and how concentrated
/// the duplicates are, so you can judge the effort before starting.
fn print_summary(all: &[FolderLoss]) {
    let total_folders = all.len();
    let total_victims: usize = all.iter().map(|f| f.victims.len()).sum();
    let total_bytes: i64 = all.iter().flat_map(|f| f.victims.iter()).map(|v| v.size).sum();

    println!(
        "{} redundant files ({}) would be quarantined, across {} folders.\n",
        commas(total_victims),
        human(total_bytes),
        commas(total_folders),
    );

    println!("Folders you'd step through at each --min threshold:");
    for t in [1usize, 5, 10, 25, 50, 100] {
        let n = all.iter().filter(|f| f.victims.len() >= t).count();
        println!("   --min {:<4}{:>8} folders", t, commas(n));
    }

    println!("\nConcentration (folders sorted by files lost, biggest first):");
    for k in [10usize, 50, 100, 250] {
        if k > total_folders {
            continue;
        }
        let covered: usize = all.iter().take(k).map(|f| f.victims.len()).sum();
        let pct = 100.0 * covered as f64 / total_victims.max(1) as f64;
        println!("   top {k:>4} folders cover {:>9} files ({pct:.0}%)", commas(covered));
    }

    let show = all.len().min(15);
    println!("\nBiggest {show} folders (files that would be quarantined from each):");
    for f in all.iter().take(show) {
        println!("   {:>8}  {}", commas(f.victims.len()), f.folder);
    }

    println!("\nMost files usually sit in a few big import/SD folders — they appear first");
    println!("in `spegel review`, and `--min` hides the long tail of tiny folders.");
}

fn commas(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn finish(db_path: &Path, protected: &[String], newly: usize) -> Result<()> {
    save(db_path, protected)?;
    println!(
        "Protected {newly} new folder(s). Total: {}. List: {}",
        protected.len(),
        file_path(db_path).display()
    );
    if newly > 0 {
        println!("Run `spegel quarantine` to see the plan with these folders spared.");
    }
    Ok(())
}

/// Write every candidate folder to a timestamped CSV in `.spegel/` for scanning
/// in a spreadsheet. UTF-8 with BOM + CRLF so Excel opens accented paths cleanly.
fn export_csv(db_path: &Path, conn: &rusqlite::Connection, all: &[FolderLoss]) -> Result<PathBuf> {
    let dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let path = dir.join(format!(
        "candidates-{}.csv",
        crate::util::utc_stamp(crate::util::now_secs())
    ));

    let mut out = String::from(
        "files_lost,leaf_name,folder,files_in_folder,pct_duplicated,reclaim_bytes,reclaim_gb,kept_copies_in\r\n",
    );
    for fl in all {
        let total = count_under(conn, &fl.folder).unwrap_or(0);
        let lost = fl.victims.len() as i64;
        let pct = if total > 0 {
            100.0 * lost as f64 / total as f64
        } else {
            0.0
        };
        let bytes: i64 = fl.victims.iter().map(|v| v.size).sum();
        let mut cps: Vec<(&String, &usize)> = fl.counterparts.iter().collect();
        cps.sort_by(|a, b| b.1.cmp(a.1));
        let kept = cps
            .iter()
            .take(3)
            .map(|(folder, n)| format!("{folder} ({n})"))
            .collect::<Vec<_>>()
            .join("; ");

        out.push_str(&format!(
            "{},{},{},{},{:.0},{},{:.2},{}\r\n",
            lost,
            csv_field(&leaf_name(&fl.folder)),
            csv_field(&fl.folder),
            total,
            pct,
            bytes,
            bytes as f64 / 1e9,
            csv_field(&kept),
        ));
    }

    let mut f = std::fs::File::create(&path)?;
    f.write_all(&[0xEF, 0xBB, 0xBF])?; // UTF-8 BOM
    f.write_all(out.as_bytes())?;
    Ok(path)
}

fn leaf_name(folder: &str) -> String {
    match folder.rfind(['/', '\\']) {
        Some(i) => folder[i + 1..].to_string(),
        None => folder.to_string(),
    }
}

/// Quote a CSV field if needed (RFC 4180): wrap in quotes and double any quotes.
fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Count indexed files anywhere under a folder.
fn count_under(conn: &rusqlite::Connection, folder: &str) -> Result<i64> {
    let sep = std::path::MAIN_SEPARATOR;
    let like = format!("{folder}{sep}%");
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM files WHERE path LIKE ?1", [like], |r| {
        r.get(0)
    })?;
    Ok(n)
}

fn open_in_file_manager(path: &str) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

fn human(n: i64) -> String {
    crate::util::human_bytes(n.max(0) as u64)
}
