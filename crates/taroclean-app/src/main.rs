mod model;
mod theme;

extern crate gpui_kit as gpui;

use gpui_kit::component::{
    Sizable as _,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement as _,
    theme::{Theme, ThemeMode},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use model::{
    DeleteMode, NavTab, SortMode, candidate_display_title, category_badge,
    localize_protection_reason, reveal_in_finder,
};
use rustc_hash::FxHashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use taroclean_core::apfs::{VolumeSpace, volume_space};
use taroclean_core::cleaner::{
    CleanBatchSummary, StagedBatch, commit_staged_batch, execute_clean_batch, stage_clean_batch,
    undo_staged_batch, validate_batch_isolation,
};
use taroclean_core::config::{Config, home_dir};
use taroclean_core::format::{
    format_age_zh, format_bytes, parse_duration_spec, parse_size_spec, shorten_home,
};
use taroclean_core::scanner::{
    ActionKind, Candidate, Category, CloneFamily, ReadOnlyInsight, ScanOptions, ScanProgress,
    ScanReport, combine_candidates, run_scan_with_progress,
};
use theme::{Palette, hairline, ic};

actions!(taroclean_app, [Quit, Rescan]);

const UNDO_WINDOW_SECS: u64 = 10;

#[derive(Debug, Clone)]
enum ScanState {
    Scanning {
        done: usize,
        total: usize,
        current_label: String,
    },
    Ready {
        elapsed_ms: u128,
    },
}

struct PendingUndo {
    batch: Arc<Mutex<Option<StagedBatch>>>,
    item_count: usize,
    estimated_reclaimable: u64,
    free_before: Option<u64>,
    started_at: Instant,
    remaining_ms: u64,
}

#[derive(Debug, Clone)]
struct ToastMessage {
    is_error: bool,
    title: String,
    detail: String,
}

struct TaroCleanApp {
    cfg: Config,
    dark_mode: bool,
    active_tab: NavTab,
    sort_mode: SortMode,
    delete_mode: DeleteMode,
    /// Focus on big chunks (>= 100 MiB) by default; user can toggle to view all sizes.
    big_only: bool,
    /// Include opt-in deep scan (`node_modules` & `*.noindex` scratch sandboxes) when requested.
    include_deep_opt_in: bool,
    show_protected: bool,

    report: Option<ScanReport>,
    volume: Option<VolumeSpace>,
    scan_state: ScanState,
    scan_generation: u64,

    /// Checked candidate IDs (ALWAYS starts empty = 0 pre-selected!).
    selected_ids: FxHashSet<usize>,
    /// Soft-guarded candidate IDs explicitly unlocked by the user in the inspector (NEVER hard-locked!).
    soft_unlocked_ids: FxHashSet<usize>,
    /// Currently inspected candidate ID in the right drawer.
    inspected_id: Option<usize>,

    search_input: Entity<InputState>,
    search_query: String,
    _search_sub: Subscription,

    list_scroll: ScrollHandle,
    inspector_scroll: ScrollHandle,

    confirm_open: bool,
    is_cleaning: bool,
    pending_undo: Option<PendingUndo>,
    undo_generation: u64,
    toast: Option<ToastMessage>,
    copied_path_until: Option<Instant>,
}

impl Drop for TaroCleanApp {
    fn drop(&mut self) {
        // Safety net: if the user quits/closes the window during the 10-second Undo window,
        // atomically restore every staged path so ZERO data is ever stranded or unexpectedly lost!
        if let Some(pending) = self.pending_undo.take()
            && let Ok(mut guard) = pending.batch.lock()
            && let Some(batch) = guard.take()
        {
            let _ = undo_staged_batch(batch);
        }
    }
}

impl TaroCleanApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cfg = Config::load().unwrap_or_default();
        let dark_mode = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        Theme::change(
            if dark_mode {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            Some(window),
            cx,
        );

        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索项目名、路径或保护原因…"));
        let search_sub = cx.subscribe_in(&search_input, window, |this, input, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.search_query = input.read(cx).value().to_string();
                cx.notify();
            }
        });

        let mut app = Self {
            cfg,
            dark_mode,
            active_tab: NavTab::Overview,
            sort_mode: SortMode::SizeDesc,
            delete_mode: DeleteMode::TwoStepUndo,
            big_only: true,
            include_deep_opt_in: false,
            show_protected: true,
            report: None,
            volume: volume_space(&home_dir()),
            scan_state: ScanState::Scanning {
                done: 0,
                total: 0,
                current_label: "准备扫描磁盘空间…".to_string(),
            },
            scan_generation: 0,
            selected_ids: FxHashSet::default(),
            soft_unlocked_ids: FxHashSet::default(),
            inspected_id: None,
            search_input,
            search_query: String::new(),
            _search_sub: search_sub,
            list_scroll: ScrollHandle::new(),
            inspector_scroll: ScrollHandle::new(),
            confirm_open: false,
            is_cleaning: false,
            pending_undo: None,
            undo_generation: 0,
            toast: None,
            copied_path_until: None,
        };
        app.start_scan(cx);
        app
    }

    fn min_age_duration(&self) -> Duration {
        parse_duration_spec(&self.cfg.min_age).unwrap_or(Duration::from_secs(24 * 3600))
    }

    fn min_size_bytes(&self) -> u64 {
        if self.big_only {
            parse_size_spec(&self.cfg.min_size).unwrap_or(100 * 1024 * 1024)
        } else {
            0
        }
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        self.scan_generation = self.scan_generation.wrapping_add(1);
        let gen_id = self.scan_generation;
        self.selected_ids.clear();
        self.soft_unlocked_ids.clear();
        self.confirm_open = false;
        self.scan_state = ScanState::Scanning {
            done: 0,
            total: 0,
            current_label: "正在扫描目录与 APFS 克隆块…".to_string(),
        };
        self.volume = volume_space(&home_dir());
        cx.notify();

        let cfg = self.cfg.clone();
        let categories = if self.include_deep_opt_in {
            Category::ALL.to_vec()
        } else {
            Category::SAFE_DEFAULT.to_vec()
        };
        let opts = ScanOptions {
            categories,
            min_age: self.min_age_duration(),
            min_size_bytes: self.min_size_bytes(),
            include_heavy_caches: true,
            include_insights: true,
            ignore_age: false,
            extra_roots: Vec::new(),
            show_progress: false,
        };

        let (prog_tx, prog_rx) = mpsc::channel::<ScanProgress>();
        let (done_tx, done_rx) = mpsc::channel::<(ScanReport, u128)>();

        std::thread::spawn(move || {
            let started = Instant::now();
            let report = run_scan_with_progress(&cfg, &opts, |p| {
                let _ = prog_tx.send(p);
            });
            let _ = done_tx.send((report, started.elapsed().as_millis()));
        });

        cx.spawn(async move |this, cx| {
            loop {
                let mut latest: Option<ScanProgress> = None;
                while let Ok(p) = prog_rx.try_recv() {
                    latest = Some(p);
                }
                if let Some(p) = latest {
                    let keep = this
                        .update(cx, |app, cx| {
                            if app.scan_generation != gen_id {
                                return false;
                            }
                            app.scan_state = ScanState::Scanning {
                                done: p.done,
                                total: p.total,
                                current_label: p.current_label,
                            };
                            cx.notify();
                            true
                        })
                        .unwrap_or(false);
                    if !keep {
                        break;
                    }
                }

                if let Ok((report, elapsed_ms)) = done_rx.try_recv() {
                    let _ = this.update(cx, |app, cx| {
                        if app.scan_generation != gen_id {
                            return;
                        }
                        // Default inspect the largest cleanable item (matching top of list) without selecting it!
                        let first_inspect = report
                            .candidates
                            .iter()
                            .filter(|c| c.is_cleanable() && !c.category.is_opt_in())
                            .max_by_key(|c| (c.stats.reclaimable_bytes, c.stats.apparent_bytes))
                            .or_else(|| report.candidates.first())
                            .map(|c| c.id);
                        app.inspected_id = first_inspect;
                        app.report = Some(report);
                        app.volume = volume_space(&home_dir());
                        app.scan_state = ScanState::Ready { elapsed_ms };
                        cx.notify();
                    });
                    break;
                }

                cx.background_executor()
                    .timer(Duration::from_millis(45))
                    .await;
            }
        })
        .detach();
    }

    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dark_mode = !self.dark_mode;
        Theme::change(
            if self.dark_mode {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            Some(window),
            cx,
        );
        cx.notify();
    }

    fn is_selectable(&self, c: &Candidate) -> bool {
        if c.hard_protected {
            return false;
        }
        c.protected_reason.is_none() || self.soft_unlocked_ids.contains(&c.id)
    }

    fn toggle_select(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(report) = &self.report else { return };
        let Some(cand) = report.candidates.iter().find(|c| c.id == id) else {
            return;
        };
        if !self.is_selectable(cand) {
            return;
        }
        if !self.selected_ids.remove(&id) {
            self.selected_ids.insert(id);
        }
        cx.notify();
    }

    fn toggle_clone_family(&mut self, family: &CloneFamily, cx: &mut Context<Self>) {
        let Some(report) = &self.report else { return };
        let selectable_ids: Vec<usize> = family
            .member_ids
            .iter()
            .copied()
            .filter(|id| {
                report
                    .candidates
                    .iter()
                    .find(|c| c.id == *id)
                    .is_some_and(|c| self.is_selectable(c))
            })
            .collect();
        if selectable_ids.is_empty() {
            return;
        }
        let all_selected = selectable_ids
            .iter()
            .all(|id| self.selected_ids.contains(id));
        if all_selected {
            for id in selectable_ids {
                self.selected_ids.remove(&id);
            }
        } else {
            for id in selectable_ids {
                self.selected_ids.insert(id);
            }
        }
        cx.notify();
    }

    fn select_safe_in_current_tab(&mut self, cx: &mut Context<Self>) {
        let Some(report) = &self.report else { return };
        let q = self.search_query.trim().to_lowercase();
        let tab = self.active_tab;
        for c in &report.candidates {
            if !tab.matches_candidate(c) {
                continue;
            }
            // Only auto-check high-confidence cleanable items (never hard-protected, soft-guarded, or snapshots/opt-in!)
            if !c.is_cleanable() || !c.default_selected {
                continue;
            }
            if !q.is_empty() && !matches_query(c, &q) {
                continue;
            }
            self.selected_ids.insert(c.id);
        }
        cx.notify();
    }

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.selected_ids.clear();
        cx.notify();
    }

    fn selected_candidates(&self) -> Vec<Candidate> {
        let Some(report) = &self.report else {
            return Vec::new();
        };
        report
            .candidates
            .iter()
            .filter(|c| self.selected_ids.contains(&c.id) && self.is_selectable(c))
            .cloned()
            .collect()
    }

    fn selected_metrics(&self) -> (usize, u64, u64, bool) {
        let Some(report) = &self.report else {
            return (0, 0, 0, false);
        };
        let picked: Vec<&Candidate> = report
            .candidates
            .iter()
            .filter(|c| self.selected_ids.contains(&c.id) && self.is_selectable(c))
            .collect();
        if picked.is_empty() {
            return (0, 0, 0, false);
        }
        let (combined, _, synergy) = combine_candidates(picked.iter().copied());
        let has_snap = picked
            .iter()
            .any(|c| matches!(c.action, ActionKind::RemoveLocalSnapshot { .. }));
        let has_other = picked
            .iter()
            .any(|c| !matches!(c.action, ActionKind::RemoveLocalSnapshot { .. }));
        (
            picked.len(),
            combined.reclaimable_bytes,
            synergy,
            has_snap && has_other,
        )
    }

    fn tab_reclaimable_and_count(&self, tab: NavTab) -> (usize, u64) {
        let Some(report) = &self.report else {
            return (0, 0);
        };
        if tab == NavTab::Insights {
            let sum: u64 = report.insights.iter().map(|i| i.stats.apparent_bytes).sum();
            return (report.insights.len(), sum);
        }
        let cleanable: Vec<&Candidate> = report
            .candidates
            .iter()
            .filter(|c| tab.matches_candidate(c) && self.is_selectable(c))
            .collect();
        if cleanable.is_empty() {
            return (0, 0);
        }
        let (combined, _, _) = combine_candidates(cleanable.iter().copied());
        (cleanable.len(), combined.reclaimable_bytes)
    }

    fn visible_candidates(&self) -> (Vec<&Candidate>, Vec<&Candidate>) {
        let Some(report) = &self.report else {
            return (Vec::new(), Vec::new());
        };
        let q = self.search_query.trim().to_lowercase();
        let mut cleanable = Vec::new();
        let mut protected = Vec::new();

        for c in &report.candidates {
            if !self.active_tab.matches_candidate(c) {
                continue;
            }
            if !q.is_empty() && !matches_query(c, &q) {
                continue;
            }
            if self.is_selectable(c) {
                cleanable.push(c);
            } else {
                protected.push(c);
            }
        }

        let sort_slice = |list: &mut Vec<&Candidate>| match self.sort_mode {
            SortMode::SizeDesc => list.sort_by(|a, b| {
                b.stats
                    .reclaimable_bytes
                    .cmp(&a.stats.reclaimable_bytes)
                    .then_with(|| b.stats.apparent_bytes.cmp(&a.stats.apparent_bytes))
            }),
            SortMode::AgeDesc => list.sort_by(|a, b| {
                b.age_secs
                    .unwrap_or(0)
                    .cmp(&a.age_secs.unwrap_or(0))
                    .then_with(|| b.stats.reclaimable_bytes.cmp(&a.stats.reclaimable_bytes))
            }),
        };
        sort_slice(&mut cleanable);
        sort_slice(&mut protected);
        (cleanable, protected)
    }

    fn add_to_exclude(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        match self.cfg.add_exclude(&path) {
            Ok(_) => {
                self.toast = Some(ToastMessage {
                    is_error: false,
                    title: "已加入永久排除清单".to_string(),
                    detail: format!(
                        "{} 及其父/子目录将永远不会被 TaroClean 清理",
                        shorten_home(&path)
                    ),
                });
                self.start_scan(cx);
            }
            Err(err) => {
                self.toast = Some(ToastMessage {
                    is_error: true,
                    title: "写入排除清单失败".to_string(),
                    detail: err.to_string(),
                });
                cx.notify();
            }
        }
    }

    fn execute_confirmed_clean(&mut self, cx: &mut Context<Self>) {
        if self.is_cleaning || self.pending_undo.is_some() {
            return;
        }
        let items = self.selected_candidates();
        if items.is_empty() {
            self.confirm_open = false;
            cx.notify();
            return;
        }
        if let Err(err) = validate_batch_isolation(&items) {
            self.confirm_open = false;
            self.toast = Some(ToastMessage {
                is_error: true,
                title: "已拦截混合清理".to_string(),
                detail: err.to_string(),
            });
            cx.notify();
            return;
        }

        let (_, estimated_reclaimable, _, _) = self.selected_metrics();
        let free_before = volume_space(&home_dir()).map(|v| v.available_bytes);
        let cfg = self.cfg.clone();
        let min_age = self.min_age_duration();
        let ignore_age = items.iter().any(|c| self.soft_unlocked_ids.contains(&c.id));
        let mode = self.delete_mode;

        self.confirm_open = false;
        self.is_cleaning = true;
        self.toast = None;
        cx.notify();

        match mode {
            DeleteMode::Trash => {
                let (tx, rx) = mpsc::channel::<Result<CleanBatchSummary, String>>();
                std::thread::spawn(move || {
                    let res = execute_clean_batch(&items, &cfg, true, ignore_age, min_age, None)
                        .map_err(|e| e.to_string());
                    let _ = tx.send(res);
                });
                cx.spawn(async move |this, cx| {
                    loop {
                        if let Ok(res) = rx.try_recv() {
                            let _ = this.update(cx, |app, cx| {
                                app.is_cleaning = false;
                                app.finish_clean_result(res, free_before, true, cx);
                            });
                            break;
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(45))
                            .await;
                    }
                })
                .detach();
            }
            DeleteMode::TwoStepUndo => {
                let (tx, rx) = mpsc::channel::<Result<StagedBatch, String>>();
                std::thread::spawn(move || {
                    let res = stage_clean_batch(&items, &cfg, ignore_age, min_age)
                        .map_err(|e| e.to_string());
                    let _ = tx.send(res);
                });
                cx.spawn(async move |this, cx| {
                    loop {
                        if let Ok(res) = rx.try_recv() {
                            let _ = this.update(cx, |app, cx| {
                                app.is_cleaning = false;
                                match res {
                                    Ok(batch) => {
                                        let staged_count = batch.staged_paths.len();
                                        let non_path_count = batch.non_path_actions.len();
                                        if staged_count == 0 && non_path_count == 0 {
                                            let skipped = batch.skipped.len();
                                            let detail = batch
                                                .skipped
                                                .first()
                                                .or_else(|| batch.failed.first())
                                                .map(|(l, r)| format!("{l}: {r}"))
                                                .unwrap_or_else(|| {
                                                    "所有条目已被安全校验跳过".to_string()
                                                });
                                            app.toast = Some(ToastMessage {
                                                is_error: skipped == 0,
                                                title: format!(
                                                    "安全引擎在删除前拦截了 {} 项",
                                                    skipped + batch.failed.len()
                                                ),
                                                detail,
                                            });
                                            app.start_scan(cx);
                                        } else if staged_count == 0 {
                                            // Only non-path actions (simulators / local snapshots): commit directly
                                            app.commit_batch_async(batch, free_before, cx);
                                        } else {
                                            // Enter 10-second Undo countdown!
                                            app.selected_ids.clear();
                                            app.start_undo_countdown(
                                                batch,
                                                staged_count + non_path_count,
                                                estimated_reclaimable,
                                                free_before,
                                                cx,
                                            );
                                        }
                                    }
                                    Err(err) => {
                                        app.toast = Some(ToastMessage {
                                            is_error: true,
                                            title: "清理前安全校验未通过".to_string(),
                                            detail: err,
                                        });
                                        cx.notify();
                                    }
                                }
                            });
                            break;
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(45))
                            .await;
                    }
                })
                .detach();
            }
        }
    }

    fn start_undo_countdown(
        &mut self,
        batch: StagedBatch,
        item_count: usize,
        estimated_reclaimable: u64,
        free_before: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        self.undo_generation = self.undo_generation.wrapping_add(1);
        let gen_id = self.undo_generation;
        let total_ms = UNDO_WINDOW_SECS * 1000;
        self.pending_undo = Some(PendingUndo {
            batch: Arc::new(Mutex::new(Some(batch))),
            item_count,
            estimated_reclaimable,
            free_before,
            started_at: Instant::now(),
            remaining_ms: total_ms,
        });
        cx.notify();

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                let done = this
                    .update(cx, |app, cx| {
                        if app.undo_generation != gen_id {
                            return true;
                        }
                        let Some(pending) = &mut app.pending_undo else {
                            return true;
                        };
                        let elapsed = pending.started_at.elapsed().as_millis() as u64;
                        if elapsed >= total_ms {
                            app.commit_pending_undo(cx);
                            return true;
                        }
                        pending.remaining_ms = total_ms - elapsed;
                        cx.notify();
                        false
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    fn cancel_and_undo_staged(&mut self, cx: &mut Context<Self>) {
        self.undo_generation = self.undo_generation.wrapping_add(1);
        let Some(pending) = self.pending_undo.take() else {
            return;
        };
        let batch = pending.batch.lock().ok().and_then(|mut g| g.take());
        let Some(batch) = batch else { return };

        let (restored, errors) = undo_staged_batch(batch);
        if errors.is_empty() {
            self.toast = Some(ToastMessage {
                is_error: false,
                title: format!("已完整撤销并恢复 {restored} 项"),
                detail: "所有目录已原子归位，未丢失任何文件".to_string(),
            });
        } else {
            self.toast = Some(ToastMessage {
                is_error: true,
                title: format!("恢复完成（成功 {restored} 项，异常 {} 项）", errors.len()),
                detail: errors[0].1.clone(),
            });
        }
        self.start_scan(cx);
    }

    fn commit_pending_undo(&mut self, cx: &mut Context<Self>) {
        self.undo_generation = self.undo_generation.wrapping_add(1);
        let Some(pending) = self.pending_undo.take() else {
            return;
        };
        let free_before = pending.free_before;
        let batch = pending.batch.lock().ok().and_then(|mut g| g.take());
        if let Some(batch) = batch {
            self.commit_batch_async(batch, free_before, cx);
        }
    }

    fn commit_batch_async(
        &mut self,
        batch: StagedBatch,
        free_before: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        self.is_cleaning = true;
        cx.notify();
        let (tx, rx) = mpsc::channel::<CleanBatchSummary>();
        std::thread::spawn(move || {
            let summary = commit_staged_batch(batch, None);
            let _ = tx.send(summary);
        });
        cx.spawn(async move |this, cx| {
            loop {
                if let Ok(summary) = rx.try_recv() {
                    let _ = this.update(cx, |app, cx| {
                        app.is_cleaning = false;
                        app.finish_clean_result(Ok(summary), free_before, false, cx);
                    });
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
            }
        })
        .detach();
    }

    fn finish_clean_result(
        &mut self,
        res: Result<CleanBatchSummary, String>,
        free_before: Option<u64>,
        used_trash: bool,
        cx: &mut Context<Self>,
    ) {
        self.selected_ids.clear();
        self.volume = volume_space(&home_dir());
        let real_delta = match (free_before, &self.volume) {
            (Some(before), Some(after)) => after.available_bytes.saturating_sub(before),
            _ => 0,
        };

        match res {
            Ok(summary) => {
                let real_errors = summary.failed.len().saturating_sub(summary.skipped);
                let title = if used_trash {
                    format!("已移入废纸篓 {} 项", summary.succeeded)
                } else if real_delta > 0 {
                    format!("清理完成 · 磁盘真实腾出 +{}", format_bytes(real_delta))
                } else {
                    format!("清理完成 · 已移除 {} 项", summary.succeeded)
                };

                let mut parts = Vec::new();
                if used_trash {
                    parts.push("清空 macOS 废纸篓后将正式归还磁盘空间".to_string());
                } else {
                    parts.push(format!("成功清除 {} 项", summary.succeeded));
                }
                if summary.skipped > 0 {
                    parts.push(format!(
                        "安全引擎实时拦截并跳过 {} 项（状态已变化）",
                        summary.skipped
                    ));
                }
                if real_errors > 0 {
                    parts.push(format!("{real_errors} 项执行异常"));
                }
                self.toast = Some(ToastMessage {
                    is_error: real_errors > 0 && summary.succeeded == 0,
                    title,
                    detail: parts.join(" · "),
                });
            }
            Err(err) => {
                self.toast = Some(ToastMessage {
                    is_error: true,
                    title: "清理未能完成".to_string(),
                    detail: err,
                });
            }
        }
        self.start_scan(cx);
    }

    // =========================================================================
    // RENDER SECTIONS
    // =========================================================================

    fn render_titlebar(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let is_scanning = matches!(self.scan_state, ScanState::Scanning { .. });
        let status_pill = match &self.scan_state {
            ScanState::Scanning {
                done,
                total,
                current_label,
            } => {
                let label = if *total > 0 {
                    format!("扫描中 {done}/{total} · {current_label}")
                } else {
                    current_label.clone()
                };
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(999.))
                    .bg(p.accent_soft)
                    .child(ic("refresh-cw", px(12.), p.accent))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.accent_text)
                            .max_w(px(300.))
                            .truncate()
                            .child(label),
                    )
            }
            ScanState::Ready { elapsed_ms } => {
                let skipped = self
                    .report
                    .as_ref()
                    .map(|r| r.skipped_small_count)
                    .unwrap_or(0);
                let text = if self.big_only && skipped > 0 {
                    format!(
                        "扫描耗时 {:.1}s · 仅看大块（已折叠 {skipped} 个细小目录）",
                        *elapsed_ms as f64 / 1000.0
                    )
                } else {
                    format!("扫描完成 · {:.1}s", *elapsed_ms as f64 / 1000.0)
                };
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(999.))
                    .bg(p.surface_muted)
                    .child(ic("shield-check", px(12.), p.safe))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.text_secondary)
                            .child(text),
                    )
            }
        };

        let vol_text = self.volume.as_ref().map(|v| {
            format!(
                "可用 {} / {}",
                format_bytes(v.available_bytes),
                format_bytes(v.total_bytes)
            )
        });

        div()
            .id("titlebar")
            .window_control_area(WindowControlArea::Drag)
            .w_full()
            .h(px(46.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .pl(px(84.))
            .pr(px(14.))
            .bg(p.sidebar)
            .border_b_1()
            .border_color(p.border)
            // Brand + Volume
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .child(
                        div()
                            .size(px(24.))
                            .rounded(px(7.))
                            .bg(p.accent)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(ic("shield-check", px(14.), p.on_solid)),
                    )
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child("TaroClean"),
                    )
                    .when_some(vol_text, |el, vt| {
                        el.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(p.text_tertiary)
                                .pl(px(4.))
                                .child(vt),
                        )
                    }),
            )
            // Center status pill
            .child(status_pill)
            // Right controls
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("toggle-big-only")
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .px(px(10.))
                            .py(px(4.5))
                            .rounded(px(7.))
                            .border_1()
                            .border_color(if self.big_only {
                                p.accent.opacity(0.35)
                            } else {
                                p.border_strong
                            })
                            .bg(if self.big_only {
                                p.accent_soft
                            } else {
                                p.surface
                            })
                            .hover(|s| s.bg(p.row_hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.big_only = !this.big_only;
                                this.start_scan(cx);
                            }))
                            .child(ic(
                                "sliders-horizontal",
                                px(12.),
                                if self.big_only {
                                    p.accent_text
                                } else {
                                    p.text_secondary
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if self.big_only {
                                        p.accent_text
                                    } else {
                                        p.text_secondary
                                    })
                                    .child(if self.big_only {
                                        "大块 ≥100 MiB"
                                    } else {
                                        "显示全部大小"
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("rescan-btn")
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .px(px(10.))
                            .py(px(4.5))
                            .rounded(px(7.))
                            .border_1()
                            .border_color(p.border_strong)
                            .bg(p.surface)
                            .hover(|s| s.bg(p.row_hover))
                            .when(is_scanning, |el| el.opacity(0.55))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !matches!(this.scan_state, ScanState::Scanning { .. }) {
                                    this.start_scan(cx);
                                }
                            }))
                            .child(ic("refresh-cw", px(12.), p.text_secondary))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text)
                                    .child("重新扫描"),
                            ),
                    )
                    .child(
                        div()
                            .id("theme-toggle-btn")
                            .cursor_pointer()
                            .size(px(28.))
                            .rounded(px(7.))
                            .border_1()
                            .border_color(p.border_strong)
                            .bg(p.surface)
                            .hover(|s| s.bg(p.row_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_theme(window, cx);
                            }))
                            .child(ic(
                                if self.dark_mode { "sun" } else { "moon" },
                                px(13.5),
                                p.text_secondary,
                            )),
                    ),
            )
    }

    fn render_sidebar(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut nav_items = div().flex().flex_col().gap(px(3.));

        for &tab in NavTab::CLEANABLE_TABS {
            let active = self.active_tab == tab;
            let (count, bytes) = self.tab_reclaimable_and_count(tab);
            let badge = if bytes > 0 {
                format_bytes(bytes)
            } else if count > 0 {
                format!("{count} 项")
            } else {
                "—".to_string()
            };

            nav_items = nav_items.child(
                div()
                    .id(SharedString::from(format!("nav-{tab:?}")))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(10.))
                    .py(px(7.5))
                    .rounded(px(8.))
                    .bg(if active {
                        p.sidebar_active
                    } else {
                        transparent_black()
                    })
                    .hover(|s| if active { s } else { s.bg(p.sidebar_hover) })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.active_tab = tab;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.5))
                            .child(ic(
                                tab.icon(),
                                px(14.5),
                                if active {
                                    p.accent_text
                                } else {
                                    p.text_secondary
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if active { p.accent_text } else { p.text })
                                    .child(tab.title()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(if bytes > 0 {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if active {
                                p.accent_text
                            } else if bytes > 0 {
                                p.text_secondary
                            } else {
                                p.text_tertiary
                            })
                            .child(badge),
                    ),
            );
        }

        let (ins_count, ins_bytes) = self.tab_reclaimable_and_count(NavTab::Insights);
        let ins_active = self.active_tab == NavTab::Insights;

        let active_builders = self
            .report
            .as_ref()
            .map(|r| r.active_builders.clone())
            .unwrap_or_default();

        div()
            .w(px(228.))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .justify_between()
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.border)
            .p(px(12.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .px(px(10.))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_tertiary)
                                    .child("可清理分类"),
                            )
                            .child(nav_items),
                    )
                    .child(hairline(p))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .px(px(10.))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_tertiary)
                                    .child("空间去向（只读）"),
                            )
                            .child(
                                div()
                                    .id("nav-insights")
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .px(px(10.))
                                    .py(px(7.5))
                                    .rounded(px(8.))
                                    .bg(if ins_active {
                                        p.sidebar_active
                                    } else {
                                        transparent_black()
                                    })
                                    .hover(|s| if ins_active { s } else { s.bg(p.sidebar_hover) })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.active_tab = NavTab::Insights;
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.5))
                                            .child(ic(
                                                NavTab::Insights.icon(),
                                                px(14.5),
                                                if ins_active {
                                                    p.accent_text
                                                } else {
                                                    p.text_secondary
                                                },
                                            ))
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .font_weight(if ins_active {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::NORMAL
                                                    })
                                                    .text_color(if ins_active {
                                                        p.accent_text
                                                    } else {
                                                        p.text
                                                    })
                                                    .child("磁盘大户"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(if ins_active {
                                                p.accent_text
                                            } else {
                                                p.text_tertiary
                                            })
                                            .child(if ins_bytes > 0 {
                                                format_bytes(ins_bytes)
                                            } else if ins_count > 0 {
                                                format!("{ins_count} 处")
                                            } else {
                                                "—".to_string()
                                            }),
                                    ),
                            ),
                    ),
            )
            // Bottom safety guard card
            .child(
                div()
                    .p(px(11.))
                    .rounded(px(10.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(ic("shield-check", px(13.5), p.safe))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("零误删安全护栏已开启"),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(15.5))
                            .text_color(p.text_secondary)
                            .child(format!(
                                "自动锁定未提交 Git、Worktree、密钥、签名产物与近 {} 活跃目录。",
                                self.cfg.min_age
                            )),
                    )
                    .when(!active_builders.is_empty(), |el| {
                        el.child(
                            div()
                                .mt(px(2.))
                                .px(px(7.))
                                .py(px(3.))
                                .rounded(px(5.))
                                .bg(p.caution_soft)
                                .text_size(px(10.5))
                                .text_color(p.caution)
                                .child(format!("检测到活跃编译：{}", active_builders.join(", "))),
                        )
                    }),
            )
    }

    fn render_hero_strip(&self, p: &Palette) -> impl IntoElement {
        let is_initial_scan = self.report.is_none();
        let (sel_count, sel_bytes, sel_synergy, _) = self.selected_metrics();
        let (tab_count, tab_reclaim) = self.tab_reclaimable_and_count(self.active_tab);

        let (hero_eyebrow, hero_num, hero_color, synergy_bytes) = if is_initial_scan {
            (
                format!(
                    "{} · 正在读取 APFS 元数据与安全锁状态",
                    self.active_tab.title()
                ),
                "正在扫描…".to_string(),
                p.text_secondary,
                0,
            )
        } else if sel_count > 0 {
            (
                format!("已勾选 {sel_count} 项 · 预计真实腾出"),
                format_bytes(sel_bytes),
                p.accent,
                sel_synergy,
            )
        } else if self.active_tab == NavTab::Insights {
            (
                format!("已定位 {tab_count} 处只读大户 · 总占用"),
                format_bytes(tab_reclaim),
                p.text,
                0,
            )
        } else {
            let syn = if self.active_tab == NavTab::Overview {
                self.report
                    .as_ref()
                    .map(|r| r.clone_synergy_bytes)
                    .unwrap_or(0)
            } else {
                0
            };
            (
                format!(
                    "{} · {tab_count} 项可安全清理，预计可腾出",
                    self.active_tab.title()
                ),
                format_bytes(tab_reclaim),
                p.text,
                syn,
            )
        };

        // Visual disk capacity bar
        let disk_widget = if let Some(vol) = &self.volume {
            let total = vol.total_bytes.max(1) as f32;
            let reclaim_preview = if sel_count > 0 {
                sel_bytes
            } else if self.active_tab != NavTab::Insights {
                tab_reclaim
            } else {
                0
            };
            let used_after = vol.used_bytes.saturating_sub(reclaim_preview);
            let used_frac = (used_after as f32 / total).clamp(0.05, 0.98);
            let reclaim_frac = (reclaim_preview as f32 / total).clamp(0.0, 1.0 - used_frac);
            let avail_after = vol.available_bytes.saturating_add(reclaim_preview);

            div()
                .w(px(290.))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_secondary)
                                .child("APFS 系统卷容量"),
                        )
                        .child(div().text_size(px(11.5)).text_color(p.text_tertiary).child(
                            format!(
                                "{:.0}% 已用",
                                (vol.used_bytes as f64 / vol.total_bytes.max(1) as f64) * 100.0
                            ),
                        )),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(9.))
                        .rounded(px(999.))
                        .bg(p.surface_muted)
                        .overflow_hidden()
                        .flex()
                        .child(
                            div()
                                .h_full()
                                .w(relative(used_frac))
                                .bg(p.text_tertiary.opacity(0.55)),
                        )
                        .when(reclaim_frac > 0.002, |el| {
                            el.child(
                                div()
                                    .h_full()
                                    .w(relative(reclaim_frac))
                                    .bg(if sel_count > 0 { p.accent } else { p.safe }),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.))
                        .child(
                            div()
                                .text_color(p.text_secondary)
                                .child(format!("当前可用 {}", format_bytes(vol.available_bytes))),
                        )
                        .when(reclaim_preview > 0, |el| {
                            el.child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if sel_count > 0 { p.accent_text } else { p.safe })
                                    .child(format!("→ 清理后约 {}", format_bytes(avail_after))),
                            )
                        }),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .w_full()
            .p(px(16.))
            .rounded(px(12.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(16.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_secondary)
                            .child(hero_eyebrow),
                    )
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_size(px(28.))
                                    .line_height(px(32.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(hero_color)
                                    .child(hero_num),
                            )
                            .when(synergy_bytes >= 1024 * 1024, |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .px(px(8.))
                                        .py(px(3.))
                                        .rounded(px(999.))
                                        .bg(p.synergy_soft)
                                        .child(ic("zap", px(11.5), p.synergy))
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.synergy)
                                                .child(format!(
                                                    "含 {} APFS 克隆协同",
                                                    format_bytes(synergy_bytes)
                                                )),
                                        ),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.text_tertiary)
                            .child(self.active_tab.subtitle()),
                    ),
            )
            .child(disk_widget)
    }

    fn render_toolbar(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let is_insights = self.active_tab == NavTab::Insights;
        let sel_count = self.selected_ids.len();

        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div().w(px(260.)).child(
                    Input::new(&self.search_input)
                        .small()
                        .cleanable(true)
                        .prefix(ic("search", px(13.), p.text_tertiary)),
                ),
            )
            .when(!is_insights, |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        // Sort segmented pill
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .p(px(2.))
                                .rounded(px(8.))
                                .bg(p.surface_muted)
                                .border_1()
                                .border_color(p.border)
                                .child(
                                    div()
                                        .id("sort-size")
                                        .cursor_pointer()
                                        .px(px(9.))
                                        .py(px(3.5))
                                        .rounded(px(6.))
                                        .bg(if self.sort_mode == SortMode::SizeDesc {
                                            p.surface
                                        } else {
                                            transparent_black()
                                        })
                                        .text_size(px(11.5))
                                        .font_weight(if self.sort_mode == SortMode::SizeDesc {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if self.sort_mode == SortMode::SizeDesc {
                                            p.text
                                        } else {
                                            p.text_secondary
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.sort_mode = SortMode::SizeDesc;
                                            cx.notify();
                                        }))
                                        .child("按体积"),
                                )
                                .child(
                                    div()
                                        .id("sort-age")
                                        .cursor_pointer()
                                        .px(px(9.))
                                        .py(px(3.5))
                                        .rounded(px(6.))
                                        .bg(if self.sort_mode == SortMode::AgeDesc {
                                            p.surface
                                        } else {
                                            transparent_black()
                                        })
                                        .text_size(px(11.5))
                                        .font_weight(if self.sort_mode == SortMode::AgeDesc {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if self.sort_mode == SortMode::AgeDesc {
                                            p.text
                                        } else {
                                            p.text_secondary
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.sort_mode = SortMode::AgeDesc;
                                            cx.notify();
                                        }))
                                        .child("按闲置"),
                                ),
                        )
                        // Select safe in tab
                        .child(
                            div()
                                .id("select-safe-tab")
                                .cursor_pointer()
                                .px(px(10.))
                                .py(px(5.))
                                .rounded(px(7.))
                                .bg(p.surface)
                                .border_1()
                                .border_color(p.border_strong)
                                .hover(|s| s.bg(p.row_hover))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.select_safe_in_current_tab(cx);
                                }))
                                .child("勾选本页安全项"),
                        )
                        .when(sel_count > 0, |el| {
                            el.child(
                                div()
                                    .id("clear-sel-btn")
                                    .cursor_pointer()
                                    .px(px(9.))
                                    .py(px(5.))
                                    .rounded(px(7.))
                                    .hover(|s| s.bg(p.row_hover))
                                    .text_size(px(11.5))
                                    .text_color(p.text_secondary)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.clear_selection(cx);
                                    }))
                                    .child("清空"),
                            )
                        }),
                )
            })
    }

    fn render_insights_view(&self, p: &Palette) -> impl IntoElement {
        let q = self.search_query.trim().to_lowercase();
        let insights: Vec<&ReadOnlyInsight> = self
            .report
            .as_ref()
            .map(|r| {
                r.insights
                    .iter()
                    .filter(|i| {
                        q.is_empty()
                            || i.title.to_lowercase().contains(&q)
                            || i.path.to_string_lossy().to_lowercase().contains(&q)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .p(px(12.))
                    .rounded(px(10.))
                    .bg(p.accent_soft)
                    .border_1()
                    .border_color(p.accent.opacity(0.2))
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .child(ic("eye", px(15.), p.accent_text))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text)
                            .child("这些目录包含聊天附件、AI 会话历史或本地模型权重。TaroClean 永远不会删除它们，仅为你提供定位与快速打开访达入口。"),
                    ),
            );

        if insights.is_empty() {
            list = list.child(
                div()
                    .py(px(40.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.))
                    .text_color(p.text_tertiary)
                    .child("未发现大于 100 MiB 的只读空间大户"),
            );
        } else {
            for (idx, ins) in insights.iter().enumerate() {
                let path = ins.path.clone();
                list = list.child(
                    div()
                        .id(SharedString::from(format!("insight-{idx}")))
                        .p(px(14.))
                        .rounded(px(11.))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .min_w_0()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .child(ins.title.clone()),
                                        )
                                        .child(
                                            div()
                                                .px(px(6.))
                                                .py(px(1.5))
                                                .rounded(px(5.))
                                                .bg(p.surface_muted)
                                                .text_size(px(10.5))
                                                .text_color(p.text_secondary)
                                                .child("只读"),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.text_secondary)
                                        .child(ins.subtitle.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(p.text_tertiary)
                                        .truncate()
                                        .child(shorten_home(&ins.path)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(12.))
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_end()
                                        .child(
                                            div()
                                                .text_size(px(14.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .child(format_bytes(ins.stats.apparent_bytes)),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(p.text_tertiary)
                                                .child(format!("{} 个文件", ins.stats.file_count)),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("insight-open-{idx}")))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.))
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(7.))
                                        .bg(p.surface_muted)
                                        .border_1()
                                        .border_color(p.border_strong)
                                        .hover(|s| s.bg(p.row_hover))
                                        .on_click(move |_, _, _| {
                                            reveal_in_finder(&path);
                                        })
                                        .child(ic("folder-open", px(12.5), p.text_secondary))
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text)
                                                .child("在访达中打开"),
                                        ),
                                ),
                        ),
                );
            }
        }
        list
    }

    fn render_center_list(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        if self.active_tab == NavTab::Insights {
            return self.render_insights_view(p).into_any_element();
        }

        if self.report.is_none() {
            let (done, total, label) = match &self.scan_state {
                ScanState::Scanning {
                    done,
                    total,
                    current_label,
                } => (*done, *total, current_label.clone()),
                ScanState::Ready { .. } => (0, 0, String::new()),
            };
            let frac = if total > 0 {
                (done as f32 / total as f32).clamp(0.04, 1.0)
            } else {
                0.12
            };
            return div()
                .w_full()
                .py(px(64.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .child(
                    div()
                        .size(px(46.))
                        .rounded(px(13.))
                        .bg(p.accent_soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(ic("hard-drive", px(22.), p.accent)),
                )
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child("正在分析 APFS 独占空间与安全状态…"),
                )
                .child(
                    div()
                        .w(px(280.))
                        .h(px(6.))
                        .rounded(px(999.))
                        .bg(p.surface_muted)
                        .overflow_hidden()
                        .child(div().h_full().w(relative(frac)).bg(p.accent)),
                )
                .child(
                    div()
                        .max_w(px(420.))
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(p.text_tertiary)
                        .child(if total > 0 {
                            format!("{done} / {total} · {label}")
                        } else {
                            "只读取元数据，不会修改或删除任何文件".to_string()
                        }),
                )
                .into_any_element();
        }

        let (cleanable, protected) = self.visible_candidates();
        let mut content = div().flex().flex_col().gap(px(12.)).pb(px(24.));

        // Opt-in deep scan prompt when viewing "更多可选项" without deep scan enabled
        if self.active_tab == NavTab::OptIn && !self.include_deep_opt_in {
            content = content.child(
                div()
                    .p(px(12.))
                    .rounded(px(10.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(9.))
                            .child(ic("layers", px(15.), p.text_secondary))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("默认未扫描 node_modules 与 *.noindex 临时沙盒"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_secondary)
                                            .child("如需排查陈旧依赖或临时沙盒（同样受完整 Git/密钥/Worktree 硬锁保护），可按需展开深度扫描"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("enable-deep-opt-in")
                            .cursor_pointer()
                            .flex_shrink_0()
                            .px(px(11.))
                            .py(px(6.))
                            .rounded(px(7.))
                            .bg(p.accent_soft)
                            .border_1()
                            .border_color(p.accent.opacity(0.3))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.accent_text)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.include_deep_opt_in = true;
                                this.start_scan(cx);
                            }))
                            .child("开启深度扫描"),
                    ),
            );
        }

        // Clone Family banners relevant to current tab
        if let Some(report) = &self.report {
            let visible_ids: FxHashSet<usize> = cleanable.iter().map(|c| c.id).collect();
            for fam in &report.clone_families {
                if !fam.member_ids.iter().any(|id| visible_ids.contains(id)) {
                    continue;
                }
                let all_checked = fam
                    .member_ids
                    .iter()
                    .all(|id| self.selected_ids.contains(id));
                let fam_clone = fam.clone();
                content = content.child(
                    div()
                        .p(px(12.))
                        .rounded(px(10.))
                        .bg(p.synergy_soft)
                        .border_1()
                        .border_color(p.synergy.opacity(0.28))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(9.))
                                .min_w_0()
                                .child(ic("zap", px(15.), p.synergy))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .child(fam.title.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(p.text_secondary)
                                                .child(format!(
                                                    "这些目录共享 APFS 克隆块，单删无法腾空；一起删共腾出 {}（额外解锁 +{}）",
                                                    format_bytes(fam.combined_stats.reclaimable_bytes),
                                                    format_bytes(fam.synergy_bytes)
                                                )),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("fam-toggle-{}", fam.id)))
                                .cursor_pointer()
                                .flex_shrink_0()
                                .px(px(10.))
                                .py(px(5.5))
                                .rounded(px(7.))
                                .bg(if all_checked { p.surface } else { p.synergy })
                                .border_1()
                                .border_color(p.synergy.opacity(0.4))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if all_checked { p.synergy } else { p.on_solid })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_clone_family(&fam_clone, cx);
                                }))
                                .child(if all_checked {
                                    "取消此家族"
                                } else {
                                    "一键全选家族"
                                }),
                        ),
                );
            }
        }

        // Cleanable section
        if cleanable.is_empty() {
            content = content.child(
                div()
                    .p(px(28.))
                    .rounded(px(11.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.))
                    .child(ic("circle-check", px(22.), p.safe))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child("当前分类暂无待清理的大块缓存"),
                    )
                    .child(div().text_size(px(11.5)).text_color(p.text_tertiary).child(
                        if self.big_only {
                            "可点击右上角切换「显示全部大小」或查看下方已自动保护条目"
                        } else {
                            "你的磁盘在这里非常干净"
                        },
                    )),
            );
        } else {
            let mut card = div()
                .rounded(px(11.))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .overflow_hidden()
                .flex()
                .flex_col();

            for (idx, c) in cleanable.iter().enumerate() {
                if idx > 0 {
                    card = card.child(hairline(p));
                }
                card = card.child(self.render_cleanable_row(c, p, cx));
            }
            content = content.child(card);
        }

        // Protected section (collapsible, NO checkboxes!)
        if !protected.is_empty() {
            let mut section = div().flex().flex_col().gap(px(8.)).child(
                div()
                    .id("toggle-protected-sec")
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(4.))
                    .py(px(2.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_protected = !this.show_protected;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(ic(
                                if self.show_protected {
                                    "chevron-down"
                                } else {
                                    "chevron-right"
                                },
                                px(14.),
                                p.text_tertiary,
                            ))
                            .child(ic("shield-check", px(14.), p.safe))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_secondary)
                                    .child(format!(
                                        "已自动保护 {} 项（不会误删）",
                                        protected.len()
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.text_tertiary)
                            .child("点击任意项查看保护原因"),
                    ),
            );

            if self.show_protected {
                let mut pcard = div()
                    .rounded(px(11.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .overflow_hidden()
                    .flex()
                    .flex_col();

                for (idx, c) in protected.iter().enumerate() {
                    if idx > 0 {
                        pcard = pcard.child(hairline(p));
                    }
                    pcard = pcard.child(self.render_protected_row(c, p, cx));
                }
                section = section.child(pcard);
            }

            content = content.child(section);
        }

        content.into_any_element()
    }

    fn render_cleanable_row(
        &self,
        c: &Candidate,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = c.id;
        let checked = self.selected_ids.contains(&id);
        let inspecting = self.inspected_id == Some(id);
        let title = candidate_display_title(c);
        let age_str = c
            .age_secs
            .map(|s| format_age_zh(Duration::from_secs(s)))
            .unwrap_or_else(|| "—".to_string());
        let is_snapshot = matches!(c.action, ActionKind::RemoveLocalSnapshot { .. });
        let size_primary = if is_snapshot {
            "释放 Purgeable".to_string()
        } else {
            format_bytes(c.stats.reclaimable_bytes)
        };
        let show_logical_sub =
            !is_snapshot && c.stats.apparent_bytes > c.stats.reclaimable_bytes + 4 * 1024 * 1024;
        let path_sub = c.path.as_ref().map(|pt| shorten_home(pt));

        let row_bg = if checked {
            p.row_checked
        } else if inspecting {
            p.row_inspect
        } else {
            transparent_black()
        };

        div()
            .id(SharedString::from(format!("row-{id}")))
            .cursor_pointer()
            .w_full()
            .px(px(14.))
            .py(px(10.5))
            .bg(row_bg)
            .border_l_2()
            .border_color(if inspecting {
                p.accent
            } else {
                transparent_black()
            })
            .hover(|s| if checked { s } else { s.bg(p.row_hover) })
            // Clicking row ONLY inspects it — never accidentally checks it!
            .on_click(cx.listener(move |this, _, _, cx| {
                this.inspected_id = Some(id);
                cx.notify();
            }))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            // Left: Explicit Checkbox + Text stack
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(11.))
                    .min_w_0()
                    .flex_1()
                    // Dedicated checkbox hit target (stops propagation)
                    .child(
                        div()
                            .id(SharedString::from(format!("chk-{id}")))
                            .cursor_pointer()
                            .p(px(4.))
                            .m(px(-4.))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.inspected_id = Some(id);
                                this.toggle_select(id, cx);
                            }))
                            .child(
                                div()
                                    .size(px(18.))
                                    .rounded(px(5.5))
                                    .border_1()
                                    .border_color(if checked { p.accent } else { p.border_strong })
                                    .bg(if checked { p.accent } else { p.surface })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(checked, |el| el.child(ic("check", px(12.), p.on_solid))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.5))
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .truncate()
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(px(4.5))
                                            .bg(p.surface_muted)
                                            .text_size(px(10.))
                                            .text_color(p.text_secondary)
                                            .child(category_badge(c.category)),
                                    )
                                    .when(!c.default_selected, |el| {
                                        el.child(
                                            div()
                                                .flex_shrink_0()
                                                .px(px(6.))
                                                .py(px(1.))
                                                .rounded(px(4.5))
                                                .bg(p.caution_soft)
                                                .text_size(px(10.))
                                                .text_color(p.caution)
                                                .child("手动确认"),
                                        )
                                    })
                                    .when(c.clone_family_id.is_some(), |el| {
                                        el.child(
                                            div()
                                                .flex_shrink_0()
                                                .px(px(6.))
                                                .py(px(1.))
                                                .rounded(px(4.5))
                                                .bg(p.synergy_soft)
                                                .text_size(px(10.))
                                                .text_color(p.synergy)
                                                .child("克隆共享"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.text_secondary)
                                    .truncate()
                                    .child(c.consequence.clone()),
                            )
                            .when_some(path_sub, |el, ps| {
                                el.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(p.text_tertiary)
                                        .truncate()
                                        .child(ps),
                                )
                            }),
                    ),
            )
            // Right: Age + Size
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .flex_shrink_0()
                    .child(
                        div()
                            .px(px(7.))
                            .py(px(2.5))
                            .rounded(px(6.))
                            .bg(p.surface_muted)
                            .text_size(px(11.))
                            .text_color(p.text_secondary)
                            .child(age_str),
                    )
                    .child(
                        div()
                            .w(px(92.))
                            .flex()
                            .flex_col()
                            .items_end()
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if checked { p.accent_text } else { p.text })
                                    .child(size_primary),
                            )
                            .when(show_logical_sub, |el| {
                                el.child(
                                    div().text_size(px(10.)).text_color(p.text_tertiary).child(
                                        format!("逻辑 {}", format_bytes(c.stats.apparent_bytes)),
                                    ),
                                )
                            }),
                    ),
            )
    }

    fn render_protected_row(
        &self,
        c: &Candidate,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = c.id;
        let inspecting = self.inspected_id == Some(id);
        let reason_raw = c.protected_reason.as_deref().unwrap_or("protected");
        let reason_zh = localize_protection_reason(reason_raw);
        let is_hard = c.hard_protected;

        div()
            .id(SharedString::from(format!("prow-{id}")))
            .cursor_pointer()
            .w_full()
            .px(px(14.))
            .py(px(9.5))
            .bg(if inspecting {
                p.row_inspect
            } else {
                transparent_black()
            })
            .border_l_2()
            .border_color(if inspecting {
                p.safe
            } else {
                transparent_black()
            })
            .hover(|s| s.bg(p.row_hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.inspected_id = Some(id);
                cx.notify();
            }))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .size(px(22.))
                            .rounded(px(6.))
                            .bg(if is_hard { p.safe_soft } else { p.caution_soft })
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .child(ic(
                                if is_hard { "lock" } else { "clock" },
                                px(12.),
                                if is_hard { p.safe } else { p.caution },
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_secondary)
                                    .truncate()
                                    .child(candidate_display_title(c)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(if is_hard { p.safe } else { p.caution })
                                    .truncate()
                                    .child(reason_zh),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(12.))
                    .text_color(p.text_tertiary)
                    .child(format_bytes(c.stats.apparent_bytes)),
            )
    }

    fn render_inspector(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let inspected = self.report.as_ref().and_then(|r| {
            self.inspected_id
                .and_then(|id| r.candidates.iter().find(|c| c.id == id))
        });

        let inner = match inspected {
            None => self.render_inspector_empty(p).into_any_element(),
            Some(c) => self.render_inspector_item(c, p, cx).into_any_element(),
        };

        div()
            .w(px(322.))
            .flex_shrink_0()
            .h_full()
            .bg(p.surface)
            .border_l_1()
            .border_color(p.border)
            .flex()
            .flex_col()
            .child(
                div()
                    .id("inspector-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .vertical_scrollbar(&self.inspector_scroll)
                    .p(px(16.))
                    .child(inner),
            )
    }

    fn render_inspector_empty(&self, p: &Palette) -> impl IntoElement {
        let ex_count = self.cfg.exclude_paths.len();
        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(
                div()
                    .pt(px(16.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .size(px(40.))
                            .rounded(px(12.))
                            .bg(p.accent_soft)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(ic("shield-check", px(20.), p.accent)),
                    )
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child("安全检查器"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_secondary)
                            .text_center()
                            .child(
                                "点击左侧任意条目查看 APFS 克隆空间、路径详情与 6 层防误删检查。",
                            ),
                    ),
            )
            .child(hairline(p))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_tertiary)
                            .child("当前防误删策略"),
                    )
                    .child(self.stat_row(p, "活跃保护窗口", self.cfg.min_age.clone()))
                    .child(self.stat_row(
                        p,
                        "大块过滤阈值",
                        if self.big_only {
                            self.cfg.min_size.clone()
                        } else {
                            "全部大小".to_string()
                        },
                    ))
                    .child(self.stat_row(
                        p,
                        "更新沙箱保留",
                        format!("最新 {} 份", self.cfg.keep_updates),
                    ))
                    .child(self.stat_row(
                        p,
                        "数据库自动备份",
                        format!("最新 {} 份", self.cfg.keep_backups),
                    ))
                    .child(self.stat_row(p, "永久排除路径", format!("{ex_count} 条"))),
            )
    }

    fn stat_row(&self, p: &Palette, k: &'static str, v: String) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .justify_between()
            .py(px(3.))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.text_secondary)
                    .child(k),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text)
                    .child(v),
            )
    }

    fn render_inspector_item(
        &self,
        c: &Candidate,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = c.id;
        let is_hard = c.hard_protected;
        let is_soft_guarded = !is_hard && c.protected_reason.is_some();
        let is_unlocked = self.soft_unlocked_ids.contains(&id);
        let copied = self
            .copied_path_until
            .is_some_and(|until| Instant::now() < until);

        let audit_item = |ok: bool, label: &'static str, note: String| {
            div()
                .flex()
                .items_start()
                .gap(px(7.))
                .child(div().pt(px(2.)).child(ic(
                    if ok { "circle-check" } else { "shield-alert" },
                    px(13.),
                    if ok { p.safe } else { p.danger },
                )))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text)
                                .child(label),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(if ok { p.text_tertiary } else { p.danger })
                                .child(note),
                        ),
                )
        };

        let git_ok = !c
            .protected_reason
            .as_deref()
            .is_some_and(|r| r.contains("git") || r.contains("unpushed") || r.contains("worktree"));
        let secret_ok = !c
            .protected_reason
            .as_deref()
            .is_some_and(|r| r.contains("sensitive") || r.contains("artifact"));
        let mount_ok = !c.protected_reason.as_deref().is_some_and(|r| {
            r.contains("mounted volume")
                || r.contains("owner hold")
                || r.contains("open file")
                || r.contains("active shell")
        });

        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(14.))
            // Header
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(5.))
                                    .bg(p.accent_soft)
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.accent_text)
                                    .child(category_badge(c.category)),
                            )
                            .when(is_hard, |el| {
                                el.child(
                                    div()
                                        .px(px(7.))
                                        .py(px(2.))
                                        .rounded(px(5.))
                                        .bg(p.safe_soft)
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.safe)
                                        .child("硬锁定保护"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(15.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text)
                            .child(candidate_display_title(c)),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(17.))
                            .text_color(p.text_secondary)
                            .child(c.consequence.clone()),
                    ),
            );

        // Full path + Finder / Copy buttons
        if let Some(path) = &c.path {
            let p_open = path.clone();
            let p_copy = path.to_string_lossy().to_string();
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .p(px(9.))
                            .rounded(px(8.))
                            .bg(p.surface_muted)
                            .border_1()
                            .border_color(p.border)
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(p.text_secondary)
                            .child(shorten_home(path)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .id("insp-finder")
                                    .cursor_pointer()
                                    .flex_1()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(5.))
                                    .py(px(6.5))
                                    .rounded(px(7.))
                                    .bg(p.surface_muted)
                                    .border_1()
                                    .border_color(p.border_strong)
                                    .hover(|s| s.bg(p.row_hover))
                                    .on_click(move |_, _, _| reveal_in_finder(&p_open))
                                    .child(ic("folder-open", px(12.5), p.text_secondary))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text)
                                            .child("访达打开"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("insp-copy")
                                    .cursor_pointer()
                                    .flex_1()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(5.))
                                    .py(px(6.5))
                                    .rounded(px(7.))
                                    .bg(p.surface_muted)
                                    .border_1()
                                    .border_color(p.border_strong)
                                    .hover(|s| s.bg(p.row_hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            p_copy.clone(),
                                        ));
                                        this.copied_path_until =
                                            Some(Instant::now() + Duration::from_secs(2));
                                        cx.notify();
                                    }))
                                    .child(ic(
                                        if copied { "check" } else { "copy" },
                                        px(12.5),
                                        if copied { p.safe } else { p.text_secondary },
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if copied { p.safe } else { p.text })
                                            .child(if copied {
                                                "已复制"
                                            } else {
                                                "复制路径"
                                            }),
                                    ),
                            ),
                    ),
            );
        }

        // APFS 2x2 Space Breakdown Card
        let stat_tile = |label: &'static str, value: String, accent: bool| {
            div()
                .flex_1()
                .p(px(9.))
                .rounded(px(8.))
                .bg(p.surface_muted)
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(p.text_tertiary)
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if accent { p.accent_text } else { p.text })
                        .child(value),
                )
        };

        col = col.child(
            div()
                .flex()
                .flex_col()
                .gap(px(7.))
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_tertiary)
                        .child("APFS 空间剖析"),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(7.))
                        .child(stat_tile(
                            "单删可腾出",
                            format_bytes(c.stats.reclaimable_bytes),
                            true,
                        ))
                        .child(stat_tile(
                            "逻辑大小",
                            format_bytes(c.stats.apparent_bytes),
                            false,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(7.))
                        .child(stat_tile(
                            "克隆共享块",
                            format_bytes(c.stats.shared_bytes),
                            false,
                        ))
                        .child(stat_tile(
                            "闲置时长",
                            c.age_secs
                                .map(|s| format_age_zh(Duration::from_secs(s)))
                                .unwrap_or_else(|| "—".to_string()),
                            false,
                        )),
                ),
        );

        // Protection explanation banner if protected
        if let Some(reason) = &c.protected_reason {
            let zh = localize_protection_reason(reason);
            col = col.child(
                div()
                    .p(px(11.))
                    .rounded(px(9.))
                    .bg(if is_hard { p.safe_soft } else { p.caution_soft })
                    .border_1()
                    .border_color(if is_hard {
                        p.safe.opacity(0.3)
                    } else {
                        p.caution.opacity(0.35)
                    })
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(ic(
                                if is_hard { "lock" } else { "triangle-alert" },
                                px(13.5),
                                if is_hard { p.safe } else { p.caution },
                            ))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if is_hard { p.safe } else { p.caution })
                                    .child(if is_hard {
                                        "安全引擎已硬锁定"
                                    } else {
                                        "处于活跃保护护栏"
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .line_height(px(16.))
                            .text_color(p.text)
                            .child(zh),
                    )
                    .when(is_soft_guarded, |el| {
                        el.child(
                            div()
                                .id("insp-soft-unlock")
                                .cursor_pointer()
                                .mt(px(2.))
                                .py(px(5.5))
                                .px(px(9.))
                                .rounded(px(6.5))
                                .bg(p.surface)
                                .border_1()
                                .border_color(p.caution.opacity(0.4))
                                .hover(|s| s.bg(p.row_hover))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.caution)
                                .text_center()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.soft_unlocked_ids.remove(&id) {
                                        this.soft_unlocked_ids.insert(id);
                                    } else {
                                        this.selected_ids.remove(&id);
                                    }
                                    cx.notify();
                                }))
                                .child(if is_unlocked {
                                    "恢复活跃时间保护"
                                } else {
                                    "我确认不再使用，临时解除时间锁"
                                }),
                        )
                    }),
            );
        }

        // Safety Audit Checklist
        col = col.child(
            div()
                .p(px(11.))
                .rounded(px(9.))
                .bg(p.surface_muted)
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_tertiary)
                        .child("安全审计清单"),
                )
                .child(audit_item(
                    git_ok,
                    "Git 仓库与外部 Worktree",
                    if git_ok {
                        "无未提交改动、无游离未推提交、无外部依赖".to_string()
                    } else {
                        "检测到活跃 Git/Worktree，已阻止清理".to_string()
                    },
                ))
                .child(audit_item(
                    secret_ok,
                    "密钥凭据与签名安装包",
                    if secret_ok {
                        if matches!(c.category, Category::Simulators) {
                            "模拟器测试沙盒，不涉及项目源码与签名私钥".to_string()
                        } else {
                            "未触发敏感文件或已签名发布产物锁定".to_string()
                        }
                    } else {
                        "检测到敏感文件或已签名产物，已硬锁定".to_string()
                    },
                ))
                .child(audit_item(
                    mount_ok,
                    "挂载卷与进程持有锁",
                    if mount_ok {
                        "无跨设备挂载点与 .hold 标记".to_string()
                    } else {
                        "检测到挂载卷或活跃锁，严禁删除".to_string()
                    },
                )),
        );

        // Permanent Exclude button
        if let Some(path) = &c.path {
            let ex_path = path.clone();
            col = col.child(
                div()
                    .id("insp-exclude-btn")
                    .cursor_pointer()
                    .w_full()
                    .py(px(8.))
                    .px(px(12.))
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .hover(|s| s.bg(p.row_hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(6.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.add_to_exclude(ex_path.clone(), cx);
                    }))
                    .child(ic("ban", px(13.), p.text_secondary))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child("永久加入排除清单"),
                    ),
            );
        }

        col
    }

    fn render_bottom_dock(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let (sel_count, sel_bytes, sel_synergy, mixed_snapshots) = self.selected_metrics();
        let can_clean =
            sel_count > 0 && !mixed_snapshots && !self.is_cleaning && self.pending_undo.is_none();

        div()
            .w_full()
            .h(px(60.))
            .flex_shrink_0()
            .px(px(18.))
            .bg(p.surface)
            .border_t_1()
            .border_color(p.border)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            // Left: Delete Mode segmented toggle
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .p(px(2.5))
                            .rounded(px(8.))
                            .bg(p.surface_muted)
                            .border_1()
                            .border_color(p.border)
                            .child(
                                div()
                                    .id("mode-undo")
                                    .cursor_pointer()
                                    .px(px(10.))
                                    .py(px(4.5))
                                    .rounded(px(6.))
                                    .bg(if self.delete_mode == DeleteMode::TwoStepUndo {
                                        p.surface
                                    } else {
                                        transparent_black()
                                    })
                                    .text_size(px(11.5))
                                    .font_weight(if self.delete_mode == DeleteMode::TwoStepUndo {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if self.delete_mode == DeleteMode::TwoStepUndo {
                                        p.text
                                    } else {
                                        p.text_secondary
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.delete_mode = DeleteMode::TwoStepUndo;
                                        cx.notify();
                                    }))
                                    .child("两步安全删除（10秒可撤销）"),
                            )
                            .child(
                                div()
                                    .id("mode-trash")
                                    .cursor_pointer()
                                    .px(px(10.))
                                    .py(px(4.5))
                                    .rounded(px(6.))
                                    .bg(if self.delete_mode == DeleteMode::Trash {
                                        p.surface
                                    } else {
                                        transparent_black()
                                    })
                                    .text_size(px(11.5))
                                    .font_weight(if self.delete_mode == DeleteMode::Trash {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if self.delete_mode == DeleteMode::Trash {
                                        p.text
                                    } else {
                                        p.text_secondary
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.delete_mode = DeleteMode::Trash;
                                        cx.notify();
                                    }))
                                    .child("移入废纸篓"),
                            ),
                    )
                    .when(mixed_snapshots, |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .px(px(9.))
                                .py(px(4.))
                                .rounded(px(6.))
                                .bg(p.caution_soft)
                                .child(ic("triangle-alert", px(12.5), p.caution))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(p.caution)
                                        .child("本地快照需单独分批清理，不能与文件同批删除"),
                                ),
                        )
                    }),
            )
            // Right: Selected count + Primary Clean button (Cobalt Blue — NEVER Red before confirm!)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_end()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if sel_count > 0 {
                                        p.text
                                    } else {
                                        p.text_tertiary
                                    })
                                    .child(if sel_count > 0 {
                                        format!(
                                            "已选 {sel_count} 项 · 预计腾出 {}",
                                            format_bytes(sel_bytes)
                                        )
                                    } else {
                                        "默认 0 勾选 · 请手动选择要清理的条目".to_string()
                                    }),
                            )
                            .when(sel_synergy >= 1024 * 1024, |el| {
                                el.child(div().text_size(px(10.5)).text_color(p.synergy).child(
                                    format!(
                                        "包含 +{} APFS 克隆协同释放",
                                        format_bytes(sel_synergy)
                                    ),
                                ))
                            }),
                    )
                    .child(
                        div()
                            .id("clean-action-btn")
                            .when(can_clean, |el| el.cursor_pointer())
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(16.))
                            .py(px(8.5))
                            .rounded(px(9.))
                            .border_1()
                            .border_color(if can_clean { p.accent } else { p.border })
                            .bg(if can_clean { p.accent } else { p.surface_muted })
                            .hover(|s| if can_clean { s.opacity(0.92) } else { s })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if can_clean {
                                    this.confirm_open = true;
                                    cx.notify();
                                }
                            }))
                            .child(ic(
                                "trash-2",
                                px(14.),
                                if can_clean {
                                    p.on_solid
                                } else {
                                    p.text_tertiary
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if can_clean {
                                        p.on_solid
                                    } else {
                                        p.text_tertiary
                                    })
                                    .child(if self.is_cleaning {
                                        "正在安全清理…"
                                    } else {
                                        "清理已选项"
                                    }),
                            ),
                    ),
            )
    }

    fn render_undo_banner(&self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.pending_undo.as_ref()?;
        let secs = pending.remaining_ms.div_ceil(1000);
        let progress =
            (pending.remaining_ms as f32 / (UNDO_WINDOW_SECS * 1000) as f32).clamp(0.0, 1.0);

        Some(
            div()
                .absolute()
                .bottom(px(74.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .w(px(560.))
                        .rounded(px(12.))
                        .bg(p.toast_bg)
                        .border_1()
                        .border_color(rgba(0xFFFFFF24))
                        .shadow_lg()
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .px(px(16.))
                                .py(px(12.))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(10.))
                                        .child(ic("rotate-ccw", px(16.), p.accent))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.))
                                                .child(
                                                    div()
                                                        .text_size(px(13.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(p.toast_text)
                                                        .child(format!(
                                                            "已安全移出 {} 项（预计释放 {}）",
                                                            pending.item_count,
                                                            format_bytes(pending.estimated_reclaimable)
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.5))
                                                        .text_color(p.toast_subtext)
                                                        .child(format!(
                                                            "还剩 {secs} 秒后彻底释放磁盘空间，随时可一键无损恢复"
                                                        )),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .id("undo-restore-btn")
                                                .cursor_pointer()
                                                .px(px(12.))
                                                .py(px(6.))
                                                .rounded(px(7.))
                                                .bg(p.accent)
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.on_solid)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.cancel_and_undo_staged(cx);
                                                }))
                                                .child("撤销恢复"),
                                        )
                                        .child(
                                            div()
                                                .id("undo-commit-now-btn")
                                                .cursor_pointer()
                                                .px(px(10.))
                                                .py(px(6.))
                                                .rounded(px(7.))
                                                .bg(rgba(0xFFFFFF18))
                                                .text_size(px(11.5))
                                                .text_color(p.toast_text)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.commit_pending_undo(cx);
                                                }))
                                                .child("立即清除"),
                                        ),
                                ),
                        )
                        // Countdown progress bar
                        .child(
                            div()
                                .w_full()
                                .h(px(3.))
                                .bg(rgba(0xFFFFFF18))
                                .child(div().h_full().w(relative(progress)).bg(p.accent)),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_toast(&self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.pending_undo.is_some() {
            return None;
        }
        let toast = self.toast.as_ref()?;
        Some(
            div()
                .absolute()
                .bottom(px(74.))
                .right(px(20.))
                .child(
                    div()
                        .max_w(px(420.))
                        .px(px(14.))
                        .py(px(11.))
                        .rounded(px(11.))
                        .bg(p.toast_bg)
                        .border_1()
                        .border_color(rgba(0xFFFFFF20))
                        .shadow_lg()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex()
                                .items_start()
                                .gap(px(9.))
                                .child(div().pt(px(2.)).child(ic(
                                    if toast.is_error {
                                        "shield-alert"
                                    } else {
                                        "circle-check"
                                    },
                                    px(15.),
                                    if toast.is_error { p.danger } else { p.safe },
                                )))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.toast_text)
                                                .child(toast.title.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(p.toast_subtext)
                                                .child(toast.detail.clone()),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("toast-close")
                                .cursor_pointer()
                                .p(px(2.))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toast = None;
                                    cx.notify();
                                }))
                                .child(ic("x", px(13.), p.toast_subtext)),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_confirm_modal(&self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.confirm_open {
            return None;
        }
        let items = self.selected_candidates();
        let (count, est_bytes, _, _) = self.selected_metrics();
        let is_trash = self.delete_mode == DeleteMode::Trash;

        let mut preview = div()
            .rounded(px(9.))
            .bg(p.surface_muted)
            .border_1()
            .border_color(p.border)
            .p(px(10.))
            .flex()
            .flex_col()
            .gap(px(6.));

        for c in items.iter().take(7) {
            preview = preview.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text)
                            .truncate()
                            .child(candidate_display_title(c)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_secondary)
                            .child(format_bytes(c.stats.reclaimable_bytes)),
                    ),
            );
        }
        if items.len() > 7 {
            preview = preview.child(
                div()
                    .text_size(px(11.))
                    .text_color(p.text_tertiary)
                    .child(format!("… 以及另外 {} 项", items.len() - 7)),
            );
        }

        Some(
            div()
                .id("confirm-backdrop")
                .absolute()
                .inset_0()
                .bg(p.backdrop)
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.confirm_open = false;
                    cx.notify();
                }))
                .child(
                    div()
                        .id("confirm-sheet")
                        .w(px(470.))
                        .p(px(22.))
                        .rounded(px(15.))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border_strong)
                        .shadow_lg()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .flex()
                        .flex_col()
                        .gap(px(14.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .size(px(34.))
                                        .rounded(px(10.))
                                        .bg(if is_trash { p.accent_soft } else { p.danger_soft })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(ic(
                                            if is_trash { "trash-2" } else { "shield-alert" },
                                            px(17.),
                                            if is_trash { p.accent } else { p.danger },
                                        )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.))
                                        .child(
                                            div()
                                                .text_size(px(15.5))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(p.text)
                                                .child(if is_trash {
                                                    format!("确认将 {count} 项移入废纸篓？")
                                                } else {
                                                    format!(
                                                        "确认清理 {count} 项（预计腾出 {}）？",
                                                        format_bytes(est_bytes)
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(p.text_secondary)
                                                .child(if is_trash {
                                                    "稍后可在系统废纸篓中还原或清空"
                                                } else {
                                                    "每项执行前都会重新校验 Git、进程与挂载点，并提供 10 秒一键撤销"
                                                }),
                                        ),
                                ),
                        )
                        .child(preview)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap(px(10.))
                                .pt(px(4.))
                                .child(
                                    div()
                                        .id("confirm-cancel")
                                        .cursor_pointer()
                                        .px(px(16.))
                                        .py(px(8.))
                                        .rounded(px(8.))
                                        .bg(p.surface_muted)
                                        .border_1()
                                        .border_color(p.border_strong)
                                        .hover(|s| s.bg(p.row_hover))
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_open = false;
                                            cx.notify();
                                        }))
                                        .child("取消"),
                                )
                                .child(
                                    div()
                                        .id("confirm-go")
                                        .cursor_pointer()
                                        .px(px(18.))
                                        .py(px(8.))
                                        .rounded(px(8.))
                                        .bg(if is_trash { p.accent } else { p.danger })
                                        .hover(|s| s.opacity(0.92))
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.on_solid)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.execute_confirmed_clean(cx);
                                        }))
                                        .child(if is_trash { "确认移入废纸篓" } else { "确认清理" }),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

