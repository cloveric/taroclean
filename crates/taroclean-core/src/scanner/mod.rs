pub mod builds;
pub mod caches;
pub mod snapshots;
pub mod tarobird;
pub mod xcode;

use crate::apfs::{SpaceAccumulator, SpaceStats, TreeFacts, path_identity, scan_path_parallel};
use crate::config::{Config, home_dir};
use crate::format::shorten_home;
use crate::safety::{
    ActivitySnapshot, evaluate_tree_hard_locks, find_owning_git_repo, has_git_tracked_files,
    is_active_linked_worktree, is_git_repo_dirty,
};
use clap::ValueEnum;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    /// TaroBird update sandboxes, release staging, and maintenance caches
    Updates,
    /// Rust Cargo, Swift .build, Gradle output build, Xcode DerivedData, and Webpack .cache
    Builds,
    /// iOS CoreSimulator devices & Android AVD boot snapshots (listed individually, opt-in selection)
    Simulators,
    /// Xcode DerivedData, CoreSimulator caches, and DeviceSupport
    Xcode,
    /// Global toolchain & system download caches (npm, Gradle, SwiftPM, pip, clang, Cargo)
    Caches,
    /// macOS APFS/Time Machine local snapshots and rotating TaroBird SQLite auto-backups
    Snapshots,
    /// Stale node_modules directories (opt-in)
    Node,
    /// Stale *.noindex scratch sandboxes (opt-in, deep git + secret + artifact protected)
    Scratch,
}

impl Category {
    pub const ALL: &'static [Category] = &[
        Category::Updates,
        Category::Builds,
        Category::Simulators,
        Category::Xcode,
        Category::Caches,
        Category::Snapshots,
        Category::Node,
        Category::Scratch,
    ];

    /// High-confidence categories scanned by default (obvious large chunks only).
    pub const SAFE_DEFAULT: &'static [Category] = &[
        Category::Updates,
        Category::Builds,
        Category::Simulators,
        Category::Xcode,
        Category::Caches,
        Category::Snapshots,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::Updates => "updates",
            Category::Builds => "builds",
            Category::Simulators => "simulators",
            Category::Xcode => "xcode",
            Category::Caches => "caches",
            Category::Snapshots => "snapshots",
            Category::Node => "node",
            Category::Scratch => "scratch",
        }
    }

    pub fn short_title(self) -> &'static str {
        match self {
            Category::Updates => "Updates",
            Category::Builds => "Builds",
            Category::Simulators => "Simulators",
            Category::Xcode => "Xcode",
            Category::Caches => "Caches",
            Category::Snapshots => "Snapshots",
            Category::Node => "Node",
            Category::Scratch => "Scratch",
        }
    }

    pub fn zh_title(self) -> &'static str {
        match self {
            Category::Updates => "更新与发版",
            Category::Builds => "编译产物",
            Category::Simulators => "模拟器",
            Category::Xcode => "Xcode 缓存",
            Category::Caches => "下载缓存",
            Category::Snapshots => "本地快照",
            Category::Node => "依赖目录",
            Category::Scratch => "临时沙盒",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Category::Updates => "TaroBird updates & release staging",
            Category::Builds => "Rust / Swift / Gradle / Xcode / Webpack builds",
            Category::Simulators => "iOS CoreSimulator devices & Android AVD snapshots",
            Category::Xcode => "Xcode DerivedData & CoreSimulator caches",
            Category::Caches => "Global package & compiler caches",
            Category::Snapshots => "APFS local snapshots & SQLite auto-backups",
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
    RemoveSimulatorDevice { udid: String, name: String },
}

