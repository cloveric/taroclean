use crate::apfs::{SpaceStats, scan_path_parallel, scan_paths_combined, volume_space};
use crate::cli::{CleanArgs, ConfigAction, FreedArgs, ScanArgs, SnapshotAction, TopArgs};
use crate::config::Config;
use crate::format::{
    format_age, format_bytes, format_bytes_signed, format_count, parse_duration_spec,
    parse_size_spec, shorten_home,
};
use crate::safety::remove_path;
use crate::scanner::snapshots::{
    delete_local_snapshot, list_local_snapshots, thin_local_snapshots,
};
use crate::scanner::{
    ActionKind, Candidate, Category, ScanOptions, ScanReport, combine_candidates, run_scan,
};
use anyhow::{Context, Result, bail};
use dialoguer::{Confirm, MultiSelect};
use indicatif::{ProgressBar, ProgressStyle};
use owo_colors::{OwoColorize, Stream, Style};
use rayon::prelude::*;
use serde::Serialize;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

fn resolve_categories(explicit: &[Category], all: bool) -> Vec<Category> {
    if !explicit.is_empty() {
        return explicit.to_vec();
    }
    if all {
        Category::ALL.to_vec()
    } else {
        Category::SAFE_DEFAULT.to_vec()
    }
}

pub fn cmd_scan(cfg: &Config, args: ScanArgs) -> Result<()> {
    let min_age_str = args.min_age.as_deref().unwrap_or(&cfg.min_age);
    let min_age = parse_duration_spec(min_age_str)?;
    let min_size = parse_size_spec(&args.min_size)?;
    let categories = resolve_categories(&args.category, args.all);
    let show_progress = !args.json && std::io::stderr().is_terminal();

    let report = run_scan(
        cfg,
        &ScanOptions {
            categories,
            min_age,
            force: args.force,
            extra_roots: args.root,
            show_progress,
        },
    );

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    print_scan_report(&report, min_size);
    Ok(())
}

