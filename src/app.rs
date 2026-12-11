use crate::arena::{DriveArena, ExtStat, NodeId, INVALID_NODE};
use crate::insights::{self, Category, Insights};
use crate::scanner::{scan_path, ScanProgress};
use crate::shred;
use crate::treemap::{build_treemap, LayoutRect, TreemapTile};
use crate::updater::{self, CheckOutcome, DownloadProgress, UpdateInfo};
use crate::volumes::{list_volumes, watch_volumes, VolumeInfo};
use crate::widgets::{elide_end, elide_middle, format_count, format_duration_ms, format_pct};
use crossbeam_channel::{unbounded, Receiver};
use eframe::egui::{
    self, Color32, CornerRadius, FontId, Key, Painter, Panel, Pos2, Rect, RichText, Sense, Shape,
    Stroke, StrokeKind, Vec2,
};
use rustc_hash::FxHashSet;
use std::cmp::Ordering as CmpOrdering;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

const SEARCH_BOX_ID: &str = "omnitree_search_box";
const SEARCH_LIMIT: usize = 5_000;

#[cfg(windows)]
const REVEAL_LABEL: &str = "Show in Explorer";
#[cfg(target_os = "macos")]
const REVEAL_LABEL: &str = "Show in Finder";
#[cfg(not(any(windows, target_os = "macos")))]
const REVEAL_LABEL: &str = "Open containing folder";

#[cfg(windows)]
const TRASH_LABEL: &str = "Move to Recycle Bin";
#[cfg(not(windows))]
const TRASH_LABEL: &str = "Move to Trash";

const ROW_H: f32 = 22.0;
const HEADER_H: f32 = 24.0;
const SELECTION_BAR_H: f32 = 30.0;
const INDENT: f32 = 16.0;
/// Colour of the Shred actions, so they never look like the red Trash actions.
const SHRED_COLOR: Color32 = Color32::from_rgb(214, 120, 230);
/// Width of the checkbox column at the left of the table.
const CHECK_W: f32 = 22.0;

const TEXT: Color32 = Color32::from_gray(232);
const TEXT_DIM: Color32 = Color32::from_gray(150);
const TEXT_NUM: Color32 = Color32::from_gray(205);
const ACCENT: Color32 = Color32::from_rgb(90, 185, 255);
const SELECTED_BG: Color32 = Color32::from_rgba_premultiplied(40, 80, 134, 120);
const HOVER_BG: Color32 = Color32::from_rgba_premultiplied(14, 14, 14, 14);
const BAR_TRACK: Color32 = Color32::from_rgba_premultiplied(10, 12, 16, 60);
const BAR_FILL: Color32 = Color32::from_rgb(55, 140, 220);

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

type ScanResult = Result<(DriveArena, Insights), String>;
/// One entry per item that was sent to the Trash.
type TrashResult = Vec<(NodeId, PathBuf, Result<(), String>)>;
/// `(saved path, bytes written, bytes lost to reused clusters)` or an error message.
type RecoverOne = Result<(PathBuf, u64, u64), String>;
/// One entry per file, with the file's name.
type RecoverResult = Vec<(String, RecoverOne)>;

enum ShredOutcome {
    Files(shred::FilesReport),
    Wipe(shred::WipeReport),
}

/// A shred or free-space wipe running on a worker thread.
struct ShredJob {
    rx: Receiver<ShredOutcome>,
    progress: Arc<shred::Progress>,
    title: String,
    method: shred::Method,
    /// The tree nodes being shredded (empty for a free-space wipe).
    items: Vec<(NodeId, PathBuf)>,
}

/// The *Recover* dialog for one or more permanently deleted files.
struct RecoverDialog {
    ids: Vec<NodeId>,
    /// A folder the user picked on the same drive as the file, awaiting a second confirmation.
    same_drive_dest: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum View {
    Tree,
    Largest,
    Cleanup,
    /// Space the operating system keeps for itself, with one-click cleanups.
    System,
    /// Shredding files and wiping free space. Separate from the Trash.
    Shred,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SortKey {
    Name,
    Allocated,
    Logical,
    Files,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Sort {
    key: SortKey,
    descending: bool,
}

impl Sort {
    const DEFAULT: Sort = Sort { key: SortKey::Allocated, descending: true };
}

enum ScrollRequest {
    /// Put the row in the middle of the viewport (jumps from the treemap / search).
    Center(usize),
    /// Scroll as little as possible to make the row visible (keyboard navigation).
    Reveal(usize),
}

/// UI events collected while painting and applied afterwards, so painting only needs
/// shared borrows of the arena.
enum Action {
    Select(NodeId),
    Toggle(NodeId),
    Expand(NodeId),
    Collapse(NodeId),
    Zoom(NodeId),
    ShowInTree(NodeId),
    Trash(NodeId),
    Recover(NodeId),
    /// Tick or untick one row (Ctrl/Cmd+click or its checkbox).
    ToggleSelect(NodeId),
    /// Select every row between the highlighted row and this one (Shift+click).
    RangeSelect(NodeId),
    SelectAll,
    ClearSelection,
    TrashSelected,
    RecoverSelected,
    /// Opens the shred confirmation for the selected rows.
    ShredSelected,
    SetShredMethod(shred::Method),
    /// Opens the free-space wipe confirmation.
    WipeFreeSpace,
    SystemTask(usize),
    Sort(SortKey),
    SetView(View),
    SetCategory(Category),
    TreemapRoot(NodeId),
    ClearSearch,
    HighlightExt(Option<u16>),
}

struct VisibleRow {
    node_id: NodeId,
    depth: usize,
}

/// Horizontal extents of the table columns. Computed once per frame from the table
/// width and shared by the header and every row, so they always line up.
#[derive(Clone, Copy)]
struct Columns {
    name: (f32, f32),
    share: Option<(f32, f32)>,
    allocated: (f32, f32),
    logical: Option<(f32, f32)>,
    files: Option<(f32, f32)>,
}

impl Columns {
    /// Drops the least important columns (Logical, then Share, then Files) rather than
    /// squeezing the name column below a readable width.
    fn layout(x0: f32, x1: f32) -> Self {
        const GAP: f32 = 12.0;
        const SIZE_W: f32 = 82.0;
        const FILES_W: f32 = 78.0;
        const MIN_NAME: f32 = 140.0;
        let width = x1 - x0;
        let share_w = if width > 620.0 { 118.0 } else { 56.0 };
        let (mut logical, mut share, mut files) = (width > 760.0, true, true);
        loop {
            let fixed = SIZE_W
                + GAP
                + if logical { SIZE_W + GAP } else { 0.0 }
                + if share { share_w + GAP } else { 0.0 }
                + if files { FILES_W + GAP } else { 0.0 };
            if width - 14.0 - fixed >= MIN_NAME || !(logical || share || files) {
                break;
            }
            if logical {
                logical = false;
            } else if share {
                share = false;
            } else {
                files = false;
            }
        }
        let mut right = x1 - 8.0;
        let mut take = |w: f32| {
            let col = (right - w, right);
            right -= w + GAP;
            col
        };
        let files = files.then(|| take(FILES_W));
        let logical = logical.then(|| take(SIZE_W));
        let allocated = take(SIZE_W);
        let share = share.then(|| take(share_w));
        Columns {
            name: (x0 + 6.0 + CHECK_W, right.max(x0 + 6.0 + CHECK_W)),
            share,
            allocated,
            logical,
            files,
        }
    }
}
pub struct OmniTreeApp {
    roots: Vec<VolumeInfo>,
    volume_rx: Receiver<Vec<VolumeInfo>>,
    selected_target: PathBuf,
    arena: Option<DriveArena>,
    insights: Insights,
    expanded_dirs: FxHashSet<NodeId>,
    visible_rows: Vec<VisibleRow>,

    // Navigation, filtering & sorting
    view: View,
    sort: Sort,
    cleanup_category: Option<Category>,
    treemap_root: NodeId,
    selected_node: Option<NodeId>,
    highlighted_ext: Option<u16>,
    use_allocated_size: bool,
    search_query: String,
    search_results: Vec<NodeId>,
    search_total: usize,

    // Table scroll state
    scroll_request: Option<ScrollRequest>,
    last_scroll_offset: f32,
    last_viewport_h: f32,

    // Cached Treemap Geometry
    cached_tiles: Vec<TreemapTile>,
    last_treemap_bounds: (i32, i32, NodeId, bool),

    // Background work
    scan_rx: Option<Receiver<ScanResult>>,
    scan_progress: Option<Arc<ScanProgress>>,
    scan_started: Option<Instant>,
    scan_label: String,
    trash_rx: Option<Receiver<TrashResult>>,
    status_msg: String,
    pending_delete: Option<Vec<NodeId>>,
    /// Rows ticked for a bulk action. Empty means "just the highlighted row".
    selection: FxHashSet<NodeId>,
    recover_dialog: Option<RecoverDialog>,
    recover_rx: Option<Receiver<RecoverResult>>,
    pending_shred: Option<Vec<NodeId>>,
    pending_wipe: bool,
    shred_method: shred::Method,
    shred_job: Option<ShredJob>,
    pending_system: Option<usize>,
    system_rx: Option<Receiver<(String, Result<(), String>)>>,
    system_busy: Option<String>,
    system_free_before: Option<u64>,
    volume_space: Option<(u64, u64)>,

    // Self-update
    update_state: UpdateState,
    update_rx: Option<Receiver<UpdateMsg>>,
    show_update_window: bool,
}

impl OmniTreeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial_scan: Option<PathBuf>) -> Self {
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
            insights: Insights::default(),
            expanded_dirs: FxHashSet::default(),
            visible_rows: Vec::new(),
            view: View::Tree,
            sort: Sort::DEFAULT,
            cleanup_category: None,
            treemap_root: 0,
            selected_node: None,
            highlighted_ext: None,
            use_allocated_size: true,
            search_query: String::new(),
            search_results: Vec::new(),
            search_total: 0,
            scroll_request: None,
            last_scroll_offset: 0.0,
            last_viewport_h: 400.0,
            cached_tiles: Vec::new(),
            last_treemap_bounds: (0, 0, u32::MAX, true),
            scan_rx: None,
            scan_progress: None,
            scan_started: None,
            scan_label: String::new(),
            trash_rx: None,
            status_msg: "Select a drive or folder and click Scan.".to_string(),
            pending_delete: None,
            selection: FxHashSet::default(),
            recover_dialog: None,
            recover_rx: None,
            pending_shred: None,
            pending_wipe: false,
            shred_method: shred::Method::Quick,
            shred_job: None,
            pending_system: None,
            system_rx: None,
            system_busy: None,
            system_free_before: None,
            volume_space: None,
            update_state: UpdateState::Idle,
            update_rx: None,
            show_update_window: false,
        };
        if updater::auto_check_enabled() {
            app.check_for_updates(&cc.egui_ctx, false);
        }
        if let Some(path) = initial_scan {
            app.start_scan(path);
        }
        app
    }

    // ------------------------------------------------------------------------------
    // Updates
    // ------------------------------------------------------------------------------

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