#[derive(Debug, Clone)]
pub struct DiscoveredItem {
    pub category: Category,
    pub label: String,
    pub consequence: String,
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
    pub consequence: String,
    pub action: ActionKind,
    pub path: Option<PathBuf>,
    pub stats: SpaceStats,
    pub age_secs: Option<u64>,
    pub protected_reason: Option<String>,
    pub hard_protected: bool,
    pub default_selected: bool,
    pub skip_min_age: bool,
    pub note: Option<String>,
    pub clone_family_id: Option<usize>,
    pub facts: TreeFacts,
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

/// Group of 2+ cleanable candidates that share APFS clones and unlock extra bytes when deleted together.
#[derive(Debug, Clone, Serialize)]
pub struct CloneFamily {
    pub id: usize,
    pub category: Category,
    pub title: String,
    pub member_ids: Vec<usize>,
    pub combined_stats: SpaceStats,
    pub synergy_bytes: u64,
}

/// Large storage locations displayed strictly read-only for awareness (NEVER deletable by taroclean).
#[derive(Debug, Clone, Serialize)]
pub struct ReadOnlyInsight {
    pub title: String,
    pub subtitle: String,
    pub path: PathBuf,
    pub stats: SpaceStats,
}

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub categories: Vec<Category>,
    pub min_age: Duration,
    /// Ignore tiny filesystem items smaller than this threshold (both apparent & reclaimable).
    pub min_size_bytes: u64,
    /// Include heavier opt-in caches (Playwright, unpacked Cargo src, cargo-xwin).
    pub include_heavy_caches: bool,
    /// Include read-only disk insights (host/attachments, ~/.claude/projects, etc.).
    pub include_insights: bool,
    /// Bypass soft guards (age / active repo); hard safety locks remain strictly enforced.
    pub ignore_age: bool,
    pub extra_roots: Vec<PathBuf>,
    pub show_progress: bool,
}

#[derive(Debug, Clone)]
pub struct ScanProgress {
    pub done: usize,
    pub total: usize,
    pub current_label: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanReport {
    pub candidates: Vec<Candidate>,
    pub clone_families: Vec<CloneFamily>,
    pub insights: Vec<ReadOnlyInsight>,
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
    run_scan_with_progress(cfg, opts, |_| {})
}

pub fn run_scan_with_progress<F>(cfg: &Config, opts: &ScanOptions, on_progress: F) -> ScanReport
where
    F: Fn(ScanProgress) + Send + Sync,
{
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
    if cats.contains(&Category::Xcode) || cats.contains(&Category::Simulators) {
        discovered.extend(xcode::discover_xcode_and_simulators(
            &effective_cfg,
            cats.contains(&Category::Xcode),
            cats.contains(&Category::Simulators),
            &activity,
        ));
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
    let total = discovered.len();
    let counter = AtomicUsize::new(0);
    let now = SystemTime::now();

    let mut candidates: Vec<Candidate> = discovered
        .into_par_iter()
        .map(|item| {
            let (acc, identity) = match &item.path {
                Some(p) => (scan_path_parallel(p), path_identity(p)),
                None => (SpaceAccumulator::new(), None),
            };
            let stats = acc.finalize();
            let facts = acc.facts().clone();

            // Exact recursive activity age = max(mtime, ctime) across the ENTIRE subtree!
            let age = acc
                .newest_activity()
                .map(|t| now.duration_since(t).unwrap_or(Duration::ZERO));

            let mut hard_protected = item.hard_protection.is_some();
            let mut protected_reason = item.hard_protection;

            if protected_reason.is_none()
                && let Some(p) = &item.path
            {
                // 1. Bidirectional exclude check (catches excluded child inside candidate!)
                if let Some(ex) = effective_cfg.matching_exclude(p) {
                    protected_reason = Some(format!("excluded: {}", shorten_home(&ex)));
                    hard_protected = true;
                }
            }

            if protected_reason.is_none()
                && let Some(p) = &item.path
            {
                // 2. Single-pass TreeFacts safety locks (mountpoints, HOLD, activation, secrets, release artifacts, deep git repos!)
                let (chk_art, chk_sec, chk_git) = match item.category {
                    Category::Builds => (true, true, true),
                    Category::Updates => (false, true, true),
                    Category::Scratch => (true, true, true),
                    Category::Node => (false, true, false),
                    _ => (false, false, false),
                };
                if let Some(reason) = evaluate_tree_hard_locks(p, &facts, chk_art, chk_sec, chk_git)
                {
                    protected_reason = Some(reason);
                    hard_protected = true;
                }
            }

            if protected_reason.is_none()
                && matches!(item.category, Category::Builds | Category::Node)
                && let Some(p) = &item.path
                && has_git_tracked_files(p)
            {
                // 3. Git-tracked files inside target/ or build/ -> HARD LOCK!
                protected_reason = Some("contains git-tracked files".to_string());
                hard_protected = true;
            }

            if protected_reason.is_none()
                && let Some(p) = &item.path
                && let Some(usage) = activity.active_usage_reason(p)
            {
                // 4. Active process (full lsof + ps) -> HARD LOCK!
                protected_reason = Some(usage);
                hard_protected = true;
            }

            // Soft protection 1: recent activity max(mtime, ctime) < min_age
            if protected_reason.is_none()
                && !opts.ignore_age
                && !item.skip_min_age
                && !opts.min_age.is_zero()
                && let Some(a) = age
                && a < opts.min_age
            {
                protected_reason = Some(format!(
                    "active {} ago (< {})",
                    crate::format::format_age(a),
                    crate::format::format_age(opts.min_age)
                ));
            }

            // Soft protection 2: build/node artifact inside an active linked worktree or dirty repo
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

            let done = counter.fetch_add(1, Ordering::Relaxed) + 1;
            on_progress(ScanProgress {
                done,
                total,
                current_label: item.label.clone(),
            });

            let cleanable = protected_reason.is_none();
            Candidate {
                id: 0,
                category: item.category,
                label: item.label,
                consequence: item.consequence,
                action: item.action,
                path: item.path,
                stats,
                age_secs: age.map(|d| d.as_secs()),
                protected_reason,
                hard_protected,
                default_selected: cleanable && item.default_selected,
                skip_min_age: item.skip_min_age,
                note: item.note,
                clone_family_id: None,
                facts,
                identity,
                accumulator: acc,
            }
        })
        .collect();

    // Retain newest `keep_updates` update sandboxes based on exact recursive activity time!
    if effective_cfg.keep_updates > 0 {
        let mut update_indices: Vec<(usize, u64)> = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.category == Category::Updates && c.label.starts_with("TaroBird update sandbox:")
            })
            .map(|(i, c)| (i, c.stats.newest_activity_secs.unwrap_or(0)))
            .collect();
        update_indices.sort_by_key(|a| std::cmp::Reverse(a.1));
        for &(idx, _) in update_indices.iter().take(effective_cfg.keep_updates) {
            if candidates[idx].protected_reason.is_none() {
                candidates[idx].hard_protected = true;
                candidates[idx].default_selected = false;
                candidates[idx].protected_reason = Some(format!(
                    "kept latest {} update rollback sandbox",
                    effective_cfg.keep_updates
                ));
            }
        }
    }

