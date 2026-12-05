use crate::arena::{DriveArena, ExtStat, NodeId};
use crate::scanner::{scan_path, ScanProgress};
use crate::updater::{self, CheckOutcome, DownloadProgress, UpdateInfo};
use crate::volumes::{list_volumes, watch_volumes, VolumeInfo};
use crate::treemap::{build_treemap, LayoutRect, TreemapTile};
use crossbeam_channel::{unbounded, Receiver};
use eframe::egui::{
    self, Color32, CornerRadius, Panel, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2,
};
use rustc_hash::FxHashSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;

const SEARCH_BOX_ID: &str = "omnitree_search_box";

enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available(UpdateInfo),
    Downloading(UpdateInfo, Arc<DownloadProgress>),
    Failed(String),
    Restarting,
}

enum UpdateMsg {
    Checked { manual: bool, result: Result<CheckOutcome, String> },
    Installed(Result<(), String>),
}

struct VisibleRow {
    node_id: NodeId,
    depth: usize,
}

pub struct OmniTreeApp {
    roots: Vec<VolumeInfo>,
    volume_rx: Receiver<Vec<VolumeInfo>>,    selected_target: PathBuf,
    arena: Option<DriveArena>,
    expanded_dirs: FxHashSet<NodeId>,
    visible_rows: Vec<VisibleRow>,

    // Navigation & Filtering
    treemap_root: NodeId,
    selected_node: Option<NodeId>,
    highlighted_ext: Option<u16>,
    use_allocated_size: bool,
    search_query: String,
    search_results: Vec<NodeId>,

    // Cached Treemap Geometry
    cached_tiles: Vec<TreemapTile>,
    last_treemap_bounds: (i32, i32, NodeId, bool),

    // Async Scanner State
    scan_rx: Option<Receiver<Result<DriveArena, String>>>,
    scan_progress: Option<Arc<ScanProgress>>,
    status_msg: String,
    pending_delete: Option<NodeId>,
    volume_space: Option<(u64, u64)>,
    scroll_to_row: Option<usize>,

    // Self-update
    update_state: UpdateState,
    update_rx: Option<Receiver<UpdateMsg>>,
    show_update_window: bool,
}

