use std::path::Path;

use anyhow::Result;

/// Placeholder for the backup-mirror command.
///
/// Planned behaviour (see TODO.md): copy new/changed files from `source` to
/// `dest`, verify by hash, and NEVER delete on the destination — so wiping the
/// source can never wipe the backup.
pub fn run(_explicit_db: Option<&Path>, source: &Path, dest: &Path, _apply: bool) -> Result<()> {
    println!("`spegel sync` is not implemented yet.");
    println!(
        "Planned: additive, hash-verified mirror {} -> {}",
        source.display(),
        dest.display()
    );
    println!("It will never delete files on the destination. See TODO.md.");
    Ok(())
}
