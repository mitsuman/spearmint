use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use eframe::egui::{
    self, Align, Align2, Color32, CursorIcon, FontId, Frame, Id, Key, Layout, Margin, Modifiers,
    Pos2, Rect, RichText, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2,
};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::config::{self, Config, ThemeName};
use crate::fs::{
    self, build_rows, DiskInfo, Entry, EntryKind, JumpResult, Listing, Place, Preview, SortKey,
    SortSpec, TransferOp, TransferOutcome, TransferProgress,
};
use crate::sprites;
use crate::theme::{self, body_font, display_bold_font, display_font, mono_font, Palette};

const ROW_H: f32 = 26.0;
const TOPBAR_H: f32 = 50.0;
const FNBAR_H: f32 = 40.0;
const HEADER_H: f32 = 34.0;
const COL_H: f32 = 24.0;
const FOOTER_H: f32 = 24.0;
const PANE_GAP: f32 = 12.0;
const DATE_W: f32 = 122.0;
const SIZE_W: f32 = 78.0;

// ---------------------------------------------------------------------------
// Small state types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Left,
    Right,
}

impl Side {
    fn index(self) -> usize {
        match self {
            Side::Left => 0,
            Side::Right => 1,
        }
    }

    fn other(self) -> Self {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }

    fn badge(self) -> &'static str {
        match self {
            Side::Left => "L",
            Side::Right => "R",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum LoadPurpose {
    Initial,
    Navigate { select: Option<PathBuf> },
    Refresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FunctionKey {
    Help,
    Rename,
    View,
    Edit,
    Copy,
    Move,
    NewFolder,
    Delete,
    Pattern,
    Quit,
}

impl FunctionKey {
    const ALL: [(FunctionKey, &'static str, &'static str); 10] = [
        (FunctionKey::Help, "F1", "ヘルプ"),
        (FunctionKey::Rename, "F2", "名前変更"),
        (FunctionKey::View, "F3", "閲覧"),
        (FunctionKey::Edit, "F4", "編集"),
        (FunctionKey::Copy, "F5", "コピー"),
        (FunctionKey::Move, "F6", "移動"),
        (FunctionKey::NewFolder, "F7", "新規フォルダ"),
        (FunctionKey::Delete, "F8", "ゴミ箱"),
        (FunctionKey::Pattern, "F9", "選択"),
        (FunctionKey::Quit, "F10", "終了"),
    ];
}

#[derive(Clone, Debug)]
enum PromptKind {
    NewFolder,
    Rename {
        source: PathBuf,
        original_name: String,
    },
}

#[derive(Clone, Debug)]
enum Modal {
    Help,
    Settings,
    Places {
        places: Vec<Place>,
    },
    Jump {
        input: String,
        error: Option<String>,
        focus: bool,
    },
    Prompt {
        kind: PromptKind,
        value: String,
        error: Option<String>,
        focus: bool,
    },
    Pattern {
        input: String,
        error: Option<String>,
        focus: bool,
    },
    Conflict {
        op: TransferOp,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        origin: Option<Side>,
        conflicts: Vec<String>,
    },
    Progress {
        op: TransferOp,
    },
    Preview {
        path: PathBuf,
        preview: Preview,
    },
    Editor {
        path: PathBuf,
        original: String,
        text: String,
        error: Option<String>,
        focus: bool,
    },
    ConfirmDelete {
        paths: Vec<PathBuf>,
    },
    ConfirmQuit,
    Alert {
        title: String,
        message: String,
    },
}

impl Modal {
    fn title(&self) -> String {
        match self {
            Modal::Help => "ヘルプ / ショートカット".to_owned(),
            Modal::Settings => "設定".to_owned(),
            Modal::Places { .. } => "場所を開く".to_owned(),
            Modal::Jump { .. } => "パスを入力".to_owned(),
            Modal::Prompt { kind, .. } => match kind {
                PromptKind::NewFolder => "新しいフォルダ".to_owned(),
                PromptKind::Rename { .. } => "名前を変更".to_owned(),
            },
            Modal::Pattern { .. } => "パターンで選択".to_owned(),
            Modal::Conflict { op, .. } => match op {
                TransferOp::Copy => "同名の項目があります（コピー）".to_owned(),
                TransferOp::Move => "同名の項目があります（移動）".to_owned(),
            },
            Modal::Progress { op } => format!("{}…", op.gerund()),
            Modal::Preview { path, .. } => format!("閲覧: {}", display_name(path)),
            Modal::Editor {
                path,
                original,
                text,
                ..
            } => {
                let dirty = if text != original { " *" } else { "" };
                format!("編集: {}{}", display_name(path), dirty)
            }
            Modal::ConfirmDelete { paths } => format!("{} 件をゴミ箱へ移動", paths.len()),
            Modal::ConfirmQuit => "終了しますか？".to_owned(),
            Modal::Alert { title, .. } => title.clone(),
        }
    }

    fn width(&self) -> f32 {
        match self {
            Modal::Help => 740.0,
            Modal::Settings => 600.0,
            Modal::Places { .. } => 560.0,
            Modal::Jump { .. } => 650.0,
            Modal::Prompt { .. } => 470.0,
            Modal::Pattern { .. } => 520.0,
            Modal::Conflict { .. } => 550.0,
            Modal::Progress { .. } => 560.0,
            Modal::Preview { .. } => 900.0,
            Modal::Editor { .. } => 900.0,
            Modal::ConfirmDelete { .. } => 520.0,
            Modal::ConfirmQuit => 420.0,
            Modal::Alert { .. } => 540.0,
        }
    }

    fn dismissible(&self) -> bool {
        !matches!(self, Modal::Progress { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ModalAction {
    Close,
    SubmitJump,
    SubmitPrompt,
    SubmitPattern,
    ClearMarks,
    EditorSave,
    EditorDiscard,
    ConflictOverwrite,
    ConflictSkip,
    ConflictCancel,
    CancelTransfer,
    SetTheme(ThemeName),
    ToggleHidden,
    ToggleScanlines,
    GotoPlace(PathBuf, Side),
    ConfirmDelete,
    ConfirmQuit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TopAction {
    Swap,
    Places,
    ToggleHidden,
    Settings,
}

#[derive(Clone, Debug)]
enum PaneAction {
    Activate(Side),
    Up(Side),
    Refresh(Side),
    EditPath(Side),
    Sort(Side, SortKey),
    OpenRow(Side, usize),
    Retry(Side),
    ContextMenu(Side, Pos2),
}

#[derive(Clone, Debug)]
struct Toast {
    text: String,
    error: bool,
    born: Instant,
}

#[derive(Clone, Debug)]
struct ActiveJob {
    id: u64,
    op: TransferOp,
    origin: Option<Side>,
    cancel: Arc<AtomicBool>,
    cancel_requested: bool,
}

#[derive(Clone, Debug)]
struct ContextMenuState {
    pos: Pos2,
    side: Side,
    rect: Option<Rect>,
}

pub(crate) enum AppEvent {
    Listing {
        side: Side,
        seq: u64,
        purpose: LoadPurpose,
        result: Result<Listing, String>,
    },
    FsChanged(Side),
    TransferProgress {
        job_id: u64,
        progress: TransferProgress,
    },
    TransferDone {
        job_id: u64,
        result: Result<TransferOutcome, String>,
    },
    TrashDone {
        side: Option<Side>,
        results: Vec<(PathBuf, Result<(), String>)>,
    },
    #[cfg(target_os = "macos")]
    Menu(String),
}

// ---------------------------------------------------------------------------
// Pane model
// ---------------------------------------------------------------------------

struct Pane {
    path: PathBuf,
    parent: Option<PathBuf>,
    entries: Vec<Entry>,
    rows: Vec<Entry>,
    cursor: usize,
    marked: HashSet<PathBuf>,
    sort: SortSpec,
    disk: Option<DiskInfo>,
    loading: bool,
    loaded: bool,
    error: Option<String>,
    seq: u64,
    scroll_offset: f32,
    scroll_to_cursor: bool,
    last_list_height: f32,
    last_visible_rows: usize,
}

impl Pane {
    fn new(path: PathBuf, sort: SortSpec) -> Self {
        Self {
            path,
            parent: None,
            entries: Vec::new(),
            rows: Vec::new(),
            cursor: 0,
            marked: HashSet::new(),
            sort,
            disk: None,
            loading: false,
            loaded: false,
            error: None,
            seq: 0,
            scroll_offset: 0.0,
            scroll_to_cursor: false,
            last_list_height: 0.0,
            last_visible_rows: 12,
        }
    }

    fn current(&self) -> Option<&Entry> {
        self.rows.get(self.cursor)
    }

    fn current_real(&self) -> Option<&Entry> {
        self.current().filter(|e| !e.is_parent())
    }

    fn first_real_index(&self) -> Option<usize> {
        self.rows.iter().position(|e| !e.is_parent())
    }

    fn real_count(&self) -> usize {
        self.rows.iter().filter(|e| !e.is_parent()).count()
    }

    fn marked_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|e| !e.is_parent() && self.marked.contains(&e.path))
            .count()
    }

    fn targets(&self) -> Vec<PathBuf> {
        let marked: Vec<PathBuf> = self
            .rows
            .iter()
            .filter(|e| !e.is_parent() && self.marked.contains(&e.path))
            .map(|e| e.path.clone())
            .collect();
        if !marked.is_empty() {
            marked
        } else {
            self.current_real()
                .map(|e| e.path.clone())
                .into_iter()
                .collect()
        }
    }

    fn select_path(&mut self, path: &Path) -> bool {
        if let Some(index) = self.rows.iter().position(|e| e.path == path) {
            self.cursor = index;
            self.scroll_to_cursor = true;
            true
        } else {
            false
        }
    }

    fn clamp_cursor(&mut self) {
        if self.rows.is_empty() {
            self.cursor = 0;
        } else if self.cursor >= self.rows.len() {
            self.cursor = self.rows.len() - 1;
        }
    }

    fn set_cursor(&mut self, index: usize) {
        if index < self.rows.len() && self.cursor != index {
            self.cursor = index;
            self.scroll_to_cursor = true;
        }
    }

    fn move_cursor(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let last = self.rows.len() - 1;
        let next = if delta < 0 {
            self.cursor.saturating_sub(delta.unsigned_abs())
        } else {
            (self.cursor + delta as usize).min(last)
        };
        if next != self.cursor {
            self.cursor = next;
            self.scroll_to_cursor = true;
        }
    }

    fn move_page(&mut self, pages: f32) {
        if self.rows.is_empty() {
            return;
        }
        let step = ((self.last_visible_rows.max(2) - 1) as f32 * pages.abs())
            .round()
            .max(1.0) as isize;
        if pages >= 0.0 {
            self.move_cursor(step);
        } else {
            self.move_cursor(-step);
        }
    }

    fn set_sort(&mut self, sort: SortSpec, show_hidden: bool) -> bool {
        let old_cursor_path = self.current().map(|e| e.path.clone());
        let old_index = self.cursor;
        let prev = self.sort;
        self.sort = sort;
        self.rebuild_rows(show_hidden, old_cursor_path.as_deref(), Some(old_index));
        prev != sort
    }

    fn rebuild_rows(
        &mut self,
        show_hidden: bool,
        prefer_path: Option<&Path>,
        fallback_index: Option<usize>,
    ) {
        let old_path = prefer_path
            .map(Path::to_path_buf)
            .or_else(|| self.current().map(|e| e.path.clone()));
        let old_index = fallback_index.unwrap_or(self.cursor);
        self.rows = build_rows(
            &self.entries,
            self.parent.as_deref(),
            self.sort,
            show_hidden,
        );
        let new_cursor = old_path
            .and_then(|path| self.rows.iter().position(|e| e.path == path))
            .unwrap_or_else(|| {
                if self.rows.is_empty() {
                    0
                } else {
                    old_index.min(self.rows.len() - 1)
                }
            });
        self.cursor = new_cursor;
        let visible: HashSet<&PathBuf> = self.rows.iter().map(|e| &e.path).collect();
        self.marked.retain(|p| visible.contains(p));
        self.scroll_to_cursor = true;
    }

    fn apply_listing(&mut self, listing: Listing, show_hidden: bool, purpose: &LoadPurpose) {
        let prev_path = self.current().map(|e| e.path.clone());
        let prev_index = self.cursor;
        self.path = listing.path;
        self.parent = listing.parent;
        self.entries = listing.entries;
        self.disk = listing.disk;
        self.rows = build_rows(
            &self.entries,
            self.parent.as_deref(),
            self.sort,
            show_hidden,
        );

        match purpose {
            LoadPurpose::Refresh => {
                if let Some(path) = prev_path {
                    if let Some(index) = self.rows.iter().position(|e| e.path == path) {
                        self.cursor = index;
                    } else {
                        self.cursor = prev_index.min(self.rows.len().saturating_sub(1));
                    }
                } else {
                    self.cursor = prev_index.min(self.rows.len().saturating_sub(1));
                }
                let visible: HashSet<&PathBuf> = self.rows.iter().map(|e| &e.path).collect();
                self.marked.retain(|p| visible.contains(p));
                self.clamp_cursor();
            }
            LoadPurpose::Navigate { select } => {
                self.marked.clear();
                self.cursor = select
                    .as_ref()
                    .and_then(|path| self.rows.iter().position(|e| &e.path == path))
                    .or_else(|| self.first_real_index())
                    .unwrap_or(0);
                self.scroll_offset = 0.0;
                self.scroll_to_cursor = true;
                self.clamp_cursor();
            }
            LoadPurpose::Initial => {
                self.marked.clear();
                self.cursor = self.first_real_index().unwrap_or(0);
                self.scroll_offset = 0.0;
                self.scroll_to_cursor = true;
                self.clamp_cursor();
            }
        }
        self.loading = false;
        self.loaded = true;
        self.error = None;
    }

    fn mark_current_and_advance(&mut self) {
        let Some(entry) = self.current() else {
            return;
        };
        if entry.is_parent() {
            return;
        }
        let path = entry.path.clone();
        if !self.marked.remove(&path) {
            self.marked.insert(path);
        }
        if self.cursor + 1 < self.rows.len() {
            self.cursor += 1;
            self.scroll_to_cursor = true;
        }
    }

    fn toggle_mark_at(&mut self, index: usize) {
        let Some(entry) = self.rows.get(index) else {
            return;
        };
        if entry.is_parent() {
            return;
        }
        let path = entry.path.clone();
        if !self.marked.remove(&path) {
            self.marked.insert(path);
        }
    }

    fn mark_all(&mut self) {
        for entry in &self.rows {
            if !entry.is_parent() {
                self.marked.insert(entry.path.clone());
            }
        }
    }

    fn clear_marks(&mut self) {
        self.marked.clear();
    }

    fn mark_pattern(&mut self, patterns: &[String]) -> usize {
        self.marked.clear();
        let mut count = 0;
        for entry in &self.rows {
            if entry.is_parent() {
                continue;
            }
            if patterns.iter().any(|pat| glob_match_ci(pat, &entry.name)) {
                self.marked.insert(entry.path.clone());
                count += 1;
            }
        }
        count
    }
}

// ---------------------------------------------------------------------------
// Application
// ---------------------------------------------------------------------------

pub struct SpearmintApp {
    ctx: egui::Context,
    tx: Sender<AppEvent>,
    rx: Receiver<AppEvent>,
    left: Pane,
    right: Pane,
    active: Side,
    home: PathBuf,
    palette: Palette,
    theme: ThemeName,
    show_hidden: bool,
    scanlines: bool,
    config: Config,
    modal: Option<Modal>,
    toast: Option<Toast>,
    active_job: Option<ActiveJob>,
    transfer_progress: Option<TransferProgress>,
    next_job_id: u64,
    pending_trash: bool,
    fs_refresh_due: [Option<Instant>; 2],
    watchers: [Option<RecommendedWatcher>; 2],
    watched_paths: [Option<PathBuf>; 2],
    pending_focus: Option<(Side, PathBuf)>,
    type_buffer: String,
    type_buffer_at: Option<Instant>,
    context_menu: Option<ContextMenuState>,
    pane_rects: [Rect; 2],
    #[cfg(target_os = "macos")]
    _menu: Option<muda::Menu>,
}

impl SpearmintApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::install_fonts(&cc.egui_ctx);
        let config = config::load_config();
        let palette = Palette::new(config.theme);
        theme::apply(&cc.egui_ctx, &palette);

        let mut home = fs::home_dir();
        if !home.is_dir() {
            home = nearest_existing_dir(&home)
                .or_else(|| home.ancestors().last().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from("/"));
        }
        let home = fs::absolute_path(&home).unwrap_or(home);

        let left_path = initial_path(config.left_path.as_deref(), &home);
        let right_path = initial_path(config.right_path.as_deref(), &home);
        let (tx, rx) = mpsc::channel();

        let mut app = Self {
            ctx: cc.egui_ctx.clone(),
            tx,
            rx,
            left: Pane::new(left_path.clone(), config.sort_left),
            right: Pane::new(right_path.clone(), config.sort_right),
            active: Side::Left,
            home,
            palette,
            theme: config.theme,
            show_hidden: config.show_hidden,
            scanlines: config.scanlines,
            config,
            modal: None,
            toast: None,
            active_job: None,
            transfer_progress: None,
            next_job_id: 1,
            pending_trash: false,
            fs_refresh_due: [None, None],
            watchers: [None, None],
            watched_paths: [None, None],
            pending_focus: None,
            type_buffer: String::new(),
            type_buffer_at: None,
            context_menu: None,
            pane_rects: [
                Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 500.0)),
                Rect::from_min_size(Pos2::new(512.0, 0.0), Vec2::new(500.0, 500.0)),
            ],
            #[cfg(target_os = "macos")]
            _menu: None,
        };
        app.request_listing(Side::Left, left_path, LoadPurpose::Initial);
        app.request_listing(Side::Right, right_path, LoadPurpose::Initial);
        #[cfg(target_os = "macos")]
        {
            app._menu = crate::menu::build(app.tx.clone(), app.ctx.clone());
        }
        app
    }

    fn pane(&self, side: Side) -> &Pane {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }

    fn pane_mut(&mut self, side: Side) -> &mut Pane {
        match side {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
        }
    }

    fn request_listing(&mut self, side: Side, path: PathBuf, purpose: LoadPurpose) {
        {
            let pane = self.pane_mut(side);
            pane.seq += 1;
            pane.loading = true;
            if matches!(purpose, LoadPurpose::Initial) {
                pane.loaded = false;
                pane.error = None;
            }
            if matches!(purpose, LoadPurpose::Navigate { .. } | LoadPurpose::Initial)
                && self.pending_focus.as_ref().is_some_and(|(s, _)| *s == side)
            {
                self.pending_focus = None;
            }
        }
        let seq = self.pane(side).seq;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let display_path = path.clone();
        thread::spawn(move || {
            let result = fs::list_dir(&display_path);
            let _ = tx.send(AppEvent::Listing {
                side,
                seq,
                purpose,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn refresh_pane(&mut self, side: Side) {
        let path = self.pane(side).path.clone();
        self.request_listing(side, path, LoadPurpose::Refresh);
    }

    fn refresh_both(&mut self) {
        for side in [Side::Left, Side::Right] {
            self.refresh_pane(side);
        }
    }

    fn navigate(&mut self, side: Side, path: PathBuf, select: Option<PathBuf>) {
        if self.pane(side).path == path && select.is_none() && self.pane(side).loaded {
            self.refresh_pane(side);
            return;
        }
        self.request_listing(side, path, LoadPurpose::Navigate { select });
    }

    fn go_up(&mut self, side: Side) {
        let pane = self.pane(side);
        if let Some(parent) = pane.parent.clone() {
            let select = Some(pane.path.clone());
            self.navigate(side, parent, select);
        } else {
            self.show_toast("これ以上上のフォルダはありません", false);
        }
    }

    fn handle_listing_event(
        &mut self,
        side: Side,
        seq: u64,
        purpose: LoadPurpose,
        result: Result<Listing, String>,
    ) {
        if self.pane(side).seq != seq {
            return;
        }
        match result {
            Ok(listing) => {
                {
                    let show_hidden = self.show_hidden;
                    let pane = self.pane_mut(side);
                    pane.apply_listing(listing, show_hidden, &purpose);
                }
                if let Some((pending_side, path)) = self.pending_focus.clone() {
                    if pending_side == side {
                        let pane = self.pane_mut(side);
                        if pane.select_path(&path) {
                            self.pending_focus = None;
                        }
                    }
                }
                let path = self.pane(side).path.clone();
                self.ensure_watcher(side, &path);
                self.save_config_if_changed();
                self.ctx.request_repaint();
            }
            Err(err) => {
                let current_path = self.pane(side).path.clone();
                let allow_fallback = matches!(purpose, LoadPurpose::Refresh | LoadPurpose::Initial);
                if allow_fallback {
                    let start = current_path.parent().map(Path::to_path_buf);
                    if let Some(fallback) = start.as_deref().and_then(nearest_existing_dir) {
                        if fallback != current_path {
                            if matches!(purpose, LoadPurpose::Refresh) {
                                self.show_toast(
                                    "フォルダを開けないため、上位フォルダを表示します",
                                    true,
                                );
                            }
                            self.request_listing(side, fallback, LoadPurpose::Initial);
                            return;
                        }
                    }
                }
                {
                    let pane = self.pane_mut(side);
                    pane.loading = false;
                    if !pane.loaded || matches!(purpose, LoadPurpose::Initial) {
                        pane.loaded = false;
                        pane.error = Some(err.clone());
                    }
                }
                if !matches!(purpose, LoadPurpose::Initial) {
                    self.show_toast(err, true);
                }
            }
        }
    }

    fn process_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                AppEvent::Listing {
                    side,
                    seq,
                    purpose,
                    result,
                } => self.handle_listing_event(side, seq, purpose, result),
                AppEvent::FsChanged(side) => {
                    if self.active_job.is_none() && !self.pending_trash {
                        let idx = side.index();
                        if self.fs_refresh_due[idx].is_none() {
                            self.fs_refresh_due[idx] =
                                Some(Instant::now() + Duration::from_millis(220));
                        }
                    }
                }
                AppEvent::TransferProgress { job_id, progress } => {
                    if self.active_job.as_ref().is_some_and(|j| j.id == job_id) {
                        self.transfer_progress = Some(progress);
                    }
                }
                AppEvent::TransferDone { job_id, result } => {
                    self.handle_transfer_done(job_id, result)
                }
                AppEvent::TrashDone { side, results } => self.handle_trash_done(side, results),
                #[cfg(target_os = "macos")]
                AppEvent::Menu(id) => self.handle_menu(&id),
            }
        }
    }

    fn process_due_refreshes(&mut self, ctx: &egui::Context) {
        if self.active_job.is_some() || self.pending_trash {
            self.fs_refresh_due = [None, None];
            return;
        }
        let now = Instant::now();
        for side in [Side::Left, Side::Right] {
            let idx = side.index();
            let Some(due) = self.fs_refresh_due[idx] else {
                continue;
            };
            if now >= due {
                self.fs_refresh_due[idx] = None;
                if !self.pane(side).loading {
                    self.refresh_pane(side);
                }
            } else {
                ctx.request_repaint_after(due - now);
            }
        }
    }

    fn ensure_watcher(&mut self, side: Side, path: &Path) {
        let idx = side.index();
        if self.watched_paths[idx].as_deref() == Some(path) {
            return;
        }
        self.watchers[idx] = None;
        self.watched_paths[idx] = Some(path.to_path_buf());
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let callback = move |res: notify::Result<notify::Event>| {
            if res.is_ok() {
                let _ = tx.send(AppEvent::FsChanged(side));
                ctx.request_repaint();
            }
        };
        if let Ok(mut watcher) = notify::recommended_watcher(callback) {
            if watcher.watch(path, RecursiveMode::NonRecursive).is_ok() {
                self.watchers[idx] = Some(watcher);
            }
        }
    }

    fn save_config_if_changed(&mut self) {
        let left = self.left.path.to_string_lossy().into_owned();
        let right = self.right.path.to_string_lossy().into_owned();
        let mut changed = false;
        if self.config.left_path.as_deref() != Some(left.as_str()) {
            self.config.left_path = Some(left);
            changed = true;
        }
        if self.config.right_path.as_deref() != Some(right.as_str()) {
            self.config.right_path = Some(right);
            changed = true;
        }
        self.config.show_hidden = self.show_hidden;
        self.config.scanlines = self.scanlines;
        self.config.theme = self.theme;
        self.config.sort_left = self.left.sort;
        self.config.sort_right = self.right.sort;
        if changed {
            let _ = config::save_config(&self.config);
        }
    }

    fn save_settings(&mut self) {
        self.config.show_hidden = self.show_hidden;
        self.config.scanlines = self.scanlines;
        self.config.theme = self.theme;
        self.config.sort_left = self.left.sort;
        self.config.sort_right = self.right.sort;
        let _ = config::save_config(&self.config);
    }

    fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        let show_hidden = self.show_hidden;
        for side in [Side::Left, Side::Right] {
            let pane = self.pane_mut(side);
            pane.rebuild_rows(show_hidden, None, None);
        }
        self.save_settings();
    }

    fn set_theme(&mut self, theme: ThemeName) {
        self.theme = theme;
        self.palette = Palette::new(theme);
        theme::apply(&self.ctx, &self.palette);
        self.save_settings();
    }

    fn toggle_scanlines(&mut self) {
        self.scanlines = !self.scanlines;
        self.save_settings();
    }

    fn swap_panes(&mut self) {
        let left = self.left.path.clone();
        let right = self.right.path.clone();
        self.navigate(Side::Left, right, None);
        self.navigate(Side::Right, left, None);
    }

    fn show_toast(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            error,
            born: Instant::now(),
        });
        self.ctx.request_repaint_after(Duration::from_millis(100));
    }

    fn show_alert(&mut self, title: impl Into<String>, message: impl Into<String>) {
        self.open_modal(Modal::Alert {
            title: title.into(),
            message: message.into(),
        });
    }

    #[cfg(target_os = "macos")]
    fn handle_menu(&mut self, id: &str) {
        let closes_window = matches!(id, "quit" | "close_window");
        if self.modal.is_some() && !closes_window {
            return;
        }
        match id {
            "about" => self.show_alert(
                "Spearmint 0.1.0",
                "X68000 スタイルの 2 画面ファイルマネージャー\nRust + egui / MIT License\n\nフォント: DotGothic16 / Silkscreen (SIL OFL 1.1)",
            ),
            "settings" => self.open_settings(),
            "quit" | "close_window" => {
                self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            "new_folder" => self.open_new_folder(),
            "jump" => self.open_jump(self.active),
            "refresh" => {
                self.refresh_both();
                self.show_toast("再読み込みしました", false);
            }
            "rename" => self.start_rename(),
            "delete" => self.open_delete(),
            "toggle_hidden" => self.toggle_hidden(),
            "toggle_scanlines" => self.toggle_scanlines(),
            "theme_mint" => self.set_theme(ThemeName::Mint),
            "theme_amber" => self.set_theme(ThemeName::Amber),
            "theme_sakura" => self.set_theme(ThemeName::Sakura),
            "help" => self.open_help(),
            _ => {}
        }
    }

    fn open_modal(&mut self, modal: Modal) {
        self.context_menu = None;
        self.modal = Some(modal);
    }

    fn request_close_modal(&mut self, _ctx: &egui::Context) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        match modal {
            Modal::Progress { .. } => {}
            Modal::Editor {
                original,
                text,
                error,
                ..
            } => {
                if text != original {
                    *error = Some(
                        "未保存の変更があります。「保存」するか「破棄して閉じる」を選んでください。"
                            .to_owned(),
                    );
                } else {
                    self.modal = None;
                }
            }
            _ => self.modal = None,
        }
    }

    fn start_rename(&mut self) {
        let Some(entry) = self.active_pane().current_real().cloned() else {
            self.show_toast("名前を変更する項目がありません", false);
            return;
        };
        self.open_modal(Modal::Prompt {
            kind: PromptKind::Rename {
                source: entry.path.clone(),
                original_name: entry.name.clone(),
            },
            value: entry.name.clone(),
            error: None,
            focus: true,
        });
    }

    fn open_help(&mut self) {
        self.open_modal(Modal::Help);
    }

    fn open_settings(&mut self) {
        self.open_modal(Modal::Settings);
    }

    fn open_places(&mut self) {
        self.open_modal(Modal::Places {
            places: fs::list_places(),
        });
    }

    fn open_jump(&mut self, side: Side) {
        let path = self.pane(side).path.to_string_lossy().into_owned();
        self.open_modal(Modal::Jump {
            input: path,
            error: None,
            focus: true,
        });
    }

    fn open_new_folder(&mut self) {
        self.open_modal(Modal::Prompt {
            kind: PromptKind::NewFolder,
            value: "新しいフォルダ".to_owned(),
            error: None,
            focus: true,
        });
    }

    fn open_pattern(&mut self) {
        self.open_modal(Modal::Pattern {
            input: String::new(),
            error: None,
            focus: true,
        });
    }

    fn open_quit(&mut self) {
        self.open_modal(Modal::ConfirmQuit);
    }

    fn open_delete(&mut self) {
        let targets = self.active_pane().targets();
        if targets.is_empty() {
            self.show_toast("ゴミ箱へ移動する項目がありません", false);
            return;
        }
        self.open_modal(Modal::ConfirmDelete { paths: targets });
    }

    fn do_preview(&mut self) {
        let Some(entry) = self.active_pane().current_real().cloned() else {
            self.show_toast("閲覧する項目がありません", false);
            return;
        };
        if entry.is_dir_like() {
            self.show_toast("フォルダは閲覧できません", false);
            return;
        }
        match fs::preview_file(&entry.path) {
            Ok(preview) => {
                self.open_modal(Modal::Preview {
                    path: entry.path,
                    preview,
                });
            }
            Err(err) => self.show_alert("閲覧できません", err),
        }
    }

    fn do_edit(&mut self) {
        let Some(entry) = self.active_pane().current_real().cloned() else {
            self.show_toast("編集する項目がありません", false);
            return;
        };
        if !matches!(entry.kind, EntryKind::File | EntryKind::Symlink) {
            self.show_toast("通常のファイルだけ編集できます", false);
            return;
        }
        match fs::read_text_for_edit(&entry.path) {
            Ok(text) => self.open_modal(Modal::Editor {
                path: entry.path,
                original: text.clone(),
                text,
                error: None,
                focus: true,
            }),
            Err(err) => self.show_alert("編集できません", err),
        }
    }

    fn do_transfer(&mut self, op: TransferOp) {
        if self.active_job.is_some() {
            self.show_toast("別の転送が完了するまでお待ちください", true);
            return;
        }
        let sources = self.active_pane().targets();
        if sources.is_empty() {
            self.show_toast("操作する項目がありません", false);
            return;
        }
        let dest = self.pane(self.active.other()).path.clone();
        self.begin_transfer_flow(op, sources, dest, Some(self.active));
    }

    fn begin_transfer_flow(
        &mut self,
        op: TransferOp,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        origin: Option<Side>,
    ) {
        if self.active_job.is_some() {
            self.show_toast("別の転送が完了するまでお待ちください", true);
            return;
        }
        match fs::check_transfer(op, &sources, &dest, &self.home) {
            Ok(check) => {
                if check.effective == 0 {
                    self.show_toast("移動先は現在のフォルダと同じです", false);
                    return;
                }
                if !check.conflicts.is_empty() {
                    self.open_modal(Modal::Conflict {
                        op,
                        sources,
                        dest,
                        origin,
                        conflicts: check.conflicts,
                    });
                } else {
                    self.start_transfer(op, sources, dest, origin, false);
                }
            }
            Err(err) => self.show_alert(format!("{}できません", op.verb()), err),
        }
    }

    fn start_transfer(
        &mut self,
        op: TransferOp,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        origin: Option<Side>,
        skip_conflicts: bool,
    ) {
        if self.active_job.is_some() {
            self.show_toast("別の転送が完了するまでお待ちください", true);
            return;
        }
        let job_id = self.next_job_id;
        self.next_job_id += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_job = Some(ActiveJob {
            id: job_id,
            op,
            origin,
            cancel: cancel.clone(),
            cancel_requested: false,
        });
        self.transfer_progress = Some(TransferProgress {
            phase: fs::TransferPhase::Scanning,
            current: String::new(),
            items_done: 0,
            items_total: 0,
            bytes_done: 0,
            bytes_total: 0,
        });
        self.fs_refresh_due = [None, None];
        self.open_modal(Modal::Progress { op });

        let tx = self.tx.clone();
        let tx_progress = self.tx.clone();
        let ctx = self.ctx.clone();
        let home = self.home.clone();
        let ctx_progress = self.ctx.clone();
        thread::spawn(move || {
            let result = fs::transfer(
                op,
                &sources,
                &dest,
                &home,
                skip_conflicts,
                cancel,
                move |progress| {
                    let _ = tx_progress.send(AppEvent::TransferProgress { job_id, progress });
                    ctx_progress.request_repaint();
                },
            );
            let _ = tx.send(AppEvent::TransferDone { job_id, result });
            ctx.request_repaint();
        });
    }

    fn handle_transfer_done(&mut self, job_id: u64, result: Result<TransferOutcome, String>) {
        if !self.active_job.as_ref().is_some_and(|j| j.id == job_id) {
            return;
        }
        let Some(job) = self.active_job.take() else {
            return;
        };
        self.transfer_progress = None;
        if matches!(self.modal, Some(Modal::Progress { .. })) {
            self.modal = None;
        }
        match result {
            Ok(TransferOutcome::Done(summary)) => {
                if let Some(side) = job.origin {
                    self.pane_mut(side).clear_marks();
                }
                let mut message = if summary.completed > 0 {
                    format!("{} 項目を{}しました", summary.completed, job.op.verb())
                } else {
                    "処理できる項目がありませんでした".to_owned()
                };
                if !summary.skipped.is_empty() {
                    message.push_str(&format!("（{} 件スキップ）", summary.skipped.len()));
                }
                self.show_toast(message, false);
            }
            Ok(TransferOutcome::Cancelled(summary)) => {
                let mut message = "中止しました。途中まで処理された項目は残っています".to_owned();
                if !summary.skipped.is_empty() {
                    message.push_str(&format!("（{} 件スキップ）", summary.skipped.len()));
                }
                self.show_toast(message, true);
            }
            Err(err) => {
                self.show_alert(format!("{}に失敗しました", job.op.verb()), err);
            }
        }
        self.refresh_both();
    }

    fn handle_trash_done(
        &mut self,
        side: Option<Side>,
        results: Vec<(PathBuf, Result<(), String>)>,
    ) {
        self.pending_trash = false;
        let successes: HashSet<PathBuf> = results
            .iter()
            .filter_map(|(path, result)| result.is_ok().then_some(path.clone()))
            .collect();
        let failures: Vec<(PathBuf, String)> = results
            .iter()
            .filter_map(|(path, result)| result.as_ref().err().map(|e| (path.clone(), e.clone())))
            .collect();
        let ok_count = successes.len();
        if let Some(side) = side {
            let pane = self.pane_mut(side);
            pane.marked.retain(|p| !successes.contains(p));
        }
        self.refresh_both();
        if failures.is_empty() {
            self.show_toast(format!("{ok_count} 件をゴミ箱へ移動しました"), false);
        } else {
            let mut message = format!("{ok_count} 件はゴミ箱へ移動しました。\n\n");
            for (path, err) in failures.iter().take(6) {
                message.push_str(&format!("・{}\n  {}\n", path.display(), err));
            }
            if failures.len() > 6 {
                message.push_str(&format!("…ほか {} 件\n", failures.len() - 6));
            }
            self.show_alert("一部をゴミ箱へ移動できませんでした", message);
        }
    }

    fn confirm_delete(&mut self) {
        let Some(Modal::ConfirmDelete { paths }) = self.modal.take() else {
            return;
        };
        let side = self.active;
        self.pending_trash = true;
        self.fs_refresh_due = [None, None];
        self.show_toast("ゴミ箱へ移動しています…", false);
        let home = self.home.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let results = fs::trash_paths(&paths, &home);
            let _ = tx.send(AppEvent::TrashDone {
                side: Some(side),
                results,
            });
            ctx.request_repaint();
        });
    }

    fn active_pane(&self) -> &Pane {
        self.pane(self.active)
    }
}