impl OmniTreeApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let roots = list_volumes();
        let selected_target = roots
            .first()
            .map(|v| v.path.clone())
            .unwrap_or_else(|| PathBuf::from("."));
        let repaint_ctx = cc.egui_ctx.clone();
        let volume_rx = watch_volumes(move || repaint_ctx.request_repaint());

        let mut app = Self {
            roots,
            volume_rx,
            selected_target,
            arena: None,
            expanded_dirs: FxHashSet::default(),
            visible_rows: Vec::new(),
            treemap_root: 0,
            selected_node: None,
            highlighted_ext: None,
            use_allocated_size: true,
            search_query: String::new(),
            search_results: Vec::new(),
            cached_tiles: Vec::new(),
            last_treemap_bounds: (0, 0, u32::MAX, true),
            scan_rx: None,
            scan_progress: None,
            status_msg: "Select a drive or folder and click Scan.".to_string(),
            pending_delete: None,
            volume_space: None,
            scroll_to_row: None,
            update_state: UpdateState::Idle,
            update_rx: None,
            show_update_window: false,
        };
        if updater::auto_check_enabled() {
            app.check_for_updates(&cc.egui_ctx, false);
        }
        app
    }

    fn check_for_updates(&mut self, ctx: &egui::Context, manual: bool) {
        if matches!(
            self.update_state,
            UpdateState::Checking | UpdateState::Downloading(..) | UpdateState::Restarting
        ) {
            return;
        }
        self.update_state = UpdateState::Checking;
        let (tx, rx) = unbounded();
        self.update_rx = Some(rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = updater::check();
            let _ = tx.send(UpdateMsg::Checked { manual, result });
            ctx.request_repaint();
        });
    }

    fn start_update(&mut self, ctx: &egui::Context, info: UpdateInfo) {
        let progress = Arc::new(DownloadProgress::default());
        self.update_state = UpdateState::Downloading(info.clone(), progress.clone());
        let (tx, rx) = unbounded();
        self.update_rx = Some(rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = updater::download_and_install(&info, &progress);
            let _ = tx.send(UpdateMsg::Installed(result));
            ctx.request_repaint();
        });
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        // Drive hot-plug: keep the picker in sync with attached drives.
        if let Some(latest) = self.volume_rx.try_iter().last() {
            self.roots = latest;
        }

        let Some(rx) = &self.update_rx else { return };
        let Ok(msg) = rx.try_recv() else { return };
        self.update_rx = None;
        match msg {
            UpdateMsg::Checked { manual, result } => {
                self.update_state = match result {
                    Ok(CheckOutcome::Available(info)) => UpdateState::Available(info),
                    Ok(CheckOutcome::UpToDate) => UpdateState::UpToDate,
                    // Startup checks fail silently (offline, rate limited...).
                    Err(_) if !manual => UpdateState::Idle,
                    Err(e) => UpdateState::Failed(e),
                };
            }
            UpdateMsg::Installed(Ok(())) => {
                self.update_state = UpdateState::Restarting;
                if let Some(p) = &self.scan_progress {
                    p.cancel_flag.store(true, Ordering::Relaxed);
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            UpdateMsg::Installed(Err(e)) => self.update_state = UpdateState::Failed(e),
        }
    }

    fn render_update_window(&mut self, ctx: &egui::Context) {
        if !self.show_update_window {
            return;
        }
        let mut open = true;
        let mut action_check = false;
        let mut action_install: Option<UpdateInfo> = None;
        let mut action_cancel = false;
        let mut action_close = false;

        egui::Window::new("About & Updates")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.heading("OmniTree");
                ui.label(format!(
                    "Version {} ({} build{})",
                    updater::CURRENT_VERSION,
                    updater::CHANNEL,
                    if updater::is_installed() { ", installed" } else { ", portable" }
                ));
                ui.small("© 2026 Chirag Ganguli • Licensed under GPL-3.0");
                ui.separator();

                match &self.update_state {
                    UpdateState::Idle => {
                        ui.label("Check GitHub for a newer version.");
                    }
                    UpdateState::Checking => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Checking for updates...");
                        });
                    }
                    UpdateState::UpToDate => {
                        ui.label(RichText::new("✔ You are running the latest version.").color(Color32::LIGHT_GREEN));
                    }
                    UpdateState::Available(info) => {
                        ui.label(RichText::new(format!("Update available: {}", info.version_label)).strong());
                        if let Some(size) = info.download_size() {
                            ui.small(format!("Download size: {}", format_bytes(size)));
                        }
                        if !info.notes.trim().is_empty() {
                            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                                ui.label(info.notes.as_str());
                            });
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if info.can_self_install() {
                                if ui.button(RichText::new("⬇ Update now").strong()).clicked() {
                                    action_install = Some(info.clone());
                                }
                            } else {
                                ui.small("Automatic install isn't available for this platform.");
                            }
                            if ui.button("Release page").clicked() {
                                open_in_os(std::path::Path::new(&info.page_url));
                            }
                            if ui.button("Later").clicked() {
                                action_close = true;
                            }
                        });
                    }
                    UpdateState::Downloading(info, progress) => {
                        let done = progress.downloaded.load(Ordering::Relaxed);
                        let total = progress.total.load(Ordering::Relaxed);
                        ui.label(format!("Downloading {}...", info.version_label));
                        let frac = if total > 0 { done as f32 / total as f32 } else { 0.0 };
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .text(format!("{} / {}", format_bytes(done), format_bytes(total)))
                                .animate(total == 0),
                        );
                        if ui.button("Cancel").clicked() {
                            action_cancel = true;
                        }
                        ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    }
                    UpdateState::Failed(e) => {
                        ui.label(RichText::new(format!("⚠ {}", e)).color(Color32::LIGHT_RED));
                    }
                    UpdateState::Restarting => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Installing update and restarting...");
                        });
                    }
                }

                if matches!(
                    self.update_state,
                    UpdateState::Idle | UpdateState::UpToDate | UpdateState::Failed(_)
                ) {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("🔄 Check for updates").clicked() {
                            action_check = true;
                        }
                        if ui.button("All releases").clicked() {
                            open_in_os(std::path::Path::new(&updater::releases_page()));
                        }
                    });
                }
            });

        if action_check {
            self.check_for_updates(ctx, true);
        }
        if let Some(info) = action_install {
            self.start_update(ctx, info);
        }
        if action_cancel {
            if let UpdateState::Downloading(info, progress) = &self.update_state {
                progress.cancel.store(true, Ordering::Relaxed);
                self.update_state = UpdateState::Available(info.clone());
            }
        }
        if !open || action_close {
            self.show_update_window = false;
        }
    }

    fn start_scan(&mut self, path: PathBuf) {
        if let Some(prev) = &self.scan_progress {
            prev.cancel_flag.store(true, Ordering::Relaxed);
        }
        let progress = ScanProgress::new();
        let progress_clone = progress.clone();
        let (tx, rx) = unbounded();

        self.selected_target = path.clone();
        self.scan_progress = Some(progress);
        self.scan_rx = Some(rx);
        self.status_msg = format!("Scanning {}...", path.display());

        thread::spawn(move || {
            let res = scan_path(&path, progress_clone);
            let _ = tx.send(res);
        });
    }

    fn finish_scan(&mut self, result: Result<DriveArena, String>, skipped: u64) {
        match result {
            Ok(arena) => {
                let total_nodes = arena.nodes.len();
                let ms = arena.scan_duration_ms.max(1);
                let rate = (total_nodes as u128 * 1000) / ms;
                self.status_msg = format!(
                    "[{}] Indexed {} items in {} ms ({} items/sec)",
                    arena.scanner_backend, total_nodes, ms, rate
                );
                if skipped > 0 {
                    self.status_msg
                        .push_str(&format!(" - {} entries were unreadable and skipped", skipped));
                }
                self.volume_space = crate::scanner::volume_space(&arena.root_path);
                self.arena = Some(arena);
                self.expanded_dirs.clear();
                self.expanded_dirs.insert(0);
                self.treemap_root = 0;
                self.selected_node = Some(0);
                self.highlighted_ext = None;
                self.pending_delete = None;
                // Node ids from the previous arena are meaningless now.
                self.search_results = match &self.arena {
                    Some(a) => a.search(&self.search_query, 5_000),
                    None => Vec::new(),
                };
                self.invalidate_treemap();
                self.rebuild_visible_rows();
            }
            Err(err) => {
                self.status_msg = if err == crate::scanner::CANCELLED {
                    "Scan cancelled.".to_string()
                } else {
                    format!("Scan error: {}", err)
                };
            }
        }
    }

    fn rebuild_visible_rows(&mut self) {
        self.visible_rows.clear();
        let Some(arena) = &self.arena else { return };

        if !self.search_query.trim().is_empty() {
            for &id in &self.search_results {
                if !arena.nodes[id as usize].is_deleted() {
                    self.visible_rows
                        .push(VisibleRow { node_id: id, depth: 0 });
                }
            }
            return;
        }

        fn dfs(
            arena: &DriveArena,
            expanded: &FxHashSet<NodeId>,
            id: NodeId,
            depth: usize,
            out: &mut Vec<VisibleRow>,
        ) {
            if arena.nodes[id as usize].is_deleted() {
                return;
            }
            out.push(VisibleRow { node_id: id, depth });
            if arena.nodes[id as usize].is_dir() && expanded.contains(&id) {
                for &child in arena.children(id) {
                    dfs(arena, expanded, child, depth + 1, out);
                }
            }
        }

        dfs(arena, &self.expanded_dirs, 0, 0, &mut self.visible_rows);
    }

    /// Expands every ancestor of `id` in the tree table and scrolls it into view.
    fn reveal_in_tree(&mut self, id: NodeId) {
        let Some(arena) = &self.arena else { return };
        if !self.search_query.trim().is_empty() {
            if let Some(idx) = self.visible_rows.iter().position(|r| r.node_id == id) {
                self.scroll_to_row = Some(idx);
            }
            return;
        }
        let mut p = arena.nodes[id as usize].parent;
        while p != crate::arena::INVALID_NODE {
            self.expanded_dirs.insert(p);
            p = arena.nodes[p as usize].parent;
        }
        self.rebuild_visible_rows();
        self.scroll_to_row = self.visible_rows.iter().position(|r| r.node_id == id);
    }

    fn rescan(&mut self) {
        if self.scan_rx.is_some() {
            return;
        }
        let target = self
            .arena
            .as_ref()
            .map(|a| a.root_path.clone())
            .unwrap_or_else(|| self.selected_target.clone());
        self.start_scan(target);
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.pending_delete.is_some() {
            return; // The confirmation dialog owns the keyboard
        }
        let (f5, ctrl_f, del, backspace) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::F5),
                i.modifiers.command && i.key_pressed(egui::Key::F),
                i.key_pressed(egui::Key::Delete),
                i.key_pressed(egui::Key::Backspace),
            )
        });
        if f5 {
            self.rescan();
        }
        if ctrl_f {
            ctx.memory_mut(|m| m.request_focus(egui::Id::new(SEARCH_BOX_ID)));
        }
        if ctx.egui_wants_keyboard_input() {
            return; // Don't steal Delete/Backspace from the search box
        }
        if del {
            if let Some(sel) = self.selected_node.filter(|&s| s != 0) {
                self.pending_delete = Some(sel);
            }
        }
        if backspace && self.treemap_root != 0 {
            if let Some(arena) = &self.arena {
                let p = arena.nodes[self.treemap_root as usize].parent;
                if p != crate::arena::INVALID_NODE {
                    self.treemap_root = p;
                    self.invalidate_treemap();
                }
            }
        }
    }

    fn invalidate_treemap(&mut self) {
        self.last_treemap_bounds = (0, 0, u32::MAX, true);
    }

    fn export_csv(&mut self) {
        let Some(arena) = &self.arena else { return };
        let Some(save_path) = rfd::FileDialog::new()
            .set_file_name("omnitree_report.csv")
            .add_filter("CSV", &["csv"])
            .save_file()
        else {
            return;
        };

        let result = (|| -> std::io::Result<()> {
            let mut w = BufWriter::new(File::create(&save_path)?);
            writeln!(w, "Path,Type,AllocatedBytes,LogicalBytes,Files")?;
            for &child in arena.children(self.treemap_root) {
                let n = &arena.nodes[child as usize];
                if n.is_deleted() {
                    continue;
                }
                let p = arena.full_path(child);
                writeln!(
                    w,
                    "{},{},{},{},{}",
                    csv_field(&p.to_string_lossy()),
                    if n.is_dir() { "DIR" } else { "FILE" },
                    n.allocated_size,
                    n.logical_size,
                    n.file_count
                )?;
            }
            w.flush()
        })();

        self.status_msg = match result {
            Ok(()) => format!("Exported CSV to {}", save_path.display()),
            Err(e) => format!("CSV export failed: {}", e),
        };
    }

    /// Modal confirmation shown before anything is moved to the Trash.
    fn show_delete_confirmation(&mut self, ctx: &egui::Context) {
        let Some(id) = self.pending_delete else { return };
        let Some(arena) = &self.arena else {
            self.pending_delete = None;
            return;
        };
        let path = arena.full_path(id);
        let node = arena.nodes[id as usize];
        let summary = format!(
            "{} ({}{})",
            path.display(),
            format_bytes(node.allocated_size),
            if node.is_dir() {
                format!(", {} files", node.file_count)
            } else {
                String::new()
            }
        );

        let mut confirmed = false;
        let mut cancelled = false;
        egui::Window::new("Move to Trash?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(summary);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Move to Trash").color(Color32::LIGHT_RED))
                        .clicked()
                    {
                        confirmed = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancelled = true;
                    }
                });
            });
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            cancelled = true;
        }

        if confirmed {
            self.pending_delete = None;
            if let Some(arena) = &mut self.arena {
                match trash::delete(&path) {
                    Ok(()) => {
                        arena.mark_deleted_and_subtract(id);
                        self.status_msg = format!("Moved to Trash: {}", path.display());
                        if self.selected_node == Some(id) {
                            self.selected_node = None;
                        }
                        if arena.nodes[self.treemap_root as usize].is_deleted() {
                            self.treemap_root = 0;
                        }
                        self.invalidate_treemap();
                        self.rebuild_visible_rows();
                    }
                    Err(e) => {
                        self.status_msg = format!("Failed to trash {}: {}", path.display(), e);
                    }
                }
            }
        } else if cancelled {
            self.pending_delete = None;
        }
    }
}
impl eframe::App for OmniTreeApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_background(ui.ctx());

        // Poll background scanner
        if let Some(rx) = &self.scan_rx {
            match rx.try_recv() {
                Ok(result) => {
                    let skipped = self
                        .scan_progress
                        .as_ref()
                        .map(|p| p.skipped_errors.load(Ordering::Relaxed))
                        .unwrap_or(0);
                    self.scan_rx = None;
                    self.scan_progress = None;
                    self.finish_scan(result, skipped);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => ui.ctx().request_repaint(),
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.scan_rx = None;
                    self.scan_progress = None;
                    self.status_msg = "Scan failed: scanner thread terminated unexpectedly".into();
                }
            }
        }
        self.handle_shortcuts(ui.ctx());

        // 1. Top Toolbar
        Panel::top("top_bar").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading(
                    RichText::new("⚡ OmniTree")
                        .strong()
                        .color(Color32::from_rgb(90, 185, 255)),
                );
                ui.separator();

                let selected_label = self
                    .roots
                    .iter()
                    .find(|v| v.path == self.selected_target)
                    .map(|v| v.display())
                    .unwrap_or_else(|| format!("📁 {}", self.selected_target.display()));
                egui::ComboBox::from_id_salt("drive_picker")
                    .selected_text(selected_label)
                    .width(330.0)
                    .show_ui(ui, |ui| {
                        for v in &self.roots {
                            ui.selectable_value(&mut self.selected_target, v.path.clone(), v.display());
                        }
                    });
                if ui
                    .small_button("⟳")
                    .on_hover_text("Refresh drive list (drives are also detected automatically when plugged in)")
                    .clicked()
                {
                    self.roots = list_volumes();
                }

                if ui.button("📂 Browse...").clicked() {
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        self.start_scan(folder);
                    }
                }

                let is_scanning = self.scan_rx.is_some();
                if !is_scanning {
                    if ui.button(RichText::new("🚀 Scan Now").strong()).clicked() {
                        let target = self.selected_target.clone();
                        self.start_scan(target);
                    }
                    if self.arena.is_some()
                        && ui
                            .button("🔄 Rescan")
                            .on_hover_text("Scan the current folder again (F5)")
                            .clicked()
                    {
                        self.rescan();
                    }
                } else if ui.button("⏹ Cancel").clicked() {
                    if let Some(prog) = &self.scan_progress {
                        prog.cancel_flag.store(true, Ordering::Relaxed);
                    }
                }

                ui.separator();
                if ui
                    .selectable_label(self.use_allocated_size, "💾 Physical Allocated")
                    .on_hover_text(
                        "True disk clusters consumed (exposes NTFS compression, sparse & cloud files)",
                    )
                    .clicked()
                {
                    self.use_allocated_size = true;
                    self.invalidate_treemap();
                }
                if ui
                    .selectable_label(!self.use_allocated_size, "📄 Logical Size")
                    .clicked()
                {
                    self.use_allocated_size = false;
                    self.invalidate_treemap();
                }

                ui.separator();
                ui.label("🔍");
                let search_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.search_query)
                        .id(egui::Id::new(SEARCH_BOX_ID))
                        .hint_text("Instant filter (e.g. .vhdx, node_modules, .mp4)... (Ctrl+F)")
                        .desired_width(220.0),
                );
                if search_resp.changed() {
                    if let Some(arena) = &self.arena {
                        self.search_results = arena.search(&self.search_query, 5_000);
                    }
                    self.rebuild_visible_rows();
                }
                if !self.search_query.is_empty() && ui.small_button("✖").clicked() {
                    self.search_query.clear();
                    self.search_results.clear();
                    self.rebuild_visible_rows();
                }

                if self.arena.is_some() && ui.button("📊 Export CSV").clicked() {
                    self.export_csv();
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("ℹ").on_hover_text("About & updates").clicked() {
                        self.show_update_window = true;
                    }
                    if let UpdateState::Available(info) = &self.update_state {
                        let label = format!("⬆ Update to {}", info.version_label);
                        if ui
                            .button(RichText::new(label).color(Color32::from_rgb(120, 220, 140)))
                            .clicked()
                        {
                            self.show_update_window = true;
                        }
                    }
                });
            });
            ui.add_space(4.0);
        });

        // 2. Status Bar
        Panel::bottom("status_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(prog) = &self.scan_progress {
                    let count = prog.scanned_items.load(Ordering::Relaxed);
                    ui.spinner();
                    ui.label(format!("Scanning... {} items processed", count));
                } else {
                    ui.label(&self.status_msg);
                }
                if let Some((total, free)) = self.volume_space {
                    ui.separator();
                    let used = total.saturating_sub(free);
                    ui.label(format!(
                        "Volume: {} used of {} ({} free)",
                        format_bytes(used),
                        format_bytes(total),
                        format_bytes(free)
                    ));
                }
                if let (Some(arena), Some(sel)) = (&self.arena, self.selected_node) {
                    ui.separator();
                    ui.label(
                        RichText::new(arena.full_path(sel).to_string_lossy())
                            .monospace()
                            .color(Color32::LIGHT_GRAY),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.small("OmniTree \u{00A9} 2026 Chirag Ganguli \u{2022} Licensed under GPL-3.0");
                });
            });
        });

        // 3. Right Extension Breakdown Panel
        if self.arena.is_some() {
            Panel::right("ext_panel")
                .resizable(true)
                .default_size(235.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong("File Types");
                        if self.highlighted_ext.is_some()
                            && ui.small_button("Clear Filter").clicked()
                        {
                            self.highlighted_ext = None;
                        }
                    });
                    ui.separator();

                    if let Some(arena) = &self.arena {
                        let mut sorted_exts: Vec<(u16, &ExtStat)> = arena
                            .ext_stats
                            .iter()
                            .enumerate()
                            .filter(|(_, s)| s.count > 0)
                            .map(|(i, s)| (i as u16, s))
                            .collect();
                        sorted_exts
                            .sort_unstable_by(|a, b| b.1.allocated_bytes.cmp(&a.1.allocated_bytes));

                        egui::ScrollArea::vertical().show(ui, |ui| {
                            for (ext_id, stat) in sorted_exts.into_iter().take(120) {
                                let is_sel = self.highlighted_ext == Some(ext_id);
                                ui.horizontal(|ui| {
                                    let (swatch, _) = ui
                                        .allocate_exact_size(Vec2::new(12.0, 12.0), Sense::hover());
                                    ui.painter().rect_filled(
                                        swatch,
                                        2.0,
                                        Color32::from_rgb(
                                            stat.color[0],
                                            stat.color[1],
                                            stat.color[2],
                                        ),
                                    );
                                    let label = format!(
                                        "{:<9} {:>9}",
                                        stat.ext,
                                        format_bytes(stat.allocated_bytes)
                                    );
                                    if ui
                                        .selectable_label(is_sel, RichText::new(label).monospace())
                                        .clicked()
                                    {
                                        self.highlighted_ext =
                                            if is_sel { None } else { Some(ext_id) };
                                    }
                                });
                            }
                        });
                    }
                });
        }

        // 4. Bottom Interactive Cushioned Treemap Panel
        if self.arena.is_some() {
            Panel::bottom("treemap_panel")
                .resizable(true)
                .default_size(310.0)
                .min_size(140.0)
                .show(ui, |ui| {
                    self.render_treemap_panel(ui);
                });
        }

        self.show_delete_confirmation(ui.ctx());
        self.render_update_window(ui.ctx());

        // 5. Central Virtualized Tree Table
        egui::CentralPanel::default().show(ui, |ui| {
            self.render_tree_table(ui);
        });
    }
}