fn matches_query(c: &Candidate, q: &str) -> bool {
    c.label.to_lowercase().contains(q)
        || c.consequence.to_lowercase().contains(q)
        || c.path
            .as_ref()
            .is_some_and(|p| p.to_string_lossy().to_lowercase().contains(q))
        || c.protected_reason.as_deref().is_some_and(|r| {
            r.to_lowercase().contains(q) || localize_protection_reason(r).to_lowercase().contains(q)
        })
}

impl Render for TaroCleanApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_mode(self.dark_mode);

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(p.canvas)
            .text_color(p.text)
            .on_action(cx.listener(|this, _: &Rescan, _, cx| {
                if !matches!(this.scan_state, ScanState::Scanning { .. }) {
                    this.start_scan(cx);
                }
            }))
            // Custom transparent macOS Titlebar
            .child(self.render_titlebar(&p, cx))
            // 3-Column Master-Detail Body
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .child(self.render_sidebar(&p, cx))
                    // Center Workspace
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .gap(px(12.))
                            .p(px(16.))
                            .pb(px(0.))
                            .child(self.render_hero_strip(&p))
                            .child(self.render_toolbar(&p, cx))
                            .child(
                                div()
                                    .id("center-list-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .vertical_scrollbar(&self.list_scroll)
                                    .pr(px(6.))
                                    .child(self.render_center_list(&p, cx)),
                            ),
                    )
                    // Right Inspector Drawer
                    .when(self.active_tab != NavTab::Insights, |el| {
                        el.child(self.render_inspector(&p, cx))
                    }),
            )
            // Bottom Action Dock
            .child(self.render_bottom_dock(&p, cx))
            // Floating 10s Undo Countdown Banner
            .children(self.render_undo_banner(&p, cx))
            // Floating Result Toast
            .children(self.render_toast(&p, cx))
            // Explicit Confirmation Modal Sheet
            .children(self.render_confirm_modal(&p, cx))
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(|cx| {
            gpui_kit::init(cx);
            cx.activate(true);

            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.bind_keys([
                KeyBinding::new("cmd-q", Quit, None),
                KeyBinding::new("cmd-r", Rescan, None),
            ]);
            cx.set_menus(vec![Menu {
                name: "TaroClean".into(),
                items: vec![
                    MenuItem::action("重新扫描", Rescan),
                    MenuItem::separator(),
                    MenuItem::action("退出 TaroClean", Quit),
                ],
                disabled: false,
            }]);

            let bounds = Bounds::centered(None, size(px(1240.), px(790.)), cx);
            let window_opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(980.), px(640.))),
                window_background: WindowBackgroundAppearance::Blurred,
                titlebar: Some(TitlebarOptions {
                    title: Some("TaroClean".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(14.), px(15.))),
                }),
                ..Default::default()
            };

            gpui_kit::open_window(window_opts, cx, |window, cx| {
                cx.new(|cx| TaroCleanApp::new(window, cx))
            })
            .detach_and_log_err(cx);
        });
}
