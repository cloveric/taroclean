use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, Gauge, Padding, Paragraph, Row, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Table, TableState, Tabs, Wrap,
};
use ratatui::{Frame, Terminal};
use std::collections::HashSet;
use std::io;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};
use taroclean_core::apfs::{SpaceStats, VolumeSpace, volume_space};
use taroclean_core::cleaner::{CleanProgressEvent, execute_clean_batch, validate_batch_isolation};
use taroclean_core::config::{Config, home_dir};
use taroclean_core::format::{
    format_age, format_bytes, format_bytes_signed, format_count, shorten_home,
};
use taroclean_core::scanner::{
    Candidate, Category, ScanOptions, ScanReport, combine_candidates, run_scan,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortBy {
    Reclaimable,
    Apparent,
    Age,
    Name,
}

impl SortBy {
    fn next(self) -> Self {
        match self {
            SortBy::Reclaimable => SortBy::Apparent,
            SortBy::Apparent => SortBy::Age,
            SortBy::Age => SortBy::Name,
            SortBy::Name => SortBy::Reclaimable,
        }
    }

    fn label(self) -> &'static str {
        match self {
            SortBy::Reclaimable => "Reclaimable",
            SortBy::Apparent => "Apparent",
            SortBy::Age => "Age",
            SortBy::Name => "Name",
        }
    }
}

enum AppMode {
    Scanning {
        rx: Receiver<ScanReport>,
        started: Instant,
        tick: usize,
    },
    Browse,
    Confirm,
    Cleaning {
        rx: Receiver<CleanProgressEvent>,
        total: usize,
        done: usize,
        succeeded: usize,
        skipped: usize,
        failed: usize,
        current_label: String,
        before_avail: Option<u64>,
        estimated_bytes: u64,
        tick: usize,
    },
    Summary {
        total: usize,
        succeeded: usize,
        skipped: usize,
        failed: Vec<(String, String)>,
        estimated_bytes: u64,
        before_avail: Option<u64>,
        after_avail: Option<u64>,
    },
}

struct TuiApp {
    cfg: Config,
    scan_opts: ScanOptions,
    use_trash: bool,
    mode: AppMode,
    report: Option<ScanReport>,
    disk: Option<VolumeSpace>,
    selected_ids: HashSet<usize>,
    sel_combined: SpaceStats,
    sel_synergy: u64,
    tab_categories: Vec<Category>,
    default_min_size: u64,
    active_tab: usize,
    show_protected: bool,
    sort_by: SortBy,
    search_active: bool,
    search_query: String,
    table_state: TableState,
    toast: Option<(String, Instant)>,
    should_quit: bool,
}

impl TuiApp {
    fn new(cfg: Config, mut scan_opts: ScanOptions, use_trash: bool) -> Self {
        scan_opts.show_progress = false;
        let disk = volume_space(&home_dir());
        let tab_categories = scan_opts.categories.clone();
        let default_min_size = if scan_opts.min_size_bytes > 0 {
            scan_opts.min_size_bytes
        } else {
            100 * 1024 * 1024
        };
        let mut app = Self {
            cfg,
            scan_opts,
            use_trash,
            mode: AppMode::Browse,
            report: None,
            disk,
            selected_ids: HashSet::new(),
            sel_combined: SpaceStats::default(),
            sel_synergy: 0,
            tab_categories,
            default_min_size,
            active_tab: 0,
            show_protected: true,
            sort_by: SortBy::Reclaimable,
            search_active: false,
            search_query: String::new(),
            table_state: TableState::default(),
            toast: None,
            should_quit: false,
        };
        app.start_scan();
        app
    }