// ---------------------------------------------------------------------------
// Background helpers
// ---------------------------------------------------------------------------

fn initial_path(saved: Option<&str>, home: &Path) -> PathBuf {
    if let Some(saved) = saved {
        let saved = PathBuf::from(saved);
        if saved.is_dir() {
            return fs::absolute_path(&saved).unwrap_or(saved);
        }
        if let Some(parent) = saved.parent().and_then(nearest_existing_dir) {
            return parent;
        }
    }
    home.to_path_buf()
}

fn nearest_existing_dir(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start.to_path_buf());
    while let Some(candidate) = current {
        if candidate.is_dir() {
            return Some(candidate);
        }
        current = candidate.parent().map(Path::to_path_buf);
    }
    None
}

pub fn load_window_icon() -> Result<Arc<egui::IconData>, String> {
    const RGBA: &[u8] = include_bytes!("../assets/icons/icon_256.rgba");
    const SIZE: u32 = 256;
    if RGBA.len() != (SIZE * SIZE * 4) as usize {
        return Err("invalid icon data".to_owned());
    }
    Ok(Arc::new(egui::IconData {
        rgba: RGBA.to_vec(),
        width: SIZE,
        height: SIZE,
    }))
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn format_date(time: Option<std::time::SystemTime>) -> String {
    time.map(|t| {
        let local: DateTime<Local> = t.into();
        local.format("%Y-%m-%d %H:%M").to_string()
    })
    .unwrap_or_else(|| "-".to_owned())
}

fn command_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd"
    } else {
        "Ctrl"
    }
}

