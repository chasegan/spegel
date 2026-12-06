use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

/// Which copy of a duplicate group to keep (the rest are quarantined).
#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum KeepRule {
    /// Keep the copy whose folder path is shortest (most top-level/organized).
    ShortestFolder,
    /// Keep the copy with the fewest folder levels (shallowest).
    Shallowest,
    /// Keep the oldest copy by modification time.
    Oldest,
}

/// spegel — find exact duplicate photos/videos and keep a safe backup mirror.
#[derive(Parser)]
#[command(name = "spegel", version, about, long_about = None)]
pub struct Cli {
    /// Path to the index database. Defaults to `<root>/.spegel/index.db`,
    /// discovered git-style by walking up from the current directory.
    /// Overridable with the SPEGEL_DB environment variable.
    #[arg(long, global = true)]
    pub db: Option<PathBuf>,

    /// Which copy of each duplicate to keep. Affects dupes, quarantine,
    /// review and breadcrumbs.
    #[arg(long, value_enum, global = true, default_value = "shortest-folder")]
    pub keep: KeepRule,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Walk a directory and (incrementally) index file metadata.
    Scan {
        /// Root directory to index (e.g. D:\Photos).
        root: PathBuf,
        /// Parallel worker threads (0 = auto).
        #[arg(long, default_value_t = 0)]
        jobs: usize,
    },

    /// Analyze the index and report exact-duplicate groups.
    ///
    /// Uses a size -> sample-hash -> full-hash funnel so most of the
    /// library is never fully read.
    Dupes {
        /// Emit machine-readable JSON instead of a human report.
        #[arg(long)]
        json: bool,
        /// Parallel worker threads for hashing (0 = auto = one per core).
        /// On a spinning/external hard drive, try `--jobs 1` or `2`: fewer
        /// concurrent readers means far less head-seeking and often *faster*
        /// full hashing. Use the default (or higher) on an SSD.
        #[arg(long, default_value_t = 0)]
        jobs: usize,
    },

    /// Move duplicates to a reversible quarantine (dry-run unless --apply).
    ///
    /// The best copy of each group is kept in place; the rest are moved,
    /// never deleted. Every move is recorded so `restore` can undo it.
    Quarantine {
        /// Actually move files. Without this it is a dry run.
        #[arg(long)]
        apply: bool,
        /// Quarantine destination folder. Put this on the SAME drive as your
        /// photos (e.g. D:\spegel-quarantine) for instant moves.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Parallel worker threads for hashing (0 = auto).
        #[arg(long, default_value_t = 0)]
        jobs: usize,
        /// Don't leave a breadcrumb record file in folders that lose files.
        #[arg(long)]
        no_breadcrumbs: bool,
        /// Only move duplicates located under this folder (repeatable). The
        /// keeper of each group is still chosen from ALL copies, so a copy
        /// outside the scope is never touched but still counts as the master.
        /// Use this to clean up a freshly imported dump without acting on the
        /// whole library.
        #[arg(long, value_name = "PATH")]
        under: Vec<PathBuf>,
    },

    /// Show indexing / hashing / duplicate progress from the index.
    ///
    /// Reads only persisted state, so the numbers are the same before and
    /// after a restart — a durable view of how far along a long job is.
    Status,

    /// Estimate the hashing workload without reading any file contents.
    ///
    /// Reads only the index, so it's instant. Shows how many files share a
    /// size, the largest same-size clusters, how much still needs hashing, and
    /// a rough time estimate — a dry run before committing to a long `dupes`.
    Plan {
        /// Assumed sustained read speed (MB/s) for the rough time estimate.
        #[arg(long, default_value_t = 100)]
        mbps: u64,
    },

    /// Drop a breadcrumb file into each folder that has duplicates, naming where
    /// the master (kept) copies live. Moves nothing — purely informational, for
    /// navigating masters during manual review. Dry-run unless --apply.
    Breadcrumbs {
        /// Actually write the files. Without this it is a dry run.
        #[arg(long)]
        apply: bool,
        /// Only annotate folders with at least this many duplicate files.
        #[arg(long, default_value_t = 1)]
        min: usize,
        /// Only annotate folders whose path contains any of these
        /// comma-separated substrings (case-insensitive).
        #[arg(long)]
        name: Option<String>,
        /// Name of the breadcrumb file written into each folder.
        #[arg(long, default_value = "_duplicate_copies_removed_see_here.txt")]
        filename: String,
    },