    fn start_scan(&mut self) {
        let cfg = self.cfg.clone();
        let opts = self.scan_opts.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let report = run_scan(&cfg, &opts);
            let _ = tx.send(report);
        });
        self.mode = AppMode::Scanning {
            rx,
            started: Instant::now(),
            tick: 0,
        };
    }

    fn apply_report(&mut self, report: ScanReport) {
        self.selected_ids.clear();
        self.disk = volume_space(&home_dir());
        self.report = Some(report);
        self.recompute_selection_stats();
        self.table_state.select(Some(0));
        self.mode = AppMode::Browse;
    }

    fn recompute_selection_stats(&mut self) {
        let Some(report) = &self.report else {
            self.sel_combined = SpaceStats::default();
            self.sel_synergy = 0;
            return;
        };
        let (combined, _, synergy) = combine_candidates(
            report
                .candidates
                .iter()
                .filter(|c| self.selected_ids.contains(&c.id)),
        );
        self.sel_combined = combined;
        self.sel_synergy = synergy;
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn visible_candidates(&self) -> Vec<&Candidate> {
        let Some(report) = &self.report else {
            return Vec::new();
        };
        let tab_cat = if self.active_tab == 0 {
            None
        } else {
            self.tab_categories.get(self.active_tab - 1).copied()
        };
        let needle = self.search_query.trim().to_ascii_lowercase();

        let mut list: Vec<&Candidate> = report
            .candidates
            .iter()
            .filter(|c| {
                if let Some(cat) = tab_cat
                    && c.category != cat
                {
                    return false;
                }
                if !self.show_protected && !c.is_cleanable() {
                    return false;
                }
                if !needle.is_empty() {
                    let in_label = c.label.to_ascii_lowercase().contains(&needle);
                    let in_cat = c.category.label().contains(&needle);
                    let in_prot = c
                        .protected_reason
                        .as_deref()
                        .is_some_and(|r| r.to_ascii_lowercase().contains(&needle));
                    let in_path = c.path.as_deref().is_some_and(|p| {
                        p.to_string_lossy().to_ascii_lowercase().contains(&needle)
                    });
                    if !(in_label || in_cat || in_prot || in_path) {
                        return false;
                    }
                }
                true
            })
            .collect();

        match self.sort_by {
            SortBy::Reclaimable => list.sort_by(|a, b| {
                b.stats
                    .reclaimable_bytes
                    .cmp(&a.stats.reclaimable_bytes)
                    .then_with(|| b.stats.apparent_bytes.cmp(&a.stats.apparent_bytes))
                    .then_with(|| a.label.cmp(&b.label))
            }),
            SortBy::Apparent => list.sort_by(|a, b| {
                b.stats
                    .apparent_bytes
                    .cmp(&a.stats.apparent_bytes)
                    .then_with(|| b.stats.reclaimable_bytes.cmp(&a.stats.reclaimable_bytes))
            }),
            SortBy::Age => list.sort_by(|a, b| {
                b.age_secs
                    .unwrap_or(0)
                    .cmp(&a.age_secs.unwrap_or(0))
                    .then_with(|| b.stats.reclaimable_bytes.cmp(&a.stats.reclaimable_bytes))
            }),
            SortBy::Name => list.sort_by(|a, b| a.label.cmp(&b.label)),
        }

        list
    }

    fn clamp_cursor(&mut self) {
        let len = self.visible_candidates().len();
        if len == 0 {
            self.table_state.select(None);
        } else {
            let cur = self.table_state.selected().unwrap_or(0);
            self.table_state.select(Some(cur.min(len - 1)));
        }
    }

    fn move_cursor(&mut self, delta: isize) {
        let len = self.visible_candidates().len();
        if len == 0 {
            self.table_state.select(None);
            return;
        }
        let cur = self.table_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, (len - 1) as isize) as usize;
        self.table_state.select(Some(next));
    }

    fn toggle_current(&mut self) {
        let visible = self.visible_candidates();
        let Some(idx) = self.table_state.selected() else {
            return;
        };
        let Some(cand) = visible.get(idx) else {
            return;
        };
        if !cand.is_cleanable() {
            let reason = cand
                .protected_reason
                .as_deref()
                .unwrap_or("protected")
                .to_string();
            let hint = if cand.hard_protected {
                format!("Hard-locked (cannot delete): {reason}")
            } else {
                format!("Soft-guarded ({reason}) — press 'u' to unlock this item if intended")
            };
            self.set_toast(hint);
            return;
        }
        let id = cand.id;
        if self.selected_ids.contains(&id) {
            self.selected_ids.remove(&id);
        } else {
            self.selected_ids.insert(id);
        }
        self.recompute_selection_stats();
    }

    fn unlock_current_soft(&mut self) {
        let visible = self.visible_candidates();
        let Some(idx) = self.table_state.selected() else {
            return;
        };
        let Some(cand) = visible.get(idx) else {
            return;
        };
        let id = cand.id;
        if cand.is_cleanable() {
            self.set_toast("Item is already unlocked (press Space to toggle)");
            return;
        }
        if cand.hard_protected {
            let reason = cand.protected_reason.as_deref().unwrap_or("hard lock");
            self.set_toast(format!(
                "Refused: hard safety lock cannot be unlocked ({reason})"
            ));
            return;
        }
        if let Some(rep) = &mut self.report
            && let Some(item) = rep.candidates.iter_mut().find(|c| c.id == id)
        {
            item.protected_reason = None;
            item.skip_min_age = true;
            item.note = Some("soft guard manually unlocked by user".to_string());
        }
        self.set_toast("Unlocked soft guard for this item — press Space to select if desired");
    }

    fn pin_exclude_current(&mut self) {
        let visible = self.visible_candidates();
        let Some(idx) = self.table_state.selected() else {
            return;
        };
        let Some(cand) = visible.get(idx) else {
            return;
        };
        let id = cand.id;
        let Some(path) = cand.path.clone() else {
            self.set_toast("Only filesystem paths can be pinned to exclude_paths");
            return;
        };
        match self.cfg.add_exclude(&path) {
            Ok(cfg_path) => {
                self.selected_ids.remove(&id);
                if let Some(rep) = &mut self.report
                    && let Some(item) = rep.candidates.iter_mut().find(|c| c.id == id)
                {
                    item.hard_protected = true;
                    item.protected_reason = Some("pinned in exclude_paths".to_string());
                }
                self.recompute_selection_stats();
                self.set_toast(format!(
                    "Pinned {} to {} (never touched in future scans)",
                    shorten_home(&path),
                    shorten_home(&cfg_path)
                ));
            }
            Err(err) => {
                self.set_toast(format!("Failed to save exclude_paths: {err}"));
            }
        }
    }

    fn select_all_visible(&mut self, enable: bool) {
        let ids: Vec<usize> = self
            .visible_candidates()
            .into_iter()
            .filter(|c| c.is_cleanable() && (!enable || c.default_selected))
            .map(|c| c.id)
            .collect();
        let count = ids.len();
        for id in ids {
            if enable {
                self.selected_ids.insert(id);
            } else {
                self.selected_ids.remove(&id);
            }
        }
        self.recompute_selection_stats();
        self.set_toast(if enable {
            format!("Selected {count} safe item(s) in current view")
        } else {
            format!("Deselected {count} item(s) in current view")
        });
    }

    fn start_cleaning(&mut self) {
        let Some(report) = &self.report else { return };
        let chosen: Vec<Candidate> = report
            .candidates
            .iter()
            .filter(|c| self.selected_ids.contains(&c.id) && c.is_cleanable())
            .cloned()
            .collect();
        if chosen.is_empty() {
            self.set_toast("No cleanable items selected");
            self.mode = AppMode::Browse;
            return;
        }
        if let Err(err) = validate_batch_isolation(&chosen) {
            self.set_toast(err.to_string());
            self.mode = AppMode::Browse;
            return;
        }
        let total = chosen.len();
        let estimated_bytes = self.sel_combined.reclaimable_bytes;
        let use_trash = self.use_trash;
        let cfg = self.cfg.clone();
        let ignore_age = self.scan_opts.ignore_age;
        let min_age = self.scan_opts.min_age;
        let before_avail = volume_space(&home_dir()).map(|v| v.available_bytes);

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = execute_clean_batch(&chosen, &cfg, use_trash, ignore_age, min_age, Some(&tx));
        });

        self.mode = AppMode::Cleaning {
            rx,
            total,
            done: 0,
            succeeded: 0,
            skipped: 0,
            failed: 0,
            current_label: "Preparing per-item TOCTOU safety verification...".to_string(),
            before_avail,
            estimated_bytes,
            tick: 0,
        };
    }

    fn poll_background(&mut self) {
        if let Some((_, ts)) = &self.toast
            && ts.elapsed() > Duration::from_secs(4)
        {
            self.toast = None;
        }

        let mut next_report: Option<ScanReport> = None;
        let mut next_summary: Option<AppMode> = None;

        match &mut self.mode {
            AppMode::Scanning { rx, tick, .. } => {
                *tick = tick.wrapping_add(1);
                if let Ok(rep) = rx.try_recv() {
                    next_report = Some(rep);
                }
            }
            AppMode::Cleaning {
                rx,
                total,
                done,
                succeeded,
                skipped,
                failed,
                current_label,
                before_avail,
                estimated_bytes,
                tick,
            } => {
                *tick = tick.wrapping_add(1);
                while let Ok(ev) = rx.try_recv() {
                    match ev {
                        CleanProgressEvent::Starting { label } => {
                            *current_label = label;
                        }
                        CleanProgressEvent::ItemDone {
                            succeeded: ok,
                            skipped: sk,
                        } => {
                            *done += 1;
                            if ok {
                                *succeeded += 1;
                            } else if sk {
                                *skipped += 1;
                            } else {
                                *failed += 1;
                            }
                        }
                        CleanProgressEvent::Finished {
                            succeeded: ok,
                            skipped: sk,
                            failed_list,
                        } => {
                            let after_avail = volume_space(&home_dir()).map(|v| v.available_bytes);
                            next_summary = Some(AppMode::Summary {
                                total: *total,
                                succeeded: ok,
                                skipped: sk,
                                failed: failed_list,
                                estimated_bytes: *estimated_bytes,
                                before_avail: *before_avail,
                                after_avail,
                            });
                            break;
                        }
                    }
                }
            }
            _ => {}
        }

        if let Some(rep) = next_report {
            self.apply_report(rep);
        }
        if let Some(summary) = next_summary {
            self.disk = volume_space(&home_dir());
            self.mode = summary;
        }
    }

    fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        if modifiers.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        match &self.mode {
            AppMode::Scanning { .. } => {
                if matches!(code, KeyCode::Char('q') | KeyCode::Esc) {
                    self.should_quit = true;
                }
            }
            AppMode::Cleaning { .. } => {}
            AppMode::Summary { .. } => match code {
                KeyCode::Char('r') => self.start_scan(),
                KeyCode::Char('q') | KeyCode::Enter | KeyCode::Esc => {
                    self.should_quit = true;
                }
                _ => {}
            },
            AppMode::Confirm => match code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.start_cleaning(),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.mode = AppMode::Browse;
                }
                KeyCode::Char('t') => {
                    self.use_trash = !self.use_trash;
                }
                _ => {}
            },
            AppMode::Browse => {
                if self.search_active {
                    match code {
                        KeyCode::Esc => {
                            self.search_active = false;
                            self.search_query.clear();
                            self.clamp_cursor();
                        }
                        KeyCode::Enter => {
                            self.search_active = false;
                        }
                        KeyCode::Backspace => {
                            self.search_query.pop();
                            self.clamp_cursor();
                        }
                        KeyCode::Char(c) => {
                            self.search_query.push(c);
                            self.clamp_cursor();
                        }
                        _ => {}
                    }
                    return;
                }

                let tab_count = self.tab_categories.len() + 1;
                match code {
                    KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
                    KeyCode::Down | KeyCode::Char('j') => self.move_cursor(1),
                    KeyCode::Up | KeyCode::Char('k') => self.move_cursor(-1),
                    KeyCode::PageDown => self.move_cursor(12),
                    KeyCode::PageUp => self.move_cursor(-12),
                    KeyCode::Home | KeyCode::Char('g') => {
                        if !self.visible_candidates().is_empty() {
                            self.table_state.select(Some(0));
                        }
                    }
                    KeyCode::End | KeyCode::Char('G') => {
                        let len = self.visible_candidates().len();
                        if len > 0 {
                            self.table_state.select(Some(len - 1));
                        }
                    }
                    KeyCode::Char(' ') => self.toggle_current(),
                    KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                        self.active_tab = (self.active_tab + 1) % tab_count;
                        self.clamp_cursor();
                    }
                    KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                        self.active_tab = (self.active_tab + tab_count - 1) % tab_count;
                        self.clamp_cursor();
                    }
                    KeyCode::Char(d @ '1'..='9') => {
                        let idx = (d as u8 - b'1') as usize;
                        if idx < tab_count {
                            self.active_tab = idx;
                            self.clamp_cursor();
                        }
                    }
                    KeyCode::Char('a') => self.select_all_visible(true),
                    KeyCode::Char('n') => self.select_all_visible(false),
                    KeyCode::Char('u') => self.unlock_current_soft(),
                    KeyCode::Char('x') => self.pin_exclude_current(),
                    KeyCode::Char('p') => {
                        self.show_protected = !self.show_protected;
                        self.clamp_cursor();
                    }
                    KeyCode::Char('s') => {
                        self.sort_by = self.sort_by.next();
                        self.clamp_cursor();
                    }
                    KeyCode::Char('t') => {
                        self.use_trash = !self.use_trash;
                    }
                    KeyCode::Char('/') => {
                        self.search_active = true;
                    }
                    KeyCode::Char('m') => {
                        if self.scan_opts.min_size_bytes > 0 {
                            self.scan_opts.min_size_bytes = 0;
                        } else {
                            self.scan_opts.min_size_bytes = self.default_min_size;
                        }
                        self.start_scan();
                    }
                    KeyCode::Char('r') => {
                        self.start_scan();
                    }
                    KeyCode::Enter | KeyCode::Char('d') => {
                        if self.selected_ids.is_empty() {
                            self.set_toast("Select at least one item with Space first");
                        } else {
                            self.mode = AppMode::Confirm;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

pub fn run_tui(cfg: Config, scan_opts: ScanOptions, use_trash: bool) -> Result<()> {
    let orig_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        orig_hook(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut app = TuiApp::new(cfg, scan_opts, use_trash);

    let run_res = loop {
        app.poll_background();
        if let Err(e) = terminal.draw(|f| draw_ui(f, &mut app)) {
            break Err(e.into());
        }
        if app.should_quit {
            break Ok(());
        }
        if event::poll(Duration::from_millis(65))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            app.handle_key(key.code, key.modifiers);
        }
    };

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    run_res
}

fn draw_ui(f: &mut Frame, app: &mut TuiApp) {
    let area = f.area();
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(2),
        ])
        .split(area);

    draw_header(f, app, outer[0]);
    draw_tabs(f, app, outer[1]);

    if let AppMode::Scanning { started, tick, .. } = &app.mode {
        draw_scanning_body(f, outer[2], *started, *tick);
    } else {
        draw_main_body(f, app, outer[2]);
    }

    draw_footer(f, app, outer[3]);

    match &app.mode {
        AppMode::Confirm => draw_confirm_modal(f, app, area),
        AppMode::Cleaning {
            total,
            done,
            succeeded,
            skipped,
            failed,
            current_label,
            tick,
            ..
        } => draw_cleaning_modal(
            f,
            area,
            *total,
            *done,
            *succeeded,
            *skipped,
            *failed,
            current_label,
            *tick,
        ),
        AppMode::Summary {
            total,
            succeeded,
            skipped,
            failed,
            estimated_bytes,
            before_avail,
            after_avail,
        } => draw_summary_modal(
            f,
            area,
            *total,
            *succeeded,
            *skipped,
            failed,
            *estimated_bytes,
            *before_avail,
            *after_avail,
        ),
        _ => {}
    }
}

