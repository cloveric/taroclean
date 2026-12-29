use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use taroclean_core::scanner::Category;

#[derive(Debug, Parser)]
#[command(
    name = "taroclean",
    version,
    about = "Fast, APFS clone-aware disk cleanup CLI, TUI & native macOS GUI for TaroBird development"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Launch the native macOS pure-Rust desktop GUI (`TaroClean.app` / `taroclean-app`)
    Gui,

    /// Launch full-screen interactive terminal TUI dashboard
    Ui(UiArgs),

    /// Scan TaroBird & developer caches, build targets, simulators, and snapshots (read-only)
    Scan(ScanArgs),

    /// Clean selected caches, build artifacts, simulators, and snapshots safely
    Clean(CleanArgs),

    /// Estimate exact bytes freed if PATH(s) were deleted together (APFS clones + hardlinks aware)
    Freed(FreedArgs),

    /// Inspect, delete, or thin macOS APFS / Time Machine local snapshots and host backups
    Snapshots(SnapshotsArgs),

    /// Show top disk consumers under a directory (APFS clone-aware)
    Top(TopArgs),

    /// Show, initialize, or add permanent excludes to ~/.config/taroclean/config.toml
    Config(ConfigArgs),
}

#[derive(Debug, Args, Default)]
pub struct UiArgs {
    /// Categories to load into TUI (defaults to high-confidence safe categories)
    #[arg(short, long, value_delimiter = ',')]
    pub category: Vec<Category>,

    /// Also include opt-in categories (node, scratch) and heavy re-download caches
    #[arg(short, long)]
    pub all: bool,

    /// Minimum age before an item is eligible (e.g. 24h, 7d, 0). Overrides config.
    #[arg(long)]
    pub min_age: Option<String>,

    /// Skip tiny items smaller than this size (default from config: 100M; use 0 for all)
    #[arg(long)]
    pub min_size: Option<String>,

    /// Bypass soft guards (age / active repo); hard safety locks remain strictly enforced
    #[arg(long)]
    pub force: bool,

    /// Extra development roots to scan (repeatable)
    #[arg(long)]
    pub root: Vec<PathBuf>,

    /// Start in macOS Trash mode instead of permanent delete
    #[arg(long)]
    pub trash: bool,
}

#[derive(Debug, Args, Default)]
pub struct ScanArgs {
    /// Categories to scan (comma-separated or repeated)
    #[arg(short, long, value_delimiter = ',')]
    pub category: Vec<Category>,

    /// Also include opt-in categories (node, scratch) and heavy re-download caches
    #[arg(short, long)]
    pub all: bool,

    /// Include read-only disk insights (chat attachments, AI sessions, HF models)
    #[arg(long)]
    pub insights: bool,

    /// Minimum age before an item is eligible (e.g. 24h, 7d, 0). Overrides config.
    #[arg(long)]
    pub min_age: Option<String>,

    /// Bypass soft guards (age / active repo); hard safety locks remain strictly enforced
    #[arg(long)]
    pub force: bool,

    /// Extra development roots to scan (repeatable)
    #[arg(long)]
    pub root: Vec<PathBuf>,

    /// Skip tiny items smaller than this size (default from config: 100M; use 0 for all)
    #[arg(long)]
    pub min_size: Option<String>,

    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CleanArgs {
    /// Categories to clean (comma-separated or repeated)
    #[arg(short, long, value_delimiter = ',')]
    pub category: Vec<Category>,

    /// Include opt-in categories (node, scratch) and heavy re-download caches as well
    #[arg(short, long)]
    pub all: bool,

    /// Also delete non-default opt-in items (e.g. simulators, scratch, snapshots) in non-interactive `--apply`
    #[arg(long)]
    pub include_opt_in: bool,

    /// Minimum age before an item is eligible (e.g. 24h, 7d, 0). Overrides config.
    #[arg(long)]
    pub min_age: Option<String>,

    /// Skip tiny items smaller than this size (default from config: 100M; use 0 for all)
    #[arg(long)]
    pub min_size: Option<String>,

    /// Bypass soft guards (age / active repo); hard safety locks remain strictly enforced
    #[arg(long)]
    pub force: bool,

    /// Extra development roots to scan (repeatable)
    #[arg(long)]
    pub root: Vec<PathBuf>,

    /// Move items to macOS Trash (/usr/bin/trash) instead of permanently deleting
    #[arg(long)]
    pub trash: bool,

    /// Preview what would be cleaned without deleting anything
    #[arg(long)]
    pub dry_run: bool,

    /// Apply cleanup non-interactively (asks confirmation unless --yes is also given)
    #[arg(long)]
    pub apply: bool,

    /// Skip confirmation prompt when used with --apply
    #[arg(short = 'y', long)]
    pub yes: bool,

    /// Launch interactive TUI selector
    #[arg(short, long)]
    pub interactive: bool,

    /// Output machine-readable JSON summary
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct FreedArgs {
    /// One or more files or directories to analyze together
    #[arg(required = true)]
    pub paths: Vec<PathBuf>,

    /// Show per-path breakdown in addition to combined total
    #[arg(short, long)]
    pub breakdown: bool,

    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SnapshotsArgs {
    #[command(subcommand)]
    pub action: Option<SnapshotAction>,
}

#[derive(Debug, Subcommand)]
pub enum SnapshotAction {
    /// List macOS APFS / Time Machine local snapshots and TaroBird SQLite backups
    List {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Delete specific or all Time Machine local snapshots
    Delete {
        /// Snapshot timestamps (e.g. 2026-12-28-235959)
        timestamps: Vec<String>,
        /// Delete all local Time Machine snapshots on /
        #[arg(long)]
        all: bool,
        /// Actually execute deletion (default is dry-run)
        #[arg(long)]
        apply: bool,
    },
    /// Ask APFS to thin local snapshots by reclaiming a target size (e.g. 50G)
    Thin {
        /// Target space to reclaim (default: 50G)
        #[arg(default_value = "50G")]
        size: String,
        /// Urgency level 1..=4 (default: 4)
        #[arg(long, default_value_t = 4)]
        urgency: u8,
        /// Actually execute thinning (default is dry-run)
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Debug, Args)]
pub struct TopArgs {
    /// Directory to analyze (defaults to current working directory)
    pub path: Option<PathBuf>,

    /// Number of entries to display
    #[arg(short = 'n', long, default_value_t = 20)]
    pub limit: usize,

    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: Option<ConfigAction>,
}

#[derive(Debug, Subcommand)]
pub enum ConfigAction {
    /// Print effective configuration as TOML
    Show,
    /// Print configuration file path
    Path,
    /// Create ~/.config/taroclean/config.toml with annotated defaults
    Init {
        /// Overwrite existing config file
        #[arg(long)]
        force: bool,
    },
    /// Permanently add a path (e.g. an active worktree or cache) to exclude_paths
    Exclude {
        /// Path to protect permanently
        path: PathBuf,
    },
}