        // Scan finished?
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
                    self.scan_started = None;
                    self.finish_scan(ctx, result, skipped);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.scan_rx = None;
                    self.scan_progress = None;
                    self.scan_started = None;
                    self.status_msg = "Scan failed: scanner thread terminated unexpectedly".into();
                }
            }
        }

        // Move-to-Trash finished?
        if let Some(rx) = &self.trash_rx {
            match rx.try_recv() {
                Ok(results) => {
                    self.trash_rx = None;
                    self.finish_trash(results);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.trash_rx = None;
                    self.status_msg = "Move to Trash failed unexpectedly".into();
                }
            }
        }

        // Shred or free-space wipe finished?
        if let Some(job) = &self.shred_job {
            match job.rx.try_recv() {
                Ok(outcome) => {
                    if let Some(job) = self.shred_job.take() {
                        self.finish_shred(job, outcome);
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.shred_job = None;
                    self.status_msg = "The shredding stopped unexpectedly.".into();
                }
            }
        }

        // System cleanup finished?
        if let Some(rx) = &self.system_rx {
            match rx.try_recv() {
                Ok((title, result)) => {
                    self.system_rx = None;
                    self.finish_system_task(title, result);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.system_rx = None;
                    self.system_busy = None;
                    self.status_msg = "The cleanup stopped unexpectedly.".into();
                }
            }
        }

        // Recovery finished?
        if let Some(rx) = &self.recover_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.recover_rx = None;
                    self.status_msg = recover_summary(&result);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.recover_rx = None;
                    self.status_msg = "Recovery failed unexpectedly".into();
                }
            }
        }

        let Some(rx) = &self.update_rx else { return };
        let Ok(msg) = rx.try_recv() else { return };
        self.update_rx = None;
        match msg {
            UpdateMsg::Checked { manual, result } => {
                self.update_state = match result {
                    Ok(CheckOutcome::Available(info)) => UpdateState::Available(info),
                    Ok(CheckOutcome::UpToDate) => UpdateState::UpToDate,
                    // Startup checks fail silently (offline, no release yet...).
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
            .max_width(520.0)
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
                        ui.label(
                            RichText::new("✔ You are running the latest version.")
                                .color(Color32::LIGHT_GREEN),
                        );
                    }
                    UpdateState::Available(info) => {
                        ui.label(
                            RichText::new(format!("Update available: {}", info.version_label))
                                .strong(),
                        );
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

    // ------------------------------------------------------------------------------
    // Scanning
    // ------------------------------------------------------------------------------

    fn start_scan(&mut self, path: PathBuf) {
        if self.shred_job.is_some() {
            self.status_msg = "Wait for the shredding to finish first.".into();
            return;
        }
        if let Some(prev) = &self.scan_progress {
            prev.cancel_flag.store(true, Ordering::Relaxed);
        }
        let progress = ScanProgress::new();
        let progress_clone = progress.clone();
        let (tx, rx) = unbounded();

        self.selected_target = path.clone();
        self.scan_progress = Some(progress);
        self.scan_rx = Some(rx);
        self.scan_started = Some(Instant::now());
        self.scan_label = path.display().to_string();

        thread::spawn(move || {
            let res = scan_path(&path, progress_clone).map(|arena| {
                // Cheap compared to the scan; doing it here keeps the UI responsive.
                let found = insights::analyze(&arena);
                (arena, found)
            });
            let _ = tx.send(res);
        });
    }

    fn cancel_scan(&mut self) {
        if let Some(prog) = &self.scan_progress {
            prog.cancel_flag.store(true, Ordering::Relaxed);
        }
    }

    fn finish_scan(&mut self, ctx: &egui::Context, result: ScanResult, skipped: u64) {
        match result {
            Ok((arena, found)) => {
                let total_nodes = arena.nodes.len() as u64;
                let ms = arena.scan_duration_ms.max(1);
                self.status_msg = format!(
                    "Indexed {} items in {} ({})",
                    format_count(total_nodes),
                    format_duration_ms(ms),
                    arena.scanner_backend
                );
                if found.deleted_count > 0 {
                    self.status_msg.push_str(&format!(
                        " • {} permanently deleted files can still be recovered (Cleanup tab)",
                        format_count(found.deleted_count as u64)
                    ));
                }
                if skipped > 0 {
                    self.status_msg.push_str(&format!(
                        " • {} unreadable entries skipped",
                        format_count(skipped)
                    ));
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                    "OmniTree — {}",
                    arena.root_path.display()
                )));
                self.volume_space = crate::scanner::volume_space(&arena.root_path);
                self.arena = Some(arena);
                self.insights = found;
                self.expanded_dirs.clear();
                self.expanded_dirs.insert(0);
                self.treemap_root = 0;
                self.selected_node = Some(0);
                self.highlighted_ext = None;
                self.pending_delete = None;
                self.selection.clear();
                self.recover_dialog = None;
                self.pending_system = None;
                self.pending_shred = None;
                self.pending_wipe = false;
                self.cleanup_category = None;
                // Node ids from the previous arena are meaningless now.
                self.refresh_search();
                self.invalidate_treemap();
                self.rebuild_visible_rows();
                self.scroll_request = Some(ScrollRequest::Center(0));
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

    // ------------------------------------------------------------------------------
    // Rows, sorting & navigation
    // ------------------------------------------------------------------------------

    fn searching(&self) -> bool {
        !self.search_query.trim().is_empty()
    }

    fn refresh_search(&mut self) {
        let (results, total) = match &self.arena {
            Some(a) => a.search_counted(&self.search_query, SEARCH_LIMIT),
            None => (Vec::new(), 0),
        };
        self.search_results = results;
        self.search_total = total;
    }

    fn clear_search(&mut self) {
        self.search_query.clear();
        self.search_results.clear();
        self.search_total = 0;
    }

    /// The flat list shown by the current view (search, largest files, cleanup).
    fn flat_source(&self) -> Option<Vec<NodeId>> {
        if self.searching() {
            return Some(self.search_results.clone());
        }
        match self.view {
            View::Tree => None,
            View::System | View::Shred => Some(Vec::new()),
            View::Largest => Some(self.insights.largest_files.clone()),
            View::Cleanup => Some(
                self.cleanup_category
                    .and_then(|c| self.insights.group(c))
                    .map(|g| g.items.clone())
                    .unwrap_or_default(),
            ),
        }
    }

    fn is_flat(&self) -> bool {
        self.searching() || self.view != View::Tree
    }

    /// Rebuilds the table rows. Anything ticked that is no longer listed (a collapsed
    /// folder, a changed search) is unticked, so a bulk action never touches hidden rows.
    fn rebuild_visible_rows(&mut self) {
        self.build_rows();
        if !self.selection.is_empty() {
            let shown: FxHashSet<NodeId> = self.visible_rows.iter().map(|r| r.node_id).collect();
            self.selection.retain(|id| shown.contains(id));
        }
    }

    fn build_rows(&mut self) {
        self.visible_rows.clear();
        let Some(arena) = &self.arena else { return };
        let sort = self.sort;

        if let Some(mut ids) = self.flat_source() {
            ids.retain(|&id| !arena.nodes[id as usize].is_deleted());
            // Search results and the largest-files list come pre-sorted by size.
            if !(sort == Sort::DEFAULT) {
                ids.sort_by(|&a, &b| compare_nodes(arena, sort, a, b));
            }
            self.visible_rows
                .extend(ids.into_iter().map(|node_id| VisibleRow { node_id, depth: 0 }));
            return;
        }

        // Folder tree: iterative DFS (deep trees would overflow a recursive walk).
        let mut stack: Vec<(NodeId, usize)> = vec![(0, 0)];
        let mut children: Vec<NodeId> = Vec::new();
        while let Some((id, depth)) = stack.pop() {
            let node = &arena.nodes[id as usize];
            if node.is_deleted() {
                continue;
            }
            self.visible_rows.push(VisibleRow { node_id: id, depth });
            if node.is_dir() && self.expanded_dirs.contains(&id) {
                children.clear();
                children.extend(
                    arena
                        .children(id)
                        .iter()
                        .copied()
                        .filter(|&c| !arena.nodes[c as usize].is_deleted()),
                );
                if sort != Sort::DEFAULT {
                    children.sort_by(|&a, &b| compare_nodes(arena, sort, a, b));
                }
                // Reverse so the first child is popped first.
                stack.extend(children.iter().rev().map(|&c| (c, depth + 1)));
            }
        }
    }

    fn selected_row_index(&self) -> Option<usize> {
        let sel = self.selected_node?;
        self.visible_rows.iter().position(|r| r.node_id == sel)
    }

    /// Switches to the folder tree, expands every ancestor of `id` and scrolls to it.
    fn reveal_in_tree(&mut self, id: NodeId) {
        let Some(arena) = &self.arena else { return };
        if !arena.is_attached(id) {
            return;
        }
        let mut p = arena.nodes[id as usize].parent;
        while p != INVALID_NODE {
            self.expanded_dirs.insert(p);
            p = arena.nodes[p as usize].parent;
        }
        if self.searching() {
            self.clear_search();
        }
        self.view = View::Tree;
        self.selected_node = Some(id);
        self.rebuild_visible_rows();
        if let Some(idx) = self.selected_row_index() {
            self.scroll_request = Some(ScrollRequest::Center(idx));
        }
    }

    fn select_index(&mut self, idx: usize) {
        if let Some(row) = self.visible_rows.get(idx) {
            self.selection.clear();
            self.selected_node = Some(row.node_id);
            self.scroll_request = Some(ScrollRequest::Reveal(idx));
        }
    }

    fn set_treemap_root(&mut self, id: NodeId) {
        let Some(arena) = &self.arena else { return };
        let node = &arena.nodes[id as usize];
        if node.flags & crate::arena::FLAG_UNDELETED != 0 {
            return;
        }
        let target = if node.is_dir() { id } else { node.parent };
        if target != INVALID_NODE && target != self.treemap_root {
            self.treemap_root = target;
            self.invalidate_treemap();
        }
    }

    fn treemap_up(&mut self) {
        if self.treemap_root == 0 {
            return;
        }
        if let Some(arena) = &self.arena {
            let p = arena.nodes[self.treemap_root as usize].parent;
            if p != INVALID_NODE {
                self.treemap_root = p;
                self.invalidate_treemap();
            }
        }
    }

    fn apply(&mut self, actions: Vec<Action>) {
        let mut rebuild = false;
        for action in actions {
            match action {
                Action::Select(id) => {
                    self.selection.clear();
                    self.selected_node = Some(id);
                }
                Action::ToggleSelect(id) => {
                    if id != 0 {
                        if self.selection.is_empty() {
                            // The highlighted row becomes the first ticked row.
                            if let Some(s) = self.selected_node.filter(|&s| s != 0 && s != id) {
                                self.selection.insert(s);
                            }
                        }
                        if !self.selection.remove(&id) {
                            self.selection.insert(id);
                        }
                        self.selected_node = Some(id);
                    }
                }
                Action::RangeSelect(id) => {
                    let anchor = self.selected_row_index();
                    let target = self.visible_rows.iter().position(|r| r.node_id == id);
                    if let (Some(a), Some(t)) = (anchor.or(target), target) {
                        let (lo, hi) = (a.min(t), a.max(t));
                        self.selection = self.visible_rows[lo..=hi]
                            .iter()
                            .map(|r| r.node_id)
                            .filter(|&n| n != 0)
                            .collect();
                        if anchor.is_none() {
                            self.selected_node = Some(id);
                        }
                    }
                }
                Action::SelectAll => {
                    self.selection = self.visible_rows.iter().map(|r| r.node_id).filter(|&n| n != 0).collect();
                }
                Action::ClearSelection => self.selection.clear(),
                Action::TrashSelected => {
                    let targets = self.trash_targets();
                    if !targets.is_empty() && self.trash_rx.is_none() && self.shred_job.is_none() {
                        self.pending_delete = Some(targets);
                    }
                }
                Action::ShredSelected => {
                    if self.shred_job.is_none() {
                        let targets = self.shred_targets();
                        if targets.is_empty() {
                            self.status_msg = "Nothing selected can be shredded (system folders and the Recycle Bin are left alone).".into();
                        } else {
                            self.pending_shred = Some(targets);
                        }
                    }
                }
                Action::SetShredMethod(m) => self.shred_method = m,
                Action::WipeFreeSpace => {
                    if self.shred_job.is_none() && self.scan_rx.is_none() {
                        self.pending_wipe = true;
                    }
                }
                Action::RecoverSelected => {
                    let ids = self.recover_targets();
                    if !ids.is_empty() && self.recover_rx.is_none() {
                        self.recover_dialog = Some(RecoverDialog { ids, same_drive_dest: None });
                    }
                }
                Action::Toggle(id) => {
                    if !self.expanded_dirs.remove(&id) {
                        self.expanded_dirs.insert(id);
                    }
                    rebuild = true;
                }
                Action::Expand(id) => rebuild |= self.expanded_dirs.insert(id),
                Action::Collapse(id) => rebuild |= self.expanded_dirs.remove(&id),
                Action::Zoom(id) => self.set_treemap_root(id),
                Action::ShowInTree(id) => {
                    if self.is_undeleted(id) {
                        continue; // not part of the folder tree
                    }
                    self.reveal_in_tree(id);
                    rebuild = false; // reveal_in_tree already rebuilt
                }
                Action::Trash(id) => {
                    if id != 0 && self.trash_rx.is_none() && self.shred_job.is_none() && !self.is_undeleted(id) {
                        self.pending_delete = Some(vec![id]);
                    }
                }
                Action::Recover(id) => {
                    if self.is_undeleted(id) && self.recover_rx.is_none() {
                        self.recover_dialog = Some(RecoverDialog { ids: vec![id], same_drive_dest: None });
                    }
                }
                Action::SystemTask(i) => {
                    if self.system_rx.is_none() && self.scan_rx.is_none() && i < self.insights.system.items.len() {
                        self.pending_system = Some(i);
                    }
                }
                Action::Sort(key) => {
                    self.sort = if self.sort.key == key {
                        Sort { key, descending: !self.sort.descending }
                    } else {
                        // Names read naturally A→Z; sizes and counts largest first.
                        Sort { key, descending: key != SortKey::Name }
                    };
                    rebuild = true;
                }
                Action::SetView(v) => {
                    if self.searching() {
                        self.clear_search();
                    }
                    self.view = v;
                    self.selection.clear();
                    if v == View::Cleanup && self.cleanup_category.is_none() {
                        self.cleanup_category = self.default_cleanup_category();
                    }
                    rebuild = true;
                }
                Action::SetCategory(c) => {
                    self.selection.clear();
                    self.cleanup_category = Some(c);
                    rebuild = true;
                }
                Action::TreemapRoot(id) => {
                    if id != self.treemap_root {
                        self.treemap_root = id;
                        self.invalidate_treemap();
                    }
                }
                Action::ClearSearch => {
                    self.clear_search();
                    rebuild = true;
                }
                Action::HighlightExt(e) => self.highlighted_ext = e,
            }
        }
        if rebuild {
            self.rebuild_visible_rows();
        }
    }

    /// The largest category that's safe to clean, else the largest overall.
    fn default_cleanup_category(&self) -> Option<Category> {
        let arena = self.arena.as_ref()?;
        let size = |c: Category| self.insights.group_total(arena, c, true).0;
        let groups = || self.insights.groups.iter().map(|g| g.category);
        groups()
            .filter(|c| c.deletable())
            .max_by_key(|&c| size(c))
            .or_else(|| groups().max_by_key(|&c| size(c)))
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.pending_delete.is_some()
            || self.recover_dialog.is_some()
            || self.pending_system.is_some()
            || self.pending_shred.is_some()
            || self.pending_wipe
            || self.shred_job.is_some()
            || self.show_update_window
        {
            return; // Dialogs own the keyboard
        }
        let pressed = |k: Key| ctx.input(|i| i.key_pressed(k));
        if pressed(Key::F5) {
            self.rescan();
        }
        // consume_key checks the modifiers held when the key went down, so quick
        // presses register even if Ctrl is released within the same frame.
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::F)) {
            ctx.memory_mut(|m| m.request_focus(egui::Id::new(SEARCH_BOX_ID)));
        }
        if self.arena.is_some() {
            for (key, view) in [(Key::Num1, View::Tree), (Key::Num2, View::Largest), (Key::Num3, View::Cleanup), (Key::Num4, View::System), (Key::Num5, View::Shred)] {
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, key)) {
                    self.apply(vec![Action::SetView(view)]);
                    return;
                }
            }
        }
        if pressed(Key::Escape) && self.searching() {
            self.clear_search();
            self.rebuild_visible_rows();
            ctx.memory_mut(|m| m.surrender_focus(egui::Id::new(SEARCH_BOX_ID)));
            return;
        }
        if ctx.egui_wants_keyboard_input() || self.arena.is_none() {
            return; // Don't steal keys from the search box
        }
        if pressed(Key::Escape) && !self.selection.is_empty() {
            self.selection.clear();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::A)) {
            self.apply(vec![Action::SelectAll]);
            return;
        }

        let rows = self.visible_rows.len();
        if rows == 0 {
            return;
        }
        let stride = ROW_H + ctx.global_style().spacing.item_spacing.y;
        let page = ((self.last_viewport_h / stride) as usize).saturating_sub(1).max(1);
        let current = self.selected_row_index();
        let at = current.unwrap_or(0);

        let mut actions = Vec::new();
        if pressed(Key::ArrowDown) {
            self.select_index(current.map_or(0, |i| (i + 1).min(rows - 1)));
        } else if pressed(Key::ArrowUp) {
            self.select_index(at.saturating_sub(1));
        } else if pressed(Key::PageDown) {
            self.select_index((at + page).min(rows - 1));
        } else if pressed(Key::PageUp) {
            self.select_index(at.saturating_sub(page));
        } else if pressed(Key::Home) {
            self.select_index(0);
        } else if pressed(Key::End) {
            self.select_index(rows - 1);
        } else if let (Some(i), Some(arena)) = (current, &self.arena) {
            let id = self.visible_rows[i].node_id;
            let node = &arena.nodes[id as usize];
            let tree = !self.is_flat();
            if pressed(Key::ArrowRight) && tree && node.is_dir() {
                if self.expanded_dirs.contains(&id) {
                    actions.push(Action::Select(self.visible_rows.get(i + 1).map_or(id, |r| r.node_id)));
                } else {
                    actions.push(Action::Expand(id));
                }
            } else if pressed(Key::ArrowLeft) && tree {
                if node.is_dir() && self.expanded_dirs.contains(&id) && id != 0 {
                    actions.push(Action::Collapse(id));
                } else if node.parent != INVALID_NODE {
                    actions.push(Action::Select(node.parent));
                }
            } else if pressed(Key::Enter) {
                if tree {
                    actions.push(Action::Zoom(id));
                } else {
                    actions.push(Action::ShowInTree(id));
                }
            } else if pressed(Key::Delete) {
                actions.push(Action::TrashSelected);
            }
        }
        if pressed(Key::Backspace) {
            self.treemap_up();
        }
        let moved_to_parent = actions.iter().any(|a| matches!(a, Action::Select(_)));
        self.apply(actions);
        if moved_to_parent {
            if let Some(i) = self.selected_row_index() {
                self.scroll_request = Some(ScrollRequest::Reveal(i));
            }
        }
    }

    fn invalidate_treemap(&mut self) {
        self.last_treemap_bounds = (0, 0, u32::MAX, true);
    }

    // ------------------------------------------------------------------------------
    // Export & delete
    // ------------------------------------------------------------------------------

    /// Exports what the table shows: the treemap folder's contents in the folder tree,
    /// or the current list in the other views.
    fn export_csv(&mut self) {
        let Some(arena) = &self.arena else { return };
        let ids: Vec<NodeId> = if self.selection.len() > 1 {
            self.effective_selection() // export just what's ticked
        } else if self.is_flat() {
            self.visible_rows.iter().map(|r| r.node_id).collect()
        } else {
            arena.children(self.treemap_root).to_vec()
        };
        let default_name = match (self.searching(), self.view) {
            (true, _) => "omnitree_search.csv",
            (false, View::Tree) => "omnitree_folder.csv",
            (false, View::Largest) => "omnitree_largest_files.csv",
            (false, View::Cleanup) => "omnitree_cleanup.csv",
            (false, View::System) => "omnitree_system.csv",
            (false, View::Shred) => "omnitree_shred.csv",
        };
        let Some(save_path) = rfd::FileDialog::new()
            .set_file_name(default_name)
            .add_filter("CSV", &["csv"])
            .save_file()
        else {
            return;
        };

        let result = (|| -> std::io::Result<usize> {
            let mut w = BufWriter::new(File::create(&save_path)?);
            writeln!(w, "Path,Type,AllocatedBytes,LogicalBytes,Files")?;
            let mut rows = 0;
            for id in ids {
                let n = &arena.nodes[id as usize];
                if n.is_deleted() {
                    continue;
                }
                writeln!(
                    w,
                    "{},{},{},{},{}",
                    csv_field(&arena.full_path(id).to_string_lossy()),
                    if n.is_dir() { "DIR" } else { "FILE" },
                    n.allocated_size,
                    n.logical_size,
                    n.file_count
                )?;
                rows += 1;
            }
            w.flush()?;
            Ok(rows)
        })();

        self.status_msg = match result {
            Ok(rows) => format!("Exported {} rows to {}", format_count(rows as u64), save_path.display()),
            Err(e) => format!("CSV export failed: {}", e),
        };
    }

    /// True when the node belongs to a cleanup category that must be handled by the OS.
    fn is_protected(&self, id: NodeId) -> bool {
        if self.is_undeleted(id) {
            return true; // nothing on disk to trash
        }
        self.insights
            .groups
            .iter()
            .any(|g| !g.category.deletable() && g.category != Category::Deleted && g.items.contains(&id))
    }

    /// True for files found only as freed NTFS records (see `Category::Deleted`).
    fn is_undeleted(&self, id: NodeId) -> bool {
        self.arena
            .as_ref()
            .is_some_and(|a| a.nodes[id as usize].flags & crate::arena::FLAG_UNDELETED != 0)
    }

    // ------------------------------------------------------------------------------
    // Selection (bulk actions)
    // ------------------------------------------------------------------------------

    /// Whether a row is highlighted: the ticked rows when there are any, else the current row.
    fn is_selected(&self, id: NodeId) -> bool {
        if self.selection.is_empty() {
            self.selected_node == Some(id)
        } else {
            self.selection.contains(&id)
        }
    }

    /// Ticked rows in table order, or just the highlighted row. Never includes the scan root.
    fn effective_selection(&self) -> Vec<NodeId> {
        if self.selection.is_empty() {
            return self.selected_node.into_iter().filter(|&s| s != 0).collect();
        }
        self.visible_rows
            .iter()
            .map(|r| r.node_id)
            .filter(|id| self.selection.contains(id))
            .collect()
    }

    /// Full paths of the selected rows, one per line.
    fn selected_paths_text(&self) -> String {
        let Some(arena) = &self.arena else { return String::new() };
        self.effective_selection()
            .iter()
            .map(|&id| arena.full_path(id).to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Drops every item that sits inside another item of the list, so a folder and its
    /// contents are never counted or trashed twice.
    fn top_level(&self, ids: Vec<NodeId>) -> Vec<NodeId> {
        let Some(arena) = &self.arena else { return Vec::new() };
        if ids.len() < 2 {
            return ids;
        }
        let set: FxHashSet<NodeId> = ids.iter().copied().collect();
        ids.into_iter()
            .filter(|&id| {
                let mut p = arena.nodes[id as usize].parent;
                for _ in 0..4096 {
                    if p == INVALID_NODE {
                        break;
                    }
                    if set.contains(&p) {
                        return false;
                    }
                    p = arena.nodes[p as usize].parent;
                }
                true
            })
            .collect()
    }

    /// What a bulk "Move to Trash" would act on: not protected, not already gone.
    fn trash_targets(&self) -> Vec<NodeId> {
        let Some(arena) = &self.arena else { return Vec::new() };
        let ids = self
            .effective_selection()
            .into_iter()
            .filter(|&id| !arena.nodes[id as usize].is_deleted() && !self.is_protected(id))
            .collect();
        self.top_level(ids)
    }

    /// Permanently deleted files within the selection.
    fn recover_targets(&self) -> Vec<NodeId> {
        self.effective_selection()
            .into_iter()
            .filter(|&id| self.is_undeleted(id))
            .collect()
    }

    /// Modal confirmation shown before anything is moved to the Trash.
    fn show_delete_confirmation(&mut self, ctx: &egui::Context) {
        let Some(ids) = self.pending_delete.clone() else { return };
        let Some(arena) = &self.arena else {
            self.pending_delete = None;
            return;
        };
        if ids.is_empty() {
            self.pending_delete = None;
            return;
        }
        let paths: Vec<PathBuf> = ids.iter().map(|&i| arena.full_path(i)).collect();
        let total: u64 = ids.iter().map(|&i| arena.nodes[i as usize].allocated_size).sum();
        let files: u64 = ids.iter().map(|&i| arena.nodes[i as usize].file_count as u64).sum();
        let any_dir = ids.iter().any(|&i| arena.nodes[i as usize].is_dir());
        let first = ids[0];
        let name = arena.node_name(first).to_string();
        let first_is_dir = arena.nodes[first as usize].is_dir();
        let many = ids.len() > 1;
        let label = if many {
            format!("{} items", format_count(ids.len() as u64))
        } else {
            name.clone()
        };

        let mut confirmed = false;
        let mut cancelled = false;
        egui::Window::new(if many { "Move items to Trash?" } else { "Move to Trash?" })
            .collapsible(false)
            .resizable(false)
            .min_width(380.0)
            .max_width(520.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                if many {
                    ui.label(RichText::new(format!("{} selected", label)).strong());
                    for p in paths.iter().take(6) {
                        ui.add(egui::Label::new(RichText::new(p.to_string_lossy()).monospace().color(TEXT_DIM)).truncate());
                    }
                    if paths.len() > 6 {
                        ui.label(RichText::new(format!("...and {} more", paths.len() - 6)).color(TEXT_DIM));
                    }
                } else {
                    ui.label(RichText::new(format!("{}{}", name, if first_is_dir { "  (folder)" } else { "" })).strong());
                    ui.add(egui::Label::new(RichText::new(paths[0].to_string_lossy()).monospace().color(TEXT_DIM)).wrap());
                }
                ui.add_space(4.0);
                let mut detail = format!("{} on disk", format_bytes(total));
                if any_dir {
                    detail.push_str(&format!(" • {} files", format_count(files)));
                }
                ui.label(detail);
                ui.small("You can restore it from the Recycle Bin / Trash.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let button = if many { format!("Move {} items to Trash", ids.len()) } else { "Move to Trash".to_string() };
                    if ui.button(RichText::new(button).color(Color32::LIGHT_RED)).clicked() {
                        confirmed = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancelled = true;
                    }
                });
            });
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            cancelled = true;
        }

        if confirmed {
            self.pending_delete = None;
            // Recycling a large folder can take seconds; never block the UI on it.
            let (tx, rx) = unbounded();
            self.trash_rx = Some(rx);
            self.status_msg = format!("Moving {} to Trash...", label);
            let ctx = ctx.clone();
            thread::spawn(move || {
                let results: TrashResult = match trash::delete_all(&paths) {
                    Ok(()) => paths.into_iter().zip(ids).map(|(p, id)| (id, p, Ok(()))).collect(),
                    // One item failed (or was already gone): find out which, item by item.
                    Err(_) => paths
                        .into_iter()
                        .zip(ids)
                        .map(|(p, id)| {
                            let r = match trash::delete(&p) {
                                Ok(()) => Ok(()),
                                Err(_) if !p.exists() => Ok(()),
                                Err(e) => Err(e.to_string()),
                            };
                            (id, p, r)
                        })
                        .collect(),
                };
                let _ = tx.send(results);
                ctx.request_repaint();
            });
        } else if cancelled {
            self.pending_delete = None;
        }
    }

    /// Modal dialog for copying permanently deleted files back out of the drive.
    fn show_recover_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &self.recover_dialog else { return };
        let ids = dialog.ids.clone();
        let same_drive_dest = dialog.same_drive_dest.clone();
        let Some(arena) = &self.arena else {
            self.recover_dialog = None;
            return;
        };
        if ids.is_empty() {
            self.recover_dialog = None;
            return;
        }
        let first = ids[0];
        let name = arena.node_name(first).to_string();
        let path = arena.full_path(first);
        let total: u64 = ids.iter().map(|&i| arena.nodes[i as usize].logical_size).sum();
        let partial = ids
            .iter()
            .filter(|&&i| arena.nodes[i as usize].flags & crate::arena::FLAG_PARTIAL != 0)
            .count();
        let many = ids.len() > 1;
        let drive = drive_letter_of(&arena.root_path);

        enum Choice {
            None,
            Pick,
            Confirm(PathBuf),
            Cancel,
        }
        let mut choice = Choice::None;
        egui::Window::new(if many { "Recover deleted files" } else { "Recover deleted file" })
            .collapsible(false)
            .resizable(false)
            .min_width(400.0)
            .max_width(540.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                if many {
                    ui.label(RichText::new(format!("{} files", format_count(ids.len() as u64))).strong());
                } else {
                    ui.label(RichText::new(&name).strong());
                    ui.add(egui::Label::new(RichText::new(path.to_string_lossy()).monospace().color(TEXT_DIM)).wrap());
                }
                ui.add_space(4.0);
                ui.label(format!("{} • deleted for good (not in the Recycle Bin)", format_bytes(total)));
                if partial > 0 {
                    ui.colored_label(
                        Color32::from_rgb(230, 180, 90),
                        if many {
                            format!("⚠ {} of these have had some space reused and may be damaged.", partial)
                        } else {
                            "⚠ Some of this file's space has been reused. The recovered copy may be damaged.".to_string()
                        },
                    );
                }
                ui.add_space(6.0);
                match &same_drive_dest {
                    None => {
                        ui.add(
                            egui::Label::new(
                                "Choose where to save the copy. Pick a folder on a different drive if you can: writing to this one can overwrite other deleted files.",
                            )
                            .wrap(),
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.button("Choose folder...").clicked() {
                                choice = Choice::Pick;
                            }
                            if ui.button("Cancel").clicked() {
                                choice = Choice::Cancel;
                            }
                        });
                    }
                    Some(dest) => {
                        ui.colored_label(
                            Color32::from_rgb(230, 180, 90),
                            format!(
                                "⚠ {} is on the same drive. Saving there can permanently destroy other deleted files you may want to recover.",
                                dest.display()
                            ),
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.button(RichText::new("Recover here anyway").color(Color32::LIGHT_RED)).clicked() {
                                choice = Choice::Confirm(dest.clone());
                            }
                            if ui.button("Choose another folder...").clicked() {
                                choice = Choice::Pick;
                            }
                            if ui.button("Cancel").clicked() {
                                choice = Choice::Cancel;
                            }
                        });
                    }
                }
            });
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            choice = Choice::Cancel;
        }

        match choice {
            Choice::None => {}
            Choice::Cancel => self.recover_dialog = None,
            Choice::Pick => {
                if let Some(dest) = rfd::FileDialog::new().set_title("Save recovered files to").pick_folder() {
                    if drive.is_some() && drive_letter_of(&dest) == drive {
                        if let Some(d) = &mut self.recover_dialog {
                            d.same_drive_dest = Some(dest);
                        }
                    } else {
                        self.recover_dialog = None;
                        self.start_recover(ctx, ids, dest);
                    }
                }
            }
            Choice::Confirm(dest) => {
                self.recover_dialog = None;
                self.start_recover(ctx, ids, dest);
            }
        }
    }

    fn start_recover(&mut self, ctx: &egui::Context, ids: Vec<NodeId>, dest: PathBuf) {
        let Some(arena) = &self.arena else { return };
        let jobs: Vec<(String, u64)> = ids
            .iter()
            .filter_map(|id| Some((arena.node_name(*id).to_string(), *arena.mft_records.get(id)?)))
            .collect();
        let drive = drive_letter_of(&arena.root_path);
        let (false, Some(drive)) = (jobs.is_empty(), drive) else {
            self.status_msg = "Recovery needs a scan of a whole NTFS drive.".into();
            return;
        };
        let (tx, rx) = unbounded();
        self.recover_rx = Some(rx);
        self.status_msg = if jobs.len() == 1 {
            format!("Recovering {}...", jobs[0].0)
        } else {
            format!("Recovering {} files...", jobs.len())
        };
        let ctx = ctx.clone();
        thread::spawn(move || {
            let results: RecoverResult = jobs
                .into_iter()
                .map(|(name, record)| {
                    let r = recover_file(drive, record, &name, &dest);
                    (name, r)
                })
                .collect();
            let _ = tx.send(results);
            ctx.request_repaint();
        });
    }

    fn finish_trash(&mut self, results: TrashResult) {
        let Some(arena) = &mut self.arena else { return };
        let (mut ok, mut freed, mut failed) = (0usize, 0u64, 0usize);
        let mut last_ok = None;
        let mut first_err: Option<(PathBuf, String)> = None;
        for (id, path, result) in results {
            match result {
                Ok(()) => {
                    freed += arena.nodes[id as usize].allocated_size;
                    arena.mark_deleted_and_subtract(id);
                    ok += 1;
                    last_ok = Some(path);
                }
                Err(e) => {
                    failed += 1;
                    first_err.get_or_insert((path, e));
                }
            }
        }
        if arena.nodes[self.treemap_root as usize].is_deleted() {
            self.treemap_root = 0;
        }
        // If the highlighted row was trashed, move to the nearest folder that still exists.
        if let Some(mut s) = self.selected_node {
            while arena.nodes[s as usize].is_deleted() {
                let p = arena.nodes[s as usize].parent;
                s = if p == INVALID_NODE { 0 } else { p };
            }
            self.selected_node = Some(s);
        }
        self.selection.clear();
        self.status_msg = match (ok, failed, first_err, last_ok) {
            (1, 0, _, Some(path)) => format!("Moved to Trash: {} ({})", path.display(), format_bytes(freed)),
            (0, _, Some((path, e)), _) if failed == 1 => {
                format!("Couldn't move {} to Trash: {}", path.display(), e)
            }
            (0, f, Some((_, e)), _) => format!("Couldn't move {} items to Trash: {}", f, e),
            (n, 0, _, _) => format!("Moved {} items to Trash ({})", n, format_bytes(freed)),
            (n, f, Some((path, e)), _) => format!(
                "Moved {} items to Trash ({}). {} couldn't be moved, for example {}: {}",
                n,
                format_bytes(freed),
                f,
                path.display(),
                e
            ),
            _ => String::new(),
        };
        self.invalidate_treemap();
        self.rebuild_visible_rows();
    }
}