fn draw_header(f: &mut Frame, app: &TuiApp, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Line::from(vec![
            Span::raw(" "),
            Span::styled(
                "taroclean",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" v{} ", env!("CARGO_PKG_VERSION")),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled("· APFS Clone-Aware ", Style::default().fg(Color::Green)),
        ]));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(30), Constraint::Length(34)])
        .split(inner);

    if let Some(vs) = app.disk {
        let total = vs.total_bytes.max(1);
        let projected_used = vs
            .used_bytes
            .saturating_sub(app.sel_combined.reclaimable_bytes);
        let ratio = (projected_used as f64 / total as f64).clamp(0.0, 1.0);
        let pct = (vs.used_bytes as f64 / total as f64) * 100.0;
        let label = if app.sel_combined.reclaimable_bytes > 0 {
            format!(
                "Disk {:.1}% used · {} free -> {} (+{})",
                pct,
                format_bytes(vs.available_bytes),
                format_bytes(
                    vs.available_bytes
                        .saturating_add(app.sel_combined.reclaimable_bytes)
                ),
                format_bytes(app.sel_combined.reclaimable_bytes),
            )
        } else {
            format!(
                "Disk {:.1}% used · {} free / {} total",
                pct,
                format_bytes(vs.available_bytes),
                format_bytes(vs.total_bytes),
            )
        };
        let gauge = Gauge::default()
            .ratio(ratio)
            .label(Span::styled(
                label,
                Style::default().add_modifier(Modifier::BOLD),
            ))
            .gauge_style(Style::default().fg(Color::Cyan).bg(Color::Rgb(35, 39, 46)));
        f.render_widget(gauge, cols[0]);
    }

    let mut badges: Vec<Span> = Vec::new();
    if app.use_trash {
        badges.push(Span::styled(
            " TRASH ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        badges.push(Span::styled(
            " RM ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(rep) = &app.report
        && !rep.active_builders.is_empty()
    {
        badges.push(Span::raw(" "));
        badges.push(Span::styled(
            format!(" {} ACTIVE ", rep.active_builders.len()),
            Style::default()
                .fg(Color::Black)
                .bg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
        ));
    }
    f.render_widget(
        Paragraph::new(Line::from(badges)).alignment(Alignment::Right),
        cols[1],
    );
}

fn draw_tabs(f: &mut Frame, app: &TuiApp, area: Rect) {
    let mut titles: Vec<Line> = Vec::with_capacity(app.tab_categories.len() + 1);
    let all_count = app.report.as_ref().map_or(0, |r| r.candidates.len());
    titles.push(Line::from(format!("1:All ({all_count})")));

    for (idx, &cat) in app.tab_categories.iter().enumerate() {
        let count = app.report.as_ref().map_or(0, |r| {
            r.candidates.iter().filter(|c| c.category == cat).count()
        });
        titles.push(Line::from(format!(
            "{}:{} ({})",
            idx + 2,
            cat.short_title(),
            count
        )));
    }

    let size_badge = if app.scan_opts.min_size_bytes > 0 {
        format!(">={}", format_bytes(app.scan_opts.min_size_bytes))
    } else {
        "All sizes".to_string()
    };
    let omitted = app
        .report
        .as_ref()
        .filter(|r| r.skipped_small_count > 0)
        .map(|r| format!(" · {} tiny omitted", r.skipped_small_count))
        .unwrap_or_default();

    let tabs = Tabs::new(titles)
        .select(app.active_tab)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    format!(
                        " Categories · Min: {size_badge}{omitted} · Sort: {} ",
                        app.sort_by.label()
                    ),
                    Style::default().fg(Color::Gray),
                )),
        )
        .style(Style::default().fg(Color::Gray))
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        )
        .divider(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));

    f.render_widget(tabs, area);
}

