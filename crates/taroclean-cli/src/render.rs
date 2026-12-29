use crate::cli::{CleanArgs, ConfigAction, FreedArgs, ScanArgs, SnapshotAction, TopArgs, UiArgs};
use anyhow::{Context, Result, bail};
use indicatif::{ProgressBar, ProgressStyle};
use owo_colors::{OwoColorize, Stream, Style};
use rayon::prelude::*;
use serde::Serialize;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use taroclean_core::apfs::{SpaceStats, scan_path_parallel, scan_paths_combined, volume_space};
use taroclean_core::cleaner::{CleanProgressEvent, execute_clean_batch};
use taroclean_core::config::{Config, expand_tilde, home_dir};
use taroclean_core::format::{
    format_age, format_bytes, format_bytes_signed, format_count, parse_duration_spec,
    parse_size_spec, shorten_home,
};
use taroclean_core::scanner::snapshots::{
    delete_local_snapshot, list_local_snapshots, thin_local_snapshots,
};
use taroclean_core::scanner::{
    Candidate, Category, ScanOptions, ScanReport, combine_candidates, run_scan_with_progress,
};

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

pub fn cmd_gui() -> Result<()> {
    let app_bundle = home_dir().join("Applications/TaroClean.app");
    if cfg!(target_os = "macos") && app_bundle.is_dir() {
        Command::new("/usr/bin/open")
            .arg(&app_bundle)
            .spawn()
            .with_context(|| format!("failed to open {}", app_bundle.display()))?;
        return Ok(());
    }
    Command::new("taroclean-app")
        .spawn()
        .context("failed to launch `taroclean-app` (build & install crates/taroclean-app first)")?;
    Ok(())
}

pub fn cmd_ui(cfg: &Config, args: UiArgs) -> Result<()> {
    if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        bail!(
            "interactive TUI requires a terminal (use `taroclean scan` or `taroclean clean --apply` in non-interactive shells)"
        );
    }
    let min_age_str = args.min_age.as_deref().unwrap_or(&cfg.min_age);
    let min_age = parse_duration_spec(min_age_str)?;
    let min_size_str = args.min_size.as_deref().unwrap_or(&cfg.min_size);
    let min_size_bytes = parse_size_spec(min_size_str)?;
    let categories = resolve_categories(&args.category, args.all);
    let opts = ScanOptions {
        categories,
        min_age,
        min_size_bytes,
        include_heavy_caches: args.all,
        include_insights: false,
        ignore_age: args.force,
        extra_roots: args.root,
        show_progress: false,
    };
    crate::tui::run_tui(cfg.clone(), opts, args.trash)
}