// ----------------------------------------------------------------------------------
// Frame
// ----------------------------------------------------------------------------------

impl eframe::App for OmniTreeApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_background(&ctx);
        self.handle_shortcuts(&ctx);

        let full = ui.max_rect();
        let top_h = Panel::top("top_bar").show(ui, |ui| self.render_toolbar(ui)).response.rect.height();
        let status_h = Panel::bottom("status_bar").show(ui, |ui| self.render_status_bar(ui)).response.rect.height();

        if self.arena.is_some() {
            // Size the side and bottom panels from the window so the table always keeps
            // room for a useful number of rows, even at the minimum window size.
            // Measured rather than ui.available_size(): the root Ui still reports the full
            // window there even after the top and bottom bars took their space.
            let avail = Vec2::new(full.width(), full.height() - top_h - status_h);
            Panel::right("ext_panel")
                .resizable(true)
                .default_size((avail.x * 0.2).clamp(180.0, 260.0))
                .min_size(150.0)
                .max_size((avail.x * 0.28).max(170.0))
                .show(ui, |ui| self.render_ext_panel(ui));

            let table_min = 6.0 * ROW_H + HEADER_H + SELECTION_BAR_H + 40.0;
            Panel::bottom("treemap_panel")
                .resizable(true)
                .default_size((avail.y * 0.42).clamp(140.0, 360.0))
                .min_size(120.0)
                .max_size((avail.y - table_min).max(120.0))
                .show(ui, |ui| self.render_treemap_panel(ui));
        }

        self.show_delete_confirmation(&ctx);
        self.show_recover_dialog(&ctx);
        self.show_system_confirmation(&ctx);
        self.show_shred_dialog(&ctx);
        self.show_wipe_dialog(&ctx);
        self.show_shred_progress(&ctx);
        self.render_update_window(&ctx);

        egui::CentralPanel::default().show(ui, |ui| {
            if self.arena.is_some() {
                self.render_main(ui);
            } else {
                self.render_welcome(ui);
            }
        });
    }
}