fn draw_scanning_body(f: &mut Frame, area: Rect, started: Instant, tick: usize) {
    const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let spinner = FRAMES[tick % FRAMES.len()];
    let elapsed = started.elapsed().as_secs_f32();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan))
        .padding(Padding::uniform(2));

    let text = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled(
                format!("{spinner} "),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "Scanning with APFS clone accounting & single-pass safety audit...",
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            format!(
                "Checking mountpoints, deep git repos, secrets, release artifacts, and open files ({elapsed:.1}s)"
            ),
            Style::default().fg(Color::DarkGray),
        )),
    ];
    f.render_widget(
        Paragraph::new(text)
            .block(block)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn draw_main_body(f: &mut Frame, app: &mut TuiApp, area: Rect) {
    let show_sidebar = area.width >= 104;
    let body_chunks = if show_sidebar {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(67), Constraint::Percentage(33)])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(100)])
            .split(area)
    };

    let left_area = body_chunks[0];
    let (search_area, table_area) = if app.search_active || !app.search_query.is_empty() {
        let parts = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(5)])
            .split(left_area);
        (Some(parts[0]), parts[1])
    } else {
        (None, left_area)
    };

    if let Some(sa) = search_area {
        let search_border = if app.search_active {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        let prompt = Paragraph::new(Line::from(vec![
            Span::styled("/ ", Style::default().fg(Color::Cyan)),
            Span::raw(&app.search_query),
        ]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(search_border))
                .title(" Filter (Enter to apply, Esc to clear) "),
        );
        f.render_widget(prompt, sa);
    }

    let visible: Vec<Candidate> = app.visible_candidates().into_iter().cloned().collect();
    let total_rows = visible.len();

    let header = Row::new(vec![
        Cell::from("Sel"),
        Cell::from("Category"),
        Cell::from(Line::from("Reclaimable").alignment(Alignment::Right)),
        Cell::from(Line::from("Apparent").alignment(Alignment::Right)),
        Cell::from(Line::from("Age").alignment(Alignment::Right)),
        Cell::from("Target"),
        Cell::from("Status"),
    ])
    .style(
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )
    .height(1);

    let rows: Vec<Row> = visible
        .iter()
        .map(|c| {
            let is_sel = app.selected_ids.contains(&c.id);
            let (check, check_style) = if !c.is_cleanable() {
                if c.hard_protected {
                    ("🔒", Style::default().fg(Color::Red))
                } else {
                    ("⏱ ", Style::default().fg(Color::Yellow))
                }
            } else if is_sel {
                (
                    "[x]",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                ("[ ]", Style::default().fg(Color::DarkGray))
            };

            let reclaim_txt = if c.path.is_some() {
                format_bytes(c.stats.reclaimable_bytes)
            } else {
                "action".to_string()
            };
            let apparent_txt = if c.path.is_some() {
                format_bytes(c.stats.apparent_bytes)
            } else {
                "-".to_string()
            };
            let age_txt = c
                .age_secs
                .map(|s| format_age(Duration::from_secs(s)))
                .unwrap_or_else(|| "-".to_string());

            let (status_txt, status_style) = if c.protected_reason.is_some() {
                if c.hard_protected {
                    ("LOCKED", Style::default().fg(Color::Red))
                } else {
                    ("GUARDED", Style::default().fg(Color::Yellow))
                }
            } else if !c.default_selected {
                ("OPT-IN", Style::default().fg(Color::Cyan))
            } else {
                ("SAFE", Style::default().fg(Color::Green))
            };

            let row_style = if !c.is_cleanable() {
                Style::default().fg(Color::DarkGray)
            } else if is_sel {
                Style::default().fg(Color::White)
            } else {
                Style::default().fg(Color::Gray)
            };

            let reclaim_style = if !c.is_cleanable() {
                Style::default().fg(Color::DarkGray)
            } else if c.stats.reclaimable_bytes == 0 && c.stats.shared_bytes > 0 {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            };

            Row::new(vec![
                Cell::from(check).style(check_style),
                Cell::from(c.category.label()),
                Cell::from(Line::from(reclaim_txt).alignment(Alignment::Right))
                    .style(reclaim_style),
                Cell::from(Line::from(apparent_txt).alignment(Alignment::Right)),
                Cell::from(Line::from(age_txt).alignment(Alignment::Right)),
                Cell::from(c.label.as_str()),
                Cell::from(status_txt).style(status_style),
            ])
            .style(row_style)
        })
        .collect();

    let widths = [
        Constraint::Length(4),
        Constraint::Length(10),
        Constraint::Length(11),
        Constraint::Length(10),
        Constraint::Length(5),
        Constraint::Min(22),
        Constraint::Length(7),
    ];

    let table = Table::new(rows, widths)
        .header(header)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(format!(" Targets ({total_rows}) ")),
        )
        .row_highlight_style(
            Style::default()
                .bg(Color::Rgb(38, 52, 69))
                .add_modifier(Modifier::BOLD),
        );

    f.render_stateful_widget(table, table_area, &mut app.table_state);

    let mut sb_state =
        ScrollbarState::new(total_rows).position(app.table_state.selected().unwrap_or(0));
    f.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None),
        table_area.inner(ratatui::layout::Margin {
            vertical: 1,
            horizontal: 0,
        }),
        &mut sb_state,
    );

    if show_sidebar {
        let highlighted = app.table_state.selected().and_then(|idx| visible.get(idx));
        draw_sidebar(f, app, highlighted, body_chunks[1]);
    }
}

