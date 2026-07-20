use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;

use crate::db;
use crate::dupes;
use crate::protect::{self, Matcher};
use crate::resolve;
use crate::util::{now_secs, utc_stamp};

/// Filename for the record breadcrumb quarantine leaves behind.
pub const RECORD_FILENAME: &str = "_duplicate_copies_removed_see_here.txt";

/// A file that was actually moved to quarantine out of a folder.
pub struct MovedRecord {
    pub file_name: String,
    pub master_path: String,
    pub quarantine_path: String,
}

/// Write a record breadcrumb into each folder that had files quarantined,
/// listing exactly what was moved out, each file's master (kept) copy, and
/// where the moved copy now sits — plus the restore command. Returns
/// (written, failed).
pub fn write_move_records(
    by_folder: &HashMap<String, Vec<MovedRecord>>,
    batch: &str,
    filename: &str,
) -> (usize, usize) {
    let stamp = utc_stamp(now_secs());
    let mut written = 0usize;
    let mut failed = 0usize;
    for (folder, recs) in by_folder {
        let path = Path::new(folder).join(filename);
        match write_utf8_bom(&path, &render_move(recs, batch, &stamp)) {
            Ok(()) => written += 1,
            Err(e) => {
                eprintln!("  ! breadcrumb {}: {e:#}", path.display());
                failed += 1;
            }
        }
    }
    (written, failed)
}

fn render_move(recs: &[MovedRecord], batch: &str, stamp: &str) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "{} file(s) were MOVED OUT of this folder by spegel on {stamp} UTC.\r\n",
        recs.len()
    ));
    s.push_str(&format!("Batch: {batch}\r\n"));
    s.push_str("They were exact duplicates. Below is each moved file, its kept \"master\"\r\n");
    s.push_str("copy, and where the moved copy now sits in quarantine.\r\n\r\n");

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for r in recs {
        *counts.entry(parent_of(&r.master_path)).or_insert(0) += 1;
    }
    let mut summary: Vec<(&&str, &usize)> = counts.iter().collect();
    summary.sort_by(|a, b| b.1.cmp(a.1));
    s.push_str("MASTER COPIES ARE IN:\r\n");
    for (folder, n) in summary {
        s.push_str(&format!("   {n:>6} file(s)  {folder}\r\n"));
    }

    let mut rows: Vec<&MovedRecord> = recs.iter().collect();
    rows.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    s.push_str("\r\nMOVED FILE  ->  MASTER COPY  ->  QUARANTINE LOCATION:\r\n");
    for r in rows {
        s.push_str(&format!("   {}\r\n", r.file_name));
        s.push_str(&format!("       master:    {}\r\n", r.master_path));
        s.push_str(&format!("       moved to:  {}\r\n", r.quarantine_path));
    }
    s.push_str(&format!(
        "\r\nRestore everything from this batch with:\r\n   spegel restore --batch {batch} --apply\r\n"
    ));
    s
}

/// One duplicate file in a folder, with a pointer to the master copy kept.
struct Removed {
    file_name: String,
    master_path: String,
    master_folder: String,
}