impl OmniTreeApp {
    fn render_toolbar(&mut self, ui: &mut egui::Ui) {
        let mut actions = Vec::new();
        ui.add_space(4.0);

        // Row 1: what to scan
        ui.horizontal(|ui| {
            ui.label(RichText::new("OmniTree").heading().strong().color(ACCENT));
            ui.separator();

            let picker_w = (ui.available_width() - 420.0).clamp(180.0, 380.0);
            let selected_label = self
                .roots
                .iter()
                .find(|v| v.path == self.selected_target)
                .map(|v| v.display())
                .unwrap_or_else(|| self.selected_target.display().to_string());
            egui::ComboBox::from_id_salt("drive_picker")
                .selected_text(elide_end(&selected_label, picker_w - 30.0, |s| {
                    text_width(ui.painter(), s, &FontId::proportional(14.0))
                }))
                .width(picker_w)
                .show_ui(ui, |ui| {
                    for v in &self.roots {
                        ui.selectable_value(&mut self.selected_target, v.path.clone(), v.display());
                    }
                })
                .response
                .on_hover_text(selected_label);
            if ui
                .small_button("⟳")
                .on_hover_text("Refresh the drive list (drives are also detected automatically when plugged in)")
                .clicked()
            {
                self.roots = list_volumes();
            }

            if self.scan_rx.is_some() {
                if ui.button("⏹ Cancel scan").clicked() {
                    self.cancel_scan();
                }
            } else {
                if ui
                    .button(RichText::new("▶ Scan").strong())
                    .on_hover_text("Scan the selected drive")
                    .clicked()
                {
                    let target = self.selected_target.clone();
                    self.start_scan(target);
                }
                if ui.button("Scan folder…").on_hover_text("Pick a single folder to scan").clicked() {
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        self.start_scan(folder);
                    }
                }
                if self.arena.is_some()
                    && ui
                        .button("🔄 Rescan")
                        .on_hover_text("Scan the same location again (F5)")
                        .clicked()
                {
                    self.rescan();
                }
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

        // Row 2: how to look at the results
        if let Some(arena) = &self.arena {
            let largest_n = self.insights.largest_files.len();
            let reclaimable: u64 = self
                .insights
                .groups
                .iter()
                .filter(|g| g.category.deletable())
                .map(|g| insights::live_total(arena, &g.items, self.use_allocated_size).0)
                .sum();
            let system_total: u64 = self.insights.system.items.iter().filter_map(|i| i.bytes).sum();
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let not_searching = !self.searching();

                for (view, label, tip) in [
                    (View::Tree, "Folders".to_string(), "Browse the folder tree (Ctrl+1)".to_string()),
                    (
                        View::Largest,
                        "Largest files".to_string(),
                        format!("The {} largest files anywhere in this scan (Ctrl+2)", format_count(largest_n as u64)),
                    ),
                    (
                        View::Cleanup,
                        if reclaimable > 0 {
                            format!("Cleanup · {}", format_bytes(reclaimable))
                        } else {
                            "Cleanup".to_string()
                        },
                        "Caches, temp files, dumps and leftovers that are usually safe to remove (Ctrl+3)".to_string(),
                    ),
                    (
                        View::System,
                        if system_total > 0 {
                            format!("System space · {}", format_bytes(system_total))
                        } else {
                            "System space".to_string()
                        },
                        "Space Windows or macOS keeps for itself, with one-click cleanup (Ctrl+4)".to_string(),
                    ),
                    (
                        View::Shred,
                        "Shred".to_string(),
                        "Destroy files so they can't be recovered, and wipe free space (Ctrl+5)".to_string(),
                    ),
                ] {
                    if ui
                        .selectable_label(not_searching && self.view == view, label)
                        .on_hover_text(tip)
                        .clicked()
                    {
                        actions.push(Action::SetView(view));
                    }
                }

                ui.separator();
                ui.label(RichText::new("Size:").color(TEXT_DIM));
                if ui
                    .selectable_label(self.use_allocated_size, "Allocated")
                    .on_hover_text("Space actually used on disk. Compressed, sparse and cloud-only files count for what they really occupy.")
                    .clicked()
                {
                    self.use_allocated_size = true;
                    self.invalidate_treemap();
                }
                if ui
                    .selectable_label(!self.use_allocated_size, "Logical")
                    .on_hover_text("File sizes as reported to programs, regardless of how they're stored.")
                    .clicked()
                {
                    self.use_allocated_size = false;
                    self.invalidate_treemap();
                }

                ui.separator();
                let search_w = (ui.available_width() - 170.0).clamp(120.0, 340.0);
                let search_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.search_query)
                        .id(egui::Id::new(SEARCH_BOX_ID))
                        .hint_text("🔍 Search names (Ctrl+F)")
                        .desired_width(search_w),
                );
                if search_resp.changed() {
                    self.refresh_search();
                    self.rebuild_visible_rows();
                    self.scroll_request = Some(ScrollRequest::Center(0));
                }
                if !self.search_query.is_empty()
                    && ui.small_button("✖").on_hover_text("Clear search (Esc)").clicked()
                {
                    actions.push(Action::ClearSearch);
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let tip = if self.is_flat() {
                        "Save the current list as CSV"
                    } else {
                        "Save the contents of the treemap's current folder as CSV"
                    };
                    if ui.button("📊 Export CSV").on_hover_text(tip).clicked() {
                        self.export_csv();
                    }
                });
            });
        }
        ui.add_space(4.0);
        self.apply(actions);
    }

    fn render_status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new("© 2026 Chirag Ganguli • GPL-3.0")
                        .small()
                        .color(TEXT_DIM),
                );
                if let Some((total, free)) = self.volume_space {
                    ui.separator();
                    let used = total.saturating_sub(free);
                    let frac = used as f32 / total.max(1) as f32;
                    ui.label(
                        RichText::new(format!("{} free of {}", format_bytes(free), format_bytes(total)))
                            .small(),
                    );
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_width(70.0)
                            .desired_height(8.0)
                            .fill(if frac > 0.9 { Color32::from_rgb(220, 90, 80) } else { BAR_FILL }),
                    )
                    .on_hover_text(format!(
                        "{} used ({:.0}%)",
                        format_bytes(used),
                        frac * 100.0
                    ));
                }
                ui.separator();
                // Everything left of here gets whatever width remains and truncates.
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if let Some(prog) = &self.scan_progress {
                        ui.spinner();
                        let elapsed = self
                            .scan_started
                            .map(|t| format_duration_ms(t.elapsed().as_millis()))
                            .unwrap_or_default();
                        ui.add(
                            egui::Label::new(format!(
                                "Scanning {} • {} items • {}",
                                self.scan_label,
                                format_count(prog.scanned_items.load(Ordering::Relaxed)),
                                elapsed
                            ))
                            .truncate(),
                        );
                    } else {
                        if self.trash_rx.is_some() {
                            ui.spinner();
                        }
                        ui.add(egui::Label::new(self.status_msg.as_str()).truncate())
                            .on_hover_text(self.status_msg.as_str());
                    }
                });
            });
        });
    }

    fn render_welcome(&mut self, ui: &mut egui::Ui) {
        let mut scan_selected = false;
        let mut browse = false;
        let mut cancel = false;
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.22).max(20.0));
            if let Some(prog) = &self.scan_progress {
                ui.add(egui::Spinner::new().size(36.0));
                ui.add_space(10.0);
                ui.label(RichText::new(format!("Scanning {}", self.scan_label)).size(18.0).strong());
                let elapsed = self
                    .scan_started
                    .map(|t| format_duration_ms(t.elapsed().as_millis()))
                    .unwrap_or_default();
                ui.label(
                    RichText::new(format!(
                        "{} items • {}",
                        format_count(prog.scanned_items.load(Ordering::Relaxed)),
                        elapsed
                    ))
                    .color(TEXT_DIM),
                );
                ui.add_space(10.0);
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
                return;
            }
            ui.label(RichText::new("See what's using your disk space").size(22.0).strong());
            ui.add_space(6.0);
            ui.label(
                RichText::new("Pick a drive in the toolbar, or scan a single folder.").color(TEXT_DIM),
            );
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                // Center the two buttons
                let w = 360.0;
                ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
                let drive = self.selected_target.display().to_string();
                let drive = elide_end(&drive, 120.0, |s| text_width(ui.painter(), s, &FontId::proportional(14.0)));
                let scan_button = egui::Button::new(RichText::new(format!("▶ Scan {}", drive)).strong())
                    .min_size(Vec2::new(170.0, 32.0));
                if ui
                    .add(scan_button)
                    .clicked()
                {
                    scan_selected = true;
                }
                if ui
                    .add(egui::Button::new("Scan folder…").min_size(Vec2::new(170.0, 32.0)))
                    .clicked()
                {
                    browse = true;
                }
            });
            if !self.status_msg.is_empty() && self.status_msg.starts_with("Scan") && self.status_msg != "Select a drive or folder and click Scan." {
                ui.add_space(10.0);
                ui.label(RichText::new(&self.status_msg).color(Color32::LIGHT_RED));
            }
            ui.add_space(18.0);
            #[cfg(windows)]
            ui.label(
                RichText::new("Tip: run OmniTree as Administrator to read the NTFS Master File Table directly. It's much faster on large drives.")
                    .small()
                    .color(TEXT_DIM),
            );
            #[cfg(target_os = "macos")]
            ui.label(
                RichText::new("Tip: grant Full Disk Access in System Settings › Privacy & Security to include protected folders.")
                    .small()
                    .color(TEXT_DIM),
            );
        });
        if cancel {
            self.cancel_scan();
        }
        if scan_selected {
            let t = self.selected_target.clone();
            self.start_scan(t);
        }
        if browse {
            if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                self.start_scan(folder);
            }
        }
    }

    fn render_main(&mut self, ui: &mut egui::Ui) {
        let mut actions = Vec::new();
        if self.view == View::System && !self.searching() {
            self.render_system_panel(ui, &mut actions);
            self.apply(actions);
            return;
        }
        if self.view == View::Shred && !self.searching() {
            self.render_shred_panel(ui, &mut actions);
            self.apply(actions);
            return;
        }
        self.render_view_banner(ui, &mut actions);
        self.render_table(ui, &mut actions);
        self.render_selection_bar(ui, &mut actions);
        self.apply(actions);
    }

    /// The "System space" tab: what the OS keeps for itself, each with a one-click cleanup.
    fn render_system_panel(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let Some(arena) = &self.arena else { return };
        let sys = &self.insights.system;
        let busy = self.system_busy.is_some() || self.scan_rx.is_some();
        if let Some(title) = &self.system_busy {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new());
                ui.label(RichText::new(format!("Working on: {}. Please wait...", title)).strong());
            });
            ui.add_space(4.0);
        }
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if sys.items.is_empty() {
                let whole_drive = arena.root_path.parent().is_none();
                ui.add_space(12.0);
                ui.label(
                    RichText::new(if whole_drive {
                        "Nothing the system is keeping for itself was found on this drive."
                    } else {
                        "Scan a whole drive to see the space Windows or macOS keeps for itself."
                    })
                    .color(TEXT_DIM),
                );
            }
            for (i, item) in sys.items.iter().enumerate() {
                ui.group(|ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&item.title).strong().size(15.0));
                        if let Some(b) = item.bytes {
                            ui.label(RichText::new(format_bytes(b)).monospace().color(ACCENT));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add_enabled(!busy, egui::Button::new(item.button)).clicked() {
                                actions.push(Action::SystemTask(i));
                            }
                        });
                    });
                    ui.add(egui::Label::new(RichText::new(&item.detail).color(TEXT_DIM)).wrap());
                });
                ui.add_space(4.0);
            }
            if sys.other_bytes >= crate::system_space::OTHER_MIN_BYTES {
                ui.group(|ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Other system data").strong().size(15.0));
                        ui.label(RichText::new(format_bytes(sys.other_bytes)).monospace().color(ACCENT));
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new("Space your system uses for its own bookkeeping and hidden data. It can't be listed file by file, and the system manages it for you.")
                                .color(TEXT_DIM),
                        )
                        .wrap(),
                    );
                });
            }
        });
    }

    // ------------------------------------------------------------------------------
    // Shred (separate from the Trash)
    // ------------------------------------------------------------------------------

    /// What a "Shred" would act on: selected, still present, not protected, not a system folder.
    fn shred_targets(&self) -> Vec<NodeId> {
        let Some(arena) = &self.arena else { return Vec::new() };
        let ids = self
            .effective_selection()
            .into_iter()
            .filter(|&id| {
                id != 0
                    && !arena.nodes[id as usize].is_deleted()
                    && !self.is_undeleted(id)
                    && !self.is_protected(id)
                    && !shred::is_blocked_here(&arena.full_path(id))
            })
            .collect();
        self.top_level(ids)
    }

    /// The "Shred" tab: choose how to overwrite, wipe free space, and read the limits.
    fn render_shred_panel(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let Some(arena) = &self.arena else { return };
        let busy = self.shred_job.is_some() || self.scan_rx.is_some();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(6.0);
            ui.group(|ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Shred files and folders").strong().size(15.0));
                ui.add(
                    egui::Label::new(
                        RichText::new("Select items in Folders, Largest files or Cleanup, then click Shred... under the list (or right-click). Shredded items are overwritten and removed for good. They do not go to the Recycle Bin or Trash.")
                            .color(TEXT_DIM),
                    )
                    .wrap(),
                );
            });
            ui.add_space(4.0);
            ui.group(|ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("How to overwrite").strong().size(15.0));
                for m in shred::Method::ALL {
                    let text = format!("{}  ·  {}  ({})", m.label(), m.detail(), m.pass_count_text());
                    if ui.radio(self.shred_method == m, text).clicked() {
                        actions.push(Action::SetShredMethod(m));
                    }
                }
            });
            ui.add_space(4.0);
            ui.group(|ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Wipe free space").strong().size(15.0));
                    ui.label(RichText::new(arena.root_path.display().to_string()).monospace().color(ACCENT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!busy, egui::Button::new(RichText::new("Wipe free space...").color(SHRED_COLOR)))
                            .clicked()
                        {
                            actions.push(Action::WipeFreeSpace);
                        }
                    });
                });
                ui.add(
                    egui::Label::new(
                        RichText::new("Overwrites all the unused space on this drive, so files that were deleted earlier, including the ones under Cleanup > Permanently deleted, can no longer be recovered. It can take a long time on a large drive.")
                            .color(TEXT_DIM),
                    )
                    .wrap(),
                );
            });
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(RichText::new(format!("⚠ {}", shred::DISCLAIMER)).color(Color32::from_rgb(230, 180, 90)))
                    .wrap(),
            );
        });
    }

    /// Confirmation before shredding the selected items. The overwrite method is chosen here.
    fn show_shred_dialog(&mut self, ctx: &egui::Context) {
        let Some(ids) = self.pending_shred.clone() else { return };
        let Some(arena) = &self.arena else {
            self.pending_shred = None;
            return;
        };
        if ids.is_empty() {
            self.pending_shred = None;
            return;
        }
        let paths: Vec<PathBuf> = ids.iter().map(|&i| arena.full_path(i)).collect();
        let total: u64 = ids.iter().map(|&i| arena.nodes[i as usize].allocated_size).sum();
        let files: u64 = ids.iter().map(|&i| arena.nodes[i as usize].file_count as u64).sum();
        let any_dir = ids.iter().any(|&i| arena.nodes[i as usize].is_dir());
        let many = ids.len() > 1;
        let mut method = self.shred_method;
        let (mut confirmed, mut cancelled) = (false, false);

        egui::Window::new("Shred completely?")
            .collapsible(false)
            .resizable(false)
            .min_width(420.0)
            .max_width(560.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                if many {
                    ui.label(RichText::new(format!("{} items", format_count(ids.len() as u64))).strong());
                }
                for p in paths.iter().take(5) {
                    ui.add(egui::Label::new(RichText::new(p.to_string_lossy()).monospace().color(TEXT_DIM)).truncate());
                }
                if paths.len() > 5 {
                    ui.label(RichText::new(format!("...and {} more", paths.len() - 5)).color(TEXT_DIM));
                }
                let mut detail = format!("{} on disk", format_bytes(total));
                if any_dir {
                    detail.push_str(&format!(" • {} files", format_count(files)));
                }
                ui.label(detail);
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("This destroys the data for good. It can't be undone and nothing goes to the Recycle Bin or Trash.")
                            .strong()
                            .color(Color32::LIGHT_RED),
                    )
                    .wrap(),
                );
                ui.add_space(6.0);
                ui.label(RichText::new("How to overwrite").strong());
                for m in shred::Method::ALL {
                    ui.radio_value(&mut method, m, format!("{}  ·  {}", m.label(), m.detail()));
                }
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(shred::DISCLAIMER).small().color(TEXT_DIM)).wrap());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Shred permanently").color(Color32::LIGHT_RED)).clicked() {
                        confirmed = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancelled = true;
                    }
                });
            });
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            cancelled = true;
        }
        self.shred_method = method;
        if confirmed {
            self.pending_shred = None;
            self.start_shred(ctx, ids);
        } else if cancelled {
            self.pending_shred = None;
        }
    }

    /// Confirmation before wiping the free space of the scanned drive.
    fn show_wipe_dialog(&mut self, ctx: &egui::Context) {
        if !self.pending_wipe {
            return;
        }
        let Some(arena) = &self.arena else {
            self.pending_wipe = false;
            return;
        };
        let drive = arena.root_path.display().to_string();
        let mut method = self.shred_method;
        let (mut confirmed, mut cancelled) = (false, false);
        egui::Window::new("Wipe free space?")
            .collapsible(false)
            .resizable(false)
            .min_width(420.0)
            .max_width(560.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(RichText::new(drive).monospace().strong());
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        "All unused space on this drive will be overwritten, so files deleted earlier can no longer be recovered. Your files are not changed.",
                    )
                    .wrap(),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("This can take hours on a large drive. The drive will be almost full while it runs, so close other programs first and keep OmniTree open. You can cancel at any time.")
                            .color(Color32::from_rgb(230, 180, 90)),
                    )
                    .wrap(),
                );
                ui.add_space(6.0);
                ui.label(RichText::new("How to overwrite").strong());
                for m in shred::Method::ALL {
                    ui.radio_value(&mut method, m, format!("{}  ·  {}", m.label(), m.detail()));
                }
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(shred::DISCLAIMER).small().color(TEXT_DIM)).wrap());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Wipe free space").color(SHRED_COLOR)).clicked() {
                        confirmed = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancelled = true;
                    }
                });
            });
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            cancelled = true;
        }
        self.shred_method = method;
        if confirmed {
            self.pending_wipe = false;
            self.start_wipe(ctx);
        } else if cancelled {
            self.pending_wipe = false;
        }
    }

    /// Progress window shown while a shred or wipe runs.
    fn show_shred_progress(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.shred_job else { return };
        let progress = job.progress.clone();
        let (text, fraction) = (progress.text(), progress.fraction());
        let mut cancel = false;
        egui::Window::new(job.title.clone())
            .collapsible(false)
            .resizable(false)
            .min_width(400.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(text);
                ui.add_space(4.0);
                let bar = match fraction {
                    Some(f) => egui::ProgressBar::new(f).show_percentage(),
                    None => egui::ProgressBar::new(0.0).animate(true),
                };
                ui.add(bar);
                ui.add_space(4.0);
                ui.small("Keep OmniTree open until this finishes.");
                ui.add_space(6.0);
                if progress.is_cancelled() {
                    ui.label("Stopping...");
                } else if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        if cancel {
            progress.cancel();
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }

    fn start_shred(&mut self, ctx: &egui::Context, ids: Vec<NodeId>) {
        let Some(arena) = &self.arena else { return };
        let items: Vec<(NodeId, PathBuf)> = ids.iter().map(|&i| (i, arena.full_path(i))).collect();
        let paths: Vec<PathBuf> = items.iter().map(|i| i.1.clone()).collect();
        let method = self.shred_method;
        let progress = shred::Progress::new();
        let worker_progress = progress.clone();
        let (tx, rx) = unbounded();
        let title = if items.len() == 1 {
            "Shredding 1 item".to_string()
        } else {
            format!("Shredding {} items", format_count(items.len() as u64))
        };
        self.status_msg = format!("{}...", title);
        self.shred_job = Some(ShredJob { rx, progress, title, method, items });
        let ctx = ctx.clone();
        thread::spawn(move || {
            let report = shred::shred_paths(&paths, method, &worker_progress);
            let _ = tx.send(ShredOutcome::Files(report));
            ctx.request_repaint();
        });
    }

    fn start_wipe(&mut self, ctx: &egui::Context) {
        let Some(arena) = &self.arena else { return };
        let root = arena.root_path.clone();
        let method = self.shred_method;
        let progress = shred::Progress::new();
        let worker_progress = progress.clone();
        let (tx, rx) = unbounded();
        let title = "Wiping free space".to_string();
        self.status_msg = format!("{}...", title);
        self.shred_job = Some(ShredJob { rx, progress, title, method, items: Vec::new() });
        let ctx = ctx.clone();
        thread::spawn(move || {
            let report = shred::wipe_free_space(&root, method, &worker_progress);
            let _ = tx.send(ShredOutcome::Wipe(report));
            ctx.request_repaint();
        });
    }

    fn finish_shred(&mut self, job: ShredJob, outcome: ShredOutcome) {
        let passes = job.method.pass_count_text();
        match outcome {
            ShredOutcome::Files(rep) => {
                let Some(arena) = &mut self.arena else { return };
                for (id, path) in &job.items {
                    let gone = matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
                    if gone {
                        arena.mark_deleted_and_subtract(*id);
                    }
                }
                let mut msg = if rep.files == 0 {
                    "Nothing was shredded.".to_string()
                } else {
                    format!(
                        "Shredded {} file{} ({}) with {}.",
                        format_count(rep.files),
                        if rep.files == 1 { "" } else { "s" },
                        format_bytes(rep.bytes),
                        passes
                    )
                };
                if rep.cancelled {
                    msg.push_str(" Stopped early.");
                }
                if rep.failed > 0 {
                    msg.push_str(&format!(" {} couldn't be shredded because they are in use or protected.", format_count(rep.failed)));
                }
                if rep.skipped > 0 {
                    msg.push_str(&format!(" {} left alone (system folders, links or cloud files).", format_count(rep.skipped)));
                }
                self.status_msg = msg;
                self.refresh_after_removal();
            }
            ShredOutcome::Wipe(rep) => {
                self.status_msg = if let Some(e) = rep.error {
                    format!("Free space wipe: {}", e)
                } else if rep.cancelled {
                    "Free space wipe stopped. Temporary files were removed.".to_string()
                } else if rep.bytes == 0 {
                    "There was little free space to wipe.".to_string()
                } else {
                    format!("Free space wiped: {} overwritten with {}.", format_bytes(rep.bytes), passes)
                };
                if let Some(a) = &self.arena {
                    self.volume_space = crate::scanner::volume_space(&a.root_path);
                }
            }
        }
    }

    /// After items disappear from the tree: fix up the selection, treemap and rows.
    fn refresh_after_removal(&mut self) {
        let Some(arena) = &self.arena else { return };
        if arena.nodes[self.treemap_root as usize].is_deleted() {
            self.treemap_root = 0;
        }
        if let Some(mut s) = self.selected_node {
            while arena.nodes[s as usize].is_deleted() {
                let p = arena.nodes[s as usize].parent;
                s = if p == INVALID_NODE { 0 } else { p };
            }
            self.selected_node = Some(s);
        }
        self.selection.clear();
        self.invalidate_treemap();
        self.rebuild_visible_rows();
    }

    /// Modal confirmation before a system cleanup runs.
    fn show_system_confirmation(&mut self, ctx: &egui::Context) {
        let Some(idx) = self.pending_system else { return };
        let Some(item) = self.insights.system.items.get(idx).cloned() else {
            self.pending_system = None;
            return;
        };
        let (mut confirmed, mut cancelled) = (false, false);
        egui::Window::new(item.button)
            .collapsible(false)
            .resizable(false)
            .min_width(400.0)
            .max_width(540.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(RichText::new(&item.title).strong());
                if let Some(b) = item.bytes {
                    ui.label(format!("Frees up to {}", format_bytes(b)));
                }
                ui.add_space(4.0);
                ui.add(egui::Label::new(&item.detail).wrap());
                ui.add_space(4.0);
                ui.add(egui::Label::new(RichText::new(format!("⚠ {}", item.warning)).color(Color32::from_rgb(230, 180, 90))).wrap());
                if item.slow {
                    ui.small("This can take a few minutes. Keep OmniTree open.");
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new(item.button).color(Color32::LIGHT_RED)).clicked() {
                        confirmed = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancelled = true;
                    }
                });
            });
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            cancelled = true;
        }
        if confirmed {
            self.pending_system = None;
            let Some(arena) = &self.arena else { return };
            self.system_free_before = crate::scanner::volume_space(&arena.root_path).map(|v| v.1);
            let (tx, rx) = unbounded();
            self.system_rx = Some(rx);
            self.system_busy = Some(item.title.clone());
            self.status_msg = format!("Working on: {}...", item.title);
            let ctx = ctx.clone();
            thread::spawn(move || {
                let _ = tx.send((item.title, crate::system_space::run(&item.task)));
                ctx.request_repaint();
            });
        } else if cancelled {
            self.pending_system = None;
        }
    }

    fn finish_system_task(&mut self, title: String, result: Result<(), String>) {
        self.system_busy = None;
        let freed = self.arena.as_ref().and_then(|a| {
            let after = crate::scanner::volume_space(&a.root_path)?.1;
            Some(after.saturating_sub(self.system_free_before?))
        });
        self.status_msg = match result {
            Ok(()) => match freed {
                Some(b) if b >= 1 << 20 => format!("Done: {}. About {} freed.", title, format_bytes(b)),
                _ => format!("Done: {}.", title),
            },
            Err(e) => format!("{}: {}", title, e),
        };
        // Sizes and the whole tree changed; show the real picture.
        self.rescan();
    }

    /// One line (or the category picker) above the table explaining what it shows.
    fn render_view_banner(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let Some(arena) = &self.arena else { return };
        if self.searching() {
            ui.horizontal(|ui| {
                let shown = self.search_results.len();
                let text = if self.search_total == 0 {
                    format!("No names contain “{}”.", self.search_query.trim())
                } else if self.search_total > shown {
                    format!(
                        "Largest {} of {} matches for “{}”",
                        format_count(shown as u64),
                        format_count(self.search_total as u64),
                        self.search_query.trim()
                    )
                } else {
                    format!(
                        "{} matches for “{}”",
                        format_count(self.search_total as u64),
                        self.search_query.trim()
                    )
                };
                ui.add(egui::Label::new(RichText::new(text).strong()).truncate());
                ui.label(RichText::new("Double-click a result to show it in the folder tree.").small().color(TEXT_DIM));
            });
            ui.add_space(2.0);
            return;
        }
        match self.view {
            View::Tree | View::System | View::Shred => {}
            View::Largest => {
                ui.label(
                    RichText::new(format!(
                        "The {} largest files in this scan, wherever they are. Double-click one to show it in the folder tree.",
                        format_count(self.insights.largest_files.len() as u64)
                    ))
                    .color(TEXT_DIM),
                );
                ui.add_space(2.0);
            }
            View::Cleanup => {
                if self.insights.groups.is_empty() {
                    ui.label(RichText::new("No cleanup suggestions in this scan.").color(TEXT_DIM));
                    return;
                }
                ui.horizontal_wrapped(|ui| {
                    for g in &self.insights.groups {
                        let (bytes, count) = self.insights.group_total(arena, g.category, self.use_allocated_size);
                        if count == 0 {
                            continue;
                        }
                        let label = if g.category == Category::Deleted {
                            format!("{}  {} files", g.category.label(), format_count(count as u64))
                        } else {
                            format!("{}  {}", g.category.label(), format_bytes(bytes))
                        };
                        let mut text = RichText::new(label);
                        if !g.category.deletable() {
                            text = text.color(TEXT_DIM);
                        }
                        if ui
                            .selectable_label(self.cleanup_category == Some(g.category), text)
                            .on_hover_text(format!("{} item(s)", format_count(count as u64)))
                            .clicked()
                        {
                            actions.push(Action::SetCategory(g.category));
                        }
                    }
                });
                if let Some(c) = self.cleanup_category {
                    let mut text = RichText::new(c.description()).color(TEXT_DIM);
                    if c == Category::Deleted {
                        text = RichText::new(c.description()).color(Color32::from_rgb(120, 200, 150));
                    } else if !c.deletable() {
                        text = RichText::new(format!("⚠ {}", c.description())).color(Color32::from_rgb(230, 180, 90));
                    }
                    ui.add(egui::Label::new(text).wrap());
                }
                ui.add_space(2.0);
            }
        }
    }

    fn render_table(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let scroll_request = self.scroll_request.take();
        let Some(arena) = &self.arena else { return };
        let flat = self.is_flat();

        let total_rect = ui.available_rect_before_wrap();
        let cols = Columns::layout(total_rect.min.x, total_rect.max.x);

        // Header
        let (header_rect, _) = ui.allocate_exact_size(Vec2::new(total_rect.width(), HEADER_H), Sense::hover());
        {
            let painter = ui.painter();
            painter.line_segment(
                [header_rect.left_bottom(), header_rect.right_bottom()],
                Stroke::new(1.0, Color32::from_gray(60)),
            );
            let mut header = |key: Option<SortKey>, label: &str, (x0, x1): (f32, f32), right: bool, tip: &str| {
                let cell = Rect::from_x_y_ranges(x0..=x1, header_rect.y_range());
                let resp = ui
                    .interact(cell, ui.id().with(("hdr", label)), Sense::click())
                    .on_hover_text(tip);
                let active = key == Some(self.sort.key);
                let color = if active || resp.hovered() { TEXT } else { TEXT_DIM };
                let font = FontId::proportional(13.0);
                let w = text_width(painter, label, &font);
                let tx = if right { x1 - w - if active { 12.0 } else { 0.0 } } else { x0 };
                painter.text(Pos2::new(tx, cell.center().y), egui::Align2::LEFT_CENTER, label, font, color);
                if active {
                    let ax = if right { x1 - 5.0 } else { x0 + w + 8.0 };
                    paint_triangle(painter, Pos2::new(ax, cell.center().y), 4.0, if self.sort.descending { Dir::Down } else { Dir::Up }, TEXT);
                }
                if resp.clicked() {
                    let k = key.unwrap_or(if self.use_allocated_size { SortKey::Allocated } else { SortKey::Logical });
                    actions.push(Action::Sort(k));
                }
            };
            header(Some(SortKey::Name), "Name", cols.name, false, "Sort by name (folders first)");
            if let Some(c) = cols.share {
                header(
                    None,
                    "Share",
                    c,
                    true,
                    "Share of the scanned total, by the size type selected in the toolbar",
                );
            }
            header(Some(SortKey::Allocated), "Allocated", cols.allocated, true, "Space used on disk");
            if let Some(c) = cols.logical {
                header(Some(SortKey::Logical), "Logical", c, true, "File size as reported to programs");
            }
            if let Some(c) = cols.files {
                header(Some(SortKey::Files), "Files", c, true, "Number of files inside");
            }

            // Select-all checkbox: ticked when every listed row is selected, dashed when some are.
            let listed = self.visible_rows.iter().filter(|r| r.node_id != 0).count();
            let state = match self.selection.len() {
                0 => 0u8,
                n if n >= listed && listed > 0 => 1,
                _ => 2,
            };
            let r = Rect::from_center_size(
                Pos2::new(cols.name.0 - CHECK_W / 2.0 - 2.0, header_rect.center().y),
                Vec2::splat(18.0),
            );
            paint_checkbox(painter, r, state, true);
            if ui
                .interact(r, ui.id().with("select_all"), Sense::click())
                .on_hover_text(if state == 1 { "Clear selection (Esc)" } else { "Select all listed (Ctrl/⌘+A)" })
                .clicked()
            {
                actions.push(if state == 1 { Action::ClearSelection } else { Action::SelectAll });
            }
        }

        if self.visible_rows.is_empty() {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                let msg = if self.searching() {
                    "Nothing matches your search."
                } else if self.view == View::Cleanup {
                    "Pick a category above."
                } else {
                    "Nothing to show."
                };
                ui.label(RichText::new(msg).color(TEXT_DIM));
            });
            ui.add_space((ui.available_height() - SELECTION_BAR_H).max(0.0));
            return;
        }

        let root_total = if self.use_allocated_size {
            arena.nodes[0].allocated_size.max(1)
        } else {
            arena.nodes[0].logical_size.max(1)
        };
        let stride = ROW_H + ui.spacing().item_spacing.y;
        let table_h = (ui.available_height() - SELECTION_BAR_H).max(ROW_H * 3.0);
        let salt = (if self.searching() { None } else { Some(self.view) }, "table");
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(salt)
            .auto_shrink([false, false])
            .max_height(table_h);
        if let Some(req) = scroll_request {
            let (off, vh) = (self.last_scroll_offset, self.last_viewport_h.max(stride));
            let target = match req {
                ScrollRequest::Center(i) => i as f32 * stride - vh / 2.0 + stride / 2.0,
                ScrollRequest::Reveal(i) => {
                    let top = i as f32 * stride;
                    if top < off {
                        top
                    } else if top + stride > off + vh {
                        top + stride - vh
                    } else {
                        off
                    }
                }
            };
            scroll = scroll.vertical_scroll_offset(target.max(0.0));
        }

        let name_font = FontId::proportional(13.5);
        let num_font = FontId::monospace(12.5);
        let total_rows = self.visible_rows.len();
        let output = scroll.show_rows(ui, ROW_H, total_rows, |ui, range| {
            for row_idx in range {
                let vrow = &self.visible_rows[row_idx];
                let id = vrow.node_id;
                let node = arena.nodes[id as usize];
                let is_selected = self.is_selected(id);
                let ticked = !self.selection.is_empty() && self.selection.contains(&id);
                let (row_rect, resp) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::click());
                let painter = ui.painter_at(row_rect);

                if is_selected {
                    painter.rect_filled(row_rect, 3.0, SELECTED_BG);
                } else if resp.hovered() {
                    painter.rect_filled(row_rect, 3.0, HOVER_BG);
                }
                let cy = row_rect.center().y;

                // --- Checkbox (not for the scan root) ---
                let mut check_clicked = false;
                if id != 0 {
                    let r = Rect::from_center_size(Pos2::new(cols.name.0 - CHECK_W / 2.0 - 2.0, cy), Vec2::splat(18.0));
                    paint_checkbox(&painter, r, ticked as u8, resp.hovered() || is_selected);
                    check_clicked = ui
                        .interact(r, ui.id().with(("chk", id)), Sense::click())
                        .on_hover_text("Tick to select several (Ctrl/⌘+click, Shift+click for a range)")
                        .clicked();
                }

                // --- Name cell ---
                let name_clip = Rect::from_x_y_ranges(cols.name.0..=cols.name.1, row_rect.y_range());
                let name_painter = painter.with_clip_rect(name_clip);
                let mut x = cols.name.0 + if flat { 0.0 } else { vrow.depth as f32 * INDENT };
                let mut chevron_rect = None;
                if !flat {
                    if node.is_dir() && !arena.children(id).is_empty() {
                        let expanded = self.expanded_dirs.contains(&id);
                        let r = Rect::from_center_size(Pos2::new(x + 7.0, cy), Vec2::splat(16.0));
                        paint_triangle(&name_painter, r.center(), 4.0, if expanded { Dir::Down } else { Dir::Right }, TEXT_DIM);
                        chevron_rect = Some(r);
                    }
                    x += 16.0;
                }
                let icon_rect = Rect::from_center_size(Pos2::new(x + 8.0, cy), Vec2::new(16.0, 14.0));
                if node.is_dir() {
                    paint_folder_icon(&name_painter, icon_rect, !flat && self.expanded_dirs.contains(&id));
                } else {
                    paint_file_icon(&name_painter, icon_rect);
                }
                x += 22.0;
                let available = (cols.name.1 - x).max(0.0);
                let undeleted = node.flags & crate::arena::FLAG_UNDELETED != 0;
                let partial = node.flags & crate::arena::FLAG_PARTIAL != 0;
                let name_with_mark;
                let name = if partial {
                    name_with_mark = format!("{} ⚠", arena.node_name(id));
                    name_with_mark.as_str()
                } else {
                    arena.node_name(id)
                };
                let measure = |s: &str| text_width(&painter, s, &name_font);
                if flat {
                    // Name first, then the folder it lives in, dimmed and shortened in the middle.
                    let location = if node.parent == INVALID_NODE {
                        String::new()
                    } else {
                        arena.full_path(node.parent).to_string_lossy().into_owned()
                    };
                    let name_w = measure(name).min(available * 0.6);
                    let shown_name = elide_end(name, name_w.max(available * 0.25).min(available), measure);
                    let shown_w = measure(&shown_name);
                    name_painter.text(Pos2::new(x, cy), egui::Align2::LEFT_CENTER, &shown_name, name_font.clone(), TEXT);
                    let loc_x = x + shown_w + 12.0;
                    let loc_w = cols.name.1 - loc_x;
                    if loc_w > 30.0 && !location.is_empty() {
                        let loc_font = FontId::proportional(12.5);
                        let shown_loc = elide_middle(&location, loc_w, |s| text_width(&painter, s, &loc_font));
                        name_painter.text(Pos2::new(loc_x, cy), egui::Align2::LEFT_CENTER, shown_loc, loc_font, TEXT_DIM);
                    }
                } else {
                    let shown = elide_end(name, available, measure);
                    name_painter.text(Pos2::new(x, cy), egui::Align2::LEFT_CENTER, shown, name_font.clone(), TEXT);
                }

                // --- Share cell: bar + percentage ---
                let metric = if self.use_allocated_size { node.allocated_size } else { node.logical_size };
                let pct = metric as f64 / root_total as f64 * 100.0;
                if let Some((s0, s1)) = cols.share {
                    if s1 - s0 > 90.0 {
                        let bar = Rect::from_min_max(Pos2::new(s0, cy - 4.0), Pos2::new(s1 - 52.0, cy + 4.0));
                        painter.rect_filled(bar, 2.0, BAR_TRACK);
                        let fill_w = (bar.width() * (pct as f32 / 100.0)).clamp(0.0, bar.width());
                        if fill_w > 0.5 {
                            painter.rect_filled(Rect::from_min_size(bar.min, Vec2::new(fill_w.max(2.0), bar.height())), 2.0, BAR_FILL);
                        }
                    }
                    painter.text(Pos2::new(s1, cy), egui::Align2::RIGHT_CENTER, format_pct(pct), num_font.clone(), TEXT_NUM);
                }

                // --- Size & count cells ---
                painter.text(Pos2::new(cols.allocated.1, cy), egui::Align2::RIGHT_CENTER, format_bytes(node.allocated_size), num_font.clone(), TEXT_NUM);
                if let Some((_, l1)) = cols.logical {
                    painter.text(Pos2::new(l1, cy), egui::Align2::RIGHT_CENTER, format_bytes(node.logical_size), num_font.clone(), TEXT_NUM);
                }
                if let (true, Some((_, f1))) = (node.is_dir(), cols.files) {
                    painter.text(Pos2::new(f1, cy), egui::Align2::RIGHT_CENTER, format_count(node.file_count as u64), num_font.clone(), TEXT_NUM);
                }

                // --- Interaction ---
                let chevron_clicked = chevron_rect
                    .map(|r| ui.interact(r, ui.id().with(("chev", id)), Sense::click()).clicked())
                    .unwrap_or(false);
                let mods = ui.input(|i| i.modifiers);
                if check_clicked {
                    actions.push(Action::ToggleSelect(id));
                } else if chevron_clicked {
                    actions.push(Action::Toggle(id));
                    if self.selection.is_empty() {
                        actions.push(Action::Select(id));
                    }
                } else if resp.double_clicked() && !mods.command && !mods.shift {
                    if undeleted {
                        actions.push(Action::Select(id));
                        actions.push(Action::Recover(id));
                    } else if flat {
                        actions.push(Action::ShowInTree(id));
                    } else if node.is_dir() {
                        actions.push(Action::Toggle(id));
                        actions.push(Action::Zoom(id));
                    }
                } else if resp.clicked() {
                    if mods.command {
                        actions.push(Action::ToggleSelect(id));
                    } else if mods.shift {
                        actions.push(Action::RangeSelect(id));
                    } else {
                        actions.push(Action::Select(id));
                    }
                }

                let protected = self.is_protected(id);
                let resp = resp.on_hover_ui_at_pointer(|ui| {
                    ui.set_max_width(520.0);
                    ui.add(egui::Label::new(RichText::new(arena.full_path(id).to_string_lossy()).monospace()).wrap());
                    let mut line = format!(
                        "Allocated {} • Logical {}",
                        format_bytes(node.allocated_size),
                        format_bytes(node.logical_size)
                    );
                    if node.is_dir() {
                        line.push_str(&format!(" • {} files", format_count(node.file_count as u64)));
                    }
                    ui.label(line);
                    if undeleted {
                        ui.label(if partial {
                            "Permanently deleted. Part of its space has been reused, so a recovered copy may be damaged."
                        } else {
                            "Permanently deleted. Its data is still on the drive."
                        });
                    }
                });
                resp.context_menu(|ui| {
                    let path = arena.full_path(id);
                    if self.selection.len() > 1 && self.selection.contains(&id) {
                        let n = self.selection.len();
                        ui.label(RichText::new(format!("{} items selected", format_count(n as u64))).strong());
                        ui.separator();
                        let trashable = self.trash_targets().len();
                        let trash_btn = ui.add_enabled(
                            trashable > 0 && self.trash_rx.is_none(),
                            egui::Button::new(RichText::new(format!("Move {} to Trash", format_count(trashable as u64))).color(Color32::LIGHT_RED)),
                        );
                        if trash_btn.clicked() {
                            actions.push(Action::TrashSelected);
                            ui.close();
                        }
                        ui.separator();
                        let shred_btn = ui.add_enabled(
                            self.shred_job.is_none(),
                            egui::Button::new(RichText::new("Shred selected completely...").color(SHRED_COLOR)),
                        );
                        if shred_btn.clicked() {
                            actions.push(Action::ShredSelected);
                            ui.close();
                        }
                        let recoverable = self.recover_targets().len();
                        if recoverable > 0
                            && ui
                                .add_enabled(self.recover_rx.is_none(), egui::Button::new(format!("Recover {} files...", format_count(recoverable as u64))))
                                .clicked()
                        {
                            actions.push(Action::RecoverSelected);
                            ui.close();
                        }
                        if ui.button("Copy paths").clicked() {
                            ui.ctx().copy_text(self.selected_paths_text());
                            ui.close();
                        }
                        if ui.button("Clear selection").clicked() {
                            actions.push(Action::ClearSelection);
                            ui.close();
                        }
                        return;
                    }
                    if undeleted {
                        if ui.add_enabled(self.recover_rx.is_none(), egui::Button::new("Recover to...")).clicked() {
                            actions.push(Action::Select(id));
                            actions.push(Action::Recover(id));
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("Copy original path").clicked() {
                            ui.ctx().copy_text(path.to_string_lossy().into_owned());
                            ui.close();
                        }
                        if ui.button("Copy name").clicked() {
                            ui.ctx().copy_text(arena.node_name(id).to_string());
                            ui.close();
                        }
                        return;
                    }
                    if ui.button("Open").clicked() {
                        open_in_os(&path);
                        ui.close();
                    }
                    if ui.button(REVEAL_LABEL).clicked() {
                        reveal_in_os(&path);
                        ui.close();
                    }
                    if flat && ui.button("Show in folder tree").clicked() {
                        actions.push(Action::ShowInTree(id));
                        ui.close();
                    }
                    if ui.button("Focus treemap here").clicked() {
                        actions.push(Action::Zoom(id));
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Copy full path").clicked() {
                        ui.ctx().copy_text(path.to_string_lossy().into_owned());
                        ui.close();
                    }
                    if ui.button("Copy name").clicked() {
                        ui.ctx().copy_text(arena.node_name(id).to_string());
                        ui.close();
                    }
                    if id != 0 {
                        ui.separator();
                        let trash = ui.add_enabled(
                            !protected,
                            egui::Button::new(RichText::new(TRASH_LABEL).color(Color32::LIGHT_RED)),
                        );
                        let trash = if protected {
                            trash.on_disabled_hover_text("Clean this up through Windows or macOS instead")
                        } else {
                            trash
                        };
                        if trash.clicked() {
                            actions.push(Action::Select(id));
                            actions.push(Action::Trash(id));
                            ui.close();
                        }
                        ui.separator();
                        let shred_btn = ui.add_enabled(
                            !protected && self.shred_job.is_none(),
                            egui::Button::new(RichText::new("Shred completely...").color(SHRED_COLOR)),
                        );
                        if shred_btn.clicked() {
                            actions.push(Action::Select(id));
                            actions.push(Action::ShredSelected);
                            ui.close();
                        }
                    }
                });
            }
        });
        self.last_scroll_offset = output.state.offset.y;
        self.last_viewport_h = output.inner_rect.height();
    }

    /// Details and quick actions for the selected item, so they don't depend on
    /// discovering the right-click menu.
    fn render_selection_bar(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let Some(arena) = &self.arena else { return };
        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), SELECTION_BAR_H), Sense::hover());
        ui.painter().line_segment([rect.left_top(), rect.right_top()], Stroke::new(1.0, Color32::from_gray(55)));
        if self.selection.len() > 1 {
            let n = self.selection.len();
            let top = self.top_level(self.effective_selection());
            let bytes: u64 = top
                .iter()
                .map(|&i| {
                    let node = &arena.nodes[i as usize];
                    if self.use_allocated_size { node.allocated_size } else { node.logical_size }
                })
                .sum();
            let trashable = self.trash_targets().len();
            let recoverable = self.recover_targets().len();
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect.shrink2(Vec2::new(4.0, 3.0)))
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
            );
            let ui = &mut child;
            if ui.small_button("Clear").on_hover_text("Unselect everything (Esc)").clicked() {
                actions.push(Action::ClearSelection);
            }
            if ui.small_button("Copy paths").clicked() {
                ui.ctx().copy_text(self.selected_paths_text());
            }
            if recoverable > 0 {
                let b = ui.add_enabled(
                    self.recover_rx.is_none(),
                    egui::Button::new(
                        RichText::new(format!("Recover {}...", format_count(recoverable as u64)))
                            .color(Color32::from_rgb(120, 220, 140)),
                    )
                    .small(),
                );
                if b.on_hover_text("Copy the selected permanently deleted files out of the drive").clicked() {
                    actions.push(Action::RecoverSelected);
                }
            }
            let b = ui.add_enabled(
                trashable > 0 && self.trash_rx.is_none(),
                egui::Button::new(
                    RichText::new(format!("Move {} to Trash", format_count(trashable as u64))).color(Color32::LIGHT_RED),
                )
                .small(),
            );
            if b.on_hover_text("Move the selected items to the Recycle Bin / Trash (Delete)").clicked() {
                actions.push(Action::TrashSelected);
            }
            ui.separator();
            let b = ui.add_enabled(
                self.trash_rx.is_none() && self.shred_job.is_none(),
                egui::Button::new(RichText::new("Shred...").color(SHRED_COLOR)).small(),
            );
            if b.on_hover_text("Overwrite and destroy the selected items for good so they can't be recovered. Not the Trash.").clicked() {
                actions.push(Action::ShredSelected);
            }
            ui.label(
                RichText::new(format!("{} selected • {}", format_count(n as u64), format_bytes(bytes)))
                    .font(FontId::monospace(12.5))
                    .color(TEXT_NUM),
            );
            return;
        }
        let Some(id) = self.selected_node.filter(|&s| !arena.nodes[s as usize].is_deleted()) else {
            return;
        };
        let node = arena.nodes[id as usize];
        let path = arena.full_path(id);
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect.shrink2(Vec2::new(4.0, 3.0)))
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        let ui = &mut child;
        let protected = self.is_protected(id);
        let undeleted = node.flags & crate::arena::FLAG_UNDELETED != 0;
        if undeleted {
            let b = ui.add_enabled(
                self.recover_rx.is_none(),
                egui::Button::new(RichText::new("Recover...").color(Color32::from_rgb(120, 220, 140))).small(),
            );
            if b.on_hover_text("Copy this permanently deleted file back out of the drive").clicked() {
                actions.push(Action::Recover(id));
            }
        } else if id != 0 {
            let b = ui.add_enabled(
                !protected && self.trash_rx.is_none(),
                egui::Button::new(RichText::new("Move to Trash").color(Color32::LIGHT_RED)).small(),
            );
            if b.on_hover_text("Move to the Recycle Bin / Trash (Delete)").clicked() {
                actions.push(Action::Trash(id));
            }
            ui.separator();
            let b = ui.add_enabled(
                !protected && self.trash_rx.is_none() && self.shred_job.is_none(),
                egui::Button::new(RichText::new("Shred...").color(SHRED_COLOR)).small(),
            );
            if b.on_hover_text("Overwrite and destroy this for good so it can't be recovered. Not the Trash.").clicked() {
                actions.push(Action::ShredSelected);
            }
        }
        if ui.small_button("Copy path").clicked() {
            ui.ctx().copy_text(path.to_string_lossy().into_owned());
        }
        if !undeleted && ui.small_button("Reveal").on_hover_text(REVEAL_LABEL).clicked() {
            reveal_in_os(&path);
        }
        if !undeleted && self.is_flat() && ui.small_button("Show in tree").clicked() {
            actions.push(Action::ShowInTree(id));
        }
        let mut detail = format_bytes(if self.use_allocated_size { node.allocated_size } else { node.logical_size });
        if node.is_dir() {
            detail.push_str(&format!(" • {} files", format_count(node.file_count as u64)));
        }
        // Drop the size, then the path, when the window is too narrow for them.
        let detail_font = FontId::monospace(12.5);
        // Space left of the buttons laid out so far (right-to-left, so measure from the
        // left edge of what's been placed).
        let bar_left = rect.min.x + 4.0;
        let room_left = |ui: &egui::Ui| ui.min_rect().min.x - bar_left;
        if room_left(ui) > text_width(ui.painter(), &detail, &detail_font) + 120.0 {
            ui.label(RichText::new(detail).font(detail_font).color(TEXT_NUM));
            ui.separator();
        }
        // Remaining width: the path, shortened in the middle so the file name stays visible.
        let font = FontId::monospace(12.0);
        let full = path.to_string_lossy().into_owned();
        let room = room_left(ui) - 12.0;
        if room > 60.0 {
            let shown = elide_middle(&full, room, |s| text_width(ui.painter(), s, &font));
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.label(RichText::new(shown).font(font.clone()).color(TEXT))
                    .on_hover_text(full);
            });
        }
    }

    fn render_ext_panel(&mut self, ui: &mut egui::Ui) {
        let mut actions = Vec::new();
        ui.horizontal(|ui| {
            ui.strong("File types");
            if self.highlighted_ext.is_some() && ui.small_button("Clear").on_hover_text("Stop highlighting").clicked() {
                actions.push(Action::HighlightExt(None));
            }
        });
        ui.label(RichText::new("Click a type to highlight it in the treemap.").small().color(TEXT_DIM));
        ui.separator();

        if let Some(arena) = &self.arena {
            let allocated = self.use_allocated_size;
            let mut sorted: Vec<(u16, &ExtStat)> = arena
                .ext_stats
                .iter()
                .enumerate()
                .filter(|(_, s)| s.count > 0)
                .map(|(i, s)| (i as u16, s))
                .collect();
            let bytes = |s: &ExtStat| if allocated { s.allocated_bytes } else { s.logical_bytes };
            sorted.sort_unstable_by_key(|(_, s)| std::cmp::Reverse(bytes(s)));
            let total = sorted.len();
            let font = FontId::proportional(13.0);
            let num_font = FontId::monospace(12.0);

            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                for (ext_id, stat) in sorted.iter().take(200) {
                    let is_sel = self.highlighted_ext == Some(*ext_id);
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 20.0), Sense::click());
                    let painter = ui.painter_at(rect);
                    if is_sel {
                        painter.rect_filled(rect, 3.0, SELECTED_BG);
                    } else if resp.hovered() {
                        painter.rect_filled(rect, 3.0, HOVER_BG);
                    }
                    let cy = rect.center().y;
                    let swatch = Rect::from_center_size(Pos2::new(rect.min.x + 10.0, cy), Vec2::splat(11.0));
                    painter.rect_filled(swatch, 2.0, Color32::from_rgb(stat.color[0], stat.color[1], stat.color[2]));
                    let size_text = format_bytes(bytes(stat));
                    let size_w = text_width(&painter, &size_text, &num_font);
                    painter.text(Pos2::new(rect.max.x - 4.0, cy), egui::Align2::RIGHT_CENTER, &size_text, num_font.clone(), TEXT_NUM);
                    let name_x = rect.min.x + 22.0;
                    let name_w = rect.max.x - 4.0 - size_w - 8.0 - name_x;
                    let shown = elide_end(&stat.ext, name_w, |s| text_width(&painter, s, &font));
                    painter.text(Pos2::new(name_x, cy), egui::Align2::LEFT_CENTER, shown, font.clone(), TEXT);

                    let resp = resp.on_hover_text(format!(
                        "{} • {} files\nAllocated {} • Logical {}",
                        stat.ext,
                        format_count(stat.count),
                        format_bytes(stat.allocated_bytes),
                        format_bytes(stat.logical_bytes)
                    ));
                    if resp.clicked() {
                        actions.push(Action::HighlightExt(if is_sel { None } else { Some(*ext_id) }));
                    }
                }
                if total > 200 {
                    ui.label(RichText::new(format!("+ {} more types", format_count((total - 200) as u64))).small().color(TEXT_DIM));
                }
            });
        }
        self.apply(actions);
    }

    fn render_treemap_panel(&mut self, ui: &mut egui::Ui) {
        let mut actions = Vec::new();

        // Breadcrumb: every folder from the scan root to the treemap focus is clickable.
        if let Some(arena) = &self.arena {
            ui.horizontal(|ui| {
                let up = ui.add_enabled(self.treemap_root != 0, egui::Button::new("⬆").small());
                if up.on_hover_text("Up one level (Backspace or right-click the treemap)").clicked() {
                    let p = arena.nodes[self.treemap_root as usize].parent;
                    if p != INVALID_NODE {
                        actions.push(Action::TreemapRoot(p));
                    }
                }
                let mut chain = Vec::new();
                let mut cur = self.treemap_root;
                while cur != INVALID_NODE && chain.len() < 512 {
                    chain.push(cur);
                    cur = arena.nodes[cur as usize].parent;
                }
                chain.reverse();
                // Show the root, an ellipsis, and the last few levels when it's deep.
                let keep_tail = 4;
                let crumbs: Vec<Option<NodeId>> = if chain.len() > keep_tail + 2 {
                    std::iter::once(Some(chain[0]))
                        .chain(std::iter::once(None))
                        .chain(chain[chain.len() - keep_tail..].iter().map(|&c| Some(c)))
                        .collect()
                } else {
                    chain.iter().map(|&c| Some(c)).collect()
                };
                for (i, crumb) in crumbs.iter().enumerate() {
                    if i > 0 {
                        ui.label(RichText::new("›").color(TEXT_DIM));
                    }
                    match crumb {
                        None => {
                            ui.label(RichText::new("…").color(TEXT_DIM));
                        }
                        Some(id) => {
                            let name = arena.node_name(*id);
                            let short: String = if name.chars().count() > 28 {
                                name.chars().take(27).chain(std::iter::once('…')).collect()
                            } else {
                                name.to_string()
                            };
                            let is_last = *id == self.treemap_root;
                            let text = if is_last { RichText::new(short).strong() } else { RichText::new(short) };
                            if ui
                                .add(egui::Button::new(text).frame(false).small())
                                .on_hover_text(arena.full_path(*id).to_string_lossy())
                                .clicked()
                                && !is_last
                            {
                                actions.push(Action::TreemapRoot(*id));
                            }
                        }
                    }
                }
            });
        }
        self.apply(std::mem::take(&mut actions));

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

        let pointer_pos = canvas_resp.hover_pos();
        let clicked = canvas_resp.clicked();
        let double_clicked = canvas_resp.double_clicked();
        let secondary_clicked = canvas_resp.secondary_clicked();

        let Some(arena) = &self.arena else { return };
        let painter = ui.painter_at(canvas_rect);
        painter.rect_filled(canvas_rect, 0.0, Color32::from_gray(18));

        if self.cached_tiles.is_empty() {
            painter.text(canvas_rect.center(), egui::Align2::CENTER_CENTER, "This folder is empty.", FontId::proportional(14.0), TEXT_DIM);
        }

        let mut hovered: Option<(NodeId, Rect)> = None;
        // Outline the selected folder too, not just selected files: it's the union of the
        // tiles drawn for its contents.
        let selected_dir = self
            .selected_node
            .filter(|&s| arena.nodes[s as usize].is_dir() && s != self.treemap_root);
        let mut selected_dir_rect: Option<Rect> = None;

        for tile in &self.cached_tiles {
            let r = Rect::from_min_size(Pos2::new(tile.rect.x, tile.rect.y), Vec2::new(tile.rect.w, tile.rect.h));
            let node = &arena.nodes[tile.node_id as usize];
            let base_rgb = arena.ext_stats[node.ext_id as usize].color;
            let dimmed = self.highlighted_ext.map(|ext| ext != node.ext_id).unwrap_or(false);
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
            if r.width() > 6.0 && r.height() > 6.0 && !dimmed {
                let band = Rect::from_min_size(r.min, Vec2::new(r.width(), (r.height() * 0.28).min(8.0)));
                painter.rect_filled(band, CornerRadius::ZERO, Color32::from_rgba_unmultiplied(255, 255, 255, 26));
            }
            if self.selected_node == Some(tile.node_id) {
                painter.rect_stroke(r, CornerRadius::ZERO, Stroke::new(2.0, Color32::WHITE), StrokeKind::Inside);
            }
            if let Some(dir) = selected_dir {
                if is_descendant(arena, tile.node_id, dir, self.treemap_root) {
                    selected_dir_rect = Some(selected_dir_rect.map_or(r, |u| u.union(r)));
                }
            }
            if r.width() > 54.0 && r.height() > 18.0 {
                let font = FontId::proportional(11.0);
                let label = elide_end(arena.node_name(tile.node_id), r.width() - 8.0, |s| text_width(&painter, s, &font));
                painter.with_clip_rect(r.shrink(2.0)).text(
                    Pos2::new(r.min.x + 4.0, r.min.y + 3.0),
                    egui::Align2::LEFT_TOP,
                    label,
                    font,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 225),
                );
            }
            if pointer_pos.is_some_and(|p| r.contains(p)) {
                hovered = Some((tile.node_id, r));
            }
        }
        if let Some(r) = selected_dir_rect {
            painter.rect_stroke(r, CornerRadius::ZERO, Stroke::new(2.0, Color32::WHITE), StrokeKind::Inside);
        }
        if let Some((_, r)) = hovered {
            painter.rect_stroke(r, CornerRadius::ZERO, Stroke::new(1.5, Color32::from_rgba_unmultiplied(255, 255, 255, 180)), StrokeKind::Inside);
        }

        if secondary_clicked && self.treemap_root != 0 {
            let p = arena.nodes[self.treemap_root as usize].parent;
            if p != INVALID_NODE {
                actions.push(Action::TreemapRoot(p));
            }
        }

        if let Some((hid, _)) = hovered {
            let n = arena.nodes[hid as usize];
            let path = arena.full_path(hid);
            if clicked {
                actions.push(Action::ShowInTree(hid));
            }
            if double_clicked {
                actions.push(Action::Zoom(hid));
            }
            canvas_resp.on_hover_ui_at_pointer(|ui| {
                ui.set_max_width(520.0);
                ui.add(egui::Label::new(RichText::new(path.to_string_lossy()).strong()).wrap());
                ui.label(format!(
                    "Allocated {} • Logical {}",
                    format_bytes(n.allocated_size),
                    format_bytes(n.logical_size)
                ));
                ui.small("Click to select • Double-click to zoom in • Right-click to zoom out");
            });
        }
        self.apply(actions);
    }
}