pub fn cmd_scan(cfg: &Config, args: ScanArgs) -> Result<()> {
    let min_age_str = args.min_age.as_deref().unwrap_or(&cfg.min_age);
    let min_age = parse_duration_spec(min_age_str)?;
    let min_size_str = args.min_size.as_deref().unwrap_or(&cfg.min_size);
    let min_size_bytes = parse_size_spec(min_size_str)?;
    let categories = resolve_categories(&args.category, args.all);
    let show_progress = !args.json && io::stderr().is_terminal();

    let pb = if show_progress {
        let bar = ProgressBar::new_spinner();
        bar.set_style(
            ProgressStyle::with_template(
                "{spinner:.cyan} Scanning [{bar:28.cyan/dim}] {pos}/{len} {wide_msg}",
            )
            .unwrap()
            .progress_chars("=> "),
        );
        Some(bar)
    } else {
        None
    };

    let report = run_scan_with_progress(
        cfg,
        &ScanOptions {
            categories,
            min_age,
            min_size_bytes,
            include_heavy_caches: args.all,
            include_insights: args.insights,
            ignore_age: args.force,
            extra_roots: args.root,
            show_progress,
        },
        |p| {
            if let Some(bar) = &pb {
                bar.set_length(p.total as u64);
                bar.set_position(p.done as u64);
                bar.set_message(p.current_label);
            }
        },
    );

    if let Some(bar) = pb {
        bar.finish_and_clear();
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    print_scan_report(&report);
    Ok(())
}

fn render_bar(ratio: f64, width: usize) -> String {
    let filled = ((ratio.clamp(0.0, 1.0) * width as f64).round() as usize).min(width);
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

pub fn print_scan_report(report: &ScanReport) {
    let home = home_dir();
    let rule = "─".repeat(78);
    let box_inner_w = 78usize;

    let title_plain = format!(
        " taroclean v{} · APFS Clone-Aware Disk Audit (read-only)",
        env!("CARGO_PKG_VERSION")
    );
    let title_pad = " ".repeat(box_inner_w.saturating_sub(title_plain.chars().count()));
    println!(
        "{}",
        format!("╭{}╮", "─".repeat(box_inner_w)).if_supports_color(Stream::Stdout, |t| t.dimmed())
    );
    println!(
        "{} {} {} {}{}{}",
        "│".if_supports_color(Stream::Stdout, |t| t.dimmed()),
        "taroclean".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan())),
        format!("v{}", env!("CARGO_PKG_VERSION")).if_supports_color(Stream::Stdout, |t| t.dimmed()),
        "· APFS Clone-Aware Disk Audit (read-only)"
            .if_supports_color(Stream::Stdout, |t| t.dimmed()),
        title_pad,
        "│".if_supports_color(Stream::Stdout, |t| t.dimmed()),
    );

    if let Some(vs) = volume_space(&home) {
        let ratio = if vs.total_bytes > 0 {
            vs.used_bytes as f64 / vs.total_bytes as f64
        } else {
            0.0
        };
        let bar = render_bar(ratio, 22);
        let free_s = format_bytes(vs.available_bytes);
        let total_s = format_bytes(vs.total_bytes);
        let disk_plain = format!(
            " Disk [{bar}] {:>5.1}% used · {free_s} free / {total_s} total",
            ratio * 100.0
        );
        let disk_pad = " ".repeat(box_inner_w.saturating_sub(disk_plain.chars().count()));
        println!(
            "{} Disk [{}] {:>5.1}% used · {} free / {} total{}{}",
            "│".if_supports_color(Stream::Stdout, |t| t.dimmed()),
            bar.if_supports_color(Stream::Stdout, |t| t.cyan()),
            ratio * 100.0,
            free_s.if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green())),
            total_s,
            disk_pad,
            "│".if_supports_color(Stream::Stdout, |t| t.dimmed()),
        );
    }

    println!(
        "{}",
        format!("╰{}╯", "─".repeat(box_inner_w)).if_supports_color(Stream::Stdout, |t| t.dimmed())
    );

    if !report.active_builders.is_empty() {
        println!(
            "{} Active build/emulator processes detected (protected automatically): {}",
            "▲ Warning:"
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().yellow())),
            report.active_builders.join(", ")
        );
    }

    if !report.local_snapshots.is_empty() {
        println!(
            "{} {} APFS local snapshot(s) present — deleted files may remain pinned until snapshots are pruned (`taroclean snapshots`).",
            "● Note:".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().yellow())),
            report.local_snapshots.len()
        );
    }

    println!();

    if report.candidates.is_empty() && report.insights.is_empty() {
        println!(
            "{}",
            "✓ No matching large cache, build, simulator, or snapshot items found."
                .if_supports_color(Stream::Stdout, |t| t.green())
        );
        return;
    }

    if !report.candidates.is_empty() {
        println!(
            "  {:<11} {:>7} {:>7} {:>12} {:>12} {:>12}",
            "CATEGORY".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan())),
            "CLEAN".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan())),
            "LOCKED".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan())),
            "RECLAIMABLE"
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan())),
            "APPARENT".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan())),
            "SYNERGY".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan())),
        );
        println!(
            "  {}",
            "─"
                .repeat(66)
                .if_supports_color(Stream::Stdout, |t| t.dimmed())
        );

        for &cat in Category::ALL {
            let items: Vec<&Candidate> = report
                .candidates
                .iter()
                .filter(|c| c.category == cat)
                .collect();
            if items.is_empty() {
                continue;
            }
            let cleanable: Vec<&Candidate> =
                items.iter().copied().filter(|c| c.is_cleanable()).collect();
            let locked = items.len().saturating_sub(cleanable.len());
            let (comb, _, syn) = combine_candidates(cleanable.iter().copied());
            let syn_str = if syn > 0 {
                format!("+{}", format_bytes(syn))
            } else {
                "-".to_string()
            };
            println!(
                "  {:<11} {:>7} {:>7} {:>12} {:>12} {:>12}",
                cat.label(),
                cleanable.len(),
                locked,
                format_bytes(comb.reclaimable_bytes)
                    .if_supports_color(Stream::Stdout, |t| t.green()),
                format_bytes(comb.apparent_bytes),
                syn_str.if_supports_color(Stream::Stdout, |t| t.cyan()),
            );
        }
        println!();
    }

    if !report.clone_families.is_empty() {
        println!(
            "{}",
            "APFS Clone Families (delete together to unlock shared extents):"
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().cyan()))
        );
        for fam in &report.clone_families {
            println!(
                "  {:>10}  {} (apparent {}, +{} clone synergy)",
                format_bytes(fam.combined_stats.reclaimable_bytes)
                    .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green())),
                fam.title,
                format_bytes(fam.combined_stats.apparent_bytes),
                format_bytes(fam.synergy_bytes).if_supports_color(Stream::Stdout, |t| t.cyan()),
            );
        }
        println!();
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

        for item in &items {
            let is_non_path = item.path.is_none();
            let size_col = if is_non_path {
                format!("{:>10}", "action")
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
                Some(reason) if item.hard_protected => format!(
                    " {}",
                    format!("[LOCKED: {reason}]").if_supports_color(Stream::Stdout, |t| t.red())
                ),
                Some(reason) => format!(
                    " {}",
                    format!("[guarded: {reason}]")
                        .if_supports_color(Stream::Stdout, |t| t.yellow())
                ),
                None => match &item.note {
                    Some(n) => format!(
                        " {}",
                        format!("({n})").if_supports_color(Stream::Stdout, |t| t.cyan())
                    ),
                    None => String::new(),
                },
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
        println!();
    }

    if !report.insights.is_empty() {
        println!(
            "{}",
            "[insights] Read-Only Large Storage (never deleted by taroclean)"
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().magenta()))
        );
        for ins in &report.insights {
            println!(
                "  {:>10}  {} ({}) — {}",
                format_bytes(ins.stats.apparent_bytes),
                ins.title,
                shorten_home(&ins.path),
                ins.subtitle
                    .if_supports_color(Stream::Stdout, |t| t.dimmed()),
            );
        }
        println!();
    }

    let cleanable_count = report
        .candidates
        .iter()
        .filter(|c| c.is_cleanable())
        .count();
    let hard_locked_count = report
        .candidates
        .iter()
        .filter(|c| c.hard_protected)
        .count();
    let soft_locked_count = report
        .candidates
        .len()
        .saturating_sub(cleanable_count + hard_locked_count);

    println!("{}", rule.if_supports_color(Stream::Stdout, |t| t.dimmed()));
    println!(
        "{}",
        "Summary".if_supports_color(Stream::Stdout, |t| t.bold())
    );
    println!(
        "  Items:                {} cleanable · {} hard-locked · {} guarded",
        cleanable_count, hard_locked_count, soft_locked_count
    );
    if report.skipped_small_count > 0 {
        println!(
            "  Small items omitted:  {} item(s) < {} ({} reclaimable; pass `--min-size 0` to include)",
            report.skipped_small_count,
            format_bytes(report.min_size_bytes),
            format_bytes(report.skipped_small_bytes)
        );
    }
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
            "  APFS clone synergy:   {} (extra space freed when deleting clone siblings together)",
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
        "Run {} for the desktop GUI, {} for terminal TUI, or {} to clean directly.",
        "taroclean gui".if_supports_color(Stream::Stdout, |t| t.cyan()),
        "taroclean".if_supports_color(Stream::Stdout, |t| t.cyan()),
        "taroclean clean -c builds --apply".if_supports_color(Stream::Stdout, |t| t.cyan())
    );
}