fn draw_sidebar(f: &mut Frame, app: &TuiApp, highlighted: Option<&Candidate>, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(10), Constraint::Min(8)])
        .split(area);

    let cleanable_total = app.report.as_ref().map_or(0, |r| {
        r.candidates.iter().filter(|c| c.is_cleanable()).count()
    });
    let summary_lines = vec![
        Line::from(vec![
            Span::styled("Selected:    ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{} / {} cleanable", app.selected_ids.len(), cleanable_total),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("Reclaimable: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format_bytes(app.sel_combined.reclaimable_bytes),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("Apparent:    ", Style::default().fg(Color::DarkGray)),
            Span::raw(format!(
                "{} ({} files)",
                format_bytes(app.sel_combined.apparent_bytes),
                format_count(app.sel_combined.file_count)
            )),
        ]),
        Line::from(vec![
            Span::styled("APFS Bonus:  ", Style::default().fg(Color::Cyan)),
            Span::styled(
                if app.sel_synergy > 0 {
                    format!("+{} clone synergy", format_bytes(app.sel_synergy))
                } else {
                    "0 B".to_string()
                },
                Style::default().fg(Color::Cyan),
            ),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled("Action:      ", Style::default().fg(Color::DarkGray)),
            if app.use_trash {
                Span::styled("Move to Trash (t)", Style::default().fg(Color::Cyan))
            } else {
                Span::styled("Permanent Delete (t)", Style::default().fg(Color::Yellow))
            },
        ]),
    ];

    f.render_widget(
        Paragraph::new(summary_lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::Cyan))
                    .padding(Padding::horizontal(1))
                    .title(" Selection Summary "),
            )
            .wrap(Wrap { trim: true }),
        chunks[0],
    );

    let mut detail_lines: Vec<Line> = Vec::new();
    if let Some(c) = highlighted {
        detail_lines.push(Line::from(Span::styled(
            c.label.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        )));
        detail_lines.push(Line::from(Span::styled(
            c.consequence.clone(),
            Style::default().fg(Color::Gray),
        )));
        detail_lines.push(Line::from(""));

        if let Some(p) = &c.path {
            detail_lines.push(Line::from(vec![
                Span::styled("Path: ", Style::default().fg(Color::DarkGray)),
                Span::styled(shorten_home(p), Style::default().fg(Color::Gray)),
            ]));
        }
        if let Some(secs) = c.age_secs {
            detail_lines.push(Line::from(vec![
                Span::styled("Age:  ", Style::default().fg(Color::DarkGray)),
                Span::raw(format!(
                    "{} ago (max mtime/ctime)",
                    format_age(Duration::from_secs(secs))
                )),
            ]));
        }
        detail_lines.push(Line::from(""));
        if let Some(reason) = &c.protected_reason {
            let (tag, color) = if c.hard_protected {
                ("HARD LOCK: ", Color::Red)
            } else {
                ("SOFT GUARD: ", Color::Yellow)
            };
            detail_lines.push(Line::from(vec![
                Span::styled(tag, Style::default().fg(color).add_modifier(Modifier::BOLD)),
                Span::styled(reason.clone(), Style::default().fg(color)),
            ]));
        } else {
            detail_lines.push(Line::from(Span::styled(
                "SAFE: TOCTOU re-verified before delete ('x' to pin forever)",
                Style::default().fg(Color::Green),
            )));
        }
    }

    f.render_widget(
        Paragraph::new(detail_lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::DarkGray))
                    .padding(Padding::horizontal(1))
                    .title(" Safety & APFS Inspector "),
            )
            .wrap(Wrap { trim: true }),
        chunks[1],
    );
}