    // Filter out empty 0-byte directory hits, and skip tiny items below `min_size_bytes`.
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
        ActionKind::RemoveSimulatorDevice { .. } => {
            if opts.min_size_bytes > 0
                && c.stats.apparent_bytes < opts.min_size_bytes
                && c.stats.reclaimable_bytes < opts.min_size_bytes
            {
                skipped_small_count += 1;
                return false;
            }
            true
        }
        ActionKind::RemoveLocalSnapshot { .. } => true,
    });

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

    let clone_families = compute_clone_families(&mut candidates);
    let insights = if opts.include_insights {
        discover_readonly_insights(&effective_cfg)
    } else {
        Vec::new()
    };

    let (combined_cleanable, sum_individual, synergy) =
        combine_candidates(candidates.iter().filter(|c| c.is_cleanable()));

    ScanReport {
        candidates,
        clone_families,
        insights,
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

/// Group cleanable candidates sharing APFS clones into Clone Families (union-find on shared clone IDs).
fn compute_clone_families(candidates: &mut [Candidate]) -> Vec<CloneFamily> {
    let clean_indices: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.is_cleanable() && c.stats.shared_bytes > 0)
        .map(|(i, _)| i)
        .collect();
    if clean_indices.len() < 2 {
        return Vec::new();
    }

    // Map clone_id -> list of candidate positions in `clean_indices`
    let mut by_clone: FxHashMap<(u64, u64), Vec<usize>> = FxHashMap::default();
    for (pos, &cand_idx) in clean_indices.iter().enumerate() {
        for key in candidates[cand_idx].accumulator.external_clone_keys() {
            by_clone.entry(key).or_default().push(pos);
        }
    }

    // Union-Find across `clean_indices`
    let mut parent: Vec<usize> = (0..clean_indices.len()).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    for members in by_clone.values() {
        if members.len() < 2 {
            continue;
        }
        let r0 = find(&mut parent, members[0]);
        for &m in &members[1..] {
            let rm = find(&mut parent, m);
            if r0 != rm {
                parent[rm] = r0;
            }
        }
    }

    let mut groups: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
    for (pos, &cand_idx) in clean_indices.iter().enumerate() {
        let root = find(&mut parent, pos);
        groups.entry(root).or_default().push(cand_idx);
    }

    let mut families = Vec::new();
    let mut next_id = 1usize;
    for mut idxs in groups.into_values() {
        if idxs.len() < 2 {
            continue;
        }
        idxs.sort_unstable();
        let (combined, _, synergy) = combine_candidates(idxs.iter().map(|&i| &candidates[i]));
        // Only surface meaningful clone families (>= 50 MiB synergy bonus)
        if synergy < 50 * 1024 * 1024 {
            continue;
        }
        let cat = candidates[idxs[0]].category;
        let cats: FxHashSet<Category> = idxs.iter().map(|&i| candidates[i].category).collect();
        let title = if cats.len() == 1 {
            format!("{} APFS 克隆家族 ({} 项一起删)", cat.zh_title(), idxs.len())
        } else {
            format!("跨目录 APFS 克隆家族 ({} 项一起删)", idxs.len())
        };
        let member_ids: Vec<usize> = idxs.iter().map(|&i| candidates[i].id).collect();
        for &i in &idxs {
            candidates[i].clone_family_id = Some(next_id);
        }
        families.push(CloneFamily {
            id: next_id,
            category: cat,
            title,
            member_ids,
            combined_stats: combined,
            synergy_bytes: synergy,
        });
        next_id += 1;
    }

    families.sort_by_key(|a| std::cmp::Reverse(a.synergy_bytes));
    families
}