impl OmniTreeApp {
    fn render_tree_table(&mut self, ui: &mut egui::Ui) {
        let Some(arena_ref) = &self.arena else {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("Select a volume above and click 🚀 Scan Now.\n(Tip: Run as Administrator on Windows for 1-second raw NTFS $MFT speed)")
                        .size(16.0)
                        .color(Color32::GRAY),
                );
            });
            return;
        };

        let root_total = if self.use_allocated_size {
            arena_ref.nodes[0].allocated_size.max(1)
        } else {
            arena_ref.nodes[0].logical_size.max(1)
        };

        // Table Header
        ui.horizontal(|ui| {
            ui.strong(format!("{:<48}", "Name"));
            ui.strong(format!("{:>14}", "% Drive"));
            ui.strong(format!("{:>13}", "Allocated"));
            ui.strong(format!("{:>13}", "Logical"));
            ui.strong(format!("{:>11}", "Files"));
        });
        ui.separator();

        let mut toggle_dir: Option<NodeId> = None;
        let mut delete_target: Option<NodeId> = None;
        let mut zoom_target: Option<NodeId> = None;

        let row_height = 22.0;
        let total_rows = self.visible_rows.len();

        let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if let Some(idx) = self.scroll_to_row.take() {
            let stride = row_height + ui.spacing().item_spacing.y;
            scroll = scroll.vertical_scroll_offset((idx as f32 * stride - 3.0 * stride).max(0.0));
        }
        let in_search = !self.search_query.trim().is_empty();
        scroll
            .show_rows(ui, row_height, total_rows, |ui, row_range| {
                let Some(arena) = &self.arena else { return };

                for row_idx in row_range {
                    let vrow = &self.visible_rows[row_idx];
                    let id = vrow.node_id;
                    let node = arena.nodes[id as usize];
                    let is_selected = self.selected_node == Some(id);

                    let metric = if self.use_allocated_size {
                        node.allocated_size
                    } else {
                        node.logical_size
                    };
                    let pct = (metric as f64 / root_total as f64 * 100.0).clamp(0.0, 100.0);

                    let (row_rect, resp) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), row_height),
                        Sense::click(),
                    );

                    if is_selected {
                        ui.painter().rect_filled(
                            row_rect,
                            2.0,
                            Color32::from_rgba_unmultiplied(65, 130, 215, 70),
                        );
                    } else if resp.hovered() {
                        ui.painter().rect_filled(
                            row_rect,
                            2.0,
                            Color32::from_rgba_unmultiplied(255, 255, 255, 14),
                        );
                    }

                    // Inline visual percentage bar behind Name column
                    let bar_max_w = 280.0;
                    let bar_w = bar_max_w * (pct as f32 / 100.0);
                    let bar_rect = Rect::from_min_size(
                        Pos2::new(row_rect.min.x + 4.0, row_rect.min.y + 2.0),
                        Vec2::new(bar_w, row_height - 4.0),
                    );
                    ui.painter().rect_filled(
                        bar_rect,
                        2.0,
                        Color32::from_rgba_unmultiplied(55, 160, 240, 42),
                    );

                    let indent = (vrow.depth as f32) * 16.0;
                    let icon = if node.is_dir() {
                        if self.expanded_dirs.contains(&id) {
                            "📂"
                        } else {
                            "📁"
                        }
                    } else {
                        "📄"
                    };

                    let name_text = if in_search {
                        let parent = arena.nodes[id as usize].parent;
                        let location = if parent == crate::arena::INVALID_NODE {
                            String::new()
                        } else {
                            arena.full_path(parent).to_string_lossy().into_owned()
                        };
                        format!("{} {}   —  {}", icon, arena.node_name(id), location)
                    } else {
                        format!("{} {}", icon, arena.node_name(id))
                    };
                    ui.painter().text(
                        Pos2::new(row_rect.min.x + 8.0 + indent, row_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        name_text,
                        egui::FontId::proportional(13.5),
                        Color32::from_gray(235),
                    );

                    // Right-aligned numeric telemetry columns
                    let right_x = row_rect.max.x - 12.0;
                    let stats_str = format!(
                        "{:>6.2}%   {:>11}   {:>11}   {:>10}",
                        pct,
                        format_bytes(node.allocated_size),
                        format_bytes(node.logical_size),
                        node.file_count
                    );
                    ui.painter().text(
                        Pos2::new(right_x, row_rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        stats_str,
                        egui::FontId::monospace(12.5),
                        Color32::from_gray(200),
                    );

                    if resp.clicked() {
                        self.selected_node = Some(id);
                        if node.is_dir() {
                            toggle_dir = Some(id);
                        }
                    }
                    if resp.double_clicked() && node.is_dir() {
                        zoom_target = Some(id);
                    }

                    // Context Menu: Reveal, Zoom, Move to Trash
                    resp.context_menu(|ui| {
                        let path = arena.full_path(id);
                        if ui.button("↗ Open").clicked() {
                            open_in_os(&path);
                            ui.close();
                        }
                        if ui.button("📂 Reveal in Explorer / Finder").clicked() {
                            reveal_in_os(&path);
                            ui.close();
                        }
                        if node.is_dir() && ui.button("🔍 Zoom Treemap Here").clicked() {
                            zoom_target = Some(id);
                            ui.close();
                        }
                        if ui.button("📋 Copy Full Path").clicked() {
                            ui.ctx().copy_text(path.to_string_lossy().into_owned());
                            ui.close();
                        }
                        if id != 0 {
                            ui.separator();
                            if ui
                                .button(
                                    RichText::new("🗑 Move to Trash / Recycle Bin")
                                        .color(Color32::LIGHT_RED),
                                )
                                .clicked()
                            {
                                delete_target = Some(id);
                                ui.close();
                            }
                        }
                    });
                }
            });

        if let Some(dir_id) = toggle_dir {
            if !self.expanded_dirs.remove(&dir_id) {
                self.expanded_dirs.insert(dir_id);
            }
            self.rebuild_visible_rows();
        }

        if let Some(z_id) = zoom_target {
            self.treemap_root = z_id;
            self.expanded_dirs.insert(z_id);
            self.invalidate_treemap();
            self.rebuild_visible_rows();
        }

        if let Some(del_id) = delete_target {
            self.pending_delete = Some(del_id);
        }
    }

    fn render_treemap_panel(&mut self, ui: &mut egui::Ui) {
        let mut pending_new_root: Option<NodeId> = None;

        // Breadcrumb bar (deferred mutation avoids borrow conflict on self.arena)
        ui.horizontal(|ui| {
            ui.strong("Treemap Focus:");
            if let Some(arena) = &self.arena {
                let parent_id = arena.nodes[self.treemap_root as usize].parent;
                let focus_label = arena.full_path(self.treemap_root).to_string_lossy().into_owned();

                if self.treemap_root != 0 && ui.small_button("⬆ Up One Level").clicked() {
                    if parent_id != u32::MAX {
                        pending_new_root = Some(parent_id);
                    }
                }
                if self.treemap_root != 0 && ui.small_button("🏠 Drive Root").clicked() {
                    pending_new_root = Some(0);
                }
                ui.label(RichText::new(focus_label).monospace());
            }
        });

        if let Some(new_root) = pending_new_root.take() {
            self.treemap_root = new_root;
            self.invalidate_treemap();
        }

        let avail = ui.available_size();
        let (canvas_rect, canvas_resp) = ui.allocate_exact_size(avail, Sense::click());

        let key = (
            canvas_rect.width() as i32,
            canvas_rect.height() as i32,
            self.treemap_root,
            self.use_allocated_size,
        );

        if key != self.last_treemap_bounds {
            if let Some(arena) = &self.arena {
                self.cached_tiles = build_treemap(
                    arena,
                    self.treemap_root,
                    LayoutRect {
                        x: canvas_rect.min.x,
                        y: canvas_rect.min.y,
                        w: canvas_rect.width(),
                        h: canvas_rect.height(),
                    },
                    self.use_allocated_size,
                    5,
                );
                self.last_treemap_bounds = key;
            }
        }

        // Capture interaction states BEFORE consuming `canvas_resp` in `on_hover_ui_at_pointer`
        let pointer_pos = canvas_resp.hover_pos();
        let clicked = canvas_resp.clicked();
        let double_clicked = canvas_resp.double_clicked();
        let secondary_clicked = canvas_resp.secondary_clicked();

        let mut hovered_info: Option<(NodeId, PathBuf, u64, u64, NodeId)> = None;
        let mut parent_on_right_click: Option<NodeId> = None;

        if let Some(arena) = &self.arena {
            let painter = ui.painter_at(canvas_rect);
            painter.rect_filled(canvas_rect, 0.0, Color32::from_gray(18));

            let mut hovered_node: Option<NodeId> = None;

            for tile in &self.cached_tiles {
                let r = Rect::from_min_size(
                    Pos2::new(tile.rect.x, tile.rect.y),
                    Vec2::new(tile.rect.w, tile.rect.h),
                );
                let node = &arena.nodes[tile.node_id as usize];
                let base_rgb = arena.ext_stats[node.ext_id as usize].color;

                let dimmed = self
                    .highlighted_ext
                    .map(|ext| ext != node.ext_id)
                    .unwrap_or(false);

                let fill = if dimmed {
                    Color32::from_rgb(base_rgb[0] / 5, base_rgb[1] / 5, base_rgb[2] / 5)
                } else {
                    let shade = 1.0 - (tile.depth as f32 * 0.07).min(0.35);
                    Color32::from_rgb(
                        (base_rgb[0] as f32 * shade) as u8,
                        (base_rgb[1] as f32 * shade) as u8,
                        (base_rgb[2] as f32 * shade) as u8,
                    )
                };

                painter.rect_filled(r.shrink(0.5), CornerRadius::ZERO, fill);

                // Cushion highlight top-left bevel for 3D ridge perception
                if r.width() > 6.0 && r.height() > 6.0 && !dimmed {
                    let highlight_band = Rect::from_min_size(
                        r.min,
                        Vec2::new(r.width(), (r.height() * 0.28).min(8.0)),
                    );
                    painter.rect_filled(
                        highlight_band,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 26),
                    );
                }

                if self.selected_node == Some(tile.node_id) {
                    painter.rect_stroke(
                        r,
                        CornerRadius::ZERO,
                        Stroke::new(2.0, Color32::WHITE),
                        StrokeKind::Inside,
                    );
                }

                if r.width() > 54.0 && r.height() > 18.0 {
                    let name = arena.node_name(tile.node_id);
                    painter.with_clip_rect(r.shrink(3.0)).text(
                        Pos2::new(r.min.x + 4.0, r.min.y + 3.0),
                        egui::Align2::LEFT_TOP,
                        name,
                        egui::FontId::proportional(11.0),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 220),
                    );
                }

                if let Some(pos) = pointer_pos {
                    if r.contains(pos) {
                        hovered_node = Some(tile.node_id);
                    }
                }
            }

            if let Some(hid) = hovered_node {
                let n = &arena.nodes[hid as usize];
                let zoom_candidate = if n.is_dir() { hid } else { n.parent };
                hovered_info = Some((
                    hid,
                    arena.full_path(hid),
                    n.allocated_size,
                    n.logical_size,
                    zoom_candidate,
                ));
            }

            if secondary_clicked && self.treemap_root != 0 {
                let p = arena.nodes[self.treemap_root as usize].parent;
                if p != u32::MAX {
                    parent_on_right_click = Some(p);
                }
            }
        }

        // Now `&self.arena` borrow has ended, so mutating `self` and moving `canvas_resp` is 100% safe!
        if let Some((hid, hover_path, hover_alloc, hover_logic, zoom_candidate)) = hovered_info {
            if clicked {
                self.selected_node = Some(hid);
                self.reveal_in_tree(hid);
            }
            if double_clicked && zoom_candidate != u32::MAX {
                self.treemap_root = zoom_candidate;
                self.invalidate_treemap();
            }

            canvas_resp.on_hover_ui_at_pointer(|ui| {
                ui.strong(hover_path.to_string_lossy());
                ui.label(format!(
                    "Allocated: {}  |  Logical: {}",
                    format_bytes(hover_alloc),
                    format_bytes(hover_logic)
                ));
                ui.small("Click to select • Double-click to zoom in • Right-click to zoom out");
            });
        }

        if let Some(p) = parent_on_right_click {
            self.treemap_root = p;
            self.invalidate_treemap();
        }
    }
}

fn csv_field(s: &str) -> String {
    let needs_quotes = s.contains([',', '"', '\n', '\r']);
    // Neutralise spreadsheet formula injection from hostile file names.
    let formula = s.starts_with(['=', '+', '-', '@']);
    if !needs_quotes && !formula {
        return s.to_string();
    }
    let escaped = s.replace('"', "\"\"");
    if formula {
        format!("\"'{}\"", escaped)
    } else {
        format!("\"{}\"", escaped)
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{} B", bytes);
    }
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    format!("{:.2} {}", val, UNITS[idx])
}

fn open_in_os(path: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let verb: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
        const SW_SHOWNORMAL: i32 = 1;
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

fn reveal_in_os(path: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(parent) = path.parent() {
            let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_field_quotes_and_escapes() {
        assert_eq!(csv_field(r"C:\plain"), r"C:\plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("line\nbreak"), "\"line\nbreak\"");
    }

    #[test]
    fn csv_field_neutralises_formulas() {
        assert_eq!(csv_field("=HYPERLINK(1)"), "\"'=HYPERLINK(1)\"");
        assert_eq!(csv_field("@SUM"), "\"'@SUM\"");
    }

    #[test]
    fn format_bytes_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024 * 1024), "5.00 GB");
    }
}