// ---------------------------------------------------------------------------
// Pixel-styled widget helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BtnKind {
    Normal,
    Primary,
    Danger,
    Quiet,
}

fn text_width(ui: &Ui, text: &str, font: &FontId) -> f32 {
    ui.ctx().fonts_mut(|fonts| {
        fonts
            .layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
            .size()
            .x
    })
}

fn elide_start(ui: &Ui, text: &str, font: &FontId, max_width: f32) -> String {
    if text_width(ui, text, font) <= max_width {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut low = 0usize;
    let mut high = chars.len();
    while low < high {
        let mid = (low + high).div_ceil(2);
        let candidate = format!("…{}", chars[chars.len() - mid..].iter().collect::<String>());
        if text_width(ui, &candidate, font) <= max_width {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    if low == 0 {
        "…".to_owned()
    } else {
        format!("…{}", chars[chars.len() - low..].iter().collect::<String>())
    }
}

fn elide_middle(ui: &Ui, text: &str, font: &FontId, max_width: f32) -> (String, bool) {
    if text_width(ui, text, font) <= max_width {
        return (text.to_owned(), false);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut low = 0usize;
    let mut high = chars.len();
    while low < high {
        let mid = (low + high).div_ceil(2);
        let left = mid / 2;
        let right = mid - left;
        let candidate = format!(
            "{}…{}",
            chars[..left].iter().collect::<String>(),
            chars[chars.len() - right..].iter().collect::<String>()
        );
        if text_width(ui, &candidate, font) <= max_width {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    if low == 0 {
        ("…".to_owned(), true)
    } else {
        let left = low / 2;
        let right = low - left;
        (
            format!(
                "{}…{}",
                chars[..left].iter().collect::<String>(),
                chars[chars.len() - right..].iter().collect::<String>()
            ),
            true,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_button_face(
    painter: &egui::Painter,
    rect: Rect,
    label: &str,
    font: &FontId,
    kind: BtnKind,
    hovered: bool,
    pressed: bool,
    active: bool,
    enabled: bool,
    p: &Palette,
) {
    let (fill, border, fg) = if !enabled {
        (p.panel, p.line_dim, p.text_dim)
    } else {
        match kind {
            BtnKind::Primary => (
                if pressed { p.accent_soft } else { p.accent },
                if hovered { p.text } else { p.accent },
                p.on_accent,
            ),
            BtnKind::Danger => {
                if hovered || pressed {
                    (p.danger, p.danger, p.bg_deep)
                } else {
                    (p.panel_header, p.danger, p.danger)
                }
            }
            BtnKind::Quiet => {
                if hovered || pressed {
                    (p.row_hover, p.line, p.text)
                } else {
                    (Color32::TRANSPARENT, Color32::TRANSPARENT, p.text_muted)
                }
            }
            BtnKind::Normal => {
                if active || hovered || pressed {
                    (p.accent_deep, p.accent, p.accent)
                } else {
                    (p.panel_header, p.line, p.text)
                }
            }
        }
    };
    painter.rect_filled(rect, 0.0, fill);
    if border.a() > 0 {
        painter.rect_stroke(rect, 0.0, Stroke::new(1.0, border), StrokeKind::Inside);
    }
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font.clone(),
        fg,
    );
}

#[allow(clippy::too_many_arguments)]
fn button(
    ui: &mut Ui,
    label: &str,
    font: &FontId,
    kind: BtnKind,
    active: bool,
    enabled: bool,
    height: f32,
    pad_x: f32,
    min_width: f32,
    p: &Palette,
) -> egui::Response {
    let width = (text_width(ui, label, font) + pad_x * 2.0).max(min_width);
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(width, height),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    paint_button_face(
        ui.painter(),
        rect,
        label,
        font,
        kind,
        enabled && response.hovered(),
        enabled && response.is_pointer_button_down_on(),
        active,
        enabled,
        p,
    );
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    response
}

#[allow(clippy::too_many_arguments)]
fn rect_button(
    ui: &mut Ui,
    id: Id,
    rect: Rect,
    label: &str,
    font: &FontId,
    kind: BtnKind,
    active: bool,
    enabled: bool,
    p: &Palette,
) -> egui::Response {
    let response = ui.interact(
        rect,
        id,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    paint_button_face(
        ui.painter(),
        rect,
        label,
        font,
        kind,
        enabled && response.hovered(),
        enabled && response.is_pointer_button_down_on(),
        active,
        enabled,
        p,
    );
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    response
}

fn fkey_button(ui: &mut Ui, key: &str, label: &str, p: &Palette) -> egui::Response {
    let key_font = display_font(9.5);
    let label_font = body_font(12.0);
    let key_w = text_width(ui, key, &key_font) + 8.0;
    let label_w = text_width(ui, label, &label_font);
    let pad = 6.0;
    let gap = 5.0;
    let width = key_w + gap + label_w + pad * 2.0;
    let height = 28.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let hovered = response.hovered();
    let pressed = response.is_pointer_button_down_on();
    let (fill, border) = if pressed {
        (p.accent, p.accent)
    } else if hovered {
        (p.accent_deep, p.accent)
    } else {
        (p.panel_header, p.line)
    };
    ui.painter().rect_filled(rect, 0.0, fill);
    ui.painter()
        .rect_stroke(rect, 0.0, Stroke::new(1.0, border), StrokeKind::Inside);
    let badge_rect = Rect::from_center_size(
        Pos2::new(rect.left() + pad + key_w / 2.0, rect.center().y),
        Vec2::new(key_w, 17.0),
    );
    let (badge_fill, badge_border, badge_fg) = if pressed {
        (p.on_accent, p.on_accent, p.accent)
    } else {
        (p.bg_deep, p.line, p.accent)
    };
    ui.painter().rect_filled(badge_rect, 0.0, badge_fill);
    ui.painter().rect_stroke(
        badge_rect,
        0.0,
        Stroke::new(1.0, badge_border),
        StrokeKind::Inside,
    );
    ui.painter().text(
        badge_rect.center(),
        Align2::CENTER_CENTER,
        key,
        key_font,
        badge_fg,
    );
    let label_color = if pressed {
        p.on_accent
    } else if hovered {
        p.accent
    } else {
        p.text
    };
    ui.painter().text(
        Pos2::new(badge_rect.right() + gap, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        label_font,
        label_color,
    );
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    response
}

fn focus_text_edit(output: &mut egui::text_edit::TextEditOutput, ui: &Ui, select_all: bool) {
    output.response.request_focus();
    if select_all {
        output
            .state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::select_all(&output.galley)));
        output.state.clone().store(ui.ctx(), output.response.id);
    }
}

fn column_geom(left: f32, right: f32) -> ColGeom {
    let width = right - left;
    let date_w = if width >= 430.0 { DATE_W } else { 0.0 };
    let size_w = if width >= 300.0 { SIZE_W } else { 0.0 };
    let date_right = right - 16.0;
    let date_left = date_right - date_w;
    let size_right = if date_w > 0.0 {
        date_left - 10.0
    } else {
        date_right
    };
    let size_left = size_right - size_w;
    let name_left = left + 44.0;
    let name_right = if size_w > 0.0 {
        size_left - 8.0
    } else {
        right - 16.0
    };
    ColGeom {
        name_left,
        name_right,
        size_left,
        size_right,
        date_left,
        date_right,
        show_size: size_w > 0.0,
        show_date: date_w > 0.0,
    }
}

struct ColGeom {
    name_left: f32,
    name_right: f32,
    size_left: f32,
    size_right: f32,
    date_left: f32,
    date_right: f32,
    show_size: bool,
    show_date: bool,
}

fn glob_match_ci(pattern: &str, name: &str) -> bool {
    let pattern = pattern.trim().to_lowercase();
    let name = name.to_lowercase();
    if pattern.is_empty() {
        return false;
    }
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = name.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(star_index) = star {
            pi = star_index + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn parse_patterns(input: &str) -> Vec<String> {
    input
        .split([',', ';'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

// ---------------------------------------------------------------------------
// Frame entry point
// ---------------------------------------------------------------------------

impl eframe::App for SpearmintApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        if ctx.input(|i| i.viewport().close_requested()) {
            let editor_dirty = matches!(
                &self.modal,
                Some(Modal::Editor { original, text, .. }) if original != text
            );
            if self.active_job.is_some() || self.pending_trash || editor_dirty {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if self.active_job.is_some() {
                    self.show_toast("転送中は終了できません。中止してから閉じてください", true);
                } else if self.pending_trash {
                    self.show_toast("ゴミ箱への移動が終わるまでお待ちください", true);
                } else if let Some(Modal::Editor {
                    original,
                    text,
                    error,
                    ..
                }) = self.modal.as_mut()
                {
                    if original != text {
                        *error = Some(
                            "未保存の変更があります。「保存」するか「破棄して閉じる」を選んでください。"
                                .to_owned(),
                        );
                    }
                }
                ctx.request_repaint();
            }
        }

        self.process_events();
        self.process_due_refreshes(&ctx);
        self.handle_modal_keys(&ctx);
        self.handle_global_keys(&ctx);
        self.handle_dropped_files(&ctx);

        if let Some(toast) = &self.toast {
            let ttl = if toast.error { 5.5 } else { 3.2 };
            if toast.born.elapsed().as_secs_f32() >= ttl {
                self.toast = None;
            }
        }

        let p = self.palette;
        let top_actions = egui::Panel::top("spearmint-topbar")
            .exact_size(TOPBAR_H)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(p.bg_deep)
                    .inner_margin(Margin {
                        left: 14,
                        right: 14,
                        top: 11,
                        bottom: 11,
                    })
                    .stroke(Stroke::new(1.0, p.line_dim)),
            )
            .show(ui, |ui| self.draw_topbar(ui, &p))
            .inner;

        let fn_action = egui::Panel::bottom("spearmint-fnbar")
            .exact_size(FNBAR_H)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(p.panel_footer)
                    .inner_margin(Margin {
                        left: 10,
                        right: 10,
                        top: 6,
                        bottom: 6,
                    })
                    .stroke(Stroke::new(1.0, p.line_dim)),
            )
            .show(ui, |ui| self.draw_fnbar(ui, &p))
            .inner;

        let pane_actions = egui::CentralPanel::default()
            .frame(Frame::new().fill(p.bg).inner_margin(Margin {
                left: 14,
                right: 14,
                top: 10,
                bottom: 10,
            }))
            .show(ui, |ui| self.draw_body(ui, &p))
            .inner;

        for action in top_actions {
            self.apply_top_action(action);
        }
        if let Some(key) = fn_action {
            self.perform_function(key);
        }
        self.apply_pane_actions(pane_actions);

        self.draw_context_menu(&ctx);
        self.draw_modal(&ctx);
        self.draw_toast(&ctx);

        // Keep the clock and toast lifetimes fresh without spinning the CPU.
        ctx.request_repaint_after(Duration::from_millis(1000));
        if ctx.input(|i| !i.events.is_empty()) {
            ctx.request_repaint();
        }
    }
}

// ---------------------------------------------------------------------------
// Keyboard handling
// ---------------------------------------------------------------------------

impl SpearmintApp {
    fn handle_global_keys(&mut self, ctx: &egui::Context) {
        if self.modal.is_some() {
            return;
        }
        if self.context_menu.is_some() {
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                self.context_menu = None;
            }
            return;
        }
        if ctx.egui_wants_keyboard_input() {
            return;
        }

        // Command/Ctrl shortcuts. More specific combinations are tested first.
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Q)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::W)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::X)) {
            self.swap_panes();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::H)) {
            self.toggle_hidden();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::N)) {
            self.open_new_folder();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::A)) {
            self.pane_mut(self.active).mark_all();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::R)) {
            self.refresh_both();
            self.show_toast("再読み込みしました", false);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::L)) {
            self.open_jump(self.active);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Comma)) {
            self.open_settings();
            return;
        }

        // Function keys.
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F1)) {
            self.open_help();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F2)) {
            self.start_rename();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F3)) {
            self.do_preview();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F4)) {
            self.do_edit();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F5)) {
            self.do_transfer(TransferOp::Copy);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F6)) {
            self.do_transfer(TransferOp::Move);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F7)) {
            self.open_new_folder();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F8)) {
            self.open_delete();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F9)) {
            self.open_pattern();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F10)) {
            self.open_quit();
            return;
        }

        if ctx.input(|i| i.key_pressed(Key::Tab)) {
            ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::Tab);
                i.consume_key(Modifiers::SHIFT, Key::Tab);
            });
            self.active = self.active.other();
            return;
        }

        let (up, down, page_up, page_down, home, end, enter, backspace, space) = ctx.input(|i| {
            (
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowDown),
                i.key_pressed(Key::PageUp),
                i.key_pressed(Key::PageDown),
                i.key_pressed(Key::Home),
                i.key_pressed(Key::End),
                i.key_pressed(Key::Enter),
                i.key_pressed(Key::Backspace),
                i.key_pressed(Key::Space),
            )
        });

        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            let pane = self.pane_mut(self.active);
            if !pane.marked.is_empty() {
                pane.clear_marks();
                return;
            }
        }

        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
            self.pane_mut(self.active).move_cursor(-1);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
            self.pane_mut(self.active).move_cursor(1);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp)) {
            self.pane_mut(self.active).move_page(-1.0);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown)) {
            self.pane_mut(self.active).move_page(1.0);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Home)) {
            let pane = self.pane_mut(self.active);
            pane.set_cursor(0);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::End)) {
            let pane = self.pane_mut(self.active);
            if !pane.rows.is_empty() {
                let last = pane.rows.len() - 1;
                pane.set_cursor(last);
            }
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            self.open_current(self.active);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Backspace)) {
            self.go_up(self.active);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Space)) {
            self.pane_mut(self.active).mark_current_and_advance();
            return;
        }
        let _ = (
            up, down, page_up, page_down, home, end, enter, backspace, space,
        );

        // Type-to-select (including text committed by a Japanese IME).
        if self
            .type_buffer_at
            .is_some_and(|t| t.elapsed().as_millis() > 900)
        {
            self.type_buffer.clear();
            self.type_buffer_at = None;
        }
        let typed: String = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|event| match event {
                    egui::Event::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        });
        let typed = typed.trim_matches(|c: char| c.is_control());
        if !typed.is_empty() && typed.chars().count() <= 64 && !typed.trim().is_empty() {
            let fresh = self.type_buffer.is_empty()
                || self
                    .type_buffer_at
                    .is_some_and(|t| t.elapsed().as_millis() > 900);
            if fresh {
                self.type_buffer = typed.to_owned();
            } else if self.type_buffer.chars().count() < 64 {
                self.type_buffer.push_str(typed);
            }
            self.type_buffer_at = Some(Instant::now());
            let needle = self.type_buffer.to_lowercase();
            let pane = self.pane_mut(self.active);
            let len = pane.rows.len();
            if len > 0 {
                let current_matches = !fresh
                    && pane.rows.get(pane.cursor).is_some_and(|row| {
                        !row.is_parent() && row.name.to_lowercase().starts_with(&needle)
                    });
                let start = if fresh || current_matches {
                    pane.cursor
                } else {
                    (pane.cursor + 1) % len
                };
                for offset in 0..len {
                    let index = (start + offset) % len;
                    if pane.rows[index].is_parent() {
                        continue;
                    }
                    if pane.rows[index].name.to_lowercase().starts_with(&needle) {
                        pane.set_cursor(index);
                        break;
                    }
                }
            }
        }
    }

    fn handle_modal_keys(&mut self, ctx: &egui::Context) {
        if self.modal.is_none() {
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.request_close_modal(ctx);
            return;
        }
        let mut action: Option<ModalAction> = None;
        let active_side = self.active;
        if let Some(modal) = self.modal.as_ref() {
            match modal {
                Modal::Editor { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::S)) {
                        action = Some(ModalAction::EditorSave);
                    }
                }
                Modal::Jump { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::SubmitJump);
                    }
                }
                Modal::Prompt { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::SubmitPrompt);
                    }
                }
                Modal::Pattern { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::SubmitPattern);
                    }
                }
                Modal::Alert { .. } | Modal::Help | Modal::Preview { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::Close);
                    }
                }
                Modal::Settings => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Num1)) {
                        action = Some(ModalAction::SetTheme(ThemeName::Mint));
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Num2)) {
                        action = Some(ModalAction::SetTheme(ThemeName::Amber));
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Num3)) {
                        action = Some(ModalAction::SetTheme(ThemeName::Sakura));
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::H)) {
                        action = Some(ModalAction::ToggleHidden);
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::C)) {
                        action = Some(ModalAction::ToggleScanlines);
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::Close);
                    }
                }
                Modal::Places { places } => {
                    let active = active_side;
                    for (index, key) in [
                        Key::Num1,
                        Key::Num2,
                        Key::Num3,
                        Key::Num4,
                        Key::Num5,
                        Key::Num6,
                        Key::Num7,
                        Key::Num8,
                        Key::Num9,
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, key)) {
                            if let Some(place) = places.get(index) {
                                action = Some(ModalAction::GotoPlace(place.path.clone(), active));
                            }
                            break;
                        }
                    }
                }
                Modal::Conflict { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::O)) {
                        action = Some(ModalAction::ConflictOverwrite);
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::S)) {
                        action = Some(ModalAction::ConflictSkip);
                    }
                }
                Modal::ConfirmDelete { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Y)) {
                        action = Some(ModalAction::ConfirmDelete);
                    }
                }
                Modal::ConfirmQuit
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Y))
                        || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) =>
                {
                    action = Some(ModalAction::ConfirmQuit);
                }
                _ => {}
            }
        }
        if let Some(action) = action {
            self.perform_modal_action(action, ctx);
        }
    }

    fn open_current(&mut self, side: Side) {
        let Some(entry) = self.pane(side).current().cloned() else {
            return;
        };
        self.active = side;
        if entry.is_parent() {
            self.go_up(side);
        } else if entry.is_dir_like() {
            self.navigate(side, entry.path, None);
        } else {
            match fs::open_path(&entry.path) {
                Ok(()) => {}
                Err(err) => self.show_alert("開けません", err),
            }
        }
    }

    fn perform_function(&mut self, key: FunctionKey) {
        match key {
            FunctionKey::Help => self.open_help(),
            FunctionKey::Rename => self.start_rename(),
            FunctionKey::View => self.do_preview(),
            FunctionKey::Edit => self.do_edit(),
            FunctionKey::Copy => self.do_transfer(TransferOp::Copy),
            FunctionKey::Move => self.do_transfer(TransferOp::Move),
            FunctionKey::NewFolder => self.open_new_folder(),
            FunctionKey::Delete => self.open_delete(),
            FunctionKey::Pattern => self.open_pattern(),
            FunctionKey::Quit => self.open_quit(),
        }
    }
}

