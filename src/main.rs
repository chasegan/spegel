mod cli;
mod db;
mod dupes;
mod hashing;
mod quarantine;
mod scan;
mod sync;
mod util;

use anyhow::Result;
use clap::Parser;

use cli::{Cli, Command};

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Scan { root, jobs } => scan::run(&cli.db, &root, jobs),
        Command::Dupes { json, jobs } => dupes::run(&cli.db, jobs, json),
        Command::Quarantine { apply, dir, jobs } => {
            quarantine::run(&cli.db, dir, apply, jobs)
        }
        Command::Restore { batch, apply } => quarantine::restore(&cli.db, batch, apply),
        Command::Sync {
            source,
            dest,
            apply,
        } => sync::run(&cli.db, &source, &dest, apply),
    }
}
