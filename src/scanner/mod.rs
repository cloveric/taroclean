pub mod builds;
pub mod caches;
pub mod snapshots;
pub mod tarobird;
pub mod xcode;

use crate::apfs::{SpaceAccumulator, SpaceStats, path_identity, scan_path_parallel};
use crate::config::Config;
use crate::safety::{
    ActivitySnapshot, find_owning_git_repo, has_owner_hold, has_pending_activation,
    is_active_linked_worktree, is_git_repo_dirty,
};
use clap::ValueEnum;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    /// TaroBird update sandboxes, release staging, and maintenance caches
    Updates,
    /// Rust target/, Swift .build/, Android Gradle build caches, custom Xcode DerivedData
    Builds,
    /// Xcode DerivedData, CoreSimulator caches, and unavailable simulators
    Xcode,
    /// macOS APFS/Time Machine local snapshots and old TaroBird SQLite backups
    Snapshots,
    /// Cargo, Gradle, npm, bun, pnpm, Playwright, and TaroBird app caches
    Caches,
    /// Stale node_modules directories (opt-in)
    Node,
    /// Stale *.noindex scratch sandboxes (opt-in, nested git-safe)
    Scratch,
}

impl Category {
    pub const ALL: &'static [Category] = &[
        Category::Updates,
        Category::Builds,
        Category::Xcode,
        Category::Snapshots,
        Category::Caches,
        Category::Node,
        Category::Scratch,
    ];

    pub const SAFE_DEFAULT: &'static [Category] = &[
        Category::Updates,
        Category::Builds,
        Category::Xcode,
        Category::Snapshots,
        Category::Caches,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::Updates => "updates",
            Category::Builds => "builds",
            Category::Xcode => "xcode",
            Category::Snapshots => "snapshots",
            Category::Caches => "caches",
            Category::Node => "node",
            Category::Scratch => "scratch",
        }
    }

    pub fn short_title(self) -> &'static str {
        match self {
            Category::Updates => "Updates",
            Category::Builds => "Builds",
            Category::Xcode => "Xcode",
            Category::Snapshots => "Snapshots",
            Category::Caches => "Caches",
            Category::Node => "Node",
            Category::Scratch => "Scratch",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Category::Updates => "TaroBird updates & release staging",
            Category::Builds => "Rust / Swift / Android / Xcode builds",
            Category::Xcode => "Xcode DerivedData & CoreSimulator",
            Category::Snapshots => "APFS local snapshots & SQLite backups",
            Category::Caches => "Toolchain & app caches",
            Category::Node => "node_modules directories",
            Category::Scratch => "Stale *.noindex scratch sandboxes",
        }
    }

    pub fn is_opt_in(self) -> bool {
        matches!(self, Category::Node | Category::Scratch)
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ActionKind {
    RemovePath { path: PathBuf },
    RemoveLocalSnapshot { timestamp: String, volume: String },
    PruneUnavailableSimulators { count: usize },
}

#[derive(Debug, Clone)]
pub struct DiscoveredItem {
    pub category: Category,
    pub label: String,
    pub action: ActionKind,
    pub path: Option<PathBuf>,
    /// Hard safety lock that cannot be bypassed by `--force` / `--min-age 0`.
    pub hard_protection: Option<String>,
    pub skip_min_age: bool,
    pub default_selected: bool,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub id: usize,
    pub category: Category,
    pub label: String,
    pub action: ActionKind,
    pub path: Option<PathBuf>,
    pub stats: SpaceStats,
    pub age_secs: Option<u64>,
    pub protected_reason: Option<String>,
    pub hard_protected: bool,
    pub default_selected: bool,
    pub note: Option<String>,
    #[serde(skip)]
    pub identity: Option<(u64, u64)>,
    #[serde(skip)]
    pub accumulator: SpaceAccumulator,
}

impl Candidate {
    pub fn is_cleanable(&self) -> bool {
        self.protected_reason.is_none()
    }
}

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub categories: Vec<Category>,
    pub min_age: Duration,
    /// Ignore tiny filesystem items smaller than this threshold (both apparent & reclaimable).
    pub min_size_bytes: u64,
    /// Include heavier opt-in caches (e.g. Playwright browsers, unpacked Cargo src).
    pub include_heavy_caches: bool,
    /// Bypass soft age / active-repo protection. Hard locks remain strictly enforced.
    pub ignore_age: bool,
    pub extra_roots: Vec<PathBuf>,
    pub show_progress: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanReport {
    pub candidates: Vec<Candidate>,
    pub combined_cleanable: SpaceStats,
    pub sum_individual_cleanable_reclaimable: u64,
    pub clone_synergy_bytes: u64,
    pub skipped_small_count: usize,
    pub skipped_small_bytes: u64,
    pub min_size_bytes: u64,
    pub local_snapshots: Vec<snapshots::LocalSnapshot>,
    pub active_builders: Vec<String>,
}

pub fn run_scan(cfg: &Config, opts: &ScanOptions) -> ScanReport {
    let activity = ActivitySnapshot::capture();
    let cats: HashSet<Category> = opts.categories.iter().copied().collect();

    let mut effective_cfg = cfg.clone();
    for root in &opts.extra_roots {
        let expanded = crate::config::expand_tilde(root);
        if expanded.is_dir() && !effective_cfg.dev_roots.contains(&expanded) {
            effective_cfg.dev_roots.push(expanded);
        }
    }

    let mut discovered: Vec<DiscoveredItem> = Vec::new();
    let local_snapshots = snapshots::list_local_snapshots();

    if cats.contains(&Category::Updates) {
        discovered.extend(tarobird::discover_updates_and_releases(&effective_cfg));
    }
    if cats.contains(&Category::Builds) || cats.contains(&Category::Node) {
        discovered.extend(builds::discover_builds(
            &effective_cfg,
            cats.contains(&Category::Builds),
            cats.contains(&Category::Node),
            &activity,
        ));
    }
    if cats.contains(&Category::Xcode) {
        discovered.extend(xcode::discover_xcode(&effective_cfg, &activity));
    }
    if cats.contains(&Category::Snapshots) {
        discovered.extend(snapshots::discover_snapshot_items(
            &effective_cfg,
            &local_snapshots,
        ));
    }
    if cats.contains(&Category::Caches) {
        discovered.extend(caches::discover_caches(
            &effective_cfg,
            &activity,
            opts.include_heavy_caches,
        ));
    }
    if cats.contains(&Category::Scratch) {
        discovered.extend(tarobird::discover_scratch(&effective_cfg));
    }

    let discovered = deduplicate_discovered(discovered, &effective_cfg);

    let pb = if opts.show_progress && !discovered.is_empty() {
        let bar = ProgressBar::new(discovered.len() as u64);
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

    let now = SystemTime::now();

    let mut candidates: Vec<Candidate> = discovered
        .into_par_iter()
        .map(|item| {
            if let Some(bar) = &pb {
                bar.set_message(item.label.clone());
            }
            let (acc, identity) = match &item.path {
                Some(p) => (scan_path_parallel(p), path_identity(p)),
                None => (SpaceAccumulator::new(), None),
            };
            let stats = acc.finalize();

            // Exact recursive age computed from the newest file/dir mtime across the ENTIRE tree!
            let age = acc
                .newest_mtime()
                .map(|t| now.duration_since(t).unwrap_or(Duration::ZERO));

            // Hard safety protections are NEVER bypassed by `--force` / `--min-age 0`.
            let mut hard_protected = item.hard_protection.is_some();
            let mut protected_reason = item.hard_protection;

            if protected_reason.is_none()
                && let Some(p) = &item.path
            {
                if has_owner_hold(p) {
                    protected_reason = Some("OWNER-HOLD.json".to_string());
                    hard_protected = true;
                } else if has_pending_activation(p) {
                    protected_reason = Some("activation not yet complete".to_string());
                    hard_protected = true;
                } else if let Some(usage) = activity.active_usage_reason(p) {
                    protected_reason = Some(usage);
                    hard_protected = true;
                }
            }

            // Soft protection 1: recent modification (< min_age), bypassable with `--force` / `--min-age 0`
            // or per-item unlock in TUI.
            if protected_reason.is_none()
                && !opts.ignore_age
                && !item.skip_min_age
                && !opts.min_age.is_zero()
                && let Some(a) = age
                && a < opts.min_age
            {
                protected_reason = Some(format!(
                    "modified {} ago (< {})",
                    crate::format::format_age(a),
                    crate::format::format_age(opts.min_age)
                ));
            }

            // Soft protection 2: build/node artifact belonging to an in-progress Git worktree or
            // dirty Git repo (uncommitted tracked edits). Protects active worktrees from losing
            // warm incremental caches unless explicitly unlocked (`u` in TUI or `--force`).
            if protected_reason.is_none()
                && !opts.ignore_age
                && matches!(item.category, Category::Builds | Category::Node)
                && let Some(p) = &item.path
                && let Some(repo) = find_owning_git_repo(p)
            {
                if is_git_repo_dirty(&repo) {
                    let kind = if is_active_linked_worktree(&repo) {
                        "in-progress worktree (uncommitted changes)"
                    } else {
                        "in-progress repo (uncommitted changes)"
                    };
                    protected_reason = Some(kind.to_string());
                } else if is_active_linked_worktree(&repo) {
                    protected_reason = Some("active linked git worktree".to_string());
                }
            }

            if let Some(bar) = &pb {
                bar.inc(1);
            }

            let cleanable = protected_reason.is_none();
            Candidate {
                id: 0,
                category: item.category,
                label: item.label,
                action: item.action,
                path: item.path,
                stats,
                age_secs: age.map(|d| d.as_secs()),
                protected_reason,
                hard_protected,
                default_selected: cleanable && item.default_selected,
                note: item.note,
                identity,
                accumulator: acc,
            }
        })
        .collect();

    if let Some(bar) = pb {
        bar.finish_and_clear();
    }

    // Filter out empty 0-byte directory hits, and skip tiny items below `min_size_bytes`
    // so the user only sees obvious high-impact chunks (non-path snapshot/simulator actions always kept).
    let mut skipped_small_count = 0usize;
    let mut skipped_small_bytes = 0u64;
    candidates.retain(|c| match &c.action {
        ActionKind::RemovePath { .. } => {
            if c.stats.apparent_bytes == 0 && c.stats.file_count == 0 {
                return false;
            }
            if opts.min_size_bytes > 0
                && c.stats.apparent_bytes < opts.min_size_bytes
                && c.stats.reclaimable_bytes < opts.min_size_bytes
            {
                skipped_small_count += 1;
                if c.is_cleanable() {
                    skipped_small_bytes =
                        skipped_small_bytes.saturating_add(c.stats.reclaimable_bytes);
                }
                return false;
            }
            true
        }
        _ => true,
    });

    // Sort by category order, then reclaimable desc, then apparent desc.
    candidates.sort_by(|a, b| {
        a.category
            .cmp(&b.category)
            .then_with(|| b.stats.reclaimable_bytes.cmp(&a.stats.reclaimable_bytes))
            .then_with(|| b.stats.apparent_bytes.cmp(&a.stats.apparent_bytes))
            .then_with(|| a.label.cmp(&b.label))
    });

    for (idx, c) in candidates.iter_mut().enumerate() {
        c.id = idx + 1;
    }

    let (combined_cleanable, sum_individual, synergy) =
        combine_candidates(candidates.iter().filter(|c| c.is_cleanable()));

    ScanReport {
        candidates,
        combined_cleanable,
        sum_individual_cleanable_reclaimable: sum_individual,
        clone_synergy_bytes: synergy,
        skipped_small_count,
        skipped_small_bytes,
        min_size_bytes: opts.min_size_bytes,
        local_snapshots,
        active_builders: activity.active_builders,
    }
}

/// Merge multiple candidates' `SpaceAccumulator`s to compute exact combined reclaimable space
/// and any extra "clone synergy" bytes unlocked by deleting clone siblings together.
pub fn combine_candidates<'a>(
    items: impl IntoIterator<Item = &'a Candidate>,
) -> (SpaceStats, u64, u64) {
    let mut merged = SpaceAccumulator::new();
    let mut sum_individual: u64 = 0;
    for item in items {
        if item.path.is_some() {
            merged.merge(&item.accumulator);
            sum_individual = sum_individual.saturating_add(item.stats.reclaimable_bytes);
        }
    }
    let combined = merged.finalize();
    let synergy = combined.reclaimable_bytes.saturating_sub(sum_individual);
    (combined, sum_individual, synergy)
}

fn deduplicate_discovered(items: Vec<DiscoveredItem>, cfg: &Config) -> Vec<DiscoveredItem> {
    let mut non_path = Vec::new();
    let mut path_items: Vec<(PathBuf, DiscoveredItem)> = Vec::new();

    for item in items {
        let Some(p) = &item.path else {
            non_path.push(item);
            continue;
        };
        if cfg.is_excluded(p) {
            continue;
        }
        let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        path_items.push((canon, item));
    }

    // Exact path deduplication: keep earlier / higher-priority category.
    path_items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.category.cmp(&b.1.category)));
    path_items.dedup_by(|a, b| a.0 == b.0);

    // If a Scratch ancestor contains specific non-Scratch build/node targets, drop the
    // broader Scratch ancestor so only the targeted inner build caches are offered.
    let non_scratch_paths: Vec<PathBuf> = path_items
        .iter()
        .filter(|(_, it)| it.category != Category::Scratch)
        .map(|(c, _)| c.clone())
        .collect();

    path_items.retain(|(canon, it)| {
        !(it.category == Category::Scratch
            && non_scratch_paths
                .iter()
                .any(|bp| bp != canon && bp.starts_with(canon)))
    });

    // Drop any child path whose ancestor is still present in path_items.
    path_items.sort_by_key(|(c, _)| c.components().count());
    let mut kept_canon: Vec<PathBuf> = Vec::new();
    let mut kept: Vec<DiscoveredItem> = Vec::new();
    for (canon, item) in path_items {
        if kept_canon
            .iter()
            .any(|anc| is_same_or_descendant(&canon, anc))
        {
            continue;
        }
        kept_canon.push(canon);
        kept.push(item);
    }

    kept.extend(non_path);
    kept
}

fn is_same_or_descendant(path: &Path, ancestor: &Path) -> bool {
    path == ancestor || path.starts_with(ancestor)
}