// ---------------------------------------------------------------------------
// Top bar, function bar, toasts
// ---------------------------------------------------------------------------

impl SpearmintApp {
    fn draw_topbar(&self, ui: &mut Ui, p: &Palette) -> Vec<TopAction> {
        let mut actions = Vec::new();
        let now = Local::now().format("%Y.%m.%d  %H:%M:%S").to_string();
        ui.horizontal_centered(|ui| {
            let (logo_rect, _) = ui.allocate_exact_size(Vec2::new(22.0, 22.0), Sense::hover());
            sprites::draw_logo(ui.painter(), logo_rect, p);
            ui.add_space(2.0);
            ui.label(
                RichText::new("SPEARMINT")
                    .font(display_font(19.0))
                    .color(p.accent),
            );
            if ui.available_width() > 780.0 {
                ui.label(
                    RichText::new("X68000-STYLE DUAL FILER")
                        .font(display_font(8.0))
                        .color(p.text_dim),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(&now)
                        .font(mono_font(11.5))
                        .color(p.text_muted),
                );
                ui.add_space(4.0);
                let settings = button(
                    ui,
                    "設定",
                    &body_font(12.0),
                    BtnKind::Normal,
                    false,
                    true,
                    26.0,
                    10.0,
                    44.0,
                    p,
                );
                if settings
                    .on_hover_text("設定 (テーマ / 隠しファイル / スキャンライン)")
                    .clicked()
                {
                    actions.push(TopAction::Settings);
                }
                let hidden = button(
                    ui,
                    "隠し",
                    &body_font(12.0),
                    BtnKind::Normal,
                    self.show_hidden,
                    true,
                    26.0,
                    10.0,
                    44.0,
                    p,
                );
                if hidden
                    .on_hover_text(format!(
                        "隠しファイルの表示切替 ({}+Shift+H)",
                        command_name()
                    ))
                    .clicked()
                {
                    actions.push(TopAction::ToggleHidden);
                }
                let places = button(
                    ui,
                    "場所",
                    &body_font(12.0),
                    BtnKind::Normal,
                    false,
                    true,
                    26.0,
                    10.0,
                    44.0,
                    p,
                );
                if places.on_hover_text("ホーム / ボリュームを開く").clicked() {
                    actions.push(TopAction::Places);
                }
                let swap = button(
                    ui,
                    "入替",
                    &body_font(12.0),
                    BtnKind::Normal,
                    false,
                    true,
                    26.0,
                    10.0,
                    44.0,
                    p,
                );
                if swap
                    .on_hover_text(format!(
                        "左右のペインを入れ替え ({}+Shift+X)",
                        command_name()
                    ))
                    .clicked()
                {
                    actions.push(TopAction::Swap);
                }
            });
        });
        actions
    }

    fn apply_top_action(&mut self, action: TopAction) {
        match action {
            TopAction::Swap => self.swap_panes(),
            TopAction::Places => self.open_places(),
            TopAction::ToggleHidden => self.toggle_hidden(),
            TopAction::Settings => self.open_settings(),
        }
    }

    fn draw_fnbar(&self, ui: &mut Ui, p: &Palette) -> Option<FunctionKey> {
        let mut clicked = None;
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            for (function, key, label) in FunctionKey::ALL {
                if fkey_button(ui, key, label, p).clicked() {
                    clicked = Some(function);
                }
            }
        });
        clicked
    }

    fn draw_toast(&self, ctx: &egui::Context) {
        if self.modal.is_some() {
            return;
        }
        let Some(toast) = &self.toast else {
            return;
        };
        let p = self.palette;
        egui::Area::new(Id::unique("spearmint-toast"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -58.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(p.panel_header)
                    .stroke(Stroke::new(
                        1.0,
                        if toast.error { p.danger } else { p.accent },
                    ))
                    .inner_margin(Margin::symmetric(16, 9))
                    .shadow(egui::epaint::Shadow {
                        offset: [4, 4],
                        blur: 0,
                        spread: 0,
                        color: p.shadow,
                    })
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(&toast.text)
                                .font(body_font(12.5))
                                .color(if toast.error { p.danger } else { p.text }),
                        );
                    });
            });
    }
}

// ---------------------------------------------------------------------------
// Pane rendering
// ---------------------------------------------------------------------------

impl SpearmintApp {
    fn draw_body(&mut self, ui: &mut Ui, p: &Palette) -> Vec<PaneAction> {
        let rect = ui.available_rect_before_wrap();
        let left_w = ((rect.width() - PANE_GAP) / 2.0).floor();
        let left_rect = Rect::from_min_size(rect.min, Vec2::new(left_w, rect.height()));
        let right_rect = Rect::from_min_size(
            Pos2::new(rect.min.x + left_w + PANE_GAP, rect.min.y),
            Vec2::new(rect.width() - left_w - PANE_GAP, rect.height()),
        );
        self.pane_rects = [left_rect, right_rect];

        let drop_side = self.drop_target_side(ui.ctx());
        let mut actions = Vec::new();

        // Dotted divider in the gap between the panes.
        {
            let cx = rect.center().x;
            let mut y = rect.top() + 14.0;
            while y + 2.0 < rect.bottom() - 14.0 {
                ui.painter().line_segment(
                    [Pos2::new(cx, y), Pos2::new(cx, y + 2.0)],
                    Stroke::new(1.0, p.line_dim),
                );
                y += 6.0;
            }
            let mid = rect.center();
            ui.painter().rect_filled(
                Rect::from_center_size(mid, Vec2::new(5.0, 5.0)),
                0.0,
                p.line_bright,
            );
        }

        actions.extend(draw_pane(
            ui,
            left_rect,
            &mut self.left,
            Side::Left,
            self.active == Side::Left,
            p,
            drop_side == Some(Side::Left),
        ));
        actions.extend(draw_pane(
            ui,
            right_rect,
            &mut self.right,
            Side::Right,
            self.active == Side::Right,
            p,
            drop_side == Some(Side::Right),
        ));

        if self.scanlines {
            let painter = ui.painter().with_clip_rect(rect);
            let line = Color32::from_rgba_unmultiplied(200, 255, 220, 8);
            let mut y = rect.top() + 1.0;
            while y < rect.bottom() {
                painter.line_segment(
                    [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
                    Stroke::new(1.0, line),
                );
                y += 3.0;
            }
        }

        actions
    }

    fn pane_under_pointer(&self, ctx: &egui::Context) -> Option<Side> {
        let pointer = ctx.input(|i| i.pointer.hover_pos().or(i.pointer.interact_pos()))?;
        if self.pane_rects[0].contains(pointer) {
            Some(Side::Left)
        } else if self.pane_rects[1].contains(pointer) {
            Some(Side::Right)
        } else {
            None
        }
    }

    fn drop_target_side(&self, ctx: &egui::Context) -> Option<Side> {
        let dragging = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if dragging {
            Some(self.pane_under_pointer(ctx).unwrap_or(self.active))
        } else {
            None
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        if self.modal.is_some() || self.active_job.is_some() || self.pending_trash {
            return;
        }
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|file| file.path().to_path_buf())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }
        let target = self.pane_under_pointer(ctx).unwrap_or(self.active);
        let dest = self.pane(target).path.clone();
        self.begin_transfer_flow(TransferOp::Copy, dropped, dest, None);
    }
}