/// Write a breadcrumb into each folder that holds duplicate files, naming where
/// the master (kept) copies live. Moves nothing — purely informational, so you
/// can navigate the masters while reviewing manually. Dry-run unless `--apply`.
pub fn run(
    explicit_db: Option<&Path>,
    apply: bool,
    min: usize,
    name: Option<String>,
    filename: String,
) -> Result<()> {
    let db_path = resolve::discover(explicit_db)?;
    let mut conn = db::open(&db_path)?;
    let (groups, interrupted) = dupes::find_groups(&mut conn)?;
    if interrupted {
        println!("Hashing isn't finished — run `spegel dupes` first, then breadcrumbs.");
        return Ok(());
    }
    if groups.is_empty() {
        println!("No exact duplicates found — no breadcrumbs to write.");
        return Ok(());
    }

    // Protected folders keep their copies, so they aren't "losing" anything.
    let matcher = Matcher::build(&protect::load(&db_path));

    let mut by_folder: HashMap<String, Vec<Removed>> = HashMap::new();
    for g in &groups {
        let keep = dupes::keeper_index(&g.files);
        let master = &g.files[keep];
        let master_folder = parent_of(&master.path).to_string();
        for (i, f) in g.files.iter().enumerate() {
            if i == keep || matcher.is_protected(&f.path) {
                continue;
            }
            by_folder
                .entry(parent_of(&f.path).to_string())
                .or_default()
                .push(Removed {
                    file_name: leaf_name(&f.path),
                    master_path: master.path.clone(),
                    master_folder: master_folder.clone(),
                });
        }
    }

    let needles = parse_names(&name);
    let mut folders: Vec<(String, Vec<Removed>)> = by_folder
        .into_iter()
        .filter(|(_, v)| v.len() >= min)
        .filter(|(folder, _)| name_matches(folder, &needles))
        .collect();
    folders.sort_by(|a, b| b.1.len().cmp(&a.1.len()));

    if folders.is_empty() {
        println!("No folders with duplicates match the given filters.");
        return Ok(());
    }

    let total_files: usize = folders.iter().map(|(_, v)| v.len()).sum();

    if !apply {
        println!(
            "DRY RUN — would write '{filename}' into {} folder(s) ({} duplicate files noted).\n",
            folders.len(),
            total_files
        );
        for (folder, removed) in folders.iter().take(20) {
            println!("  {folder}  ({} dupes)", removed.len());
        }
        if folders.len() > 20 {
            println!("  ... and {} more folder(s)", folders.len() - 20);
        }
        println!("\nNothing is moved. Pass --apply to write the breadcrumb files.");
        return Ok(());
    }

    let stamp = utc_stamp(now_secs());
    let mut written = 0usize;
    let mut failed = 0usize;
    for (folder, removed) in &folders {
        let path = Path::new(folder).join(&filename);
        let content = render(removed, &stamp);
        match write_utf8_bom(&path, &content) {
            Ok(()) => written += 1,
            Err(e) => {
                eprintln!("  ! {}: {e:#}", path.display());
                failed += 1;
            }
        }
    }
    println!("Wrote {written} breadcrumb file(s) named '{filename}' ({total_files} duplicates noted).");
    if failed > 0 {
        println!("{failed} could not be written (see errors above).");
    }
    Ok(())
}

/// Render the breadcrumb body: a master-folder summary, then each file's master.
fn render(removed: &[Removed], stamp: &str) -> String {
    let mut s = String::new();
    s.push_str("The files in this folder are EXACT DUPLICATES of copies kept elsewhere.\r\n");
    s.push_str(&format!(
        "Written by spegel on {stamp} UTC. Nothing has been moved — this is a pointer.\r\n"
    ));
    s.push_str("spegel keeps the oldest / most top-level copy of each file (the \"master\").\r\n\r\n");

    // Summary: how many of this folder's dupes have masters in each folder.
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for r in removed {
        *counts.entry(r.master_folder.as_str()).or_insert(0) += 1;
    }
    let mut summary: Vec<(&&str, &usize)> = counts.iter().collect();
    summary.sort_by(|a, b| b.1.cmp(a.1));
    s.push_str("MASTER COPIES ARE IN:\r\n");
    for (folder, n) in summary {
        s.push_str(&format!("   {n:>6} file(s)  {folder}\r\n"));
    }

    // Per-file mapping, sorted by filename for easy scanning.
    let mut rows: Vec<&Removed> = removed.iter().collect();
    rows.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    s.push_str("\r\nEACH DUPLICATE FILE HERE  ->  ITS MASTER COPY:\r\n");
    for r in rows {
        s.push_str(&format!("   {}  ->  {}\r\n", r.file_name, r.master_path));
    }
    s
}

/// Write text as UTF-8 with a BOM so Notepad shows accented paths correctly.
fn write_utf8_bom(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    f.write_all(&[0xEF, 0xBB, 0xBF])?;
    f.write_all(content.as_bytes())?;
    Ok(())
}

fn parse_names(name: &Option<String>) -> Vec<String> {
    match name {
        Some(s) => s
            .split(',')
            .map(|x| x.trim().to_lowercase())
            .filter(|x| !x.is_empty())
            .collect(),
        None => Vec::new(),
    }
}

fn name_matches(folder: &str, needles: &[String]) -> bool {
    if needles.is_empty() {
        return true;
    }
    let lower = folder.to_lowercase();
    needles.iter().any(|n| lower.contains(n))
}

fn parent_of(path: &str) -> &str {
    match path.rfind(['/', '\\']) {
        Some(i) => &path[..i],
        None => path,
    }
}

fn leaf_name(path: &str) -> String {
    match path.rfind(['/', '\\']) {
        Some(i) => path[i + 1..].to_string(),
        None => path.to_string(),
    }
}