    /// Interactively review folders that would lose files to quarantine and
    /// protect the intentional selections (e.g. "favourites"/"best").
    ///
    /// Steps through the highest-impact folders first; your choices are saved
    /// to an editable `.spegel/protected.txt`. Files in a protected folder are
    /// never quarantined.
    Review {
        /// Only show folders that would lose at least this many files.
        #[arg(long, default_value_t = 3)]
        min: usize,
        /// Don't prompt — just summarise how many folders you'd step through and
        /// how concentrated the duplicates are.
        #[arg(long)]
        summary: bool,
        /// Only consider folders whose path contains any of these
        /// comma-separated substrings (case-insensitive), e.g.
        /// --name "favourites,best,to save,keep". Great for finding curated
        /// folders among a sea of camera dumps.
        #[arg(long)]
        name: Option<String>,
        /// Write all candidate folders to a timestamped CSV in .spegel/ (for
        /// scanning in Excel/Sheets) instead of prompting.
        #[arg(long)]
        csv: bool,
    },

    /// Manage the protected-folder list (`.spegel/protected.txt`).
    Protect {
        /// List currently protected folders.
        #[arg(long)]
        list: bool,
        /// Add a folder to the protected list.
        #[arg(long, value_name = "PATH")]
        add: Option<PathBuf>,
        /// Remove a folder from the protected list.
        #[arg(long, value_name = "PATH")]
        remove: Option<PathBuf>,
        /// Preview how many folders/files a path or glob would protect, WITHOUT
        /// adding it to the list. Good for sanity-checking a path first.
        #[arg(long, value_name = "PATH_OR_GLOB")]
        test: Option<String>,
    },

    /// Reset the index. Pick a scope; nothing happens without one.
    ///
    /// For ordinary staleness (moved/added/deleted files) you usually don't
    /// need this — just re-run `scan`, which is incremental and keeps the
    /// expensive hash cache.
    Reset {
        /// Clear cached hashes only, forcing a re-hash on the next `dupes`.
        /// Keeps the file list, so no re-scan is needed.
        #[arg(long)]
        hashes: bool,
        /// Delete the entire index database (a full re-scan + re-hash follows).
        #[arg(long)]
        all: bool,
        /// Confirm a destructive reset (required for --all).
        #[arg(long)]
        yes: bool,
    },

    /// Restore quarantined files back to their original locations.
    Restore {
        /// Restore a specific batch id. Defaults to the most recent batch.
        #[arg(long)]
        batch: Option<String>,
        /// Actually move files back. Without this it is a dry run.
        #[arg(long)]
        apply: bool,
    },

    /// Permanently delete quarantined files to reclaim their space.
    ///
    /// This is the one irreversible step in spegel: after a purge, `restore`
    /// can no longer undo that batch. Before deleting anything it re-checks
    /// that every file still has a surviving copy with the same content hash
    /// in the index; files without one are left in quarantine and reported.
    /// Dry-run unless --yes.
    Purge {
        /// Purge a specific batch id. Defaults to ALL un-restored batches.
        #[arg(long)]
        batch: Option<String>,
        /// Actually delete the files.
        #[arg(long)]
        yes: bool,
    },

    /// Mirror files to a backup drive. Additive: copies new/changed files and
    /// NEVER deletes anything on the destination (wiping the source can't wipe
    /// the backup). Dry-run unless --apply.
    Sync {
        /// Source directory.
        source: PathBuf,
        /// Destination directory (external drive).
        dest: PathBuf,
        /// Actually copy files. Without this it is a dry run.
        #[arg(long)]
        apply: bool,
        /// Re-read each copied file and compare its BLAKE3 hash to the source.
        #[arg(long)]
        verify: bool,
    },
}