fn draw_pane(
    ui: &mut Ui,
    rect: Rect,
    pane: &mut Pane,
    side: Side,
    active: bool,
    p: &Palette,
    drop_hover: bool,
) -> Vec<PaneAction> {
    let mut actions = Vec::new();
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, p.panel);
    painter.rect_stroke(
        rect,
        0.0,
        Stroke::new(1.0, if active { p.accent } else { p.line }),
        StrokeKind::Inside,
    );

    let inner = rect.shrink(1.0);
    let header = Rect::from_min_size(inner.min, Vec2::new(inner.width(), HEADER_H));
    painter.rect_filled(header, 0.0, p.panel_header);

    // Diagonal pixel hatch in the title bar.
    {
        let hp = painter.with_clip_rect(header);
        let hatch = Color32::from_rgba_unmultiplied(p.line.r(), p.line.g(), p.line.b(), 26);
        let mut x = header.left() - header.height();
        while x < header.right() {
            hp.line_segment(
                [
                    Pos2::new(x, header.bottom()),
                    Pos2::new(x + header.height(), header.top()),
                ],
                Stroke::new(1.0, hatch),
            );
            x += 12.0;
        }
    }
    if active {
        painter.rect_filled(
            Rect::from_min_size(header.min, Vec2::new(header.width(), 2.0)),
            0.0,
            p.accent,
        );
    }
    painter.line_segment(
        [header.left_bottom(), header.right_bottom()],
        Stroke::new(1.0, p.line_dim),
    );

    // Pane badge.
    let badge_rect = Rect::from_center_size(
        Pos2::new(header.left() + 22.0, header.center().y),
        Vec2::new(22.0, 20.0),
    );
    if active {
        painter.rect_filled(badge_rect, 0.0, p.accent);
        painter.rect_stroke(
            badge_rect,
            0.0,
            Stroke::new(1.0, p.accent),
            StrokeKind::Inside,
        );
    } else {
        painter.rect_filled(badge_rect, 0.0, p.panel);
        painter.rect_stroke(
            badge_rect,
            0.0,
            Stroke::new(1.0, p.line),
            StrokeKind::Inside,
        );
    }
    painter.text(
        badge_rect.center(),
        Align2::CENTER_CENTER,
        side.badge(),
        display_bold_font(10.5),
        if active { p.on_accent } else { p.text_muted },
    );

    // Header buttons.
    let refresh_w = 36.0;
    let up_w = 26.0;
    let btn_h = 22.0;
    let refresh_rect = Rect::from_center_size(
        Pos2::new(header.right() - 10.0 - refresh_w / 2.0, header.center().y),
        Vec2::new(refresh_w, btn_h),
    );
    let up_rect = Rect::from_center_size(
        Pos2::new(refresh_rect.left() - 4.0 - up_w / 2.0, header.center().y),
        Vec2::new(up_w, btn_h),
    );
    let up_enabled = pane.parent.is_some();
    let up = rect_button(
        ui,
        Id::unique(("pane-up", side.index())),
        up_rect,
        "↑",
        &body_font(12.0),
        BtnKind::Normal,
        false,
        up_enabled,
        p,
    );
    if up.on_hover_text("親フォルダーへ (Backspace)").clicked() {
        actions.push(PaneAction::Up(side));
    }
    let refresh = rect_button(
        ui,
        Id::unique(("pane-refresh", side.index())),
        refresh_rect,
        "更新",
        &body_font(10.5),
        BtnKind::Normal,
        pane.loading,
        true,
        p,
    );
    if refresh
        .on_hover_text(format!("再読み込み ({}+R)", command_name()))
        .clicked()
    {
        actions.push(PaneAction::Refresh(side));
    }

    // Title path (click opens the location entry).
    let path_rect = Rect::from_min_max(
        Pos2::new(badge_rect.right() + 8.0, header.top() + 2.0),
        Pos2::new(up_rect.left() - 8.0, header.bottom() - 2.0),
    );
    let path_response = ui.interact(
        path_rect,
        Id::unique(("pane-path", side.index())),
        Sense::click(),
    );
    if path_response.hovered() {
        painter.rect_filled(path_rect, 0.0, p.row_hover);
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let path_text = pane.path.to_string_lossy().into_owned();
    let path_font = body_font(12.0);
    let shown_path = elide_start(
        ui,
        &path_text,
        &path_font,
        (path_rect.width() - 4.0).max(8.0),
    );
    painter.text(
        Pos2::new(path_rect.left() + 2.0, path_rect.center().y),
        Align2::LEFT_CENTER,
        shown_path,
        path_font,
        if pane.loading { p.text_muted } else { p.text },
    );
    if path_response
        .on_hover_text(format!("{}  (クリックでパスを入力)", path_text))
        .clicked()
    {
        actions.push(PaneAction::EditPath(side));
    }

    // Column header.
    let col_rect = Rect::from_min_size(
        Pos2::new(inner.left(), header.bottom()),
        Vec2::new(inner.width(), COL_H),
    );
    painter.rect_filled(col_rect, 0.0, p.panel_column);
    painter.line_segment(
        [col_rect.left_bottom(), col_rect.right_bottom()],
        Stroke::new(1.0, p.line_dim),
    );
    let col_font = body_font(11.0);
    let cols = column_geom(col_rect.left(), col_rect.right());
    let arrow = if pane.sort.descending { "v" } else { "^" };
    let name_active = pane.sort.key == SortKey::Name;
    let name_label = if name_active {
        format!("名前 {arrow}")
    } else {
        "名前".to_owned()
    };
    let name_area = Rect::from_min_max(
        Pos2::new(cols.name_left, col_rect.top()),
        Pos2::new(cols.name_right, col_rect.bottom()),
    );
    let name_resp = ui.interact(
        name_area,
        Id::unique(("sort-name", side.index())),
        Sense::click(),
    );
    let name_color = if name_active || name_resp.hovered() {
        p.accent
    } else {
        p.text_muted
    };
    painter.text(
        Pos2::new(cols.name_left, col_rect.center().y),
        Align2::LEFT_CENTER,
        name_label,
        col_font.clone(),
        name_color,
    );
    if name_resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if name_resp.clicked() {
        actions.push(PaneAction::Sort(side, SortKey::Name));
    }

    if cols.show_size {
        let size_active = pane.sort.key == SortKey::Size;
        let label = if size_active {
            format!("サイズ {arrow}")
        } else {
            "サイズ".to_owned()
        };
        let size_area = Rect::from_min_max(
            Pos2::new(cols.size_left, col_rect.top()),
            Pos2::new(cols.size_right, col_rect.bottom()),
        );
        let resp = ui.interact(
            size_area,
            Id::unique(("sort-size", side.index())),
            Sense::click(),
        );
        painter.text(
            Pos2::new(cols.size_right, col_rect.center().y),
            Align2::RIGHT_CENTER,
            label,
            col_font.clone(),
            if size_active || resp.hovered() {
                p.accent
            } else {
                p.text_muted
            },
        );
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if resp.clicked() {
            actions.push(PaneAction::Sort(side, SortKey::Size));
        }
    }

    if cols.show_date {
        let date_active = pane.sort.key == SortKey::Modified;
        let label = if date_active {
            format!("日時 {arrow}")
        } else {
            "日時".to_owned()
        };
        let date_area = Rect::from_min_max(
            Pos2::new(cols.date_left, col_rect.top()),
            Pos2::new(cols.date_right, col_rect.bottom()),
        );
        let resp = ui.interact(
            date_area,
            Id::unique(("sort-date", side.index())),
            Sense::click(),
        );
        painter.text(
            Pos2::new(cols.date_right, col_rect.center().y),
            Align2::RIGHT_CENTER,
            label,
            col_font.clone(),
            if date_active || resp.hovered() {
                p.accent
            } else {
                p.text_muted
            },
        );
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if resp.clicked() {
            actions.push(PaneAction::Sort(side, SortKey::Modified));
        }
    }

    // Footer with item count, marks, and free space.
    let footer = Rect::from_min_size(
        Pos2::new(inner.left(), inner.bottom() - FOOTER_H),
        Vec2::new(inner.width(), FOOTER_H),
    );
    painter.rect_filled(footer, 0.0, p.panel_footer);
    painter.line_segment(
        [footer.left_top(), footer.right_top()],
        Stroke::new(1.0, p.line_dim),
    );
    let footer_font = body_font(11.0);
    let footer_y = footer.center().y;
    let mut left_text = if pane.loaded {
        format!("{} 項目", pane.real_count())
    } else {
        "—".to_owned()
    };
    if pane.loading && pane.loaded {
        left_text.push_str("  /  更新中");
    }
    let left_width = text_width(ui, &left_text, &footer_font);
    painter.text(
        Pos2::new(footer.left() + 10.0, footer_y),
        Align2::LEFT_CENTER,
        &left_text,
        footer_font.clone(),
        p.text_muted,
    );
    let marked = pane.marked_count();
    if marked > 0 {
        let mark_text = format!("  /  {marked} マーク");
        painter.text(
            Pos2::new(footer.left() + 10.0 + left_width, footer_y),
            Align2::LEFT_CENTER,
            mark_text,
            footer_font.clone(),
            p.mark,
        );
    }
    if let Some(disk) = &pane.disk {
        let free_text = format!("空き {}", format_size(disk.free));
        painter.text(
            Pos2::new(footer.right() - 10.0, footer_y),
            Align2::RIGHT_CENTER,
            free_text,
            footer_font,
            p.text_muted,
        );
    }

    // The list viewport between the column header and the footer.
    let list_rect = Rect::from_min_max(
        Pos2::new(inner.left(), col_rect.bottom()),
        Pos2::new(inner.right(), footer.top()),
    );
    painter.rect_filled(list_rect, 0.0, p.panel);

    if !pane.loaded {
        let mut overlay = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(list_rect.shrink2(Vec2::new(20.0, 28.0)))
                .layout(Layout::top_down(Align::Center)),
        );
        overlay.set_clip_rect(list_rect);
        overlay.add_space(18.0);
        if pane.loading || pane.error.is_none() {
            let dots = ".".repeat(((ui.input(|i| i.time) * 2.0) as usize) % 4);
            overlay.label(
                RichText::new(format!("読み込み中{dots}"))
                    .font(display_font(12.0))
                    .color(p.accent),
            );
        } else {
            overlay.label(
                RichText::new("フォルダを開けません")
                    .font(body_font(15.0))
                    .color(p.danger),
            );
            overlay.add_space(6.0);
            if let Some(error) = &pane.error {
                overlay.label(
                    RichText::new(error)
                        .font(body_font(12.0))
                        .color(p.text_muted),
                );
            }
            overlay.add_space(14.0);
            if button(
                &mut overlay,
                "再試行",
                &body_font(12.5),
                BtnKind::Normal,
                false,
                true,
                28.0,
                12.0,
                72.0,
                p,
            )
            .clicked()
            {
                actions.push(PaneAction::Retry(side));
            }
        }
        if pane.loading && pane.loaded {
            ui.ctx().request_repaint_after(Duration::from_millis(120));
        }
    } else if pane.rows.is_empty() {
        let mut overlay = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(list_rect.shrink2(Vec2::new(20.0, 28.0)))
                .layout(Layout::top_down(Align::Center)),
        );
        overlay.set_clip_rect(list_rect);
        overlay.add_space(30.0);
        overlay.label(
            RichText::new("このフォルダは空です")
                .font(body_font(13.0))
                .color(p.text_muted),
        );
    } else {
        let mut list_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(list_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        list_ui.set_clip_rect(list_rect);
        list_ui.spacing_mut().item_spacing = Vec2::new(0.0, 0.0);
        let view_h = list_rect.height().max(1.0);
        pane.last_list_height = view_h;
        pane.last_visible_rows = ((view_h / ROW_H).floor() as usize).max(1);
        let row_count = pane.rows.len();
        let max_offset = (row_count as f32 * ROW_H - view_h).max(0.0);
        let mut scroll = ScrollArea::vertical()
            .id_salt(("pane-scroll", side.index()))
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded);
        if pane.scroll_to_cursor {
            let row_top = pane.cursor as f32 * ROW_H;
            let current = pane.scroll_offset.clamp(0.0, max_offset);
            let target = if row_top < current {
                row_top
            } else if row_top + ROW_H > current + view_h {
                row_top + ROW_H - view_h
            } else {
                current
            };
            scroll = scroll.vertical_scroll_offset(target.clamp(0.0, max_offset));
        }
        let output = scroll.show_rows(&mut list_ui, ROW_H, row_count, |ui, range| {
            for index in range {
                let entry = pane.rows[index].clone();
                draw_row(ui, &entry, index, pane, side, active, p, &mut actions);
            }
        });
        pane.scroll_offset = output.state.clamped_offset().y;
        pane.scroll_to_cursor = false;
        if pane.loading {
            ui.ctx().request_repaint_after(Duration::from_millis(120));
        }
    }

    if drop_hover {
        let overlay = Color32::from_rgba_unmultiplied(143, 255, 181, 22);
        painter.rect_filled(list_rect, 0.0, overlay);
        painter.rect_stroke(
            list_rect.shrink(4.0),
            0.0,
            Stroke::new(2.0, p.accent),
            StrokeKind::Inside,
        );
        painter.text(
            list_rect.center(),
            Align2::CENTER_CENTER,
            "ここへドロップしてコピー",
            body_font(15.0),
            p.accent,
        );
    }

    actions
}

#[allow(clippy::too_many_arguments)]
fn draw_row(
    ui: &mut Ui,
    entry: &Entry,
    index: usize,
    pane: &mut Pane,
    side: Side,
    active: bool,
    p: &Palette,
    actions: &mut Vec<PaneAction>,
) {
    let (row_rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::click());
    let is_cursor = pane.cursor == index;
    let is_marked = !entry.is_parent() && pane.marked.contains(&entry.path);
    let hovered = response.hovered();
    let cursor_fill = (is_cursor && active).then_some(p.accent);
    let bg = if let Some(fill) = cursor_fill {
        fill
    } else if is_cursor {
        p.row_inactive_cursor
    } else if is_marked {
        p.row_marked
    } else if hovered {
        p.row_hover
    } else {
        p.panel
    };
    let on_cursor = is_cursor && active;
    let fg = if on_cursor { p.on_accent } else { p.text };
    let painter = ui.painter().with_clip_rect(row_rect);
    painter.rect_filled(row_rect, 0.0, bg);
    if is_cursor && !active {
        painter.rect_filled(
            Rect::from_min_size(row_rect.min, Vec2::new(2.0, row_rect.height())),
            0.0,
            p.accent,
        );
    }
    if is_marked {
        let mark_rect = Rect::from_center_size(
            Pos2::new(row_rect.left() + 10.0, row_rect.center().y),
            Vec2::new(5.0, 5.0),
        );
        painter.rect_filled(mark_rect, 0.0, p.mark);
    }
    let icon_rect = Rect::from_center_size(
        Pos2::new(row_rect.left() + 30.0, row_rect.center().y),
        Vec2::new(16.0, 16.0),
    );
    sprites::draw_entry_icon(
        &painter,
        icon_rect,
        &entry.name,
        entry.kind,
        entry.is_parent(),
        on_cursor,
        bg,
        p,
    );

    let cols = column_geom(row_rect.left(), row_rect.right());
    let name_font = body_font(13.5);
    let shown_name = if entry.is_parent() {
        "..".to_owned()
    } else {
        elide_middle(
            ui,
            &entry.name,
            &name_font,
            (cols.name_right - cols.name_left).max(8.0),
        )
        .0
    };
    let name_color = if on_cursor {
        p.on_accent
    } else if entry.is_parent() || is_marked {
        p.mark
    } else {
        fg
    };
    painter.text(
        Pos2::new(cols.name_left, row_rect.center().y),
        Align2::LEFT_CENTER,
        &shown_name,
        name_font,
        name_color,
    );

    let meta_font = body_font(11.0);
    if cols.show_size && !entry.is_parent() {
        let size_text = match entry.kind {
            EntryKind::Directory => "<DIR>".to_owned(),
            EntryKind::Symlink => "<LNK>".to_owned(),
            EntryKind::Other => "<DEV>".to_owned(),
            EntryKind::File => format_size(entry.size.unwrap_or(0)),
        };
        painter.text(
            Pos2::new(cols.size_right, row_rect.center().y),
            Align2::RIGHT_CENTER,
            size_text,
            meta_font.clone(),
            if on_cursor { p.on_accent } else { p.text_muted },
        );
    }
    if cols.show_date && !entry.is_parent() {
        painter.text(
            Pos2::new(cols.date_right, row_rect.center().y),
            Align2::RIGHT_CENTER,
            format_date(entry.modified),
            meta_font,
            if on_cursor { p.on_accent } else { p.text_muted },
        );
    }

    if response.double_clicked() {
        actions.push(PaneAction::Activate(side));
        pane.cursor = index;
        pane.scroll_to_cursor = true;
        actions.push(PaneAction::OpenRow(side, index));
    } else if response.clicked() {
        actions.push(PaneAction::Activate(side));
        let modifiers = ui.input(|i| i.modifiers);
        if modifiers.shift && !entry.is_parent() {
            let from = pane.cursor.min(index);
            let to = pane.cursor.max(index);
            let paths: Vec<PathBuf> = pane.rows[from..=to]
                .iter()
                .filter(|e| !e.is_parent())
                .map(|e| e.path.clone())
                .collect();
            pane.marked.clear();
            pane.marked.extend(paths);
            pane.cursor = index;
            pane.scroll_to_cursor = true;
        } else if modifiers.command && !entry.is_parent() {
            pane.cursor = index;
            pane.scroll_to_cursor = true;
            pane.toggle_mark_at(index);
        } else {
            pane.marked.clear();
            pane.cursor = index;
            pane.scroll_to_cursor = true;
        }
    }
    if response.secondary_clicked() {
        actions.push(PaneAction::Activate(side));
        if !entry.is_parent() && !pane.marked.contains(&entry.path) {
            pane.marked.clear();
        }
        pane.cursor = index;
        pane.scroll_to_cursor = true;
        if let Some(pos) = response.interact_pointer_pos() {
            actions.push(PaneAction::ContextMenu(side, pos));
        }
    }
    if hovered && shown_name != entry.name && !entry.is_parent() {
        response.on_hover_text(&entry.name);
    }
}