pub fn print_scan_report(report: &ScanReport, min_display_size: u64) {
    let home = crate::config::home_dir();
    println!(
        "{} {}",
        "taroclean".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan())),
        "scan report (read-only)".if_supports_color(Stream::Stdout, |t| t.dimmed())
    );

    if let Some(vs) = volume_space(&home) {
        let pct = if vs.total_bytes > 0 {
            (vs.used_bytes as f64 / vs.total_bytes as f64) * 100.0
        } else {
            0.0
        };
        println!(
            "Disk: {} available / {} total ({:.1}% used)",
            format_bytes(vs.available_bytes)
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green())),
            format_bytes(vs.total_bytes),
            pct
        );
    }

    if !report.active_builders.is_empty() {
        println!(
            "{} Active build processes detected: {}",
            "Warning:".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().yellow())),
            report.active_builders.join(", ")
        );
    }

    if !report.local_snapshots.is_empty() {
        println!(
            "{} {} APFS local snapshot(s) present on volume — deleted files may remain pinned until snapshots are removed/thinned (`taroclean snapshots`).",
            "Note:".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().yellow())),
            report.local_snapshots.len()
        );
    }

    println!();

    if report.candidates.is_empty() {
        println!(
            "{}",
            "No matching cache, build, or snapshot items found."
                .if_supports_color(Stream::Stdout, |t| t.green())
        );
        return;
    }

    for &cat in Category::ALL {
        let items: Vec<&Candidate> = report
            .candidates
            .iter()
            .filter(|c| c.category == cat)
            .collect();
        if items.is_empty() {
            continue;
        }

        let cleanable_in_cat: Vec<&Candidate> =
            items.iter().copied().filter(|c| c.is_cleanable()).collect();
        let (cat_combined, _, cat_synergy) = combine_candidates(cleanable_in_cat.iter().copied());

        println!(
            "{} {}  ({} item{}, {} reclaimable{})",
            format!("[{}]", cat.label())
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().blue())),
            cat.description()
                .if_supports_color(Stream::Stdout, |t| t.bold()),
            items.len(),
            if items.len() == 1 { "" } else { "s" },
            format_bytes(cat_combined.reclaimable_bytes)
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green())),
            if cat_synergy > 0 {
                format!(", +{} clone synergy", format_bytes(cat_synergy))
            } else {
                String::new()
            }
        );

        let mut hidden_count = 0usize;
        let mut hidden_bytes = 0u64;

        for item in &items {
            let is_non_path = item.path.is_none();
            if !is_non_path
                && item.stats.apparent_bytes < min_display_size
                && item.stats.reclaimable_bytes < min_display_size
            {
                hidden_count += 1;
                if item.is_cleanable() {
                    hidden_bytes = hidden_bytes.saturating_add(item.stats.reclaimable_bytes);
                }
                continue;
            }

            let size_col = if is_non_path {
                format!("{:>10}", "snapshot")
            } else {
                format!("{:>10}", format_bytes(item.stats.reclaimable_bytes))
            };

            let extra = if is_non_path {
                String::new()
            } else {
                let mut parts = Vec::new();
                if item.stats.apparent_bytes != item.stats.reclaimable_bytes {
                    parts.push(format!(
                        "apparent {}",
                        format_bytes(item.stats.apparent_bytes)
                    ));
                }
                if item.stats.shared_bytes > 0 {
                    parts.push(format!("shared {}", format_bytes(item.stats.shared_bytes)));
                }
                if let Some(secs) = item.age_secs {
                    parts.push(format!("age {}", format_age(Duration::from_secs(secs))));
                }
                if parts.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", parts.join(", "))
                }
            };

            let status = match &item.protected_reason {
                Some(reason) => format!(
                    " {}",
                    format!("[protected: {reason}]")
                        .if_supports_color(Stream::Stdout, |t| t.yellow())
                ),
                None => String::new(),
            };

            let colored_size = if item.is_cleanable() {
                format!(
                    "{}",
                    size_col.if_supports_color(Stream::Stdout, |t| t.green())
                )
            } else {
                format!(
                    "{}",
                    size_col.if_supports_color(Stream::Stdout, |t| t.dimmed())
                )
            };

            println!(
                "  {}  {}{}{}",
                colored_size,
                item.label,
                extra.if_supports_color(Stream::Stdout, |t| t.dimmed()),
                status
            );
        }

        if hidden_count > 0 {
            println!(
                "  {}",
                format!(
                    "... +{} smaller item(s) (< {}, totaling {} reclaimable; pass `--min-size 0` to list all)",
                    hidden_count,
                    format_bytes(min_display_size),
                    format_bytes(hidden_bytes)
                )
                .if_supports_color(Stream::Stdout, |t| t.dimmed())
            );
        }
        println!();
    }

    let cleanable_count = report
        .candidates
        .iter()
        .filter(|c| c.is_cleanable())
        .count();
    let protected_count = report.candidates.len().saturating_sub(cleanable_count);

    println!(
        "{}",
        "Summary".if_supports_color(Stream::Stdout, |t| t.bold())
    );
    println!(
        "  Cleanable items:      {} ({} protected/skipped)",
        cleanable_count, protected_count
    );
    println!(
        "  Apparent size:        {} ({} files)",
        format_bytes(report.combined_cleanable.apparent_bytes),
        format_count(report.combined_cleanable.file_count)
    );
    println!(
        "  Reclaimable together: {}",
        format_bytes(report.combined_cleanable.reclaimable_bytes)
            .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green()))
    );
    if report.clone_synergy_bytes > 0 {
        println!(
            "  Clone synergy bonus:  {} (extra space freed when deleting APFS clone siblings together)",
            format!("+{}", format_bytes(report.clone_synergy_bytes))
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan()))
        );
    }
    if report.combined_cleanable.shared_bytes > 0 {
        println!(
            "  Shared with outside:  {} (remains referenced by clones/hardlinks elsewhere)",
            format_bytes(report.combined_cleanable.shared_bytes)
                .if_supports_color(Stream::Stdout, |t| t.yellow())
        );
    }
    println!();
    println!(
        "Run {} for interactive selection, or {} to clean directly.",
        "taroclean clean".if_supports_color(Stream::Stdout, |t| t.cyan()),
        "taroclean clean --apply".if_supports_color(Stream::Stdout, |t| t.cyan())
    );
}

#[derive(Debug, Serialize)]
struct CleanOutcome {
    dry_run: bool,
    trash: bool,
    selected_count: usize,
    succeeded_count: usize,
    failed: Vec<CleanFailure>,
    estimated_reclaimable_bytes: u64,
    clone_synergy_bytes: u64,
    disk_available_before: Option<u64>,
    disk_available_after: Option<u64>,
    disk_freed_delta: Option<i128>,
}