// ----------------------------------------------------------------------------------
// Helpers
// ----------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Dir {
    Up,
    Down,
    Right,
}

/// `state`: 0 empty, 1 ticked, 2 some (dash). `visible` draws the empty box faintly when false.
fn paint_checkbox(painter: &Painter, r: Rect, state: u8, visible: bool) {
    let box_rect = r.shrink(3.0);
    let outline = if state != 0 {
        ACCENT
    } else if visible {
        Color32::from_gray(130)
    } else {
        Color32::from_gray(70)
    };
    if state != 0 {
        painter.rect_filled(box_rect, 2.0, Color32::from_rgb(40, 90, 150));
    }
    painter.rect_stroke(box_rect, 2.0, Stroke::new(1.2, outline), StrokeKind::Inside);
    let c = box_rect.center();
    match state {
        1 => {
            let s = Stroke::new(1.8, Color32::WHITE);
            painter.line_segment([Pos2::new(c.x - 3.5, c.y), Pos2::new(c.x - 1.0, c.y + 3.0)], s);
            painter.line_segment([Pos2::new(c.x - 1.0, c.y + 3.0), Pos2::new(c.x + 3.5, c.y - 3.0)], s);
        }
        2 => {
            painter.line_segment(
                [Pos2::new(c.x - 3.0, c.y), Pos2::new(c.x + 3.0, c.y)],
                Stroke::new(1.8, Color32::WHITE),
            );
        }
        _ => {}
    }
}