// ---------------------------------------------------------------------------
// Pane actions
// ---------------------------------------------------------------------------

impl SpearmintApp {
    fn apply_pane_actions(&mut self, actions: Vec<PaneAction>) {
        for action in actions {
            match action {
                PaneAction::Activate(side) => self.active = side,
                PaneAction::Up(side) => self.go_up(side),
                PaneAction::Refresh(side) => {
                    if !self.pane(side).loading {
                        self.refresh_pane(side);
                    }
                }
                PaneAction::EditPath(side) => {
                    self.active = side;
                    self.open_jump(side);
                }
                PaneAction::Sort(side, key) => {
                    let new_sort = self.pane(side).sort.click(key);
                    let show_hidden = self.show_hidden;
                    let changed = self.pane_mut(side).set_sort(new_sort, show_hidden);
                    if changed {
                        self.active = side;
                        self.save_settings();
                    }
                }
                PaneAction::OpenRow(side, index) => {
                    let entry = self.pane(side).rows.get(index).cloned();
                    self.active = side;
                    if let Some(entry) = entry {
                        self.open_entry(side, &entry);
                    }
                }
                PaneAction::Retry(side) => {
                    let path = self.pane(side).path.clone();
                    self.request_listing(side, path, LoadPurpose::Initial);
                }
                PaneAction::ContextMenu(side, pos) => {
                    self.active = side;
                    self.context_menu = Some(ContextMenuState {
                        pos,
                        side,
                        rect: None,
                    });
                }
            }
        }
    }

    fn open_entry(&mut self, side: Side, entry: &Entry) {
        if entry.is_parent() {
            self.go_up(side);
        } else if entry.is_dir_like() {
            self.navigate(side, entry.path.clone(), None);
        } else {
            match fs::open_path(&entry.path) {
                Ok(()) => {}
                Err(err) => self.show_alert("開けません", err),
            }
        }
    }

    fn handle_menu_command(&mut self, cmd: MenuCmd, ctx: &egui::Context) {
        match cmd {
            MenuCmd::Open => self.open_current(self.active),
            MenuCmd::View => self.do_preview(),
            MenuCmd::Edit => self.do_edit(),
            MenuCmd::Rename => self.start_rename(),
            MenuCmd::Copy => self.do_transfer(TransferOp::Copy),
            MenuCmd::Move => self.do_transfer(TransferOp::Move),
            MenuCmd::Delete => self.open_delete(),
            MenuCmd::CopyPath => {
                let targets = self.active_pane().targets();
                let text = if targets.is_empty() {
                    self.active_pane().path.to_string_lossy().into_owned()
                } else {
                    targets
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                ctx.copy_text(text);
                self.show_toast("パスをコピーしました", false);
            }
            MenuCmd::Reveal => {
                let Some(entry) = self.active_pane().current_real().cloned() else {
                    return;
                };
                match fs::reveal_path(&entry.path) {
                    Ok(()) => {}
                    Err(err) => self.show_toast(err, true),
                }
            }
        }
    }

    fn perform_modal_action(&mut self, action: ModalAction, ctx: &egui::Context) {
        match action {
            ModalAction::Close => self.modal = None,
            ModalAction::SubmitJump => self.submit_jump(),
            ModalAction::SubmitPrompt => self.submit_prompt(),
            ModalAction::SubmitPattern => self.submit_pattern(),
            ModalAction::ClearMarks => {
                self.pane_mut(self.active).clear_marks();
                self.modal = None;
                self.show_toast("マークを解除しました", false);
            }
            ModalAction::EditorSave => self.save_editor(),
            ModalAction::EditorDiscard => self.modal = None,
            ModalAction::ConflictOverwrite => {
                if let Some(Modal::Conflict {
                    op,
                    sources,
                    dest,
                    origin,
                    ..
                }) = self.modal.take()
                {
                    self.start_transfer(op, sources, dest, origin, false);
                }
            }
            ModalAction::ConflictSkip => {
                if let Some(Modal::Conflict {
                    op,
                    sources,
                    dest,
                    origin,
                    ..
                }) = self.modal.take()
                {
                    self.start_transfer(op, sources, dest, origin, true);
                }
            }
            ModalAction::ConflictCancel => self.modal = None,
            ModalAction::CancelTransfer => {
                if let Some(job) = self.active_job.as_mut() {
                    job.cancel_requested = true;
                    job.cancel.store(true, Ordering::Relaxed);
                }
            }
            ModalAction::SetTheme(theme) => self.set_theme(theme),
            ModalAction::ToggleHidden => self.toggle_hidden(),
            ModalAction::ToggleScanlines => self.toggle_scanlines(),
            ModalAction::GotoPlace(path, side) => {
                self.modal = None;
                self.active = side;
                self.navigate(side, path, None);
            }
            ModalAction::ConfirmDelete => self.confirm_delete(),
            ModalAction::ConfirmQuit => {
                self.modal = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn submit_jump(&mut self) {
        let Some(input) = self.modal.as_ref().and_then(|m| match m {
            Modal::Jump { input, .. } => Some(input.clone()),
            _ => None,
        }) else {
            return;
        };
        match fs::resolve_jump(&input, &self.active_pane().path, &self.home) {
            Ok(JumpResult { directory, select }) => {
                self.modal = None;
                self.navigate(self.active, directory, select);
            }
            Err(err) => {
                if let Some(Modal::Jump { error, .. }) = self.modal.as_mut() {
                    *error = Some(err);
                }
            }
        }
    }

    fn submit_prompt(&mut self) {
        let Some((kind, value)) = self.modal.as_ref().and_then(|m| match m {
            Modal::Prompt { kind, value, .. } => Some((kind.clone(), value.trim().to_owned())),
            _ => None,
        }) else {
            return;
        };
        if value.is_empty() {
            if let Some(Modal::Prompt { error, .. }) = self.modal.as_mut() {
                *error = Some("名前を入力してください".to_owned());
            }
            return;
        }
        match kind {
            PromptKind::NewFolder => {
                let dir = self.active_pane().path.clone();
                match fs::create_folder(&dir, &value) {
                    Ok(path) => {
                        self.modal = None;
                        self.pending_focus = Some((self.active, path));
                        self.refresh_both();
                        self.show_toast(format!("フォルダを作成しました: {value}"), false);
                    }
                    Err(err) => {
                        if let Some(Modal::Prompt { error, .. }) = self.modal.as_mut() {
                            *error = Some(err);
                        }
                    }
                }
            }
            PromptKind::Rename {
                source,
                original_name,
            } => {
                if value == original_name {
                    self.modal = None;
                    return;
                }
                match fs::rename_path(&source, &value, &self.home) {
                    Ok(path) => {
                        self.modal = None;
                        self.pending_focus = Some((self.active, path));
                        self.refresh_both();
                        self.show_toast("名前を変更しました", false);
                    }
                    Err(err) => {
                        if let Some(Modal::Prompt { error, .. }) = self.modal.as_mut() {
                            *error = Some(err);
                        }
                    }
                }
            }
        }
    }

    fn submit_pattern(&mut self) {
        let Some(input) = self.modal.as_ref().and_then(|m| match m {
            Modal::Pattern { input, .. } => Some(input.clone()),
            _ => None,
        }) else {
            return;
        };
        let patterns = parse_patterns(&input);
        if patterns.is_empty() {
            if let Some(Modal::Pattern { error, .. }) = self.modal.as_mut() {
                *error = Some("パターンを入力してください".to_owned());
            }
            return;
        }
        let count = self.pane_mut(self.active).mark_pattern(&patterns);
        if count == 0 {
            if let Some(Modal::Pattern { error, .. }) = self.modal.as_mut() {
                *error = Some("一致する項目がありません".to_owned());
            }
            return;
        }
        self.modal = None;
        self.show_toast(format!("{count} 件をマークしました"), false);
    }

    fn save_editor(&mut self) {
        let Some((path, text)) = self.modal.as_ref().and_then(|m| match m {
            Modal::Editor { path, text, .. } => Some((path.clone(), text.clone())),
            _ => None,
        }) else {
            return;
        };
        match fs::write_text_atomic(&path, &text) {
            Ok(()) => {
                self.modal = None;
                self.show_toast(format!("保存しました: {}", display_name(&path)), false);
                self.refresh_both();
            }
            Err(err) => {
                if let Some(Modal::Editor { error, .. }) = self.modal.as_mut() {
                    *error = Some(err);
                }
            }
        }
    }

    fn draw_context_menu(&mut self, ctx: &egui::Context) {
        if self.modal.is_some() {
            self.context_menu = None;
            return;
        }
        let Some(state) = self.context_menu.clone() else {
            return;
        };
        if let Some(rect) = state.rect {
            if ctx.input(|i| i.pointer.any_click()) {
                let pointer = ctx.input(|i| i.pointer.interact_pos());
                let inside = pointer.is_some_and(|pos| rect.contains(pos));
                if !inside {
                    self.context_menu = None;
                    return;
                }
            }
        }

        let side = state.side;
        self.active = side;
        let p = self.palette;
        let entries = self.context_entries(side);
        let menu_w = 236.0;
        let item_h = 27.0;
        let sep_h = 7.0;
        let padding = 8.0;
        let content_h: f32 = entries
            .iter()
            .map(|e| match e {
                MenuEntry::Item { .. } => item_h,
                MenuEntry::Separator => sep_h,
            })
            .sum();
        let total_h = content_h + padding;
        let screen = ctx.content_rect();
        let pos = Pos2::new(
            state.pos.x.clamp(
                screen.left() + 6.0,
                (screen.right() - menu_w - 6.0).max(screen.left() + 6.0),
            ),
            state.pos.y.clamp(
                screen.top() + 6.0,
                (screen.bottom() - total_h - 6.0).max(screen.top() + 6.0),
            ),
        );

        let mut chosen: Option<MenuCmd> = None;
        let area_response = egui::Area::new(Id::unique("spearmint-context-menu"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(p.panel_header)
                    .stroke(Stroke::new(1.0, p.accent))
                    .inner_margin(Margin::symmetric(0, 4))
                    .shadow(egui::epaint::Shadow {
                        offset: [4, 4],
                        blur: 0,
                        spread: 0,
                        color: p.shadow,
                    })
                    .show(ui, |ui| {
                        ui.set_width(menu_w);
                        ui.spacing_mut().item_spacing = Vec2::new(0.0, 0.0);
                        for entry in &entries {
                            match entry {
                                MenuEntry::Separator => {
                                    let (rect, _) = ui.allocate_exact_size(
                                        Vec2::new(menu_w, sep_h),
                                        Sense::hover(),
                                    );
                                    ui.painter().line_segment(
                                        [
                                            Pos2::new(rect.left() + 10.0, rect.center().y),
                                            Pos2::new(rect.right() - 10.0, rect.center().y),
                                        ],
                                        Stroke::new(1.0, p.line_dim),
                                    );
                                }
                                MenuEntry::Item { label, cmd } => {
                                    let (rect, response) = ui.allocate_exact_size(
                                        Vec2::new(menu_w, item_h),
                                        Sense::click(),
                                    );
                                    if response.hovered() {
                                        ui.painter().rect_filled(rect, 0.0, p.accent_deep);
                                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                    }
                                    ui.painter().text(
                                        Pos2::new(rect.left() + 14.0, rect.center().y),
                                        Align2::LEFT_CENTER,
                                        label,
                                        body_font(12.5),
                                        if response.hovered() { p.accent } else { p.text },
                                    );
                                    if response.clicked() {
                                        chosen = Some(*cmd);
                                    }
                                }
                            }
                        }
                    });
            });
        if let Some(state) = self.context_menu.as_mut() {
            if state.side == side {
                state.rect = Some(area_response.response.rect);
            }
        }
        if let Some(cmd) = chosen {
            self.context_menu = None;
            self.handle_menu_command(cmd, ctx);
        }
    }

    fn context_entries(&self, side: Side) -> Vec<MenuEntry> {
        let pane = self.pane(side);
        let current = pane.current_real().cloned();
        let targets = pane.targets();
        let file_like = current.as_ref().is_some_and(|e| {
            matches!(e.kind, EntryKind::File | EntryKind::Symlink) && !e.is_dir_like()
        });
        let mut items = Vec::new();
        if pane.current().is_some() {
            items.push(MenuEntry::Item {
                label: "開く  (Enter)".to_owned(),
                cmd: MenuCmd::Open,
            });
        }
        if file_like {
            items.push(MenuEntry::Item {
                label: "閲覧  (F3)".to_owned(),
                cmd: MenuCmd::View,
            });
            items.push(MenuEntry::Item {
                label: "編集  (F4)".to_owned(),
                cmd: MenuCmd::Edit,
            });
        }
        if current.is_some() {
            items.push(MenuEntry::Separator);
            items.push(MenuEntry::Item {
                label: "名前変更  (F2)".to_owned(),
                cmd: MenuCmd::Rename,
            });
        }
        if !targets.is_empty() {
            items.push(MenuEntry::Item {
                label: "コピー  (F5)".to_owned(),
                cmd: MenuCmd::Copy,
            });
            items.push(MenuEntry::Item {
                label: "移動  (F6)".to_owned(),
                cmd: MenuCmd::Move,
            });
            items.push(MenuEntry::Item {
                label: "ゴミ箱へ  (F8)".to_owned(),
                cmd: MenuCmd::Delete,
            });
        }
        if !targets.is_empty() || current.is_some() {
            items.push(MenuEntry::Separator);
            items.push(MenuEntry::Item {
                label: "パスをコピー".to_owned(),
                cmd: MenuCmd::CopyPath,
            });
        }
        if current.is_some() {
            items.push(MenuEntry::Item {
                label: reveal_label().to_owned(),
                cmd: MenuCmd::Reveal,
            });
        }
        items
    }
}

#[derive(Clone, Debug)]
enum MenuEntry {
    Item { label: String, cmd: MenuCmd },
    Separator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuCmd {
    Open,
    View,
    Edit,
    Rename,
    Copy,
    Move,
    Delete,
    CopyPath,
    Reveal,
}

fn reveal_label() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "Finder で表示"
    }
    #[cfg(target_os = "windows")]
    {
        "エクスプローラーで表示"
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        "ファイルマネージャーで表示"
    }
}

// ---------------------------------------------------------------------------
// Modal shell and rendering
// ---------------------------------------------------------------------------

impl SpearmintApp {
    fn draw_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.modal.take() else {
            return;
        };
        let p = self.palette;
        let viewport = ctx.content_rect();
        let width = modal.width().min((viewport.width() - 36.0).max(320.0));
        let dismissible = modal.dismissible();
        let title = modal.title();
        let is_progress = matches!(modal, Modal::Progress { .. });
        let max_content_h = (viewport.height() * 0.68).clamp(180.0, 620.0);
        let show_hidden = self.show_hidden;
        let scanlines = self.scanlines;
        let current_theme = self.theme;
        let active_side = self.active;
        let progress = self.transfer_progress.clone();
        let cancel_requested = self.active_job.as_ref().is_some_and(|j| j.cancel_requested);

        let mut action: Option<ModalAction> = None;
        let mut close_clicked = false;

        let modal_frame = Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0, p.accent))
            .corner_radius(0.0)
            .inner_margin(Margin::same(0))
            .shadow(egui::epaint::Shadow {
                offset: [6, 6],
                blur: 0,
                spread: 0,
                color: p.shadow,
            });

        let response = egui::Modal::new(Id::unique("spearmint-modal"))
            .frame(modal_frame)
            .backdrop_color(p.modal_backdrop)
            .show(ctx, |ui| {
                ui.set_width(width);
                Frame::new()
                    .fill(p.panel_header)
                    .inner_margin(Margin {
                        left: 18,
                        right: 12,
                        top: 12,
                        bottom: 12,
                    })
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new("SPEARMINT //")
                                        .font(display_font(8.0))
                                        .color(p.text_dim),
                                );
                                ui.label(
                                    RichText::new(&title).font(body_font(16.0)).color(p.accent),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if dismissible
                                    && button(
                                        ui,
                                        "X",
                                        &display_font(10.0),
                                        BtnKind::Quiet,
                                        false,
                                        true,
                                        24.0,
                                        8.0,
                                        26.0,
                                        &p,
                                    )
                                    .on_hover_text("閉じる (Esc)")
                                    .clicked()
                                {
                                    close_clicked = true;
                                }
                            });
                        });
                    });
                Frame::new()
                    .fill(p.panel)
                    .inner_margin(Margin {
                        left: 18,
                        right: 18,
                        top: 16,
                        bottom: 16,
                    })
                    .show(ui, |ui| match &mut modal {
                        Modal::Help => draw_help(ui, &p, max_content_h),
                        Modal::Settings => draw_settings(
                            ui,
                            &p,
                            show_hidden,
                            scanlines,
                            current_theme,
                            &mut action,
                        ),
                        Modal::Places { places } => {
                            if let Some(place) = draw_places(ui, &p, places, max_content_h) {
                                action = Some(ModalAction::GotoPlace(place.path, active_side));
                            }
                        }
                        Modal::Jump {
                            input,
                            error,
                            focus,
                        } => draw_jump(ui, &p, input, focus, error, &mut action),
                        Modal::Prompt {
                            kind,
                            value,
                            error,
                            focus,
                        } => draw_prompt(ui, &p, kind, value, focus, error, &mut action),
                        Modal::Pattern {
                            input,
                            error,
                            focus,
                        } => draw_pattern(ui, &p, input, focus, error, &mut action),
                        Modal::Conflict {
                            op,
                            dest,
                            conflicts,
                            ..
                        } => draw_conflict(ui, &p, *op, dest, conflicts, &mut action),
                        Modal::Progress { op } => draw_progress(
                            ui,
                            &p,
                            *op,
                            progress.as_ref(),
                            cancel_requested,
                            &mut action,
                        ),
                        Modal::Preview { path, preview } => {
                            draw_preview(ui, &p, path, preview, max_content_h, &mut action)
                        }
                        Modal::Editor {
                            path,
                            original,
                            text,
                            error,
                            focus,
                        } => draw_editor(
                            ui,
                            &p,
                            path,
                            original,
                            text,
                            error,
                            focus,
                            max_content_h,
                            &mut action,
                        ),
                        Modal::ConfirmDelete { paths } => {
                            draw_confirm_delete(ui, &p, paths, max_content_h, &mut action)
                        }
                        Modal::ConfirmQuit => draw_confirm_quit(ui, &p, &mut action),
                        Modal::Alert { message, .. } => draw_alert(ui, &p, message, &mut action),
                    });
            });

        let backdrop_clicked = dismissible && response.backdrop_response.clicked();
        self.modal = Some(modal);
        if let Some(action) = action {
            self.perform_modal_action(action, ctx);
        } else if close_clicked || backdrop_clicked {
            self.request_close_modal(ctx);
        }
        if is_progress {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
    }
}