#[derive(Debug, Serialize)]
struct CleanOutcome {
    dry_run: bool,
    trash: bool,
    selected_count: usize,
    succeeded_count: usize,
    skipped_count: usize,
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

fn prompt_confirm(prompt: &str) -> Result<bool> {
    print!("{prompt} [y/N]: ");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let trimmed = input.trim().to_ascii_lowercase();
    Ok(trimmed == "y" || trimmed == "yes")
}

pub fn cmd_clean(cfg: &Config, args: CleanArgs) -> Result<()> {
    let min_age_str = args.min_age.as_deref().unwrap_or(&cfg.min_age);
    let min_age = parse_duration_spec(min_age_str)?;
    let min_size_str = args.min_size.as_deref().unwrap_or(&cfg.min_size);
    let min_size_bytes = parse_size_spec(min_size_str)?;
    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();

    let launch_tui = args.interactive || (!args.apply && !args.dry_run && is_tty && !args.json);
    if launch_tui {
        if !is_tty {
            bail!("--interactive requires an interactive terminal (TTY)");
        }
        let categories = resolve_categories(&args.category, args.all);
        let opts = ScanOptions {
            categories,
            min_age,
            min_size_bytes,
            include_heavy_caches: args.all,
            include_insights: false,
            ignore_age: args.force,
            extra_roots: args.root,
            show_progress: false,
        };
        return crate::tui::run_tui(cfg.clone(), opts, args.trash);
    }

    if args.apply && args.category.is_empty() && !args.all {
        bail!(
            "refusing `clean --apply` without explicit scope: specify `-c updates,builds,...` or `--all`, or run `taroclean gui` / `taroclean` to choose items interactively"
        );
    }

    let categories = resolve_categories(&args.category, args.all);
    let show_progress = !args.json && io::stderr().is_terminal();

    let report = run_scan_with_progress(
        cfg,
        &ScanOptions {
            categories: categories.clone(),
            min_age,
            min_size_bytes,
            include_heavy_caches: args.all,
            include_insights: false,
            ignore_age: args.force,
            extra_roots: args.root,
            show_progress,
        },
        |_| {},
    );

    // Respect `default_selected` unless `--include-opt-in` OR the user explicitly requested that opt-in category via `-c`!
    let explicit_cats: std::collections::HashSet<Category> =
        args.category.iter().copied().collect();
    let selected: Vec<Candidate> = report
        .candidates
        .into_iter()
        .filter(|c| {
            c.is_cleanable()
                && (c.default_selected
                    || args.include_opt_in
                    || explicit_cats.contains(&c.category))
        })
        .collect();

    if selected.is_empty() {
        if args.json {
            let out = CleanOutcome {
                dry_run: args.dry_run || !args.apply,
                trash: args.trash,
                selected_count: 0,
                succeeded_count: 0,
                skipped_count: 0,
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
                "Nothing eligible to clean (pass `--min-age 0` or `--include-opt-in` if items are guarded/opt-in)."
            );
        }
        return Ok(());
    }

    let (combined, _, synergy) = combine_candidates(selected.iter());

    let effective_dry_run = args.dry_run || !args.apply;
    if effective_dry_run {
        if args.json {
            let out = CleanOutcome {
                dry_run: true,
                trash: args.trash,
                selected_count: selected.len(),
                succeeded_count: 0,
                skipped_count: 0,
                failed: Vec::new(),
                estimated_reclaimable_bytes: combined.reclaimable_bytes,
                clone_synergy_bytes: synergy,
                disk_available_before: volume_space(&home_dir()).map(|v| v.available_bytes),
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
                    "  [{:<10}] {:>10}  {}",
                    item.category.label(),
                    if item.path.is_some() {
                        format_bytes(item.stats.reclaimable_bytes)
                    } else {
                        "action".to_string()
                    },
                    item.label
                );
            }
            if args.trash {
                println!(
                    "\nNote: Moving to Trash does not reclaim disk space until Trash is emptied."
                );
            }
            println!("Pass `--apply` (or `--apply --yes` in scripts) to execute.");
        }
        return Ok(());
    }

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
            "Ready to {} {} item(s): estimated {} reclaimed{}:",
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
        for item in &selected {
            println!(
                "  [{:<10}] {:>10}  {}",
                item.category.label(),
                if item.path.is_some() {
                    format_bytes(item.stats.reclaimable_bytes)
                } else {
                    "action".to_string()
                },
                item.label
            );
        }
        if args.trash {
            println!("Note: Moving to Trash frees disk space only after you empty Trash.");
        }
        println!();
        if !prompt_confirm(&format!("Proceed to {verb}?"))? {
            println!("Aborted.");
            return Ok(());
        }
    }

    let home = home_dir();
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

    let summary = if let Some(bar) = &pb {
        let (tx, rx) = std::sync::mpsc::channel();
        let bar_clone = bar.clone();
        let observer = std::thread::spawn(move || {
            while let Ok(ev) = rx.recv() {
                match ev {
                    CleanProgressEvent::Starting { label } => bar_clone.set_message(label),
                    CleanProgressEvent::ItemDone { .. } => bar_clone.inc(1),
                    CleanProgressEvent::Finished { .. } => break,
                }
            }
        });
        let res = execute_clean_batch(&selected, cfg, args.trash, args.force, min_age, Some(&tx))?;
        let _ = observer.join();
        bar.finish_and_clear();
        res
    } else {
        execute_clean_batch(&selected, cfg, args.trash, args.force, min_age, None)?
    };

    let after = volume_space(&home).map(|v| v.available_bytes);
    let delta = match (before, after) {
        (Some(b), Some(a)) => Some(a as i128 - b as i128),
        _ => None,
    };

    let outcome = CleanOutcome {
        dry_run: false,
        trash: args.trash,
        selected_count: selected.len(),
        succeeded_count: summary.succeeded,
        skipped_count: summary.skipped,
        failed: summary
            .failed
            .into_iter()
            .map(|(label, error)| CleanFailure { label, error })
            .collect(),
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
        "{} Cleaned {}/{} item(s){}.",
        "✓ Done:".if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green())),
        outcome.succeeded_count,
        outcome.selected_count,
        if outcome.skipped_count > 0 {
            format!(
                " ({} safely skipped by TOCTOU guard)",
                outcome.skipped_count
            )
        } else {
            String::new()
        }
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
            "\n{} {} item(s) skipped/failed:",
            "▲ Notices:"
                .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().yellow())),
            outcome.failed.len()
        );
        for f in &outcome.failed {
            println!("  - {}: {}", f.label, f.error);
        }
    }
    Ok(())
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
    let expanded: Vec<PathBuf> = args.paths.iter().map(|p| expand_tilde(p)).collect();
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
        println!(
            "{:>11}  {:>11}  {:>11}  {:>10}  PATH",
            "RECLAIMABLE", "APPARENT", "SHARED", "FILES"
        );
        println!(
            "{}",
            "─"
                .repeat(78)
                .if_supports_color(Stream::Stdout, |t| t.dimmed())
        );
        for (p, s) in &per_path_raw {
            println!(
                "{:>11}  {:>11}  {:>11}  {:>10}  {}",
                format_bytes(s.reclaimable_bytes).if_supports_color(Stream::Stdout, |t| t.green()),
                format_bytes(s.apparent_bytes),
                format_bytes(s.shared_bytes),
                format_count(s.file_count),
                shorten_home(p)
            );
        }
        println!(
            "{}",
            "─"
                .repeat(78)
                .if_supports_color(Stream::Stdout, |t| t.dimmed())
        );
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
        "{:>11} reclaimable  {:>11} apparent  {:>11} shared  {:>10} files  (errors: {})  {}{}",
        format_bytes(combined.reclaimable_bytes)
            .if_supports_color(Stream::Stdout, |t| t.style(Style::new().bold().green())),
        format_bytes(combined.apparent_bytes),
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
            let items = taroclean_core::scanner::snapshots::discover_snapshot_items(cfg, &snaps);
            let backup_paths: Vec<(String, PathBuf, Option<String>)> = items
                .into_iter()
                .filter_map(|it| Some((it.label, it.path?, it.hard_protection)))
                .collect();

            if json {
                #[derive(Serialize)]
                struct SnapListOut {
                    local_snapshots: Vec<taroclean_core::scanner::snapshots::LocalSnapshot>,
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
        Some(p) => expand_tilde(&p),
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
    println!(
        "{}",
        "─"
            .repeat(78)
            .if_supports_color(Stream::Stdout, |t| t.dimmed())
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
        ConfigAction::Exclude { path } => {
            let mut updated = cfg.clone();
            let cfg_path = updated.add_exclude(&path)?;
            println!(
                "Pinned {} to exclude_paths in {}",
                shorten_home(&expand_tilde(&path)),
                cfg_path.display()
            );
            Ok(())
        }
    }
}
