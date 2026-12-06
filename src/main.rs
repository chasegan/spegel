mod breadcrumbs;
mod cli;
mod db;
mod dupes;
mod hashing;
mod plan;
mod protect;
mod quarantine;
mod reset;
mod resolve;
mod scan;
mod signal;
mod status;
mod sync;
mod util;

use anyhow::Result;
use clap::Parser;

use cli::{Cli, Command};

fn main() -> Result<()> {
    let cli = Cli::parse();
    signal::install();
    dupes::set_keep_rule(cli.keep);

    let db = cli.db.as_deref();

    // Commands that pick keepers need the protected + dump-word lists. If the
    // index can't be found, skip silently; the command reports the error itself.
    if matches!(
        cli.command,
        Command::Dupes { .. }
            | Command::Quarantine { .. }
            | Command::Breadcrumbs { .. }
            | Command::Review { .. }
    ) {
        if let Ok(p) = resolve::discover(db) {
            dupes::init_keeper_prefs(&p);
        }
    }

    match cli.command {
        Command::Scan { root, jobs } => scan::run(db, &root, jobs),
        Command::Dupes { json, jobs } => dupes::run(db, jobs, json),
        Command::Quarantine {
            apply,
            dir,
            jobs,
            no_breadcrumbs,
            under,
        } => quarantine::run(db, dir, apply, jobs, no_breadcrumbs, under),
        Command::Status => status::run(db),
        Command::Plan { mbps } => plan::run(db, mbps),
        Command::Review {
            min,
            summary,
            name,
            csv,
        } => protect::review(db, min, summary, name, csv),
        Command::Breadcrumbs {
            apply,
            min,
            name,
            filename,
        } => breadcrumbs::run(db, apply, min, name, filename),
        Command::Protect {
            list,
            add,
            remove,
            test,
        } => protect::manage(db, list, add.as_deref(), remove.as_deref(), test),
        Command::Reset { hashes, all, yes } => reset::run(db, hashes, all, yes),
        Command::Restore { batch, apply } => quarantine::restore(db, batch, apply),
        Command::Purge { batch, yes } => quarantine::purge(db, batch, yes),
        Command::Sync {
            source,
            dest,
            apply,
            verify,
        } => sync::run(db, &source, &dest, apply, verify),
    }
}