fn draw_footer(f: &mut Frame, app: &TuiApp, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(area);

    if let Some((msg, _)) = &app.toast {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" ● {msg}"),
                Style::default().fg(Color::Yellow),
            ))),
            rows[0],
        );
    }

    let key = |k: &'static str, d: &'static str| -> Vec<Span<'static>> {
        vec![
            Span::styled(
                format!(" {k} "),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Gray)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" {d}  "), Style::default().fg(Color::Gray)),
        ]
    };

    let mut spans = Vec::new();
    spans.extend(key("↑↓", "Move"));
    spans.extend(key("Space", "Toggle"));
    spans.extend(key("Tab", "Cat"));
    spans.extend(key("x", "Pin"));
    spans.extend(key("m", "MinSize"));
    spans.extend(key("/", "Filter"));
    spans.extend(key("t", "Trash/Rm"));
    spans.extend(key("Enter", "Clean"));
    spans.extend(key("q", "Quit"));

    f.render_widget(Paragraph::new(Line::from(spans)), rows[1]);
}

fn centered_rect(percent_x: u16, height: u16, r: Rect) -> Rect {
    let popup_w = (r.width as u32 * percent_x as u32 / 100)
        .max(48)
        .min(r.width.saturating_sub(4) as u32) as u16;
    let popup_h = height.min(r.height.saturating_sub(2));
    let x = r.x + r.width.saturating_sub(popup_w) / 2;
    let y = r.y + r.height.saturating_sub(popup_h) / 2;
    Rect::new(x, y, popup_w, popup_h)
}