#[derive(Debug, Serialize)]
struct CleanFailure {
    label: String,
    error: String,
}

pub fn cmd_clean(cfg: &Config, args: CleanArgs) -> Result<()> {
    let min_age_str = args.min_age.as_deref().unwrap_or(&cfg.min_age);
    let min_age = parse_duration_spec(min_age_str)?;
    let categories = resolve_categories(&args.category, args.all);
    let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let show_progress = !args.json && std::io::stderr().is_terminal();

    let report = run_scan(
        cfg,
        &ScanOptions {
            categories,
            min_age,
            force: args.force,
            extra_roots: args.root,
            show_progress,
        },
    );

    let cleanable: Vec<&Candidate> = report
        .candidates
        .iter()
        .filter(|c| c.is_cleanable())
        .collect();

    if cleanable.is_empty() {
        if args.json {
            let out = CleanOutcome {
                dry_run: args.dry_run || !args.apply,
                trash: args.trash,
                selected_count: 0,
                succeeded_count: 0,
                failed: Vec::new(),
                estimated_reclaimable_bytes: 0,
                clone_synergy_bytes: 0,
                disk_available_before: None,
                disk_available_after: None,
                disk_freed_delta: None,
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            println!(
                "Nothing eligible to clean (pass `--force` or `--min-age 0` if items are protected by age)."
            );
        }
        return Ok(());
    }

    let interactive_mode =
        args.interactive || (!args.apply && !args.dry_run && is_tty && !args.json);

    let selected: Vec<&Candidate> = if interactive_mode {
        if !is_tty {
            bail!("--interactive requires an interactive terminal (TTY)");
        }
        let labels: Vec<String> = cleanable
            .iter()
            .map(|c| {
                let sz = if c.path.is_some() {
                    format!("{:>10}", format_bytes(c.stats.reclaimable_bytes))
                } else {
                    format!("{:>10}", "action")
                };
                format!("[{}] {}  {}", c.category.label(), sz, c.label)
            })
            .collect();
        let defaults: Vec<bool> = cleanable.iter().map(|c| !c.category.is_opt_in()).collect();

        let chosen_indices = MultiSelect::new()
            .with_prompt("Select items to clean (Space to toggle, Enter to continue)")
            .items(&labels)
            .defaults(&defaults)
            .interact()?;

        if chosen_indices.is_empty() {
            println!("No items selected. Aborted.");
            return Ok(());
        }
        chosen_indices.into_iter().map(|i| cleanable[i]).collect()
    } else {
        cleanable
    };

    let (combined, _, synergy) = combine_candidates(selected.iter().copied());

    // Dry-run if explicitly requested, OR non-interactive without `--apply`.
    let effective_dry_run = args.dry_run || (!args.apply && !interactive_mode);
    if effective_dry_run {
        if args.json {
            let out = CleanOutcome {
                dry_run: true,
                trash: args.trash,
                selected_count: selected.len(),
                succeeded_count: 0,
                failed: Vec::new(),
                estimated_reclaimable_bytes: combined.reclaimable_bytes,
                clone_synergy_bytes: synergy,
                disk_available_before: volume_space(&crate::config::home_dir())
                    .map(|v| v.available_bytes),
                disk_available_after: None,
                disk_freed_delta: None,
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            println!(
                "{} Would {} {} item(s), freeing ~{} (apparent {}{}):",
                "[dry-run]"
                    .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().yellow())),
                if args.trash { "trash" } else { "delete" },
                selected.len(),
                format_bytes(combined.reclaimable_bytes)
                    .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green())),
                format_bytes(combined.apparent_bytes),
                if synergy > 0 {
                    format!(", +{} clone synergy", format_bytes(synergy))
                } else {
                    String::new()
                }
            );
            for item in &selected {
                println!(
                    "  [{:<9}] {:>10}  {}",
                    item.category.label(),
                    if item.path.is_some() {
                        format_bytes(item.stats.reclaimable_bytes)
                    } else {
                        "action".to_string()
                    },
                    item.label
                );
            }
            println!("\nPass `--apply` (or `--apply --yes` in scripts) to execute.");
        }
        return Ok(());
    }

    // Confirm before actual deletion unless `--yes` was passed.
    if !args.yes {
        if !is_tty {
            bail!("refusing non-interactive deletion without --yes");
        }
        let verb = if args.trash {
            "move to Trash"
        } else {
            "permanently delete"
        };
        println!(
            "\nReady to {} {} item(s): estimated {} reclaimed{}.",
            verb,
            selected.len(),
            format_bytes(combined.reclaimable_bytes)
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green())),
            if synergy > 0 {
                format!(" (including +{} APFS clone synergy)", format_bytes(synergy))
            } else {
                String::new()
            }
        );
        let confirmed = Confirm::new()
            .with_prompt(format!("Proceed to {verb}?"))
            .default(false)
            .interact()?;
        if !confirmed {
            println!("Aborted.");
            return Ok(());
        }
    }

    let home = crate::config::home_dir();
    let before = volume_space(&home).map(|v| v.available_bytes);

    let pb = if show_progress {
        let bar = ProgressBar::new(selected.len() as u64);
        bar.set_style(
            ProgressStyle::with_template(
                "{spinner:.green} Cleaning [{bar:28.green/dim}] {pos}/{len} {wide_msg}",
            )
            .unwrap()
            .progress_chars("=> "),
        );
        Some(bar)
    } else {
        None
    };

    let mut succeeded = 0usize;
    let mut failed: Vec<CleanFailure> = Vec::new();

    for item in &selected {
        if let Some(bar) = &pb {
            bar.set_message(item.label.clone());
        }
        let res = execute_action(&item.action, args.trash);
        match res {
            Ok(()) => succeeded += 1,
            Err(err) => failed.push(CleanFailure {
                label: item.label.clone(),
                error: err.to_string(),
            }),
        }
        if let Some(bar) = &pb {
            bar.inc(1);
        }
    }

    if let Some(bar) = pb {
        bar.finish_and_clear();
    }

    let after = volume_space(&home).map(|v| v.available_bytes);
    let delta = match (before, after) {
        (Some(b), Some(a)) => Some(a as i128 - b as i128),
        _ => None,
    };

    let outcome = CleanOutcome {
        dry_run: false,
        trash: args.trash,
        selected_count: selected.len(),
        succeeded_count: succeeded,
        failed,
        estimated_reclaimable_bytes: combined.reclaimable_bytes,
        clone_synergy_bytes: synergy,
        disk_available_before: before,
        disk_available_after: after,
        disk_freed_delta: delta,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&outcome)?);
        return Ok(());
    }

    println!(
        "{} Cleaned {}/{} item(s).",
        "Done:".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green())),
        outcome.succeeded_count,
        outcome.selected_count
    );
    println!(
        "  Estimated reclaimed: {}",
        format_bytes(outcome.estimated_reclaimable_bytes)
    );
    if let (Some(b), Some(a), Some(d)) = (
        outcome.disk_available_before,
        outcome.disk_available_after,
        outcome.disk_freed_delta,
    ) {
        println!(
            "  Volume available:    {} -> {} ({})",
            format_bytes(b),
            format_bytes(a),
            format_bytes_signed(d)
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green()))
        );
    }
    if !outcome.failed.is_empty() {
        println!(
            "\n{} {} item(s) failed:",
            "Errors:".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().red())),
            outcome.failed.len()
        );
        for f in &outcome.failed {
            println!("  - {}: {}", f.label, f.error);
        }
    }
    Ok(())
}