fn paint_triangle(painter: &Painter, c: Pos2, r: f32, dir: Dir, color: Color32) {
    let pts = match dir {
        Dir::Right => vec![Pos2::new(c.x - r * 0.6, c.y - r), Pos2::new(c.x + r * 0.8, c.y), Pos2::new(c.x - r * 0.6, c.y + r)],
        Dir::Down => vec![Pos2::new(c.x - r, c.y - r * 0.6), Pos2::new(c.x + r, c.y - r * 0.6), Pos2::new(c.x, c.y + r * 0.8)],
        Dir::Up => vec![Pos2::new(c.x - r, c.y + r * 0.6), Pos2::new(c.x, c.y - r * 0.8), Pos2::new(c.x + r, c.y + r * 0.6)],
    };
    painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// Folder glyph: a tab plus a body; the open variant gets a lighter front flap.
fn paint_folder_icon(painter: &Painter, r: Rect, open: bool) {
    let back = Color32::from_rgb(196, 152, 64);
    let front = Color32::from_rgb(232, 186, 88);
    let body = Rect::from_min_max(Pos2::new(r.min.x, r.min.y + 3.0), Pos2::new(r.max.x, r.max.y - 1.0));
    let tab = Rect::from_min_max(Pos2::new(r.min.x, r.min.y + 1.0), Pos2::new(r.min.x + r.width() * 0.45, r.min.y + 4.0));
    painter.rect_filled(tab, 1.5, back);
    painter.rect_filled(body, 2.0, back);
    if open {
        let flap = vec![
            Pos2::new(body.min.x + 2.5, body.min.y + 3.5),
            Pos2::new(body.max.x + 1.0, body.min.y + 3.5),
            Pos2::new(body.max.x - 1.5, body.max.y),
            Pos2::new(body.min.x, body.max.y),
        ];
        painter.add(Shape::convex_polygon(flap, front, Stroke::NONE));
    } else {
        let front_rect = Rect::from_min_max(Pos2::new(body.min.x, body.min.y + 2.5), body.max);
        painter.rect_filled(front_rect, 2.0, front);
    }
}

/// File glyph: a page with a folded corner.
fn paint_file_icon(painter: &Painter, r: Rect) {
    let page = Color32::from_gray(200);
    let fold = Color32::from_gray(140);
    let w = r.height() * 0.78;
    let x0 = r.center().x - w / 2.0;
    let x1 = x0 + w;
    let (y0, y1) = (r.min.y, r.max.y);
    let c = 4.0;
    let outline = vec![
        Pos2::new(x0, y0),
        Pos2::new(x1 - c, y0),
        Pos2::new(x1, y0 + c),
        Pos2::new(x1, y1),
        Pos2::new(x0, y1),
    ];
    painter.add(Shape::convex_polygon(outline, page, Stroke::NONE));
    painter.add(Shape::convex_polygon(
        vec![Pos2::new(x1 - c, y0), Pos2::new(x1, y0 + c), Pos2::new(x1 - c, y0 + c)],
        fold,
        Stroke::NONE,
    ));
}

fn text_width(painter: &Painter, s: &str, font: &FontId) -> f32 {
    painter.layout_no_wrap(s.to_owned(), font.clone(), TEXT).size().x
}

/// Is `node` inside `dir`? Stops at the treemap root (tiles never sit above it).
fn is_descendant(arena: &DriveArena, mut node: NodeId, dir: NodeId, stop: NodeId) -> bool {
    for _ in 0..64 {
        if node == dir {
            return true;
        }
        if node == stop || node == INVALID_NODE {
            return false;
        }
        node = arena.nodes[node as usize].parent;
    }
    false
}

/// Case-insensitive, allocation-free name comparison.
fn cmp_names(a: &str, b: &str) -> CmpOrdering {
    a.chars()
        .flat_map(char::to_lowercase)
        .cmp(b.chars().flat_map(char::to_lowercase))
}

fn compare_nodes(arena: &DriveArena, sort: Sort, a: NodeId, b: NodeId) -> CmpOrdering {
    let (na, nb) = (&arena.nodes[a as usize], &arena.nodes[b as usize]);
    let ord = match sort.key {
        SortKey::Name => {
            // Folders stay on top in both directions, like a file manager.
            let dirs_first = nb.is_dir().cmp(&na.is_dir());
            if dirs_first != CmpOrdering::Equal {
                return dirs_first;
            }
            cmp_names(arena.node_name(a), arena.node_name(b))
        }
        SortKey::Allocated => na.allocated_size.cmp(&nb.allocated_size),
        SortKey::Logical => na.logical_size.cmp(&nb.logical_size),
        SortKey::Files => na.file_count.cmp(&nb.file_count),
    };
    let ord = if sort.descending { ord.reverse() } else { ord };
    // Stable, predictable tie-break: larger first, then by name.
    ord.then_with(|| nb.allocated_size.cmp(&na.allocated_size))
        .then_with(|| cmp_names(arena.node_name(a), arena.node_name(b)))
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

/// Upper-case drive letter of a `C:\...` path, if it has one.
fn drive_letter_of(path: &std::path::Path) -> Option<char> {
    let b = path.to_str()?.as_bytes();
    (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()).then(|| (b[0] as char).to_ascii_uppercase())
}

/// One status line for a finished recovery of one or more files.
fn recover_summary(results: &RecoverResult) -> String {
    if let [(name, one)] = results.as_slice() {
        return match one {
            Ok((path, bytes, 0)) => {
                format!("Recovered {} ({}) to {}", file_label(path), format_bytes(*bytes), path.display())
            }
            Ok((path, bytes, lost)) => format!(
                "Recovered {} to {}, but {} of its {} had been overwritten and was replaced with zeros. Expect damage.",
                file_label(path),
                path.display(),
                format_bytes(*lost),
                format_bytes(*bytes)
            ),
            Err(e) => format!("Couldn't recover {}: {}", name, e),
        };
    }
    let (mut ok, mut damaged, mut failed, mut bytes) = (0usize, 0usize, 0usize, 0u64);
    let mut folder = None;
    for (_, r) in results {
        match r {
            Ok((path, b, lost)) => {
                ok += 1;
                bytes += b;
                damaged += (*lost > 0) as usize;
                folder = folder.or_else(|| path.parent().map(|p| p.to_path_buf()));
            }
            Err(_) => failed += 1,
        }
    }
    let mut msg = format!("Recovered {} of {} files ({})", ok, results.len(), format_bytes(bytes));
    if let Some(f) = folder {
        msg.push_str(&format!(" to {}", f.display()));
    }
    if damaged > 0 {
        msg.push_str(&format!(". {} had overwritten parts and may be damaged", damaged));
    }
    if failed > 0 {
        msg.push_str(&format!(". {} couldn't be recovered (their space was reused)", failed));
    }
    msg.push('.');
    msg
}

fn file_label(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

#[cfg(windows)]
fn recover_file(drive: char, record: u64, name: &str, dest: &std::path::Path) -> RecoverOne {
    crate::scanner::windows::recover_deleted_file(drive, record, name, dest)
        .map(|r| (r.path, r.bytes, r.lost_bytes))
}

#[cfg(not(windows))]
fn recover_file(_drive: char, _record: u64, _name: &str, _dest: &std::path::Path) -> RecoverOne {
    Err("Recovering deleted files is only available on Windows (NTFS).".into())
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
    use crate::arena::FLAG_DIR;

    #[test]
    fn recover_summary_reports_one_or_many() {
        let ok = |n: &str, lost: u64| (n.to_string(), Ok((PathBuf::from("E:\\out").join(n), 2048u64, lost)));
        let single = recover_summary(&vec![ok("a.txt", 0)]);
        assert!(single.starts_with("Recovered a.txt (2.00 KB) to "), "{single}");
        let many = recover_summary(&vec![ok("a", 0), ok("b", 512), ("c".to_string(), Err("gone".into()))]);
        assert!(many.contains("Recovered 2 of 3 files"), "{many}");
        assert!(many.contains("1 had overwritten parts"), "{many}");
        assert!(many.contains("1 couldn't be recovered"), "{many}");
    }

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

    #[test]
    fn columns_never_overlap_and_drop_logical_when_narrow() {
        for width in [300.0f32, 520.0, 700.0, 900.0, 1600.0] {
            let c = Columns::layout(0.0, width);
            let mut spans = vec![c.name, c.allocated];
            spans.extend(c.share);
            spans.extend(c.logical);
            spans.extend(c.files);
            spans.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            for w in spans.windows(2) {
                assert!(w[0].1 <= w[1].0, "width {width}: {:?} overlaps {:?}", w[0], w[1]);
            }
            assert!(spans.iter().all(|s| s.1 <= width));
            assert!(c.name.1 - c.name.0 >= 140.0, "width {width}: name column too narrow");
            assert_eq!(c.logical.is_some(), width > 760.0);
            assert_eq!(c.share.is_some(), width >= 520.0, "width {width}");
        }
    }

    #[test]
    fn sorting_by_name_keeps_folders_first_in_both_directions() {
        let mut a = DriveArena::with_capacity(PathBuf::from("/r"), 8);
        let f_b = a.push_node(0, "b.txt", 5, 5, 0);
        let d_z = a.push_node(0, "Zeta", 0, 0, FLAG_DIR);
        let f_a = a.push_node(0, "A.txt", 50, 50, 0);
        let d_a = a.push_node(0, "alpha", 0, 0, FLAG_DIR);
        a.finalize_hierarchy();
        let sorted = |s: Sort| {
            let mut v = vec![f_b, d_z, f_a, d_a];
            v.sort_by(|&x, &y| compare_nodes(&a, s, x, y));
            v
        };
        assert_eq!(sorted(Sort { key: SortKey::Name, descending: false }), vec![d_a, d_z, f_a, f_b]);
        assert_eq!(sorted(Sort { key: SortKey::Name, descending: true }), vec![d_z, d_a, f_b, f_a]);
        assert_eq!(sorted(Sort { key: SortKey::Allocated, descending: true })[0], f_a);
    }
}