fn draw_confirm_modal(f: &mut Frame, app: &TuiApp, area: Rect) {
    let selected_items: Vec<&Candidate> = app
        .report
        .as_ref()
        .map(|r| {
            r.candidates
                .iter()
                .filter(|c| app.selected_ids.contains(&c.id) && c.is_cleanable())
                .collect()
        })
        .unwrap_or_default();
    let preview_count = selected_items.len().min(7);
    let modal_h = (15 + preview_count as u16).min(area.height.saturating_sub(2));
    let popup = centered_rect(68, modal_h, area);
    f.render_widget(Clear, popup);

    let (action_title, action_color) = if app.use_trash {
        (
            "Move to macOS Trash (empty Trash to free space)",
            Color::Cyan,
        )
    } else {
        ("PERMANENTLY DELETE", Color::Red)
    };

    let mut lines = vec![
        Line::from(vec![
            Span::raw("Action:     "),
            Span::styled(
                action_title,
                Style::default()
                    .fg(action_color)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::raw("Summary:    "),
            Span::styled(
                format!(
                    "{} item(s), reclaim {}",
                    selected_items.len(),
                    format_bytes(app.sel_combined.reclaimable_bytes)
                ),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(""),
    ];

    for item in selected_items.iter().take(preview_count) {
        lines.push(Line::from(format!(
            "  {:>9}  [{}] {}",
            format_bytes(item.stats.reclaimable_bytes),
            item.category.label(),
            item.label
        )));
    }
    if selected_items.len() > preview_count {
        lines.push(Line::from(Span::styled(
            format!(
                "  … and {} more item(s)",
                selected_items.len() - preview_count
            ),
            Style::default().fg(Color::DarkGray),
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            " [ y ] Confirm ",
            Style::default()
                .fg(Color::Black)
                .bg(action_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("    "),
        Span::styled(
            " [ n / Esc ] Cancel ",
            Style::default()
                .fg(Color::White)
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        ),
    ]));

    let modal = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Double)
                .border_style(Style::default().fg(action_color))
                .padding(Padding::uniform(1))
                .title(" Confirm Cleanup "),
        )
        .wrap(Wrap { trim: true });
    f.render_widget(modal, popup);
}

#[allow(clippy::too_many_arguments)]
fn draw_cleaning_modal(
    f: &mut Frame,
    area: Rect,
    total: usize,
    done: usize,
    succeeded: usize,
    skipped: usize,
    failed: usize,
    current_label: &str,
    tick: usize,
) {
    const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let spinner = FRAMES[tick % FRAMES.len()];
    let popup = centered_rect(60, 10, area);
    f.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(Color::Green))
        .padding(Padding::uniform(1))
        .title(format!(" {spinner} Cleaning ({done}/{total}) "));
    let inner = block.inner(popup);
    f.render_widget(block, popup);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Min(1),
        ])
        .split(inner);

    let ratio = if total > 0 {
        (done as f64 / total as f64).clamp(0.0, 1.0)
    } else {
        1.0
    };
    f.render_widget(
        Gauge::default()
            .ratio(ratio)
            .label(format!("{done} / {total}"))
            .gauge_style(Style::default().fg(Color::Green).bg(Color::Rgb(35, 39, 46))),
        chunks[0],
    );
    f.render_widget(Paragraph::new(current_label), chunks[1]);
    f.render_widget(
        Paragraph::new(format!(
            "Cleaned: {succeeded}  Skipped: {skipped}  Failed: {failed}"
        )),
        chunks[2],
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_summary_modal(
    f: &mut Frame,
    area: Rect,
    total: usize,
    succeeded: usize,
    skipped: usize,
    failed: &[(String, String)],
    estimated_bytes: u64,
    before_avail: Option<u64>,
    after_avail: Option<u64>,
) {
    let extra_h = failed.len().min(6) as u16;
    let popup = centered_rect(64, 13 + extra_h, area);
    f.render_widget(Clear, popup);

    let mut lines = vec![
        Line::from(format!(
            "Completed: {succeeded}/{total} cleaned ({skipped} skipped)"
        )),
        Line::from(format!("Estimated: {}", format_bytes(estimated_bytes))),
    ];
    if let (Some(b), Some(a)) = (before_avail, after_avail) {
        lines.push(Line::from(format!(
            "Disk Free: {} -> {} ({})",
            format_bytes(b),
            format_bytes(a),
            format_bytes_signed(a as i128 - b as i128)
        )));
    }
    for (lbl, err) in failed.iter().take(5) {
        lines.push(Line::from(Span::styled(
            format!("  - {lbl}: {err}"),
            Style::default().fg(Color::Yellow),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(" [ r ] Rescan    [ Enter / q ] Exit "));

    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Double)
                    .border_style(Style::default().fg(Color::Green))
                    .padding(Padding::uniform(1))
                    .title(" Cleanup Complete "),
            )
            .wrap(Wrap { trim: true }),
        popup,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use taroclean_core::apfs::{SpaceAccumulator, TreeFacts};
    use taroclean_core::scanner::ActionKind;

    #[test]
    fn tui_starts_with_zero_selected_and_renders_wide_and_narrow() {
        let rep = ScanReport {
            candidates: vec![Candidate {
                id: 1,
                category: Category::Builds,
                label: "Rust target: ~/work/demo/target".to_string(),
                consequence: "rebuilt on next cargo build".to_string(),
                action: ActionKind::RemovePath {
                    path: std::path::PathBuf::from("/tmp/demo/target"),
                },
                path: Some(std::path::PathBuf::from("/tmp/demo/target")),
                stats: SpaceStats {
                    apparent_bytes: 2 * 1024 * 1024 * 1024,
                    reclaimable_bytes: 1536 * 1024 * 1024,
                    shared_bytes: 512 * 1024 * 1024,
                    file_count: 1200,
                    read_errors: 0,
                    newest_activity_secs: None,
                },
                age_secs: Some(172_800),
                protected_reason: None,
                hard_protected: false,
                default_selected: true,
                skip_min_age: false,
                note: None,
                clone_family_id: None,
                facts: TreeFacts::default(),
                identity: None,
                accumulator: SpaceAccumulator::new(),
            }],
            clone_families: Vec::new(),
            insights: Vec::new(),
            combined_cleanable: SpaceStats::default(),
            sum_individual_cleanable_reclaimable: 0,
            clone_synergy_bytes: 0,
            skipped_small_count: 0,
            skipped_small_bytes: 0,
            min_size_bytes: 100 * 1024 * 1024,
            local_snapshots: Vec::new(),
            active_builders: Vec::new(),
        };

        let mut app = TuiApp {
            cfg: Config::default(),
            scan_opts: ScanOptions {
                categories: Category::SAFE_DEFAULT.to_vec(),
                min_age: Duration::from_secs(86400),
                min_size_bytes: 100 * 1024 * 1024,
                include_heavy_caches: false,
                include_insights: false,
                ignore_age: false,
                extra_roots: Vec::new(),
                show_progress: false,
            },
            use_trash: false,
            mode: AppMode::Browse,
            report: None,
            disk: Some(VolumeSpace {
                total_bytes: 1_000_000_000_000,
                available_bytes: 400_000_000_000,
                used_bytes: 600_000_000_000,
            }),
            selected_ids: HashSet::new(),
            sel_combined: SpaceStats::default(),
            sel_synergy: 0,
            tab_categories: Category::SAFE_DEFAULT.to_vec(),
            default_min_size: 100 * 1024 * 1024,
            active_tab: 0,
            show_protected: true,
            sort_by: SortBy::Reclaimable,
            search_active: false,
            search_query: String::new(),
            table_state: TableState::default(),
            toast: None,
            should_quit: false,
        };
        app.apply_report(rep);
        assert!(app.selected_ids.is_empty());

        let mut wide = Terminal::new(TestBackend::new(140, 40)).unwrap();
        wide.draw(|f| draw_ui(f, &mut app)).unwrap();

        app.toggle_current();
        assert_eq!(app.selected_ids.len(), 1);
        app.mode = AppMode::Confirm;
        let mut narrow = Terminal::new(TestBackend::new(80, 24)).unwrap();
        narrow.draw(|f| draw_ui(f, &mut app)).unwrap();
    }
}