fn execute_action(action: &ActionKind, use_trash: bool) -> Result<()> {
    match action {
        ActionKind::RemovePath { path } => remove_path(path, use_trash),
        ActionKind::RemoveLocalSnapshot { timestamp, .. } => delete_local_snapshot(timestamp),
        ActionKind::PruneUnavailableSimulators { .. } => {
            let out = Command::new("/usr/bin/xcrun")
                .args(["simctl", "delete", "unavailable"])
                .output()
                .context("failed to run `xcrun simctl delete unavailable`")?;
            if !out.status.success() {
                bail!(
                    "xcrun simctl delete unavailable failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(())
        }
    }
}

#[derive(Debug, Serialize)]
struct FreedOutput {
    per_path: Vec<FreedPathEntry>,
    combined: SpaceStats,
    sum_individual_reclaimable: u64,
    clone_synergy_bytes: u64,
}

#[derive(Debug, Serialize)]
struct FreedPathEntry {
    path: PathBuf,
    stats: SpaceStats,
}

pub fn cmd_freed(args: FreedArgs) -> Result<()> {
    let expanded: Vec<PathBuf> = args
        .paths
        .iter()
        .map(|p| crate::config::expand_tilde(p))
        .collect();
    for p in &expanded {
        if !p.exists() {
            bail!("path does not exist: {}", p.display());
        }
    }

    let (per_path_raw, combined) = scan_paths_combined(&expanded);
    let sum_individual: u64 = per_path_raw.iter().map(|(_, s)| s.reclaimable_bytes).sum();
    let synergy = combined.reclaimable_bytes.saturating_sub(sum_individual);

    if args.json {
        let out = FreedOutput {
            per_path: per_path_raw
                .into_iter()
                .map(|(path, stats)| FreedPathEntry { path, stats })
                .collect(),
            combined,
            sum_individual_reclaimable: sum_individual,
            clone_synergy_bytes: synergy,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if args.breakdown && per_path_raw.len() > 1 {
        for (p, s) in &per_path_raw {
            println!(
                "{:>10} apparent  {:>10} reclaimable  {:>10} shared  {:>9} files  {}",
                format_bytes(s.apparent_bytes),
                format_bytes(s.reclaimable_bytes).if_supports_color(Stream::Stdout, |t| t.green()),
                format_bytes(s.shared_bytes),
                format_count(s.file_count),
                shorten_home(p)
            );
        }
        println!("{}", "-".repeat(78));
    }

    let first_label = per_path_raw
        .first()
        .map(|(p, _)| shorten_home(p))
        .unwrap_or_default();
    let suffix = if per_path_raw.len() > 1 {
        format!(" (+{} more)", per_path_raw.len() - 1)
    } else {
        String::new()
    };

    println!(
        "{:>10} apparent  {:>10} reclaimable  {:>10} shared  {:>9} files  (errors: {})  {}{}",
        format_bytes(combined.apparent_bytes),
        format_bytes(combined.reclaimable_bytes)
            .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green())),
        format_bytes(combined.shared_bytes).if_supports_color(Stream::Stdout, |t| t.yellow()),
        format_count(combined.file_count),
        combined.read_errors,
        first_label,
        suffix
    );

    if synergy > 0 {
        println!(
            "  {} deleting these {} paths together frees {} more than deleting them separately!",
            "APFS clone synergy:"
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan())),
            per_path_raw.len(),
            format!("+{}", format_bytes(synergy))
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan()))
        );
    }

    Ok(())
}