// ---------------------------------------------------------------------------
// Modal bodies and shared controls
// ---------------------------------------------------------------------------

fn dialog_button(ui: &mut Ui, label: &str, kind: BtnKind, p: &Palette) -> bool {
    button(
        ui,
        label,
        &body_font(12.5),
        kind,
        false,
        true,
        32.0,
        14.0,
        84.0,
        p,
    )
    .clicked()
}

const HELP_SECTIONS: [(&str, &[(&str, &str)]); 6] = [
    (
        "移動",
        &[
            ("↑ / ↓", "カーソルを移動"),
            ("PgUp / PgDn", "ページ単位で移動"),
            ("Home / End", "先頭 / 末尾へ"),
            ("Tab", "左右のペインを切り替え"),
            ("Enter", "フォルダを開く / ファイルを開く"),
            ("Backspace", "親フォルダへ"),
            ("Cmd/Ctrl+L", "パスを入力して移動"),
            ("Cmd/Ctrl+W", "ウインドウを閉じる"),
            ("Cmd/Ctrl+Shift+X", "左右のペインを入れ替え"),
        ],
    ),
    (
        "選択",
        &[
            ("Space", "マークして次へ"),
            ("Cmd/Ctrl+クリック", "マークを追加・解除"),
            ("Shift+クリック", "範囲をマーク"),
            ("Cmd/Ctrl+A", "表示中の項目をすべてマーク"),
            ("Esc", "マークを解除"),
            ("F9", "パターンでマーク（*.png など）"),
        ],
    ),
    (
        "ファイル操作",
        &[
            ("F2", "名前を変更"),
            ("F3", "閲覧（テキスト / バイナリ）"),
            ("F4", "編集（UTF-8）"),
            ("F5 / F6", "反対側のペインへコピー / 移動"),
            ("F7", "新しいフォルダ"),
            ("F8", "ゴミ箱へ移動"),
            ("F10", "終了"),
        ],
    ),
    (
        "表示",
        &[
            ("Cmd/Ctrl+R", "再読み込み"),
            ("Cmd/Ctrl+Shift+H", "隠しファイルの表示切替"),
            ("列見出し", "クリックで並べ替え"),
            ("文字を入力", "名前の先頭一致で選択（日本語 IME 対応）"),
            ("Cmd/Ctrl+,", "設定"),
        ],
    ),
    (
        "マウス",
        &[
            ("ダブルクリック", "開く"),
            ("右クリック", "コンテキストメニュー"),
            ("ファイルをドロップ", "ペインへコピー"),
            ("列見出し", "名前 / サイズ / 日時で並べ替え"),
        ],
    ),
    (
        "ダイアログ",
        &[
            ("Esc", "閉じる / キャンセル"),
            ("O / S", "同名項目を上書き / スキップ"),
            ("Y", "ゴミ箱へ移動・終了の確認"),
            ("1 / 2 / 3", "テーマ切替（設定・場所）"),
            ("H / C", "隠しファイル / スキャンライン"),
            ("Enter", "パス・名前・パターンを確定"),
        ],
    ),
];

fn draw_help(ui: &mut Ui, p: &Palette, max_h: f32) {
    ScrollArea::vertical()
        .id_salt("help-scroll")
        .max_height(max_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.label(
                RichText::new("キーボードだけで、速く。")
                    .font(display_font(12.0))
                    .color(p.accent),
            );
            ui.add_space(8.0);
            for (section, rows) in HELP_SECTIONS {
                ui.label(RichText::new(section).font(body_font(12.0)).color(p.mark));
                ui.add_space(3.0);
                for &(key, desc) in rows {
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [172.0, 19.0],
                            egui::Label::new(
                                RichText::new(key).font(mono_font(11.0)).color(p.accent),
                            )
                            .truncate(),
                        );
                        ui.add(egui::Label::new(
                            RichText::new(desc).font(body_font(12.0)).color(p.text),
                        ));
                    });
                }
                ui.add_space(10.0);
            }
            ui.label(
                RichText::new("Mac では F キーを押すとき、Fn キーも一緒に押します。")
                    .font(body_font(11.0))
                    .color(p.text_muted),
            );
        });
}

fn theme_chip(
    ui: &mut Ui,
    label: &str,
    theme: ThemeName,
    selected: bool,
    current: &Palette,
) -> egui::Response {
    let target = Palette::new(theme);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(152.0, 50.0), Sense::click());
    let hovered = response.hovered();
    let fill = if selected {
        target.accent
    } else if hovered {
        target.accent_deep
    } else {
        target.bg_deep
    };
    let border = if selected {
        current.text
    } else if hovered {
        target.text
    } else {
        target.accent
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, fill);
    painter.rect_stroke(rect, 0.0, Stroke::new(1.0, border), StrokeKind::Inside);
    painter.text(
        Pos2::new(rect.center().x, rect.center().y - 5.0),
        Align2::CENTER_CENTER,
        label,
        display_font(10.5),
        if selected {
            target.on_accent
        } else {
            target.accent
        },
    );
    for (i, color) in [target.folder, target.image, target.info]
        .iter()
        .enumerate()
    {
        let swatch = Rect::from_min_size(
            Pos2::new(rect.left() + 18.0 + i as f32 * 12.0, rect.bottom() - 13.0),
            Vec2::new(8.0, 5.0),
        );
        painter.rect_filled(swatch, 0.0, *color);
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    response
}

fn toggle_row(ui: &mut Ui, label: &str, on: bool, p: &Palette) -> bool {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 38.0), Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        ui.painter().rect_filled(rect, 0.0, p.row_hover);
    }
    ui.painter().line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0, p.line_dim),
    );
    ui.painter().text(
        Pos2::new(rect.left() + 4.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        body_font(13.0),
        if hovered { p.accent } else { p.text },
    );
    let track = Rect::from_center_size(
        Pos2::new(rect.right() - 30.0, rect.center().y),
        Vec2::new(42.0, 20.0),
    );
    ui.painter()
        .rect_filled(track, 0.0, if on { p.accent_deep } else { p.bg_deep });
    ui.painter().rect_stroke(
        track,
        0.0,
        Stroke::new(1.0, if on { p.accent } else { p.line }),
        StrokeKind::Inside,
    );
    let knob_x = if on {
        track.right() - 11.0
    } else {
        track.left() + 11.0
    };
    ui.painter().rect_filled(
        Rect::from_center_size(Pos2::new(knob_x, track.center().y), Vec2::new(12.0, 12.0)),
        0.0,
        if on { p.accent } else { p.text_dim },
    );
    ui.painter().text(
        Pos2::new(track.left() - 10.0, rect.center().y),
        Align2::RIGHT_CENTER,
        if on { "ON" } else { "OFF" },
        mono_font(10.0),
        if on { p.accent } else { p.text_muted },
    );
    response.clicked()
}

fn draw_settings(
    ui: &mut Ui,
    p: &Palette,
    show_hidden: bool,
    scanlines: bool,
    current_theme: ThemeName,
    action: &mut Option<ModalAction>,
) {
    ui.label(RichText::new("テーマ").font(body_font(12.0)).color(p.mark));
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        for (theme, label) in [
            (ThemeName::Mint, "MINT"),
            (ThemeName::Amber, "AMBER"),
            (ThemeName::Sakura, "SAKURA"),
        ] {
            let response = theme_chip(ui, label, theme, current_theme == theme, p);
            if response.clicked() && current_theme != theme {
                *action = Some(ModalAction::SetTheme(theme));
            }
        }
    });
    ui.add_space(14.0);
    ui.label(RichText::new("表示").font(body_font(12.0)).color(p.mark));
    ui.add_space(4.0);
    if toggle_row(ui, "隠しファイルを表示", show_hidden, p) {
        *action = Some(ModalAction::ToggleHidden);
    }
    if toggle_row(ui, "CRT スキャンライン", scanlines, p) {
        *action = Some(ModalAction::ToggleScanlines);
    }
    ui.add_space(10.0);
    ui.label(
        RichText::new("1 / 2 / 3: テーマ ・ H: 隠し ・ C: スキャンライン ・ Esc: 閉じる")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(2.0);
    ui.label(
        RichText::new("設定は変更と同時に保存されます。")
            .font(body_font(10.5))
            .color(p.text_dim),
    );
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "閉じる", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

fn place_row(ui: &mut Ui, place: &Place, index: usize, p: &Palette) -> egui::Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 42.0), Sense::click());
    let hovered = response.hovered();
    let bg = if hovered { p.row_hover } else { p.panel };
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, bg);
    painter.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0, p.line_dim),
    );
    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 20.0, rect.center().y),
        Vec2::new(16.0, 16.0),
    );
    sprites::draw_entry_icon(
        &painter,
        icon_rect,
        "folder",
        EntryKind::Directory,
        false,
        false,
        bg,
        p,
    );
    let label_font = body_font(13.0);
    let path_font = body_font(10.5);
    let max_text_w = (rect.width() - 66.0).max(20.0);
    let label = elide_middle(ui, &place.label, &label_font, max_text_w).0;
    let path_text = place.path.to_string_lossy();
    let path = elide_start(ui, &path_text, &path_font, max_text_w);
    if index < 9 {
        painter.text(
            Pos2::new(rect.left() + 40.0, rect.center().y),
            Align2::LEFT_CENTER,
            format!("{}", index + 1),
            display_font(9.0),
            p.text_dim,
        );
    }
    painter.text(
        Pos2::new(rect.left() + 58.0, rect.center().y - 7.0),
        Align2::LEFT_CENTER,
        label,
        label_font,
        if hovered { p.accent } else { p.text },
    );
    painter.text(
        Pos2::new(rect.left() + 58.0, rect.center().y + 9.0),
        Align2::LEFT_CENTER,
        path,
        path_font,
        p.text_muted,
    );
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    response
}

fn draw_places(ui: &mut Ui, p: &Palette, places: &[Place], max_h: f32) -> Option<Place> {
    let mut picked = None;
    ui.label(
        RichText::new("移動先を選んでください。1〜9 の数字キーでも移動できます。")
            .font(body_font(12.0))
            .color(p.text_muted),
    );
    ui.add_space(6.0);
    ScrollArea::vertical()
        .id_salt("places-scroll")
        .max_height((max_h - 40.0).max(100.0))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            if places.is_empty() {
                ui.label(
                    RichText::new("開ける場所が見つかりません。")
                        .font(body_font(12.0))
                        .color(p.text_muted),
                );
            }
            ui.spacing_mut().item_spacing.y = 0.0;
            for (index, place) in places.iter().enumerate() {
                if place_row(ui, place, index, p).clicked() {
                    picked = Some(place.clone());
                }
            }
        });
    picked
}

