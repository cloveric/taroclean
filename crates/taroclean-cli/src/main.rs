mod cli;
mod render;
mod tui;

use anyhow::Result;
use clap::Parser;
use cli::{Cli, Commands, ScanArgs, UiArgs};
use std::io::{self, IsTerminal};
use taroclean_core::config::Config;

fn main() -> Result<()> {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    let cli = Cli::parse();
    let cfg = Config::load()?;

    match cli.command {
        None => {
            if io::stdin().is_terminal() && io::stdout().is_terminal() {
                render::cmd_ui(&cfg, UiArgs::default())
            } else {
                render::cmd_scan(&cfg, ScanArgs::default())
            }
        }
        Some(Commands::Gui) => render::cmd_gui(),
        Some(Commands::Ui(args)) => render::cmd_ui(&cfg, args),
        Some(Commands::Scan(args)) => render::cmd_scan(&cfg, args),
        Some(Commands::Clean(args)) => render::cmd_clean(&cfg, args),
        Some(Commands::Freed(args)) => render::cmd_freed(args),
        Some(Commands::Snapshots(args)) => render::cmd_snapshots(&cfg, args.action),
        Some(Commands::Top(args)) => render::cmd_top(args),
        Some(Commands::Config(args)) => render::cmd_config(&cfg, args.action),
    }
}