pub fn cmd_snapshots(cfg: &Config, action: Option<SnapshotAction>) -> Result<()> {
    match action.unwrap_or(SnapshotAction::List { json: false }) {
        SnapshotAction::List { json } => {
            let snaps = list_local_snapshots();
            let items = crate::scanner::snapshots::discover_snapshot_items(cfg, &snaps);
            let backup_paths: Vec<(String, PathBuf, Option<String>)> = items
                .into_iter()
                .filter_map(|it| Some((it.label, it.path?, it.protection)))
                .collect();

            if json {
                #[derive(Serialize)]
                struct SnapListOut {
                    local_snapshots: Vec<crate::scanner::snapshots::LocalSnapshot>,
                    host_backups: Vec<(String, PathBuf, Option<String>)>,
                }
                let out = SnapListOut {
                    local_snapshots: snaps,
                    host_backups: backup_paths,
                };
                println!("{}", serde_json::to_string_pretty(&out)?);
                return Ok(());
            }

            println!(
                "{}",
                "macOS APFS / Time Machine local snapshots"
                    .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan()))
            );
            if snaps.is_empty() {
                println!("  (none)");
            } else {
                for s in &snaps {
                    println!("  {}  [{}] ({})", s.name, s.source, s.volume);
                }
            }

            println!(
                "\n{}",
                "TaroBird host SQLite backups"
                    .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan()))
            );
            if backup_paths.is_empty() {
                println!("  (none)");
            } else {
                for (label, p, prot) in &backup_paths {
                    let st = scan_path_parallel(p).finalize();
                    let status = prot
                        .as_deref()
                        .map(|r| format!(" [{r}]"))
                        .unwrap_or_default();
                    println!(
                        "  {:>10}  {}{}",
                        format_bytes(st.reclaimable_bytes),
                        label,
                        status.if_supports_color(Stream::Stdout, |t| t.yellow())
                    );
                }
            }
            Ok(())
        }
        SnapshotAction::Delete {
            timestamps,
            all,
            apply,
        } => {
            let targets: Vec<String> = if all {
                list_local_snapshots()
                    .into_iter()
                    .filter(|s| s.source == "tmutil")
                    .map(|s| s.timestamp)
                    .collect()
            } else {
                timestamps
            };
            if targets.is_empty() {
                println!("No local Time Machine snapshots matched.");
                return Ok(());
            }
            if !apply {
                println!(
                    "[dry-run] Would delete {} local snapshot(s):",
                    targets.len()
                );
                for ts in &targets {
                    println!("  tmutil deletelocalsnapshots {ts}");
                }
                println!("\nPass `--apply` to delete them.");
                return Ok(());
            }
            for ts in &targets {
                delete_local_snapshot(ts)?;
                println!("Deleted local snapshot: {ts}");
            }
            Ok(())
        }
        SnapshotAction::Thin {
            size,
            urgency,
            apply,
        } => {
            let bytes = parse_size_spec(&size)?;
            if !apply {
                println!(
                    "[dry-run] Would run: tmutil thinlocalsnapshots / {} {} (target: {})",
                    bytes,
                    urgency.clamp(1, 4),
                    format_bytes(bytes)
                );
                println!("Pass `--apply` to execute.");
                return Ok(());
            }
            let out = thin_local_snapshots(bytes, urgency)?;
            if !out.is_empty() {
                println!("{out}");
            } else {
                println!(
                    "Requested APFS snapshot thinning for {}.",
                    format_bytes(bytes)
                );
            }
            Ok(())
        }
    }
}