/// Discover read-only large storage consumers so the user understands where disk space went
/// without risking accidental deletion of chat attachments, AI history, or ML models.
pub fn discover_readonly_insights(cfg: &Config) -> Vec<ReadOnlyInsight> {
    let home = home_dir();
    let mut targets: Vec<(&str, &str, PathBuf)> = Vec::new();

    if let Some(host) = &cfg.tarobird_host_root {
        targets.push((
            "TaroBird 聊天附件",
            "只读展示 · 可用 `tarobot attachments` 按对话清理",
            host.join("attachments"),
        ));
    }
    targets.extend([
        (
            "Claude Code 会话记录",
            "只读展示 · 历史对话与项目上下文",
            home.join(".claude/projects"),
        ),
        (
            "Antigravity 历史与工件",
            "只读展示 · 本地会话与产物目录",
            home.join(".gemini/antigravity-cli"),
        ),
        (
            "Codex 会话记录",
            "只读展示 · 历史会话日志",
            home.join(".codex/sessions"),
        ),
        (
            "HuggingFace 模型仓库",
            "只读展示 · 本地大模型权重文件",
            home.join(".cache/huggingface"),
        ),
    ]);

    let mut out: Vec<ReadOnlyInsight> = targets
        .into_par_iter()
        .filter(|(_, _, p)| p.is_dir() && !p.is_symlink())
        .map(|(title, subtitle, path)| {
            let stats = scan_path_parallel(&path).finalize();
            ReadOnlyInsight {
                title: title.to_string(),
                subtitle: subtitle.to_string(),
                path,
                stats,
            }
        })
        .filter(|ins| ins.stats.apparent_bytes >= 100 * 1024 * 1024)
        .collect();

    out.sort_by_key(|a| std::cmp::Reverse(a.stats.apparent_bytes));
    out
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

    path_items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.category.cmp(&b.1.category)));
    path_items.dedup_by(|a, b| a.0 == b.0);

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
