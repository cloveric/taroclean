mod apfs;
mod cleaner;
mod cli;
mod config;
mod format;
mod safety;
mod scanner;
mod tui;

use anyhow::Result;
use clap::Parser;
use cli::{Cli, Commands, ScanArgs, UiArgs};
use config::Config;
use std::io::{self, IsTerminal};

fn main() -> Result<()> {
    // Restore default Unix SIGPIPE handling so piping `taroclean scan | head` never panics.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    let cli = Cli::parse();
    let cfg = Config::load()?;

    match cli.command {
        None => {
            if io::stdin().is_terminal() && io::stdout().is_terminal() {
                cleaner::cmd_ui(&cfg, UiArgs::default())
            } else {
                cleaner::cmd_scan(&cfg, ScanArgs::default())
            }
        }
        Some(Commands::Ui(args)) => cleaner::cmd_ui(&cfg, args),
        Some(Commands::Scan(args)) => cleaner::cmd_scan(&cfg, args),
        Some(Commands::Clean(args)) => cleaner::cmd_clean(&cfg, args),
        Some(Commands::Freed(args)) => cleaner::cmd_freed(args),
        Some(Commands::Snapshots(args)) => cleaner::cmd_snapshots(&cfg, args.action),
        Some(Commands::Top(args)) => cleaner::cmd_top(args),
        Some(Commands::Config(args)) => cleaner::cmd_config(&cfg, args.action),
    }
}