#[derive(Debug, Serialize)]
struct TopEntry {
    path: PathBuf,
    stats: SpaceStats,
}

pub fn cmd_top(args: TopArgs) -> Result<()> {
    let root = match args.path {
        Some(p) => crate::config::expand_tilde(&p),
        None => std::env::current_dir()?,
    };
    if !root.is_dir() {
        bail!("not a directory: {}", root.display());
    }

    let mut children: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&root)?.flatten() {
        let p = entry.path();
        if !p.is_symlink() {
            children.push(p);
        }
    }

    let mut rows: Vec<TopEntry> = children
        .into_par_iter()
        .map(|p| {
            let stats = scan_path_parallel(&p).finalize();
            TopEntry { path: p, stats }
        })
        .collect();

    rows.sort_by(|a, b| {
        b.stats
            .reclaimable_bytes
            .cmp(&a.stats.reclaimable_bytes)
            .then_with(|| b.stats.apparent_bytes.cmp(&a.stats.apparent_bytes))
    });
    rows.truncate(args.limit);

    if args.json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    println!(
        "{} {}",
        "Top disk consumers under"
            .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan())),
        shorten_home(&root).if_supports_color(Stream::Stdout, |t| t.bold())
    );
    println!(
        "{:>11}  {:>11}  {:>11}  {:>9}  PATH",
        "RECLAIMABLE", "APPARENT", "SHARED", "FILES"
    );
    for row in &rows {
        println!(
            "{:>11}  {:>11}  {:>11}  {:>9}  {}",
            format_bytes(row.stats.reclaimable_bytes)
                .if_supports_color(Stream::Stdout, |t| t.green()),
            format_bytes(row.stats.apparent_bytes),
            format_bytes(row.stats.shared_bytes),
            format_count(row.stats.file_count),
            shorten_home(&row.path)
        );
    }
    Ok(())
}

pub fn cmd_config(cfg: &Config, action: Option<ConfigAction>) -> Result<()> {
    match action.unwrap_or(ConfigAction::Show) {
        ConfigAction::Path => {
            println!("{}", Config::config_path().display());
            Ok(())
        }
        ConfigAction::Show => {
            let path = Config::config_path();
            println!(
                "# Config file: {} ({})",
                path.display(),
                if path.is_file() {
                    "loaded"
                } else {
                    "using defaults"
                }
            );
            println!("{}", toml::to_string_pretty(cfg)?);
            Ok(())
        }
        ConfigAction::Init { force } => {
            let path = Config::write_default(force)?;
            println!("Wrote default config to {}", path.display());
            Ok(())
        }
    }
}