fn draw_jump(
    ui: &mut Ui,
    p: &Palette,
    input: &mut String,
    focus: &mut bool,
    error: &Option<String>,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new("移動先のフォルダ、またはファイルのパス")
            .font(body_font(12.0))
            .color(p.text_muted),
    );
    ui.add_space(6.0);
    let mut output = TextEdit::singleline(input)
        .id(Id::unique("modal-jump-input"))
        .font(body_font(14.0))
        .desired_width(f32::INFINITY)
        .margin(Margin::symmetric(10, 9))
        .hint_text("例: ~/Documents や /Volumes/USB")
        .show(ui);
    if *focus {
        focus_text_edit(&mut output, ui, true);
        *focus = false;
    }
    if let Some(err) = error {
        ui.add_space(6.0);
        ui.label(
            RichText::new(err.as_str())
                .font(body_font(12.0))
                .color(p.danger),
        );
    }
    ui.add_space(8.0);
    ui.label(
        RichText::new("~ はホーム、相対パスは現在のフォルダから。Enter で移動します。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "移動", BtnKind::Primary, p) {
                *action = Some(ModalAction::SubmitJump);
            }
            if dialog_button(ui, "キャンセル", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

fn draw_prompt(
    ui: &mut Ui,
    p: &Palette,
    kind: &PromptKind,
    value: &mut String,
    focus: &mut bool,
    error: &Option<String>,
    action: &mut Option<ModalAction>,
) {
    let (label, confirm, hint) = match kind {
        PromptKind::NewFolder => (
            "フォルダ名",
            "作成",
            "現在のフォルダ内に新しいフォルダを作成します。",
        ),
        PromptKind::Rename { .. } => (
            "新しい名前",
            "変更",
            "拡張子も含めた名前です。Esc でキャンセルします。",
        ),
    };
    ui.label(
        RichText::new(label)
            .font(body_font(12.0))
            .color(p.text_muted),
    );
    ui.add_space(6.0);
    let mut output = TextEdit::singleline(value)
        .id(Id::unique("modal-prompt-input"))
        .font(body_font(14.0))
        .desired_width(f32::INFINITY)
        .margin(Margin::symmetric(10, 9))
        .show(ui);
    if *focus {
        focus_text_edit(&mut output, ui, true);
        *focus = false;
    }
    if let Some(err) = error {
        ui.add_space(6.0);
        ui.label(
            RichText::new(err.as_str())
                .font(body_font(12.0))
                .color(p.danger),
        );
    }
    ui.add_space(8.0);
    ui.label(
        RichText::new(hint)
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, confirm, BtnKind::Primary, p) {
                *action = Some(ModalAction::SubmitPrompt);
            }
            if dialog_button(ui, "キャンセル", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

fn draw_pattern(
    ui: &mut Ui,
    p: &Palette,
    input: &mut String,
    focus: &mut bool,
    error: &Option<String>,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new("ファイル名パターン（カンマ区切り）")
            .font(body_font(12.0))
            .color(p.text_muted),
    );
    ui.add_space(6.0);
    let mut output = TextEdit::singleline(input)
        .id(Id::unique("modal-pattern-input"))
        .font(body_font(14.0))
        .desired_width(f32::INFINITY)
        .margin(Margin::symmetric(10, 9))
        .hint_text("例: *.png, *.jpg, 2026*")
        .show(ui);
    if *focus {
        focus_text_edit(&mut output, ui, false);
        *focus = false;
    }
    if let Some(err) = error {
        ui.add_space(6.0);
        ui.label(
            RichText::new(err.as_str())
                .font(body_font(12.0))
                .color(p.danger),
        );
    }
    ui.add_space(8.0);
    ui.label(
        RichText::new("* は任意の文字列、? は 1 文字。大文字・小文字は区別しません。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "選択", BtnKind::Primary, p) {
                *action = Some(ModalAction::SubmitPattern);
            }
            if dialog_button(ui, "全解除", BtnKind::Normal, p) {
                *action = Some(ModalAction::ClearMarks);
            }
            if dialog_button(ui, "キャンセル", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

fn draw_conflict(
    ui: &mut Ui,
    p: &Palette,
    op: TransferOp,
    dest: &Path,
    conflicts: &[String],
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new(format!("{}先", op.verb()))
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(2.0);
    ui.add(
        egui::Label::new(
            RichText::new(dest.to_string_lossy())
                .font(mono_font(11.0))
                .color(p.text),
        )
        .wrap(),
    );
    ui.add_space(10.0);
    ui.label(
        RichText::new(format!(
            "{} 件の同名項目がすでに存在します。",
            conflicts.len()
        ))
        .font(body_font(13.5))
        .color(p.text),
    );
    ui.add_space(3.0);
    ui.label(
        RichText::new("上書きすると、既存の項目は失われます。")
            .font(body_font(12.0))
            .color(p.danger),
    );
    ui.add_space(8.0);
    ScrollArea::vertical()
        .id_salt("conflict-scroll")
        .max_height(112.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for name in conflicts.iter().take(200) {
                ui.label(
                    RichText::new(format!("・ {name}"))
                        .font(mono_font(11.5))
                        .color(p.mark),
                );
            }
            if conflicts.len() > 200 {
                ui.label(
                    RichText::new(format!("…ほか {} 件", conflicts.len() - 200))
                        .font(body_font(11.0))
                        .color(p.text_muted),
                );
            }
        });
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "上書き (O)", BtnKind::Danger, p) {
                *action = Some(ModalAction::ConflictOverwrite);
            }
            if dialog_button(ui, "スキップ (S)", BtnKind::Normal, p) {
                *action = Some(ModalAction::ConflictSkip);
            }
            if dialog_button(ui, "キャンセル", BtnKind::Normal, p) {
                *action = Some(ModalAction::ConflictCancel);
            }
        });
    });
}

fn paint_progress_bar(ui: &Ui, rect: Rect, fraction: f32, indeterminate: bool, p: &Palette) {
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, p.bg_deep);
    painter.rect_stroke(rect, 0.0, Stroke::new(1.0, p.line), StrokeKind::Inside);
    let inner = rect.shrink(2.0);
    if inner.width() <= 0.0 || inner.height() <= 0.0 {
        return;
    }
    if indeterminate {
        let t = (ui.input(|i| i.time) as f32 * 0.42).fract();
        let seg_w = inner.width() * 0.26;
        let span = inner.width() + seg_w;
        let start = inner.left() - seg_w + t * span;
        let seg = Rect::from_min_max(
            Pos2::new(start.max(inner.left()), inner.top()),
            Pos2::new((start + seg_w).min(inner.right()), inner.bottom()),
        );
        if seg.width() > 0.0 {
            painter.rect_filled(seg, 0.0, p.accent);
        }
    } else if fraction > 0.0 {
        let fill_w = inner.width() * fraction.clamp(0.0, 1.0);
        painter.rect_filled(
            Rect::from_min_size(inner.min, Vec2::new(fill_w, inner.height())),
            0.0,
            p.accent,
        );
    }
    let mut x = inner.left() + 10.0;
    while x < inner.right() {
        painter.line_segment(
            [Pos2::new(x, inner.top()), Pos2::new(x, inner.bottom())],
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(2, 10, 5, 160)),
        );
        x += 10.0;
    }
}

fn draw_progress(
    ui: &mut Ui,
    p: &Palette,
    op: TransferOp,
    progress: Option<&TransferProgress>,
    cancel_requested: bool,
    action: &mut Option<ModalAction>,
) {
    let mut headline = "準備中".to_owned();
    let mut detail = "項目数とサイズを調べています".to_owned();
    let mut fraction = 0.0f32;
    let mut indeterminate = true;
    let mut percent_text = "…".to_owned();

    if let Some(progress) = progress {
        if progress.phase == fs::TransferPhase::Working {
            if progress.bytes_total > 0 {
                fraction = (progress.bytes_done as f64 / progress.bytes_total as f64) as f32;
                indeterminate = false;
                percent_text = format!("{:.0}%", fraction.clamp(0.0, 1.0) * 100.0);
                detail = format!(
                    "{} / {} 項目 ・ {} / {}",
                    progress.items_done,
                    progress.items_total,
                    format_size(progress.bytes_done),
                    format_size(progress.bytes_total)
                );
            } else if progress.items_total > 0 {
                fraction = (progress.items_done as f64 / progress.items_total as f64) as f32;
                indeterminate = false;
                percent_text = format!("{:.0}%", fraction.clamp(0.0, 1.0) * 100.0);
                detail = format!("{} / {} 項目", progress.items_done, progress.items_total);
            } else {
                indeterminate = false;
                fraction = 1.0;
                percent_text = "100%".to_owned();
            }
            headline = if progress.current.is_empty() {
                "処理中".to_owned()
            } else {
                progress.current.clone()
            };
        }
    }

    let width = ui.available_width();
    let headline_font = body_font(13.0);
    let shown_headline = elide_middle(ui, &headline, &headline_font, (width - 64.0).max(80.0)).0;
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(shown_headline)
                .font(headline_font)
                .color(p.text),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(&percent_text)
                    .font(display_font(10.0))
                    .color(p.accent),
            );
        });
    });
    ui.add_space(10.0);
    let (bar_rect, _) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 18.0), Sense::hover());
    paint_progress_bar(ui, bar_rect, fraction, indeterminate, p);
    ui.add_space(8.0);
    let mut info = detail;
    if cancel_requested {
        info.push_str("  /  中止しています…");
    }
    ui.label(
        RichText::new(info)
            .font(body_font(11.0))
            .color(if cancel_requested {
                p.mark
            } else {
                p.text_muted
            }),
    );
    ui.add_space(16.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if button(
                ui,
                if cancel_requested {
                    "中止しています"
                } else {
                    "中止"
                },
                &body_font(12.5),
                BtnKind::Danger,
                false,
                !cancel_requested,
                32.0,
                14.0,
                84.0,
                p,
            )
            .clicked()
            {
                *action = Some(ModalAction::CancelTransfer);
            }
            ui.label(
                RichText::new(format!("{}を実行中", op.verb()))
                    .font(body_font(11.0))
                    .color(p.text_muted),
            );
        });
    });
}

fn hex_dump(bytes: &[u8]) -> String {
    let mut out = String::new();
    for (line, chunk) in bytes.chunks(16).enumerate() {
        let address = line * 16;
        out.push_str(&format!("{address:08x}  "));
        for i in 0..16 {
            if let Some(byte) = chunk.get(i) {
                out.push_str(&format!("{byte:02x} "));
            } else {
                out.push_str("   ");
            }
            if i == 7 {
                out.push(' ');
            }
        }
        out.push_str(" |");
        for byte in chunk {
            let ch = if byte.is_ascii_graphic() || *byte == b' ' {
                *byte as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push_str("|\n");
    }
    out
}

fn draw_preview(
    ui: &mut Ui,
    p: &Palette,
    path: &Path,
    preview: &Preview,
    max_h: f32,
    action: &mut Option<ModalAction>,
) {
    let scroll_h = (max_h * 0.55).clamp(160.0, 520.0);
    let (meta, body): (String, PreviewBody<'_>) = match preview {
        Preview::Text(text) => {
            let mut meta = format!("{} ・ {}", text.encoding, format_size(text.size));
            if text.truncated {
                meta.push_str(" ・ 先頭 512 KiB のみ表示");
            }
            if text.replaced {
                meta.push_str(" ・ 置換文字あり");
            }
            (meta, PreviewBody::Text(text.text.as_str()))
        }
        Preview::Binary(binary) => {
            let mut meta = format!("バイナリ ・ {}", format_size(binary.size));
            if binary.truncated {
                meta.push_str(" ・ 先頭 512 バイトを表示");
            }
            (meta, PreviewBody::Hex(hex_dump(&binary.bytes)))
        }
    };
    ui.label(
        RichText::new(meta)
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(6.0);
    ui.label(
        RichText::new(path.to_string_lossy())
            .font(mono_font(10.5))
            .color(p.text_dim),
    );
    ui.add_space(8.0);
    Frame::new()
        .fill(p.bg_deep)
        .stroke(Stroke::new(1.0, p.line_dim))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ScrollArea::both()
                .id_salt("preview-scroll")
                .max_height(scroll_h)
                .auto_shrink([false, true])
                .show(ui, |ui| match body {
                    PreviewBody::Text("") => {
                        ui.label(
                            RichText::new("（空のファイル）")
                                .font(body_font(12.0))
                                .color(p.text_muted),
                        );
                    }
                    PreviewBody::Text(text) => {
                        ui.add(
                            egui::Label::new(
                                RichText::new(text).font(mono_font(12.5)).color(p.text),
                            )
                            .extend(),
                        );
                    }
                    PreviewBody::Hex(text) => {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&text).font(mono_font(12.0)).color(p.text),
                            )
                            .extend(),
                        );
                    }
                });
        });
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "閉じる", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

enum PreviewBody<'a> {
    Text(&'a str),
    Hex(String),
}

#[allow(clippy::too_many_arguments)]
fn draw_editor(
    ui: &mut Ui,
    p: &Palette,
    path: &Path,
    original: &str,
    text: &mut String,
    error: &mut Option<String>,
    focus: &mut bool,
    max_h: f32,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new(format!("UTF-8 テキスト  /  {}+S で保存", command_name()))
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(4.0);
    ui.label(
        RichText::new(path.to_string_lossy())
            .font(mono_font(10.5))
            .color(p.text_dim),
    );
    if let Some(err) = error {
        ui.add_space(6.0);
        ui.label(
            RichText::new(err.as_str())
                .font(body_font(12.0))
                .color(p.danger),
        );
    }
    ui.add_space(8.0);
    let scroll_h = (max_h * 0.55).clamp(160.0, 520.0);
    let rows = (((scroll_h - 16.0) / 19.0).floor() as usize).max(8);
    Frame::new()
        .fill(p.bg_deep)
        .stroke(Stroke::new(1.0, p.line_dim))
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            ScrollArea::vertical()
                .id_salt("editor-scroll")
                .max_height(scroll_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let mut output = TextEdit::multiline(&mut *text)
                        .id(Id::unique("modal-editor-text"))
                        .font(mono_font(12.5))
                        .desired_width(f32::INFINITY)
                        .desired_rows(rows)
                        .frame(Frame::NONE)
                        .show(ui);
                    if *focus {
                        focus_text_edit(&mut output, ui, false);
                        *focus = false;
                    }
                });
        });
    ui.add_space(14.0);
    let dirty = text != original;
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "保存", BtnKind::Primary, p) {
                *action = Some(ModalAction::EditorSave);
            }
            if dialog_button(
                ui,
                if dirty {
                    "破棄して閉じる"
                } else {
                    "閉じる"
                },
                BtnKind::Normal,
                p,
            ) {
                *action = Some(ModalAction::EditorDiscard);
            }
        });
    });
}

fn draw_confirm_delete(
    ui: &mut Ui,
    p: &Palette,
    paths: &[PathBuf],
    max_h: f32,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new(format!(
            "{} 件の項目を OS のゴミ箱へ移動します。",
            paths.len()
        ))
        .font(body_font(13.5))
        .color(p.text),
    );
    ui.add_space(4.0);
    ui.label(
        RichText::new("完全削除ではありません。Finder / エクスプローラー / デスクトップ環境のゴミ箱から戻せます。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(8.0);
    ScrollArea::vertical()
        .id_salt("delete-list")
        .max_height((max_h * 0.36).clamp(80.0, 220.0))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for path in paths.iter().take(300) {
                ui.label(
                    RichText::new(format!("・ {}", display_name(path)))
                        .font(mono_font(11.5))
                        .color(p.mark),
                );
            }
            if paths.len() > 300 {
                ui.label(
                    RichText::new(format!("…ほか {} 件", paths.len() - 300))
                        .font(body_font(11.0))
                        .color(p.text_muted),
                );
            }
        });
    ui.add_space(8.0);
    ui.label(
        RichText::new("Y: ゴミ箱へ移動 ・ Esc: キャンセル")
            .font(body_font(10.5))
            .color(p.text_dim),
    );
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "ゴミ箱へ (Y)", BtnKind::Danger, p) {
                *action = Some(ModalAction::ConfirmDelete);
            }
            if dialog_button(ui, "キャンセル", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

fn draw_confirm_quit(ui: &mut Ui, p: &Palette, action: &mut Option<ModalAction>) {
    ui.label(
        RichText::new("Spearmint を終了しますか？")
            .font(body_font(14.0))
            .color(p.text),
    );
    ui.add_space(6.0);
    ui.label(
        RichText::new("進行中の転送はありません。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(16.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "終了 (Y)", BtnKind::Primary, p) {
                *action = Some(ModalAction::ConfirmQuit);
            }
            if dialog_button(ui, "キャンセル", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

fn draw_alert(ui: &mut Ui, p: &Palette, message: &str, action: &mut Option<ModalAction>) {
    ui.add(egui::Label::new(RichText::new(message).font(body_font(12.5)).color(p.text)).wrap());
    ui.add_space(16.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "閉じる", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matching_is_case_insensitive() {
        assert!(glob_match_ci("*.txt", "notes.TXT"));
        assert!(glob_match_ci("file?.x", "file1.x"));
        assert!(!glob_match_ci("file?.x", "file10.x"));
        assert!(glob_match_ci("2026*", "2026-12-25.md"));
        assert!(!glob_match_ci("*.png", "image.jpg"));
        assert!(glob_match_ci("a*b*c", "aXXbYYc"));
    }

    #[test]
    fn patterns_are_split_and_trimmed() {
        assert_eq!(
            parse_patterns(" *.png, *.jpg ; 2026* "),
            vec!["*.png", "*.jpg", "2026*"]
        );
        assert!(parse_patterns(" , ; ").is_empty());
    }

    #[test]
    fn size_formatting_is_stable() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1024), "1.0 KB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
    }
}
