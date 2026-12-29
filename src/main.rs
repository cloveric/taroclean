mod apfs;
mod cleaner;
mod cli;
mod config;
mod format;
mod safety;
mod scanner;

use anyhow::Result;
use clap::Parser;
use cli::{Cli, Commands, ScanArgs};
use config::Config;

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load()?;

    match cli.command {
        None => cleaner::cmd_scan(&cfg, ScanArgs::default()),
        Some(Commands::Scan(args)) => cleaner::cmd_scan(&cfg, args),
        Some(Commands::Clean(args)) => cleaner::cmd_clean(&cfg, args),
        Some(Commands::Freed(args)) => cleaner::cmd_freed(args),
        Some(Commands::Snapshots(args)) => cleaner::cmd_snapshots(&cfg, args.action),
        Some(Commands::Top(args)) => cleaner::cmd_top(args),
        Some(Commands::Config(args)) => cleaner::cmd_config(&cfg, args.action),
    }
}
