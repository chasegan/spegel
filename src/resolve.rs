use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

/// Name of the per-library metadata directory (holds the index + quarantine).
pub const DIR: &str = ".spegel";
const INDEX: &str = "index.db";

fn from_env() -> Option<PathBuf> {
    match std::env::var("SPEGEL_DB") {
        Ok(v) if !v.is_empty() => Some(PathBuf::from(v)),
        _ => None,
    }
}

/// Resolve the index path for a `scan` of `root`. Precedence:
/// explicit `--db` > `SPEGEL_DB` > `<root>/.spegel/index.db` (created here).
pub fn for_scan(explicit: Option<&Path>, root: &Path) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Some(p) = from_env() {
        return Ok(p);
    }
    let dir = root.join(DIR);
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(INDEX))
}

/// Find an existing index for commands that don't take a root. Precedence:
/// explicit `--db` > `SPEGEL_DB` > nearest `.spegel/index.db` walking up from
/// the current directory (git-style discovery).
pub fn discover(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Some(p) = from_env() {
        return Ok(p);
    }
    let mut cur = std::env::current_dir()?;
    loop {
        let cand = cur.join(DIR).join(INDEX);
        if cand.exists() {
            return Ok(cand);
        }
        if !cur.pop() {
            break;
        }
    }
    bail!(
        "No spegel index found (looked for {DIR}/{INDEX} from the current directory upward).\n\
         Run `spegel scan <root>` first, or pass --db <path>."
    );
}
